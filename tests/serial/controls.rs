use super::*;
use serde_json::json;
use std::fs;

#[test]
fn stop_waits_for_the_task_boundary_and_commits_the_running_task() {
    let s = Scratch::new("stop");
    let base = s.head();
    let first = ctl_prompt(&s, "ctl", "src/one.txt", "STOP");
    let m = s.manifest(&[("t1", &first), ("t2", "ok|docs/two.txt|never")], 30);
    assert_eq!(code(&s.run("r1", &m, None)), 11);
    assert_eq!(
        s.commits(),
        2,
        "t1 finished and committed; t2 never started"
    );
    assert_ne!(s.head(), base);
    assert!(!s.repo().join("docs/two.txt").exists());
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "stopped");
    assert_eq!(st["run"]["done"].as_array().unwrap().len(), 1);
    assert!(!s.run_dir("r1").join("STOP").exists());
    assert_eq!(
        fs::read_dir(s.run_dir("r1").join("stop-archive"))
            .unwrap()
            .count(),
        1
    );
    assert!(kinds(&s.events("r1")).contains(&"run_stopped"));
    // Stopped with remaining tasks can be resumed from the last committed step.
    assert_eq!(code(&s.lmloop(&["resume", "r1"], None)), 0);
    assert_eq!(s.commits(), 3);
    assert!(s.repo().join("docs/two.txt").exists());
    assert_eq!(s.status("r1")["run"]["phase"], "complete");
}

#[test]
fn stop_now_kills_the_worker_group_promptly_and_commits_nothing() {
    let s = Scratch::new("stopnow-worker");
    let base = s.head();
    let pidfile = s.0.join("pid");
    let m = s.manifest(
        &[("t1", &format!("hang|src/one.txt|{}", pidfile.display()))],
        30,
    );
    let child = s.spawn_run("r1", &m);
    let descendant = pid_of(&pidfile);
    let started = Instant::now();
    s.control("r1", "STOP-NOW");
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 11, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(started.elapsed() < Duration::from_secs(8), "not prompt");
    wait_until("the descendant to die", || dead(&descendant));
    assert_eq!(s.head(), base);
    assert_eq!(s.commits(), 1);
    assert!(s.repo().join("src/one.txt").exists(), "changes preserved");
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "stopped");
    assert_eq!(st["run"]["failure"]["reason"], "stop_now");
    assert!(!s.run_dir("r1").join("STOP-NOW").exists(), "archived");
}

#[test]
fn a_shared_repo_run_stopped_before_its_first_commit_resumes_on_its_partial_work() {
    let s = Scratch::new("stopnow-shared-first");
    let pidfile = s.0.join("pid");
    let marker = s.0.join("marker");
    let worker = s.0.join("worker.sh");
    fs::write(
        &worker,
        format!(
            r#"#!/bin/sh
set -eu
mkdir -p src
if [ ! -f "{marker}" ]; then
  : > "{marker}"
  printf 'partial\n' > src/partial.txt
  sleep 60 &
  printf '%s\n' "$!" > "{pidfile}"
  sleep 60
  exit 0
fi
grep -qx partial src/partial.txt
printf 'done\n' > src/one.txt
printf '{{"type":"step_start","sessionID":"ses-b","part":{{"reason":""}}}}\n'
printf '{{"type":"step_finish","sessionID":"ses-b","part":{{"reason":"stop"}}}}\n'
"#,
            marker = marker.display(),
            pidfile = pidfile.display()
        ),
    )
    .unwrap();
    chmod(&worker, 0o700);
    let m = s.0.join("shared.json");
    fs::write(
        &m,
        json!({
            "manifest_version": 1,
            "repo": s.repo(),
            "worker": { "argv": [worker], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [{ "id": "t1", "prompt": "T1", "scopes": ["src"] }]
        })
        .to_string(),
    )
    .unwrap();
    let base = s.head();
    let child = s.spawn_run("r1", &m);
    let _pid = pid_of(&pidfile);
    s.control("r1", "STOP-NOW");
    assert_eq!(code(&child.wait_with_output().unwrap()), 11);
    assert_eq!(s.status("r1")["run"]["done"].as_array().unwrap().len(), 0);
    let res = s.lmloop(&["resume", "r1"], None);
    assert_eq!(code(&res), 0, "{}", String::from_utf8_lossy(&res.stderr));
    assert_eq!(s.status("r1")["run"]["phase"], "complete");
    assert_eq!(s.git(&["rev-parse", "HEAD~1"]), base);
    assert_eq!(s.git(&["show", "HEAD:src/partial.txt"]), "partial");
    assert_eq!(s.git(&["show", "HEAD:src/one.txt"]), "done");
}

#[test]
fn stop_now_cancels_a_running_gate_and_keeps_the_candidate() {
    let s = Scratch::new("stopnow-gate");
    let base = s.head();
    let m = s.manifest(&[("t1", "ok|HANG|x")], 30);
    let child = s.spawn_run("r1", &m);
    wait_until("the gate phase", || {
        fs::read_to_string(s.run_dir("r1").join("run.json"))
            .is_ok_and(|t| t.contains("\"phase\": \"gate\""))
    });
    s.control("r1", "STOP-NOW");
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 11, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.head(), base);
    assert!(s.repo().join("HANG").exists());
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "stopped");
    assert!(
        st["run"]["failure"]["detail"]
            .as_str()
            .unwrap()
            .contains("gate")
    );
}

