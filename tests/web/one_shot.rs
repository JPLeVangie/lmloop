use super::*;
use lmloop::operator::Operator;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const SPENT: &str = "the one-shot launch was already used";
const UNCHECKED: &str = "the one-shot claim could not be checked";

fn launch_demo(a: &str, rev: &str) -> Reply {
    post(
        a,
        "/api/runs",
        json!({"project": "demo", "objective": "x", "revision": rev}),
    )
}

fn assert_spent(a: &str, s: &Scratch, runs: usize, reason: &str) {
    let p = demo(a);
    assert_eq!(
        (p["eligible"].as_bool(), p["reason"].as_str()),
        (Some(false), Some(reason))
    );
    // Complete is saved before the engine releases its checkout guard.
    let started = std::time::Instant::now();
    let r = loop {
        let r = launch_demo(a, p["revision"].as_str().unwrap());
        assert_eq!(s.run_count(), runs, "a refused launch published a run");
        if r.kind() != "busy" || started.elapsed() > Duration::from_secs(5) {
            break r;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        (r.status, r.kind().as_str()),
        (409, "ineligible"),
        "{}",
        r.body
    );
    assert_eq!(r.json()["error"]["message"], reason);
    assert!(
        !r.body.contains("/tmp") && !r.body.contains("lmloop-web-"),
        "{}",
        r.body
    );
    assert_eq!(s.run_count(), runs, "a refused launch published a run");
}

#[test]
fn a_one_shot_project_spends_only_on_a_valid_launch_and_stays_spent_across_restart() {
    let s = Scratch::new("one-shot");
    let (registry, template) = s.registry("ok|src/one.txt|x");
    let plain = s.serve_launch(&registry);
    let rev0 = demo(plain.addr.as_str())["revision"]
        .as_str()
        .unwrap()
        .to_string();
    drop(plain);
    s.one_shot(&registry);
    let srv = s.serve_launch(&registry);
    let a = srv.addr.as_str();
    let p = demo(a);
    assert_eq!(p["eligible"], true);
    let rev = p["revision"].as_str().unwrap().to_string();
    assert_ne!(
        rev, rev0,
        "the one-shot choice is part of the reviewed revision"
    );
    assert_eq!(launch_demo(a, &rev0).kind(), "stale_revision");

    // Nothing that is refused before the claim spends the shot.
    let claims = s.state().join("v1/one-shot");
    let kinds = |objective: &str, revision: &str| {
        let r = post(
            a,
            "/api/runs",
            json!({"project": "demo", "objective": objective, "revision": revision}),
        );
        (r.status, r.kind())
    };
    assert_eq!(kinds("x", "stale"), (409, "stale_revision".into()));
    assert_eq!(kinds("  ", &rev), (400, "usage".into()));
    fs::write(s.0.join("repo/README"), "dirty\n").unwrap();
    assert_eq!(kinds("x", &rev), (409, "ineligible".into()));
    fs::write(s.0.join("repo/README"), "base\n").unwrap();
    s.edit_template(&template, |v| v["gate"]["timeout_secs"] = json!(31));
    assert_eq!(kinds("x", &rev), (409, "stale_revision".into()));
    s.edit_template(&template, |v| v["gate"]["timeout_secs"] = json!(30));
    let git_dir = lmloop::git::checkout_dir(&s.0.join("repo"))
        .unwrap()
        .unwrap();
    let held = lmloop::lease::claim_checkout(&git_dir).unwrap().unwrap();
    assert_eq!(kinds("x", &rev), (409, "busy".into()));
    drop(held);
    assert!(!claims.exists(), "a refused launch spent the shot");
    assert_eq!(s.run_count(), 0);
    assert_eq!(demo(a)["eligible"], true);

    // A launch that passes everything spends it, once.
    let r = launch_demo(a, &rev);
    assert_eq!(r.status, 202, "{}", r.body);
    let id = r.json()["id"].as_str().unwrap().to_string();
    wait_phase(a, &id, "complete");
    {
        use std::os::unix::fs::PermissionsExt;
        let m = fs::metadata(claims.join("demo")).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
    }
    assert_spent(a, &s, 1, SPENT);

    // A restart on the same state root, and a second process sharing it, see the same claim.
    drop(srv);
    let again = s.serve_launch(&registry);
    assert_spent(again.addr.as_str(), &s, 1, SPENT);
    let other = s.serve_launch(&registry);
    assert_spent(other.addr.as_str(), &s, 1, SPENT);
    assert!(claims.join("demo").exists());
}

#[test]
fn two_processes_on_one_state_root_cannot_both_launch_a_one_shot_project() {
    let s = Scratch::new("one-shot-race");
    let (registry, _) = s.registry("ok|src/one.txt|x");
    s.one_shot(&registry);
    let (x, y) = (s.serve_launch(&registry), s.serve_launch(&registry));
    let rev = demo(x.addr.as_str())["revision"]
        .as_str()
        .unwrap()
        .to_string();
    let go = |a: String, rev: String| std::thread::spawn(move || launch_demo(&a, &rev).status);
    let (hx, hy) = (go(x.addr.clone(), rev.clone()), go(y.addr.clone(), rev));
    let mut got = [hx.join().unwrap(), hy.join().unwrap()];
    got.sort();
    assert_eq!(got, [202, 409]);
    assert_eq!(s.run_count(), 1);
}

#[test]
fn a_one_shot_launch_that_fails_before_any_worker_pulse_still_spends_the_shot() {
    let s = Scratch::new("one-shot-stall");
    let (registry, template) = s.registry("stall|src/one.txt|x");
    let progress = s.0.join("progress");
    s.private_bytes(&progress, b"");
    s.edit_template(&template, |v| {
        v["worker"]["watchdog"] =
            json!({"progress_file": progress, "startup_secs": 1, "idle_secs": 1});
    });
    s.one_shot(&registry);
    let srv = s.serve_launch(&registry);
    let a = srv.addr.as_str();
    let r = launch_demo(a, demo(a)["revision"].as_str().unwrap());
    assert_eq!(r.status, 202, "{}", r.body);
    let id = r.json()["id"].as_str().unwrap().to_string();
    wait_phase(a, &id, "failed");
    assert_eq!(fs::read(&progress).unwrap(), b"", "the worker never pulsed");
    // A stale revision is refused before the checkout guard, so probe with the current one.
    // The checkout is now dirty as well, but the spent shot is what is reported.
    let rev = demo(a)["revision"].as_str().unwrap().to_string();
    let t = Instant::now();
    while launch_demo(a, &rev).kind() == "busy" {
        assert!(t.elapsed() < Duration::from_secs(10), "slot never freed");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_spent(a, &s, 1, SPENT);
}

#[test]
fn an_unreadable_or_malformed_one_shot_claim_refuses_and_is_never_removed_or_rewritten() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let s = Scratch::new("one-shot-bad");
    let (registry, _) = s.registry("ok|src/one.txt|x");
    s.one_shot(&registry);
    let srv = s.serve_launch(&registry);
    let a = srv.addr.as_str();
    let dir = s.state().join("v1/one-shot");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let claim = dir.join("demo");

    for body in [
        &b"{"[..],
        b"",
        b"{\"claim_version\":1,\"project\":\"other\",\"claimed_at_unix\":1}",
    ] {
        s.private_bytes(&claim, body);
        assert_spent(a, &s, 0, UNCHECKED);
        assert_eq!(fs::read(&claim).unwrap(), body, "a bad claim was rewritten");
    }
    fs::remove_file(&claim).unwrap();
    symlink(s.0.join("repo/README"), &claim).unwrap();
    assert_spent(a, &s, 0, UNCHECKED);
    assert!(
        fs::symlink_metadata(&claim)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    fs::remove_file(&claim).unwrap();
    // A shared directory is not trusted either, and nothing is created in it.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_spent(a, &s, 0, UNCHECKED);
    assert!(!claim.exists());
}

#[test]
fn the_one_shot_claim_is_revalidated_under_the_engines_checkout_guard() {
    use lmloop::project::Registry;
    let s = Scratch::new("one-shot-guard");
    let (registry, _) = s.registry("ok|src/one.txt|x");
    s.one_shot(&registry);
    let reg = Registry::load(&registry).unwrap();
    let root = fs::canonicalize(s.state()).unwrap();
    let prepare = || {
        let rev = reg.options(&root)["projects"][0]["revision"]
            .as_str()
            .unwrap()
            .to_string();
        reg.prepare(&root, "demo", "x", &rev)
    };
    let launch = |shot: &lmloop::project::Shot, p: lmloop::serial::Policy| {
        Operator::new(&root).launch_pilot_guarded("r1", p, |p| shot.claim(p))
    };
    let claim = root.join("v1/one-shot/demo");
    let head = s.git(&["rev-parse", "HEAD"]);

    // The checkout turns dirty after `prepare` passed: refused under the guard, shot unspent.
    let (policy, shot) = prepare().unwrap();
    fs::write(s.0.join("repo/README"), "dirty\n").unwrap();
    let e = launch(&shot, policy).expect_err("launched a dirty checkout");
    assert_eq!(
        (e.kind, e.message.as_str()),
        ("ineligible", "the checkout has uncommitted changes")
    );
    assert!(!claim.exists() && !root.join("v1/runs/r1").exists());
    fs::write(s.0.join("repo/README"), "base\n").unwrap();

    // Another process spends the shot after `prepare` passed: refused under the guard.
    let (policy, shot) = prepare().unwrap();
    let (other_policy, other) = prepare().unwrap();
    other.claim(&other_policy).unwrap();
    let e = launch(&shot, policy).expect_err("spent shot launched");
    assert_eq!((e.kind, e.message.as_str()), ("ineligible", SPENT));
    assert!(!root.join("v1/runs/r1").exists());
    assert_eq!(s.git(&["rev-parse", "HEAD"]), head);
    assert!(claim.exists());
}

#[test]
fn a_resume_on_a_held_checkout_is_a_typed_409_busy_that_leaves_run_state_alone() {
    let s = Scratch::new("resume-checkout");
    s.start_paused("r1", "ok|docs/two.txt|x");
    let srv = s.serve();
    let a = srv.addr.as_str();
    let run = s.state().join("v1/runs/r1");
    let (head, run_json) = (
        s.git(&["rev-parse", "HEAD"]),
        fs::read(run.join("run.json")).unwrap(),
    );
    let events = fs::read(run.join("events.jsonl")).ok();
    let git_dir = lmloop::git::checkout_dir(&s.0.join("repo"))
        .unwrap()
        .unwrap();
    let held = lmloop::lease::claim_checkout(&git_dir).unwrap().unwrap();

    let r = post(a, "/api/runs/r1/resume", json!({}));
    assert_eq!((r.status, r.kind().as_str()), (409, "busy"), "{}", r.body);
    // owner.lock metadata is rewritten by the claim, so the message must not deny it.
    assert!(!r.body.contains("nothing was changed"), "{}", r.body);
    assert_eq!(s.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(run.join("run.json")).unwrap(), run_json);
    assert_eq!(fs::read(run.join("events.jsonl")).ok(), events);

    drop(held);
    let r = post(a, "/api/runs/r1/resume", json!({}));
    assert_eq!(r.status, 202, "{}", r.body);
}

#[test]
fn web_launch_multi_task_isolated_worktree_end_to_end() {
    let s = Scratch::new("launch-multi-wt");
    let (registry, template) = s.registry("ok|src/one.txt|from-template");
    let wt_root = s.0.join("worktrees");
    fs::create_dir_all(&wt_root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wt_root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let prog = s.0.join("progress.log");
    fs::write(&prog, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut v: Value = serde_json::from_slice(&fs::read(&template).unwrap()).unwrap();
    v["worktree"] = json!({ "root": wt_root, "branch_prefix": "webwt" });
    v["worker"].as_object_mut().unwrap().remove("timeout_secs");
    v["worker"]["watchdog"] = json!({ "startup_secs": 4, "idle_secs": 2, "progress_file": prog });
    v["tasks"] = json!([
        { "id": "t1", "prompt": format!("pulse|src/one.txt|{}", prog.display()), "scopes": ["src/one.txt"] },
        { "id": "t2", "prompt": format!("pulse|docs/two.txt|{}", prog.display()), "scopes": ["docs/two.txt"] },
    ]);
    s.private(&template, &v);

    let base_head = s.git(&["rev-parse", "HEAD"]);
    let srv = s.serve_launch(&registry);
    let a = srv.addr.as_str();
    let opts = get(a, "/api/launch-options");
    assert_eq!(opts.status, 200);
    assert!(
        !opts.body.contains("worktrees"),
        "worktree root path leaked: {}",
        opts.body
    );
    let p = &opts.json()["projects"][0];
    assert_eq!(p["eligible"], true);
    assert_eq!(p["worktree"], true);
    assert_eq!(p["budget"]["tasks"], 2);
    assert!(p["budget"]["worker_timeout_secs"].is_null());
    assert_eq!(p["scopes"], json!(["src/one.txt", "docs/two.txt"]));

    let rev = p["revision"].as_str().unwrap().to_string();
    let r = post(
        a,
        "/api/runs",
        json!({"project": "demo", "objective": "build both parts", "revision": rev}),
    );
    assert_eq!(r.status, 202, "{}", r.body);
    let id = r.json()["id"].as_str().unwrap().to_string();
    let detail = wait_phase(a, &id, "complete");
    assert_eq!(detail["complete"], true);
    assert_eq!(detail["branch"], format!("webwt/{id}"));
    assert_eq!(detail["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(detail["tasks"][0]["changed"], json!(["src/one.txt"]));
    assert_eq!(detail["tasks"][1]["changed"], json!(["docs/two.txt"]));
    // Base checkout untouched; isolated worktree has both files.
    assert_eq!(s.git(&["rev-parse", "HEAD"]), base_head);
    assert!(!s.0.join("repo/src/one.txt").exists());
    assert!(wt_root.join(&id).join("src/one.txt").exists());
    assert!(wt_root.join(&id).join("docs/two.txt").exists());
    // Objective is stored separately in policy, not appended to task prompts.
    let st: Value = serde_json::from_slice(
        &fs::read(s.state().join(format!("v1/runs/{id}/run.json"))).unwrap(),
    )
    .unwrap();
    for i in [0, 1] {
        let prompt = st["policy"]["tasks"][i]["prompt"].as_str().unwrap();
        assert!(!prompt.contains("build both parts"), "task {i}: {prompt}");
    }
    assert_eq!(st["policy"]["objective"], "build both parts");
    assert_eq!(detail["objective"], "build both parts");
    // Completed worktree run exposes diffstat and actions.merge, and POST /merge lands it cleanly.
    let diffstat = detail["diffstat"].as_str().unwrap_or("");
    assert!(
        diffstat.contains("src/one.txt") && diffstat.contains("docs/two.txt"),
        "diffstat: {diffstat}"
    );
    assert_eq!(
        detail["actions"]["merge"]["available"], true,
        "{}",
        detail["actions"]
    );

    let merged = post(a, &format!("/api/runs/{id}/merge"), json!({}));
    assert_eq!(merged.status, 200, "{}", merged.body);
    let mj = merged.json();
    assert_eq!(mj["landed"], true);
    assert_eq!(mj["worktree_removed"], true);
    assert_eq!(mj["branch_deleted"], true);
    assert_ne!(s.git(&["rev-parse", "HEAD"]), base_head);
    assert!(s.0.join("repo/src/one.txt").exists());
    assert!(s.0.join("repo/docs/two.txt").exists());
    assert!(!wt_root.join(&id).exists());

    // After merge: actions.merge is unavailable and a second POST /merge is refused.
    let after = get(a, &format!("/api/runs/{id}")).json();
    assert_eq!(after["actions"]["merge"]["available"], false);
    assert!(after["diffstat"].is_null());
    let again = post(a, &format!("/api/runs/{id}/merge"), json!({}));
    assert_eq!(again.status, 409, "{}", again.body);
}

#[test]
fn web_merge_refuses_diverged_base_or_dirty_worktree_without_discarding_anything() {
    let s = Scratch::new("merge-refuse");
    let (registry, template) = s.registry("ok|src/one.txt|from-run");
    let wt_root = s.0.join("worktrees");
    fs::create_dir_all(&wt_root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wt_root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut v: Value = serde_json::from_slice(&fs::read(&template).unwrap()).unwrap();
    v["worktree"] = json!({ "root": wt_root, "branch_prefix": "webwt" });
    v["tasks"] = json!([
        { "id": "t1", "prompt": "ok|src/one.txt|from-run", "scopes": ["src/one.txt"] },
    ]);
    s.private(&template, &v);

    let srv = s.serve_launch(&registry);
    let a = srv.addr.as_str();
    let rev = get(a, "/api/launch-options").json()["projects"][0]["revision"]
        .as_str()
        .unwrap()
        .to_string();
    let id = post(
        a,
        "/api/runs",
        json!({"project": "demo", "objective": "single change", "revision": rev}),
    )
    .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = wait_phase(a, &id, "complete");

    // 1. Dirty worktree is refused without changing base or removing worktree.
    let wt = wt_root.join(&id);
    fs::write(wt.join("scratch.txt"), "uncommitted\n").unwrap();
    let dirty_res = post(a, &format!("/api/runs/{id}/merge"), json!({}));
    assert_eq!(dirty_res.status, 409, "{}", dirty_res.body);
    assert!(dirty_res.body.contains("uncommitted"), "{}", dirty_res.body);
    assert!(wt.join("scratch.txt").exists());
    fs::remove_file(wt.join("scratch.txt")).unwrap();

    // 2. Diverged base branch is refused cleanly and leaves worktree intact.
    fs::write(s.0.join("repo/other.txt"), "diverged\n").unwrap();
    s.git(&["add", "other.txt"]);
    s.git(&["commit", "-m", "diverge base"]);
    let diverged_head = s.git(&["rev-parse", "HEAD"]);
    let div_res = post(a, &format!("/api/runs/{id}/merge"), json!({}));
    assert_eq!(div_res.status, 409, "{}", div_res.body);
    assert!(div_res.body.contains("fast-forward"), "{}", div_res.body);
    assert_eq!(s.git(&["rev-parse", "HEAD"]), diverged_head);
    assert!(wt.join("src/one.txt").exists());
}

#[test]
fn web_restart_does_not_kill_running_worker_and_pwa_assets_are_served() {
    let s = Scratch::new("detached-pwa");
    s.start_paused("r1", "slow|docs/two.txt|x");
    let srv1 = s.serve();
    let a1 = srv1.addr.clone();

    // PWA assets and CSP directives are served cleanly.
    let mf = get(&a1, "/manifest.json");
    assert_eq!(mf.status, 200, "{}", mf.body);
    assert_eq!(mf.json()["display"], "standalone");
    assert!(
        mf.header("content-security-policy")
            .unwrap()
            .contains("manifest-src 'self'")
    );
    assert!(
        mf.header("content-security-policy")
            .unwrap()
            .contains("worker-src 'self'")
    );
    let sw = get(&a1, "/sw.js");
    assert_eq!(sw.status, 200, "{}", sw.body);
    assert_eq!(sw.header("service-worker-allowed"), Some("/"));
    for icon in [
        "/favicon.png",
        "/apple-touch-icon.png",
        "/icon-192.png",
        "/icon-512.png",
        "/icon-maskable-512.png",
    ] {
        let r = get(&a1, icon);
        assert_eq!(r.status, 200, "{icon}");
    }

    // Resume in a detached worker process and wait until the worker is live.
    let res = post(&a1, "/api/runs/r1/resume", json!({}));
    assert_eq!(res.status, 202, "{}", res.body);
    let t = Instant::now();
    loop {
        let v = get(&a1, "/api/runs/r1").json();
        if v["phase"] == "worker" && v["actions"]["stop_now"]["available"] == true {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "worker never started: {v}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Kill the web server completely and start a fresh one on the same state root.
    drop(srv1);
    let srv2 = s.serve();
    let a2 = srv2.addr.clone();

    // The worker survived the web server restart and is still owned and controllable.
    let v = get(&a2, "/api/runs/r1").json();
    assert_eq!(v["phase"], "worker", "{v}");
    assert_eq!(v["owner_lost"], false, "{v}");
    assert_eq!(v["actions"]["stop_now"]["available"], true, "{v}");

    let stop = post(&a2, "/api/runs/r1/control", json!({"control": "stop_now"}));
    assert_eq!(stop.status, 200, "{}", stop.body);
    wait_phase(&a2, "r1", "stopped");
}

#[test]
fn web_plan_decision_records_refuses_bad_and_resumes_to_complete() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let s = Scratch::new("plan-decision");
    fs::set_permissions(s.state(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(s.0.join("plans"))
        .unwrap();
    let worker = s.0.join("worker");
    let count = s.0.join("count");
    let body = format!(
        "#!/bin/sh\nplan=$1; shift\nc=0; [ -e {0} ] && c=$(cat {0}); c=$((c+1)); echo $c > {0}\n\
         if [ $c -eq 1 ]; then\n\
           printf -- '- [ ] step\\n' > \"$plan\"\n\
           printf '{{\"decisions\":[\"a\",\"b\",\"c\"],\"approach\":\"x\",\"exclusions\":\"y\"}}' > \"$(dirname \"$plan\")/review.json\"\n\
         else\n\
           mkdir -p src; echo ok > src/a.txt; printf -- '- [x] step\\n' > \"$plan\"; echo expected ok, observed ok > \"$1\"\n\
         fi\n\
         printf '{{\"type\":\"step_start\",\"sessionID\":\"ses_%s\"}}\\n' $c\n\
         printf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_%s\",\"part\":{{\"reason\":\"stop\"}}}}\\n' $c\n",
        count.display()
    );
    fs::write(&worker, body).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let manifest = json!({
        "manifest_version": 1,
        "repo": s.0.join("repo"),
        "objective": "ship one step",
        "plan": { "dir": s.0.join("plans") },
        "worker": { "argv": [worker, "{plan_file}", "{findings_file}"], "timeout_secs": 30 },
        "gate": { "argv": [fx.join("gate-no-fail")], "timeout_secs": 30 },
        "loop": {
            "max_sessions": 3,
            "prompt": "do work",
            "scopes": ["src/a.txt"],
            "require_plan_approval": true
        }
    });
    let mpath = s.0.join("manifest.json");
    fs::write(&mpath, manifest.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .arg("--state-root")
        .arg(s.state())
        .args(["fixture-run", "r1", "--manifest"])
        .arg(&mpath)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(12), "{out:?}");

    let srv = s.serve();
    let a = srv.addr.as_str();
    let v = get(a, "/api/runs/r1").json();
    assert_eq!(v["phase"], "awaiting_plan_approval");
    assert_eq!(get(a, "/api/runs/lmloop/r1").json()["state"], "paused");
    assert_eq!(v["plan_review"]["pending"], true);
    assert_eq!(v["plan_review"]["revision"], 1);
    assert_eq!(v["actions"]["resume"]["available"], false);

    // Bad inputs fail closed with 400; stale revision fails closed with 409; no worker runs.
    assert_eq!(
        post(
            a,
            "/api/runs/r1/plan-decision",
            json!({"decision": "ship", "revision": 1, "note": ""})
        )
        .status,
        400
    );
    assert_eq!(
        post(
            a,
            "/api/runs/r1/plan-decision",
            json!({"decision": "edit", "revision": 1, "note": "   "})
        )
        .status,
        400
    );
    assert_eq!(
        post(
            a,
            "/api/runs/r1/plan-decision",
            json!({"decision": "approve", "revision": 1, "note": "", "extra": 1})
        )
        .status,
        400
    );
    assert_eq!(
        post(
            a,
            "/api/runs/r1/plan-decision",
            json!({"decision": "approve", "revision": 9, "note": ""})
        )
        .status,
        409
    );
    assert_eq!(fs::read_to_string(&count).unwrap().trim(), "1");

    // Valid decision records a 200 receipt only and never spawns a worker.
    let ok = post(
        a,
        "/api/runs/r1/plan-decision",
        json!({"decision": "approve", "revision": 1, "note": ""}),
    );
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(ok.json()["action"], "plan_approve");
    assert_eq!(fs::read_to_string(&count).unwrap().trim(), "1");

    // Duplicate decision is refused with 409.
    assert_eq!(
        post(
            a,
            "/api/runs/r1/plan-decision",
            json!({"decision": "approve", "revision": 1, "note": ""})
        )
        .status,
        409
    );

    // Explicit resume executes autonomously and completes with no post-completion approval gate.
    let res = post(a, "/api/runs/r1/resume", json!({}));
    assert_eq!(res.status, 202, "{}", res.body);
    let done = wait_phase(a, "r1", "complete");
    assert_eq!(done["complete"], true);
    assert_eq!(get(a, "/api/runs/lmloop/r1").json()["state"], "completed");
    assert_eq!(done["actions"]["approve"]["available"], false);
    assert_eq!(done["actions"]["request_changes"]["available"], false);
    assert_eq!(fs::read_to_string(&count).unwrap().trim(), "2");
}

#[test]
fn web_follow_up_adopts_completed_worktree_and_blocks_parent_duplicate_and_merge() {
    let s = Scratch::new("follow-up-web");
    let plans = s.0.join("plans");
    let wt_root = s.0.join("worktrees");
    fs::create_dir_all(&plans).unwrap();
    fs::create_dir_all(&wt_root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(s.state(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&plans, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&wt_root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let count = s.0.join("count");
    let worker = s.0.join("worker.sh");
    fs::write(
        &worker,
        format!(
            "#!/bin/sh\nplan=$1; findings=$2; n=0; [ -e {0} ] && n=$(cat {0}); n=$((n+1)); echo $n > {0}\n\
             if [ $n -eq 1 ]; then\n\
               mkdir -p src && echo v1 > src/a.txt && echo expected ok, observed ok > \"$findings\" && printf -- '- [x] initial\\n' > \"$plan\"\n\
             elif [ $n -eq 2 ]; then\n\
               printf -- '- [ ] polish\\n' > \"$plan\"\n\
               printf '{{\"decisions\":[\"polish b\",\"keep a\",\"verify gate\"],\"approach\":\"edit b\",\"exclusions\":\"none\"}}\\n' > \"$(dirname \"$plan\")/review.json\"\n\
             else\n\
               mkdir -p src && echo v2 > src/b.txt && echo expected ok, observed ok > \"$findings\" && printf -- '- [x] polish\\n' > \"$plan\"\n\
             fi\n\
             printf '{{\"type\":\"step_start\",\"sessionID\":\"ses_%s\"}}\\n' $n\n\
             printf '{{\"type\":\"step_finish\",\"sessionID\":\"ses_%s\",\"part\":{{\"reason\":\"stop\"}}}}\\n' $n\n",
            count.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let manifest = json!({
        "manifest_version": 1,
        "repo": s.0.join("repo"),
        "objective": "initial change",
        "plan": { "dir": fs::canonicalize(&plans).unwrap() },
        "worktree": { "root": fs::canonicalize(&wt_root).unwrap(), "branch_prefix": "webwt" },
        "worker": { "argv": [worker, "{plan_file}", "{findings_file}"], "timeout_secs": 30 },
        "gate": { "argv": [fx.join("gate-no-fail")], "timeout_secs": 30 },
        "loop": {
            "max_sessions": 3,
            "prompt": "do work",
            "scopes": ["src"],
            "require_plan_approval": false
        }
    });
    let mpath = s.0.join("manifest.json");
    fs::write(&mpath, manifest.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .arg("--state-root")
        .arg(s.state())
        .args(["fixture-run", "r1", "--manifest"])
        .arg(&mpath)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{out:?}\n{}",
        fs::read_to_string(s.state().join("v1/runs/r1/run.json")).unwrap_or_default()
    );

    let srv = s.serve();
    let a = srv.addr.as_str();

    // Invalid payloads fail closed with 400.
    assert_eq!(
        post(a, "/api/runs/r1/follow-up", json!({"objective": "   "})).status,
        400
    );
    assert_eq!(
        post(
            a,
            "/api/runs/r1/follow-up",
            json!({"objective": "ok", "extra": 1})
        )
        .status,
        400
    );
    assert_eq!(
        post(
            a,
            "/api/runs/r1/follow-up",
            json!({"objective": "x".repeat(2001)})
        )
        .status,
        400
    );

    // Valid follow-up returns 202 with child run id and parks for plan approval.
    let res = post(
        a,
        "/api/runs/r1/follow-up",
        json!({"objective": "add polish in src/b.txt"}),
    );
    assert_eq!(res.status, 202, "{}", res.body);
    let child_id = res.json()["id"].as_str().unwrap().to_string();
    let child = wait_phase(a, &child_id, "awaiting_plan_approval");
    assert_eq!(child["parent_run"], "r1");
    assert_eq!(child["plan_review"]["pending"], true);

    // Parent now exposes followed_by and refuses duplicate follow-up and merge with 409.
    let parent = get(a, "/api/runs/r1").json();
    assert_eq!(parent["followed_by"], child_id);
    assert_eq!(parent["actions"]["follow_up"]["available"], false);
    assert_eq!(parent["actions"]["merge"]["available"], false);
    assert_eq!(
        post(
            a,
            "/api/runs/r1/follow-up",
            json!({"objective": "duplicate"})
        )
        .status,
        409
    );
    assert_eq!(post(a, "/api/runs/r1/merge", json!({})).status, 409);

    // Approve child plan, resume to completion, and merge full branch.
    assert_eq!(
        post(
            a,
            &format!("/api/runs/{child_id}/plan-decision"),
            json!({"decision": "approve", "revision": 1, "note": ""})
        )
        .status,
        200
    );
    assert_eq!(
        post(a, &format!("/api/runs/{child_id}/resume"), json!({})).status,
        202
    );
    let done = wait_phase(a, &child_id, "complete");
    assert_eq!(done["actions"]["merge"]["available"], true);
    let merged = post(a, &format!("/api/runs/{child_id}/merge"), json!({}));
    assert_eq!(merged.status, 200, "{}", merged.body);
    assert_eq!(
        fs::read_to_string(s.0.join("repo/src/a.txt")).unwrap(),
        "v1\n"
    );
    assert_eq!(
        fs::read_to_string(s.0.join("repo/src/b.txt")).unwrap(),
        "v2\n"
    );
}
