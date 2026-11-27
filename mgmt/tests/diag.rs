// Hardware diagnostics of a PC, as the web admin and the PC do it: a run is started for a machine, its next network
// boot is the diagnostics golden (and only its own), the golden asks for its job, and every line the PC sends is on
// the server's disk before the PC is answered — a server killed the next moment, or a PC that never speaks again,
// loses nothing that was sent. The run ends with the PC's verdict; the machine's boot is its normal one again.
mod common;

use common::clients::{Http, Iscsi};
use common::*;
use serde_json::json;

#[test]
fn a_run_is_kept_line_by_line() {
    sandbox("a_run_is_kept_line_by_line", || {
        let home = Home::new("diag");
        let srv = Server::start(&home);
        let h = admin(&home);
        configure_network(&h);
        let pcs = add_pcs(2);
        let ids: Vec<i64> = pcs
            .iter()
            .map(|pc| {
                let r = h.post(
                    "/api/machines",
                    &json!({"mac": pc.mac, "ip": pc.ip.to_string(), "hostname": pc.name}),
                );
                assert_eq!(r.status, 200, "add {}: {}", pc.name, r.text());
                r.json()["id"].as_i64().unwrap()
            })
            .collect();
        let post = |path: &str, body: serde_json::Value| {
            let r = h.post(path, &body);
            assert_eq!(r.status, 200, "{path}: {}", r.text());
            r.json()
        };
        post("/api/groups/create", json!({"name": "room"}));
        post("/api/groups/set", json!({"name": "room", "machines": ids}));
        // The room's own golden, and the diagnostics golden: in no group (no PC boots it as its own).
        for (name, os, groups) in [("w11", "windows", vec!["room"]), ("tools", "linux", vec![])] {
            let img = home.0.join(format!("goldens/{name}/golden.img"));
            std::fs::create_dir_all(img.parent().unwrap()).unwrap();
            std::fs::write(&img, pattern(1 << 20, 3)).unwrap();
            post(
                "/api/diskless/golden",
                json!({"name": name, "os": os, "size_gb": 16, "groups": groups}),
            );
        }
        let (pc, other) = (&pcs[0], &pcs[1]);
        let (me, them) = (Http::pc(pc.ip), Http::pc(other.ip));
        let menu = |p: &Pc| {
            Http::pc(p.ip)
                .get(&format!("/boot.ipxe?mac={}&ip={}", p.mac, p.ip))
                .text()
        };

        // The web admin's part is behind the sign-in; the PC's part is not (it has no account).
        let anon = Http::new();
        assert_eq!(anon.get("/api/diag").status, 401);
        assert_eq!(
            anon.post("/api/diag/start", &json!({"machine": ids[0]}))
                .status,
            401
        );
        assert_eq!(anon.get("/broom-diag.py").status, 200);
        let setup = anon.get("/broom-diag.sh").text();
        assert!(
            setup.contains(SRV) && !setup.contains("__SERVER__"),
            "the setup script names this server"
        );

        // No golden chosen: no run. A Windows golden cannot be it.
        let r = h.post("/api/diag/start", &json!({"machine": ids[0]}));
        assert_eq!(r.status, 400, "{}", r.text());
        assert_eq!(
            h.post("/api/diag/golden", &json!({"name": "w11"})).status,
            400
        );
        post("/api/diag/golden", json!({"name": "tools"}));
        let d = h.get("/api/diag").json();
        assert_eq!(d["golden"], "tools");
        assert_eq!(d["goldens"].as_array().unwrap().len(), 1);

        // Nothing asked of this PC yet: the golden, started by hand, gets no job.
        assert_eq!(me.get("/api/diag/job").status, 204);
        assert!(!menu(pc).contains("/boot/diag"));

        // A run: unknown tests and endings are refused; one run a machine.
        for bad in [
            json!({"machine": ids[0], "tests": ["disk"]}),
            json!({"machine": ids[0], "after": "sleep"}),
            json!({"machine": 9999}),
        ] {
            assert_eq!(h.post("/api/diag/start", &bad).status, 400, "{bad}");
        }
        let run = post(
            "/api/diag/start",
            json!({"machine": ids[0], "minutes": 10, "tests": ["gpu", "ram"], "after": "off"}),
        )["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(run.len(), 32);
        assert_eq!(
            h.post("/api/diag/start", &json!({"machine": ids[0]}))
                .status,
            400,
            "a second run for the same machine"
        );
        let state = || {
            let d = h.get("/api/diag").json();
            d["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == run.as_str())
                .cloned()
                .unwrap()
        };
        assert_eq!(state()["state"], "waiting");

        // Its next start is the tests (the menu's default), for this PC only. The diagnostics golden itself is never
        // one of a PC's own boots: its group's golden stays the only one.
        let m = menu(pc);
        assert!(
            m.contains(&format!("/boot/diag?run={run}")),
            "the PC's menu: {m}"
        );
        assert!(!menu(other).contains("/boot/diag"), "another PC's menu");
        for p in [pc, other] {
            let m = menu(p);
            assert!(
                m.contains("/boot/diskless?golden=w11")
                    && !m.contains("/boot/diskless?golden=tools"),
                "{}: {m}",
                p.name
            );
        }
        // The other PC has no run: the diagnostics golden is not for it, asked for by hand either.
        let by_hand = them
            .get(&format!(
                "/boot/diskless?golden=tools&mac={}&ip={}",
                other.mac, other.ip
            ))
            .text();
        assert!(!by_hand.contains("iscsi:"), "{by_hand}");
        let boot = |by: &Http, p: &Pc| {
            by.get(&format!("/boot/diag?run={run}&mac={}&ip={}", p.mac, p.ip))
                .text()
        };
        let script = boot(&me, pc);
        assert!(
            script.contains("echo Booting tools from the server (diskless)")
                && script.contains("iscsi:"),
            "the diagnostics golden, diskless: {script}"
        );
        let refused = boot(&them, other);
        assert!(
            refused.contains("no diagnostics run waits for this PC") && !refused.contains("iscsi:"),
            "another PC with the run's id: {refused}"
        );

        // The golden asks for its job: the run's settings; the start is counted.
        assert_eq!(them.get("/api/diag/job").status, 204);
        let job = me.get("/api/diag/job").text();
        for want in [
            format!("RUN={run}\n"),
            "MINUTES=10\n".into(),
            "TESTS=ram,gpu\n".into(),
            "AFTER=off\n".into(),
            "BOOT=1\n".into(),
            format!("SERVER={SRV}\n"),
        ] {
            assert!(job.contains(&want), "{want:?} in {job}");
        }
        assert_eq!(state()["state"], "running");
        // On its disk (iSCSI, as iPXE and then the golden's own initiator log in), the golden is told that this is no
        // machine's first boot: nothing to set up, no restart.
        let _disk = Iscsi::login_from(pc.ip, &iqn_of(&script)).expect("the PC's disk for the run");
        let role = me.get("/api/diskless/client").json();
        assert_eq!(
            (role["role"].as_str(), role["first"].as_bool()),
            (Some("diag"), Some(false)),
            "{role}"
        );

        // Events: one JSON object a line, from the run's machine only, kept with the server's time.
        let send = |by: &Http, lines: &str| {
            by.request(
                "POST",
                &format!("/api/diag/event?run={run}"),
                &[],
                lines.as_bytes(),
            )
            .status
        };
        assert_eq!(send(&them, "{\"t\":\"x\"}\n"), 403, "another PC");
        assert_eq!(
            me.request("POST", "/api/diag/event?run=nope", &[], b"{}\n")
                .status,
            400
        );
        assert_eq!(
            send(
                &me,
                "{\"t\":\"test\",\"name\":\"RAM under load\",\"state\":\"start\",\"at\":\"RAM under load\"}\n\
                 {\"t\":\"read\",\"cpu_c\":71}\nnot json\n"
            ),
            204
        );
        let got = h.get(&format!("/api/diag/run?id={run}")).json();
        let ev = got["events"].as_array().unwrap();
        assert_eq!((ev.len(), got["total"].as_u64()), (3, Some(3)), "{got}");
        assert_eq!(ev[0]["name"], "RAM under load");
        assert!(ev[1]["srv"].as_u64().unwrap() > 0 && ev[1]["cpu_c"] == 71);
        assert_eq!(
            (&ev[2]["t"], &ev[2]["text"]),
            (&json!("text"), &json!("not json"))
        );
        assert_eq!(
            (got["run"]["at"].as_str(), got["run"]["events"].as_u64()),
            (Some("RAM under load"), Some(3))
        );
        assert_eq!(
            h.get(&format!("/api/diag/run?id={run}&from=2")).json()["events"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "only what the page does not have yet"
        );

        // The server dies the moment after it took a line (SIGKILL: no time to write anything): the line, the run
        // and what the PC was doing are there when it is back, and the PC goes on sending.
        assert_eq!(
            send(
                &me,
                "{\"t\":\"kmsg\",\"text\":\"mce: [Hardware Error]\",\"at\":\"CPU under load\"}\n"
            ),
            204
        );
        srv.crash();
        let srv = Server::start(&home);
        let got = h.get(&format!("/api/diag/run?id={run}")).json();
        assert_eq!(got["total"], 4, "{got}");
        assert_eq!(got["events"][3]["text"], "mce: [Hardware Error]");
        assert_eq!(
            (got["run"]["state"].as_str(), got["run"]["at"].as_str()),
            (Some("running"), Some("CPU under load"))
        );
        assert!(menu(pc).contains(&format!("/boot/diag?run={run}")));
        assert_eq!(send(&me, "{\"t\":\"read\",\"cpu_c\":80}\n"), 204);

        // The PC restarts by itself during the tests (a fault does that): it comes back into the same run, told
        // which start this is; after too many the run is stopped and the PC boots normally again.
        assert!(me.get("/api/diag/job").text().contains("BOOT=2\n"));
        assert_eq!(state()["boots"], 2);

        // Its verdict ends the run: nothing more is taken, and its next start is its normal boot.
        assert_eq!(
            send(
                &me,
                "{\"t\":\"done\",\"result\":\"fail\",\"summary\":\"RAM under load: 3 errors\"}\n"
            ),
            204
        );
        let r = state();
        assert_eq!(
            (
                r["state"].as_str(),
                r["result"].as_str(),
                r["summary"].as_str()
            ),
            (Some("done"), Some("fail"), Some("RAM under load: 3 errors"))
        );
        assert_eq!(send(&me, "{\"t\":\"read\"}\n"), 410);
        assert_eq!(me.get("/api/diag/job").status, 204);
        assert!(!menu(pc).contains("/boot/diag"));
        let log = h.get(&format!("/api/diag/log?id={run}"));
        assert_eq!(
            log.text().lines().count(),
            6,
            "the whole report, as received"
        );
        assert!(
            log.header("content-disposition")
                .is_some_and(|d| d.contains("diagnostics-pc01-"))
        );

        // A PC that keeps restarting is not sent into the tests for ever.
        let again = post("/api/diag/start", json!({"machine": ids[0]}))["id"]
            .as_str()
            .unwrap()
            .to_string();
        for n in 1..=4 {
            assert!(
                me.get("/api/diag/job")
                    .text()
                    .contains(&format!("BOOT={n}\n")),
                "start {n}"
            );
        }
        assert_eq!(me.get("/api/diag/job").status, 204, "the fifth start");
        let d = h.get("/api/diag").json();
        let r = d["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == again.as_str())
            .unwrap();
        assert_eq!(
            (r["state"].as_str(), r["result"].as_str()),
            (Some("failed"), Some("fail")),
            "{r}"
        );
        assert!(!menu(pc).contains("/boot/diag"));

        // Cancel and delete: a waiting run can be cancelled, only a finished one deleted.
        let third = post("/api/diag/start", json!({"machine": ids[1]}))["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            h.post("/api/diag/delete", &json!({"id": third})).status,
            400
        );
        post("/api/diag/cancel", json!({"id": third}));
        assert!(!menu(other).contains("/boot/diag"));
        post("/api/diag/delete", json!({"id": third}));
        post("/api/diag/delete", json!({"id": run}));
        assert_eq!(h.get(&format!("/api/diag/run?id={run}")).status, 404);
        assert!(!home.0.join(format!("diag/{run}.jsonl")).exists());

        // With no boot menu on the PCs (Settings) the server sends the PC straight into its run, and answers the
        // run's boot only for what it handed out.
        post("/api/config/boot-menu", json!({"on": false}));
        let fourth = post("/api/diag/start", json!({"machine": ids[1]}))["id"]
            .as_str()
            .unwrap()
            .to_string();
        let by = |r: &str| {
            them.get(&format!(
                "/boot/diag?run={r}&mac={}&ip={}",
                other.mac, other.ip
            ))
            .text()
        };
        assert!(
            by(&fourth).contains("the server did not select that for this PC"),
            "before /boot.ipxe handed it out"
        );
        let m = menu(other);
        assert!(
            m.contains(&format!("chain /boot/diag?run={fourth}&mac=")) && !m.contains("choose"),
            "no menu, the run's boot: {m}"
        );
        assert!(by(&fourth).contains("iscsi:"));
        drop(srv);
    });
}
