use super::*;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

#[test]
fn multi_task_pilot_writes_handoff_and_passes_prior_context_to_next_task() {
    let s = Scratch::new("handoff");
    let capture = s.0.join("capture-worker");
    fs::write(
        &capture,
        "#!/bin/sh\n\
         prompt=\"$1\"\n\
         first=$(printf '%s' \"$prompt\" | head -n 1)\n\
         IFS='|' read -r _ path dump <<EOP\n\
         $first\n\
         EOP\n\
         mkdir -p \"$(dirname \"$path\")\"\n\
         printf '%s\\n' \"$prompt\" > \"$path\"\n\
         printf '%s' \"$prompt\" > \"$dump\"\n\
         sid=\"ses_$(date +%s%N)_$$\"\n\
         printf '{\"type\":\"step_start\",\"sessionID\":\"%s\"}\\n' \"$sid\"\n\
         printf '{\"type\":\"step_finish\",\"sessionID\":\"%s\",\"part\":{\"reason\":\"stop\"}}\\n' \"$sid\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&capture, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let d1 = s.0.join("p1.txt");
    let d2 = s.0.join("p2.txt");
    let d3 = s.0.join("p3.txt");
    let manifest = s.0.join("handoff-pilot.json");
    fs::write(
        &manifest,
        json!({
            "manifest_version": 1,
            "repo": s.repo(),
            "worker": { "argv": [capture], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": format!("ok|src/a.txt|{}", d1.display()), "scopes": ["src/a.txt"] },
                { "id": "t2", "prompt": format!("ok|src/b.txt|{}", d2.display()), "scopes": ["src/b.txt"] },
                { "id": "t3", "prompt": format!("ok|src/c.txt|{}", d3.display()), "scopes": ["src/c.txt"] },
            ]
        })
        .to_string(),
    )
    .unwrap();
    let out = pilot(&s, "r1", &manifest);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let p1 = fs::read_to_string(&d1).unwrap();
    let p2 = fs::read_to_string(&d2).unwrap();
    let p3 = fs::read_to_string(&d3).unwrap();
    assert!(
        !p1.contains("Prior committed tasks"),
        "task 1 had handoff: {p1}"
    );
    assert!(
        p2.contains("Prior committed tasks"),
        "task 2 missing handoff: {p2}"
    );
    assert!(
        p2.contains("t1") && p2.contains("src/a.txt"),
        "task 2 missing t1 summary: {p2}"
    );
    assert!(
        p2.contains("src/b.txt"),
        "task 2 missing own scope reminder: {p2}"
    );
    assert!(
        p3.contains("t1")
            && p3.contains("t2")
            && p3.contains("src/a.txt")
            && p3.contains("src/b.txt"),
        "task 3 missing prior summaries: {p3}"
    );
    let handoff = fs::read_to_string(s.run_dir("r1").join("handoff.md")).unwrap();
    assert!(handoff.contains("t1") && handoff.contains("t2") && handoff.contains("t3"));
    let view = lmloop::operator::Operator::new(&s.0.join("state"))
        .view("r1")
        .unwrap();
    assert_eq!(view.tasks.len(), 3);
    assert_eq!(view.tasks[0].changed, vec!["src/a.txt"]);
    assert_eq!(view.tasks[1].changed, vec!["src/b.txt"]);
    assert_eq!(view.tasks[2].changed, vec!["src/c.txt"]);

    // Subsequent tasks reserve headroom for the bounded handoff so composed prompts never exceed 16 KiB.
    let oversized = s.0.join("handoff-oversize.json");
    fs::write(
        &oversized,
        json!({
            "manifest_version": 1,
            "repo": s.repo(),
            "worker": { "argv": [fixture("fake-opencode")], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": "ok|src/a.txt|1", "scopes": ["src/a.txt"] },
                { "id": "t2", "prompt": "x".repeat(13 * 1024), "scopes": ["src/b.txt"] },
            ]
        })
        .to_string(),
    )
    .unwrap();
    let bad = pilot(&s, "r-big", &oversized);
    assert_eq!(code(&bad), 2, "{}", String::from_utf8_lossy(&bad.stderr));
    assert!(!s.run_dir("r-big").exists());
}

#[test]
fn isolated_worktree_commits_on_branch_and_leaves_base_checkout_clean() {
    let s = Scratch::new("worktree");
    let wt_root = s.0.join("worktrees");
    fs::create_dir_all(&wt_root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Group/world-accessible worktree root is refused before creating a run.
        fs::set_permissions(&wt_root, fs::Permissions::from_mode(0o755)).unwrap();
        let bad_perm = s.0.join("wt-perm.json");
        fs::write(
            &bad_perm,
            json!({
                "manifest_version": 1,
                "repo": s.repo(),
                "worktree": { "root": wt_root, "branch_prefix": "pilot" },
                "worker": { "argv": [fixture("fake-opencode")], "timeout_secs": 30 },
                "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
                "tasks": [{ "id": "t1", "prompt": "ok|src/a.txt|one", "scopes": ["src/a.txt"] }]
            })
            .to_string(),
        )
        .unwrap();
        let out = pilot(&s, "wt-perm", &bad_perm);
        assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!s.run_dir("wt-perm").exists());
        fs::set_permissions(&wt_root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let base_head = s.head();
    let manifest = s.0.join("wt-pilot.json");
    fs::write(
        &manifest,
        json!({
            "manifest_version": 1,
            "repo": s.repo(),
            "worktree": { "root": wt_root, "branch_prefix": "pilot" },
            "worker": { "argv": [fixture("fake-opencode")], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": "ok|src/a.txt|one", "scopes": ["src/a.txt"] },
                { "id": "t2", "prompt": "ok|docs/b.txt|two", "scopes": ["docs/b.txt"] },
            ]
        })
        .to_string(),
    )
    .unwrap();
    let out = pilot(&s, "wt1", &manifest);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    // Base checkout was never modified and stayed at its original HEAD.
    assert_eq!(s.head(), base_head);
    assert!(!s.repo().join("src/a.txt").exists());
    assert!(!s.repo().join("docs/b.txt").exists());
    assert!(lmloop::git::Repo::open(&s.repo()).is_ok());

    // Isolated worktree holds both commits on branch pilot/wt1.
    let wt_dir = wt_root.join("wt1");
    assert!(wt_dir.join("src/a.txt").exists());
    assert!(wt_dir.join("docs/b.txt").exists());
    let wt_repo = lmloop::git::Repo::open(&wt_dir).unwrap();
    assert_eq!(wt_repo.ref_name, "refs/heads/pilot/wt1");
    assert_ne!(wt_repo.head, base_head);
    let view = lmloop::operator::Operator::new(&s.0.join("state"))
        .view("wt1")
        .unwrap();
    assert_eq!(view.branch.as_deref(), Some("pilot/wt1"));
    assert_eq!(view.tasks.len(), 2);
    // Repo-scoped listing matches both the base checkout and the isolated worktree checkout.
    let op = lmloop::operator::Operator::new(&s.0.join("state"));
    assert_eq!(
        op.list_runs_in(&fs::canonicalize(s.repo()).unwrap())
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        op.list_runs_in(&fs::canonicalize(&wt_dir).unwrap())
            .unwrap()
            .len(),
        1
    );

    // A failure in an isolated worktree preserves the worktree for inspection while leaving base clean.
    let fail_manifest = s.0.join("wt-fail.json");
    fs::write(
        &fail_manifest,
        json!({
            "manifest_version": 1,
            "repo": s.repo(),
            "worktree": { "root": wt_root, "branch_prefix": "pilot" },
            "worker": { "argv": [fixture("fake-opencode")], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": "ok|src/a.txt|one", "scopes": ["src/a.txt"] },
                { "id": "t2", "prompt": "exit1|docs/b.txt|partial", "scopes": ["docs/b.txt"] },
            ]
        })
        .to_string(),
    )
    .unwrap();
    let out = pilot(&s, "wt2", &fail_manifest);
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.head(), base_head);
    assert!(lmloop::git::Repo::open(&s.repo()).is_ok());
    assert!(
        wt_root.join("wt2/docs/b.txt").exists(),
        "failed work preserved in isolated worktree"
    );

    // Overlapping worktree.root (inside repo or state root) is refused with exit 2 and creates no run dir.
    for bad_root in [s.repo().join("nested"), s.0.join("state/nested")] {
        fs::create_dir_all(&bad_root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bad_root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let bad = s.0.join("wt-bad.json");
        fs::write(
            &bad,
            json!({
                "manifest_version": 1,
                "repo": s.repo(),
                "worktree": { "root": bad_root },
                "worker": { "argv": [fixture("fake-opencode")], "timeout_secs": 30 },
                "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
                "tasks": [{ "id": "t1", "prompt": "ok|src/a.txt|one", "scopes": ["src/a.txt"] }]
            })
            .to_string(),
        )
        .unwrap();
        let out = pilot(&s, "wt-bad", &bad);
        assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!s.run_dir("wt-bad").exists());
    }
}

#[test]
fn watchdog_only_multi_task_pilot_completes_without_total_timeout() {
    let s = Scratch::new("dog-multi");
    let prog = s.0.join("progress.log");
    fs::write(&prog, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let manifest = s.0.join("dog-multi.json");
    fs::write(
        &manifest,
        json!({
            "manifest_version": 1,
            "repo": s.repo(),
            "worker": {
                "argv": [fixture("fake-opencode")],
                "watchdog": { "startup_secs": 4, "idle_secs": 2, "progress_file": prog }
            },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": format!("pulse|src/one.txt|{}", prog.display()), "scopes": ["src/one.txt"] },
                { "id": "t2", "prompt": format!("pulse|docs/two.txt|{}", prog.display()), "scopes": ["docs/two.txt"] },
            ]
        })
        .to_string(),
    )
    .unwrap();
    let out = pilot(&s, "dog1", &manifest);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let view = lmloop::operator::Operator::new(&s.0.join("state"))
        .view("dog1")
        .unwrap();
    assert!(view.complete);
    assert_eq!(view.tasks.len(), 2);
}

#[test]
fn stop_now_in_worktree_keeps_partial_work_refuses_unsafe_state_and_continues() {
    let s = Scratch::new("stopnow-resume-wt");
    let wt_root = s.0.join("worktrees");
    fs::create_dir_all(&wt_root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wt_root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let pidfile = s.0.join("pid");
    // First t2 attempt leaves tracked + untracked in-scope edits and hangs until STOP-NOW. The
    // resumed attempt fails unless it finds those edits, then finishes on top of them.
    let worker = s.0.join("worker.sh");
    let marker = s.0.join("resumed-marker");
    fs::write(
        &worker,
        format!(
            r#"#!/bin/sh
set -eu
prompt="$1"
case "$prompt" in
  *TASK1*)
    mkdir -p src
    printf 'from-t1\n' > src/one.txt
    printf '{{"type":"step_start","sessionID":"ses-t1","part":{{"reason":""}}}}\n'
    printf '{{"type":"step_finish","sessionID":"ses-t1","part":{{"reason":"stop"}}}}\n'
    exit 0
    ;;
esac
if [ ! -f "{marker}" ]; then
  : > "{marker}"
  printf 'dirty-t1\n' > src/one.txt
  mkdir -p docs
  printf 'partial-untracked\n' > docs/partial.txt
  printf '{{"type":"step_start","sessionID":"ses-t2a","part":{{"reason":""}}}}\n'
  sleep 60 &
  printf '%s\n' "$!" > "{pidfile}"
  sleep 60
  exit 0
fi
grep -qx dirty-t1 src/one.txt
grep -qx partial-untracked docs/partial.txt
printf 'clean-t2\n' > docs/two.txt
printf '{{"type":"step_start","sessionID":"ses-t2b","part":{{"reason":""}}}}\n'
printf '{{"type":"step_finish","sessionID":"ses-t2b","part":{{"reason":"stop"}}}}\n'
"#,
            marker = marker.display(),
            pidfile = pidfile.display()
        ),
    )
    .unwrap();
    chmod(&worker, 0o700);
    let manifest = s.0.join("wt-stop-resume.json");
    fs::write(
        &manifest,
        json!({
            "manifest_version": 1,
            "repo": s.repo(),
            "worktree": { "root": wt_root, "branch_prefix": "lmloop" },
            "worker": { "argv": [worker], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": "TASK1", "scopes": ["src/one.txt"] },
                { "id": "t2", "prompt": "TASK2", "scopes": ["src", "docs"] }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .arg("--state-root")
        .arg(s.0.join("state"))
        .args(["pilot-run", "p-stop", "--manifest"])
        .arg(&manifest)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let _pid = pid_of(&pidfile);
    s.control("p-stop", "STOP-NOW");
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 11, "{}", String::from_utf8_lossy(&out.stderr));

    let wt = wt_root.join("p-stop");
    let wt_git = |args: &[&str]| {
        let o = Command::new("git")
            .current_dir(&wt)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let st = s.status("p-stop");
    assert_eq!(st["run"]["phase"], "stopped");
    assert_eq!(st["run"]["next_task"], 1);
    let t1_commit = st["run"]["done"][0]["commit"].as_str().unwrap().to_string();
    let dir = s.run_dir("p-stop");
    let run_json = fs::read(dir.join("run.json")).unwrap();
    let events = fs::read(dir.join("events.jsonl")).unwrap();

    // Each unsafe state refuses (exit 8) and changes nothing: not the run, journal or edits.
    let refused = |undo: &dyn Fn()| {
        let res = s.lmloop(&["resume", "p-stop"], None);
        assert_eq!(code(&res), 8, "{}", String::from_utf8_lossy(&res.stderr));
        undo();
        assert_eq!(fs::read(dir.join("run.json")).unwrap(), run_json);
        assert_eq!(fs::read(dir.join("events.jsonl")).unwrap(), events);
        assert_eq!(
            fs::read_to_string(wt.join("src/one.txt")).unwrap(),
            "dirty-t1\n"
        );
        assert_eq!(
            fs::read_to_string(wt.join("docs/partial.txt")).unwrap(),
            "partial-untracked\n"
        );
        assert_eq!(wt_git(&["rev-parse", "HEAD"]), t1_commit);
    };
    fs::write(wt.join("outside.txt"), "x\n").unwrap();
    refused(&|| fs::remove_file(wt.join("outside.txt")).unwrap());
    wt_git(&["add", "docs/partial.txt"]);
    refused(&|| {
        wt_git(&["reset", "-q", "--", "docs/partial.txt"]);
    });
    wt_git(&["commit", "-q", "--allow-empty", "-m", "moved"]);
    refused(&|| {
        wt_git(&["reset", "-q", "--soft", "HEAD~1"]);
    });

    let res = s.lmloop(&["resume", "p-stop"], None);
    assert_eq!(code(&res), 0, "{}", String::from_utf8_lossy(&res.stderr));
    let st = s.status("p-stop");
    assert_eq!(st["run"]["phase"], "complete");
    assert_eq!(st["run"]["done"][0]["commit"], t1_commit.as_str());
    // The fresh session continued on the retained bytes and the gated commit holds them.
    let t2 = st["run"]["done"][1]["commit"].as_str().unwrap();
    assert_eq!(wt_git(&["show", &format!("{t2}:src/one.txt")]), "dirty-t1");
    assert_eq!(
        wt_git(&["show", &format!("{t2}:docs/partial.txt")]),
        "partial-untracked"
    );
    assert_eq!(wt_git(&["show", &format!("{t2}:docs/two.txt")]), "clean-t2");
    assert_eq!(wt_git(&["status", "--porcelain"]), "");
    assert!(
        fs::read(dir.join("events.jsonl"))
            .unwrap()
            .starts_with(&events)
    );
    let resumed_ev = s
        .events("p-stop")
        .into_iter()
        .find(|e| e["kind"] == "run_resumed")
        .expect("run_resumed event");
    assert_eq!(resumed_ev["data"]["from"], "stopped");
    // The pre-resume bytes are durably archived outside the worktree.
    let archive: Value = serde_json::from_slice(
        &fs::read(dir.join(resumed_ev["data"]["evidence"].as_str().unwrap())).unwrap(),
    )
    .unwrap();
    let export = PathBuf::from(
        archive["partial_work"]["snapshot"]["export"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(
        fs::read_to_string(export.join("src/one.txt")).unwrap(),
        "dirty-t1\n"
    );
    assert_eq!(
        fs::read_to_string(export.join("docs/partial.txt")).unwrap(),
        "partial-untracked\n"
    );
}

// ---- lm-1x4.8.6: objective is a persisted run input, sent once per session ----
