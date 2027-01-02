//! lm-1x4.8.8: bounded objective loop (real git, disposable fake worker, no model).
//! Worker `$1`=plan path, `$2`=findings path, last arg=prompt. Session N saves the prompt to
//! `prompt.N`, then sources `act.N` (if any); `sid.N` overrides its session ID.

mod common;

use common::{git_in, init_git, lmloop_cmd, mkdir_private, scratch_dir};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env(PathBuf);

impl Env {
    fn new(name: &str) -> Self {
        let d = scratch_dir("loop", name);
        fs::create_dir_all(d.join("repo")).unwrap();
        mkdir_private(&d.join("state"));
        mkdir_private(&d.join("plans"));
        let e = Self(d);
        init_git(&e.0.join("repo"));
        fs::create_dir_all(e.0.join("repo/src")).unwrap();
        for f in ["README", "src/a.txt", "src/b.txt"] {
            fs::write(e.0.join("repo").join(f), "base\n").unwrap();
        }
        e.git(&["add", "-A"]);
        e.git(&["commit", "-q", "-m", "base"]);
        e
    }
    fn git(&self, args: &[&str]) {
        git_in(&self.0.join("repo"), args);
    }
    fn worker(&self) -> PathBuf {
        let t = self.0.display();
        let p = self.0.join("worker");
        let body = format!(
            "#!/bin/sh\nT={t}\nplan=$1; findings=$2; shift 2\nn=1; while [ -e $T/prompt.$n ]; do n=$((n+1)); done\n\
             printf '%s' \"$1\" > $T/prompt.$n\nmkdir -p src\n[ -e $T/act.$n ] && . $T/act.$n\n\
             sid=ses_$$; [ -e $T/sid.$n ] && sid=$(cat $T/sid.$n)\n\
             printf '{{\"type\":\"step_start\",\"sessionID\":\"%s\"}}\\n' $sid\n\
             printf '{{\"type\":\"step_finish\",\"sessionID\":\"%s\",\"part\":{{\"reason\":\"stop\"}}}}\\n' $sid\n\
             exit 0\n"
        );
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        p
    }
    fn act(&self, n: u32, script: &str) {
        fs::write(self.0.join(format!("act.{n}")), script).unwrap();
    }
    fn review_run(&self, max: u32) -> Output {
        let m = self.manifest(max);
        let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
        v["loop"]["require_plan_approval"] = json!(true);
        fs::write(&m, v.to_string()).unwrap();
        self.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()])
    }
    fn op(&self) -> lmloop::operator::Operator {
        lmloop::operator::Operator::new(&self.0.join("state"))
    }
    fn prompts(&self) -> usize {
        (1..)
            .take_while(|n| self.0.join(format!("prompt.{n}")).exists())
            .count()
    }
    fn manifest(&self, max: u32) -> PathBuf {
        let gate = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gate-no-fail");
        let m = json!({"manifest_version": 1, "repo": self.0.join("repo"),
            "worker": {"argv": [self.worker(), "{plan_file}", "{findings_file}"], "timeout_secs": 30},
            "gate": {"argv": [gate], "timeout_secs": 30}, "tasks": [],
            "objective": "ship the feature",
            "loop": {"max_sessions": max, "prompt": "continue the objective", "scopes": ["src/a.txt", "src/b.txt"]},
            "plan": {"dir": fs::canonicalize(self.0.join("plans")).unwrap()}});
        let p = self.0.join("manifest.json");
        fs::write(&p, m.to_string()).unwrap();
        p
    }
    fn lmloop(&self, args: &[&str]) -> Output {
        lmloop_cmd(&self.0, &self.0.join("state"))
            .args(args)
            .output()
            .unwrap()
    }
    fn run(&self, max: u32) -> Output {
        let m = self.manifest(max);
        self.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()])
    }
    fn dir(&self) -> PathBuf {
        self.0.join("state/v1/runs/r1")
    }
    fn run_json(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir().join("run.json")).unwrap()).unwrap()
    }
    fn kinds(&self, kind: &str) -> Vec<Value> {
        fs::read_to_string(self.dir().join("events.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| e["kind"] == kind || e["type"] == kind)
            .collect()
    }
    fn prompt(&self, n: u32) -> String {
        fs::read_to_string(self.0.join(format!("prompt.{n}"))).unwrap()
    }
    fn head_tree(&self, rev: &str) -> String {
        let o = Command::new("git")
            .current_dir(self.0.join("repo"))
            .args(["rev-parse", rev])
            .output()
            .unwrap();
        String::from_utf8(o.stdout).unwrap().trim().into()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const PLAN: &str = "printf -- '- [ ] step\\n' > $plan\n";

#[test]
fn failed_loop_can_explicitly_switch_to_a_distinct_pinned_pi_snapshot() {
    check_pi_resume("failed", "exit 1\n");
}

#[test]
fn stopped_loop_can_switch_to_pi_after_a_context_handoff() {
    check_pi_resume(
        "stopped",
        &format!("touch $T/state/v1/runs/r1/STOP\n{OC_FULL}"),
    );
}

#[test]
fn model_resume_keeps_original_and_survives_plain_resume() {
    check_switch("failed", "exit 1\n", true);
}

fn check_pi_resume(phase: &str, end: &str) {
    check_switch(phase, end, false);
}

fn check_switch(phase: &str, end: &str, model: bool) {
    use common::write_private;
    let e = Env::new(&format!("switch-{model}-{phase}"));
    let root = &e.0;
    for dir in ["cfg", "project", "bundle"] {
        mkdir_private(&root.join(dir));
    }
    let tool = e.worker();
    let m = e.manifest(3);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    let runner = root.join("cfg/runner.json");
    let launcher = root.join("launch");
    write_private(
        &launcher,
        &format!(
            "#!/bin/sh\ncp \"$4\" {}/used\nshift 6\nexec {} \"$@\"\n",
            root.display(),
            tool.display()
        ),
    );
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    v["worker"]["argv"] = json!([
        launcher,
        "runner",
        "launch",
        "--config",
        runner,
        "--project-dir",
        root.join("project"),
        "{plan_file}",
        "{findings_file}"
    ]);
    fs::write(&m, v.to_string()).unwrap();
    use lmloop::runner::launcher::{hash_dir_tree, hash_file};
    let pin = hash_file(&tool).unwrap();
    let mut cfg = json!({"node":tool,"vault_env":tool,"model":"agent-local","vault_profile":"apps","upstream":"https://9router.example/v1/chat/completions","sha256":{"node":pin,"vault_env":pin},"harness":"opencode"});
    if model {
        cfg["opencode"] = json!(tool);
        cfg["sha256"]["opencode"] = json!(pin);
        cfg["sha256"]["opencode_config"] = json!(pin);
    }
    let original = cfg.to_string();
    write_private(&runner, &original);
    e.act(1, &format!("echo partial > src/a.txt\n{end}"));
    e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(e.run_json()["phase"], phase);
    if model {
        let before = e.run_json();
        let id = "pc-llama-swap/Muse-Glimmer-1.5-30B";
        assert!(
            !e.lmloop(&["resume", "r1", "--model", "other/model"])
                .status
                .success()
        );
        assert_eq!(before, e.run_json());
        e.act(2, "exit 1\n");
        let out = e.lmloop(&["resume", "r1", "--model", id]);
        assert_eq!(out.status.code(), Some(10), "{out:?}");
        cfg["builder_model"] = json!(id);
        assert_eq!(
            fs::read_to_string(root.join("used")).unwrap(),
            cfg.to_string()
        );
        e.act(3, "echo verified > src/a.txt\necho '- [x] step' > $plan\n");
        let out = e.lmloop(&["resume", "r1"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            fs::read_to_string(root.join("used")).unwrap(),
            cfg.to_string()
        );
        assert_eq!(
            fs::read_to_string(e.dir().join("runner.json")).unwrap(),
            original
        );
        return;
    }
    let models = root.join("project/pi-models.json");
    write_private(&models,&json!({"providers":{"9router":{"baseUrl":"http://127.0.0.1:18080/v1","api":"openai-completions","apiKey":"synthetic","models":[{"id":"agent-local","input":["text"]}]}}}).to_string());
    let bundle = root.join("bundle");
    write_private(&bundle.join("cli.js"), "//fixture");
    cfg["harness"] = json!("pi");
    cfg["pi_bundle"] = json!(bundle);
    cfg["pi_package_json"] = json!(tool);
    cfg["sha256"]["pi_bundle"] = json!(hash_dir_tree(&bundle).unwrap());
    cfg["sha256"]["pi_package_json"] = json!(pin);
    cfg["sha256"]["pi_models"] = json!(hash_file(&models).unwrap());
    let pi = root.join("cfg/runner-pi.json");
    let manifest = root.join("cfg/manifest.json");
    v["worker"]["argv"][4] = json!(pi);
    write_private(&manifest, &v.to_string());
    write_private(&pi, &cfg.to_string().replace("agent-local", "other"));
    let before = e.run_json();
    assert!(!e.lmloop(&["resume", "r1", "--pi"]).status.success());
    assert_eq!(before, e.run_json());
    write_private(&pi, &cfg.to_string());
    e.act(2,"test \"$(cat src/a.txt)\" = partial || exit 1\necho verified > src/a.txt\necho '- [x] step' > $plan\n");
    let out = e.lmloop(&["resume", "r1", "--pi"]);
    assert!(out.status.success(), "{:?}", out);
    let event = &e.kinds("run_resume_requested")[0]["data"];
    assert_eq!(event["from"], phase);
    assert_eq!(event["harness"], "pi");
    let new = e.dir().join(event["runner_snapshot"].as_str().unwrap());
    assert_eq!(e.run_json()["policy"]["worker"]["argv"][4], json!(new));
    assert_eq!(
        fs::read_to_string(root.join("used")).unwrap(),
        cfg.to_string()
    );
    assert_eq!(fs::read_to_string(new).unwrap(), cfg.to_string());
    assert_eq!(fs::read_to_string(runner).unwrap(), original);
    assert_eq!(
        fs::read_to_string(e.dir().join("runner.json")).unwrap(),
        original
    );
}

#[test]
fn context_handoff_rejects_unsafe_edits_or_repeated_empty_sessions() {
    for (name, edit, why) in [
        ("outside-context", "echo bad > README", "git_dirty"),
        (
            "staged-context",
            "echo bad > src/a.txt; git add src/a.txt",
            "git_staged",
        ),
        ("empty-context", ":", "no_progress"),
        ("same-context", ":", "worker_rejected"),
    ] {
        let e = Env::new(name);
        e.act(1, &format!("{edit}\n{OC_FULL}"));
        e.act(
            2,
            &OC_FULL.replace(
                "oc_first",
                if name == "same-context" {
                    "oc_first"
                } else {
                    "oc_next"
                },
            ),
        );
        e.run(4);
        assert_eq!(e.run_json()["failure"]["reason"], why, "{name}");
        assert!(e.kinds("gate_finished").is_empty());
        assert!(e.prompts() <= 2);
    }
}

const PI_FULL: &str = r#"echo '{"type":"session","id":"pi_first"}'
echo '{"type":"turn_end","message":{"stopReason":"toolUse","usage":{"input":256,"cacheRead":65000,"output":280}}}'
sleep 2
echo bad > "$T/kept_running"
exit 0
"#;
const OC_FULL: &str = r#"echo '{"type":"step_finish","sessionID":"oc_first","part":{"reason":"length","tokens":{"input":1299,"output":780,"cache":{"read":96225}}}}'
exit 0
"#;

#[test]
fn context_handoff_keeps_unverified_work_and_the_same_reviewed_item() {
    for (name, end, used) in [
        ("pi-context", PI_FULL, 65536),
        ("oc-context", OC_FULL, 98304),
    ] {
        let e = Env::new(name);
        e.act(1, RPLAN);
        e.act(2, &format!("echo partial > src/a.txt\necho 'unfinished wiring' > $findings\necho '- [x] step' > $plan\n{end}"));
        e.act(3, "test \"$(cat src/a.txt)\" = partial || exit 1\necho checked > src/a.txt\necho 'expected and saw checked' > $findings\necho '- [x] step' > $plan\n");
        assert_eq!(e.review_run(3).status.code(), Some(12));
        e.op().plan_decision("r1", true, 1, "").unwrap();
        e.op().resume("r1").unwrap();
        let st = e.run_json();
        assert_eq!(st["phase"], "complete", "{}", st["failure"]);
        assert!(!e.0.join("kept_running").exists());
        assert_eq!(e.kinds("context_handoff")[0]["data"]["tokens"], used);
        assert!(e.kinds("task_failed").is_empty());
        assert_eq!(e.kinds("gate_finished").len(), 1);
        assert_eq!(st["done"][0]["task"], "s3");
        let prompt = e.prompt(3);
        for s in [
            "Retained files:",
            "src/a.txt",
            "unfinished wiring",
            "first unchecked one): step",
        ] {
            assert!(prompt.contains(s), "{prompt}");
        }
    }
}

/// The end of a Pi session whose last reply spent the whole output limit on thinking.
const PI_CUT_OFF: &str = r#"echo '{"type":"session","id":"pi_SID"}'
echo '{"type":"turn_end","message":{"stopReason":"length","usage":{"input":151,"cacheRead":5000,"output":16384}}}'
echo '{"type":"agent_end","willRetry":false}'
echo '{"type":"agent_settled","aborted":false}'
exit 0
"#;

#[test]
fn a_reply_cut_off_at_the_output_limit_hands_off_once_then_stops() {
    let e = Env::new("cut-off");
    e.act(1, RPLAN);
    e.act(2, PI_CUT_OFF);
    e.act(3, "echo checked > src/a.txt\necho 'expected and saw checked' > $findings\necho '- [x] step' > $plan\n");
    assert_eq!(e.review_run(3).status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(e.kinds("context_handoff")[0]["data"]["tokens"], 21535);
    assert_eq!(st["done"][0]["task"], "s3");
    assert!(
        e.prompt(3)
            .contains("Write a small working piece to disk first")
    );

    let e = Env::new("cut-off-twice");
    e.act(1, &PI_CUT_OFF.replace("SID", "one"));
    e.act(2, &PI_CUT_OFF.replace("SID", "two"));
    e.run(4);
    assert_eq!(e.run_json()["failure"]["reason"], "no_progress");
    assert_eq!(e.prompts(), 2);
}

#[test]
fn context_boundary_never_grants_budget_or_approves_a_plan() {
    let e = Env::new("context-plan");
    e.act(1, &format!("{RPLAN}{OC_FULL}"));
    e.act(2, RPLAN);
    assert_eq!(e.review_run(3).status.code(), Some(12));
    assert!(e.prompt(2).contains("PLANNING ONLY"));
    assert_eq!(e.kinds("plan_accepted").len(), 1);
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.act(
        3,
        &format!("echo retained > src/b.txt\necho '- [x] step' > $plan\n{OC_FULL}")
            .replace("oc_first", "oc_last"),
    );
    e.op().resume("r1").unwrap();
    assert_eq!(e.run_json()["failure"]["reason"], "budget");
    assert_eq!(e.prompts(), 3);
    assert!(e.kinds("gate_finished").is_empty());
    assert_eq!(
        fs::read_to_string(e.0.join("repo/src/b.txt")).unwrap(),
        "retained\n"
    );
}

#[test]
fn commits_never_spend_the_budget_only_sessions_in_a_row_without_one_do() {
    let e = Env::new("budget");
    e.act(1, &format!("{PLAN}printf 'learned one' > $findings\n"));
    e.act(2, "echo 2 > src/a.txt\nprintf -- '- [x] step\\n- [ ] more\\n' > $plan\nprintf 'learned two' > $findings\n");
    e.act(3, "echo 3 > src/b.txt\n");
    // Plan-only sessions make progress but land no commit: two in a row spend a budget of 2.
    e.act(
        4,
        "printf -- '- [x] step\\n- [ ] more\\n- [ ] again\\n' > $plan\n",
    );
    e.act(
        5,
        "printf -- '- [x] step\\n- [ ] more\\n- [ ] again\\n- [ ] still\\n' > $plan\n",
    );
    let o = e.run(2);
    let st = e.run_json();
    assert_eq!(st["phase"], "stopped", "{o:?} {}", st["failure"]);
    assert_eq!(st["failure"]["reason"], "budget");
    assert_eq!(st["loop_state"]["sessions_started"], 5);
    assert_eq!(st["done"].as_array().unwrap().len(), 2);
    assert_eq!(st["done"][0]["task"], "s2");
    assert_eq!(st["done"][1]["task"], "s3");
    let (_, status) = lmloop::serial::status(&e.dir(), "r1").unwrap().unwrap();
    assert!(status.contains("commits: 2  sessions: 5"), "{status}");
    // Even a commit on the final session cannot open another one.
    let mut run = lmloop::serial::read_state(&e.dir(), "r1").unwrap().unwrap();
    let cap = lmloop::serial::MAX_LOOP_TOTAL_SESSIONS;
    for n in [cap - 1, cap] {
        run.loop_state.as_mut().unwrap().sessions_started = n;
        run.done.last_mut().unwrap().task = format!("s{n}");
        assert_eq!(run.loop_exhausted(), n == cap);
    }
    assert_eq!(e.kinds("planning_checkpoint").len(), 3); // s1, s4, s5
    assert_eq!(e.kinds("budget_exhausted").len(), 1);
    assert!(e.kinds("run_completed").is_empty());
    // Each commit's tree is exactly its gated tree; the head is the last commit.
    for d in st["done"].as_array().unwrap() {
        assert_eq!(
            e.head_tree(&format!("{}^{{tree}}", d["commit"].as_str().unwrap())),
            d["tree"]
        );
    }
    assert_eq!(e.head_tree("HEAD"), st["done"][1]["commit"]);
    let snapshots = e.kinds("snapshot_captured");
    let gates = e.kinds("gate_finished");
    for (i, d) in st["done"].as_array().unwrap().iter().enumerate() {
        assert_eq!(snapshots[i]["data"]["tree"], d["tree"]);
        assert_eq!(gates[i]["data"]["outcome"], "passed");
    }
    // Every prompt carries objective, plan block, findings path and a trusted receipt.
    for n in 1..=3 {
        let p = e.prompt(n);
        assert!(p.contains("Objective:\nship the feature"), "{n}");
        assert!(p.contains("Maintain a Markdown checklist"), "{n}");
        assert!(p.contains("Retain findings"), "{n}");
        assert!(p.contains("Engine receipt (trusted"), "{n}");
        assert!(
            p.contains("Current clean HEAD") || p.contains("Start from current clean HEAD"),
            "{n}"
        );
    }
    assert!(!e.prompt(1).contains("Worker plan v"));
    assert!(e.prompt(2).contains("Worker plan v1") && e.prompt(2).contains("learned one"));
    assert!(e.prompt(3).contains("- [ ] more") && e.prompt(3).contains("learned two"));
    assert!(e.prompt(3).contains("2. ") || e.prompt(3).contains("1. s2"));
    // Resume at an exhausted budget refuses and changes nothing.
    let before = fs::read(e.dir().join("run.json")).unwrap();
    let events = fs::read(e.dir().join("events.jsonl")).unwrap();
    let o = e.lmloop(&["fixture-resume", "r1"]);
    assert!(!o.status.success());
    assert_eq!(before, fs::read(e.dir().join("run.json")).unwrap());
    assert_eq!(events, fs::read(e.dir().join("events.jsonl")).unwrap());
}

#[test]
fn bad_findings_keep_last_good_and_no_progress_fails_then_resumes() {
    let e = Env::new("findings");
    e.act(1, &format!("{PLAN}printf 'good notes' > $findings\n"));
    e.act(
        2,
        "printf -- '- [x] step\\n' > $plan\nhead -c 9000 /dev/zero | tr '\\0' x > $findings\n",
    );
    e.act(
        3,
        "printf -- '- [x] step\\n- [ ] b\\n' > $plan\nrm -f $findings\n",
    );
    // Session 4: no diff, no new plan: no_progress.
    let o = e.run(5);
    let st = e.run_json();
    assert_eq!(st["phase"], "failed", "{o:?}");
    assert_eq!(st["failure"]["reason"], "no_progress");
    assert_eq!(st["loop_state"]["findings_version"], 1);
    assert_eq!(e.kinds("findings_rejected").len(), 3);
    assert!(e.dir().join("findings.v1.md").exists() && !e.dir().join("findings.v2.md").exists());
    // Resume: a fresh session s5 runs with the last good findings and commits; the loop
    // goes on (s6 has no script: no_progress).
    e.act(5, "echo 4 > src/a.txt\n");
    e.lmloop(&["fixture-resume", "r1"]);
    let st = e.run_json();
    assert_eq!(st["loop_state"]["sessions_started"], 6);
    assert_eq!(st["done"][0]["task"], "s5");
    assert!(e.prompt(5).contains("good notes"));
}

#[test]
fn observed_session_id_from_failed_worker_is_durable_before_retry() {
    let e = Env::new("failed-observed-id");
    fs::write(e.0.join("sid.2"), "ses_partial").unwrap();
    e.act(
        1,
        "printf '{\"type\":\"step_start\",\"sessionID\":\"ses_partial\"}\\n'; exit 1\n",
    );
    e.run(3);
    let st = e.run_json();
    assert_eq!(st["phase"], "failed");
    assert_eq!(st["failure"]["reason"], "worker_rejected");
    assert_eq!(st["loop_state"]["sessions_started"], 1);
    assert_eq!(st["loop_state"]["seen_session_ids"], json!(["ses_partial"]));
    e.act(2, "echo should-not-commit > src/a.txt\n");
    e.lmloop(&["fixture-resume", "r1"]);
    let st = e.run_json();
    assert_eq!(st["phase"], "failed");
    assert_eq!(st["failure"]["reason"], "worker_rejected");
    assert_eq!(st["loop_state"]["sessions_started"], 2);
    assert_eq!(st["loop_state"]["seen_session_ids"], json!(["ses_partial"]));
    assert!(st["done"].as_array().unwrap().is_empty());
}

#[test]
fn observed_session_id_from_cancelled_worker_is_durable_before_retry() {
    use std::time::{Duration, Instant};

    let e = Env::new("cancelled-observed-id");
    fs::write(e.0.join("sid.2"), "ses_cancelled").unwrap();
    e.act(
        1,
        "printf '{\"type\":\"step_start\",\"sessionID\":\"ses_cancelled\"}\\n'; : > $T/ready; sleep 30\n",
    );
    let m = e.manifest(3);
    let mut child = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .args([
            "--state-root",
            e.0.join("state").to_str().unwrap(),
            "fixture-run",
            "r1",
            "--manifest",
            m.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !e.0.join("ready").exists() {
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(e.dir().join("STOP-NOW"), "").unwrap();
    child.wait().unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "stopped");
    assert_eq!(st["loop_state"]["sessions_started"], 1);
    assert_eq!(
        st["loop_state"]["seen_session_ids"],
        json!(["ses_cancelled"])
    );
    e.act(2, "echo should-not-commit > src/a.txt\n");
    e.lmloop(&["fixture-resume", "r1"]);
    let st = e.run_json();
    assert_eq!(st["phase"], "failed");
    assert_eq!(st["failure"]["reason"], "worker_rejected");
    assert_eq!(st["loop_state"]["sessions_started"], 2);
    assert_eq!(
        st["loop_state"]["seen_session_ids"],
        json!(["ses_cancelled"])
    );
    assert!(st["done"].as_array().unwrap().is_empty());
}

#[test]
fn reused_session_id_after_planning_is_rejected() {
    let e = Env::new("reuse");
    fs::write(e.0.join("sid.1"), "ses_same").unwrap();
    fs::write(e.0.join("sid.2"), "ses_same").unwrap();
    e.act(1, PLAN);
    e.act(2, "echo 2 > src/a.txt\n");
    e.run(3);
    let st = e.run_json();
    assert_eq!(st["phase"], "failed");
    assert_eq!(st["failure"]["reason"], "worker_rejected");
    assert!(st["done"].as_array().unwrap().is_empty());
}

#[test]
fn final_check_keeps_the_goal_and_recent_context_without_replaying_all_commits() {
    let e = Env::new("recent-context");
    e.act(1, "printf -- '- [ ] journey\\n' > $plan\n");
    for n in 2..=4 {
        e.act(n, &format!("echo {n} > src/a.txt\n"));
    }
    e.act(5, "printf -- '- [x] journey\\n' > $plan\n");
    e.run(5);
    let prompt = e.prompt(5);
    assert_eq!(prompt.matches("ship the feature").count(), 1);
    assert!(prompt.contains("first unchecked one): journey"));
    assert!(prompt.contains("s4 (commit") && prompt.contains("s3 (commit"));
    assert!(!prompt.contains("s2 (commit"));
    assert_eq!(e.kinds("gate_finished").len(), 3);
    assert_eq!(e.run_json()["phase"], "complete");
}

#[test]
fn failed_checks_do_not_send_the_next_worker_to_the_next_item() {
    for failure in ["echo FAIL > src/a.txt", "echo partial > src/a.txt; exit 1"] {
        let e = Env::new("retry-focus");
        e.act(1, "printf -- '- [ ] first\\n- [ ] later\\n' > $plan\n");
        e.act(
            2,
            &format!("printf -- '- [x] first\\n- [ ] later\\n' > $plan\n{failure}\n"),
        );
        e.act(3, "echo fixed > src/a.txt\n");
        e.act(4, "printf -- '- [x] first\\n- [x] later\\n' > $plan\n");
        e.run(4);
        if failure.contains("exit") {
            assert_eq!(e.run_json()["phase"], "failed");
            e.lmloop(&["fixture-resume", "r1"]);
        }
        let retry = e.prompt(3);
        assert!(retry.contains("first unchecked one): first\n"), "{retry}");
        assert!(retry.contains("Retained files: [\"src/a.txt\"]"));
        assert!(!retry.contains("current clean HEAD"));
        assert!(e.prompt(4).contains("first unchecked one): later\n"));
        assert_eq!(e.run_json()["phase"], "complete");
        assert_eq!(e.kinds("task_committed").len(), 1);
    }
}

#[test]
fn gate_failure_retries_once_with_the_log_then_fails_and_stored_counter_tamper_refuses() {
    let e = Env::new("gate");
    e.act(1, &format!("{PLAN}echo FAIL > src/a.txt\n"));
    e.act(2, "echo ok > src/a.txt\n"); // the automatic retry fixes it
    e.act(3, "echo FAIL > src/b.txt\n");
    e.run(5); // s4 retries s3 without fixing it: a second gate failure stops the run
    let st = e.run_json();
    assert_eq!(st["phase"], "failed");
    assert_eq!(st["failure"]["reason"], "gate_failed");
    assert_eq!(st["loop_state"]["sessions_started"], 4);
    assert_eq!(st["done"][0]["task"], "s2");
    assert_eq!(e.kinds("task_retry").len(), 2);
    assert!(e.prompt(2).contains("failed the verification gate"));
    assert!(!e.prompt(3).contains("failed the verification gate"));
    assert_eq!(
        fs::read_to_string(e.0.join("repo/src/b.txt")).unwrap(),
        "FAIL\n"
    );
    // Tamper: a counter below the committed sessions is refused.
    e.act(5, "echo ok > src/b.txt\n");
    e.lmloop(&["fixture-resume", "r1"]);
    let good = e.run_json();
    assert_eq!(good["done"][1]["task"], "s5");
    let mut bad = good.clone();
    bad["loop_state"]["sessions_started"] = 1.into();
    fs::write(e.dir().join("run.json"), bad.to_string()).unwrap();
    let o = e.lmloop(&["fixture-resume", "r1"]);
    assert!(!o.status.success());
}

#[test]
fn loop_is_validated_and_manifest_mode_is_unchanged() {
    let e = Env::new("valid");
    let m = e.manifest(3);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    for mutate in [
        |v: &mut Value| v["loop"]["max_sessions"] = 33.into(),
        |v: &mut Value| v["loop"]["max_sessions"] = 0.into(),
        |v: &mut Value| {
            v.as_object_mut().unwrap().remove("objective");
        },
        |v: &mut Value| v["tasks"] = json!([{"id":"t","prompt":"p","scopes":["a"]}]),
        |v: &mut Value| {
            v["worker"]["argv"] = json!([v["worker"]["argv"][0].clone(), "{plan_file}"])
        },
    ] {
        let mut w = v.clone();
        mutate(&mut w);
        fs::write(&m, w.to_string()).unwrap();
        let o = e.lmloop(&["fixture-run", "bad", "--manifest", m.to_str().unwrap()]);
        assert_eq!(o.status.code(), Some(2), "{w}");
    }
    // `{findings_file}` without a loop is refused too.
    v.as_object_mut().unwrap().remove("loop");
    v["tasks"] = json!([{"id":"t","prompt":"p","scopes":["a"]}]);
    fs::write(&m, v.to_string()).unwrap();
    assert_eq!(
        e.lmloop(&["fixture-run", "bad", "--manifest", m.to_str().unwrap()])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn cli_run_and_browser_review_use_the_loop_template() {
    let e = Env::new("entrypoints");
    e.act(1, PLAN);
    let m = e.manifest(1);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v.as_object_mut().unwrap().remove("tasks");
    fs::write(&m, v.to_string()).unwrap();
    fs::set_permissions(&m, fs::Permissions::from_mode(0o600)).unwrap();
    let registry = e.0.join("registry.json");
    fs::write(
        &registry,
        json!({"registry_version":1,"projects":[{"id":"demo","label":"Demo","manifest":m}]})
            .to_string(),
    )
    .unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o600)).unwrap();
    let r = lmloop::project::Registry::load(&registry).unwrap();
    let options = r.options(&e.0.join("state"));
    let option = &options["projects"][0];
    assert_eq!(option["eligible"], true, "{option}");
    assert_eq!(option["budget"]["sessions"], 1);
    assert_eq!(option["scopes"], json!(["src/a.txt", "src/b.txt"]));
    // The launch gate must allow the full loop session cap, not the 16-task pilot cap.
    let big = e.0.join("big.json");
    let mut b = v.clone();
    b["loop"]["max_sessions"] = lmloop::serial::MAX_LOOP_SESSIONS.into();
    fs::write(&big, b.to_string()).unwrap();
    fs::set_permissions(&big, fs::Permissions::from_mode(0o600)).unwrap();
    let big_reg = e.0.join("big-registry.json");
    fs::write(
        &big_reg,
        json!({"registry_version":1,"projects":[{"id":"big","label":"Big","manifest":big}]})
            .to_string(),
    )
    .unwrap();
    fs::set_permissions(&big_reg, fs::Permissions::from_mode(0o600)).unwrap();
    let big_opt = lmloop::project::Registry::load(&big_reg)
        .unwrap()
        .options(&e.0.join("state"));
    assert_eq!(big_opt["projects"][0]["eligible"], true, "{big_opt}");
    let (policy, _) = r
        .prepare(
            &e.0.join("state"),
            "demo",
            "browser objective",
            option["revision"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(policy.objective.as_deref(), Some("browser objective"));
    assert!(policy.tasks.is_empty());
    let o = e.lmloop(&[
        "run",
        "CLI objective",
        "--manifest",
        m.to_str().unwrap(),
        "--run-id",
        "r1",
        "--repo",
        e.0.join("repo").to_str().unwrap(),
    ]);
    assert_eq!(o.status.code(), Some(11), "{o:?}");
    assert!(e.prompt(1).contains("Objective:\nCLI objective"));
    let view = lmloop::operator::Operator::new(&e.0.join("state"))
        .view("r1")
        .unwrap();
    let view = serde_json::to_value(view).unwrap();
    assert_eq!(view["sessions_started"], 1);
    assert_eq!(view["max_sessions"], 1);
    assert_eq!(view["complete"], false);
    assert_eq!(view["actions"]["approve"]["available"], false);
    assert_eq!(view["actions"]["resume"]["available"], false);
}

#[test]
fn landed_commit_recovers_without_rerunning_its_session() {
    let e = Env::new("recovery");
    e.act(1, &format!("{PLAN}echo ok > src/a.txt\n"));
    let m = e.manifest(1);
    let o = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .args([
            "--state-root",
            e.0.join("state").to_str().unwrap(),
            "fixture-run",
            "r1",
            "--manifest",
            m.to_str().unwrap(),
        ])
        .env("LMLOOP_FIXTURE_CRASH", "after_cas")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(86), "{o:?}");
    let st = e.run_json();
    assert_eq!(st["phase"], "committing");
    let oid = st["intent"]["commit"].as_str().unwrap().to_string();
    let o = e.lmloop(&["fixture-resume", "r1"]);
    assert_eq!(o.status.code(), Some(10), "{o:?}");
    let st = e.run_json();
    assert_eq!(st["done"].as_array().unwrap().len(), 1);
    assert_eq!(st["done"][0]["commit"], oid);
    // s1 is recovered, not rerun; the loop moves on to s2 (no script: no_progress).
    assert_eq!(st["loop_state"]["sessions_started"], 2);
    assert_eq!(st["failure"]["task"], "s2");
}

#[test]
fn unsafe_and_invalid_findings_keep_the_accepted_version() {
    let e = Env::new("unsafe-findings");
    e.act(1, &format!("{PLAN}printf good > $findings\n"));
    for (n, script) in [
        (2, "rm -f $findings; ln -s /etc/passwd $findings"),
        (3, "rm -f $findings; mkfifo $findings"),
        (4, "rm -f $findings; printf '\\377' > $findings"),
        (5, "printf 'bad\\001' > $findings"),
    ] {
        e.act(
            n,
            &format!("{script}\nprintf -- '- [ ] step {n}\\n' > $plan\n"),
        );
    }
    assert_eq!(e.run(5).status.code(), Some(11));
    let st = e.run_json();
    assert_eq!(st["loop_state"]["findings_version"], 1);
    let reasons: Vec<String> = e
        .kinds("findings_rejected")
        .iter()
        .map(|v| v["data"]["reason"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        reasons,
        [
            "unsafe_file",
            "unsafe_file",
            "not_utf8",
            "control_characters"
        ]
    );
    assert!(e.prompt(5).contains("Worker findings v1"));
    assert!(e.prompt(5).contains("good"));
}

#[test]
fn dirty_or_moved_candidates_never_become_planning_checkpoints() {
    for (name, action) in [
        ("outside", "echo bad > outside.txt"),
        (
            "moved",
            "git -c user.name=t -c user.email=t@example.com commit --allow-empty -qm moved",
        ),
    ] {
        let e = Env::new(name);
        e.act(1, &format!("{PLAN}{action}\n"));
        e.run(2);
        assert_eq!(e.run_json()["phase"], "failed", "{name}");
        assert!(e.kinds("planning_checkpoint").is_empty(), "{name}");
        assert!(
            e.run_json()["done"].as_array().unwrap().is_empty(),
            "{name}: {}",
            e.run_json()
        );
    }
}

#[test]
fn owner_loss_and_stop_now_preserve_work_and_session_budget() {
    use std::time::{Duration, Instant};
    for lost in [false, true] {
        let e = Env::new(if lost { "ownerlost" } else { "stopnow" });
        e.act(1, &format!("{PLAN}echo partial > src/a.txt; echo untracked > src/new.txt; : > $T/ready; sleep 30\n"));
        let m = e.manifest(3);
        let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
        v["loop"]["scopes"] = json!(["src"]);
        fs::write(&m, v.to_string()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_lmloop"))
            .args([
                "--state-root",
                e.0.join("state").to_str().unwrap(),
                "fixture-run",
                "r1",
                "--manifest",
                m.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !e.0.join("ready").exists() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        if lost {
            child.kill().unwrap();
        } else {
            fs::write(e.dir().join("STOP-NOW"), "").unwrap();
        }
        child.wait().unwrap();
        assert_eq!(e.run_json()["loop_state"]["sessions_started"], 1);
        if lost {
            let before = fs::read(e.dir().join("run.json")).unwrap();
            assert_eq!(e.lmloop(&["fixture-resume", "r1"]).status.code(), Some(8));
            assert_eq!(before, fs::read(e.dir().join("run.json")).unwrap());
        } else {
            e.act(2, "grep -qx partial src/a.txt; grep -qx untracked src/new.txt; echo continued > src/a.txt\n");
            e.lmloop(&["fixture-resume", "r1"]);
            assert_eq!(e.run_json()["done"][0]["task"], "s2");
            assert!(!e.head_tree("HEAD:src/new.txt").is_empty());
            assert_eq!(
                fs::read_to_string(e.0.join("repo/src/new.txt")).unwrap(),
                "untracked\n"
            );
            assert!(e.prompt(2).contains("Inspect and continue"));
        }
    }
}

const RPLAN: &str = "printf -- '- [ ] step\\n' > $plan\nprintf '{\"decisions\":[\"a\",\"b\",\"c\"],\"approach\":\"x\",\"exclusions\":\"y\"}' > $(dirname $plan)/review.json\n";

fn pending(e: &Env) -> Value {
    serde_json::to_value(e.op().view("r1").unwrap()).unwrap()["plan_review"].clone()
}

#[test]
fn review_parks_with_budget_one_and_no_commit_then_duplicate_and_stale_are_refused() {
    let e = Env::new("park");
    e.act(1, RPLAN);
    let o = e.review_run(1);
    assert_eq!(o.status.code(), Some(12), "{o:?}");
    assert!(
        e.op().plan_decision("r1", true, 1, "").is_err(),
        "budget spent: nothing could act"
    );
    let e = Env::new("park2");
    e.act(1, RPLAN);
    let o = e.review_run(2);
    assert_eq!(o.status.code(), Some(12), "{o:?}");
    let st = e.run_json();
    assert_eq!(st["phase"], "awaiting_plan_approval");
    assert!(st["done"].as_array().unwrap().is_empty());
    let pr = pending(&e);
    assert_eq!(
        (pr["pending"].clone(), pr["revision"].clone()),
        (json!(true), json!(1))
    );
    assert_eq!(pr["decisions"], json!(["a", "b", "c"]));
    assert!(e.prompt(1).contains("PLANNING ONLY"));
    assert!(
        e.op().resume("r1").is_err(),
        "pending review refuses plain resume"
    );
    assert!(e.op().plan_decision("r1", true, 9, "").is_err());
    assert!(e.op().plan_decision("r1", false, 1, "  ").is_err());
    e.op().plan_decision("r1", true, 1, "").unwrap();
    assert!(
        e.op().plan_decision("r1", true, 1, "").is_err(),
        "duplicate"
    );
    assert!(e.op().plan_decision("r1", false, 1, "no").is_err());
    assert_eq!(e.prompts(), 1);
}

#[test]
fn edit_feedback_drives_a_fresh_planning_session_that_spends_budget_and_reviews_again() {
    let e = Env::new("edit");
    e.act(1, RPLAN);
    e.act(2, RPLAN);
    assert_eq!(e.review_run(3).status.code(), Some(12));
    e.op()
        .plan_decision("r1", false, 1, "use a smaller approach")
        .unwrap();
    let (_, text) = lmloop::serial::status(&e.dir(), "r1").unwrap().unwrap();
    assert!(
        text.contains("revising from your feedback (revision 1 -> 2)"),
        "{text}"
    );
    assert_eq!(pending(&e)["feedback"], "use a smaller approach");
    assert!(e.op().resume("r1").is_ok());
    assert_eq!(e.prompts(), 2);
    assert!(e.prompt(2).contains("use a smaller approach"));
    assert!(e.prompt(2).contains("PLANNING ONLY"));
    let st = e.run_json();
    assert_eq!(st["phase"], "awaiting_plan_approval");
    assert_eq!(st["loop_state"]["sessions_started"], 2);
    let pr = pending(&e);
    assert_eq!(
        (pr["pending"].clone(), pr["revision"].clone()),
        (json!(true), json!(2))
    );
    assert_eq!(pr["prior_feedback"], "use a smaller approach");
    assert!(pr.get("feedback").is_none());
    assert!(
        e.op().plan_decision("r1", true, 1, "").is_err(),
        "retired revision"
    );
}

#[test]
fn related_work_shares_one_gate_but_never_the_final_check() {
    // Splitting an item and finishing the pieces in one session is still a batch.
    for (name, split) in [("batch", ""), ("batch-split", "- [x] store\\n- [x] ui\\n")] {
        let e = Env::new(name);
        let m = e.manifest(4);
        let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
        v["loop"]["require_plan_approval"] = json!(true);
        v["loop"]["batch_related"] = json!(true);
        fs::write(&m, v.to_string()).unwrap();
        e.act(
            1,
            &format!("{RPLAN}printf -- '- [ ] link\\n- [ ] journey\\n' >> $plan\n"),
        );
        e.act(2, &format!("echo ok > src/a.txt\necho linked > src/b.txt\necho builder-verdict > $findings\nprintf -- '{split}- [x] step\\n- [x] link\\n- [ ] journey\\n' > $plan\n"));
        e.act(3, &format!("echo independently-checked > $findings\nprintf -- '{split}- [x] step\\n- [x] link\\n- [x] journey\\n' > $plan\n"));
        let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
        assert_eq!(
            out.status.code(),
            Some(12),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        e.op().plan_decision("r1", true, 1, "").unwrap();
        e.op().resume("r1").unwrap();
        assert!(e.op().view("r1").unwrap().complete);
        assert!(e.prompt(1).contains("milestones"));
        assert!(e.prompt(2).contains("related"));
        assert!(e.prompt(3).contains("first unchecked one): journey"));
        assert!(!e.prompt(3).contains("builder-verdict"));
        assert_eq!(e.prompts(), 3);
        assert_eq!(e.kinds("gate_finished").len(), 1);
        assert_eq!(e.kinds("task_committed").len(), 1);
    }
}

#[test]
fn reviewed_plan_cannot_skip_a_session_or_reuse_old_findings() {
    for (name, plan) in [
        ("skip", "- [x] step\\n- [x] journey"),
        ("drop", "- [x] step"),
        ("drop-first", "- [ ] journey"),
        ("later", "- [ ] step\\n- [x] journey"),
        ("rewrite", "- [ ] different\\n- [ ] journey"),
        ("rewrite-later", "- [x] step\\n- [ ] different"),
    ] {
        let e = Env::new(name);
        e.act(1, &format!("{RPLAN}echo '- [ ] journey' >> $plan\n"));
        e.act(
            2,
            &format!(
                "echo ok > src/a.txt\necho checked > $findings\nprintf -- '{plan}\\n' > $plan\n"
            ),
        );
        assert_eq!(e.review_run(3).status.code(), Some(12));
        e.op().plan_decision("r1", true, 1, "").unwrap();
        e.op().resume("r1").unwrap();
        assert!(!e.op().view("r1").unwrap().complete, "{name}");
        assert_eq!(e.run_json()["plan"]["version"], 1, "{name}");
        assert!(e.prompt(3).contains("first unchecked one): step"));
        assert!(!e.prompt(2).contains("update was refused"), "{name}");
        assert!(e.prompt(3).contains("update was refused"), "{name}");
    }
    let e = Env::new("stale-evidence");
    e.act(1, &format!("{RPLAN}echo stale > $findings\n"));
    e.act(
        2,
        "echo ok > src/a.txt\nprintf -- '- [x] step\\n' > $plan\n",
    );
    e.act(3, "echo expected ok, observed ok > $findings\n");
    assert_eq!(e.review_run(3).status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    assert_eq!(e.prompts(), 3);
    assert_eq!(e.kinds("gate_finished").len(), 1);
    assert!(e.op().view("r1").unwrap().complete);
}

#[test]
fn a_gap_found_in_the_final_check_is_fixed_then_checked_again_in_a_fresh_session() {
    let e = Env::new("final-gap");
    let m = e.manifest(8);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    v["loop"]["batch_related"] = json!(true);
    fs::write(&m, v.to_string()).unwrap();
    e.act(1, RPLAN);
    e.act(
        2,
        "echo ok > $findings\nsed -i 's/^- \\[ \\] step/- [ ] close gap\\n&/' $plan\n",
    );
    e.act(
        3,
        "echo fixed > src/a.txt\nsed -i 's/^- \\[ \\] close/- [x] close/' $plan\n",
    );
    e.act(
        4,
        "echo all ok > $findings\nsed -i 's/^- \\[ \\] step/- [x] step/' $plan\n",
    );
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    assert!(e.prompt(2).contains("every such requirement in the goal"));
    assert!(e.prompt(3).contains("first unchecked one): close gap"));
    assert!(e.prompt(4).contains("every such requirement in the goal"));
    assert!(e.prompt(4).contains("outrank ticks, tests"));
    assert!(!e.prompt(3).contains("outrank ticks, tests"));
    assert!(e.op().view("r1").unwrap().complete);
}

#[test]
fn rewording_finished_lines_never_costs_a_passing_final_check() {
    let e = Env::new("trim-done");
    e.act(1, &format!("{RPLAN}echo '- [ ] journey' >> $plan\n"));
    e.act(
        2,
        "echo ok > src/a.txt\necho ok > $findings\nsed -i 's/^- \\[ \\] step/- [x] step/' $plan\n",
    );
    // No room for the fix line, so the worker trims a finished one to fit.
    e.act(3, "echo fixed > src/a.txt\necho ok > $findings\nprintf -- '- [x] st\\n- [x] fixed a\\n- [ ] journey\\n' > $plan\n");
    // The clean final check merges finished lines and rewords the one it ticks.
    e.act(
        4,
        "echo all ok > $findings\nprintf -- '- [x] s, fixed\\n- [x] all 58 checks pass\\n' > $plan\n",
    );
    assert_eq!(e.review_run(6).status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    assert!(e.kinds("plan_rejected").is_empty());
    assert!(e.op().view("r1").unwrap().complete);
    assert_eq!(e.prompts(), 4);
}

#[test]
fn reworded_rechecks_stop_the_run_until_the_operator_resumes() {
    for batch in [true, false] {
        let e = Env::new(if batch { "stall" } else { "stall-legacy" });
        let m = e.manifest(30);
        let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
        v["loop"]["require_plan_approval"] = json!(true);
        v["loop"]["batch_related"] = json!(batch);
        fs::write(&m, v.to_string()).unwrap();
        e.act(1, &format!("{RPLAN}echo '- [ ] journey' >> $plan\n"));
        // Every session commits and gets a plan version accepted, yet nothing closes.
        for n in 2..=11 {
            e.act(
                n,
                &format!(
                    "echo {n} > src/a.txt\nsed -i '/^- \\[ \\] step/i - [x] re-ran {n}' $plan\n"
                ),
            );
        }
        let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(12));
        e.op().plan_decision("r1", true, 1, "").unwrap();
        e.op().resume("r1").unwrap();
        if !batch {
            assert_ne!(e.run_json()["failure"]["reason"], "stalled");
            assert!(e.prompts() > 11);
            continue;
        }
        assert_eq!(e.run_json()["failure"]["reason"], "stalled");
        assert_eq!((e.prompts(), e.kinds("task_committed").len()), (9, 8));
        e.act(10, "echo done > src/a.txt\necho ok > $findings\nsed -i 's/^- \\[ \\] step/- [x] step/' $plan\n");
        e.act(
            11,
            "echo ok2 > $findings\nsed -i 's/^- \\[ \\] journey/- [x] journey/' $plan\n",
        );
        e.op().resume("r1").unwrap();
        assert!(e.op().view("r1").unwrap().complete);
    }
}

#[test]
fn reviewed_plan_starts_open_and_can_split_in_place() {
    let bad = Env::new("prechecked");
    bad.act(1, &RPLAN.replace("[ ]", "[x]"));
    assert_eq!(bad.review_run(3).status.code(), Some(10));
    let e = Env::new("split");
    e.act(1, RPLAN);
    e.act(
        2,
        "echo ok > src/a.txt\nprintf -- '- [x] part\\n- [ ] step\\n' > $plan\n",
    );
    e.act(3, "printf -- '- [x] part\\n- [x] step\\n' > $plan\necho expected ok, observed ok > $findings\n");
    assert_eq!(e.review_run(3).status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    assert!(e.op().view("r1").unwrap().complete);
    assert!(e.prompt(3).contains("- [x] part"));
    // A fix made during the last check buys a fresh check, not a tick; a clean check ticks it.
    assert!(e.prompt(2).contains(
        "If no `todo` is left and you changed no code, tick this item `- [x]` in plan.md now"
    ));
    assert!(e.prompt(3).contains("Final check: check every requirement"));
}

#[test]
fn follow_up_adopts_worktree_parks_for_plan_approval_and_merges_full_branch() {
    let e = Env::new("follow-up");
    let wt_root = e.0.join("worktrees");
    mkdir_private(&wt_root);
    let m = e.manifest(4);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["worktree"] = json!({ "root": wt_root, "branch_prefix": "wt" });
    v["loop"]["require_plan_approval"] = json!(false);
    fs::write(&m, v.to_string()).unwrap();

    // Parent completes in one session without upfront plan approval, leaving worktree unmerged.
    e.act(
        1,
        "echo parent-work > src/a.txt\necho ok > $findings\nprintf -- '- [x] ship initial feature\\n' > $plan\n",
    );
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");

    let pview = e.op().view("r1").unwrap();
    assert!(pview.complete);
    assert!(pview.actions.follow_up.available);
    assert!(pview.actions.merge.available);
    assert_eq!(pview.followed_by, None);
    let branch = pview.branch.clone().unwrap();

    // Child planning session receives parent context and parks for approval even though parent
    // had require_plan_approval = false.
    e.act(
        2,
        "printf -- '- [ ] update b\\n' > $plan\nprintf '{\"decisions\":[\"update b only\",\"keep a untouched\",\"run gate\"],\"approach\":\"edit src/b.txt\",\"exclusions\":\"none\"}\\n' > $(dirname $plan)/review.json\n",
    );
    let mut ready = false;
    let res = e
        .op()
        .follow_up_with_ready("r1", "r2", "also update src/b.txt", || ready = true)
        .unwrap();
    assert!(ready);
    assert_eq!(res.outcome, "awaiting_plan_approval");
    assert!(e.prompt(2).contains("Follow-up on completed run r1"));
    assert!(e.prompt(2).contains("also update src/b.txt"));
    assert!(e.prompt(2).contains("ship initial feature"));

    // Parent is now linked and refuses both merge and a second follow-up.
    let pview = e.op().view("r1").unwrap();
    assert_eq!(pview.followed_by.as_deref(), Some("r2"));
    assert!(!pview.actions.merge.available);
    assert!(pview.actions.merge.reason.contains("continued by run r2"));
    assert!(!pview.actions.follow_up.available);
    assert!(
        pview
            .actions
            .follow_up
            .reason
            .contains("continued by run r2")
    );
    assert!(
        e.op()
            .merge("r1")
            .unwrap_err()
            .message
            .contains("continued by run r2")
    );
    assert!(
        e.op()
            .follow_up_with_ready("r1", "r3", "second follow-up", || {})
            .unwrap_err()
            .message
            .contains("continued by run r2")
    );
    let fup_ev = e.kinds("follow_up_started");
    assert_eq!(fup_ev.len(), 1);
    assert_eq!(fup_ev[0]["data"]["child_run"], "r2");

    // Child view shows parent link, same branch, and pending plan review.
    let cview = e.op().view("r2").unwrap();
    assert_eq!(cview.parent_run.as_deref(), Some("r1"));
    assert_eq!(cview.branch.as_deref(), Some(branch.as_str()));
    assert!(cview.plan_review.as_ref().unwrap().pending);

    // Approve plan; first build session fails once, then failed-run resume succeeds and completes.
    e.op().plan_decision("r2", true, 1, "").unwrap();
    e.act(3, "exit 1\n");
    let fail_res = e.op().resume("r2").unwrap();
    assert_eq!(fail_res.outcome, "task_failed");
    assert!(e.op().view("r2").unwrap().actions.resume.available);

    e.act(
        4,
        "echo follow-up-work > src/b.txt\necho ok > $findings\nprintf -- '- [x] update b\\n' > $plan\n",
    );
    let ok_res = e.op().resume("r2").unwrap();
    assert_eq!(ok_res.outcome, "complete");

    let cview = e.op().view("r2").unwrap();
    assert!(cview.complete);
    assert!(cview.actions.merge.available);
    assert!(cview.actions.follow_up.available);
    let ds = cview.diffstat.as_deref().unwrap_or("");
    assert!(
        ds.contains("src/a.txt") && ds.contains("src/b.txt"),
        "diffstat: {ds}"
    );

    // Merging child lands both parent and child commits onto base and closes the worktree.
    let merged = e.op().merge("r2").unwrap();
    assert!(merged.landed);
    assert_eq!(
        fs::read_to_string(e.0.join("repo/src/a.txt")).unwrap(),
        "parent-work\n"
    );
    assert_eq!(
        fs::read_to_string(e.0.join("repo/src/b.txt")).unwrap(),
        "follow-up-work\n"
    );
    assert!(!wt_root.join("r1").exists());

    // After merge, child refuses follow-up cleanly.
    let merged_view = e.op().view("r2").unwrap();
    assert!(!merged_view.actions.follow_up.available);
    assert!(!merged_view.actions.merge.available);
    assert!(
        e.op()
            .follow_up_with_ready("r2", "r4", "too late", || {})
            .is_err()
    );
}

#[test]
fn approval_resumes_autonomous_work_and_all_checked_completes() {
    let e = Env::new("approve");
    e.act(1, RPLAN);
    e.act(2, "echo 2 > src/a.txt\nprintf -- '- [x] step\\n' > $plan\necho expected 2, observed 2 > $findings\n");
    assert_eq!(e.review_run(2).status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(st["done"].as_array().unwrap().len(), 1);
    assert_eq!(st["loop_state"]["sessions_started"], 2);
    assert!(e.prompt(2).contains("Operator-approved plan summary"));
    assert!(!e.prompt(2).contains("PLANNING ONLY"));
    assert!(e.prompt(1).contains("Cover the whole goal"));
    assert!(!e.prompt(1).contains("use at most 1 item"));
    assert!(e.prompt(1).contains("observable behavior"));
    assert!(e.prompt(2).contains("Final check: check every requirement"));
    assert!(e.prompt(2).contains("expected vs observed"));
    assert!(
        e.prompt(2)
            .contains("item (the first unchecked one): step\n")
    );
    assert!(!e.prompt(1).contains("first unchecked one"));
    let view = serde_json::to_value(e.op().view("r1").unwrap()).unwrap();
    assert_eq!(view["checklist"], "- [x] step\n");
    assert_eq!(view["findings"], "expected 2, observed 2");
    let pr = pending(&e);
    assert_eq!(
        (pr["approved"].clone(), pr["pending"].clone()),
        (json!(true), json!(false))
    );
}

#[test]
fn unchecked_budget_end_is_stopped_and_no_commit_is_never_complete() {
    let e = Env::new("unchecked");
    e.act(1, RPLAN);
    e.act(
        2,
        "echo 2 > src/a.txt\nprintf -- '- [x] step\\n- [ ] more\\n' > $plan\n",
    );
    assert_eq!(e.review_run(2).status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    assert_ne!(e.run_json()["phase"], "complete");
    let f = Env::new("nocommit");
    f.act(1, RPLAN);
    f.act(2, "printf -- '- [x] step\\n' > $plan\n");
    assert_eq!(f.review_run(2).status.code(), Some(12));
    f.op().plan_decision("r1", true, 1, "").unwrap();
    f.op().resume("r1").unwrap();
    assert_ne!(f.run_json()["phase"], "complete");
}

#[test]
fn dirty_planning_and_missing_or_unsafe_review_fail_closed() {
    let e = Env::new("dirty");
    e.act(1, &format!("{RPLAN}echo oops > src/a.txt\n"));
    assert_eq!(e.review_run(2).status.code(), Some(10));
    assert_eq!(
        fs::read_to_string(e.0.join("repo/src/a.txt")).unwrap(),
        "oops\n"
    );
    assert!(e.run_json()["done"].as_array().unwrap().is_empty());
    for (name, review) in [
        ("missing", "".to_string()),
        ("two", "printf '{\"decisions\":[\"a\"],\"approach\":\"x\",\"exclusions\":\"y\"}' > $(dirname $plan)/review.json\n".into()),
        ("extra", "printf '{\"decisions\":[\"a\",\"b\",\"c\"],\"approach\":\"x\",\"exclusions\":\"y\",\"z\":1}' > $(dirname $plan)/review.json\n".into()),
        ("big", "head -c 3000 /dev/zero | tr '\\0' a > $(dirname $plan)/review.json\n".into()),
    ] {
        let f = Env::new(name);
        f.act(1, &format!("{PLAN}{review}"));
        assert_eq!(f.review_run(2).status.code(), Some(10), "{name}");
        assert_eq!(f.run_json()["failure"]["reason"], "review_invalid", "{name}");
    }
}

#[test]
fn budget_final_nodiff_and_cas_recovery_complete_and_dirty_edit_resume_refuses() {
    // 1. Budget-final no-diff checklist update at exact gated HEAD completes instead of stopping.
    let e = Env::new("nodiff-done");
    e.act(
        1,
        "printf -- '- [ ] code\\n- [ ] check\\n' > $plan\n\
         printf '{\"decisions\":[\"a\",\"b\",\"c\"],\"approach\":\"x\",\"exclusions\":\"y\"}' > $(dirname $plan)/review.json\n",
    );
    e.act(
        2,
        "echo done > src/a.txt\nprintf -- '- [x] code\\n- [ ] check\\n' > $plan\n",
    );
    e.act(3, "printf -- '- [x] code\\n- [x] check\\n' > $plan\necho expected done, observed done > $findings\n");
    assert_eq!(e.review_run(3).status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{st}");
    assert_eq!(st["loop_state"]["sessions_started"], 3);
    assert_eq!(st["done"].as_array().unwrap().len(), 1);
    let view = e.op().view("r1").unwrap();
    assert!(view.complete);
    assert!(!view.actions.approve.available);
    assert!(!view.actions.request_changes.available);

    // 2. Final-session CAS recovery with all items checked ends Complete without spending budget.
    let c = Env::new("cas-done");
    c.act(1, RPLAN);
    c.act(
        2,
        "echo ok > src/a.txt\nprintf -- '- [x] step\\n' > $plan\necho expected ok, observed ok > $findings\n",
    );
    assert_eq!(c.review_run(2).status.code(), Some(12));
    c.op().plan_decision("r1", true, 1, "").unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .args([
            "--state-root",
            c.0.join("state").to_str().unwrap(),
            "fixture-resume",
            "r1",
        ])
        .env("LMLOOP_FIXTURE_CRASH", "after_cas")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(86), "{o:?}");
    assert_eq!(c.run_json()["phase"], "committing");
    let o = c.lmloop(&["fixture-resume", "r1"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let st = c.run_json();
    assert_eq!(st["phase"], "complete", "{st}");
    assert_eq!(st["loop_state"]["sessions_started"], 2);
    assert_eq!(c.prompts(), 2);

    // 3. Dirty repo after an edit decision refuses resume without launching a worker or losing edits.
    let d = Env::new("dirty-edit");
    d.act(1, RPLAN);
    assert_eq!(d.review_run(3).status.code(), Some(12));
    d.op().plan_decision("r1", false, 1, "tighten").unwrap();
    fs::write(d.0.join("repo/src/a.txt"), "local-edit\n").unwrap();
    let o = d.lmloop(&["fixture-resume", "r1"]);
    assert_eq!(o.status.code(), Some(8), "{o:?}");
    assert_eq!(d.prompts(), 1);
    assert_eq!(
        fs::read_to_string(d.0.join("repo/src/a.txt")).unwrap(),
        "local-edit\n"
    );
}

#[test]
fn completed_reviewed_runs_retain_their_branch_and_worktree_with_unchanged_base() {
    let e = Env::new("retain");
    mkdir_private(&e.0.join("worktrees"));
    e.act(1, RPLAN);
    e.act(
        2,
        "echo 2 > src/a.txt\nprintf -- '- [x] step\\n' > $plan\n\
         printf 'files: src/a.txt\\nexpected: candidate retained for review, observed: gated commit holds the edits\\nnext risk: none\\n' > $findings\n",
    );
    let m = e.manifest(2);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    v["worktree"] = json!({"root": e.0.join("worktrees"), "branch_prefix": "retain"});
    fs::write(&m, v.to_string()).unwrap();
    let base = e.head_tree("HEAD");
    let o = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(12), "{o:?}");
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    // The completed candidate stays reviewable: branch and worktree retained, base untouched.
    let wt = &st["worktree"];
    assert_eq!(wt["branch"], "retain/r1", "{st}");
    let dir = PathBuf::from(wt["path"].as_str().unwrap());
    assert!(dir.is_dir(), "worktree retained: {}", dir.display());
    e.git(&["show-ref", "--verify", "refs/heads/retain/r1"]);
    assert_eq!(e.head_tree("HEAD"), base, "base checkout moved");
    assert!(
        e.kinds("worktree_closed").is_empty(),
        "{:?}",
        e.kinds("worktree_closed")
    );
    assert_eq!(e.kinds("run_completed").len(), 1);
    // The final tick's updated findings were accepted.
    assert!(
        st["loop_state"]["findings_version"].as_u64().unwrap() >= 1,
        "{st}"
    );
}

#[test]
fn loop_context_window_controls_handoff_threshold_event_window_and_resume() {
    // 1. Invalid loop.context_window values and manual runner launch --context-window are rejected.
    let v_env = Env::new("ctx-valid");
    let m = v_env.manifest(3);
    let base: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    for bad in [0u64, 32_767, 1_048_577] {
        let mut w = base.clone();
        w["loop"]["context_window"] = json!(bad);
        fs::write(&m, w.to_string()).unwrap();
        let o = v_env.lmloop(&["fixture-run", "bad", "--manifest", m.to_str().unwrap()]);
        assert_eq!(o.status.code(), Some(2), "bad={bad}");
    }
    let mut manual_flag = base.clone();
    manual_flag["worker"]["argv"] = json!([
        v_env.worker(),
        "runner",
        "launch",
        "--context-window",
        "65536",
        "{plan_file}",
        "{findings_file}"
    ]);
    fs::write(&m, manual_flag.to_string()).unwrap();
    assert_eq!(
        v_env
            .lmloop(&["fixture-run", "bad", "--manifest", m.to_str().unwrap()])
            .status
            .code(),
        Some(2)
    );

    // 2. 64k window: cuts at two-thirds (43690), records window=65536, and stays stable across resume.
    let e64 = Env::new("ctx-64k");
    e64.act(1, PLAN);
    e64.act(
        2,
        "echo partial > src/a.txt\n\
         echo '{\"type\":\"session\",\"id\":\"pi_64k\"}'\n\
         echo '{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"toolUse\",\"usage\":{\"totalTokens\":43690}}}'\n\
         sleep 2\n\
         exit 0\n",
    );
    // Session 3 stops cleanly via failure so we exercise resume preserving loop.context_window.
    e64.act(3, "exit 1\n");
    let m64 = e64.manifest(4);
    let mut v64: Value = serde_json::from_slice(&fs::read(&m64).unwrap()).unwrap();
    v64["loop"]["context_window"] = json!(65_536);
    fs::write(&m64, v64.to_string()).unwrap();
    let o = e64.lmloop(&["fixture-run", "r1", "--manifest", m64.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(10), "{o:?}");
    let st = e64.run_json();
    assert_eq!(st["policy"]["loop"]["context_window"], 65_536);
    let handoffs = e64.kinds("context_handoff");
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0]["data"]["tokens"], 43_690);
    assert_eq!(handoffs[0]["data"]["window"], 65_536);
    // Resume preserves 65_536 and finishes.
    e64.act(
        4,
        "test \"$(cat src/a.txt)\" = partial || exit 1\n\
         echo done > src/a.txt\n\
         printf -- '- [x] step\\n' > $plan\n",
    );
    let o = e64.lmloop(&["fixture-resume", "r1"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let st = e64.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(st["policy"]["loop"]["context_window"], 65_536);

    // 3. 1m window: old 96k threshold (65536 and 98304) does NOT cut; 699050 cuts with window=1048576.
    let e1m = Env::new("ctx-1m");
    e1m.act(1, PLAN);
    e1m.act(
        2,
        "echo first > src/a.txt\n\
         echo '{\"type\":\"session\",\"id\":\"pi_1m_nocut\"}'\n\
         echo '{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"toolUse\",\"usage\":{\"totalTokens\":65536}}}'\n\
         echo '{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"toolUse\",\"usage\":{\"totalTokens\":98304}}}'\n\
         echo '{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"stop\",\"usage\":{\"totalTokens\":98304}}}'\n\
         echo '{\"type\":\"agent_end\",\"willRetry\":false}'\n\
         echo '{\"type\":\"agent_settled\",\"aborted\":false}'\n\
         printf -- '- [x] step\\n- [ ] more\\n' > $plan\n\
         exit 0\n",
    );
    e1m.act(
        3,
        "echo second > src/b.txt\n\
         echo '{\"type\":\"step_finish\",\"sessionID\":\"oc_1m_cut\",\"part\":{\"reason\":\"tool-calls\",\"tokens\":{\"input\":699050}}}'\n\
         sleep 2\n\
         exit 0\n",
    );
    e1m.act(
        4,
        "test \"$(cat src/b.txt)\" = second || exit 1\n\
         echo final > src/b.txt\n\
         printf -- '- [x] step\\n- [x] more\\n' > $plan\n",
    );
    let m1m = e1m.manifest(4);
    let mut v1m: Value = serde_json::from_slice(&fs::read(&m1m).unwrap()).unwrap();
    v1m["loop"]["context_window"] = json!(1_048_576);
    fs::write(&m1m, v1m.to_string()).unwrap();
    let o = e1m.lmloop(&["fixture-run", "r1", "--manifest", m1m.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let st = e1m.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    let handoffs = e1m.kinds("context_handoff");
    assert_eq!(handoffs.len(), 1, "only s3 should cut, not s2 at 98304");
    assert_eq!(handoffs[0]["task"], "s3");
    assert_eq!(handoffs[0]["data"]["tokens"], 699_050);
    assert_eq!(handoffs[0]["data"]["window"], 1_048_576);

    // 4. Built-in runner launch receives internal --context-window <N> right before prompt.
    let prop = Env::new("ctx-prop");
    let fake_runner = prop.0.join("fake-lmloop");
    let argv_log = prop.0.join("argv.log");
    fs::write(
        &fake_runner,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n\
             printf '{{\"type\":\"step_start\",\"sessionID\":\"ses_prop\"}}\\n'\n\
             printf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_prop\",\"part\":{{\"reason\":\"stop\"}}}}\\n'\n",
            argv_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_runner, fs::Permissions::from_mode(0o700)).unwrap();
    let mp = prop.manifest(1);
    let mut vp: Value = serde_json::from_slice(&fs::read(&mp).unwrap()).unwrap();
    vp["worker"]["argv"] = json!([
        fake_runner,
        "runner",
        "launch",
        "--plan-file",
        "{plan_file}",
        "--findings-file",
        "{findings_file}"
    ]);
    vp["loop"]["context_window"] = json!(1_048_576);
    fs::write(&mp, vp.to_string()).unwrap();
    let _ = prop.lmloop(&["fixture-run", "r1", "--manifest", mp.to_str().unwrap()]);
    let logged: Vec<String> = fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let idx = logged
        .iter()
        .position(|a| a == "--context-window")
        .expect("missing --context-window");
    assert_eq!(logged[idx + 1], "1048576");
    assert!(
        logged[idx + 2].contains("continue the objective"),
        "expected prompt immediately after --context-window: {logged:?}"
    );
}

#[test]
fn each_final_check_gets_its_own_session_and_fresh_findings() {
    let e = Env::new("area-checks");
    let tick = |n: &str| format!("sed -i 's/^- \\[ \\] {n}/- [x] {n}/' $plan\n");
    let (keys, data) = (tick("Final check, keys"), tick("Final check, data"));
    e.act(1, &format!("{RPLAN}printf -- '- [ ] two\\n- [ ] Final check, keys: a\\n- [ ] Final check, data: b\\n' >> $plan\n"));
    // Work may be batched, but not together with a final check.
    let work = tick("step") + &tick("two");
    e.act(
        2,
        &format!("echo ok > src/a.txt\necho s2 > $findings\n{work}{keys}"),
    );
    e.act(
        3,
        &format!("echo ok3 > src/a.txt\necho s3 > $findings\nsed -i 's/^- .x. Final/- [ ] Final/' $plan\n{work}"),
    );
    e.act(4, &format!("echo s4 > $findings\n{keys}"));
    e.act(5, &format!("echo s5 > $findings\n{data}"));
    let m = e.manifest(12);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    v["loop"]["batch_related"] = json!(true);
    fs::write(&m, v.to_string()).unwrap();
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    assert!(e.prompt(2).contains("Stop before the first final check"));
    assert!(e.prompt(4).contains("Final check: check every requirement"));
    assert!(e.prompt(3).contains("\ns2"));
    assert!(!e.prompt(4).contains("\ns3"), "a check forms its own view");
    assert!(e.prompt(5).contains("Final check: check every requirement"));
    assert_eq!(e.kinds("plan_rejected").len(), 1);
    assert!(e.op().view("r1").unwrap().complete);
}

#[test]
fn batch_related_final_check_cannot_close_in_a_code_changing_session() {
    let e = Env::new("final-code-change");
    let data = "- [x] step\\n- [x] Final check, data: check data\\n- [ ] journey\\n";
    let done = data.replace("[ ] journey", "[x] journey");
    e.act(
        1,
        &format!(
            "{RPLAN}printf -- '- [ ] Final check, data: check data\\n- [ ] journey\\n' >> $plan\n"
        ),
    );
    e.act(2, "echo v1 > src/a.txt\nsed -i '1s/\\[ \\]/[x]/' $plan\n");
    // Handoff, gate retry and ordinary sessions must all leave the check open after a fix.
    e.act(3, &format!("echo partial > src/a.txt\n{OC_FULL}"));
    e.act(
        4,
        &format!("echo fix1 > src/a.txt\necho s4 > $findings\nprintf -- '{data}' > $plan\n"),
    );
    e.act(
        5,
        &format!("echo s5 > $findings\nprintf -- '{data}' > $plan\n"),
    );
    for (n, value) in [(6, "FAIL"), (7, "fix2"), (8, "fix3")] {
        e.act(
            n,
            &format!(
                "echo {value} > src/a.txt\necho s{n} > $findings\nprintf -- '{done}' > $plan\n"
            ),
        );
    }
    e.act(
        9,
        &format!("echo s9 > $findings\nprintf -- '{done}' > $plan\n"),
    );
    let m = e.manifest(12);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    v["loop"]["batch_related"] = json!(true);
    fs::write(&m, v.to_string()).unwrap();
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(12));
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();

    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(e.prompts(), 9, "no spurious retry on valid clean ticks");
    assert_eq!(e.kinds("context_handoff").len(), 1);
    assert_eq!(e.kinds("task_retry").len(), 1);
    assert_eq!(
        st["done"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["task"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["s2", "s4", "s7", "s8"],
        "gated commits must be preserved even when premature final-check ticks are refused"
    );
    let rejected = e.kinds("plan_rejected");
    assert_eq!(
        rejected.len(),
        3,
        "s4, s7, and s8 must be refused: {rejected:?}"
    );
    for (ev, task) in rejected.iter().zip(["s4", "s7", "s8"]) {
        assert_eq!(ev["task"], task);
        let reason = ev["data"]["reason"].as_str().unwrap();
        assert!(
            reason.contains("fresh session"),
            "refusal should explain fresh-session requirement: {reason}"
        );
    }
    assert!(
        e.prompt(5)
            .contains("first unchecked one): Final check, data: check data")
    );
    assert!(e.prompt(5).contains("update was refused"));
    assert!(e.prompt(5).contains("fresh session"));
    assert!(e.prompt(6).contains("first unchecked one): journey"));
    assert!(!e.prompt(6).contains("update was refused"));
    assert!(e.prompt(8).contains("first unchecked one): journey"));
    assert!(e.prompt(8).contains("update was refused"));
    assert!(e.prompt(9).contains("first unchecked one): journey"));
    assert!(e.prompt(9).contains("update was refused"));
}

#[test]
fn local_review_runs_draft_critique_revise_build_audit_repair_integration_improve_compare() {
    let e = Env::new("local-review");
    let m = e.manifest(5);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    mkdir_private(&e.0.join("wt"));
    v["worktree"] = json!({"root": e.0.join("wt"), "branch_prefix": "lmloop"});
    v["loop"]["local_review"] = json!({
        "reviewer": "pc-llama-swap/Qwen4-35B-A3B:q8",
        "refinement_rounds": 1,
        "vision": false
    });
    fs::write(&m, v.to_string()).unwrap();

    // s1: Draft plan + CONTRACTS.md
    e.act(
        1,
        &format!("{RPLAN}echo 'INV-1: a.txt is non-empty' > \"$(dirname $plan)/CONTRACTS.md\"\n"),
    );
    // s2: Critique writes verdict.json in isolated review dir
    e.act(
        2,
        "echo '{\"verdict\":\"revise\",\"summary\":\"tighten step\",\"issues\":[\"specify expected value\"]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    // s3: Revise plan + CONTRACTS.md -> parks for operator approval
    e.act(
        3,
        "printf -- '- [ ] step v2\\n- [ ] Final check, verify\\n' > $plan\nprintf '{\"decisions\":[\"a\",\"b\",\"c\"],\"approach\":\"x2\",\"exclusions\":\"y\"}' > $(dirname $plan)/review.json\necho 'INV-1: a.txt holds v2' > \"$(dirname $plan)/CONTRACTS.md\"\n",
    );
    // s4: Build step v2
    e.act(
        4,
        "echo v1 > src/a.txt\necho ok > $findings\nsed -i 's/^- \\[ \\] step v2/- [x] step v2/' $plan\n",
    );
    // s5: Milestone Audit rejects -> Repair
    e.act(
        5,
        "echo '{\"verdict\":\"repair\",\"summary\":\"wrong value\",\"issues\":[\"a.txt must be v2\"]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    // s6: Repair writes v2 (does not touch plan)
    e.act(6, "echo v2 > src/a.txt\necho fixed > $findings\n");
    // s7: Milestone Audit approves -> Build (final check item remains)
    e.act(
        7,
        "echo '{\"verdict\":\"approve\",\"summary\":\"milestone ok\",\"issues\":[]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    // s8: Clean final-check build ticks final item without code changes
    e.act(
        8,
        "echo verified > $findings\nsed -i 's/^- \\[ \\] Final check, verify/- [x] Final check, verify/' $plan\n",
    );
    // s9: Audit final check -> approves -> Integration
    e.act(
        9,
        "echo '{\"verdict\":\"approve\",\"summary\":\"final check ok\",\"issues\":[]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    // s10: Integration suggests improve -> spawns sibling branch
    e.act(
        10,
        "echo '{\"verdict\":\"improve\",\"summary\":\"polish output\",\"issues\":[\"add trailing detail\"]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    // s11: Improve commits on sibling branch
    e.act(11, "echo v3 > src/a.txt\necho refined > $findings\n");
    // s12: Blind Compare chooses T (tie -> keep incumbent v2, revert pointer to incumbent)
    e.act(
        12,
        "echo '{\"verdict\":\"compare\",\"summary\":\"equivalent\",\"issues\":[],\"winner\":\"T\"}' > \"$(dirname $plan)/verdict.json\"\n",
    );

    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(12),
        "expected review pause: {:?}",
        out
    );
    assert!(
        e.prompt(2)
            .contains("INDEPENDENT CRITIC SESSION (Critique)")
    );
    assert!(e.prompt(3).contains("specify expected value"));

    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();

    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(e.prompts(), 12);
    assert!(e.prompt(5).contains("INDEPENDENT CRITIC SESSION (Audit)"));
    assert!(e.prompt(6).contains("REPAIR SESSION"));
    assert!(
        e.prompt(10)
            .contains("INDEPENDENT CRITIC SESSION (Integration)")
    );
    assert!(e.prompt(11).contains("IMPROVE SESSION"));
    assert!(
        e.prompt(12)
            .contains("INDEPENDENT CRITIC SESSION (Compare)")
    );
    let wt = PathBuf::from(st["worktree"]["path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(wt.join("src/a.txt")).unwrap().trim(),
        "v2"
    );
    assert_eq!(e.kinds("comparison").len(), 1);
    assert_eq!(e.kinds("comparison")[0]["data"]["improved"], json!(false));
    assert_eq!(e.kinds("local_verdict").len(), 6);
    // Regression: read_state/status must accept the completed run even when Compare popped
    // the Improve commit and left sessions_started - prev_commit > max_sessions (12 - 6 > 5).
    let status_out = e.lmloop(&["status", "r1"]);
    assert!(
        status_out.status.success(),
        "status failed after lost compare: {:?}",
        status_out
    );
}

fn audit_fixture(name: &str) -> (Env, PathBuf) {
    let e = Env::new(name);
    let m = e.manifest(12);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    mkdir_private(&e.0.join("wt"));
    v["worktree"] = json!({"root": e.0.join("wt"), "branch_prefix": "lmloop"});
    v["loop"]["local_review"] = json!({
        "reviewer": "pc-llama-swap/Qwen4-35B-A3B",
        "refinement_rounds": 0,
        "vision": false
    });
    fs::write(&m, v.to_string()).unwrap();

    // s1: Draft plan + CONTRACTS.md
    e.act(
        1,
        &format!("{RPLAN}echo 'INV-1: a.txt is non-empty' > \"$(dirname $plan)/CONTRACTS.md\"\n"),
    );
    // s2: Critique
    e.act(
        2,
        "echo '{\"verdict\":\"revise\",\"summary\":\"tighten step\",\"issues\":[\"specify expected value\"]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    // s3: Revise -> parks for operator approval
    e.act(
        3,
        "printf -- '- [ ] step v2\\n- [ ] Final check, verify\\n' > $plan\nprintf '{\"decisions\":[\"a\",\"b\",\"c\"],\"approach\":\"x2\",\"exclusions\":\"y\"}' > $(dirname $plan)/review.json\necho 'INV-1: a.txt holds v2' > \"$(dirname $plan)/CONTRACTS.md\"\n",
    );
    // s4: Build step v2 -> advances to Audit(step v2)
    e.act(
        4,
        "echo v2 > src/a.txt\necho ok > $findings\nsed -i 's/^- \\[ \\] step v2/- [x] step v2/' $plan\n",
    );
    (e, m)
}

#[test]
fn local_review_resume_recovers_missing_summary_without_revising_or_building() {
    let (e, m) = audit_fixture("missing-revision-summary");
    e.act(
        3,
        "printf -- '- [ ] step v2\\n- [ ] Final check, verify\\n' > $plan\necho 'INV-1: a.txt holds v2' > \"$(dirname $plan)/CONTRACTS.md\"\n",
    );
    e.act(
        4,
        "echo '{\"decisions\":[\"v2\",\"b\",\"c\"],\"approach\":\"x2\",\"exclusions\":\"y\"}' > \"$(dirname $plan)/review.json\"\n",
    );
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(10), "{out:?}");
    let failed = e.run_json();
    assert_eq!(failed["failure"]["reason"], "review_invalid");
    assert_eq!(failed["plan"]["version"], 2);
    assert_eq!(e.prompts(), 3);
    let contracts = e.0.join("state/v1/runs/r1/contracts.v2.md");
    let accepted = fs::read(&contracts).unwrap();

    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "awaiting_plan_approval", "{}", st["failure"]);
    assert_eq!(st["plan"], failed["plan"]);
    assert_eq!(fs::read(contracts).unwrap(), accepted);
    assert_eq!(e.prompts(), 4);
    let retry = e.prompt(4);
    assert!(retry.contains("Write only a review summary"));
    assert!(retry.contains("step v2"));
    assert!(!retry.contains("Write the checklist to"));
    assert!(st["done"].as_array().unwrap().is_empty());
    let pr = pending(&e);
    assert_eq!(pr["decisions"], json!(["v2", "b", "c"]));
    assert_eq!(pr["pending"], true);
    assert_eq!(pr["approved"], false);
}

#[test]
fn read_only_audit_context_cutoff_retries_once_stops_on_repeat_and_resumes_cleanly() {
    let (e, m) = audit_fixture("audit-context-retry");
    // A plausible verdict in a cut-off session must not advance the plan.
    e.act(
        5,
        &format!(
            "echo '{{\"verdict\":\"approve\",\"summary\":\"cut off\",\"issues\":[]}}' > \"$(dirname $plan)/verdict.json\"\n{}",
            OC_FULL.replace("oc_first", "oc_audit_1")
        ),
    );
    // s6: Fresh retry on the same milestone also hits context boundary -> fails with critic_context_limit
    e.act(6, &OC_FULL.replace("oc_first", "oc_audit_2"));

    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(12),
        "expected review pause: {:?}",
        out
    );
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();

    let st = e.run_json();
    assert_eq!(st["phase"], "failed", "{}", st["failure"]);
    assert_eq!(st["failure"]["reason"], "critic_context_limit");
    assert_eq!(st["loop_state"]["quality"]["stage"], "audit");
    assert_eq!(st["loop_state"]["quality"]["milestone"], "step v2");
    assert_eq!(st["done"].as_array().unwrap().len(), 1);
    assert_eq!(st["done"][0]["task"], "s4");
    assert!(e.kinds("local_verdict").iter().all(|ev| ev["task"] != "s5"));
    assert_eq!(e.kinds("context_handoff").len(), 1);

    let p6 = e.prompt(6);
    assert!(p6.contains("INDEPENDENT CRITIC SESSION (Audit)"));
    assert!(p6.contains("Audit milestone `step v2` read-only"));
    assert!(p6.contains("Focused retry"));
    assert!(!p6.contains("Write a small working piece"));
    let s5_verdict = e.0.join("plans/r1.review-s5/verdict.json");
    let s6_verdict = e.0.join("plans/r1.review-s6/verdict.json");
    assert!(p6.contains(s6_verdict.to_str().unwrap()), "{p6}");
    assert!(!p6.contains(s5_verdict.to_str().unwrap()), "{p6}");

    // Resume after critic_context_limit succeeds when fresh audit emits a legit verdict
    let head_before_resume = st["done"][0]["commit"].as_str().unwrap().to_string();
    e.act(
        7,
        &format!(
            "printf '{{\"verdict\":\"approve\",\"summary\":\"{}\",\"issues\":[\"{}\"]}}' > \"$(dirname $plan)/verdict.json\"\n",
            "a".repeat(2231),
            "é".repeat(1100)
        ),
    );
    e.act(
        8,
        "echo verified > $findings\nsed -i 's/^- \\[ \\] Final check, verify/- [x] Final check, verify/' $plan\n",
    );
    e.act(
        9,
        "echo '{\"verdict\":\"approve\",\"summary\":\"final ok\",\"issues\":[]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    e.act(
        10,
        "echo '{\"verdict\":\"accept\",\"summary\":\"integration ok\",\"issues\":[]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(st["done"][0]["commit"], head_before_resume);
    assert_eq!(e.prompts(), 10);
}

#[test]
fn dirty_critic_handoff_rejects_with_critic_changed() {
    let (e, m) = audit_fixture("audit-dirty-critic");
    // s5: Audit modifies repo and hits context boundary -> must reject with critic_changed
    e.act(
        5,
        &format!(
            "echo dirty > src/a.txt\n{}",
            OC_FULL.replace("oc_first", "oc_dirty_audit")
        ),
    );

    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(12),
        "expected review pause: {:?}",
        out
    );
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();

    let st = e.run_json();
    assert_eq!(st["phase"], "failed", "{}", st["failure"]);
    assert_eq!(st["failure"]["reason"], "critic_changed");
    assert_eq!(st["done"].as_array().unwrap().len(), 1);
    assert_eq!(e.prompts(), 5);
}

#[test]
fn unbatched_review_keeps_final_check_progress_across_cutoffs_and_clean_sessions() {
    run_check_batches(false);
}

#[test]
fn final_check_rejected_replacement_keeps_open_rows_on_resume() {
    run_check_batches(true);
}

fn run_check_batches(replace: bool) {
    let e = Env::new(if replace {
        "check-replacement"
    } else {
        "check-batches"
    });
    let m = e.manifest(12);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    fs::write(&m, v.to_string()).unwrap();
    e.act(
        1,
        &format!("{RPLAN}echo '- [ ] Final check, verify' >> $plan\n"),
    );
    e.act(
        2,
        "echo built > src/a.txt\necho built > $findings\nsed -i '1s/\\[ \\]/[x]/' $plan\n",
    );
    let start = "echo \"# Check v2 $(git rev-parse HEAD | cut -c1-12)\" > $findings\n";
    e.act(
        3,
        &format!(
            "{start}printf '%s\\n' '- [ ] A' '- [ ] B — todo' '- [ ] C' >> $findings\n{OC_FULL}"
        ),
    );
    e.act(
        4,
        &format!(
            "{start}printf '%s\\n' '- [x] A => click opened' '- [ ] B — todo' '- [ ] C' >> $findings\n{}",
            OC_FULL.replace("oc_first", "oc_second")
        ),
    );
    if replace {
        e.act(5, &format!("{start}printf '%s\\n' '- [x] A => click opened' '- [x] unrelated => observed' '- [ ] C' >> $findings\n"));
    }
    let checkpoint = if replace { 6 } else { 5 };
    e.act(
        checkpoint,
        &format!("{start}printf '%s\\n' '- [x] A => click opened' '- [x] extra => re-verified' '- [x] B: tab focused' '- [ ] C' >> $findings\n"),
    );
    e.act(
        checkpoint + 1,
        &format!("{start}printf '%s\\n' '- [x] A => click opened' '- [x] extra => re-verified' '- [x] B: tab focused' '- [x] C => esc closed' >> $findings\nsed -i '2s/\\[ \\]/[x]/' $plan\n"),
    );
    assert_eq!(
        e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()])
            .status
            .code(),
        Some(12)
    );
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    if replace {
        assert_eq!(e.run_json()["phase"], "failed");
        assert_eq!(
            e.kinds("findings_rejected").last().unwrap()["data"]["reason"],
            "invalid_check_batch"
        );
        e.op().resume("r1").unwrap();
        assert!(e.prompt(checkpoint).contains("Next rows: [\"B\", \"C\"]"));
    }
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(e.kinds("check_checkpoint").len(), 1);
    assert!(e.prompt(checkpoint + 1).contains("Next rows: [\"C\"]"));
    assert_eq!(st["done"].as_array().unwrap().len(), 1);
}

#[test]
fn final_check_finished_batch_without_plan_tick_checkpoints_and_completes() {
    let e = Env::new("final-check-finish-checkpoint");
    let m = e.manifest(12);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    fs::write(&m, v.to_string()).unwrap();
    e.act(
        1,
        &format!("{RPLAN}echo '- [ ] Final check, verify' >> $plan\n"),
    );
    e.act(
        2,
        "echo built > src/a.txt\necho built > $findings\nsed -i '1s/\\[ \\]/[x]/' $plan\n",
    );
    let start = "echo \"# Check v2 $(git rev-parse HEAD | cut -c1-12)\" > $findings\n";
    // s3: finishes every row in findings.md, leaves plan.md untouched -> should check_checkpoint.
    e.act(
        3,
        &format!(
            "{start}printf '%s\\n' '- [x] A => observed' '- [x] B => observed' >> $findings\n"
        ),
    );
    // s4: prompt tells worker all batch rows are [x]; worker ticks plan.md -> completes cleanly.
    e.act(4, "sed -i '2s/\\[ \\]/[x]/' $plan\n");
    assert_eq!(
        e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()])
            .status
            .code(),
        Some(12)
    );
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(e.kinds("check_checkpoint").len(), 1);
    assert!(
        e.prompt(4)
            .contains("All rows in this final-check batch are already `[x]`"),
        "{}",
        e.prompt(4)
    );
}

#[test]
fn final_check_cutoff_gets_findings_and_resume_clears_cutoff_strike() {
    let e = Env::new("final-check-cutoff");
    let m = e.manifest(12);
    let mut v: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    v["loop"]["require_plan_approval"] = json!(true);
    v["loop"]["batch_related"] = json!(true);
    fs::write(&m, v.to_string()).unwrap();
    e.act(
        1,
        &format!("{RPLAN}echo '- [ ] Final check, verify' >> $plan\n"),
    );
    e.act(
        2,
        "echo built > src/a.txt\necho 'harness tip: use stub' > $findings\nsed -i 's/^- \\[ \\] step/- [x] step/' $plan\n",
    );
    // s3: First Final check attempt hits context cutoff without repo edits.
    e.act(3, &OC_FULL.replace("oc_first", "oc_fc_1"));
    // s4: Retry hits context cutoff again -> fails no_progress (still bounded to 1 retry).
    e.act(4, &OC_FULL.replace("oc_first", "oc_fc_2"));
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(12), "{out:?}");
    e.op().plan_decision("r1", true, 1, "").unwrap();
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "failed", "{}", st["failure"]);
    assert_eq!(st["failure"]["reason"], "no_progress");
    assert!(!e.prompt(3).contains("harness tip: use stub"));
    let p4 = e.prompt(4);
    assert!(p4.contains("harness tip: use stub"), "{p4}");
    assert!(
        p4.contains("Previous final-check session ran out of room"),
        "{p4}"
    );
    assert!(!p4.contains("Write a small working piece"), "{p4}");

    // Resuming after no_progress clears stale context_tokens, so s5 gets a fresh handoff
    // rather than dying immediately on strike 2, and s6 finishes cleanly.
    e.act(5, &OC_FULL.replace("oc_first", "oc_fc_3"));
    e.act(
        6,
        "echo verified > $findings\nsed -i 's/^- \\[ \\] Final check, verify/- [x] Final check, verify/' $plan\n",
    );
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "complete", "{}", st["failure"]);
    assert_eq!(e.prompts(), 6);
    assert!(
        e.prompt(6)
            .contains("Previous final-check session ran out of room")
    );
}

#[test]
fn local_review_plan_edit_preserves_contracts_version_and_validates_verdict_kind() {
    let (e, m) = audit_fixture("plan-edit-verdict");
    // s1: Draft v1 -> s2: Critique invalid verdict fails -> resume -> s3: Critique revise -> s4: Revise v2
    e.act(
        1,
        &format!("{RPLAN}echo 'INV-1: draft1' > \"$(dirname $plan)/CONTRACTS.md\"\n"),
    );
    e.act(
        2,
        "echo '{\"verdict\":\"bogus\",\"summary\":\"bad\",\"issues\":[]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    e.act(
        3,
        "echo '{\"verdict\":\"revise\",\"summary\":\"tighten\",\"issues\":[\"clarify\"]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    e.act(
        4,
        &format!("{RPLAN}echo 'INV-1: rev2' > \"$(dirname $plan)/CONTRACTS.md\"\n"),
    );
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(10),
        "bad verdict must fail: {out:?}"
    );
    assert_eq!(e.run_json()["failure"]["reason"], "verdict_invalid");

    e.op().resume("r1").unwrap();
    assert_eq!(e.run_json()["phase"], "awaiting_plan_approval");

    // Operator requests plan edit -> s5 Draft must write contracts.v3.md, not collide on v1.
    e.op().plan_decision("r1", false, 1, "add step").unwrap();
    e.act(
        5,
        &format!("{RPLAN}echo 'INV-1: edit3' > \"$(dirname $plan)/CONTRACTS.md\"\n"),
    );
    e.act(
        6,
        "echo '{\"verdict\":\"approve\",\"summary\":\"ok\",\"issues\":[]}' > \"$(dirname $plan)/verdict.json\"\n",
    );
    e.act(
        7,
        &format!("{RPLAN}echo 'INV-1: edit4' > \"$(dirname $plan)/CONTRACTS.md\"\n"),
    );
    e.op().resume("r1").unwrap();
    let st = e.run_json();
    assert_eq!(st["phase"], "awaiting_plan_approval", "{}", st["failure"]);
    assert_eq!(st["loop_state"]["review"]["revision"], 2);
    assert!(e.0.join("state/v1/runs/r1/contracts.v3.md").is_file());
    assert!(e.0.join("state/v1/runs/r1/contracts.v4.md").is_file());
}

#[test]
fn local_review_accepts_verbose_critic_summary_and_states_limit_in_prompt() {
    let (e, m) = audit_fixture("verbose-critic-summary");
    let big = "evidence ".repeat(260); // > 2048 bytes, < 8192 bytes
    e.act(
        2,
        &format!(
            "printf '{{\"verdict\":\"revise\",\"summary\":\"{big}\",\"issues\":[\"tighten\"]}}' > \"$(dirname $plan)/verdict.json\"\n"
        ),
    );
    let out = e.lmloop(&["fixture-run", "r1", "--manifest", m.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(12), "{out:?}");
    let st = e.run_json();
    assert_eq!(st["phase"], "awaiting_plan_approval", "{}", st["failure"]);
    assert!(e.prompt(2).contains("(concise, <= 2048 bytes)"));
}
