//! Web adapter: the real `lmloop web` binary on an ephemeral loopback port, a raw
//! TCP client, and disposable fixture runs. No browser, no model, no network.

#[path = "../common/mod.rs"]
mod common;

mod api;
mod launch;
mod one_shot;

use common::{git_in, init_git, scratch_dir};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let dir = scratch_dir("web", name);
        fs::create_dir_all(dir.join("repo")).unwrap();
        fs::create_dir_all(dir.join("state")).unwrap();
        let s = Self(dir);
        init_git(&s.0.join("repo"));
        fs::write(s.0.join("repo/README"), "base\n").unwrap();
        s.git(&["add", "-A"]);
        s.git(&["commit", "-q", "-m", "base"]);
        s
    }

    pub(crate) fn git(&self, args: &[&str]) -> String {
        git_in(&self.0.join("repo"), args)
    }

    pub(crate) fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    /// Two tasks; the first drops PAUSE, so the run ends `paused` after task one.
    /// `second` is the second task's worker prompt.
    pub(crate) fn start_paused(&self, id: &str, second: &str) {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let pause = self.state().join(format!("v1/runs/{id}/PAUSE"));
        let manifest = json!({
            "manifest_version": 1,
            "repo": self.0.join("repo"),
            "worker": { "argv": [fx.join("fake-opencode")], "timeout_secs": 30 },
            "gate": { "argv": [fx.join("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [
                { "id": "t1", "prompt": format!("ctl|src/one.txt|{}", pause.display()), "scopes": ["src/one.txt"] },
                { "id": "t2", "prompt": second, "scopes": ["docs/two.txt"] },
            ],
        });
        let path = self.0.join(format!("manifest-{id}.json"));
        fs::write(&path, manifest.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_lmloop"))
            .arg("--state-root")
            .arg(self.state())
            .args(["fixture-run", id, "--manifest"])
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(12), "{out:?}");
    }

    pub(crate) fn serve(&self) -> Server {
        self.serve_args(&[])
    }

    pub(crate) fn auth_file(&self) -> PathBuf {
        let file = self.0.join("auth");
        use std::os::unix::fs::PermissionsExt;
        fs::write(&file, "test-user:correct-horse-battery\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        file
    }

    pub(crate) fn serve_auth(&self) -> Server {
        let file = self.auth_file();
        self.serve_args(&[
            "--auth-file",
            file.to_str().unwrap(),
            "--public-origin",
            "https://loop.example",
        ])
    }

    pub(crate) fn serve_args(&self, extra: &[&str]) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lmloop"))
            .arg("--state-root")
            .arg(self.state())
            .args(["web", "--port", "0"])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env(
                "PATH",
                format!(
                    "{}/bin:{}",
                    self.0.display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line
            .trim()
            .strip_prefix("listening on http://")
            .and_then(|a| a.strip_suffix('/'))
            .unwrap_or_else(|| panic!("no address in {line:?}"))
            .to_string();
        Server { child, addr }
    }

    /// A private one-task template (fake worker/gate, scope `src/one.txt`) and a private registry
    /// naming it as project `demo`; returns (registry, template) paths. `mode` is the task prompt.
    pub(crate) fn registry(&self, mode: &str) -> (PathBuf, PathBuf) {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let bin = self.0.join("bin");
        fs::create_dir_all(&bin).unwrap();
        // The launcher name the fixture runner refuses; a pilot template may use it.
        fs::copy(fx.join("fake-opencode"), bin.join("opencode")).unwrap();
        let template = self.0.join("template.json");
        self.private(
            &template,
            &json!({
                "manifest_version": 1,
                "repo": self.0.join("repo"),
                "worker": { "argv": [bin.join("opencode")], "timeout_secs": 30 },
                "gate": { "argv": [fx.join("gate-no-fail")], "timeout_secs": 30 },
                "tasks": [{ "id": "t1", "prompt": mode, "scopes": ["src/one.txt"] }],
            }),
        );
        let registry = self.0.join("registry.json");
        self.private(
            &registry,
            &json!({
                "registry_version": 1,
                "projects": [{ "id": "demo", "label": "Demo project", "manifest": template }],
            }),
        );
        (registry, template)
    }

    pub(crate) fn private(&self, path: &Path, v: &Value) {
        self.private_bytes(path, v.to_string().as_bytes());
    }

    pub(crate) fn private_bytes(&self, path: &Path, body: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// Launching needs authentication, even on loopback.
    pub(crate) fn serve_launch(&self, registry: &Path) -> Server {
        let auth = self.auth_file();
        self.serve_args(&[
            "--auth-file",
            auth.to_str().unwrap(),
            "--launch-registry",
            registry.to_str().unwrap(),
        ])
    }

    /// Rewrite the template through `f` (private, as the registry requires).
    pub(crate) fn edit_template(&self, template: &Path, f: impl FnOnce(&mut Value)) {
        let mut v: Value = serde_json::from_slice(&fs::read(template).unwrap()).unwrap();
        f(&mut v);
        self.private(template, &v);
    }

    /// Opt project `demo` into the one-shot policy (the registry is reread per request).
    pub(crate) fn one_shot(&self, registry: &Path) {
        let mut v: Value = serde_json::from_slice(&fs::read(registry).unwrap()).unwrap();
        v["projects"][0]["one_shot"] = json!(true);
        self.private(registry, &v);
    }

    pub(crate) fn run_count(&self) -> usize {
        fs::read_dir(self.state().join("v1/runs")).map_or(0, |d| d.count())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct Server {
    pub(crate) child: Child,
    pub(crate) addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) struct Reply {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: String,
}

impl Reply {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
    pub(crate) fn kind(&self) -> String {
        self.json()["error"]["kind"].as_str().unwrap_or("").into()
    }
}

/// One HTTP/1.1 exchange with exactly the headers given.
pub(crate) fn raw(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Reply {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    req += &format!("Content-Length: {}\r\n\r\n", body.len());
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("no status in {text:?}"));
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_string(),
    }
}

/// The credentials `Scratch::auth_file` writes; a server started without `--auth-file` ignores them.
pub(crate) const BASIC: &str = "Basic dGVzdC11c2VyOmNvcnJlY3QtaG9yc2UtYmF0dGVyeQ==";

pub(crate) fn get(addr: &str, path: &str) -> Reply {
    raw(
        addr,
        "GET",
        path,
        &[("Host", addr), ("Authorization", BASIC)],
        b"",
    )
}

pub(crate) fn post(addr: &str, path: &str, body: Value) -> Reply {
    let origin = format!("http://{addr}");
    raw(
        addr,
        "POST",
        path,
        &[
            ("Host", addr),
            ("Origin", &origin),
            ("Authorization", BASIC),
            ("Content-Type", "application/json"),
        ],
        body.to_string().as_bytes(),
    )
}

pub(crate) fn demo(a: &str) -> Value {
    get(a, "/api/launch-options").json()["projects"][0].clone()
}

pub(crate) fn wait_phase(a: &str, id: &str, phase: &str) -> Value {
    let t = Instant::now();
    let settled = matches!(
        phase,
        "complete" | "failed" | "stopped" | "paused" | "awaiting_plan_approval"
    );
    loop {
        let v = get(a, &format!("/api/runs/{id}")).json();
        if v["phase"] == phase && (!settled || v["lease"]["state"] != "held") {
            return v;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "{id} never reached {phase}: {v}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
