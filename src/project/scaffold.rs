//! `lmloop project new ID LABEL`: create `ROOT/ID/` from the templates built into this binary
//! and register it in `ROOT/registry.json` (restart `lmloop web` to pick it up).
//!   ROOT/ID/site           the project's Git repo; finished runs land on main
//!   ROOT/ID/worktrees/RUN  one worktree per run, removed when the run lands
//!   ROOT/ID/{cfg,pin,project,plans,prog}  manifest+runner, gate, sandbox policy, run notes
//! With `--from REPO`, site is a clone of that repo's committed branch: the original is never
//! written, and its remotes stay behind (the checkout guard refuses them).
//! Host tool paths come from `~/.config/lmloop/runner.conf` (KEY=VALUE, no secrets); every
//! digest is computed here. The worker argv names this binary exactly as invoked, so run it via
//! the `current` symlink and a release switch needs no manifest edit.

use crate::runner::launcher::{MAX_TOKENS, hash_dir_tree, hash_file};
use crate::state::{Error, Result};
use clap::{Args, ValueEnum};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const GATE: &str = include_str!("../../deploy/project/gate.sh");
const REPO_GATE: &str = include_str!("../../deploy/project/gate-repo.sh");
const OPENCODE_POLICY: &str = include_str!("../runner/opencode_policy.json");
const RUNNER_CONF: &str = ".config/lmloop/runner.conf";
const PI_ROOT: &str = ".local/lib/node_modules/@earendil-works/pi-coding-agent";
const PROMPT: &str = "Edit only app/ in /work/site. Build a dependency-free vanilla PWA with index.html, manifest.json and sw.js. No npm, build step or CDN. Cache local client assets for offline use, never API responses. Bump the cache version when assets change. Add focused node:test cases in app/test/*.test.mjs. Run the relevant check; the gate runs the full suite.";

const REPO_PROMPT: &str = "Work on the existing project in /work/site. Read AGENTS.md, CLAUDE.md or README.md first if present and follow the project's conventions. Make the smallest change that meets the goal and leave unrelated files alone. There is no network: do not add or install dependencies. Do not run bd or commit; that happens outside. Where the project has tests, add or update a focused one. Before each commit this check runs from the repository root: ";

/// Added to the prompt when runner.conf sets BROWSER.
const BROWSER_PROMPT: &str = " For browser checks, serve app/ on 127.0.0.1 with node:http and use Playwright: const { chromium } = require('/opt/browser'); chromium.launch({ executablePath: '/opt/browser/chrome/chrome-headless-shell', args: ['--no-sandbox'] }). Keep these scripts in /tmp.";

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Harness {
    Pi,
    Opencode,
}

#[derive(Args)]
pub struct NewArgs {
    /// Project id: [a-z0-9-], not starting with '-'
    pub id: String,
    /// Label shown in the browser (1-80 printable characters)
    pub label: String,
    /// Existing Git repo to work on: its committed branch is cloned, the original is left alone
    #[arg(long, value_name = "REPO", requires = "gate")]
    pub from: Option<PathBuf>,
    /// Shell command that must pass before each commit, run offline from the repo root
    #[arg(long, value_name = "CMD", requires = "from")]
    pub gate: Option<String>,
    /// Projects root holding registry.json [default: ~/lmloop]
    #[arg(long, value_name = "DIR")]
    pub root: Option<PathBuf>,
    /// Coding-agent harness this project runs
    #[arg(long, value_enum, default_value = "pi")]
    pub harness: Harness,
    /// Optional model context window in tokens (32768..=1048576)
    #[arg(long, value_name = "TOKENS")]
    pub context_window: Option<u64>,
}

fn usage(m: impl Into<String>) -> Error {
    Error::new("usage", m)
}

fn io(what: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::new("io", format!("{}: {e}", what.display()))
}

/// `KEY=VALUE` lines; `#` comments and blank lines skipped, one layer of quotes stripped.
/// ponytail: no shell expansion; runner.conf holds plain absolute paths.
fn read_conf(path: &Path) -> Result<HashMap<String, String>> {
    let text = fs::read_to_string(path).map_err(io(path))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            (
                k.trim().to_string(),
                v.trim().trim_matches(['"', '\'']).to_string(),
            )
        })
        .collect())
}

fn sha(p: &Path) -> Result<String> {
    hash_file(p).map_err(|e| Error::new("io", e))
}

fn write_new(path: &Path, body: &[u8], mode: u32) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(io(path))?;
    f.write_all(body).map_err(io(path))
}

