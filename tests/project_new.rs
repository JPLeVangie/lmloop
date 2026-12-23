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

#[test]
fn scaffolds_pi_and_opencode_projects_the_launcher_accepts() {
    let home = scratch_dir("project", "new");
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