#[test]
fn pause_parks_at_the_boundary_and_resume_uses_the_persisted_manifest() {
    let s = Scratch::new("pause");
    let first = ctl_prompt(&s, "ctl", "src/one.txt", "PAUSE");
    let m = s.manifest(
        &[
            ("t1", &first),
            ("t2", "ok|docs/two.txt|b"),
            ("t3", "ok|docs/three.txt|c"),
        ],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, None)), 12);
    assert_eq!(s.commits(), 2);
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "paused");
    assert_eq!(st["run"]["next_task"], 1);
    assert!(!s.run_dir("r1").join("PAUSE").exists());

    // The manifest file is gone: everything comes from run.json.
    fs::remove_file(&m).unwrap();
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.commits(), 4);
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "complete");
    assert_eq!(st["run"]["done"].as_array().unwrap().len(), 3);
    let ev = s.events("r1");
    let k = kinds(&ev);
    assert!(k.contains(&"run_paused") && k.contains(&"run_resumed"));
}

#[test]
fn a_competing_owner_cannot_resume_or_touch_controls() {
    let s = Scratch::new("compete");
    let pidfile = s.0.join("pid");
    let m = s.manifest(
        &[("t1", &format!("hang|src/one.txt|{}", pidfile.display()))],
        30,
    );
    let child = s.spawn_run("r1", &m);
    pid_of(&pidfile);
    let before = fs::read(s.run_dir("r1").join("run.json")).unwrap();
    s.control("r1", "PAUSE");

    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 7);
    assert_eq!(code(&s.run("r1", &m, None)), 7);
    assert_eq!(fs::read(s.run_dir("r1").join("run.json")).unwrap(), before);
    assert!(
        s.run_dir("r1").join("PAUSE").exists(),
        "loser left controls alone"
    );
    assert!(!s.run_dir("r1").join("stop-archive").exists());

    s.control("r1", "STOP-NOW");
    assert_eq!(code(&child.wait_with_output().unwrap()), 11);
    assert!(
        s.run_dir("r1").join("PAUSE").exists(),
        "unrelated control kept"
    );
}

#[test]
fn exit_127_from_worker_or_gate_is_a_blocking_failure_that_keeps_the_work() {
    let s = Scratch::new("w127");
    let base = s.head();
    let m = s.manifest(&[("t1", "exit127|src/one.txt|a")], 30);
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    assert_eq!(s.head(), base);
    assert!(s.repo().join("src/one.txt").exists());
    let st = s.status("r1");
    assert_eq!(st["run"]["failure"]["reason"], "worker_rejected");
    assert!(
        st["run"]["failure"]["detail"]
            .as_str()
            .unwrap()
            .contains("Missing")
    );

    let s = Scratch::new("g127");
    let base = s.head();
    let m = s.manifest_gate(&[("t1", "ok|src/one.txt|a")], 30, "gate-127");
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    assert_eq!(s.head(), base);
    assert_eq!(s.status("r1")["run"]["failure"]["reason"], "gate_missing");
}

