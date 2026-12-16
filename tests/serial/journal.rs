use super::*;
use std::fs;
use std::path::{Path, PathBuf};

fn append_bytes(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn archives(s: &Scratch) -> Vec<String> {
    let dir = s.run_dir("r1").join("journal-recovery");
    let mut names: Vec<String> = fs::read_dir(dir).map_or(Vec::new(), |d| {
        d.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    });
    names.sort();
    names
}

/// A run parked by PAUSE after t1, with t2 and t3 still to do.
fn paused(name: &str) -> (Scratch, PathBuf) {
    let s = Scratch::new(name);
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
    (s, m)
}

fn assert_clean_seqs(s: &Scratch) {
    let seqs: Vec<u64> = s
        .events("r1")
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
}

#[test]
fn paused_run_with_a_torn_tail_archives_the_exact_bytes_then_continues_the_sequence() {
    let s = Scratch::new("torn-paused-unused");
    drop(s);
    let (s, _) = paused("torn-paused");
    let prefix = fs::read(log_path(&s)).unwrap();
    let last_seq = s.events("r1").len() as u64;
    // Not UTF-8 and not JSON: whatever a crash left behind, kept byte for byte.
    let tail = b"{\"v\":1,\"seq\":99,\"kind\":\"ta\xff\xfe";
    append_bytes(&log_path(&s), tail);

    // Read-only status never repairs.
    let before = fs::read(log_path(&s)).unwrap();
    s.status("r1");
    assert_eq!(fs::read(log_path(&s)).unwrap(), before);
    assert!(archives(&s).is_empty());

    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        archives(&s),
        [format!("events-tail-{}.0", prefix.len())],
        "name carries the prefix byte offset"
    );
    let arch = s
        .run_dir("r1")
        .join("journal-recovery")
        .join(&archives(&s)[0]);
    assert_eq!(fs::read(&arch).unwrap(), tail);
    let now = fs::read(log_path(&s)).unwrap();
    assert!(now.starts_with(&prefix), "complete records never rewritten");
    assert_clean_seqs(&s);
    assert_eq!(s.events("r1")[last_seq as usize]["kind"], "run_resumed");
    assert_eq!(s.events("r1")[last_seq as usize]["seq"], last_seq + 1);
    assert_eq!(s.status("r1")["run"]["phase"], "complete");
    assert_eq!(s.commits(), 4, "base + three tasks, none twice");
}

#[test]
fn an_unterminated_but_valid_record_is_still_torn_and_never_counted() {
    let (s, _) = paused("torn-valid");
    let prefix = fs::read(log_path(&s)).unwrap();
    let n = s.events("r1").len() as u64;
    // A syntactically perfect next record, minus its delimiter: it was never acknowledged.
    let tail = format!(
        "{{\"v\":1,\"seq\":{},\"at_unix\":1,\"run_id\":\"r1\",\"kind\":\"ghost\",\"task\":null,\"data\":{{}}}}",
        n + 1
    );
    append_bytes(&log_path(&s), tail.as_bytes());

    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 0);
    let arch = s
        .run_dir("r1")
        .join("journal-recovery")
        .join(format!("events-tail-{}.0", prefix.len()));
    assert_eq!(fs::read(arch).unwrap(), tail.as_bytes());
    assert!(!kinds(&s.events("r1")).contains(&"ghost"));
    assert_clean_seqs(&s);
}

#[test]
fn crash_after_cas_with_a_torn_tail_recovers_once_and_archives_the_tail() {
    let s = Scratch::new("torn-aftercas");
    let m = s.manifest(
        &[("t1", "ok|src/one.txt|a"), ("t2", "ok|docs/two.txt|b")],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, Some("after_cas"))), 86);
    let landed = s.head();
    let prefix = fs::read(log_path(&s)).unwrap();
    append_bytes(&log_path(&s), b"{\"v\":1,\"seq\"");

    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.commits(), 3, "no duplicate commit");
    assert_eq!(s.git(&["rev-parse", "HEAD~1"]), landed);
    assert_eq!(archives(&s), [format!("events-tail-{}.0", prefix.len())]);
    assert_clean_seqs(&s);
    let ev = s.events("r1");
    let k = kinds(&ev);
    assert_eq!(k.iter().filter(|k| **k == "task_committed").count(), 2);
    assert!(k.contains(&"cas_recovered"));
}