fn pretty(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec_pretty(v).expect("json");
    b.push(b'\n');
    b
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Clone the committed branch of `src` into the empty private `site`, without its remotes.
fn clone(src: &str, site: &Path) -> Result<()> {
    // --no-local packs the objects; a plain local clone would hardlink them.
    git(
        site,
        &[
            "clone",
            "-q",
            "--no-local",
            "--single-branch",
            "--no-tags",
            "--",
            src,
            ".",
        ],
    )?;
    // `remote remove` leaves this symref dangling.
    git(
        site,
        &["update-ref", "--no-deref", "-d", "refs/remotes/origin/HEAD"],
    )?;
    git(site, &["remote", "remove", "origin"])?;
    let dot = site.join(".git");
    fs::set_permissions(&dot, Permissions::from_mode(0o700)).map_err(io(&dot))?;
    crate::git::Repo::open(site)?;
    // A commit would be refused later, after a worker has already been paid for.
    let index = Command::new("git")
        .arg("-C")
        .arg(site)
        .args(["ls-files", "-s"])
        .output()
        .map_err(io(site))?;
    if !index.status.success() {
        return Err(Error::new("io", "git ls-files failed"));
    }
    if index
        .stdout
        .split(|b| *b == b'\n')
        .any(|l| l.starts_with(b"160000 "))
    {
        return Err(usage(
            "repos with submodules are not supported; nothing was registered",
        ));
    }
    Ok(())
}

/// The gate must pass before any work, or every run would fail on it.
fn baseline(gate: &Path, site: &Path) -> Result<()> {
    let st = Command::new(gate)
        .current_dir(site)
        .status()
        .map_err(io(gate))?;
    st.success().then_some(()).ok_or_else(|| {
        usage("the --gate command fails on the repo as committed; nothing was registered")
    })
}

fn git(site: &Path, args: &[&str]) -> Result<()> {
    let st = Command::new("git")
        .arg("-C")
        .arg(site)
        .args(["-c", "user.name=lmloop", "-c", "user.email=lmloop@local"])
        .args(args)
        .status()
        .map_err(io(site))?;
    st.success()
        .then_some(())
        .ok_or_else(|| Error::new("io", format!("git {} failed", args[0])))
}

pub fn run(a: NewArgs) -> Result<u8> {
    let id_ok = !a.id.is_empty()
        && a.id.len() <= 64
        && !a.id.starts_with('-')
        && a.id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'));
    if !id_ok {
        return Err(usage("ID must be 1-64 of [a-z0-9-], not starting with '-'"));
    }
    if a.label.is_empty() || a.label.chars().count() > 80 || a.label.chars().any(char::is_control) {
        return Err(usage("LABEL must be 1-80 printable characters"));
    }
    if let Some(w) = a.context_window
        && !crate::protocol::CONTEXT_WINDOW_RANGE.contains(&w)
    {
        return Err(usage(format!(
            "--context-window must be {}-{}",
            crate::protocol::MIN_CONTEXT_WINDOW,
            crate::protocol::MAX_CONTEXT_WINDOW
        )));
    }
    let context_window = a.context_window.unwrap_or(crate::protocol::CONTEXT_WINDOW);
    let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| usage("HOME is not set"))?);
    let root = a.root.clone().unwrap_or_else(|| home.join("lmloop"));
    if !root.is_absolute() {
        return Err(usage("--root must be an absolute path"));
    }
    let bin = std::env::args_os()
        .next()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map_or_else(std::env::current_exe, Ok)
        .map_err(|e| Error::new("io", format!("cannot locate lmloop: {e}")))?;

    // Everything that can refuse runs before anything is created.
    let dst = root.join(&a.id);
    if fs::symlink_metadata(&dst).is_ok() {
        return Err(usage(format!("{} already exists", dst.display())));
    }
    let reg_path = root.join("registry.json");
    let mut reg = match fs::read(&reg_path) {
        Ok(b) => serde_json::from_slice::<Value>(&b)
            .map_err(|e| usage(format!("{}: {e}", reg_path.display())))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            json!({ "registry_version": 1, "projects": [] })
        }
        Err(e) => return Err(io(&reg_path)(e)),
    };
    let projects = reg["projects"]
        .as_array_mut()
        .ok_or_else(|| usage(format!("{}: projects must be an array", reg_path.display())))?;
    if projects.iter().any(|p| p["id"] == a.id.as_str()) {
        return Err(usage(format!(
            "{} is already registered in {}",
            a.id,
            reg_path.display()
        )));
    }

    if a.gate
        .as_ref()
        .is_some_and(|g| g.trim().is_empty() || g.len() > 1000 || g.chars().any(char::is_control))
    {
        return Err(usage("--gate must be one line of 1-1000 characters"));
    }
    let source = match &a.from {
        None => None,
        Some(p) => {
            let p = fs::canonicalize(p).map_err(io(p))?;
            if !p.join(".git").exists() {
                return Err(usage(format!("{} is not a Git repo root", p.display())));
            }
            git(&p, &["cat-file", "-e", "HEAD"])?;
            Some(
                p.into_os_string()
                    .into_string()
                    .map_err(|_| usage("--from path is not UTF-8"))?,
            )
        }
    };

    let conf = read_conf(&home.join(RUNNER_CONF))?;
    let get = |k: &str| {
        conf.get(k)
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or_else(|| usage(format!("runner.conf lacks {k}")))
    };
    // The launcher demands canonical tool paths.
    let canon = |p: PathBuf| fs::canonicalize(&p).map_err(io(&p));
    let node = canon(get("NODE")?.into())?;
    let vault_env = canon(get("VAULT_ENV")?.into())?;
    let (upstream, model, vault_profile) = (get("UPSTREAM")?, get("MODEL")?, get("VAULT_PROFILE")?);
    let mut runner = json!({
        "node": node, "upstream": upstream, "model": model,
        "vault_env": vault_env, "vault_profile": vault_profile,
        "sha256": { "node": sha(&node)?, "vault_env": sha(&vault_env)? },
    });
    let mut prompt = match &a.gate {
        Some(g) => format!("{REPO_PROMPT}{g}"),
        None => PROMPT.to_string(),
    };
    if let Some(b) = conf.get("BROWSER").filter(|v| !v.is_empty()) {
        let b = canon(b.into())?;
        runner["sha256"]["browser"] = json!(hash_dir_tree(&b).map_err(|e| Error::new("io", e))?);
        runner["browser"] = json!(b);
        if source.is_none() {
            prompt.push_str(BROWSER_PROMPT);
        }
    }
    let (harness_file, harness_body) = match a.harness {
        Harness::Pi => {
            let pi = canon(
                conf.get("PI_ROOT")
                    .map_or_else(|| home.join(PI_ROOT), PathBuf::from),
            )?;
            let (bundle, pkg) = (pi.join("dist/bundle"), pi.join("package.json"));
            let models = pretty(&json!({ "providers": { "9router": {
                "baseUrl": "http://127.0.0.1:18080/v1", "api": "openai-completions",
                "apiKey": "synthetic", "models": [{ "id": model, "input": ["text"],
                    "contextWindow": context_window,
                    "maxTokens": MAX_TOKENS }],
            }}}));
            runner["harness"] = json!("pi");
            runner["pi_bundle"] = json!(bundle);
            runner["pi_package_json"] = json!(pkg);
            let pins = &mut runner["sha256"];
            pins["pi_bundle"] = json!(hash_dir_tree(&bundle).map_err(|e| Error::new("io", e))?);
            pins["pi_package_json"] = json!(sha(&pkg)?);
            pins["pi_models"] = json!(format!("{:x}", Sha256::digest(&models)));
            ("pi-models.json", models)
        }
        Harness::Opencode => {
            let oc = canon(get("OPENCODE")?.into())?;
            runner["harness"] = json!("opencode");
            runner["sha256"]["opencode"] = json!(sha(&oc)?);
            runner["sha256"]["opencode_config"] =
                json!(format!("{:x}", Sha256::digest(OPENCODE_POLICY)));
            runner["opencode"] = json!(oc);
            ("opencode.jsonc", OPENCODE_POLICY.as_bytes().to_vec())
        }
    };

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)
        .map_err(io(&root))?;
    fs::set_permissions(&root, Permissions::from_mode(0o700)).map_err(io(&root))?;
    let root = fs::canonicalize(&root).map_err(io(&root))?;
    let dst = root.join(&a.id);
    DirBuilder::new()
        .mode(0o700)
        .create(&dst)
        .map_err(io(&dst))?;
    for d in [
        "cfg",
        "pin",
        "plans",
        "prog",
        "project",
        "worktrees",
        "site",
    ] {
        DirBuilder::new()
            .mode(0o700)
            .create(dst.join(d))
            .map_err(io(&dst.join(d)))?;
    }
    let (site, wt) = (dst.join("site"), dst.join("worktrees"));
    let proj = dst.join("project");
    write_new(&proj.join(harness_file), &harness_body, 0o600)?;
    write_new(
        &proj.join("approved_base"),
        format!("{}\n", site.display()).as_bytes(),
        0o600,
    )?;
    write_new(
        &proj.join("approved_wt_root"),
        format!("{}\n", wt.display()).as_bytes(),
        0o600,
    )?;
    let gate = dst.join("pin/gate.sh");
    let node_s = node
        .to_str()
        .ok_or_else(|| usage("NODE path is not UTF-8"))?;
    let gate_body = match (&source, &a.gate) {
        (Some(src), Some(cmd)) => REPO_GATE
            .replace("@NODE@", &sh_quote(node_s))
            .replace("@SOURCE@", &sh_quote(src))
            .replace("@CMD@", &sh_quote(cmd)),
        _ => GATE.replace("@NODE@", node_s),
    };
    write_new(&gate, gate_body.as_bytes(), 0o500)?;
    fs::set_permissions(dst.join("pin"), Permissions::from_mode(0o500)).map_err(io(&gate))?;
    if let Some(src) = &source {
        if let Err(e) = clone(src, &site).and_then(|()| baseline(&gate, &site)) {
            // Only this call's own new directory; pin/ is read-only until reopened.
            let _ = fs::set_permissions(dst.join("pin"), Permissions::from_mode(0o700));
            fs::remove_dir_all(&dst).map_err(io(&dst))?;
            return Err(e);
        }
    } else {
        let app = site.join("app");
        DirBuilder::new()
            .mode(0o700)
            .create(&app)
            .map_err(io(&app))?;
        write_new(
            &site.join("README.md"),
            format!("# {}\n\nThe app lives in app/. Built by lmloop.\n", a.label).as_bytes(),
            0o600,
        )?;
        write_new(
            &site.join("app/README.md"),
            b"Empty. Build the app here.\n",
            0o600,
        )?;
        git(&site, &["init", "-q", "-b", "main"])?;
        let dot = site.join(".git");
        fs::set_permissions(&dot, Permissions::from_mode(0o700)).map_err(io(&dot))?;
        git(&site, &["add", "-A"])?;
        git(&site, &["commit", "-qm", "Empty baseline"])?;
    }

    let cfg = dst.join("cfg");
    write_new(&cfg.join("runner.json"), &pretty(&runner), 0o600)?;
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    let mut manifest = json!({
        "manifest_version": 1,
        "repo": site,
        "objective": "Set from the browser at launch.",
        "worktree": { "root": wt, "branch_prefix": "lmloop" },
        "worker": {
            "argv": [bin, "runner", "launch", "--config", cfg.join("runner.json"),
                     "--project-dir", proj, "--progress-file", "{progress_file}",
                     "--plan-file", "{plan_file}", "--findings-file", "{findings_file}"],
            // No total limit: long sessions are normal, and the watchdog ends silent ones.
            "watchdog": { "progress_file": format!("{}/{{run_id}}", s(dst.join("prog"))),
                          "startup_secs": 300, "idle_secs": 600 },
        },
        "gate": { "argv": [gate], "timeout_secs": if source.is_some() { 600 } else { 180 } },
        "plan": { "dir": dst.join("plans") },
        "loop": { "max_sessions": 24, "batch_related": true, "prompt": prompt, "scopes": [if source.is_some() { "." } else { "app" }] },
    });
    if let Some(w) = a.context_window {
        manifest["loop"]["context_window"] = json!(w);
    }
    let manifest_path = cfg.join("manifest.json");
    write_new(&manifest_path, &pretty(&manifest), 0o600)?;

    let mut entry = json!({ "id": a.id, "label": a.label, "manifest": manifest_path });
    if let Some(src) = &source {
        entry["source"] = json!(src);
    }
    reg["projects"].as_array_mut().expect("checked").push(entry);
    let tmp = root.join(".registry.json.tmp");
    let _ = fs::remove_file(&tmp);
    write_new(&tmp, &pretty(&reg), 0o600)?;
    fs::rename(&tmp, &reg_path).map_err(io(&reg_path))?;
    println!(
        "created {}; registered in {}",
        dst.display(),
        reg_path.display()
    );
    if let Some(src) = &source {
        println!(
            "each run stays on its own branch in the clone; to merge one: git -C {} pull --no-rebase {} lmloop/RUN_ID",
            sh_quote(src),
            site.display()
        );
    }
    Ok(0)
}
