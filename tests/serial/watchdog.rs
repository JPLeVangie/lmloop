use super::*;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

fn watch_run(
    s: &Scratch,
    tasks: &[(&str, &str, &str)],
    (startup, idle): (u64, u64),
    hard: Option<u64>,
) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::OpenOptionsExt;
    let progress = s.0.join("progress");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&progress)
        .unwrap();
    let prompts: Vec<String> = tasks
        .iter()
        .map(|(_, m, p)| format!("{m}|{p}|{}", progress.display()))
        .collect();
    let pairs: Vec<(&str, &str)> = tasks
        .iter()
        .zip(&prompts)
        .map(|((id, _, _), p)| (*id, p.as_str()))
        .collect();
    let m = pilot_tasks(s, &pairs, "gate-no-fail");
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["worker"] = json!({
        "argv": v["worker"]["argv"],
        "watchdog": { "progress_file": progress, "startup_secs": startup, "idle_secs": idle },
    });
    if let Some(h) = hard {
        v["worker"]["timeout_secs"] = json!(h);
    }
    fs::write(&m, v.to_string()).unwrap();
    (m, progress)
}

type Tamper = fn(&Scratch, &Path);
type Edit = fn(&mut Value);

fn watchdog(s: &Scratch, id: &str) -> Value {
    serde_json::from_slice(&fs::read(s.run_dir(id).join("watchdog.json")).unwrap()).unwrap()
}

fn failure(s: &Scratch, id: &str) -> (String, String) {
    let st = s.status(id);
    let f = &st["run"]["failure"];
    (
        f["reason"].as_str().unwrap().into(),
        f["detail"].as_str().unwrap().into(),
    )
}

#[test]
fn streaming_model_activity_keeps_a_worker_alive_past_the_idle_window() {
    let s = Scratch::new("wd-stream");
    // 4 s of work against a 2 s idle window and no hard timeout; a record every 0.5 s.
    let (m, _) = watch_run(&s, &[("t1", "pulse", "src/one.txt")], (3, 2), None);
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.commits(), 2);
    let w = watchdog(&s, "p1");
    assert_eq!(w["state"], "ended");
    assert_eq!(w["model_pulses"], 8);
    assert_eq!(w["tools_observed"], "completed_only");
    assert_eq!(w["tools_completed"], 1);
    assert_eq!(w["trip"], Value::Null);
    // The same evidence reaches the shared operator API and the CLI status text.
    let view = lmloop::operator::Operator::new(&s.0.join("state"))
        .view("p1")
        .unwrap();
    assert_eq!(view.watchdog.unwrap().model_pulses, 8);
    let text = s.lmloop(&["status", "p1"], None);
    assert!(String::from_utf8_lossy(&text.stdout).contains("watchdog: ended"));
    // The policy keeps no timeout_secs it was never given.
    assert!(st_policy_worker(&s, "p1").get("timeout_secs").is_none());
}

fn st_policy_worker(s: &Scratch, id: &str) -> Value {
    s.status(id)["run"]["policy"]["worker"].clone()
}

#[test]
fn a_per_run_progress_template_allocates_a_fresh_file_for_each_launch() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let s = Scratch::new("wd-per-run");
    let dir = s.0.join("progress.d");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    // A trusted launcher consumes the handoff argument before the worker sees argv.
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-opencode");
    let launcher = s.0.join("launcher");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\np=$1; shift\ncase $1 in *@P) set -- \"${{1%@P}}$p\";; esac\nexec {} \"$1\"\n",
            fake.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let m = pilot_tasks(&s, &[("t1", "pulse|src/one.txt|@P")], "gate-no-fail");
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    let dog = json!({ "progress_file": dir.join("{run_id}"), "startup_secs": 3, "idle_secs": 2 });
    v["worker"] = json!({ "argv": [launcher, "{progress_file}"], "watchdog": dog });
    fs::write(&m, v.to_string()).unwrap();

    for (id, commits) in [("p1", 2), ("p2", 3)] {
        if id == "p2" {
            s.git(&["rm", "-q", "src/one.txt"]);
            s.git(&["commit", "-q", "-m", "reset fixture path"]);
        }
        let out = pilot(&s, id, &m);
        assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
        let progress = dir.join(format!("{id}.progress"));
        assert_eq!(
            st_policy_worker(&s, id)["watchdog"]["progress_file"],
            json!(progress)
        );
        assert_eq!(watchdog(&s, id)["model_pulses"], 8);
        assert!(!fs::read(&progress).unwrap().is_empty());
        assert!(s.commits() >= commits);
    }

    // The template is unsafe without a launcher handoff, and a handoff is useless without it.
    v["worker"]["argv"] = json!([v["worker"]["argv"][0]]);
    fs::write(&m, v.to_string()).unwrap();
    assert_eq!(code(&pilot(&s, "bad1", &m)), 2);
    assert!(!s.run_dir("bad1").exists());
}

