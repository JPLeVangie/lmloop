use super::*;
use serde_json::{Value, json};
use std::fs;

#[test]
fn fixture_refuses_the_opencode_launcher_but_a_pilot_commits_with_the_gate() {
    let s = Scratch::new("pilot");
    let base = s.head();
    let m = pilot_manifest(&s, "ok|src/one.txt|first", "src/one.txt", "gate-no-fail");
    assert_eq!(
        code(&s.run("f1", &m, None)),
        2,
        "fixture must refuse opencode"
    );
    assert!(!s.run_dir("f1").exists());

    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("committed after the gate passed") && !said.contains("fixture"),
        "{said}"
    );
    assert_eq!(s.commits(), 2);
    assert_eq!(
        s.git(&["diff", "--name-only", &base, "HEAD"]),
        "src/one.txt"
    );
    assert_eq!(s.git(&["log", "-1", "--format=%s"]), "lmloop: t1");
    assert_eq!(s.git(&["status", "--porcelain"]), "");

    let st = s.status("p1");
    assert_eq!(st["run"]["pilot"], true);
    assert_eq!(st["kind"], "serial_pilot");
    assert_eq!(st["run"]["phase"], "complete");
    let text = s.lmloop(&["status", "p1"], None).stdout;
    assert!(String::from_utf8_lossy(&text).contains("gate-checked commit"));
    assert!(!String::from_utf8_lossy(&text).contains("requested"));
    s.control("p1", "STOP");
    let text = s.lmloop(&["status", "p1"], None).stdout;
    assert!(
        String::from_utf8_lossy(&text).contains("stop requested: ends after the current session")
    );
    std::fs::remove_file(s.run_dir("p1").join("STOP")).unwrap();

    // Completed pilot: resume is a clean no-op and re-running the same id is refused.
    let head = s.head();
    assert_eq!(code(&s.lmloop(&["resume", "p1"], None)), 0);
    assert_eq!(code(&pilot(&s, "p1", &m)), 2);
    assert_eq!(s.head(), head);
    assert_eq!(s.commits(), 2);
}

#[test]
fn a_pilot_with_a_failing_gate_or_out_of_scope_change_commits_nothing() {
    let s = Scratch::new("pilotfail");
    let base = s.head();
    let m = pilot_manifest(
        &s,
        "ok|src/one.txt|FAIL here",
        "src/one.txt",
        "gate-no-fail",
    );
    assert_eq!(code(&pilot(&s, "p1", &m)), 10);
    assert_eq!(s.head(), base);
    assert_eq!(s.status("p1")["run"]["failure"]["reason"], "gate_failed");
    assert_eq!(
        fs::read_to_string(s.repo().join("src/one.txt")).unwrap(),
        "FAIL here\n",
        "work preserved"
    );
    assert_eq!(code(&s.lmloop(&["fixture-resume", "p1"], None)), 8);

    let s = Scratch::new("pilotscope");
    let base = s.head();
    let m = pilot_manifest(&s, "ok|src/one.txt|x", "docs", "gate-no-fail");
    assert_eq!(code(&pilot(&s, "p1", &m)), 10);
    assert_eq!(s.head(), base);
    assert!(s.repo().join("src/one.txt").exists(), "work preserved");
}

