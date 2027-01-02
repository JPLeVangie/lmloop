use super::*;
use serde_json::json;
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("LMLOOP_TEST_TMP")
            .map_or_else(|| PathBuf::from("/tmp/opencode"), PathBuf::from);
        let dir = base.join(format!("lmloop-operator-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        fs::create_dir_all(dir.join("state")).unwrap();
        let s = Self(dir);
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@example.com"],
        ] {
            s.git(args);
        }
        fs::write(s.0.join("repo/README"), "base\n").unwrap();
        s.git(&["add", "-A"]);
        s.git(&["commit", "-q", "-m", "base"]);
        s
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(self.0.join("repo"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn op(&self) -> Operator {
        Operator::new(&self.0.join("state"))
    }

    fn run_dir(&self, id: &str) -> PathBuf {
        self.0.join(format!("state/v1/runs/{id}"))
    }

    /// Two-task fixture run whose first worker drops PAUSE: ends `paused` after task one.
    fn start_paused(&self, id: &str) {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let pause = self.run_dir(id).join("PAUSE");
        let store = Store::new(&self.0.join("state"));
        store.run_dir(id, true).unwrap();
        let manifest = json!({
            "manifest_version": 1,
            "repo": self.0.join("repo"),
            "worker": { "argv": [fx.join("fake-opencode")], "timeout_secs": 30 },
            "gate": { "argv": [fx.join("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": format!("ctl|src/one.txt|{}", pause.display()), "scopes": ["src/one.txt"] },
                { "id": "t2", "prompt": "ok|docs/two.txt|second", "scopes": ["docs/two.txt"] },
            ],
        });
        let path = self.0.join(format!("manifest-{id}.json"));
        fs::write(&path, manifest.to_string()).unwrap();
        let policy = serial::load_manifest(&path).unwrap();
        assert!(matches!(
            serial::start(&store, id, policy).unwrap(),
            Finish::Paused
        ));
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn kind(r: Result<impl std::fmt::Debug>) -> &'static str {
    r.unwrap_err().kind
}

// One test drives the engine so the process-wide signal scope is never raced.
#[test]
fn serial_run_controls_resume_and_decisions() {
    let s = Scratch::new("serial");
    let op = s.op();
    let base = s.git(&["rev-parse", "HEAD"]);
    s.start_paused("r1");

    let v = op.view("r1").unwrap();
    assert_eq!(v.summary.phase, "paused");
    assert_eq!(v.summary.kind, RunKind::SerialFixture);
    assert_eq!((v.summary.tasks_done, v.summary.tasks_total), (1, 2));
    assert!(v.actions.resume.available);
    for a in [&v.actions.pause, &v.actions.stop, &v.actions.stop_now] {
        assert!(!a.available, "{}", a.reason);
    }
    assert!(!v.actions.approve.available && !v.actions.request_changes.available);
    assert!(!v.complete);
    assert_eq!(v.evidence, SERIAL_EVIDENCE);
    assert_eq!(v.tasks[0].state, TaskState::Committed);
    assert_eq!(v.tasks[1].state, TaskState::Pending);
    assert!(v.events.iter().any(|e| e.kind == "run_paused"));
    let gate_log = v.tasks[0].gate_log.clone().unwrap();
    assert!(v.logs.iter().any(|l| gate_log.ends_with(l.as_str())));
    let tail = op.read_log("r1", &gate_log, 10).unwrap();
    assert!(tail.truncated && tail.text.len() <= 10 && tail.size > 10);
    assert_eq!(kind(op.read_log("r1", "../state.json", 10)), "usage");
    assert_eq!(kind(op.read_log("r1", "nope.log", 10)), "no_log");

    assert_eq!(kind(op.control("r1", Control::Pause)), "unavailable");
    assert_eq!(kind(op.decide("r1", Decision::Approved, "")), "unavailable");
    assert_eq!(
        kind(op.decide("r1", Decision::ChangesRequested, "x")),
        "unavailable"
    );
    assert_eq!(
        kind(op.decide("r1", Decision::ChangesRequested, "  ")),
        "note_required"
    );
    assert_eq!(kind(op.view("../x")), "usage");
    assert_eq!(kind(op.view("zzz")), "no_run");

    let out = op.resume("r1").unwrap();
    assert_eq!(out.outcome, "complete", "{}", out.message);
    let v = op.view("r1").unwrap();
    assert!(v.complete && v.summary.phase == "complete");
    assert!(v.actions.approve.available && v.actions.request_changes.available);
    assert!(!v.actions.resume.available);

    let head = s.git(&["rev-parse", "HEAD"]);
    let before = fs::read_to_string(s.run_dir("r1").join("run.json")).unwrap();
    op.decide("r1", Decision::Approved, "ship\u{1b}[31m it")
        .unwrap();
    assert_eq!(s.git(&["rev-parse", "HEAD"]), head, "approval changed Git");
    assert_ne!(head, base);
    assert_eq!(s.git(&["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(s.run_dir("r1").join("run.json")).unwrap(),
        before,
        "approval changed run state"
    );
    let v = op.view("r1").unwrap();
    let d = v.decision.unwrap();
    assert_eq!(d.decision, Decision::Approved);
    assert_eq!(d.note, "ship\u{fffd}[31m it");
    assert!(!v.actions.approve.available && !v.actions.request_changes.available);
    assert_eq!(
        kind(op.decide("r1", Decision::ChangesRequested, "no")),
        "unavailable"
    );
    assert_eq!(op.list_runs().unwrap()[0].run_id, "r1");

    // A live owner: controls are offered once, never twice, and decisions are refused.
    s.start_paused("r2");
    let path = s.run_dir("r2").join("run.json");
    let text = fs::read_to_string(&path).unwrap();
    let mut f = OpenOptions::new()
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    f.write_all(
        text.replace("\"phase\": \"paused\"", "\"phase\": \"worker\"")
            .as_bytes(),
    )
    .unwrap();
    let Claim::Won(owner) = lease::claim(&s.run_dir("r2"), "test").unwrap() else {
        panic!("lease");
    };
    let v = op.view("r2").unwrap();
    assert!(v.actions.pause.available && v.actions.stop.available && v.actions.stop_now.available);
    assert!(!v.actions.resume.available && !v.actions.approve.available);
    assert_eq!(
        kind(op.decide("r2", Decision::ChangesRequested, "x")),
        "unavailable"
    );
    assert_eq!(kind(op.resume("r2")), "unavailable");
    op.control("r2", Control::Pause).unwrap();
    assert!(s.run_dir("r2").join("PAUSE").exists());
    let v = op.view("r2").unwrap();
    assert_eq!(v.summary.pending_controls, ["PAUSE"]);
    assert!(!v.actions.pause.available && v.actions.stop.available);
    op.control("r2", Control::StopNow).unwrap();
    assert!(s.run_dir("r2").join("STOP-NOW").exists());
    assert!(!op.view("r2").unwrap().actions.stop.available);
    drop(owner);
    let v = op.view("r2").unwrap();
    assert!(v.summary.owner_lost && !v.actions.resume.available);
    assert!(!v.actions.pause.available);

    // A pilot, live and between tasks' worth of state: honest label, Stop now only.
    s.start_paused("r3");
    let path = s.run_dir("r3").join("run.json");
    let mut st: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    st["phase"] = "worker".into();
    st["pilot"] = true.into();
    st["policy"]["tasks"].as_array_mut().unwrap().truncate(1);
    st["done"].as_array_mut().unwrap().clear();
    st["next_task"] = 0.into();
    fs::write(&path, st.to_string()).unwrap();
    let v = op.view("r3").unwrap();
    assert_eq!(v.summary.kind, RunKind::SerialPilot);
    assert_eq!(v.evidence, PILOT_EVIDENCE);
    assert!(!v.actions.resume.available, "{}", v.actions.resume.reason);
    let Claim::Won(owner) = lease::claim(&s.run_dir("r3"), "test").unwrap() else {
        panic!("lease");
    };
    let v = op.view("r3").unwrap();
    assert!(!v.actions.pause.available && !v.actions.stop.available);
    assert!(v.actions.stop_now.available && !v.actions.resume.available);
    assert_eq!(kind(op.control("r3", Control::Stop)), "unavailable");
    assert_eq!(kind(op.control("r3", Control::Pause)), "unavailable");
    op.control("r3", Control::StopNow).unwrap();
    drop(owner);
    assert_eq!(kind(op.resume("r3")), "unavailable");
}

#[test]
fn diagnostic_runs_offer_nothing() {
    let s = Scratch::new("diag");
    let store = Store::new(&s.0.join("state"));
    let dir = store.run_dir("d1", true).unwrap().unwrap();
    state::write_snapshot(
        &dir,
        &Snapshot::new("d1", Phase::GateFinished, None, vec![]),
    )
    .unwrap();
    let op = s.op();
    let v = op.view("d1").unwrap();
    assert_eq!(v.summary.kind, RunKind::DiagnosticGate);
    assert_eq!(v.evidence, state::EVIDENCE);
    assert!(!v.complete);
    for a in [
        &v.actions.pause,
        &v.actions.stop,
        &v.actions.stop_now,
        &v.actions.resume,
        &v.actions.approve,
        &v.actions.request_changes,
    ] {
        assert!(!a.available);
    }
    assert_eq!(kind(op.decide("d1", Decision::Approved, "")), "unavailable");
    assert!(!dir.join(DECISION_FILE).exists());
    // An unreadable run is listed, not hidden.
    store.run_dir("bad", true).unwrap();
    let list = op.list_runs().unwrap();
    assert!(
        list.iter()
            .any(|r| r.run_id == "bad" && r.kind == RunKind::Invalid && r.problem.is_some())
    );
}

#[test]
fn clean_strips_terminal_controls() {
    assert_eq!(clean("a\u{1b}[2Jb\nc", false), "a\u{fffd}[2Jb\u{fffd}c");
    assert_eq!(clean("a\nb\tc\u{7}", true), "a\nb\tc\u{fffd}");
}

#[test]
fn multi_task_pilot_allows_boundary_stop_while_single_task_does_not() {
    let mk = |n: usize| {
        let tasks = (1..=n)
            .map(|i| serial::Task {
                id: format!("t{i}"),
                prompt: format!("ok|src/{i}.txt|x"),
                scopes: vec![format!("src/{i}.txt")],
            })
            .collect();
        Loaded::Serial(serial::RunState {
            schema_version: 1,
            run_id: "p1".into(),
            policy: serial::Policy {
                manifest_version: serial::MANIFEST_VERSION,
                repo: PathBuf::from("/tmp/repo"),
                worker: serial::Cmd {
                    argv: vec!["/bin/true".into()],
                    timeout_secs: Some(30),
                    watchdog: None,
                },
                gate: serial::Cmd {
                    argv: vec!["/bin/true".into()],
                    timeout_secs: Some(30),
                    watchdog: None,
                },
                tasks,
                worktree: None,
                objective: None,
                plan: None,
                loop_: None,
            },
            phase: RunPhase::Idle,
            next_task: 0,
            done: Vec::new(),
            intent: None,
            failure: None,
            partial_retry: None,
            resume_pending: None,
            updated_at_unix: 0,
            pilot: true,
            worktree: None,
            plan: None,
            loop_state: None,
            followed_by: None,
            parent_run: None,
        })
    };
    let one = actions(&mk(1), true, &[], false);
    assert!(!one.pause.available);
    assert!(!one.stop.available);
    assert!(one.stop_now.available);
    assert!(!one.resume.available);

    let two = actions(&mk(2), true, &[], false);
    assert!(two.pause.available);
    assert!(two.stop.available);
    assert!(two.stop_now.available);
    assert!(!two.resume.available);

    let mut stopped = mk(2);
    if let Loaded::Serial(st) = &mut stopped {
        st.phase = RunPhase::Stopped;
        st.next_task = 1;
    }
    assert!(actions(&stopped, false, &[], false).resume.available);
    assert!(!actions(&stopped, false, &[], true).resume.available);
    if let Loaded::Serial(st) = &mut stopped {
        st.next_task = 2;
    }
    assert!(!actions(&stopped, false, &[], false).resume.available);

    // Upfront-review loop: undecided review blocks resume; decided review allows resume only
    // when budget remains; completed loop hides post-completion approve and request_changes.
    let mut reviewed = mk(0);
    if let Loaded::Serial(st) = &mut reviewed {
        st.policy.loop_ = Some(serial::LoopConfig {
            max_sessions: 3,
            prompt: "p".into(),
            scopes: vec!["src/a.txt".into()],
            require_plan_approval: true,
            batch_related: false,
            context_window: None,
            local_review: None,
        });
        st.loop_state = Some(serial::LoopState {
            quality: None,
            pair: None,
            sessions_started: 1,
            start_head: Some("a".repeat(40)),
            seen_session_ids: vec!["s1".into()],
            session_id_overflow: false,
            context_tokens: None,
            plan_rejected: None,
            fewest_open: None,
            findings_version: 0,
            review: Some(serial::PlanReview {
                revision: 1,
                plan_version: 1,
                decisions: vec!["a".into(), "b".into(), "c".into()],
                approach: "x".into(),
                exclusions: "y".into(),
                approved: false,
                feedback: None,
                prior_feedback: None,
            }),
            review_gen: 1,
        });
        st.phase = RunPhase::AwaitingPlanApproval;
    }
    assert!(!actions(&reviewed, false, &[], false).resume.available);
    fn review(r: &mut Loaded) -> &mut serial::PlanReview {
        match r {
            Loaded::Serial(st) => st.loop_state.as_mut().unwrap().review.as_mut().unwrap(),
            Loaded::Diagnostic(_) => unreachable!(),
        }
    }
    review(&mut reviewed).feedback = Some("smaller".into());
    let replan = actions(&reviewed, false, &[], false).resume;
    assert!(replan.available);
    assert!(
        replan.reason.contains("comes back for your approval"),
        "{}",
        replan.reason
    );
    review(&mut reviewed).feedback = None;
    review(&mut reviewed).approved = true;
    assert!(actions(&reviewed, false, &[], false).resume.available);
    if let Loaded::Serial(st) = &mut reviewed {
        st.loop_state.as_mut().unwrap().sessions_started = 3;
    }
    assert!(!actions(&reviewed, false, &[], false).resume.available);
    if let Loaded::Serial(st) = &mut reviewed {
        st.phase = RunPhase::Complete;
    }
    let done = actions(&reviewed, false, &[], false);
    assert!(!done.approve.available);
    assert!(!done.request_changes.available);
}