#[test]
fn a_failed_per_run_progress_run_resumes_on_its_nonempty_allocated_file() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let s = Scratch::new("wd-per-run-resume");
    let dir = s.0.join("progress.d");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-opencode");
    let launcher = s.0.join("launcher");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\np=$1; shift\ncase $1 in *@P) set -- \"${{1%@P}}$p\";; esac\nexec {} \"$1\"\n",
            fake.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let second = format!("once|src/two.txt|{}", s.0.join("attempted").display());
    let m = pilot_tasks(
        &s,
        &[("t1", "pulse|src/one.txt|@P"), ("t2", &second)],
        "gate-no-fail",
    );
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    let dog = json!({ "progress_file": dir.join("{run_id}"), "startup_secs": 30, "idle_secs": 30 });
    v["worker"] = json!({ "argv": [launcher, "{progress_file}"], "watchdog": dog });
    fs::write(&m, v.to_string()).unwrap();

    assert_eq!(code(&pilot(&s, "r1", &m)), 10);
    let progress = dir.join("r1.progress");
    let records = fs::read(&progress).unwrap();
    assert!(!records.is_empty());
    // Relaunching a taken ID refuses before allocation and leaves its file untouched.
    let out = pilot(&s, "r1", &m);
    assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(&progress).unwrap(), records);
    let out = s.lmloop(&["resume", "r1"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.status("r1")["run"]["phase"], "complete");
    assert_eq!(s.commits(), 3);
}

#[test]
fn a_startup_stall_trips_and_preserves_the_work_and_the_evidence() {
    let s = Scratch::new("wd-startup");
    let base = s.head();
    let (m, _) = watch_run(&s, &[("t1", "stall", "src/one.txt")], (1, 30), None);
    let started = Instant::now();
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(started.elapsed() < Duration::from_secs(10));
    let (reason, detail) = failure(&s, "p1");
    assert_eq!(reason, "worker_watchdog");
    assert!(detail.contains("startup stall"), "{detail}");
    assert_eq!(s.head(), base);
    assert!(
        s.repo().join("src/one.txt").exists(),
        "dirty work preserved"
    );
    let w = watchdog(&s, "p1");
    assert_eq!(
        (w["state"].as_str(), w["model_pulses"].as_u64()),
        (Some("tripped"), Some(0))
    );
    assert!(w["trip"].as_str().unwrap().contains("startup stall"));
    let view = lmloop::operator::Operator::new(&s.0.join("state"))
        .view("p1")
        .unwrap();
    assert!(
        view.watchdog.unwrap().trip.is_some(),
        "kept through failure"
    );
}

#[test]
fn idle_after_the_first_record_trips_on_the_idle_window() {
    let s = Scratch::new("wd-idle");
    let (m, _) = watch_run(&s, &[("t1", "pulse1", "src/one.txt")], (20, 1), None);
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    let (reason, detail) = failure(&s, "p1");
    assert_eq!(reason, "worker_watchdog");
    assert!(detail.contains("idle: no model activity"), "{detail}");
    assert_eq!(watchdog(&s, "p1")["model_pulses"], 1);
}

#[test]
fn stdout_noise_is_not_liveness() {
    let s = Scratch::new("wd-noise");
    let (m, _) = watch_run(&s, &[("t1", "noise", "src/one.txt")], (1, 30), None);
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(failure(&s, "p1").1.contains("startup stall"));
}

