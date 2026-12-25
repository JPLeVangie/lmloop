//! `lmloop project new`: scaffolds both harnesses into configs the launcher accepts, and refuses
//! bad input and duplicates before writing anything.

mod common;

use common::{mkdir_private, scratch_dir, write_private};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_lmloop");

fn tool(p: &Path) {
    fs::copy("/bin/true", p).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .env("HOME", home)
        .args(args)
        .output()
        .unwrap()
}

/// Stub host tools and the runner.conf that names them.
fn configure(home: &Path) {
    let bin = home.join("bin");
    mkdir_private(&bin.join("pi/dist/bundle"));
    mkdir_private(&home.join(".config/lmloop"));
    for t in ["node", "vault-env", "opencode"] {
        tool(&bin.join(t));
    }
    write_private(&bin.join("pi/dist/bundle/cli.js"), "//pi\n");
    write_private(&bin.join("pi/package.json"), "{}\n");
    let b = bin.display();
    write_private(
        &home.join(".config/lmloop/runner.conf"),
        &format!(
            "# test\nNODE={b}/node\nVAULT_ENV=\"{b}/vault-env\"\nOPENCODE={b}/opencode\n\
             PI_ROOT={b}/pi\nUPSTREAM=https://9router.example/v1/chat/completions\n\
             MODEL=agent-local\nVAULT_PROFILE=apps\n"
        ),
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn registers_an_existing_repo_without_touching_it() {
    let home = scratch_dir("project", "from");
    configure(&home);
    let src = home.join("it's mine");
    mkdir_private(&src.join("lib"));
    git(&src, &["init", "-q", "-b", "trunk"]);
    write_private(&src.join("lib/a.txt"), "ok\n");
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-qm", "one"]);
    git(
        &src,
        &["remote", "add", "origin", "https://example.invalid/x.git"],
    );
    write_private(&src.join("dirty.txt"), "unfinished\n");
    let before = (
        git(&src, &["status", "--porcelain"]),
        git(&src, &["rev-parse", "HEAD"]),
    );
    let root = home.join("projects");
    let new = |id: &str, gate: &str| {
        let (r, s) = (root.to_str().unwrap(), src.to_str().unwrap());
        run(
            &home,
            &[
                "project", "new", id, "Mine", "--root", r, "--from", s, "--gate", gate,
            ],
        )
    };

    // A gate that fails on the committed code registers nothing and leaves nothing behind.
    assert_eq!(new("bad", "false").status.code(), Some(2));
    assert!(!root.join("bad").exists() && !root.join("registry.json").exists());

    // Submodules cannot be committed later, so they are refused now.
    let link = format!("160000,{},sub", before.1.trim());
    git(&src, &["update-index", "--add", "--cacheinfo", &link]);
    git(&src, &["commit", "-qm", "submodule"]);
    let out = new("bad", "true");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("submodules"));
    assert!(!root.join("bad").exists());
    git(&src, &["reset", "-q", "--hard", "HEAD~1"]);

    // The gate sees committed files only, and what it writes stays out of the checkout.
    let out = new(
        "mine",
        "grep -q 'ok' lib/a.txt && test ! -e dirty.txt && echo x > cache",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let d = root.join("mine");
    let site = d.join("site");
    assert_eq!(git(&site, &["status", "--porcelain"]), "");
    assert_eq!(git(&site, &["rev-parse", "HEAD"]), before.1);
    assert_eq!(git(&site, &["symbolic-ref", "--short", "HEAD"]), "trunk\n");
    let after = (
        git(&src, &["status", "--porcelain"]),
        git(&src, &["rev-parse", "HEAD"]),
    );
    assert_eq!(after, before, "the original repo changed");
    let json =
        |p: &Path| -> serde_json::Value { serde_json::from_slice(&fs::read(p).unwrap()).unwrap() };
    assert_eq!(json(&d.join("cfg/manifest.json"))["loop"]["scopes"][0], ".");
    let source = &json(&root.join("registry.json"))["projects"][0]["source"];
    assert_eq!(source.as_str(), src.to_str());

    // The launcher's checkout guard accepts a run worktree of the clone.
    let wt = d.join("worktrees/r1");
    git(
        &site,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lmloop/r1",
            wt.to_str().unwrap(),
        ],
    );
    fs::set_permissions(&wt, fs::Permissions::from_mode(0o700)).unwrap();
    let prog = home.join("prog");
    write_private(&prog, "");
    let out = Command::new(BIN)
        .current_dir(&wt)
        .args(["runner", "launch", "--config"])
        .arg(d.join("cfg/runner.json"))
        .arg("--project-dir")
        .arg(d.join("project"))
        .arg("--progress-file")
        .arg(&prog)
        .arg("noop")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && !err.contains("guard rejected"),
        "{err}"
    );

    git(
        &site,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );

    // A launch first catches the clone up with new commits in the original.
    let state = home.join("state");
    mkdir_private(&state);
    let reg = lmloop::project::Registry::load(&root.join("registry.json")).unwrap();
    let launch = || {
        let o = reg.options(&state)["projects"][0].clone();
        assert_eq!(o["eligible"], true, "{o}");
        let rev = o["revision"].as_str().unwrap().to_string();
        reg.prepare(&state, "mine", "go", &rev).map(|_| ())
    };
    let commit = |at: &Path, name: &str| {
        write_private(&at.join(name), "x\n");
        git(at, &["add", name]);
        git(at, &["commit", "-qm", name]);
    };
    commit(&src, "two");
    launch().unwrap();
    assert_eq!(
        git(&site, &["rev-parse", "HEAD"]),
        git(&src, &["rev-parse", "HEAD"])
    );
    // Work merged in the clone but not pulled back yet is fine; commits on both sides are refused, not merged.
    commit(&site, "run");
    launch().unwrap();
    commit(&src, "three");
    let ahead = git(&site, &["rev-parse", "HEAD"]);
    let e = launch().unwrap_err();
    assert_eq!(e.kind, "ineligible");
    assert!(e.message.contains("pull --no-rebase"), "{}", e.message);
    assert_eq!(git(&site, &["rev-parse", "HEAD"]), ahead);
    // The printed command resolves it.
    git(&src, &["pull", "-q", "--no-rebase", site.to_str().unwrap()]);
    launch().unwrap();

    fs::set_permissions(d.join("pin"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn scaffolds_pi_and_opencode_projects_the_launcher_accepts() {
    let home = scratch_dir("project", "new");
    configure(&home);
    let root = home.join("projects");
    let r = root.to_str().unwrap();

    for (id, extra) in [("demo", None), ("legacy", Some("opencode"))] {
        let mut args = vec!["project", "new", id, "Demo app", "--root", r];
        if let Some(h) = extra {
            args.extend(["--harness", h]);
        }
        let out = run(&home, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let d = root.join(id);
        let runner: serde_json::Value =
            serde_json::from_slice(&fs::read(d.join("cfg/runner.json")).unwrap()).unwrap();
        assert_eq!(
            runner["harness"],
            extra.unwrap_or("pi"),
            "project new must default to pi"
        );
        if extra.is_none() {
            // A new Pi profile advertises the shared 96k slot on the model entry.
            let models: serde_json::Value =
                serde_json::from_slice(&fs::read(d.join("project/pi-models.json")).unwrap())
                    .unwrap();
            let m = &models["providers"]["9router"]["models"][0];
            assert_eq!(m["contextWindow"], 98_304);
            assert_eq!(m["maxTokens"], 16_384);
        }
        // Every pin, the harness config and the approved paths validate; only the checkout guard
        // (cwd is not a run worktree) stops the launch.
        let prog = home.join(format!("prog-{id}"));
        write_private(&prog, "");
        let out = Command::new(BIN)
            .current_dir(&home)
            .args(["runner", "launch", "--config"])
            .arg(d.join("cfg/runner.json"))
            .arg("--project-dir")
            .arg(d.join("project"))
            .arg("--progress-file")
            .arg(&prog)
            .arg("noop")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("checkout guard rejected"), "{id}: {err}");
        assert_eq!(
            fs::metadata(d.join("pin/gate.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o500
        );
    }
    let reg = fs::read_to_string(root.join("registry.json")).unwrap();
    assert!(
        reg.contains("\"demo\"") && reg.contains("\"legacy\""),
        "{reg}"
    );
    // The gate accepts URL-looking source (parser placeholders, server addresses), and the loop
    // prompt carries no mandatory full-suite/syntax commands — the gate runs those itself.
    write_private(
        &root.join("demo/site/app/urls.js"),
        "const API = \"http://127.0.0.1:18080/v1\";\nconst P = \"https://example.invalid/p/{id}\";\n",
    );
    let out = Command::new(root.join("demo/pin/gate.sh"))
        .current_dir(root.join("demo/site"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("demo/cfg/manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["loop"]["batch_related"], true);
    assert!(manifest["loop"].get("context_window").is_none());
    // Long sessions are normal: only silence ends one, never total time.
    assert!(manifest["worker"].get("timeout_secs").is_none());
    assert_eq!(manifest["worker"]["watchdog"]["idle_secs"], 600);
    let prompt = manifest["loop"]["prompt"].as_str().unwrap();
    for banned in ["node --check", "node --test ", "review.json", "500 lines"] {
        assert!(
            !prompt.contains(banned),
            "prompt mandates {banned}: {prompt}"
        );
    }

    // Explicit --context-window sets loop.context_window (both harnesses) and Pi model metadata.
    for (id, harness, window) in [
        ("big-pi", None, 1_048_576u64),
        ("small-oc", Some("opencode"), 65_536u64),
    ] {
        let ws = window.to_string();
        let mut args = vec![
            "project",
            "new",
            id,
            "Ctx app",
            "--root",
            r,
            "--context-window",
            &ws,
        ];
        if let Some(h) = harness {
            args.extend(["--harness", h]);
        }
        let out = run(&home, &args);
        assert!(
            out.status.success(),
            "{id}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let d = root.join(id);
        let m: serde_json::Value =
            serde_json::from_slice(&fs::read(d.join("cfg/manifest.json")).unwrap()).unwrap();
        assert_eq!(m["loop"]["batch_related"], true);
        assert_eq!(m["loop"]["context_window"], window);
        if harness.is_none() {
            let models: serde_json::Value =
                serde_json::from_slice(&fs::read(d.join("project/pi-models.json")).unwrap())
                    .unwrap();
            assert_eq!(
                models["providers"]["9router"]["models"][0]["contextWindow"],
                window
            );
            assert_eq!(
                models["providers"]["9router"]["models"][0]["maxTokens"],
                16_384
            );
        }
        let prog = home.join(format!("prog-{id}"));
        write_private(&prog, "");
        let out = Command::new(BIN)
            .current_dir(&home)
            .args(["runner", "launch", "--config"])
            .arg(d.join("cfg/runner.json"))
            .arg("--project-dir")
            .arg(d.join("project"))
            .arg("--progress-file")
            .arg(&prog)
            .args(["--context-window", &ws, "noop"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("checkout guard rejected"), "{id}: {err}");
    }
    let reg = fs::read_to_string(root.join("registry.json")).unwrap();

    for args in [
        vec!["project", "new", "demo", "Again", "--root", r],
        vec!["project", "new", "Bad_ID", "x", "--root", r],
        vec!["project", "new", "ok", "a\tb", "--root", r],
        vec![
            "project",
            "new",
            "low",
            "Low",
            "--root",
            r,
            "--context-window",
            "32767",
        ],
        vec![
            "project",
            "new",
            "high",
            "High",
            "--root",
            r,
            "--context-window",
            "1048577",
        ],
    ] {
        let out = run(&home, &args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
    assert!(
        !root.join("ok").exists()
            && !root.join("Bad_ID").exists()
            && !root.join("low").exists()
            && !root.join("high").exists()
    );
    assert_eq!(fs::read_to_string(root.join("registry.json")).unwrap(), reg);
    for id in ["demo", "legacy", "big-pi", "small-oc"] {
        fs::set_permissions(root.join(id).join("pin"), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::remove_dir_all(&home).unwrap();
}

/// The launcher refuses a `.git` others can read, so an ordinary shell umask must not leak into it.
#[test]
fn a_blank_project_is_private_under_a_loose_umask() {
    let home = scratch_dir("project", "umask");
    configure(&home);
    let root = home.join("projects");
    let out = Command::new("sh")
        .env("HOME", &home)
        .args(["-c", "umask 002; exec \"$@\"", "sh", BIN])
        .args(["project", "new", "blank", "Blank", "--root"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let mode = fs::metadata(root.join("blank/site/.git")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o077, 0);
}
