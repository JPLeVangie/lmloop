use super::*;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

#[test]
fn failed_six_task_pilot_resumes_same_identity_and_preserves_evidence() {
    let s = Scratch::new("failed-resume-six");
    let sentinel = s.0.join("attempted");
    let fifth = format!("once|src/five.txt|{}", sentinel.display());
    let m = s.manifest(
        &[
            ("t1", "ok|src/one.txt|1"),
            ("t2", "ok|src/two.txt|2"),
            ("t3", "ok|src/three.txt|3"),
            ("t4", "ok|src/four.txt|4"),
            ("t5", &fifth),
            ("t6", "ok|src/six.txt|6"),
        ],
        30,
    );
    let progress = s.0.join("progress");
    fs::write(&progress, "").unwrap();
    private(&progress);
    let mut policy: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    policy["worker"]["watchdog"] =
        json!({"progress_file": progress, "startup_secs": 300, "idle_secs": 300});
    fs::create_dir(s.0.join("worktrees")).unwrap();
    chmod(&s.0.join("worktrees"), 0o700);
    policy["worktree"] = json!({"root": s.0.join("worktrees"), "branch_prefix": "lmloop"});
    fs::write(&m, policy.to_string()).unwrap();
    let out = s.lmloop(
        &["pilot-run", "r1", "--manifest", m.to_str().unwrap()],
        None,
    );
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    let before = s.status("r1")["run"].clone();
    assert_eq!(before["next_task"], 4);
    let dir = s.run_dir("r1");
    let original = fs::read_to_string(dir.join("run.json")).unwrap();
    let watchdog = fs::read_to_string(dir.join("watchdog.json")).unwrap();
    let events = fs::read(dir.join("events.jsonl")).unwrap();
    let logs: Vec<_> = fs::read_dir(dir.join("logs"))
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            let b = fs::read(&p).unwrap();
            (p, b)
        })
        .collect();
    for idle in ["0", "3601"] {
        assert_eq!(
            code(&s.lmloop(&["resume", "r1", "--idle-secs", idle], None)),
            2
        );
        assert_eq!(fs::read_to_string(dir.join("run.json")).unwrap(), original);
    }
    // A second failed attempt must preserve both snapshots rather than overwrite the first.
    fs::remove_file(&sentinel).unwrap();
    assert_eq!(code(&s.lmloop(&["resume", "r1"], None)), 10);
    assert_eq!(
        fs::read_dir(dir.join("failed-attempts")).unwrap().count(),
        1
    );
    let out = s.lmloop(&["resume", "r1", "--idle-secs", "600"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        fs::read_dir(dir.join("failed-attempts")).unwrap().count(),
        2
    );
    let after = s.status("r1")["run"].clone();
    assert_eq!(after["phase"], "complete");
    assert_eq!(after["run_id"], "r1");
    assert_eq!(after["worktree"], before["worktree"]);
    assert_eq!(after["policy"]["tasks"], before["policy"]["tasks"]);
    assert_eq!(after["done"].as_array().unwrap().len(), 6);
    assert_eq!(
        &after["done"].as_array().unwrap()[..4],
        before["done"].as_array().unwrap()
    );
    assert_eq!(after["policy"]["worker"]["watchdog"]["idle_secs"], 600);
    assert!(
        fs::read(dir.join("events.jsonl"))
            .unwrap()
            .starts_with(&events)
    );
    for (p, b) in logs {
        assert_eq!(fs::read(p).unwrap(), b);
    }
    for entry in fs::read_dir(dir.join("failed-attempts")).unwrap() {
        let path = entry.unwrap().path();
        assert_eq!(path.extension().unwrap(), "json");
        let _: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    }
    let ev = s.events("r1");
    let requested = ev
        .iter()
        .find(|e| e["kind"] == "run_resume_requested")
        .unwrap();
    let resumed = ev.iter().find(|e| e["kind"] == "run_resumed").unwrap();
    assert!(requested["seq"].as_u64().unwrap() < resumed["seq"].as_u64().unwrap());
    assert_eq!(requested["data"], resumed["data"]);
    assert_eq!(resumed["data"]["previous_idle_secs"], 300);
    let archive: Value = serde_json::from_slice(
        &fs::read(dir.join(resumed["data"]["evidence"].as_str().unwrap())).unwrap(),
    )
    .unwrap();
    assert_eq!(archive["run.json"], original);
    assert_eq!(archive["watchdog.json"], watchdog);
    let tasks: Vec<_> = ev
        .iter()
        .filter(|e| e["kind"] == "task_started")
        .map(|e| e["task"].clone())
        .collect();
    assert_eq!(
        tasks,
        vec![
            json!("t1"),
            json!("t2"),
            json!("t3"),
            json!("t4"),
            json!("t5"),
            json!("t5"),
            json!("t5"),
            json!("t6")
        ]
    );
}