#[test]
fn retry_after_an_interrupted_recovery_reuses_a_matching_archive_and_never_overwrites_another() {
    // Interrupted after the archive landed, before the truncate: same bytes, same name.
    let (s, _) = paused("torn-retry");
    let prefix = fs::read(log_path(&s)).unwrap();
    let tail = b"half a rec";
    append_bytes(&log_path(&s), tail);
    let dir = s.run_dir("r1").join("journal-recovery");
    fs::create_dir(&dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let existing = dir.join(format!("events-tail-{}.0", prefix.len()));
    fs::write(&existing, tail).unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 0);
    assert_eq!(archives(&s), [format!("events-tail-{}.0", prefix.len())]);
    assert_eq!(fs::read(&existing).unwrap(), tail);
    assert_clean_seqs(&s);

    // A different file already holds the name (e.g. a partial one from another failure): kept, next slot used.
    let (s, _) = paused("torn-differs");
    let prefix = fs::read(log_path(&s)).unwrap();
    append_bytes(&log_path(&s), tail);
    let dir = s.run_dir("r1").join("journal-recovery");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let other = dir.join(format!("events-tail-{}.0", prefix.len()));
    fs::write(&other, b"someone else's evidence").unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 0);
    assert_eq!(fs::read(&other).unwrap(), b"someone else's evidence");
    assert_eq!(
        fs::read(dir.join(format!("events-tail-{}.1", prefix.len()))).unwrap(),
        tail
    );
    // A second resume of the finished run has nothing left to repair or archive.
    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 0);
    assert_eq!(archives(&s).len(), 2);
}

#[test]
fn a_bad_complete_record_is_refused_with_the_log_controls_and_state_untouched() {
    let rec = |seq: u64, v: u64, run: &str| {
        format!(
            "{{\"v\":{v},\"seq\":{seq},\"at_unix\":1,\"run_id\":\"{run}\",\"kind\":\"x\",\"task\":null,\"data\":{{}}}}\n"
        )
    };
    for name in [
        "malformed",
        "extra-field",
        "foreign",
        "version",
        "gap",
        "repeat",
    ] {
        let (s, _) = paused(&format!("bad-{name}"));
        let n = s.events("r1").len() as u64 + 1;
        let bad = match name {
            "malformed" => "not json at all\n".to_string(),
            "extra-field" => rec(n, 1, "r1").replace("\"data\"", "\"zz\":1,\"data\""),
            "foreign" => rec(n, 1, "other"),
            "version" => rec(n, 2, "r1"),
            "gap" => rec(n + 1, 1, "r1"),
            _ => rec(n - 1, 1, "r1"),
        };
        append_bytes(&log_path(&s), bad.as_bytes());
        // A torn tail after the bad record must not be archived or truncated either.
        append_bytes(&log_path(&s), b"torn");
        s.control("r1", "STOP");
        let (log, run) = (
            fs::read(log_path(&s)).unwrap(),
            fs::read(s.run_dir("r1").join("run.json")).unwrap(),
        );
        let archived = fs::read_dir(s.run_dir("r1").join("stop-archive"))
            .unwrap()
            .count();

        let out = s.lmloop(&["fixture-resume", "r1"], None);
        assert_eq!(
            code(&out),
            8,
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("journal_"),
            "{name}"
        );
        assert_eq!(fs::read(log_path(&s)).unwrap(), log, "{name}");
        assert_eq!(
            fs::read(s.run_dir("r1").join("run.json")).unwrap(),
            run,
            "{name}"
        );
        assert!(
            s.run_dir("r1").join("STOP").exists(),
            "{name}: control kept"
        );
        assert_eq!(
            fs::read_dir(s.run_dir("r1").join("stop-archive"))
                .unwrap()
                .count(),
            archived,
            "{name}: nothing newly archived"
        );
        assert!(archives(&s).is_empty(), "{name}");
        assert_eq!(s.commits(), 2, "{name}");
    }
}

#[test]
fn only_resumable_phases_are_repaired_and_unsafe_artifacts_are_refused() {
    // A failed run must be refused before an invalid/torn journal is touched.
    let s = Scratch::new("torn-failed");
    let m = s.manifest(
        &[
            ("t1", "ok|src/one.txt|FAIL here"),
            ("t2", "ok|src/two.txt|done"),
        ],
        30,
    );
    assert_eq!(code(&s.run("r1", &m, None)), 10);
    append_bytes(&log_path(&s), b"torn");
    let log = fs::read(log_path(&s)).unwrap();
    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 8);
    assert_eq!(fs::read(log_path(&s)).unwrap(), log);
    assert!(archives(&s).is_empty());

    // Crash before the CAS: refused, the torn tail stays for a human.
    let s = Scratch::new("torn-beforecas");
    let m = s.manifest(&[("t1", "ok|src/one.txt|a")], 30);
    assert_eq!(code(&s.run("r1", &m, Some("before_cas"))), 86);
    append_bytes(&log_path(&s), b"torn");
    let log = fs::read(log_path(&s)).unwrap();
    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 8);
    assert_eq!(fs::read(log_path(&s)).unwrap(), log);
    assert!(archives(&s).is_empty());

    // A symlinked archive directory is refused; the tail is not truncated.
    let (s, _) = paused("torn-symlink");
    append_bytes(&log_path(&s), b"torn");
    let log = fs::read(log_path(&s)).unwrap();
    let elsewhere = s.0.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, s.run_dir("r1").join("journal-recovery")).unwrap();
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 8, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(log_path(&s)).unwrap(), log);
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

    // A symlinked journal is refused outright.
    let (s, _) = paused("link-journal");
    let real = s.0.join("real-events");
    fs::rename(log_path(&s), &real).unwrap();
    std::os::unix::fs::symlink(&real, log_path(&s)).unwrap();
    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 8);
    assert_eq!(s.status("r1")["run"]["phase"], "paused");
}