#[test]
fn a_hard_timeout_still_applies_and_stop_now_still_works_with_a_watchdog() {
    let s = Scratch::new("wd-cap");
    let (m, _) = watch_run(&s, &[("t1", "forever", "src/one.txt")], (5, 5), Some(2));
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    let (reason, detail) = failure(&s, "p1");
    assert_eq!(reason, "worker_rejected", "the cap is not the watchdog");
    assert!(detail.contains("TimedOut"), "{detail}");
    let w = watchdog(&s, "p1");
    assert!(
        w["model_pulses"].as_u64().unwrap() > 3,
        "evidence kept: {w}"
    );
    assert_eq!(w["state"], "ended");
    assert!(s.repo().join("src/one.txt").exists());

    let s = Scratch::new("wd-stopnow");
    let base = s.head();
    let (m, progress) = watch_run(&s, &[("t1", "forever", "src/one.txt")], (5, 5), None);
    let mut child = s.spawn_pilot("p1", &m);
    wait_until("model records", || {
        if let Some(status) = child.try_wait().unwrap() {
            let stderr = std::io::read_to_string(child.stderr.take().unwrap()).unwrap();
            let state = fs::read(s.run_dir("p1").join("run.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            let failure = state.as_ref().map(|run| &run["failure"]);
            panic!("pilot exited before STOP-NOW: {status}; {stderr}; {failure:?}");
        }
        fs::metadata(&progress).is_ok_and(|m| m.len() >= 12)
    });
    s.control("p1", "STOP-NOW");
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 11, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.head(), base);
    assert_eq!(s.status("p1")["run"]["failure"]["reason"], "stop_now");
    assert!(s.repo().join("src/one.txt").exists());
    assert!(watchdog(&s, "p1")["model_pulses"].as_u64().unwrap() >= 2);
}

#[test]
fn an_invalid_or_truncated_progress_source_fails_closed() {
    for (mode, want) in [
        ("badsrc", "not whole `model` records"),
        ("trunc", "truncated"),
    ] {
        let s = Scratch::new(&format!("wd-{mode}"));
        let (m, _) = watch_run(&s, &[("t1", mode, "src/one.txt")], (20, 20), None);
        let out = pilot(&s, "p1", &m);
        assert_eq!(
            code(&out),
            10,
            "{mode}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (reason, detail) = failure(&s, "p1");
        assert_eq!(reason, "worker_watchdog", "{mode}");
        assert!(
            detail.contains("failed closed") && detail.contains(want),
            "{mode}: {detail}"
        );
        assert!(
            s.repo().join("src/one.txt").exists(),
            "{mode}: work preserved"
        );
    }
}

#[test]
fn an_unsafe_progress_file_stops_the_run_before_any_worker_starts() {
    use std::os::unix::fs::{OpenOptionsExt, symlink};
    let cases: [(&str, Tamper); 6] = [
        ("missing", |_, p| fs::remove_file(p).unwrap()),
        ("loose", |_, p| {
            fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap()
        }),
        ("preexisting", |_, p| fs::write(p, "model\n").unwrap()),
        ("hardlink", |s, p| {
            fs::hard_link(p, s.0.join("alias")).unwrap()
        }),
        ("symlink", |s, p| {
            let real = s.0.join("real");
            fs::rename(p, &real).unwrap();
            symlink(&real, p).unwrap();
        }),
        ("invalid", |_, p| fs::write(p, "model\nmod").unwrap()),
    ];
    for (name, tamper) in cases {
        let s = Scratch::new(&format!("wd-unsafe-{name}"));
        let (m, progress) = watch_run(&s, &[("t1", "ok", "src/one.txt")], (5, 5), None);
        tamper(&s, &progress);
        let out = pilot(&s, "p1", &m);
        assert_eq!(
            code(&out),
            10,
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(failure(&s, "p1").0, "watchdog_unavailable", "{name}");
        assert!(
            !s.repo().join("src/one.txt").exists(),
            "{name}: the worker never ran"
        );
    }
    // A progress file inside the checkout is refused too.
    let s = Scratch::new("wd-inrepo");
    let (m, _) = watch_run(&s, &[("t1", "ok", "src/one.txt")], (5, 5), None);
    let inside = s.repo().join(".progress");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&inside)
        .unwrap();
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["worker"]["watchdog"]["progress_file"] = json!(inside);
    fs::write(&m, v.to_string()).unwrap();
    // The untracked file makes the checkout dirty, which the engine refuses first; either way
    // the worker never ran. `Progress::open` has its own unit test for the location rule.
    assert_eq!(code(&pilot(&s, "p1", &m)), 10);
    assert!(["git_dirty", "watchdog_unavailable"].contains(&failure(&s, "p1").0.as_str()));
    assert!(!s.repo().join("src/one.txt").exists());
}

#[test]
fn each_task_gets_its_own_baseline_so_old_records_never_excuse_a_stall() {
    let s = Scratch::new("wd-baseline");
    let (m, _) = watch_run(
        &s,
        &[
            ("t1", "pulse", "src/one.txt"),
            ("t2", "stall", "docs/two.txt"),
        ],
        (1, 30),
        None,
    );
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.commits(), 2, "t1 committed");
    let w = watchdog(&s, "p1");
    assert_eq!(w["task"], "t2");
    assert_eq!(
        (w["baseline_pulses"].as_u64(), w["model_pulses"].as_u64()),
        (Some(8), Some(0))
    );
    assert!(failure(&s, "p1").1.contains("startup stall"));
}

#[test]
fn identical_repeated_tool_results_over_unchanged_files_warn_but_never_stop() {
    let s = Scratch::new("wd-loop");
    let (m, _) = watch_run(&s, &[("t1", "loop", "src/one.txt")], (10, 10), None);
    let out = pilot(&s, "p1", &m);
    assert_eq!(
        code(&out),
        0,
        "advisory only: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let w = watchdog(&s, "p1");
    assert_eq!(w["tools_completed"], 4);
    assert_eq!(w["repeat_count"], 4);
    assert_eq!(w["last_tool"], "read");
    assert!(w["warning"].as_str().unwrap().contains("advisory only"));
    assert_eq!(w["tools_observed"], "completed_only");
}

#[test]
fn a_worker_stream_over_the_old_128_kib_cap_is_read_whole() {
    let s = Scratch::new("wd-big");
    let m = pilot_manifest(&s, "big|src/one.txt|x", "src/one.txt", "gate-no-fail");
    let out = pilot(&s, "p1", &m);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let log = s.status("p1")["run"]["done"][0]["gate_log"].clone();
    assert!(log.is_string());
    let logs = fs::read_dir(s.run_dir("p1").join("logs")).unwrap();
    let biggest = logs
        .map(|e| e.unwrap().metadata().unwrap().len())
        .max()
        .unwrap();
    assert!(biggest > 300 * 1024, "worker log kept {biggest} bytes");
}

#[test]
fn watchdog_manifest_rules() {
    let s = Scratch::new("wd-rules");
    let (good, _) = watch_run(&s, &[("t1", "ok", "src/one.txt")], (5, 5), None);
    let base: Value = serde_json::from_slice(&fs::read(&good).unwrap()).unwrap();
    let edits: [(&str, Edit); 6] = [
        ("neither", |v| {
            v["worker"].as_object_mut().unwrap().remove("watchdog");
        }),
        ("on gate", |v| {
            v["gate"]["watchdog"] = v["worker"]["watchdog"].clone();
        }),
        ("zero startup", |v| {
            v["worker"]["watchdog"]["startup_secs"] = json!(0)
        }),
        ("relative file", |v| {
            v["worker"]["watchdog"]["progress_file"] = json!("p")
        }),
        ("unknown key", |v| {
            v["worker"]["watchdog"]["tool_secs"] = json!(5)
        }),
        ("zero timeout", |v| v["worker"]["timeout_secs"] = json!(0)),
    ];
    for (name, edit) in edits {
        let mut v = base.clone();
        edit(&mut v);
        let p = s.0.join("bad.json");
        fs::write(&p, v.to_string()).unwrap();
        assert_eq!(code(&pilot(&s, "r1", &p)), 2, "{name}");
        assert!(!s.run_dir("r1").exists(), "{name}: no run created");
    }
}

// ---- `run OBJECTIVE --manifest M --run-id ID`: the same engine as pilot-run ----