#[test]
fn failed_partial_retry_preserves_snapshot_and_continues_six_task_run() {
    let s = Scratch::new("partial-resume-six");
    fs::create_dir(s.repo().join("src")).unwrap();
    fs::write(s.repo().join("src/five.txt"), "original\n").unwrap();
    s.git(&["add", "src/five.txt"]);
    s.git(&["commit", "-qm", "tracked baseline"]);
    let fifth = format!("partial|src/five.txt|{}", s.0.join("attempted").display());
    let m = s.manifest(
        &[
            ("t1", "ok|src/one.txt|1"),
            ("t2", "ok|src/two.txt|2"),
            ("t3", "ok|src/three.txt|3"),
            ("t4", "ok|src/four.txt|4"),
            ("t5", &fifth),
            ("t6", "ok|src/six.txt|6"),
        ],
        30,
    );
    let mut policy: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    policy["tasks"][4]["scopes"] = json!(["src"]);
    fs::write(&m, policy.to_string()).unwrap();
    assert_eq!(code(&pilot(&s, "r1", &m)), 10);
    let before = s.status("r1")["run"].clone();
    let dir = s.run_dir("r1");
    let events = fs::read(dir.join("events.jsonl")).unwrap();
    s.control("r1", "PAUSE");
    // A new pause after accepted resume persists the retry marker across a task boundary.
    let store = lmloop::state::Store::new(&s.0.join("state"));
    let paused =
        lmloop::serial::resume_with_ready(&store, "r1", || s.control("r1", "PAUSE")).unwrap();
    assert!(matches!(paused, lmloop::serial::Finish::Paused));
    assert_eq!(s.status("r1")["run"]["partial_retry"]["task"], "t5");
    let op = lmloop::operator::Operator::new(&s.0.join("state"));
    let out = op.resume("r1").unwrap();
    assert_eq!(out.outcome, "complete");
    let after = s.status("r1")["run"].clone();
    assert_eq!(after["next_task"], 6);
    assert_eq!(
        &after["done"].as_array().unwrap()[..4],
        before["done"].as_array().unwrap()
    );
    assert!(after.get("partial_retry").is_none());
    assert!(!dir.join("PAUSE").exists());
    assert_eq!(
        fs::read_to_string(s.repo().join("src/five.txt")).unwrap(),
        "partial-tracked\ncontinued\n"
    );
    assert_eq!(
        fs::read_to_string(s.repo().join("src/five.txt.extra")).unwrap(),
        "partial-new\n"
    );
    assert!(
        fs::read(dir.join("events.jsonl"))
            .unwrap()
            .starts_with(&events)
    );
    let archive_path = fs::read_dir(dir.join("failed-attempts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let archive: Value = serde_json::from_slice(&fs::read(archive_path).unwrap()).unwrap();
    let snap: lmloop::git::Snapshot =
        serde_json::from_value(archive["partial_work"]["snapshot"].clone()).unwrap();
    assert_eq!(snap.head, before["done"][3]["commit"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(snap.export.join("src/five.txt")).unwrap(),
        "partial-tracked\n"
    );
    assert_eq!(
        fs::read_to_string(snap.export.join("src/five.txt.extra")).unwrap(),
        "partial-new\n"
    );
    assert_eq!(
        s.git(&["show", &format!("{}:src/five.txt", snap.tree)]),
        "partial-tracked"
    );
    assert_eq!(s.git(&["status", "--porcelain"]), "");
}

#[test]
fn failed_partial_retry_recovers_interrupted_publication_without_replacing_snapshot() {
    for at in ["retry_prepared", "retry_controls", "retry_event"] {
        let s = Scratch::new(at);
        let second = format!("partial|src/two.txt|{}", s.0.join("attempted").display());
        let m = s.manifest(&[("t1", "ok|src/one.txt|1"), ("t2", &second)], 30);
        let mut policy: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
        policy["tasks"][1]["scopes"] = json!(["src"]);
        fs::write(&m, policy.to_string()).unwrap();
        assert_eq!(code(&s.run("r1", &m, None)), 10);
        let dir = s.run_dir("r1");
        let failed = s.status("r1")["run"].clone();
        let head = s.head();
        s.control("r1", "PAUSE");
        assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], Some(at))), 86);
        let prepared = s.status("r1")["run"].clone();
        assert_eq!(prepared["phase"], "failed");
        assert_eq!(prepared["failure"], failed["failure"]);
        assert_eq!(s.head(), head);
        assert_eq!(prepared["partial_retry"]["task"], "t2");
        let evidence = prepared["resume_pending"]["evidence"].as_str().unwrap();
        let archive: Value =
            serde_json::from_slice(&fs::read(dir.join(evidence)).unwrap()).unwrap();
        assert_eq!(archive["partial_work"], prepared["partial_retry"]);
        let snap = PathBuf::from(
            prepared["partial_retry"]["snapshot"]["export"]
                .as_str()
                .unwrap(),
        );
        assert_eq!(
            fs::read_to_string(snap.join("src/two.txt")).unwrap(),
            "partial-tracked\n"
        );
        assert_eq!(
            fs::read_to_string(snap.join("src/two.txt.extra")).unwrap(),
            "partial-new\n"
        );
        let out = s.lmloop(&["fixture-resume", "r1"], None);
        assert_eq!(
            code(&out),
            0,
            "{at}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let complete = s.status("r1")["run"].clone();
        assert_eq!(complete["next_task"], 2);
        assert_eq!(complete["done"][0], failed["done"][0]);
        assert!(complete.get("resume_pending").is_none());
        assert!(complete.get("partial_retry").is_none());
        assert_eq!(
            fs::read_dir(dir.join("failed-attempts")).unwrap().count(),
            1
        );
        assert!(!dir.join("PAUSE").exists());
        assert_eq!(
            fs::read_to_string(s.repo().join("src/two.txt")).unwrap(),
            "partial-tracked\ncontinued\n"
        );
        assert_eq!(s.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn failed_partial_retry_refuses_oversized_export_with_diagnostic_and_no_state_changes() {
    let s = Scratch::new("retry-bound");
    let second = format!("partial|src/two.txt|{}", s.0.join("attempted").display());
    let m = s.manifest(&[("t1", "ok|src/one.txt|1"), ("t2", &second)], 30);
    let mut policy: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    policy["tasks"][1]["scopes"] = json!(["src"]);
    fs::write(&m, policy.to_string()).unwrap();
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    for n in 0..5001 {
        fs::write(s.repo().join(format!("src/extra-{n}")), "x").unwrap();
    }
    let dir = s.run_dir("r1");
    s.control("r1", "PAUSE");
    let state = fs::read(dir.join("run.json")).unwrap();
    let events = fs::read(dir.join("events.jsonl")).unwrap();
    let head = s.head();
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 8, "{}", String::from_utf8_lossy(&out.stderr));
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        message.contains("diagnostic snapshot retained at"),
        "{message}"
    );
    assert_eq!(fs::read(dir.join("run.json")).unwrap(), state);
    assert_eq!(fs::read(dir.join("events.jsonl")).unwrap(), events);
    assert_eq!(s.head(), head);
    assert!(dir.join("PAUSE").exists());
    assert!(!dir.join("failed-attempts").exists());
    assert_eq!(
        fs::read_to_string(s.repo().join("src/two.txt")).unwrap(),
        "partial-tracked\n"
    );
}

#[test]
fn failed_resume_refuses_dirty_moved_and_unsafe_evidence_without_changing_history() {
    for case in [
        "dirty", "moved", "branch", "staged", "hidden", "lock", "symlink", "intent", "archive",
        "watchdog",
    ] {
        let s = Scratch::new(&format!("failed-refuse-{case}"));
        let fifth = format!("once|src/two.txt|{}", s.0.join("attempted").display());
        let m = s.manifest(&[("t1", "ok|src/one.txt|1"), ("t2", &fifth)], 30);
        assert_eq!(code(&s.run("r1", &m, None)), 10);
        let dir = s.run_dir("r1");
        match case {
            "dirty" => fs::write(s.repo().join("README"), "keep dirty").unwrap(),
            "branch" => {
                let mut st = s.status("r1")["run"].clone();
                st["worktree"] = json!({"path": s.repo(), "branch": "main", "base_ref": "refs/heads/main", "base_head": s.head()});
                fs::write(dir.join("run.json"), st.to_string()).unwrap();
                s.git(&["checkout", "-qb", "other"]);
            }
            "staged" => {
                fs::write(s.repo().join("src/two.txt"), "staged").unwrap();
                s.git(&["add", "src/two.txt"]);
            }
            "hidden" => {
                s.git(&["update-index", "--assume-unchanged", "README"]);
            }
            "lock" => {
                fs::write(s.repo().join(".git/index.lock"), "held").unwrap();
            }
            "symlink" => {
                std::os::unix::fs::symlink("../README", s.repo().join("src/two.txt")).unwrap();
            }
            "moved" => {
                s.git(&["commit", "--allow-empty", "-qm", "outside change"]);
            }
            "intent" => {
                let mut st = s.status("r1")["run"].clone();
                st["intent"] = json!({"task":"t2", "session_id":"ses_x", "head":s.head(), "tree":s.git(&["rev-parse","HEAD^{tree}"]), "commit":s.head(), "ref_name":"refs/heads/main", "gate_log":"logs/x", "changed":[]});
                fs::write(dir.join("run.json"), st.to_string()).unwrap();
            }
            "archive" => std::os::unix::fs::symlink(&s.0, dir.join("failed-attempts")).unwrap(),
            "watchdog" => {
                fs::write(s.0.join("watchdog"), "keep").unwrap();
                std::os::unix::fs::symlink(s.0.join("watchdog"), dir.join("watchdog.json"))
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let st = fs::read(dir.join("run.json")).unwrap();
        let ev = fs::read(dir.join("events.jsonl")).unwrap();
        let head = s.head();
        assert_ne!(code(&s.lmloop(&["resume", "r1"], None)), 0, "{case}");
        assert_eq!(fs::read(dir.join("run.json")).unwrap(), st, "{case}");
        assert_eq!(fs::read(dir.join("events.jsonl")).unwrap(), ev, "{case}");
        assert_eq!(s.head(), head, "{case}");
    }
}

#[test]
fn two_fresh_tasks_commit_exact_head_serially() {
    let s = Scratch::new("two");
    let base = s.head();
    let m = s.manifest(
        &[
            ("t1", "ok|src/one.txt|first"),
            ("t2", "ok|docs/two.txt|second"),
        ],
        30,
    );
    let out = s.run("r1", &m, None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));

    assert_eq!(s.commits(), 3);
    let (c2, c1) = (s.head(), s.git(&["rev-parse", "HEAD~1"]));
    assert_eq!(s.git(&["rev-parse", "HEAD~2"]), base);
    assert_eq!(s.git(&["diff", "--name-only", &base, &c1]), "src/one.txt");
    assert_eq!(s.git(&["diff", "--name-only", &c1, &c2]), "docs/two.txt");
    assert_eq!(
        s.git(&["status", "--porcelain"]),
        "",
        "worktree and index are clean"
    );

    let st = s.status("r1");
    assert_eq!(st["state"], "ok");
    assert_eq!(st["run"]["phase"], "complete");
    let done = st["run"]["done"].as_array().unwrap();
    assert_eq!(done.len(), 2);
    assert_eq!(done[0]["commit"], c1);
    assert_eq!(done[1]["commit"], c2);
    assert_ne!(
        done[0]["session_id"], done[1]["session_id"],
        "fresh session per task"
    );
    // The resolved policy is persisted verbatim.
    assert_eq!(st["run"]["policy"]["gate"]["timeout_secs"], 30);
    assert_eq!(st["run"]["policy"]["tasks"].as_array().unwrap().len(), 2);

    let ev = s.events("r1");
    assert!(ev.iter().all(|e| e["v"] == 1));
    let seqs: Vec<u64> = ev.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=ev.len() as u64).collect::<Vec<_>>());
    assert_eq!(
        kinds(&ev),
        [
            "run_started",
            "task_started",
            "worker_finished",
            "snapshot_captured",
            "gate_finished",
            "commit_intent",
            "task_committed",
            "task_started",
            "worker_finished",
            "snapshot_captured",
            "gate_finished",
            "commit_intent",
            "task_committed",
            "run_completed",
        ]
    );
    // A finished run cannot be started again under the same id.
    assert_eq!(code(&s.run("r1", &m, None)), 2);
}