#[test]
fn a_descendant_left_by_a_clean_worker_is_swept_with_its_group() {
    let s = Scratch::new("descendant");
    let pidfile = s.0.join("pid");
    let m = s.manifest(
        &[("t1", &format!("bg|src/one.txt|{}", pidfile.display()))],
        30,
    );
    let out = s.run("r1", &m, None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    wait_until("the descendant to die", || dead(&pid_of(&pidfile)));
    assert_eq!(s.commits(), 2);
}

#[test]
fn a_gate_that_rewrites_the_export_is_caught_even_at_equal_length() {
    let s = Scratch::new("mutate");
    let base = s.head();
    let m = s.manifest(&[("t1", "ok|MUTATE|x")], 30);
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    assert_eq!(s.head(), base);
    assert_eq!(
        s.status("r1")["run"]["failure"]["reason"],
        "export_modified"
    );
}

#[test]
fn a_gate_that_changes_export_mode_is_caught() {
    let s = Scratch::new("mode-mutate");
    let base = s.head();
    let gate = s.0.join("gate.sh");
    fs::write(&gate, "#!/bin/sh\nchmod +x MUTATE\n").unwrap();
    let mut perms = fs::metadata(&gate).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    fs::set_permissions(&gate, perms).unwrap();
    let m = s.manifest_gate(&[("t1", "ok|MUTATE|x")], 30, gate.to_str().unwrap());
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    assert_eq!(s.head(), base);
    assert_eq!(
        s.status("r1")["run"]["failure"]["reason"],
        "export_modified"
    );
}

#[test]
fn recovery_never_clobbers_an_independently_staged_index() {
    let s = Scratch::new("staged");
    let m = s.manifest(
        &[("t1", "ok|src/one.txt|a"), ("t2", "ok|docs/two.txt|b")],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, Some("after_cas"))), 86);
    let landed = s.head();
    fs::write(s.repo().join("other.txt"), "mine\n").unwrap();
    s.git(&["add", "other.txt"]);

    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 8, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("staged work left untouched"));
    // Index = old tree + the operator's file: untouched, not read-tree'd to the new commit.
    assert_eq!(
        s.git(&["diff", "--cached", "--name-only", "HEAD~1"]),
        "other.txt"
    );
    assert_eq!(s.head(), landed);
    assert_eq!(
        s.status("r1")["run"]["phase"],
        "committing",
        "evidence kept"
    );
    assert_eq!(s.status("r1")["run"]["intent"]["commit"], landed);
}

#[test]
fn recovery_refuses_a_stale_index_lock_keeps_the_intent_and_succeeds_on_retry() {
    let s = Scratch::new("indexlock");
    let m = s.manifest(
        &[("t1", "ok|src/one.txt|a"), ("t2", "ok|docs/two.txt|b")],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, Some("after_cas"))), 86);
    let landed = s.head();
    let lock = s.repo().join(".git/index.lock");
    fs::write(&lock, "stale\n").unwrap();

    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 8, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("index.lock"));
    assert_eq!(fs::read(&lock).unwrap(), b"stale\n", "never cleared");
    assert_eq!(s.head(), landed);
    assert_eq!(s.status("r1")["run"]["phase"], "committing");
    assert_eq!(s.status("r1")["run"]["intent"]["commit"], landed);

    fs::remove_file(&lock).unwrap();
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.commits(), 3);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    assert_eq!(s.status("r1")["run"]["phase"], "complete");
}

#[test]
fn crash_before_cas_keeps_the_intent_and_the_commit_object_as_evidence() {
    let s = Scratch::new("evidence");
    let m = s.manifest(&[("t1", "ok|src/one.txt|a")], 30);
    assert_eq!(code(&s.run("r1", &m, Some("before_cas"))), 86);
    let intended = s.status("r1")["run"]["intent"]["commit"]
        .as_str()
        .unwrap()
        .to_string();
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 8);
    assert!(String::from_utf8_lossy(&out.stderr).contains(&intended));
    assert_eq!(s.git(&["cat-file", "-t", &intended]), "commit");
    assert_eq!(s.status("r1")["run"]["phase"], "committing");
}

#[test]
fn a_preexisting_index_lock_after_the_cas_exits_8_with_guidance_and_retries_without_a_duplicate() {
    let s = Scratch::new("normal-indexlock");
    let base = s.head();
    let m = s.manifest(
        &[("t1", "ok|src/one.txt|a"), ("t2", "ok|docs/two.txt|b")],
        30,
    );
    let lock = s.repo().join(".git/index.lock");
    fs::write(&lock, "stale\n").unwrap();

    let out = s.run("r1", &m, None);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(code(&out), 8, "{err}");
    for want in [
        "landed at the ref CAS",
        "intent is preserved",
        "fixture-resume r1",
        "index.lock",
    ] {
        assert!(err.contains(want), "missing {want:?}: {err}");
    }
    assert_eq!(fs::read(&lock).unwrap(), b"stale\n", "never cleared");
    let landed = s.head();
    assert_eq!(s.git(&["rev-parse", "HEAD~1"]), base);
    assert_eq!(s.commits(), 2, "exactly the CAS commit, no task 2");
    let st = s.status("r1");
    assert_eq!(st["run"]["phase"], "committing");
    assert_eq!(st["run"]["intent"]["commit"], landed);
    assert_eq!(st["run"]["next_task"], 0, "no advance");

    fs::remove_file(&lock).unwrap();
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.commits(), 3, "t1 committed once, then t2");
    assert_eq!(s.git(&["rev-parse", "HEAD~1"]), landed);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    assert_eq!(s.status("r1")["run"]["phase"], "complete");
}

// ---- journal durability (lm-1x4): torn tails, archives, refusals ----