#[test]
fn a_losing_owner_leaves_a_torn_journal_exactly_as_found() {
    let (s, _) = paused("torn-loser");
    // Hold the lease with a second run? No: hold it by resuming a hanging task.
    let pidfile = s.0.join("pid");
    let m2 = s.manifest(
        &[("t9", &format!("hang|src/nine.txt|{}", pidfile.display()))],
        30,
    );
    drop(m2);
    // Simplest owner: fixture-run on a different id would not share the dir, so lock it directly.
    use std::os::unix::fs::OpenOptionsExt;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(s.run_dir("r1").join("owner.lock"))
        .unwrap();
    lock.lock().unwrap();
    append_bytes(&log_path(&s), b"torn");
    let log = fs::read(log_path(&s)).unwrap();
    let run = fs::read(s.run_dir("r1").join("run.json")).unwrap();
    s.control("r1", "STOP");

    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 7);
    assert_eq!(fs::read(log_path(&s)).unwrap(), log);
    assert_eq!(fs::read(s.run_dir("r1").join("run.json")).unwrap(), run);
    assert!(s.run_dir("r1").join("STOP").exists());
    assert!(archives(&s).is_empty());
}

#[test]
fn a_missing_journal_with_run_state_is_refused_not_invented() {
    let (s, _) = paused("missing-journal");
    fs::remove_file(log_path(&s)).unwrap();
    let run = fs::read(s.run_dir("r1").join("run.json")).unwrap();
    let out = s.lmloop(&["fixture-resume", "r1"], None);
    assert_eq!(code(&out), 8, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("journal_missing"));
    assert!(!log_path(&s).exists(), "no history was created");
    assert_eq!(fs::read(s.run_dir("r1").join("run.json")).unwrap(), run);
}

#[test]
fn archive_never_truncates_a_predictable_temp_and_refuses_a_hard_linked_archive() {
    use std::os::unix::fs::PermissionsExt;
    let private =
        |p: &Path, mode: u32| fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    let tail = b"half a rec";

    // A stale temp under the old predictable name, hard-linked to evidence, survives untouched.
    let (s, _) = paused("tmp-evidence");
    let prefix = fs::read(log_path(&s)).unwrap();
    append_bytes(&log_path(&s), tail);
    let dir = s.run_dir("r1").join("journal-recovery");
    fs::create_dir(&dir).unwrap();
    private(&dir, 0o700);
    let evidence = s.0.join("evidence");
    fs::write(&evidence, b"precious").unwrap();
    private(&evidence, 0o600);
    fs::hard_link(
        &evidence,
        dir.join(format!("events-tail-{}.0.tmp", prefix.len())),
    )
    .unwrap();
    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 0);
    assert_eq!(fs::read(&evidence).unwrap(), b"precious");
    assert_eq!(
        fs::read(dir.join(format!("events-tail-{}.0", prefix.len()))).unwrap(),
        tail
    );

    // A matching archive that is hard-linked elsewhere is refused and the tail kept.
    let (s, _) = paused("archive-hardlink");
    let prefix = fs::read(log_path(&s)).unwrap();
    append_bytes(&log_path(&s), tail);
    let log = fs::read(log_path(&s)).unwrap();
    let dir = s.run_dir("r1").join("journal-recovery");
    fs::create_dir(&dir).unwrap();
    private(&dir, 0o700);
    let linked = dir.join(format!("events-tail-{}.0", prefix.len()));
    fs::write(&linked, tail).unwrap();
    private(&linked, 0o600);
    fs::hard_link(&linked, s.0.join("alias")).unwrap();
    assert_eq!(code(&s.lmloop(&["fixture-resume", "r1"], None)), 8);
    assert_eq!(fs::read(log_path(&s)).unwrap(), log);
}