#[test]
fn gate_failure_commits_nothing_and_preserves_work() {
    let s = Scratch::new("gatefail");
    let base = s.head();
    let m = s.manifest(
        &[
            ("t1", "ok|src/one.txt|FAIL here"),
            ("t2", "ok|docs/two.txt|never"),
        ],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    assert_eq!(s.head(), base);
    assert_eq!(s.commits(), 1);
    assert_eq!(
        fs::read_to_string(s.repo().join("src/one.txt")).unwrap(),
        "FAIL here\n"
    );
    assert!(
        !s.repo().join("docs/two.txt").exists(),
        "task 2 never started"
    );
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "failed");
    assert_eq!(st["run"]["failure"]["reason"], "gate_failed");
    assert_eq!(st["run"]["next_task"], 0);
    // Failed fixture runs may now resume; this single-task pilot remains one-shot.
    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 8);
    assert_eq!(s.head(), base);
}

#[test]
fn invalid_worker_or_missing_evidence_commits_nothing() {
    for (mode, why) in [
        ("nostop", "no clean final stop"),
        ("nosession", "sessionID"),
        ("silent", "no events"),
        ("error", "error event"),
        ("exit1", "Failed"),
        ("slow", "TimedOut"),
    ] {
        let s = Scratch::new(mode);
        let base = s.head();
        let timeout = if mode == "slow" { 1 } else { 30 };
        let m = s.manifest(&[("t1", &format!("{mode}|src/one.txt|content"))], timeout);
        assert_eq!(code(&s.run("r1", &m, None)), 10, "{mode}");
        assert_eq!(s.head(), base, "{mode}");
        assert_eq!(s.commits(), 1, "{mode}");
        assert!(
            s.repo().join("src/one.txt").exists(),
            "{mode}: work preserved"
        );
        let st = s.status("r1");
        assert_eq!(st["run"]["failure"]["reason"], "worker_rejected", "{mode}");
        let detail = st["run"]["failure"]["detail"].as_str().unwrap();
        assert!(detail.contains(why), "{mode}: {detail}");
    }
}

