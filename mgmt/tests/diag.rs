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

        // A set-up step of the room's own, kept on the server: the owner's to set, for Windows goldens only; a PC
        // gets it only while it builds its base, and only then is its output taken.
        let hook = |name: &str, script: &str| {
            h.post(
                "/api/diskless/hook",
                &json!({"name": name, "script": script}),
            )
        };
        assert_eq!(
            anon.post("/api/diskless/hook", &json!({"name": "w11", "script": "x"}))
                .status,
            401
        );
        assert_eq!(hook("nope", "x").status, 400, "no such golden");
        assert_eq!(hook("tools", "x").status, 400, "a Linux golden");
        assert_eq!(hook("w11", &"x".repeat(70_000)).status, 400, "too large");
        assert_eq!(hook("w11", "Write-Output 'hello'\r\n\r\n").status, 200);
        let kept = |name: &str| {
            let d = h.get("/api/diskless").json();
            let g = d["goldens"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["golden"]["name"] == name)
                .unwrap()
                .clone();
            g["hook"].as_str().unwrap().to_string()
        };
        assert_eq!(kept("w11"), "Write-Output 'hello'");
        assert_eq!(kept("tools"), "");

        // A golden's maintenance PC is told what the Diskless page chose for Windows, as its maintenance VM is: the
        // golden's "games drives before the logon" follows that choice in a PC's session too.
        post("/api/diskless/maint", json!({"name": "w11", "id": ids[1]}));
        let role = them.get("/api/diskless/client").json();
        assert_eq!(
            (
                role["role"].as_str(),
                role["windows"]["games_first"].as_bool()
            ),
            (Some("maintenance"), Some(true)),
            "{role}"
        );
        post("/api/diskless/maint", json!({"name": "w11", "id": null}));
        assert_eq!(them.get("/api/diskless/client").json()["role"], "none");
        assert_eq!(
            anon.get("/api/diskless/client/base-hook").status,
            404,
            "not a machine"
        );
        assert_eq!(
            me.get("/api/diskless/client/base-hook").status,
            403,
            "not building its base"
        );
        assert_eq!(
            me.post("/api/diskless/client/hook-out", &json!("made up"))
                .status,
            403
        );
        assert_eq!(
            h.get(&format!("/api/diskless/hook/out?name=w11&id={}", ids[0]))
                .status,
            404,
            "nothing was kept"
        );
        assert_eq!(hook("w11", "  \n").status, 200);
        assert_eq!(kept("w11"), "", "an empty step removes it");
        assert_eq!(anon.get("/api/diag").status, 401);
        assert_eq!(
            anon.post("/api/diag/start", &json!({"machine": ids[0]}))
                .status,
            401
        );
        let agent = anon.get("/broom-diag.py");
        assert_eq!(agent.status, 200);
        assert!(
            agent.text().contains("def net(secs)"),
            "the agent the server hands out has the network test"
        );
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
            json!({"machine": ids[0], "minutes": 10, "tests": ["net", "gpu", "ram"], "after": "off"}),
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
            "TESTS=ram,gpu,net\n".into(),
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
                "{\"t\":\"done\",\"result\":\"fail\",\"summary\":\"RAM under load: 3 errors\",\"peaks\":{\"CPU\":75.0,\"GPU\":61}}\n"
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
        assert_eq!(
            (r["cpu_peak"].as_f64(), r["gpu_peak"].as_f64()),
            (Some(75.0), Some(61.0)),
            "the run's highest temperatures, for the list"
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

/// A routine check: the same run for several PCs at once. A PC that is on is skipped (nobody is interrupted), the
/// others get their run, are woken, and are let go again if they do not start.
#[test]
fn a_check_of_several_pcs() {
    sandbox("a_check_of_several_pcs", || {
        let home = Home::new("diagbatch");
        let srv = Server::start(&home);
        let h = admin(&home);
        configure_network(&h);
        // Two PCs that are there (they answer a ping: "on"), and two registered ones that are not ("off").
        let pcs = add_pcs(2);
        let mut list: Vec<(String, String, String)> = pcs
            .iter()
            .map(|pc| (pc.mac.clone(), pc.ip.to_string(), pc.name.clone()))
            .collect();
        let net = pcs[0].ip.octets();
        for n in [201u8, 202] {
            list.push((
                format!("02:00:00:00:00:{n:02x}"),
                format!("{}.{}.{}.{n}", net[0], net[1], net[2]),
                format!("off{n}"),
            ));
        }
        let ids: Vec<i64> = list
            .iter()
            .map(|(mac, ip, name)| {
                let r = h.post(
                    "/api/machines",
                    &json!({"mac": mac, "ip": ip, "hostname": name}),
                );
                assert_eq!(r.status, 200, "add {name}: {}", r.text());
                r.json()["id"].as_i64().unwrap()
            })
            .collect();
        let img = home.0.join("goldens/tools/golden.img");
        std::fs::create_dir_all(img.parent().unwrap()).unwrap();
        std::fs::write(&img, pattern(1 << 20, 3)).unwrap();
        let post = |path: &str, body: serde_json::Value| {
            let r = h.post(path, &body);
            assert_eq!(r.status, 200, "{path}: {}", r.text());
            r.json()
        };
        post(
            "/api/diskless/golden",
            json!({"name": "tools", "os": "linux", "size_gb": 16, "groups": []}),
        );

        assert_eq!(
            Http::new()
                .post("/api/diag/batch", &json!({"machines": ids}))
                .status,
            401
        );
        assert_eq!(
            h.post("/api/diag/batch", &json!({"machines": ids})).status,
            400,
            "no golden chosen yet"
        );
        post("/api/diag/golden", json!({"name": "tools"}));
        for bad in [
            json!({"machines": []}),
            json!({"machines": [ids[2], 9999]}),
            json!({"machines": ids, "tests": ["disk"]}),
        ] {
            assert_eq!(h.post("/api/diag/batch", &bad).status, 400, "{bad}");
        }
        assert!(
            h.get("/api/diag").json()["runs"]
                .as_array()
                .unwrap()
                .is_empty(),
            "a refused check starts nobody"
        );

        // The check: the two that are on are skipped, the two that are off get the same run.
        let b = post(
            "/api/diag/batch",
            json!({"machines": ids, "minutes": 10, "tests": ["cpu"], "after": "off"}),
        );
        let names = |v: &serde_json::Value| -> Vec<String> {
            let mut n: Vec<String> = v
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x["name"].as_str().unwrap().to_string())
                .collect();
            n.sort();
            n
        };
        assert_eq!(names(&b["started"]), ["off201", "off202"], "{b}");
        assert_eq!(names(&b["skipped"]), ["pc01", "pc02"], "{b}");
        assert!(
            b["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .all(|x| x["why"] == "it is on"),
            "{b}"
        );
        let batch = b["batch"].as_str().unwrap().to_string();
        let d = h.get("/api/diag").json();
        let runs = d["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        for r in runs {
            assert_eq!(
                (
                    r["batch"].as_str(),
                    r["state"].as_str(),
                    r["minutes"].as_u64(),
                    r["after"].as_str()
                ),
                (Some(batch.as_str()), Some("waiting"), Some(10), Some("off")),
                "{r}"
            );
            assert_eq!(r["tests"], json!(["cpu"]));
            let until = r["until"].as_u64().unwrap();
            let wait = d["batch_wait_s"].as_u64().unwrap();
            assert!(
                until > d["now"].as_u64().unwrap() && until <= d["now"].as_u64().unwrap() + wait,
                "let go a few minutes later: {r}"
            );
        }
        // The PCs that are on were not touched: their boot is their own.
        for pc in &pcs {
            let m = Http::pc(pc.ip)
                .get(&format!("/boot.ipxe?mac={}&ip={}", pc.mac, pc.ip))
                .text();
            assert!(!m.contains("/boot/diag"), "{}: {m}", pc.name);
        }
        // The same PCs again while their runs wait: nobody new.
        let again = post("/api/diag/batch", json!({"machines": [ids[2], ids[3]]}));
        assert!(again["started"].as_array().unwrap().is_empty(), "{again}");
        assert!(
            again["skipped"][0]["why"]
                .as_str()
                .unwrap()
                .contains("waiting or going on"),
            "{again}"
        );

        // A machine deleted with others (the Devices page): its run ends, nothing waits for a later PC with its id.
        post(
            "/api/machines/bulk",
            json!({"ids": [ids[3]], "action": "delete"}),
        );
        let d = h.get("/api/diag").json();
        let gone = d["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["batch"] == batch.as_str() && r["machine"] == ids[3])
            .unwrap();
        assert_eq!(gone["state"], "cancelled", "{gone}");

        // A golden deleted takes its set-up step along: a new one of the same name has none.
        let w11 = || {
            let img = home.0.join("goldens/w11/golden.img");
            std::fs::create_dir_all(img.parent().unwrap()).unwrap();
            std::fs::write(&img, pattern(1 << 20, 3)).unwrap();
            post(
                "/api/diskless/golden",
                json!({"name": "w11", "os": "windows", "size_gb": 16, "groups": []}),
            );
        };
        w11();
        post(
            "/api/diskless/hook",
            json!({"name": "w11", "script": "Write-Output 'old'"}),
        );
        post("/api/diskless/golden/delete", json!({"name": "w11"}));
        w11();
        let d = h.get("/api/diskless").json();
        let new = d["goldens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["golden"]["name"] == "w11")
            .unwrap();
        assert_eq!(new["hook"], "", "{new}");
        drop(srv);
    });
}