#[test]
fn pilot_policy_is_set_by_the_cli_alone_and_needs_an_isolated_state_root() {
    let s = Scratch::new("pilotpolicy");
    let m = pilot_manifest(&s, "ok|src/one.txt|a", "src/one.txt", "gate-no-fail");
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    let edit = |s: &Scratch, v: &Value| {
        let p = s.0.join("bad.json");
        fs::write(&p, v.to_string()).unwrap();
        p
    };

    // A manifest cannot opt in, and a pilot is at most sixteen tasks (seventeen are refused).
    let mut optin = v.clone();
    optin["pilot"] = json!(true);
    let p = edit(&s, &optin);
    assert_eq!(code(&s.run("r1", &p, None)), 2);
    assert_eq!(code(&pilot(&s, "r1", &p)), 2);
    let many: Vec<Value> = (1..=17)
        .map(|i| {
            let file = format!("docs/t{i}.txt");
            json!({ "id": format!("t{i}"), "prompt": format!("ok|{file}|v{i}"), "scopes": [file] })
        })
        .collect();
    v["tasks"] = json!(many);
    let out = pilot(&s, "r1", &edit(&s, &v));
    assert_eq!(code(&out), 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("1-16 tasks"));
    let mut no_tasks = v.clone();
    no_tasks["tasks"] = json!([]);
    assert_eq!(code(&pilot(&s, "r1", &edit(&s, &no_tasks))), 2);
    assert!(!s.run_dir("r1").exists());

    // The state root must be explicit (flag, not the environment or the default) ...
    let bare = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lmloop"))
            .env("LMLOOP_STATE_ROOT", s.0.join("state"))
            .env("HOME", &s.0)
            .env("XDG_STATE_HOME", s.0.join("xdg"))
            .args(args)
            .output()
            .unwrap()
    };
    let out = bare(&["pilot-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!s.run_dir("r1").exists() && !s.0.join("xdg").exists());
    // ... also when given after the subcommand ...
    let late = bare(&[
        "pilot-run",
        "r1",
        "--manifest",
        m.to_str().unwrap(),
        "--state-root",
        s.0.join("state").to_str().unwrap(),
    ]);
    assert_eq!(code(&late), 0, "{}", String::from_utf8_lossy(&late.stderr));

    // ... and must not overlap the repository the pilot edits.
    let inside = s.repo().join("state");
    let out = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .args([
            "--state-root",
            inside.to_str().unwrap(),
            "pilot-run",
            "r2",
            "--manifest",
            m.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!inside.exists());

    // A fixture run's state without the pilot key still reads as a fixture.
    let f = Scratch::new("pilotlegacy");
    let fm = f.manifest(&[("t1", "ok|src/one.txt|a")], 30);
    assert_eq!(code(&f.run("r1", &fm, None)), 0);
    let rj = f.run_dir("r1").join("run.json");
    let mut st: Value = serde_json::from_slice(&fs::read(&rj).unwrap()).unwrap();
    assert_eq!(st["pilot"], false);
    st.as_object_mut().unwrap().remove("pilot");
    fs::write(&rj, st.to_string()).unwrap();
    let st = f.status("r1");
    assert_eq!(st["run"]["pilot"], false);
    assert_eq!(st["kind"], "serial_fixture");
}

#[test]
fn pilot_messages_never_point_at_fixture_resume() {
    let s = Scratch::new("pilotmsg");
    let m = pilot_manifest(&s, "ok|src/one.txt|a", "src/one.txt", "gate-no-fail");
    let lock = s.repo().join(".git/index.lock");
    fs::write(&lock, "stale\n").unwrap();
    let out = pilot(&s, "p1", &m);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(code(&out), 8, "{err}");
    assert!(
        err.contains("index.lock") && err.contains("one-shot"),
        "{err}"
    );
    assert!(!err.contains("fixture-resume"), "{err}");
    fs::remove_file(&lock).unwrap();

    // A duplicate id, asked of either runner, says one-shot and never names fixture-resume.
    for out in [pilot(&s, "p1", &m), s.run("p1", &m, None)] {
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(code(&out), 2, "{err}");
        assert!(!err.contains("fixture-resume"), "{err}");
    }
    assert!(
        String::from_utf8_lossy(&s.lmloop(&["status", "p1"], None).stdout)
            .contains("gate-checked commit")
    );
}

#[test]
fn a_three_task_pilot_commits_in_order_with_a_fresh_session_each() {
    let s = Scratch::new("pilot3");
    let base = s.head();
    let m = pilot_tasks(
        &s,
        &[
            ("t1", "ok|src/one.txt|a"),
            ("t2", "ok|docs/two.txt|b"),
            ("t3", "ok|docs/three.txt|c"),
        ],
        "gate-no-fail",
    );
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.commits(), 4);
    assert_eq!(s.git(&["rev-parse", "HEAD~3"]), base);
    let subjects = s.git(&["log", "-3", "--format=%s", "--reverse"]);
    assert_eq!(subjects, "lmloop: t1\nlmloop: t2\nlmloop: t3");
    assert_eq!(s.git(&["status", "--porcelain"]), "");

    let st = s.status("p1");
    assert_eq!(st["kind"], "serial_pilot");
    assert_eq!(st["run"]["phase"], "complete");
    let sids: Vec<&Value> = st["run"]["done"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| &d["session_id"])
        .collect();
    assert_eq!(sids.len(), 3);
    assert!(sids[0] != sids[1] && sids[1] != sids[2] && sids[0] != sids[2]);

    let stage = [
        "task_started",
        "worker_finished",
        "snapshot_captured",
        "gate_finished",
        "commit_intent",
        "task_committed",
    ];
    let mut want = vec!["run_started"];
    (0..3).for_each(|_| want.extend(stage));
    want.push("run_completed");
    assert_eq!(kinds(&s.events("p1")), want);
    assert_eq!(code(&s.lmloop(&["resume", "p1"], None)), 0);
    assert_eq!(code(&pilot(&s, "p1", &m)), 2);
    assert_eq!(s.commits(), 4);
}

/// Event kinds for task `id` only.
fn task_kinds<'a>(ev: &'a [Value], id: &str) -> Vec<&'a str> {
    let of = |e: &&Value| e["task"] == id;
    ev.iter()
        .filter(of)
        .map(|e| e["kind"].as_str().unwrap())
        .collect()
}

