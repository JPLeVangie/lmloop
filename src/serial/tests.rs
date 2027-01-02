use super::notes::{FOCUS_RESERVE, check_progress, focus_block};
use super::watchdog::{WATCH_FP_BYTES, WATCH_FP_SCOPES, scoped_fingerprint};
use super::*;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lmloop-serial-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_refused_checklist_names_the_line_at_fault() {
    let old = "- [ ] build\n- [ ] Final check, keys\n";
    let why = |new: &str| check_progress(old, new, true, false, false).unwrap_err();
    let e = why("- [x] build\n- [ ] Final check of keys\n");
    assert!(
        e.contains("`- [ ] Final check, keys`, found `- [ ] Final check of keys`"),
        "{e}"
    );
    let e = why("- [ ] Final check, keys\n");
    assert!(e.contains("without a tick: `- [ ] build`"), "{e}");
    let e = why("- [ ] build\n- [x] Final check, keys\n");
    assert!(e.contains("a ticked line comes after an open one"), "{e}");
    let at_final = "- [x] build\n- [ ] Final check, keys\n";
    assert!(check_progress(old, at_final, true, false, false).is_ok());
    let fixed = "- [x] build\n- [x] fixed bug\n- [ ] Final check, keys\n";
    assert!(check_progress(at_final, fixed, true, false, true).is_ok());
}

#[test]
fn rewriting_done_line_cannot_pay_for_dropping_open_item() {
    // Rewording an existing done line while dropping an open line (with another open line
    // still remaining) must be rejected instead of counting as ticking the dropped item.
    let old = "- [x] step 1\n- [ ] step 2\n- [ ] Final check\n";
    let dropped = "- [x] step 1 reworded\n- [ ] Final check\n";
    let err = check_progress(old, dropped, true, false, false).unwrap_err();
    assert!(
        err.contains("open line removed without a tick: `- [ ] step 2`"),
        "{err}"
    );
    // Final-check compaction (merging finished lines into the same count while closing the
    // sole remaining open item) remains allowed.
    let final_old = "- [x] st\n- [x] fixed a\n- [ ] journey\n";
    let final_new = "- [x] s, fixed\n- [x] all checks pass\n";
    assert!(check_progress(final_old, final_new, true, false, false).is_ok());
}

#[test]
fn stall_clock_only_pauses_for_progressed_handoffs() {
    let mut ls = LoopState {
        sessions_started: 0,
        start_head: None,
        findings_version: 0,
        seen_session_ids: Vec::new(),
        session_id_overflow: false,
        review: None,
        context_tokens: Some(120_000),
        plan_rejected: None,
        fewest_open: None,
        quality: None,
        pair: None,
        review_gen: 0,
    };
    // Empty handoffs (progressed_handoff = false) still advance the stall clock.
    let mut tripped = false;
    for s in 0..=notes::STALL_SESSIONS {
        ls.sessions_started = s;
        if notes::stalled(&mut ls, 2, false) {
            tripped = true;
            break;
        }
    }
    assert!(tripped, "unprogressed handoffs must trip stall guard");

    // Progressed handoffs (progressed_handoff = true) defer the stall clock.
    ls.fewest_open = None;
    for s in 0..=notes::STALL_SESSIONS {
        ls.sessions_started = s;
        assert!(
            !notes::stalled(&mut ls, 2, true),
            "progressed handoff should not trip stall guard at session {s}"
        );
    }
}

#[test]
fn oversized_history_cannot_replace_a_readable_checkpoint() {
    let dir = tmp("history");
    let path = dir.join("run.json");
    let limit = state::MAX_JSON_BYTES as usize;
    let fits = vec!["a".repeat(limit - 4)]; // exactly the limit when compact
    write_json(&dir, "run.json", &fits).unwrap();
    assert!(write_json(&dir, "run.json", &"x".repeat(limit)).is_err());
    let saved = state::read_bounded(&path).unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Vec<String>>(&saved).unwrap(), fits);
}