#[test]
fn reused_session_id_is_rejected_after_the_first_task_commits() {
    let s = Scratch::new("samesid");
    let m = s.manifest(
        &[
            ("t1", "samesid|src/one.txt|a"),
            ("t2", "samesid|docs/two.txt|b"),
        ],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    assert_eq!(s.commits(), 2, "only the first task committed");
    let st = s.status("r1");
    assert_eq!(st["run"]["failure"]["task"], "t2");
    assert!(
        st["run"]["failure"]["detail"]
            .as_str()
            .unwrap()
            .contains("already used")
    );
}

#[test]
fn crash_after_cas_recovers_without_a_duplicate_commit() {
    let s = Scratch::new("aftercas");
    let base = s.head();
    let m = s.manifest(
        &[("t1", "ok|src/one.txt|a"), ("t2", "ok|docs/two.txt|b")],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, Some("after_cas"))), 86);
    let landed = s.head();
    assert_ne!(landed, base);
    assert_eq!(s.commits(), 2);
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "committing");
    assert_eq!(st["owner_lost"], true);

    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        s.commits(),
        3,
        "task 1 not committed twice, task 2 committed once"
    );
    assert_eq!(s.git(&["rev-parse", "HEAD~1"]), landed);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "complete");
    assert_eq!(st["run"]["done"].as_array().unwrap().len(), 2);
    assert!(kinds(&s.events("r1")).contains(&"cas_recovered"));
}

