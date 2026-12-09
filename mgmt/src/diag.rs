// diag.rs — hardware diagnostics of a PC (Diagnostics page).
// An admin starts a run for a machine; while it lasts, that machine's network boot is the diagnostics golden: a Linux
// diskless golden holding the test tools (set up once with `curl -fsS http://<server>/broom-diag.sh | sudo sh` in a
// maintenance session). That golden belongs to no group: a run alone gives its machine a disk on it (diskless.rs
// targets_of), so no PC ever has it among its own boot entries. At its start that golden asks GET /api/diag/job; with a run for this machine it fetches the
// agent (GET /broom-diag.py — scripts/broom-diag.py, always the server's own copy, so the golden needs no change when
// the agent does) and runs it: RAM (the kernel's early test, then under load), inventory, CPU, temperatures, the
// hardware-error log, the graphics card (driver, memory, load), the network link to this server (speed agreed on,
// echo requests every 10 ms on a quiet line and while its disk here is read and written).
// Nothing is kept on the PC: every result, reading and kernel message is sent the moment it exists
// (POST /api/diag/event, one JSON object a line) and written to the run's file at once, so a PC that hangs, restarts
// or dies in a test leaves everything up to that moment — the last line says what it was doing.
// Files: <home>/diag/<id>.json (the run) + <id>.jsonl (its events, as received, with the server's time).
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::LazyLock;

use crate::SharedState;
use crate::api::{ApiError, bad, ise};
use crate::db::Machine;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/diag", get(list))
        .route("/api/diag/golden", post(set_golden))
        .route("/api/diag/start", post(start))
        .route("/api/diag/batch", post(batch))
        .route("/api/diag/cancel", post(cancel))
        .route("/api/diag/delete", post(delete))
        .route("/api/diag/run", get(run))
        .route("/api/diag/log", get(log))
        .route("/api/diag/job", get(job))
        .route("/api/diag/event", post(event))
        .route("/boot/diag", get(boot))
        .route("/broom-diag.py", get(agent))
        .route("/broom-diag.sh", get(setup))
}

/// The Linux golden that holds the test tools ("" = none chosen yet).
const GOLDEN_KEY: &str = "diag_golden";
/// A run nobody started on the PC is dropped after this long.
const WAIT_S: u64 = 24 * 3600;
/// A PC that restarts by itself this many times during one run is not sent into the tests again.
const MAX_BOOTS: u32 = 4;
/// Runs kept (the oldest finished ones go first).
const KEEP: usize = 300;
/// One request of events: a few lines normally, a tool's whole output at most.
const EVENT_MAX: usize = 512 << 10;
/// A run's file stops growing here (a tool gone wild must not fill the server's disk).
const LOG_MAX: u64 = 256 << 20;
/// No event for this long from a running test = contact lost (the agent sends readings every few seconds).
pub(crate) const SILENT_S: u64 = 90;
/// A running test silent for its whole length and this much more is over: the PC hung or was switched off.
const LOST_S: u64 = 3600;
/// A machine keeps its disk on the diagnostics golden this long after its run ended: it is still shutting down on it.
const GRACE_S: u64 = 600;
/// A PC woken for a check of several PCs has this long to start into its run. One that did not answer the wake-up is
/// let go: whoever turns it on later gets its normal boot, not half an hour of tests.
pub(crate) const BATCH_WAIT_S: u64 = 600;
/// PCs in one check of several.
const BATCH_MAX: usize = 200;