fn mkfifo(p: &Path) {
    let c = CString::new(p.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

#[test]
fn scoped_fingerprint_is_unknown_for_anything_ambiguous_and_never_blocks() {
    let root = tmp("fp");
    let (repo, outside) = (root.join("repo"), root.join("outside"));
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(repo.join("src/a.txt"), "a").unwrap();
    fs::write(outside.join("secret"), "s").unwrap();
    let fp = |s: &[&str]| {
        let v: Vec<String> = s.iter().map(|s| s.to_string()).collect();
        scoped_fingerprint(&repo, &v)
    };
    let known = fp(&["src/a.txt", "src/absent.txt"]);
    assert!(known.is_some());
    fs::write(repo.join("src/a.txt"), "b").unwrap();
    assert_ne!(
        fp(&["src/a.txt", "src/absent.txt"]),
        known,
        "content change is seen"
    );
    // An intermediate symlink escaping the checkout, a leaf symlink, a directory scope, a
    // FIFO (the open must neither follow nor wait), and odd paths are all "unknown".
    symlink(&outside, repo.join("esc")).unwrap();
    symlink(outside.join("secret"), repo.join("src/leaf")).unwrap();
    mkfifo(&repo.join("src/fifo"));
    for bad in [
        "esc/secret",
        "src/leaf",
        "src",
        "src/fifo",
        "../x",
        "/etc/passwd",
    ] {
        assert_eq!(fp(&[bad]), None, "{bad}");
    }
    // Too many scopes or too many bytes: bounded, so unknown.
    let many = vec!["src/a.txt"; WATCH_FP_SCOPES + 1];
    assert_eq!(fp(&many), None);
    fs::write(repo.join("big"), vec![0u8; WATCH_FP_BYTES as usize + 1]).unwrap();
    assert_eq!(fp(&["big"]), None);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn export_fingerprint_does_not_follow_or_block_on_a_worker_made_entry() {
    let root = tmp("export");
    fs::write(root.join("f"), "x").unwrap();
    assert!(fingerprint_in(&root, 10, 1 << 10).is_ok());
    mkfifo(&root.join("pipe"));
    assert_eq!(
        fingerprint_in(&root, 10, 1 << 10).unwrap_err().kind,
        "export_mismatch"
    );
    let _ = fs::remove_dir_all(&root);
}

fn record() -> GateRecord {
    GateRecord {
        outcome: Outcome::Passed,
        program: None,
        argv_len: 1,
        cwd: String::new(),
        exit_code: Some(0),
        signal: None,
        timeout_secs: 0,
        duration_ms: 0,
        log: None,
        log_truncated: false,
        output_incomplete: false,
        detail: None,
    }
}

#[test]
fn worker_stdout_is_parsed_directly_so_log_markers_cannot_forge_or_hide_it() {
    let ev = |k: &str, r: &str| {
        format!("{{\"type\":\"{k}\",\"sessionID\":\"ses_a\",\"part\":{{\"reason\":\"{r}\"}}}}\n")
    };
    // A marker-looking line inside the stream makes it unparseable, never a different stream.
    let ok = ev("step_start", "") + &ev("step_finish", "stop");
    assert!(worker_verdict(&record(), ok.as_bytes(), &[]).is_ok());
    let noisy = format!("--- stdout ---\n{ok}\n--- stderr ---\n");
    assert!(worker_verdict(&record(), noisy.as_bytes(), &[]).is_err());
    assert!(worker_verdict(&record(), &[0xff, 0xfe], &[]).is_err());
    let mut cut = record();
    cut.log_truncated = true;
    assert!(worker_verdict(&cut, ok.as_bytes(), &[]).is_err());
}

#[test]
fn a_work_session_is_focused_on_the_first_unchecked_item_only() {
    let plan = "- [x] scaffold\n- [ ] timer button\n- [ ] project list\n";
    assert_eq!(next_item(plan), Some("timer button"));
    assert_eq!(next_item("- [x] a\n- [x] b\n"), None);
    let block = focus_block(Some(plan), false);
    assert!(block.contains("item (the first unchecked one): timer button\n"));
    assert!(!block.contains("project list"));
    assert!(block.contains("focused check") && !block.contains("Final check:"));
    assert!(focus_block(Some("- [ ] check\n"), false).contains("real defaults"));
    assert_eq!(focus_block(None, true), "");
    let long = format!("- [ ] {}\n", "é".repeat(400));
    for count in 1..=3 {
        assert!(focus_block(Some(&long.repeat(count)), true).len() < FOCUS_RESERVE);
    }
}

#[test]
fn a_new_run_reads_its_own_runner_config_copy_not_the_live_one() {
    let d = tmp("runner-snapshot");
    let (live, run) = (d.join("runner.json.live"), d.join("run"));
    fs::create_dir(&run).unwrap();
    fs::write(&live, b"{\"v\":1}").unwrap();
    let policy = |worker: &[&str]| -> Policy {
        serde_json::from_value(json!({"manifest_version": 1, "repo": d,
            "worker": {"argv": worker}, "gate": {"argv": ["/bin/true"]}}))
        .unwrap()
    };
    let launch = [
        "/bin/lmloop",
        "runner",
        "launch",
        "--config",
        live.to_str().unwrap(),
    ];
    let mut p = policy(&launch);
    snapshot_runner_config(&run, &mut p).unwrap();
    let copy = run.join(RUNNER_SNAPSHOT);
    assert_eq!(p.worker.argv[4], copy.to_str().unwrap());
    fs::write(&live, b"{\"v\":2}").unwrap();
    assert_eq!(fs::read(&copy).unwrap(), b"{\"v\":1}");
    assert_eq!(fs::metadata(&copy).unwrap().mode() & 0o777, 0o600);
    // Never overwrites an existing copy; other workers keep their argv untouched.
    assert!(snapshot_runner_config(&run, &mut policy(&launch)).is_err());
    let other = ["/bin/w", "--config", live.to_str().unwrap()];
    let mut q = policy(&other);
    snapshot_runner_config(&run, &mut q).unwrap();
    assert_eq!(q.worker.argv, other);
    fs::remove_dir_all(&d).unwrap();
}
