use super::*;

#[test]
fn context_uses_per_turn_usage_not_text_or_cumulative_traffic() {
    for (reason, total, expected) in [
        ("toolUse", 65535, None),
        ("toolUse", 65536, Some(65536)),
        ("length", 98304, Some(98304)),
        ("stop", 98304, None),
        ("error", 98304, None),
    ] {
        let row = json!({"type":"turn_end","message":{"stopReason":reason,"usage":{"totalTokens":total}}});
        assert_eq!(
            context_boundary(row.to_string().as_bytes(), CONTEXT_WINDOW),
            expected
        );
    }
    let row = json!({"type":"step_finish","part":{"reason":"tool-calls","tokens":{"input":100,"cache":{"read":65435},"reasoning":600}}});
    assert_eq!(
        context_boundary(row.to_string().as_bytes(), CONTEXT_WINDOW),
        None
    );
    let text = json!({"type":"tool_execution_end","result":{"content":"context length exceeded"}});
    assert_eq!(
        context_boundary(text.to_string().as_bytes(), CONTEXT_WINDOW),
        None
    );
    // Explicit per-project windows: two-thirds boundary scales and ignores untrusted event window fields.
    for (window, total, expected) in [
        (65_536, 43_689, None),
        (65_536, 43_690, Some(43_690)),
        (1_048_576, 65_536, None),
        (1_048_576, 98_304, None),
        (1_048_576, 699_049, None),
        (1_048_576, 699_050, Some(699_050)),
    ] {
        let row = json!({
            "type": "turn_end",
            "message": {
                "stopReason": "toolUse",
                "contextWindow": 32768,
                "usage": {"totalTokens": total}
            }
        });
        assert_eq!(
            context_boundary(row.to_string().as_bytes(), window),
            expected,
            "window={window} total={total}"
        );
    }
}

fn rec(seq: u64) -> String {
    format!(
        "{{\"v\":1,\"seq\":{seq},\"at_unix\":1,\"run_id\":\"r\",\"kind\":\"k\",\"task\":null,\"data\":{{}}}}\n"
    )
}

#[test]
fn scan_treats_only_the_unterminated_suffix_as_torn_and_bounds_records() {
    let two = rec(1) + &rec(2);
    let j = scan(two.as_bytes(), "r").unwrap();
    assert_eq!((j.seq, j.len, j.tail.len()), (2, two.len() as u64, 0));
    // A valid record without its delimiter is torn, not counted.
    let torn = rec(3);
    let j = scan(format!("{two}{}", torn.trim_end()).as_bytes(), "r").unwrap();
    assert_eq!(
        (j.seq, j.len, j.tail.len()),
        (2, two.len() as u64, torn.len() - 1)
    );
    // Complete bad records are refused, torn tail or not.
    for (bad, kind) in [
        (format!("{two}junk\n"), "journal_malformed"),
        (format!("{two}{}", rec(4)), "journal_sequence"),
        (rec(1).replace("\"r\"", "\"x\""), "journal_foreign"),
        (rec(1).replace("\"v\":1", "\"v\":2"), "journal_version"),
    ] {
        assert_eq!(scan(bad.as_bytes(), "r").unwrap_err().kind, kind, "{bad}");
    }
    let many: String = (1..=MAX_EVENTS + 1).map(rec).collect();
    assert_eq!(
        scan(many.as_bytes(), "r").unwrap_err().kind,
        "journal_too_large"
    );
}

fn ev(kind: &str, sid: &str, reason: &str) -> String {
    format!(
        "{{\"type\":\"{kind}\",\"sessionID\":\"{sid}\",\"part\":{{\"reason\":\"{reason}\"}}}}\n"
    )
}