pub(crate) const PROFILES: [(&str, u32); 3] = [("quick", 10), ("standard", 30), ("long", 120)];
pub(crate) const TESTS: [&str; 4] = ["ram", "cpu", "gpu", "net"];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Run {
    /// Also what the PC proves itself with (32 hex, random).
    pub id: String,
    pub machine: i64,
    pub mac: String,
    /// The machine's name when the run was started (it may be renamed or deleted later).
    pub name: String,
    pub golden: String,
    /// Minutes of load in all (shared between the tests chosen).
    pub minutes: u32,
    pub tests: Vec<String>,
    /// What the PC does when the run is over: "restart" (into its normal boot) or "off".
    pub after: String,
    pub created: u64,
    /// "waiting" (for the PC to start) | "running" | "done" | "cancelled" | "failed" (it kept restarting, or went
    /// silent for good).
    pub state: String,
    pub started: Option<u64>,
    pub ended: Option<u64>,
    /// Times the PC started into this run: more than one = it restarted during the tests.
    pub boots: u32,
    pub events: u64,
    /// When the last event came in.
    pub last: Option<u64>,
    /// The agent's verdict ("pass" / "fail" / "warn"), once it has one.
    pub result: Option<String>,
    /// One line: what failed, or the peaks.
    pub summary: Option<String>,
    /// What it was doing at its last event (the test's name).
    pub at: Option<String>,
    /// Its disk on the diagnostics golden (what the tests wrote there) has been deleted.
    #[serde(default)]
    pub swept: bool,
    /// The check of several PCs it was started with (the same id in each of its runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    /// A waiting run is let go at this time (a PC woken for a check of several that did not start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// The highest CPU and graphics-card temperatures of the whole run, from its verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_peak: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_peak: Option<f64>,
}

impl Run {
    fn active(&self) -> bool {
        self.state == "waiting" || self.state == "running"
    }
}

fn dir() -> PathBuf {
    crate::home().join("diag")
}

/// Every run, newest first: read once, then kept here (the files are the truth after a restart).
static RUNS: LazyLock<Mutex<Option<Vec<Run>>>> = LazyLock::new(Default::default);
/// One writer at a time per file is enough: events of a run come from one PC, in order.
static WRITE: LazyLock<Mutex<()>> = LazyLock::new(Default::default);

fn load() -> Vec<Run> {
    let mut v: Vec<Run> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect();
    v.sort_by_key(|a| std::cmp::Reverse(a.created));
    v
}

fn with<T>(f: impl FnOnce(&mut Vec<Run>) -> T) -> T {
    let mut g = RUNS.lock();
    f(g.get_or_insert_with(load))
}

fn save(r: &Run) -> Result<(), String> {
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let p = dir().join(format!("{}.json", r.id));
    let tmp = p.with_extension("json.new");
    let body = serde_json::to_vec(r).map_err(|e| e.to_string())?;
    // On the disk like the events themselves: a server that loses power keeps the run its lines belong to.
    std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(&body).and_then(|_| f.sync_data()))
        .and_then(|_| std::fs::rename(&tmp, &p))
        .map_err(|e| format!("{}: {e}", p.display()))
}

