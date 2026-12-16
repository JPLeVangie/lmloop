//! Serial fixture runner, black box: the real `lmloop` binary, the fixture
//! worker and gate, and disposable real Git repositories.

#[path = "../common/mod.rs"]
mod common;

mod controls;
mod guard_and_manifest;
mod journal;
mod objective;
mod pilot;
mod resume;
mod watchdog;
mod worktree;

use common::{git_in, init_git, lmloop_cmd, scratch_dir};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let dir = scratch_dir("serial", name);
        fs::create_dir_all(dir.join("repo")).unwrap();
        fs::create_dir_all(dir.join("state")).unwrap();
        let s = Self(dir);
        init_git(&s.repo());
        fs::write(s.repo().join("README"), "base\n").unwrap();
        s.git(&["add", "-A"]);
        s.git(&["commit", "-q", "-m", "base"]);
        s
    }
    pub(crate) fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }
    pub(crate) fn git(&self, args: &[&str]) -> String {
        git_in(&self.repo(), args)
    }
    pub(crate) fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }
    pub(crate) fn commits(&self) -> usize {
        self.git(&["rev-list", "--count", "HEAD"]).parse().unwrap()
    }
    /// A manifest over `(task id, "MODE|path|content")` pairs; scopes are the path's top directory.
    pub(crate) fn manifest(&self, tasks: &[(&str, &str)], worker_timeout: u64) -> PathBuf {
        self.manifest_gate(tasks, worker_timeout, "gate-no-fail")
    }
    pub(crate) fn manifest_gate(
        &self,
        tasks: &[(&str, &str)],
        worker_timeout: u64,
        gate: &str,
    ) -> PathBuf {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let tasks: Vec<Value> = tasks
            .iter()
            .map(|(id, prompt)| {
                let path = prompt.split('|').nth(1).unwrap();
                json!({ "id": id, "prompt": prompt, "scopes": [path] })
            })
            .collect();
        let m = json!({
            "manifest_version": 1,
            "repo": self.repo(),
            "worker": { "argv": [fixtures.join("fake-opencode")], "timeout_secs": worker_timeout },
            "gate": { "argv": [fixtures.join(gate)], "timeout_secs": 30 },
            "tasks": tasks,
        });
        let p = self.0.join("manifest.json");
        fs::write(&p, m.to_string()).unwrap();
        p
    }
    pub(crate) fn lmloop(&self, args: &[&str], crash: Option<&str>) -> Output {
        let mut c = lmloop_cmd(&self.0, &self.0.join("state"));
        c.args(args);
        if let Some(at) = crash {
            c.env("LMLOOP_FIXTURE_CRASH", at);
        }
        c.output().unwrap()
    }
    pub(crate) fn run(&self, id: &str, manifest: &Path, crash: Option<&str>) -> Output {
        self.lmloop(
            &["fixture-run", id, "--manifest", manifest.to_str().unwrap()],
            crash,
        )
    }
    pub(crate) fn run_dir(&self, id: &str) -> PathBuf {
        self.0.join(format!("state/v1/runs/{id}"))
    }
    /// Start `fixture-run` without waiting; the child holds the run lease until it ends.
    pub(crate) fn spawn_run(&self, id: &str, manifest: &Path) -> Child {
        lmloop_cmd(&self.0, &self.0.join("state"))
            .args(["fixture-run", id, "--manifest", manifest.to_str().unwrap()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
    pub(crate) fn spawn_pilot(&self, id: &str, manifest: &Path) -> Child {
        lmloop_cmd(&self.0, &self.0.join("state"))
            .args(["pilot-run", id, "--manifest", manifest.to_str().unwrap()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
    /// Operator control file, e.g. `STOP`, dropped into the run directory.
    pub(crate) fn control(&self, id: &str, name: &str) {
        fs::write(self.run_dir(id).join(name), "").unwrap();
    }
    pub(crate) fn status(&self, id: &str) -> Value {
        let out = self.lmloop(&["status", id, "--json"], None);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    pub(crate) fn events(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.0.join(format!("state/v1/runs/{id}/events.jsonl")))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

pub(crate) fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(crate) fn pid_of(file: &Path) -> String {
    wait_until("a pid file", || {
        fs::read_to_string(file).is_ok_and(|t| t.ends_with('\n'))
    });
    fs::read_to_string(file).unwrap().trim().to_string()
}

/// Gone, or a zombie nobody has reaped yet.
pub(crate) fn dead(pid: &str) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| {
        s.rsplit(") ").next().is_some_and(|r| r.starts_with('Z'))
    })
}

pub(crate) fn kinds(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["kind"].as_str().unwrap()).collect()
}

pub(crate) fn ctl_prompt(s: &Scratch, mode: &str, path: &str, name: &str) -> String {
    format!("{mode}|{path}|{}", s.run_dir("r1").join(name).display())
}

pub(crate) fn log_path(s: &Scratch) -> PathBuf {
    s.run_dir("r1").join("events.jsonl")
}

/// A pilot manifest: fixture worker installed as `<scratch>/bin/opencode` (the launcher
/// name the fixture runner refuses); `pilot_tasks` supports one to three tasks.
pub(crate) fn pilot_manifest(s: &Scratch, prompt: &str, scope: &str, gate: &str) -> PathBuf {
    let p = pilot_tasks(s, &[("t1", prompt)], gate);
    let mut v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
    v["tasks"][0]["scopes"] = json!([scope]);
    fs::write(&p, v.to_string()).unwrap();
    p
}

/// As `pilot_manifest` for several tasks, each scoped to its own path.
pub(crate) fn pilot_tasks(s: &Scratch, tasks: &[(&str, &str)], gate: &str) -> PathBuf {
    let p = s.manifest_gate(tasks, 30, gate);
    let bin = s.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let worker = bin.join("opencode");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-opencode"),
        &worker,
    )
    .unwrap();
    let mut v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
    v["worker"]["argv"] = json!([worker]);
    fs::write(&p, v.to_string()).unwrap();
    p
}

pub(crate) fn pilot(s: &Scratch, id: &str, m: &Path) -> Output {
    s.lmloop(&["pilot-run", id, "--manifest", m.to_str().unwrap()], None)
}

pub(crate) fn chmod(m: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(m, fs::Permissions::from_mode(mode)).unwrap();
}

pub(crate) fn private(m: &Path) {
    chmod(m, 0o600);
}

pub(crate) fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}
