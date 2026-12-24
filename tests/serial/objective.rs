use super::*;
use serde_json::json;
use std::fs;

const MAX: usize = lmloop::serial::MAX_OBJECTIVE_BYTES;

#[test]
fn objective_is_stored_separately_exposed_and_sent_once_per_task_and_resume() {
    let s = Scratch::new("objective");
    let capture = s.0.join("capture-worker");
    fs::write(
        &capture,
        "#!/bin/sh\nfirst=$(printf '%s' \"$1\" | head -n 1)\nIFS='|' read -r _ path dump <<EOP\n$first\nEOP\n\
         mkdir -p \"$(dirname \"$path\")\"\nprintf 'x\\n' > \"$path\"\nprintf '%s' \"$1\" > \"$dump\"\n\
         if [ \"$path\" = src/b.txt ] && [ ! -f \"$dump.once\" ]; then touch \"$dump.once\"; exit 1; fi\n\
         sid=\"ses_$(date +%s%N)_$$\"\n\
         printf '{\"type\":\"step_start\",\"sessionID\":\"%s\"}\\n' \"$sid\"\n\
         printf '{\"type\":\"step_finish\",\"sessionID\":\"%s\",\"part\":{\"reason\":\"stop\"}}\\n' \"$sid\"\n",
    )
    .unwrap();
    chmod(&capture, 0o700);
    let (d1, d2) = (s.0.join("o1.txt"), s.0.join("o2.txt"));
    let m = s.0.join("obj.json");
    fs::write(
        &m,
        json!({
            "manifest_version": 1, "repo": s.repo(),
            "worker": { "argv": [capture], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": format!("ok|src/a.txt|{}", d1.display()), "scopes": ["src/a.txt"] },
                { "id": "t2", "prompt": format!("ok|src/b.txt|{}", d2.display()), "scopes": ["src/b.txt"] },
            ]
        })
        .to_string(),
    )
    .unwrap();
    private(&m);
    let repo = s.repo();
    let out = s.lmloop(
        &[
            "run",
            "  ship\tit\nnow  ",
            "--manifest",
            m.to_str().unwrap(),
            "--run-id",
            "r1",
            "--repo",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(code(&out), 10, "{}", String::from_utf8_lossy(&out.stderr));
    let failed_prompt = fs::read_to_string(&d2).unwrap();
    assert_eq!(
        failed_prompt.matches("Objective:\nship\tit\nnow").count(),
        1
    );
    let resumed = s.lmloop(&["resume", "r1"], None);
    assert_eq!(
        code(&resumed),
        0,
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let resumed_prompt = fs::read_to_string(&d2).unwrap();
    assert!(resumed_prompt.contains("Inspect and continue"));
    assert!(
        resumed_prompt.find("Objective:").unwrap()
            < resumed_prompt.find("Prior committed tasks").unwrap()
    );
    for d in [&d1, &d2] {
        let p = fs::read_to_string(d).unwrap();
        assert_eq!(p.matches("Objective:\nship\tit\nnow").count(), 1, "{p}");
        assert_eq!(p.matches("ship").count(), 1, "{p}");
    }
    let rj: Value =
        serde_json::from_slice(&fs::read(s.run_dir("r1").join("run.json")).unwrap()).unwrap();
    assert_eq!(rj["policy"]["objective"], "ship\tit\nnow");
    assert!(
        !rj["policy"]["tasks"][0]["prompt"]
            .as_str()
            .unwrap()
            .contains("ship")
    );
    let view = lmloop::operator::Operator::new(&s.0.join("state"))
        .view("r1")
        .unwrap();
    assert_eq!(view.objective.as_deref(), Some("ship\tit\nnow"));
    // Attaching twice replaces rather than duplicates.
    let p = lmloop::serial::load_pilot_manifest(&m).unwrap();
    let p = lmloop::serial::with_objective(p, "a").unwrap();
    let p = lmloop::serial::with_objective(p, "b").unwrap();
    assert_eq!(p.objective.as_deref(), Some("b"));
    // Legacy objective-less state stays readable and has no objective.
    let mut legacy = rj.clone();
    legacy["policy"]
        .as_object_mut()
        .unwrap()
        .remove("objective");
    fs::write(s.run_dir("r1").join("run.json"), legacy.to_string()).unwrap();
    assert!(
        lmloop::operator::Operator::new(&s.0.join("state"))
            .view("r1")
            .unwrap()
            .objective
            .is_none()
    );
}

#[test]
fn objective_validation_is_shared_and_refuses_before_creating_a_run() {
    let s = Scratch::new("objective-bad");
    let m = pilot_manifest(&s, "ok|src/one.txt|a", "src/one.txt", "gate-no-fail");
    private(&m);
    let repo = s.repo();
    let go = |o: &str| {
        let out = s.lmloop(
            &[
                "run",
                o,
                "--manifest",
                m.to_str().unwrap(),
                "--run-id",
                "r1",
                "--repo",
                repo.to_str().unwrap(),
            ],
            None,
        );
        (code(&out), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let (c, e) = go(&"x".repeat(MAX + 1));
    assert_eq!((c, e.contains("too large")), (2, true), "{e}");
    let (c, e) = go("a\u{1b}[2Jb");
    assert_eq!((c, e.contains("control characters")), (2, true), "{e}");
    assert_eq!(go("   ").0, 2);
    assert!(!s.run_dir("r1").exists());
    for ok in [
        "a\tb\nc",
        &"y".repeat(MAX),
        &format!("  {}  ", "z".repeat(MAX)),
    ] {
        assert!(lmloop::serial::validate_objective(ok).is_ok(), "{ok:?}");
    }
    assert!(lmloop::serial::validate_objective(&"x".repeat(MAX + 1)).is_err());
    let dry = s.lmloop(
        &[
            "run",
            "a\u{7}",
            "--dry-run",
            "--repo",
            repo.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(code(&dry), 2);
}

#[test]
fn manifest_and_stored_objectives_cannot_bypass_validation() {
    let s = Scratch::new("objective-policy");
    let m = pilot_manifest(&s, "ok|src/one.txt|a", "src/one.txt", "gate-no-fail");
    let valid: Value = serde_json::from_slice(&fs::read(&m).unwrap()).unwrap();
    assert_eq!(code(&pilot(&s, "r1", &m)), 0);
    let state_path = s.run_dir("r1").join("run.json");
    let state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    for objective in [
        "".to_string(),
        "   ".into(),
        " padded ".into(),
        "a\u{1b}".into(),
        "x".repeat(MAX + 1),
    ] {
        let mut manifest = valid.clone();
        manifest["objective"] = json!(objective);
        fs::write(&m, manifest.to_string()).unwrap();
        assert!(
            lmloop::serial::load_pilot_manifest(&m).is_err(),
            "{objective:?}"
        );
        let mut bad_state = state.clone();
        bad_state["policy"]["objective"] = json!(objective);
        fs::write(&state_path, bad_state.to_string()).unwrap();
        let status = s.lmloop(&["status", "r1", "--json"], None);
        assert_ne!(code(&status), 0, "{objective:?}");
    }
}

#[test]
fn stdin_objective_rejects_truncation_and_invalid_utf8() {
    use std::io::Write;
    let s = Scratch::new("objective-stdin");
    let check = |bytes: &[u8], expected: i32, message: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lmloop"))
            .args(["run", "-", "--dry-run", "--repo"])
            .arg(s.repo())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // This bounded fixture fits the pipe; the reader may close after its raw cap.
        let _ = child.stdin.take().unwrap().write_all(bytes);
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            code(&out),
            expected,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains(message), "{text}");
    };
    check(b"  build\tthis\nnow  ", 0, "build");
    check(&[0xff], 2, "valid UTF-8");
    check("x".repeat(MAX + 1).as_bytes(), 2, "too large");
    check(
        format!("{}payload", " ".repeat(4 * MAX)).as_bytes(),
        2,
        "too large",
    );
    check(
        format!("{}é", " ".repeat(4 * MAX)).as_bytes(),
        2,
        "too large",
    );
}