/// A run id as the PC sends it back: 32 hex, nothing else (it names a file).
fn id_ok(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn golden(st: &SharedState) -> String {
    st.db.get_config(GOLDEN_KEY, "")
}

/// Runs that waited too long or went silent are ended, and only the newest KEEP stay.
fn tidy(runs: &mut Vec<Run>, now: u64) {
    for r in runs.iter_mut() {
        let heard = r.last.or(r.started).unwrap_or(r.created);
        if r.state == "running" && now.saturating_sub(heard) > u64::from(r.minutes) * 60 + LOST_S {
            r.state = "failed".into();
            r.ended = Some(now);
            r.result = Some("fail".into());
            r.summary = Some(format!(
                "nothing more came from the PC{}",
                r.at.as_deref()
                    .map(|a| format!(" (last in: {a})"))
                    .unwrap_or_default()
            ));
            tracing::info!("diagnostics: run for {} ended: contact lost", r.name);
            let _ = save(r);
            continue;
        }
        if r.state != "waiting" {
            continue;
        }
        let why = if r.until.is_some_and(|u| now > u) {
            "the PC did not start (no answer to the wake-up)"
        } else if now.saturating_sub(r.created) > WAIT_S {
            "the PC was not started within a day"
        } else {
            continue;
        };
        r.state = "cancelled".into();
        r.ended = Some(now);
        r.summary = Some(why.into());
        tracing::info!("diagnostics: run for {} let go: {why}", r.name);
        let _ = save(r);
    }
    while runs.len() > KEEP {
        let Some(i) = runs.iter().rposition(|r| !r.active()) else {
            break;
        };
        let r = runs.remove(i);
        for ext in ["json", "jsonl"] {
            let _ = std::fs::remove_file(dir().join(format!("{}.{ext}", r.id)));
        }
    }
}

/// Machine `id` was deleted: its run is over (a machine registered later can get the same id).
pub(crate) fn forget_machine(id: i64) {
    let now = crate::now_secs();
    with(|runs| {
        for r in runs.iter_mut().filter(|r| r.machine == id && r.active()) {
            r.state = "cancelled".into();
            r.ended = Some(now);
            r.summary = Some("the machine was deleted".into());
            let _ = save(r);
        }
    });
}

/// The run machine `id` is in, if any.
pub(crate) fn active_for(id: i64) -> Option<Run> {
    let now = crate::now_secs();
    with(|runs| {
        tidy(runs, now);
        runs.iter().find(|r| r.machine == id && r.active()).cloned()
    })
}

/// Machine `m` boots golden `g` for its diagnostics run (diskless.rs: such a boot is not a machine's first boot on a
/// golden version — no name to set, no base to keep).
pub(crate) fn runs_on(m: &Machine, g: &str) -> bool {
    active_for(m.id).is_some_and(|r| r.golden == g)
}

/// The machines with a disk on golden `g` for a run: waiting, going on, or just over (diskless.rs targets_of).
pub(crate) fn machines_on(g: &str) -> Vec<i64> {
    let now = crate::now_secs();
    with(|runs| {
        runs.iter()
            .filter(|r| r.golden == g && (r.active() || !r.swept && just_over(r, now)))
            .map(|r| r.machine)
            .collect()
    })
}

fn just_over(r: &Run, now: u64) -> bool {
    r.ended.is_some_and(|e| now.saturating_sub(e) < GRACE_S)
}

/// Every minute (main.rs, with the goldens' sync): what a finished run's tests wrote to the machine's disk on the
/// diagnostics golden is deleted once the machine is off it. Blocking.
pub(crate) fn sweep(st: &SharedState) {
    let now = crate::now_secs();
    with(|runs| tidy(runs, now));
    let due: Vec<Run> = with(|runs| {
        runs.iter()
            .filter(|r| !r.active() && !r.swept && !just_over(r, now))
            .cloned()
            .collect()
    });
    if due.is_empty() {
        return;
    }
    let all = st.db.machines().unwrap_or_default();
    let goldens = crate::diskless::goldens(st);
    for r in due {
        // Another run of this machine on the same golden, or the golden is its own (a group's): the disk is in use.
        let busy = with(|runs| {
            runs.iter().any(|x| {
                x.id != r.id && x.machine == r.machine && x.golden == r.golden && x.active()
            })
        }) || goldens.iter().any(|g| {
            g.name == r.golden
                && crate::diskless::machines_of(g, &all)
                    .iter()
                    .any(|m| m.id == r.machine)
        });
        let gone = busy
            || !goldens.iter().any(|g| g.name == r.golden)
            || match crate::iscsi::diskless_forget(&r.golden, &r.mac) {
                Ok(()) => true,
                Err(e) => {
                    // Still connected (it did not restart yet): tried again next minute, for a day.
                    tracing::debug!("diagnostics: {}'s test disk kept for now: {e}", r.name);
                    r.ended.is_some_and(|e| now.saturating_sub(e) > WAIT_S)
                }
            };
        if gone {
            with(|runs| {
                if let Some(x) = runs.iter_mut().find(|x| x.id == r.id) {
                    x.swept = true;
                    let _ = save(x);
                }
            });
        }
    }
}

/// What machine `m` boots while a run waits for it or goes on: the diagnostics golden (boot.rs, before everything
/// else of its group; with the boot menu on the PCs it is the menu's default).
pub(crate) fn menu_entry(m: &Machine) -> Option<crate::diskless::MenuEntry> {
    let r = active_for(m.id)?;
    Some(crate::diskless::MenuEntry {
        text: "Diagnostics of this PC (started in the web admin)".into(),
        chain: format!("/boot/diag?run={}", r.id),
        default: true,
    })
}

// ---------- the web admin ----------

/// GET /api/diag — the golden, the Linux goldens it can be, and every run (newest first).
async fn list(State(st): State<SharedState>) -> Json<serde_json::Value> {
    let now = crate::now_secs();
    let runs = with(|runs| {
        tidy(runs, now);
        runs.clone()
    });
    let linux: Vec<_> = crate::diskless::goldens(&st)
        .into_iter()
        .filter(|g| g.os == "linux")
        .map(|g| serde_json::json!({"name": g.name, "groups": g.groups}))
        .collect();
    Json(serde_json::json!({
        "golden": golden(&st), "goldens": linux, "runs": runs, "now": now, "silent_s": SILENT_S,
        "batch_wait_s": BATCH_WAIT_S,
        "profiles": PROFILES.iter().map(|(n, m)| serde_json::json!({"name": n, "minutes": m})).collect::<Vec<_>>(),
        "tests": TESTS, "server": st.db.get_config("dhcp_server_ip", ""),
    }))
}

#[derive(Deserialize)]
struct GoldenBody {
    name: String,
}

/// POST /api/diag/golden {name} — the Linux golden the runs boot ("" = none).
async fn set_golden(
    State(st): State<SharedState>,
    Json(b): Json<GoldenBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !b.name.is_empty()
        && !crate::diskless::goldens(&st)
            .iter()
            .any(|g| g.name == b.name && g.os == "linux")
    {
        return Err(bad(format!("{} is not a Linux golden", b.name)));
    }
    st.db.set_config(GOLDEN_KEY, &b.name).map_err(ise)?;
    tracing::info!(
        "diagnostics: golden {}",
        if b.name.is_empty() { "(none)" } else { &b.name }
    );
    Ok(Json(serde_json::json!({"ok": true})))
}

#[derive(Deserialize)]
struct StartBody {
    machine: i64,
    minutes: Option<u32>,
    tests: Option<Vec<String>>,
    after: Option<String>,
}

/// What a run does, checked: (minutes, tests in their fixed order, after).
fn plan(
    minutes: Option<u32>,
    tests: Option<Vec<String>>,
    after: Option<&str>,
) -> Result<(u32, Vec<String>, &'static str), ApiError> {
    let tests: Vec<String> = match tests {
        Some(t) if !t.is_empty() => {
            if let Some(x) = t.iter().find(|x| !TESTS.contains(&x.as_str())) {
                return Err(bad(format!("unknown test: {x}")));
            }
            TESTS
                .iter()
                .filter(|x| t.iter().any(|y| y == *x))
                .map(|x| x.to_string())
                .collect()
        }
        _ => TESTS.iter().map(|x| x.to_string()).collect(),
    };
    let after = match after {
        None | Some("restart") => "restart",
        Some("off") => "off",
        Some(x) => return Err(bad(format!("after: restart or off, not {x}"))),
    };
    Ok((
        minutes.unwrap_or(PROFILES[1].1).clamp(1, 24 * 60),
        tests,
        after,
    ))
}

/// The diagnostics golden, chosen and still a Linux golden.
fn chosen(st: &SharedState) -> Result<crate::diskless::Golden, ApiError> {
    let g = golden(st);
    crate::diskless::goldens(st)
        .into_iter()
        .find(|x| x.name == g && x.os == "linux")
        .ok_or_else(|| {
            bad("choose the diagnostics golden first (a Linux golden with the tools set up)")
        })
}

/// Why machine `m` cannot be given a run now, if it cannot.
fn unfit(gold: &crate::diskless::Golden, m: &Machine) -> Option<String> {
    // Its disk on the golden answers only the machine's own address.
    if m.ip.as_deref().is_none_or(str::is_empty) {
        return Some("it has no fixed IP: give it one first (Devices page)".into());
    }
    if gold.maint == Some(m.id) {
        return Some(
            "it is the diagnostics golden's maintenance machine: end that session first".into(),
        );
    }
    if active_for(m.id).is_some() {
        return Some("a run for it is waiting or going on: cancel it first".into());
    }
    None
}

/// A waiting run for `m`, saved and listed.
fn new_run(
    gold: &crate::diskless::Golden,
    m: &Machine,
    (minutes, tests, after): &(u32, Vec<String>, &'static str),
    batch: Option<(&str, u64)>,
) -> Result<Run, ApiError> {
    let r = Run {
        id: crate::auth::random_token(),
        machine: m.id,
        mac: m.mac.clone(),
        name: crate::machines::who(m),
        golden: gold.name.clone(),
        minutes: *minutes,
        tests: tests.clone(),
        after: after.to_string(),
        created: crate::now_secs(),
        state: "waiting".into(),
        started: None,
        ended: None,
        boots: 0,
        events: 0,
        last: None,
        result: None,
        summary: None,
        at: None,
        swept: false,
        batch: batch.map(|b| b.0.to_string()),
        until: batch.map(|b| b.1),
        cpu_peak: None,
        gpu_peak: None,
    };
    save(&r).map_err(ise)?;
    with(|runs| runs.insert(0, r.clone()));
    Ok(r)
}

/// The machines' disks on the diagnostics golden, there before they ask to boot.
async fn disks(st: &SharedState) -> Result<(), ApiError> {
    let st2 = st.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || crate::diskless::sync(&st2))
        .await
        .map_err(ise)?
    {
        tracing::warn!("diagnostics: the goldens were not updated for the run: {e}");
    }
    Ok(())
}

/// POST /api/diag/start {machine, minutes, tests, after} — a run for that machine: its next start is the tests.
async fn start(
    State(st): State<SharedState>,
    Json(b): Json<StartBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let gold = chosen(&st)?;
    let all = st.db.machines().map_err(ise)?;
    let m = all
        .iter()
        .find(|m| m.id == b.machine)
        .ok_or_else(|| bad("no such machine"))?;
    if let Some(why) = unfit(&gold, m) {
        return Err(bad(format!("{}: {why}", crate::machines::who(m))));
    }
    let p = plan(b.minutes, b.tests, b.after.as_deref())?;
    let r = new_run(&gold, m, &p, None)?;
    tracing::info!(
        "diagnostics: run for {} ({} min: {}) - its next start is the tests",
        r.name,
        r.minutes,
        r.tests.join(", ")
    );
    disks(&st).await?;
    Ok(Json(serde_json::json!({"ok": true, "id": r.id})))
}

#[derive(Deserialize)]
struct BatchBody {
    machines: Vec<i64>,
    minutes: Option<u32>,
    tests: Option<Vec<String>>,
    after: Option<String>,
}

/// POST /api/diag/batch {machines, minutes, tests, after} — a routine check: the same run for several PCs at once.
/// A PC that is on is skipped (nobody is thrown out of a game); the others get their run and are woken. One that
/// does not start within BATCH_WAIT_S is let go. Answer: the check's id, who was started, who was skipped and why.
async fn batch(
    State(st): State<SharedState>,
    Json(b): Json<BatchBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let gold = chosen(&st)?;
    let p = plan(b.minutes, b.tests, b.after.as_deref())?;
    let mut ids = b.machines.clone();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() || ids.len() > BATCH_MAX {
        return Err(bad(format!("choose 1 to {BATCH_MAX} PCs")));
    }
    let all = st.db.machines().map_err(ise)?;
    let mut chosen: Vec<Machine> = Vec::new();
    for id in &ids {
        chosen.push(
            all.iter()
                .find(|m| m.id == *id)
                .cloned()
                .ok_or_else(|| bad(format!("no such machine: {id}")))?,
        );
    }
    // On = its Remote agent is connected, it answers a ping, or it network-booted a moment ago (monitor.rs: the
    // Machines page's own idea of "on"). All asked at once: an off PC costs one ping wait, not one each.
    let mut set = tokio::task::JoinSet::new();
    for m in &chosen {
        let (id, mac, ip) = (m.id, m.mac.clone(), m.ip.clone());
        let booting = crate::monitor::booting(&st, &mac);
        set.spawn(async move {
            let on = booting
                || crate::vnc::connected(&mac)
                || match ip.filter(|ip| !ip.is_empty()) {
                    Some(ip) => tokio::task::spawn_blocking(move || crate::monitor::ping(&ip))
                        .await
                        .unwrap_or(false),
                    None => false,
                };
            (id, on)
        });
    }
    let mut on = std::collections::HashSet::new();
    while let Some(r) = set.join_next().await {
        if let Ok((id, true)) = r {
            on.insert(id);
        }
    }
    let id = crate::auth::random_token();
    let until = crate::now_secs() + BATCH_WAIT_S;
    let (mut started, mut skipped) = (Vec::new(), Vec::new());
    for m in &chosen {
        let why = if on.contains(&m.id) {
            Some("it is on".to_string())
        } else {
            unfit(&gold, m)
        };
        match why {
            Some(why) => {
                skipped.push(serde_json::json!({"name": crate::machines::who(m), "why": why}))
            }
            None => started.push(new_run(&gold, m, &p, Some((&id, until)))?),
        }
    }
    tracing::info!(
        "diagnostics: check of {} PCs ({} min: {}): {} started and woken, {} skipped",
        chosen.len(),
        p.0,
        p.1.join(", "),
        started.len(),
        skipped.len()
    );
    if !started.is_empty() {
        disks(&st).await?;
        // Twice, a moment apart: a wake-up packet is a single broadcast frame, and one can be lost.
        for round in 0..2 {
            if round > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            for r in &started {
                if let Err(e) = crate::wol::wake(&*st.db, &r.mac) {
                    tracing::warn!("diagnostics: wake-up of {} not sent: {e}", r.name);
                }
            }
        }
    }
    Ok(Json(serde_json::json!({
        "ok": true, "batch": id, "wait_s": BATCH_WAIT_S,
        "started": started.iter().map(|r| serde_json::json!({"id": r.id, "name": r.name})).collect::<Vec<_>>(),
        "skipped": skipped,
    })))
}

#[derive(Deserialize)]
struct IdBody {
    id: String,
}

/// POST /api/diag/cancel {id} — the run is over: the machine's next start is its normal one. A PC in the tests is
/// refused at its next event (every few seconds), stops and restarts or turns off, as the run was set.
async fn cancel(Json(b): Json<IdBody>) -> Result<Json<serde_json::Value>, ApiError> {
    let now = crate::now_secs();
    with(|runs| {
        let r = runs
            .iter_mut()
            .find(|r| r.id == b.id && r.active())
            .ok_or_else(|| bad("no such run waiting or going on"))?;
        r.state = "cancelled".into();
        r.ended = Some(now);
        tracing::info!("diagnostics: run for {} cancelled", r.name);
        save(r).map_err(ise)
    })?;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// POST /api/diag/delete {id} — a finished run and its report, gone.
async fn delete(Json(b): Json<IdBody>) -> Result<Json<serde_json::Value>, ApiError> {
    with(|runs| {
        let i = runs
            .iter()
            .position(|r| r.id == b.id && !r.active())
            .ok_or_else(|| bad("no such finished run"))?;
        let r = runs.remove(i);
        for ext in ["json", "jsonl"] {
            let _ = std::fs::remove_file(dir().join(format!("{}.{ext}", r.id)));
        }
        Ok::<_, ApiError>(())
    })?;
    Ok(Json(serde_json::json!({"ok": true})))
}

fn find(id: &str) -> Result<Run, ApiError> {
    if !id_ok(id) {
        return Err(bad("bad run id"));
    }
    with(|runs| runs.iter().find(|r| r.id == id).cloned())
        .ok_or((StatusCode::NOT_FOUND, "no such run".to_string()))
}

#[derive(Deserialize)]
struct RunQuery {
    id: String,
    /// Events from this line on (the page asks for what it does not have yet).
    from: Option<usize>,
}

/// At most this many events an answer (a long run has tens of thousands of readings).
const PAGE: usize = 4000;

/// GET /api/diag/run?id=&from= — the run and its events from line `from` on.
async fn run(Query(q): Query<RunQuery>) -> Result<Json<serde_json::Value>, ApiError> {
    let r = find(&q.id)?;
    let from = q.from.unwrap_or(0);
    let text = tokio::task::spawn_blocking(move || {
        std::fs::read_to_string(dir().join(format!("{}.jsonl", r.id))).unwrap_or_default()
    })
    .await
    .map_err(ise)?;
    let ev: Vec<serde_json::Value> = text
        .lines()
        .skip(from)
        .take(PAGE)
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let total = text.lines().count();
    Ok(Json(serde_json::json!({
        "run": find(&q.id)?, "from": from, "events": ev, "total": total, "now": crate::now_secs(),
    })))
}

/// GET /api/diag/log?id= — the run's events as received (JSON lines), to keep or send on.
async fn log(Query(q): Query<RunQuery>) -> Result<Response, ApiError> {
    let r = find(&q.id)?;
    let body = tokio::fs::read(dir().join(format!("{}.jsonl", r.id)))
        .await
        .unwrap_or_default();
    let name: String = r
        .name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-ndjson".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"diagnostics-{name}-{}.jsonl\"",
                    r.created
                ),
            ),
        ],
        body,
    )
        .into_response())
}