#[test]
fn crash_before_cas_is_refused_and_changes_nothing() {
    let s = Scratch::new("beforecas");
    let base = s.head();
    let m = s.manifest(&[("t1", "ok|src/one.txt|a")], 30);
    assert_eq!(code(&s.run("r1", &m, Some("before_cas"))), 86);
    assert_eq!(s.head(), base);
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 8);
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing was changed"));
    assert_eq!(s.head(), base);
    assert_eq!(s.commits(), 1);
}

#[test]
fn bad_manifests_are_usage_errors_and_create_no_run() {
    let s = Scratch::new("badmanifest");
    let good = s.manifest(&[("t1", "ok|src/one.txt|a")], 30);
    let mut v: Value = serde_json::from_slice(&fs::read(&good).unwrap()).unwrap();
    let edits: [(&str, Value); 4] = [
        ("manifest_version", json!(2)),
        (
            "worker",
            json!({ "argv": ["/usr/local/bin/opencode"], "timeout_secs": 5 }),
        ),
        ("gate", json!({ "argv": [], "timeout_secs": 5 })),
        ("tasks", json!([])),
    ];
    for (key, val) in edits {
        let mut bad = v.clone();
        bad[key] = val;
        let p = s.0.join("bad.json");
        fs::write(&p, bad.to_string()).unwrap();
        assert_eq!(code(&s.run("r1", &p, None)), 2, "{key}");
    }
    v["unknown_field"] = json!(1);
    let p = s.0.join("bad.json");
    fs::write(&p, v.to_string()).unwrap();
    assert_eq!(code(&s.run("r1", &p, None)), 2);
    assert!(!s.0.join("state/v1/runs/r1").exists());
    assert_eq!(code(&s.lmloop(&["fixture-resume", "nope"], None)), 3);
}
