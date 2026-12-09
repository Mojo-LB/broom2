use super::*;

fn run(id: &str, machine: i64, state: &str, created: u64) -> Run {
    Run {
        id: id.into(),
        machine,
        mac: "02:00:00:00:00:01".into(),
        name: "PC01".into(),
        golden: "diag".into(),
        minutes: 30,
        tests: TESTS.iter().map(|t| t.to_string()).collect(),
        after: "restart".into(),
        created,
        state: state.into(),
        started: None,
        ended: None,
        boots: 0,
        events: 0,
        last: None,
        result: None,
        summary: None,
        at: None,
        swept: false,
        batch: None,
        until: None,
        cpu_peak: None,
        gpu_peak: None,
    }
}

/// A PC woken for a check of several PCs that does not start is let go after a few minutes, not after a day: whoever
/// turns it on later gets its normal boot. A run that did start is not touched by that limit.
#[test]
fn a_woken_pc_that_does_not_start_is_let_go() {
    let now = 1_000_000;
    let mut late = run("a", 1, "waiting", now - BATCH_WAIT_S - 5);
    late.until = Some(now - 5);
    let mut fresh = run("b", 2, "waiting", now - 30);
    fresh.until = Some(now + BATCH_WAIT_S - 30);
    let mut going = run("c", 3, "running", now - 3 * BATCH_WAIT_S);
    going.until = Some(now - 2 * BATCH_WAIT_S);
    let mut runs = vec![late, fresh, going];
    tidy(&mut runs, now);
    let st: Vec<_> = runs.iter().map(|r| r.state.as_str()).collect();
    assert_eq!(st, ["cancelled", "waiting", "running"]);
    assert!(
        runs[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("did not start")
    );
}

/// A run that started and then went silent ends once its length and an hour more have passed: the PC switched on days
/// later gets its normal boot.
#[test]
fn a_run_gone_silent_ends() {
    let now = 1_000_000;
    let limit = 30 * 60 + LOST_S;
    let mut lost = run("a", 1, "running", now - 3 * limit);
    lost.started = Some(now - 2 * limit);
    lost.last = Some(now - limit - 1);
    let mut quiet = run("b", 2, "running", now - 3 * limit);
    quiet.last = Some(now - limit);
    let mut runs = vec![lost, quiet];
    tidy(&mut runs, now);
    assert_eq!(runs[0].state, "failed");
    assert_eq!(runs[0].result.as_deref(), Some("fail"));
    assert_eq!(runs[1].state, "running");
}

/// A machine keeps its disk on the diagnostics golden while its run waits or goes on and for a while after (it is
/// still shutting down on it) - not for a run long over.
#[test]
fn a_finished_run_keeps_its_disk_for_a_while() {
    let now = 1_000_000;
    let mut r = run("a", 1, "done", now - 5000);
    assert!(!just_over(&r, now), "no end recorded: nothing to wait for");
    r.ended = Some(now - 5);
    assert!(just_over(&r, now));
    r.ended = Some(now - GRACE_S);
    assert!(!just_over(&r, now));
}

/// A run file written before a field existed still reads (a server upgrade keeps the reports).
#[test]
fn older_run_files_read() {
    let mut v = serde_json::to_value(run("a", 1, "done", 5)).unwrap();
    v.as_object_mut().unwrap().remove("swept");
    let r: Run = serde_json::from_value(v).unwrap();
    assert!(!r.swept);
}

/// A run id names a file and is the PC's proof: 32 hex characters, nothing else.
#[test]
fn run_ids() {
    assert!(id_ok("0123456789abcdef0123456789abcdef"));
    for bad in [
        "",
        "0123456789abcdef0123456789abcde",
        "0123456789abcdef0123456789abcdef0",
        "../../../../etc/passwd0000000000a",
        "0123456789abcdef0123456789abcdeg",
        "0123456789abcdef/123456789abcdef",
    ] {
        assert!(!id_ok(bad), "{bad:?}");
    }
    assert!(id_ok(&crate::auth::random_token()));
}

/// A run nobody started on the PC is dropped after a day; one still reporting is never dropped, whatever its age.
#[test]
fn waiting_runs_expire() {
    let now = 1_000_000;
    let mut runs = vec![
        run("a", 1, "waiting", now - 10),
        run("b", 2, "waiting", now - WAIT_S - 1),
        run("c", 3, "running", now - 10 * WAIT_S),
        run("d", 4, "done", now - 10 * WAIT_S),
    ];
    runs[2].last = Some(now - 10);
    tidy(&mut runs, now);
    let st: Vec<_> = runs
        .iter()
        .map(|r| (r.id.as_str(), r.state.as_str()))
        .collect();
    assert_eq!(
        st,
        [
            ("a", "waiting"),
            ("b", "cancelled"),
            ("c", "running"),
            ("d", "done")
        ]
    );
    assert!(runs[1].ended == Some(now) && runs[1].summary.is_some());
    assert!(runs[0].active() && runs[2].active() && !runs[1].active() && !runs[3].active());
}

/// Only finished runs make room: the oldest of them first.
#[test]
fn only_finished_runs_are_dropped_for_room() {
    let mut runs: Vec<Run> = (0..KEEP + 3)
        .map(|i| run(&format!("r{i}"), i as i64, "done", 5_000_000 - i as u64))
        .collect();
    let last = runs.len() - 1;
    runs[last].state = "running".into(); // the oldest of all, still going on
    tidy(&mut runs, 5_000_000);
    assert_eq!(runs.len(), KEEP);
    assert_eq!(runs.last().unwrap().state, "running", "kept");
    assert_eq!(runs[0].id, "r0", "the newest stay");
}

/// The profiles and tests the page offers are the ones the server takes.
#[test]
fn profiles_and_tests() {
    assert_eq!(PROFILES.map(|p| p.0), ["quick", "standard", "long"]);
    assert!(PROFILES.windows(2).all(|w| w[0].1 < w[1].1));
    assert_eq!(TESTS, ["ram", "cpu", "gpu", "net"]);
}