// ---------- the PC ----------

/// The machine asking from `peer`, at its fixed IP with its MAC behind it (as diskless.rs asks of a booting machine).
fn asking(st: &SharedState, peer: &str) -> Result<Machine, ApiError> {
    let m = crate::machines::machine_at(st, peer).ok_or((
        StatusCode::NOT_FOUND,
        "not a registered machine".to_string(),
    ))?;
    crate::diskless::is_machine(&m, peer).map_err(|e| (StatusCode::FORBIDDEN, e))?;
    Ok(m)
}

/// GET /api/diag/job (public: the diagnostics golden, at its start) — this machine's run as KEY=value lines, and the
/// start counted; 204 with none (the golden then just stays up: its maintenance machine, or a boot by hand).
async fn job(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
) -> Result<Response, ApiError> {
    let peer = peer.ip().to_canonical().to_string();
    let st2 = st.clone();
    let m = tokio::task::spawn_blocking(move || asking(&st2, &peer))
        .await
        .map_err(ise)??;
    let now = crate::now_secs();
    let r = with(|runs| {
        let r = runs.iter_mut().find(|r| r.machine == m.id && r.active())?;
        r.boots += 1;
        if r.boots > MAX_BOOTS {
            r.state = "failed".into();
            r.ended = Some(now);
            r.result = Some("fail".into());
            r.summary = Some(format!(
                "the PC restarted by itself {} times during the tests{}",
                r.boots - 1,
                r.at.as_deref()
                    .map(|a| format!(" (last in: {a})"))
                    .unwrap_or_default()
            ));
        } else {
            r.state = "running".into();
            r.started.get_or_insert(now);
        }
        let _ = save(r);
        Some(r.clone())
    });
    let Some(r) = r.filter(|r| r.active()) else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    tracing::info!(
        "diagnostics: {} started into its run{}",
        r.name,
        if r.boots > 1 {
            format!(" again (start {}: it restarted during the tests)", r.boots)
        } else {
            String::new()
        }
    );
    Ok((
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!(
            "RUN={}\nMINUTES={}\nTESTS={}\nAFTER={}\nBOOT={}\nSERVER={}\n",
            r.id,
            r.minutes,
            r.tests.join(","),
            r.after,
            r.boots,
            st.db.get_config("dhcp_server_ip", "")
        ),
    )
        .into_response())
}