#[test]
fn a_pilot_stops_at_the_first_failure_and_launches_nothing_later() {
    // Gate failure on task two.
    let s = Scratch::new("pilot3gate");
    let m = pilot_tasks(
        &s,
        &[
            ("t1", "ok|src/one.txt|a"),
            ("t2", "ok|docs/two.txt|FAIL"),
            ("t3", "ok|docs/three.txt|c"),
        ],
        "gate-no-fail",
    );
    assert_eq!(code(&pilot(&s, "p1", &m)), 10);
    assert_eq!(s.commits(), 2, "only task one committed");
    assert!(
        !s.repo().join("docs/three.txt").exists(),
        "task three never launched"
    );
    let st = s.status("p1");
    assert_eq!(st["run"]["phase"], "failed");
    assert_eq!(st["run"]["failure"]["task"], "t2");
    assert_eq!(st["run"]["next_task"], 1);
    let ev = s.events("p1");
    assert!(task_kinds(&ev, "t3").is_empty(), "no t3 event");
    assert_eq!(kinds(&ev).last(), Some(&"task_failed"));
    // Partial failed task is resumable, but its unchanged bad candidate still fails the gate.
    assert_eq!(code(&s.lmloop(&["fixture-resume", "p1"], None)), 10);
    assert!(!s.repo().join("docs/three.txt").exists());

    // A repeated sessionID is refused: task one is the session task two would reuse.
    let s = Scratch::new("pilot3sid");
    let m = pilot_tasks(
        &s,
        &[
            ("t1", "samesid|src/one.txt|a"),
            ("t2", "samesid|docs/two.txt|b"),
            ("t3", "ok|docs/three.txt|c"),
        ],
        "gate-no-fail",
    );
    assert_eq!(code(&pilot(&s, "p1", &m)), 10);
    assert_eq!(s.commits(), 2);
    let st = s.status("p1");
    assert_eq!(st["run"]["failure"]["task"], "t2");
    assert_eq!(st["run"]["failure"]["reason"], "worker_rejected");
    assert!(
        st["run"]["failure"]["detail"]
            .as_str()
            .unwrap()
            .contains("already used")
    );
    assert!(!s.repo().join("docs/three.txt").exists());
    assert!(task_kinds(&s.events("p1"), "t3").is_empty());
}

#[test]
fn a_pilot_honours_pause_and_stop_only_at_task_boundaries_and_cannot_resume() {
    for (ctl, exit, phase) in [("PAUSE", 12, "paused"), ("STOP", 11, "stopped")] {
        let s = Scratch::new(&format!("pilot3{ctl}"));
        let first = format!("ctl|src/one.txt|{}", s.run_dir("p1").join(ctl).display());
        let m = pilot_tasks(
            &s,
            &[
                ("t1", &first),
                ("t2", "ok|docs/two.txt|b"),
                ("t3", "ok|docs/three.txt|c"),
            ],
            "gate-no-fail",
        );
        let out = pilot(&s, "p1", &m);
        assert_eq!(
            code(&out),
            exit,
            "{ctl}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            s.commits(),
            2,
            "{ctl}: the running task finished and committed"
        );
        assert!(
            !s.repo().join("docs/two.txt").exists(),
            "{ctl}: t2 never launched"
        );
        let st = s.status("p1");
        assert_eq!(st["run"]["phase"], phase);
        assert_eq!(st["run"]["next_task"], 1);
        assert!(task_kinds(&s.events("p1"), "t2").is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("fixture-resume"));
        // Paused or stopped pilots with remaining tasks resume cleanly from the next task.
        let again = s.lmloop(&["resume", "p1"], None);
        assert_eq!(
            code(&again),
            0,
            "{ctl}: {}",
            String::from_utf8_lossy(&again.stderr)
        );
        assert_eq!(s.commits(), 4, "{ctl}");
        assert_eq!(s.status("p1")["run"]["phase"], "complete");
    }
}