#[test]
fn accepts_only_a_clean_final_stop() {
    let ok = ev("step_start", "ses_a", "")
        + &ev("tool_use", "ses_a", "")
        + &ev("step_finish", "ses_a", "stop");
    let s = parse(&ok).unwrap();
    assert_eq!((s.session_id.as_str(), s.events, s.tools), ("ses_a", 3, 1));
    for bad in [
        String::new(),
        "not json\n".into(),
        ev("step_finish", "ses_a", "tool-calls"),
        ev("step_finish", "ses_a", "stop") + &ev("text", "ses_a", ""),
        ev("step_finish", "ses_a", "stop") + &ev("error", "ses_a", ""),
        ev("text", "ses_a", "") + &ev("step_finish", "ses_b", "stop"),
        ev("step_finish", "", "stop"),
        ev("step_finish", "ses/../x", "stop"),
    ] {
        assert!(parse(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn progress_counts_whole_records_past_its_baseline_and_fails_closed() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("lmloop-progress-{}", std::process::id()));
    let (repo, other) = (dir.join("repo"), dir.join("out"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&other).unwrap();
    let (repo, other) = (
        fs::canonicalize(repo).unwrap(),
        fs::canonicalize(other).unwrap(),
    );
    let mk = |p: &Path, body: &str| {
        fs::write(p, body).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o600)).unwrap();
    };
    // Inside the checkout: refused.
    mk(&repo.join("p"), "");
    assert_eq!(
        Progress::open(&repo.join("p"), &repo).err().unwrap().kind,
        "progress_unsafe"
    );

    let p = other.join("p");
    mk(&p, "model\nmodel\n");
    let mut r = Progress::open(&p, &repo).unwrap();
    assert_eq!((r.baseline(), r.poll().unwrap()), (2, 0));
    let mut f = OpenOptions::new().append(true).open(&p).unwrap();
    f.write_all(b"model\nmod").unwrap(); // a writer mid-append: only the whole record counts
    assert_eq!(r.poll().unwrap(), 1);
    f.write_all(b"el\n").unwrap();
    assert_eq!(r.poll().unwrap(), 2);
    f.write_all(b"junk\n").unwrap();
    assert_eq!(r.poll().unwrap_err().kind, "progress_invalid");

    // Shorter than seen: truncation. Same length, other inode: replacement.
    mk(&p, "model\nmodel\n");
    let mut r = Progress::open(&p, &repo).unwrap();
    fs::write(&p, "").unwrap();
    assert!(r.poll().unwrap_err().message.contains("truncated"));
    mk(&p, "model\nmodel\n");
    let mut r = Progress::open(&p, &repo).unwrap();
    mk(&other.join("new"), "model\nmodel\n");
    fs::rename(other.join("new"), &p).unwrap();
    assert!(r.poll().unwrap_err().message.contains("replaced"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shared_progress_is_opt_in_and_rechecks_trust_at_every_poll() {
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, chown};
    let dir = std::env::temp_dir().join(format!("lmloop-shared-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("repo")).unwrap();
    fs::create_dir_all(dir.join("out")).unwrap();
    for d in [&dir, &dir.join("repo"), &dir.join("out")] {
        fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (repo, out) = (
        fs::canonicalize(dir.join("repo")).unwrap(),
        fs::canonicalize(dir.join("out")).unwrap(),
    );
    let p = out.join("p");
    let gid = fs::metadata(&out).unwrap().gid(); // a group we belong to: no privilege needed
    let mk = |p: &Path, body: &str, mode: u32| {
        let _ = fs::remove_file(p);
        fs::write(p, body).unwrap();
        chown(p, None, Some(gid)).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    };
    let kind = |r: Result<Progress>| r.err().map(|e| e.kind);

    // Default stays owner-only: a 0620 file is refused by `open`, a 0600 file by `open_shared`.
    mk(&p, "model\n", 0o620);
    assert_eq!(kind(Progress::open(&p, &repo)), Some("unsafe_path"));
    mk(&p, "model\n", 0o600);
    assert!(Progress::open(&p, &repo).is_ok());
    assert_eq!(
        kind(Progress::open_shared(&p, &repo, gid)),
        Some("progress_unsafe")
    );

    // Same checks at open and at poll for the shared file: wrong gid, other modes, extra link.
    mk(&p, "model\n", 0o620);
    assert_eq!(
        kind(Progress::open_shared(&p, &repo, gid.wrapping_add(1))),
        Some("progress_unsafe")
    );
    for mode in [0o660, 0o621, 0o720, 0o2620] {
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            kind(Progress::open_shared(&p, &repo, gid)),
            Some("progress_unsafe"),
            "{mode:o}"
        );
    }
    mk(&p, "model\n", 0o620);
    let mut r = Progress::open_shared(&p, &repo, gid).unwrap();
    assert_eq!((r.baseline(), r.poll().unwrap()), (1, 0));
    OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(b"model\n")
        .unwrap();
    assert_eq!(r.poll().unwrap(), 1);
    fs::set_permissions(&p, fs::Permissions::from_mode(0o660)).unwrap();
    assert!(r.poll().unwrap_err().message.contains("changed"));
    fs::set_permissions(&p, fs::Permissions::from_mode(0o620)).unwrap();
    assert_eq!(r.poll().unwrap(), 1); // restoring the exact mode restores trust
    fs::hard_link(&p, out.join("link")).unwrap();
    assert!(r.poll().unwrap_err().message.contains("hard link"));
    fs::remove_file(out.join("link")).unwrap();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o770)).unwrap(); // group-writable parent
    assert!(r.poll().unwrap_err().message.contains("parents"));
    assert_eq!(
        kind(Progress::open_shared(&p, &repo, gid)),
        Some("progress_unsafe")
    );
    fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();

    // A replacement inode, even one with identical metadata and content, is refused.
    let mut r = Progress::open_shared(&p, &repo, gid).unwrap();
    mk(&out.join("new"), "model\n", 0o620);
    fs::rename(out.join("new"), &p).unwrap();
    assert!(r.poll().unwrap_err().message.contains("replaced"));

    // Outside the checkout still applies.
    mk(&repo.join("p"), "", 0o620);
    assert_eq!(
        kind(Progress::open_shared(&repo.join("p"), &repo, gid)),
        Some("progress_unsafe")
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn tool_events_are_completed_only_and_bounded() {
    let line = |status: &str| {
        format!(
            "{{\"type\":\"tool_use\",\"sessionID\":\"s1\",\"part\":{{\"tool\":\"re ad\\u001b\",\"state\":{{\"status\":\"{status}\",\"input\":{{\"a\":1}},\"output\":\"x\"}}}}}}"
        )
    };
    let t = tool_event(line("completed").as_bytes(), &mut ToolStarts::default()).unwrap();
    assert_eq!(t.name, "re?ad?");
    assert!(t.fingerprint.is_some());
    assert_eq!(
        t.fingerprint,
        tool_event(line("completed").as_bytes(), &mut ToolStarts::default())
            .unwrap()
            .fingerprint
    );
    for not_done in ["running", "pending"] {
        assert!(tool_event(line(not_done).as_bytes(), &mut ToolStarts::default()).is_none());
    }
    assert!(
        tool_event(
            b"{\"type\":\"text\",\"sessionID\":\"s1\"}",
            &mut ToolStarts::default()
        )
        .is_none()
    );
    assert!(tool_event(b"not json", &mut ToolStarts::default()).is_none());
    // No state at all: still a completed call (that is what the CLI emits), but nothing to compare.
    let bare = br#"{"type":"tool_use","sessionID":"s1","part":{"tool":"bash"}}"#;
    assert_eq!(
        tool_event(bare, &mut ToolStarts::default())
            .unwrap()
            .fingerprint,
        None
    );

    // Human-readable target extraction strips /work/site/ prefix and normalizes ms timestamps.
    let with_path = br#"{"type":"tool_use","timestamp":1795755704040,"sessionID":"s1","part":{"tool":"read","state":{"status":"completed","input":{"path":"/work/site/js/wallet.js"},"output":"ok"}}}"#;
    let ev = tool_event(with_path, &mut ToolStarts::default()).unwrap();
    assert_eq!(ev.target.as_deref(), Some("js/wallet.js"));
    assert_eq!(ev.at_unix, Some(1795755704));

    let with_cmd = br#"{"type":"tool_use","timestamp":1795755705,"sessionID":"s1","part":{"tool":"shell","state":{"status":"completed","input":{"command":"node --test\n\techo ok"},"output":"ok"}}}"#;
    let ev2 = tool_event(with_cmd, &mut ToolStarts::default()).unwrap();
    assert_eq!(ev2.target.as_deref(), Some("node --test echo ok"));
    assert_eq!(ev2.at_unix, Some(1795755705));
}

fn pi_session(id: &str) -> String {
    format!(
        "{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp\"}}\n"
    )
}

#[test]
fn pi_accepts_clean_multi_turn_and_retry_then_succeed_and_rejects_failures() {
    let sid = "550e8400-e29b-41d4-a716-446655440000";
    let ok_multi = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"tool_execution_end\",\"toolCallId\":\"call_1\",\"toolName\":\"read\",\"result\":{\"content\":\"a\"},\"isError\":false,\"durationMs\":6}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"toolUse\"}}\n"
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"tool_execution_end\",\"toolCallId\":\"call_2\",\"toolName\":\"edit\",\"result\":{\"ok\":true},\"isError\":false,\"durationMs\":4}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"stop\"}}\n"
        + "{\"type\":\"agent_end\",\"willRetry\":false}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";
    let s = parse(&ok_multi).unwrap();
    assert_eq!((s.session_id.as_str(), s.events, s.tools), (sid, 9, 2));

    let retry_ok = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"error\"}}\n"
        + "{\"type\":\"agent_end\",\"willRetry\":true}\n"
        + "{\"type\":\"auto_retry_start\"}\n"
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"stop\"}}\n"
        + "{\"type\":\"agent_end\"}\n"
        + "{\"type\":\"auto_retry_end\",\"success\":true}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";
    let s2 = parse(&retry_ok).unwrap();
    assert_eq!((s2.session_id.as_str(), s2.events, s2.tools), (sid, 10, 0));

    let stop_err = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"error\"}}\n"
        + "{\"type\":\"agent_end\"}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";
    let stop_len = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"length\"}}\n"
        + "{\"type\":\"agent_end\"}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";
    let settled_aborted = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"stop\"}}\n"
        + "{\"type\":\"agent_end\"}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":true}\n";
    let changed_sid = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + &pi_session("660e8400-e29b-41d4-a716-446655440001")
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"stop\"}}\n"
        + "{\"type\":\"agent_end\"}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";
    let retry_fail = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"stop\"}}\n"
        + "{\"type\":\"agent_end\"}\n"
        + "{\"type\":\"auto_retry_end\",\"success\":false}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";
    let error_ev = pi_session(sid)
        + "{\"type\":\"error\",\"message\":\"boom\"}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";
    let stale_turn_stop = pi_session(sid)
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"turn_end\",\"message\":{\"stopReason\":\"stop\"}}\n"
        + "{\"type\":\"turn_start\"}\n"
        + "{\"type\":\"agent_end\"}\n"
        + "{\"type\":\"agent_settled\",\"aborted\":false}\n";

    for bad in [
        stop_err,
        stop_len,
        settled_aborted,
        changed_sid,
        retry_fail,
        error_ev,
        stale_turn_stop,
    ] {
        assert!(parse(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn pi_observed_session_ids_and_tool_events() {
    let sid1 = "550e8400-e29b-41d4-a716-446655440000";
    let sid2 = "660e8400-e29b-41d4-a716-446655440001";
    let stream = pi_session(sid1) + "{\"type\":\"turn_start\"}\n" + &pi_session(sid1);
    assert_eq!(
        observed_session_ids(stream.as_bytes(), 2).unwrap(),
        vec![sid1.to_string()]
    );
    let two = pi_session(sid1) + &pi_session(sid2);
    assert_eq!(
        observed_session_ids(two.as_bytes(), 1).unwrap_err(),
        "too many valid session IDs"
    );

    let t1 = br#"{"type":"tool_execution_end","toolCallId":"call_1","toolName":"re ad\u001b","result":{"a":1},"isError":false,"durationMs":6,"timestamp":1795755704040}"#;
    let t1_same = br#"{"type":"tool_execution_end","toolCallId":"call_2","toolName":"re ad\u001b","result":{"a":1},"isError":false,"durationMs":9}"#;
    let t1_diff_result = br#"{"type":"tool_execution_end","toolCallId":"call_3","toolName":"re ad\u001b","result":{"a":2},"isError":false,"durationMs":6}"#;
    let t1_diff_err = br#"{"type":"tool_execution_end","toolCallId":"call_4","toolName":"re ad\u001b","result":{"a":1},"isError":true,"durationMs":6}"#;
    let t_no_result = br#"{"type":"tool_execution_end","toolCallId":"call_5","toolName":"bash"}"#;

    let ev1 = tool_event(t1, &mut ToolStarts::default()).unwrap();
    assert_eq!(ev1.name, "re?ad?");
    assert_eq!(ev1.target, None);
    assert_eq!(ev1.at_unix, Some(1795755704));
    assert!(ev1.fingerprint.is_some());
    assert_eq!(
        ev1.fingerprint,
        tool_event(t1_same, &mut ToolStarts::default())
            .unwrap()
            .fingerprint
    );
    assert_ne!(
        ev1.fingerprint,
        tool_event(t1_diff_result, &mut ToolStarts::default())
            .unwrap()
            .fingerprint
    );
    assert_ne!(
        ev1.fingerprint,
        tool_event(t1_diff_err, &mut ToolStarts::default())
            .unwrap()
            .fingerprint
    );
    assert_eq!(
        tool_event(t_no_result, &mut ToolStarts::default())
            .unwrap()
            .fingerprint,
        None
    );
}

#[test]
fn pi_start_remembered_targets_attach_to_the_matching_end() {
    let mut starts = ToolStarts::default();
    let start = |id: &str, tool: &str, args: Value| {
        json!({"type":"tool_execution_start","toolCallId":id,"toolName":tool,"args":args})
            .to_string()
    };
    let end = |id: &str, tool: &str| {
        json!({"type":"tool_execution_end","toolCallId":id,"toolName":tool,"result":{"content":"ok"},"isError":false}).to_string()
    };
    // A start is not a completed call; it only remembers its target for the end.
    assert!(
        tool_event(
            start("6wta", "read", json!({"path":"app/app.js"})).as_bytes(),
            &mut starts
        )
        .is_none()
    );
    let t = tool_event(end("6wta", "read").as_bytes(), &mut starts).unwrap();
    assert_eq!(
        (t.name.as_str(), t.target.as_deref()),
        ("read", Some("app/app.js"))
    );

    // bash: the sanitized command, with a /work/ prefix stripped like OpenCode targets.
    assert!(
        tool_event(
            start(
                "aig1",
                "bash",
                json!({"command":"cd /work/site/app && ls -R . | head -50"})
            )
            .as_bytes(),
            &mut starts
        )
        .is_none()
    );
    let t = tool_event(end("aig1", "bash").as_bytes(), &mut starts).unwrap();
    assert_eq!(
        t.target.as_deref(),
        Some("cd /work/site/app && ls -R . | head -50")
    );
    assert!(
        tool_event(
            start("aig2", "bash", json!({"command":"/work/site/app/build.sh"})).as_bytes(),
            &mut starts
        )
        .is_none()
    );
    let t = tool_event(end("aig2", "bash").as_bytes(), &mut starts).unwrap();
    assert_eq!(t.target.as_deref(), Some("app/build.sh"));

    // An end without a start is still one completed call, just without a target.
    let t = tool_event(end("nope", "ls").as_bytes(), &mut starts).unwrap();
    assert_eq!((t.name.as_str(), t.target), ("ls", None));

    // Worker text never becomes a key, and starts without ends cannot pile up.
    assert!(
        tool_event(
            start("bad id!", "read", json!({"path":"x"})).as_bytes(),
            &mut starts
        )
        .is_none()
    );
    assert!(
        tool_event(end("bad id!", "read").as_bytes(), &mut starts)
            .unwrap()
            .target
            .is_none()
    );
    for i in 0..70 {
        assert!(
            tool_event(
                start(&format!("id{i}"), "read", json!({"path":format!("f{i}")})).as_bytes(),
                &mut starts
            )
            .is_none()
        );
    }
    assert_eq!(
        tool_event(end("id0", "read").as_bytes(), &mut starts)
            .unwrap()
            .target,
        None
    ); // evicted
    assert_eq!(
        tool_event(end("id69", "read").as_bytes(), &mut starts)
            .unwrap()
            .target
            .as_deref(),
        Some("f69")
    );
}