#[derive(Deserialize)]
struct EventQuery {
    run: String,
}

/// POST /api/diag/event?run=<id> (public: the id is the run's secret, and it must come from the run's machine) —
/// one JSON object a line, appended to the run's file at once with the server's time. `{"t":"done","result":…,
/// "summary":…}` ends the run; `"at"` names what the PC is doing.
async fn event(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(q): Query<EventQuery>,
    body: axum::body::Bytes,
) -> Result<StatusCode, ApiError> {
    if body.len() > EVENT_MAX {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "too much at once".into()));
    }
    let r = find(&q.run)?;
    if r.state != "running" {
        return Err((StatusCode::GONE, format!("this run is {}", r.state)));
    }
    let peer = peer.ip().to_canonical().to_string();
    if crate::machines::machine_at(&st, &peer).map(|m| m.id) != Some(r.machine) {
        return Err((StatusCode::FORBIDDEN, "not this run's machine".into()));
    }
    let now = crate::now_secs();
    let (mut n, mut at, mut done, mut peaks) = (0u64, None, None, (None, None));
    let mut out = Vec::with_capacity(body.len() + 64);
    for l in body.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        // Kept as sent when it is a JSON object (with our time put in); anything else is kept as text.
        let v = match serde_json::from_slice::<serde_json::Value>(l) {
            Ok(serde_json::Value::Object(mut o)) => {
                o.insert("srv".into(), now.into());
                serde_json::Value::Object(o)
            }
            _ => serde_json::json!({"srv": now, "t": "text", "text": String::from_utf8_lossy(l)}),
        };
        if let Some(a) = v.get("at").and_then(|a| a.as_str()) {
            at = Some(a.chars().take(80).collect::<String>());
        }
        if v.get("t").and_then(|t| t.as_str()) == Some("done") {
            let peak = |k: &str| {
                v.get("peaks")
                    .and_then(|p| p.get(k))
                    .and_then(|x| x.as_f64())
            };
            peaks = (peak("CPU"), peak("GPU"));
            done = Some((
                v.get("result")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                v.get("summary")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
            ));
        }
        serde_json::to_writer(&mut out, &v).map_err(ise)?;
        out.push(b'\n');
        n += 1;
    }
    let id = r.id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _one = WRITE.lock();
        std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
        let p = dir().join(format!("{id}.jsonl"));
        if std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0) > LOG_MAX {
            return Err("this run's report is full".into());
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        f.write_all(&out).map_err(|e| e.to_string())?;
        // On the disk before the PC is told "taken": the PC may be gone the next moment, the server too.
        f.sync_data().map_err(|e| e.to_string())
    })
    .await
    .map_err(ise)?
    .map_err(ise)?;
    with(|runs| {
        if let Some(r) = runs.iter_mut().find(|x| x.id == q.run) {
            r.events += n;
            r.last = Some(now);
            if at.is_some() {
                r.at = at;
            }
            if let Some((res, sum)) = done {
                r.state = "done".into();
                r.ended = Some(now);
                r.result = Some(res).filter(|s| ["pass", "fail", "warn"].contains(&s.as_str()));
                r.summary =
                    Some(sum.chars().take(400).collect()).filter(|s: &String| !s.is_empty());
                (r.cpu_peak, r.gpu_peak) = peaks;
                tracing::info!(
                    "diagnostics: {} finished: {} {}",
                    r.name,
                    r.result.as_deref().unwrap_or("no verdict"),
                    r.summary.as_deref().unwrap_or("")
                );
            }
            let _ = save(r);
        }
    });
    Ok(StatusCode::NO_CONTENT)
}

/// GET /boot/diag?run=&mac=&ip= (public: iPXE) — the run's machine boots the diagnostics golden, diskless.
async fn boot(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let peer = peer.ip().to_canonical().to_string();
    let run = q.get("run").cloned().unwrap_or_default();
    let text =
        |s: String| ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], s).into_response();
    let st2 = st.clone();
    let gw = q
        .get("gw")
        .and_then(|g| g.trim().parse::<std::net::Ipv4Addr>().ok())
        .map(|g| g.to_string());
    let r = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let m = crate::machines::machine_at(&st2, &peer).ok_or("not a registered machine")?;
        let r = active_for(m.id)
            .filter(|r| r.id == run)
            .ok_or("no diagnostics run waits for this PC")?;
        if !crate::boot::handed(&st2, &m.mac, &format!("/boot/diag?run={}", r.id)) {
            return Err("the server did not select that for this PC".into());
        }
        st2.saw_pxe(&m.mac, Some(&peer));
        crate::diskless::boot_diskless(&st2, &r.golden, &m, &peer, gw.as_deref())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match r {
        Ok(s) => text(s),
        Err(e) => {
            tracing::warn!("diagnostics boot refused: {e}");
            let e: String = e
                .chars()
                .filter(|c| c.is_ascii() && *c != '$' && *c != '\n')
                .collect();
            text(format!(
                "#!ipxe\necho {e}\nsleep 10 ||\nchain --autofree --replace /boot.ipxe?mac=${{net0/mac}}&ip=${{net0/ip}}\n"
            ))
        }
    }
}

/// GET /broom-diag.py — the agent, as this server has it.
async fn agent() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/x-python; charset=utf-8")],
        crate::assets::text("scripts/broom-diag.py"),
    )
}

/// GET /broom-diag.sh — what a Linux golden needs to be the diagnostics golden (run in a maintenance session:
/// `curl -fsS http://<server>/broom-diag.sh | sudo sh`).
async fn setup(State(st): State<SharedState>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
        crate::assets::text("scripts/broom-diag.sh")
            .replace("__SERVER__", &st.db.get_config("dhcp_server_ip", "")),
    )
}

#[cfg(test)]
#[path = "../tests/unit/diag.rs"]
mod tests;
