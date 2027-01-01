//! Real-bwrap sandbox integration tests for `lmloop runner launch`.

use lmloop::protocol::{observed_session_ids, parse};
use lmloop::runner::launcher::{hash_dir_tree, hash_file, sandbox_pi_models};
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_lmloop");
const VAULT_SECRET: &str = "test-vault-secret-999";
const OPENCODE_POLICY: &str = include_str!("../src/runner/opencode_policy.json");

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("{prefix}.{}.{nanos}.{seq}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&p).unwrap();
        Self(fs::canonicalize(&p).unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn find_node() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join("node");
        if cand.is_file() {
            return fs::canonicalize(&cand).ok();
        }
    }
    None
}

fn mkdir_700(path: &Path) {
    DirBuilder::new().mode(0o700).create(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_mode(path: &Path, content: &[u8], mode: u32) {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .unwrap()
        .write_all(content)
        .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn init_git_repo(dir: &Path) {
    mkdir_700(dir);
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    write_mode(&dir.join("hello.txt"), b"hello from repo\n", 0o600);
    run_git(&["add", "hello.txt"]);
    run_git(&["commit", "-q", "-m", "initial"]);
    // Ensure .git tree is private 0700/0600 regardless of caller umask.
    let status = Command::new("chmod")
        .args(["-R", "go-rwx"])
        .arg(dir.join(".git"))
        .status()
        .unwrap();
    assert!(status.success());
}

#[derive(Clone)]
struct CapturedRequest {
    auth: Option<String>,
    body: Value,
}

type HandlerFn = Arc<dyn Fn(usize, &Value) -> Vec<u8> + Send + Sync>;

/// Ignore port probes, but never count a malformed POST as a model turn.
fn read_request(stream: &mut std::net::TcpStream) -> Result<Option<CapturedRequest>, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let mut buf = [0u8; 8192];
    let mut raw = Vec::new();
    let (pos, cl, auth) = loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("read error after {} bytes: {e}", raw.len()))?;
        if n == 0 {
            if raw.is_empty() {
                // Connect-then-close scan noise: no request was made at all.
                return Ok(None);
            }
            return Err(format!(
                "connection closed before headers complete ({} bytes)",
                raw.len()
            ));
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..pos]);
            let mut cl = 0usize;
            let mut auth = None;
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    let kl = k.trim().to_ascii_lowercase();
                    if kl == "content-length" {
                        cl = v.trim().parse().map_err(|_| "invalid content-length")?;
                    } else if kl == "authorization" {
                        auth = Some(v.trim().to_string());
                    }
                }
            }
            // Only the chat-completions endpoint is a request here; ambient
            // `GET /` probes must not consume handler slots or fail the test.
            let mut parts = head.lines().next().unwrap_or("").split_whitespace();
            let is_ours =
                parts.next() == Some("POST") && parts.next() == Some("/v1/chat/completions");
            if !is_ours {
                return Ok(None);
            }
            if !(1..=16 * 1024 * 1024).contains(&cl) {
                return Err(format!("invalid or absent content-length: {cl}"));
            }
            break (pos + 4, cl, auth);
        }
        if raw.len() > 65536 {
            return Err("oversized headers".into());
        }
    };
    let mut bytes = raw.split_off(pos);
    let received = bytes.len().min(cl);
    bytes.resize(cl, 0);
    stream
        .read_exact(&mut bytes[received..])
        .map_err(|e| format!("short body: {e}"))?;
    let body = serde_json::from_slice(&bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    Ok(Some(CapturedRequest { auth, body }))
}

struct MockUpstream {
    port: u16,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    errors: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl MockUpstream {
    fn start(handler: HandlerFn) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let reqs_clone = Arc::clone(&requests);
        let errs_clone = Arc::clone(&errors);
        let stop_clone = Arc::clone(&stop);
        thread::spawn(move || {
            let mut idx = 0usize;
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        // Fail closed on malformed traffic, but always answer so
                        // the chain cannot hang the test run.
                        let fail = |stream: &mut std::net::TcpStream, msg: String| {
                            errs_clone
                                .lock()
                                .unwrap()
                                .push(format!("request #{idx}: {msg}"));
                            let _ = stream.write_all(
                                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        };
                        let request = match read_request(&mut stream) {
                            Ok(Some(v)) => v,
                            Ok(None) => {
                                // Not our endpoint (e.g. ambient port probe).
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            }
                            Err(e) => {
                                fail(&mut stream, e);
                                idx += 1;
                                continue;
                            }
                        };
                        let body = request.body.clone();
                        reqs_clone.lock().unwrap().push(request);
                        // Handler asserts must fail the test, not die silently in
                        // this thread.
                        let sse =
                            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handler(idx, &body)
                            })) {
                                Ok(sse) => sse,
                                Err(p) => {
                                    let msg = p
                                        .downcast_ref::<String>()
                                        .cloned()
                                        .or_else(|| {
                                            p.downcast_ref::<&str>().map(|s| (*s).to_string())
                                        })
                                        .unwrap_or_else(|| "unknown panic".to_string());
                                    fail(&mut stream, format!("handler panicked: {msg}"));
                                    idx += 1;
                                    continue;
                                }
                            };
                        idx += 1;

                        let resp_head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            sse.len()
                        );
                        let _ = stream.write_all(resp_head.as_bytes());
                        let _ = stream.write_all(&sse);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        errs_clone
                            .lock()
                            .unwrap()
                            .push(format!("accept failed: {e}"));
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        });

        Self {
            port,
            requests,
            errors,
            stop,
        }
    }

    fn assert_clean(&self) {
        let errs = self.errors.lock().unwrap();
        assert!(errs.is_empty(), "mock upstream protocol errors: {errs:?}");
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/chat/completions", self.port)
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn sse_text_response(text: &str) -> Vec<u8> {
    let c1 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1700000000u64,
        "model": "agent-local",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let c2 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1700000000u64,
        "model": "agent-local",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n").into_bytes()
}

fn sse_tool_call_response(call_id: &str, name: &str, args_json: &str) -> Vec<u8> {
    // One delta-bearing chunk only: the bridge's progress beacon is rate-limited
    // to one `model` line per second, so two delta chunks in one response can
    // straddle that window under load and over-count progress lines.
    let c1 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1700000000u64,
        "model": "agent-local",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": args_json}
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1700000000u64,
        "model": "agent-local",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens":65256, "completion_tokens":280, "total_tokens":65536,
                  "prompt_tokens_details":{"cached_tokens":65000}}
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n").into_bytes()
}

struct SandboxFixture {
    _tmp: TempDir,
    repo: PathBuf,
    proj_dir: PathBuf,
    progress_file: PathBuf,
    plan_dir: PathBuf,
    vault_env: PathBuf,
    config_path: PathBuf,
    node: PathBuf,
}

impl SandboxFixture {
    fn new(name: &str) -> Self {
        let node = find_node().expect("node executable must be on PATH");
        let tmp = TempDir::new(name);
        let root = tmp.path();

        let base = root.join("base");
        init_git_repo(&base);

        let wt_root = root.join("wt_root");
        mkdir_700(&wt_root);

        let repo = wt_root.join("run1");
        let wt_out = Command::new("git")
            .args(["worktree", "add", "-q"])
            .arg(&repo)
            .args(["-b", "run1"])
            .current_dir(&base)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            wt_out.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&wt_out.stderr)
        );
        fs::set_permissions(&repo, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(repo.join(".git"), fs::Permissions::from_mode(0o600)).unwrap();
        let chmod_base = Command::new("chmod")
            .args(["-R", "go-rwx"])
            .arg(base.join(".git"))
            .status()
            .unwrap();
        assert!(chmod_base.success());

        let proj_dir = root.join("proj");
        mkdir_700(&proj_dir);
        write_mode(
            &proj_dir.join("approved_base"),
            format!("{}\n", base.display()).as_bytes(),
            0o600,
        );
        write_mode(
            &proj_dir.join("approved_wt_root"),
            format!("{}\n", wt_root.display()).as_bytes(),
            0o600,
        );

        let prog_dir = root.join("prog");
        mkdir_700(&prog_dir);
        let progress_file = prog_dir.join("progress.jsonl");
        write_mode(&progress_file, b"", 0o600);

        let plan_dir = root.join("plan");
        mkdir_700(&plan_dir);

        let vault_env = root.join("vault_env");
        let vault_script = format!("#!/bin/sh\necho \"NINE_ROUTER_API_KEY={VAULT_SECRET}\"\n");
        write_mode(&vault_env, vault_script.as_bytes(), 0o700);

        let config_path = root.join("runner.json");

        Self {
            _tmp: tmp,
            repo,
            proj_dir,
            progress_file,
            plan_dir,
            vault_env,
            config_path,
            node,
        }
    }

    fn add_worktree(&self, name: &str, marker: &str) -> PathBuf {
        let base = self._tmp.path().join("base");
        let wt = self._tmp.path().join("wt_root").join(name);
        let wt_out = Command::new("git")
            .args(["worktree", "add", "-q"])
            .arg(&wt)
            .args(["-b", name])
            .current_dir(&base)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            wt_out.status.success(),
            "git worktree add {name} failed: {}",
            String::from_utf8_lossy(&wt_out.stderr)
        );
        fs::set_permissions(&wt, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(wt.join(".git"), fs::Permissions::from_mode(0o600)).unwrap();
        write_mode(&wt.join("marker.txt"), marker.as_bytes(), 0o600);
        let chmod_base = Command::new("chmod")
            .args(["-R", "go-rwx"])
            .arg(base.join(".git"))
            .status()
            .unwrap();
        assert!(chmod_base.success());
        wt
    }

    fn write_pi_models_for(&self, model: &str) -> String {
        let models = json!({
            "providers": {
                "9router": {
                    "baseUrl": "http://127.0.0.1:18080/v1",
                    "api": "openai-completions",
                    "apiKey": "synthetic",
                    "models": [{"id": model, "input": ["text"]}]
                }
            }
        });
        let p = self.proj_dir.join("pi-models.json");
        write_mode(&p, models.to_string().as_bytes(), 0o600);
        hash_file(&p).unwrap()
    }

    fn write_pi_config_for(
        &self,
        upstream_url: &str,
        model: &str,
        pi_bundle: &Path,
        pi_package_json: &Path,
    ) {
        let pi_models_sha = self.write_pi_models_for(model);
        let cfg = json!({
            "node": self.node,
            "upstream": upstream_url,
            "model": model,
            "vault_env": self.vault_env,
            "vault_profile": "default",
            "pi_bundle": pi_bundle,
            "pi_package_json": pi_package_json,
            "sha256": {
                "node": hash_file(&self.node).unwrap(),
                "vault_env": hash_file(&self.vault_env).unwrap(),
                "pi_bundle": hash_dir_tree(pi_bundle).unwrap(),
                "pi_package_json": hash_file(pi_package_json).unwrap(),
                "pi_models": pi_models_sha,
            }
        });
        write_mode(&self.config_path, cfg.to_string().as_bytes(), 0o600);
    }

    fn write_pi_config(&self, upstream_url: &str, pi_bundle: &Path, pi_package_json: &Path) {
        self.write_pi_config_for(upstream_url, "agent-local", pi_bundle, pi_package_json);
    }

    fn launch(&self, cwd: &Path, extra_args: &[&str], prompt: &str) -> Output {
        Command::new(BIN)
            .args([
                "runner",
                "launch",
                "--config",
                self.config_path.to_str().unwrap(),
                "--project-dir",
                self.proj_dir.to_str().unwrap(),
                "--progress-file",
                self.progress_file.to_str().unwrap(),
            ])
            .args(extra_args)
            .arg(prompt)
            .current_dir(cwd)
            .output()
            .unwrap()
    }
}

fn create_mock_pi_bundle(root: &Path) -> (PathBuf, PathBuf) {
    let bundle = root.join("pi_bundle");
    mkdir_700(&bundle);
    let cli_js = r#"
const fs = require('fs');
const assert = require('assert');

(async () => {
  const args = process.argv.slice(2);
  const prompt = fs.readFileSync(0, 'utf8');
  const cfg = JSON.parse(prompt);
  // A worker's `pkill -f <task text>` must not match pi or the relay.
  for (const p of fs.readdirSync('/proc').filter(d => /^\d+$/.test(d))) {
    let cmd = '';
    try { cmd = fs.readFileSync(`/proc/${p}/cmdline`, 'utf8'); } catch (_) { continue; }
    assert(!cmd.includes(cfg.marker), 'prompt leaked into argv of pid ' + p);
  }

  assert.strictEqual(process.env.PI_OFFLINE, '1', 'PI_OFFLINE');
  for (const flag of ['-na', '--no-extensions', '--no-skills', '--no-mcp', '--no-session', '--tools']) {
    assert(args.includes(flag), 'missing flag ' + flag);
  }
  assert(!('NINE_ROUTER_API_KEY' in process.env), 'NINE_ROUTER_API_KEY leaked');

  // A hung command must end before the idle watchdog fails the whole run.
  const hook = (await import(args[args.indexOf('--extension') + 1])).default;
  const limit = (toolName, input) => {
    hook({ on: (event, fn) => { assert.strictEqual(event, 'tool_call'); fn({ toolName, input }); } });
    return input.timeout;
  };
  assert.deepStrictEqual(
    [limit('bash', {}), limit('bash', { timeout: 30 }), limit('bash', { timeout: 9999 }), limit('read', {})],
    [300, 30, 540, undefined], 'bash time limit');

  let gitRo = false;
  try {
    fs.writeFileSync('/work/site/.git/pwn', 'x');
  } catch (_) {
    gitRo = true;
  }
  assert(gitRo, '/work/site/.git must be read-only');

  const modelsText = fs.readFileSync('/sbcfg/pi-agent/models.json', 'utf8');
  assert(modelsText.includes('agent-local'), 'models.json readable');
  let modelsRo = false;
  try {
    fs.appendFileSync('/sbcfg/pi-agent/models.json', 'x');
  } catch (_) {
    modelsRo = true;
  }
  assert(modelsRo, 'models.json must be read-only');
  const entry = JSON.parse(modelsText).providers['9router'].models[0];
  assert.strictEqual(entry.contextWindow, 98304, 'sandbox contextWindow capped');
  assert.strictEqual(entry.maxTokens, 16384, 'sandbox maxTokens capped');

  assert.strictEqual(process.env.HOME, '/sbhome', 'sandbox HOME must be /sbhome');
  assert(!fs.existsSync(cfg.host_home + '/.local'), 'host HOME/.local must not be visible');
  assert(!fs.existsSync(cfg.host_home + '/.config'), 'host HOME/.config must not be visible');

  assert.strictEqual(fs.existsSync('/opt/browser/cli.js'), !!cfg.browser, 'browser mount');
  if (cfg.browser) assert.throws(() => fs.writeFileSync('/opt/browser/pwn', 'x'), 'browser must be read-only');

  fs.writeFileSync('/work/site/probe.txt', 'probe-ok\n');
  fs.writeFileSync(cfg.plan_file, 'plan-ok\n');

  const resp = await fetch('http://127.0.0.1:18080/v1/chat/completions', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      model: 'agent-local',
      tools: [{ name: 'read' }],
      messages: [{ role: 'user', content: 'ping' }],
      stream: true
    })
  });
  assert.strictEqual(resp.status, 200, 'bridge status ' + resp.status);
  await resp.text();

  console.log(JSON.stringify({ type: 'session', id: 'pi-fixture-1' }));
  console.log(JSON.stringify({ type: 'turn_start' }));
  console.log(JSON.stringify({ type: 'turn_end', message: { stopReason: 'stop' } }));
  console.log(JSON.stringify({ type: 'agent_end', willRetry: false }));
  console.log(JSON.stringify({ type: 'agent_settled', aborted: false }));
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
"#;
    write_mode(&bundle.join("cli.js"), cli_js.as_bytes(), 0o644);
    write_mode(&bundle.join("chunk.js"), b"export const v = 1;\n", 0o644);

    let pkg = root.join("package.json");
    write_mode(&pkg, b"{\"name\":\"mock-pi\"}\n", 0o600);
    (bundle, pkg)
}

#[test]
fn pi_sandbox_isolation_and_bridge_roundtrip() {
    let fx = SandboxFixture::new("lmloop-pi-sbx");
    let upstream = MockUpstream::start(Arc::new(|_, _| sse_text_response("ok")));
    let (bundle, pkg) = create_mock_pi_bundle(fx._tmp.path());
    fx.write_pi_config(&upstream.url(), &bundle, &pkg);

    let plan_file = fx.plan_dir.join("plan.md");
    write_mode(&plan_file, b"initial\n", 0o600);
    let host_home = std::env::var("HOME").unwrap_or_else(|_| "/home/pierce".into());
    let prompt = json!({
        "host_home": host_home,
        "plan_file": plan_file,
        "marker": "pkill-me-c0ffee",
    })
    .to_string();

    let out = fx.launch(
        &fx.repo,
        &["--plan-file", plan_file.to_str().unwrap()],
        &prompt,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={stderr}\nstdout={stdout}"
    );

    upstream.assert_clean();
    let reqs = upstream.requests.lock().unwrap();
    assert_eq!(
        reqs.len(),
        1,
        "unexpected reqs: {:?}",
        reqs.iter().map(|r| (&r.auth, &r.body)).collect::<Vec<_>>()
    );
    assert_eq!(
        reqs[0].auth.as_deref(),
        Some("Bearer test-vault-secret-999")
    );
    assert_eq!(reqs[0].body["model"], "agent-local");

    assert_eq!(fs::read_to_string(&fx.progress_file).unwrap(), "model\n");
    let bridge_log = PathBuf::from(format!("{}.bridge.log", fx.progress_file.display()));
    let log_text = fs::read_to_string(&bridge_log).unwrap();
    assert!(!log_text.trim().is_empty());
    let first_log: Value = serde_json::from_str(log_text.lines().next().unwrap()).unwrap();
    assert_eq!(first_log["status"], 200);

    assert_eq!(
        fs::read_to_string(fx.repo.join("probe.txt")).unwrap(),
        "probe-ok\n"
    );
    assert_eq!(fs::read_to_string(&plan_file).unwrap(), "plan-ok\n");
    assert!(!fx.repo.join(".git/pwn").exists());

    let summary = parse(&stdout).expect("protocol::parse should accept mock Pi stream");
    assert_eq!(summary.session_id, "pi-fixture-1");
}

#[test]
fn opencode_sandbox_end_to_end_and_policy_enforcement() {
    let fx = SandboxFixture::new("lmloop-oc-sbx");
    let upstream = MockUpstream::start(Arc::new(|_, _| sse_text_response("ok")));

    let oc_cfg_path = fx.proj_dir.join("opencode.jsonc");
    write_mode(&oc_cfg_path, OPENCODE_POLICY.as_bytes(), 0o600);

    let mock_oc = fx._tmp.path().join("opencode");
    let oc_script = r#"#!/bin/sh
exec /opt/node-bin/node -e '
const fs = require("fs");
const assert = require("assert");
(async () => {
  assert.strictEqual(process.env.NINEROUTER_API_KEY, "synthetic");
  assert.strictEqual(process.env.OPENCODE_DISABLE_MODELS_FETCH, "1");
  const cfgPath = "/sbhome/.config/opencode/opencode.jsonc";
  const txt = fs.readFileSync(cfgPath, "utf8");
  assert(txt.includes("agent-local"));
  assert.strictEqual(JSON.parse(txt).providers["9router"].models["agent-local"].limit.context, 98304);
  assert(!txt.includes("131072"), "131072 context must not reach the sandbox");
  let ro = false;
  try { fs.appendFileSync(cfgPath, "x"); } catch (_) { ro = true; }
  assert(ro, "opencode.jsonc must be read-only");
  const resp = await fetch("http://127.0.0.1:18080/v1/chat/completions", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      model: "agent-local",
      tools: [{ name: "read" }],
      messages: [{ role: "user", content: "ping" }],
      stream: true
    })
  });
  assert.strictEqual(resp.status, 200);
  await resp.text();
  console.log(JSON.stringify({ type: "step_start", sessionID: "oc-fixture-1" }));
  console.log(JSON.stringify({ type: "step_finish", sessionID: "oc-fixture-1", part: { reason: "stop" } }));
})().catch((e) => { console.error(e); process.exit(1); });
'
"#;
    write_mode(&mock_oc, oc_script.as_bytes(), 0o700);

    let write_oc_cfg = |oc_sha: &str| {
        let cfg = json!({
            "harness": "opencode",
            "opencode": mock_oc,
            "node": fx.node,
            "upstream": upstream.url(),
            "model": "agent-local",
            "vault_env": fx.vault_env,
            "vault_profile": "default",
            "sha256": {
                "opencode": hash_file(&mock_oc).unwrap(),
                "node": hash_file(&fx.node).unwrap(),
                "vault_env": hash_file(&fx.vault_env).unwrap(),
                "opencode_config": oc_sha,
            }
        });
        write_mode(&fx.config_path, cfg.to_string().as_bytes(), 0o600);
    };

    write_oc_cfg(&hash_file(&oc_cfg_path).unwrap());

    let out = fx.launch(&fx.repo, &[], "run opencode");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={stderr}\nstdout={stdout}"
    );
    upstream.assert_clean();
    assert_eq!(upstream.requests.lock().unwrap().len(), 1);
    assert_eq!(parse(&stdout).unwrap().session_id, "oc-fixture-1");

    // Mutate opencode.jsonc AND update its sha256 in runner.json -> policy mismatch must exit 76.
    let mut mutated: Value = serde_json::from_str(OPENCODE_POLICY).unwrap();
    mutated["snapshots"] = Value::Bool(true);
    write_mode(&oc_cfg_path, mutated.to_string().as_bytes(), 0o600);
    write_oc_cfg(&hash_file(&oc_cfg_path).unwrap());

    let bad_out = fx.launch(&fx.repo, &[], "run opencode");
    assert_eq!(bad_out.status.code(), Some(76));
}

#[test]
fn launcher_rejects_tampered_pins_and_bad_paths() {
    let fx = SandboxFixture::new("lmloop-tamper");
    let dummy_node = fx._tmp.path().join("dummy_node");
    write_mode(&dummy_node, b"#!/bin/sh\nexit 0\n", 0o700);
    let mut fx = fx;
    fx.node = dummy_node;
    let (bundle, pkg) = create_mock_pi_bundle(fx._tmp.path());
    fx.write_pi_config("http://127.0.0.1:18080/v1/chat/completions", &bundle, &pkg);

    // 1. Tamper secondary file inside pi_bundle while leaving cli.js untouched.
    write_mode(&bundle.join("chunk.js"), b"export const v = 2;\n", 0o644);
    let out = fx.launch(&fx.repo, &[], "hi");
    assert_eq!(out.status.code(), Some(76));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("sha256 mismatch for pi_bundle"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Restore valid pi_bundle hash.
    fx.write_pi_config("http://127.0.0.1:18080/v1/chat/completions", &bundle, &pkg);

    // 2. Unapproved git repo.
    let rogue_repo = fx._tmp.path().join("rogue_repo");
    init_git_repo(&rogue_repo);
    let out = fx.launch(&rogue_repo, &[], "hi");
    assert_eq!(out.status.code(), Some(76));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("checkout guard rejected"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. --plan-file inside repo.
    let bad_plan = fx.repo.join("plan.md");
    let out = fx.launch(&fx.repo, &["--plan-file", bad_plan.to_str().unwrap()], "hi");
    assert_eq!(out.status.code(), Some(76));

    // 4. --findings-file without --plan-file.
    let findings = fx.plan_dir.join("findings.md");
    let out = fx.launch(
        &fx.repo,
        &["--findings-file", findings.to_str().unwrap()],
        "hi",
    );
    assert_eq!(out.status.code(), Some(76));
}

#[test]
fn real_pi_cli_end_to_end_inside_bwrap() {
    let Some(node) = find_node() else {
        eprintln!("skipping real_pi_cli_end_to_end_inside_bwrap: node not found");
        return;
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let Some(pi_root) =
        home.map(|h| h.join(".local/lib/node_modules/@earendil-works/pi-coding-agent"))
    else {
        return;
    };
    let pi_bundle = pi_root.join("dist/bundle");
    let pi_pkg = pi_root.join("package.json");
    if !pi_bundle.join("cli.js").is_file() || !pi_pkg.is_file() {
        eprintln!("skipping real_pi_cli_end_to_end_inside_bwrap: real Pi not installed");
        return;
    }

    let fx = SandboxFixture::new("lmloop-real-pi");
    assert_eq!(fx.node, node);

    let upstream = MockUpstream::start(Arc::new(|idx, body| match idx {
        0 => sse_tool_call_response("call_read_1", "read", r#"{"path":"hello.txt"}"#),
        1 => {
            thread::sleep(Duration::from_millis(1100));
            let msgs = body["messages"].to_string();
            assert!(
                msgs.contains("hello from repo"),
                "expected read tool result in req 2, got: {msgs}"
            );
            let cmd = json!({
                "command": "test ! -d /home/pierce && test ! -e /sbhome/.pi && touch /work/site/.git/fail 2>/dev/null && echo LEAK || echo SANDBOX_OK"
            })
            .to_string();
            sse_tool_call_response("call_bash_2", "bash", &cmd)
        }
        2 => {
            thread::sleep(Duration::from_millis(1100));
            let last_msg = body["messages"]
                .as_array()
                .and_then(|a| a.last())
                .expect("expected tool result message in req 3");
            let content = last_msg["content"].as_str().unwrap_or("");
            assert!(
                content.contains("SANDBOX_OK") && !content.contains("LEAK"),
                "expected SANDBOX_OK without LEAK in req 3 tool result, got: {last_msg}"
            );
            sse_text_response("Done verifying sandbox.")
        }
        other => panic!("unexpected upstream request #{other}: {body}"),
    }));

    fx.write_pi_config(&upstream.url(), &pi_bundle, &pi_pkg);

    let out = fx.launch(
        &fx.repo,
        &[],
        "Read hello.txt, then run the sandbox check command via bash, then summarize.",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={stderr}\nstdout={stdout}"
    );

    upstream.assert_clean();
    let reqs = upstream.requests.lock().unwrap();
    assert_eq!(
        reqs.len(),
        3,
        "expected 3 upstream turns, got {}",
        reqs.len()
    );
    for (i, r) in reqs.iter().enumerate() {
        assert_eq!(
            r.auth.as_deref(),
            Some("Bearer test-vault-secret-999"),
            "req {i} auth"
        );
        assert_eq!(r.body["model"], "agent-local", "req {i} model");
    }

    let summary = parse(&stdout).expect("protocol::parse must accept real Pi JSONL output");
    // Check the handoff fixture against the installed Pi, including cache accounting.
    let turn = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "turn_end")
        .unwrap();
    assert_eq!(turn["message"]["stopReason"], "toolUse");
    let usage = &turn["message"]["usage"];
    assert_eq!(usage["totalTokens"], 65536, "{usage}");
    assert_eq!(summary.tools, 2, "expected 2 tool calls, got {summary:?}");
    assert!(!summary.session_id.is_empty());

    let observed = observed_session_ids(stdout.as_bytes(), 8).unwrap();
    assert_eq!(observed, vec![summary.session_id.clone()]);

    let prog = fs::read_to_string(&fx.progress_file).unwrap();
    assert_eq!(prog.lines().count(), 3, "progress.jsonl={prog:?}");
}

#[test]
fn mock_upstream_ignores_non_endpoint_probes() {
    // Regression for the sandbox flake: ambient `GET /` port scans (Go
    // http-client) hit the mock's ephemeral port and used to be recorded as
    // null-body requests, desyncing every handler slot.
    let upstream = MockUpstream::start(Arc::new(|_, _| sse_text_response("ok")));
    let addr = format!("127.0.0.1:{}", upstream.port);
    let mut probe = std::net::TcpStream::connect(&addr).unwrap();
    probe
        .write_all(
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: Go-http-client/1.1\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    drop(std::net::TcpStream::connect(&addr).unwrap());
    let mut resp = String::new();
    probe.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
    thread::sleep(Duration::from_millis(300));
    upstream.assert_clean();
    assert!(upstream.requests.lock().unwrap().is_empty());
}

#[test]
fn sandbox_copies_cap_the_model_slot() {
    // Pi: a missing window means pi's 128k default, so it fills the 98304 cap;
    // a smaller window or output limit must not grow.
    for (window, output, want_w, want_o) in [
        (None, None, 98_304, 16_384),
        (Some(200_000), Some(32_768), 98_304, 16_384),
        (Some(65_536), Some(8_192), 65_536, 8_192),
    ] {
        let mut entry = json!({"id": "agent-local", "input": ["text"]});
        if let Some(w) = window {
            entry["contextWindow"] = json!(w);
        }
        if let Some(o) = output {
            entry["maxTokens"] = json!(o);
        }
        let doc = json!({"providers": {"9router": {
            "baseUrl": "http://127.0.0.1:18080/v1", "api": "openai-completions",
            "apiKey": "synthetic", "models": [entry],
        }}});
        let sandbox = sandbox_pi_models(doc.to_string().as_bytes(), None).unwrap();
        let v: Value = serde_json::from_slice(&sandbox).unwrap();
        assert_eq!(
            v["providers"]["9router"]["models"][0]["contextWindow"],
            want_w
        );
        assert_eq!(v["providers"]["9router"]["models"][0]["maxTokens"], want_o);
    }

    // Explicit per-project overrides: 64k and 1m work within pinned declaration, output cap stays.
    for (declared, override_w, output, want_w, want_o) in [
        (
            Some(1_048_576),
            Some(1_048_576),
            Some(32_768),
            1_048_576,
            16_384,
        ),
        (Some(1_048_576), Some(65_536), Some(8_192), 65_536, 8_192),
        (Some(65_536), Some(65_536), None, 65_536, 16_384),
    ] {
        let mut entry = json!({"id": "agent-local", "input": ["text"]});
        if let Some(w) = declared {
            entry["contextWindow"] = json!(w);
        }
        if let Some(o) = output {
            entry["maxTokens"] = json!(o);
        }
        let doc = json!({"providers": {"9router": {
            "baseUrl": "http://127.0.0.1:18080/v1", "api": "openai-completions",
            "apiKey": "synthetic", "models": [entry],
        }}});
        let sandbox = sandbox_pi_models(doc.to_string().as_bytes(), override_w).unwrap();
        let v: Value = serde_json::from_slice(&sandbox).unwrap();
        assert_eq!(
            v["providers"]["9router"]["models"][0]["contextWindow"],
            want_w
        );
        assert_eq!(v["providers"]["9router"]["models"][0]["maxTokens"], want_o);
    }

    // Conflicting explicit raise above smaller pinned declaration is rejected.
    let small_doc = json!({"providers": {"9router": {
        "baseUrl": "http://127.0.0.1:18080/v1", "api": "openai-completions",
        "apiKey": "synthetic", "models": [{"id": "agent-local", "input": ["text"], "contextWindow": 65_536}],
    }}});
    let err = sandbox_pi_models(small_doc.to_string().as_bytes(), Some(98_304)).unwrap_err();
    assert!(
        err.contains("exceeds pinned pi-models.json contextWindow"),
        "{err}"
    );

    // Out-of-range overrides are rejected.
    for bad in [32_767, 1_048_577] {
        assert!(sandbox_pi_models(small_doc.to_string().as_bytes(), Some(bad)).is_err());
    }
}

#[test]
fn context_window_override_applies_to_pi_and_opencode_sandboxes() {
    // 1. Pi: 1m and 64k overrides reach sandbox models.json; conflicting raise and invalid limits exit 76.
    let fx = SandboxFixture::new("lmloop-pi-ctx");
    let upstream = MockUpstream::start(Arc::new(|_, _| sse_text_response("ok")));
    let bundle = fx._tmp.path().join("pi_ctx_bundle");
    mkdir_700(&bundle);
    let cli_js = r#"
const fs = require('fs');
const assert = require('assert');
const want = JSON.parse(fs.readFileSync(0, 'utf8')).want;
const entry = JSON.parse(fs.readFileSync('/sbcfg/pi-agent/models.json', 'utf8')).providers['9router'].models[0];
assert.strictEqual(entry.contextWindow, want, 'contextWindow mismatch: ' + entry.contextWindow);
assert.strictEqual(entry.maxTokens, 16384, 'maxTokens mismatch: ' + entry.maxTokens);
console.log(JSON.stringify({ type: 'session', id: 'pi-ctx-1' }));
console.log(JSON.stringify({ type: 'turn_start' }));
console.log(JSON.stringify({ type: 'turn_end', message: { stopReason: 'stop' } }));
console.log(JSON.stringify({ type: 'agent_end', willRetry: false }));
console.log(JSON.stringify({ type: 'agent_settled', aborted: false }));
"#;
    write_mode(&bundle.join("cli.js"), cli_js.as_bytes(), 0o644);
    let pkg = fx._tmp.path().join("package.json");
    write_mode(&pkg, b"{\"name\":\"mock-pi\"}\n", 0o600);

    let write_pi_with_window = |declared: u64| {
        let models = json!({
            "providers": {
                "9router": {
                    "baseUrl": "http://127.0.0.1:18080/v1",
                    "api": "openai-completions",
                    "apiKey": "synthetic",
                    "models": [{"id": "agent-local", "input": ["text"], "contextWindow": declared, "maxTokens": 32768}]
                }
            }
        });
        let p = fx.proj_dir.join("pi-models.json");
        write_mode(&p, models.to_string().as_bytes(), 0o600);
        let cfg = json!({
            "node": fx.node,
            "upstream": upstream.url(),
            "model": "agent-local",
            "vault_env": fx.vault_env,
            "vault_profile": "default",
            "pi_bundle": bundle,
            "pi_package_json": pkg,
            "sha256": {
                "node": hash_file(&fx.node).unwrap(),
                "vault_env": hash_file(&fx.vault_env).unwrap(),
                "pi_bundle": hash_dir_tree(&bundle).unwrap(),
                "pi_package_json": hash_file(&pkg).unwrap(),
                "pi_models": hash_file(&p).unwrap(),
            }
        });
        write_mode(&fx.config_path, cfg.to_string().as_bytes(), 0o600);
    };

    write_pi_with_window(1_048_576);
    for w in [65_536u64, 1_048_576] {
        let ws = w.to_string();
        let out = fx.launch(
            &fx.repo,
            &["--context-window", &ws],
            &json!({"want": w}).to_string(),
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "pi w={w} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // Invalid limits rejected with 76.
    for bad in ["32767", "1048577"] {
        let out = fx.launch(&fx.repo, &["--context-window", bad], "{}");
        assert_eq!(out.status.code(), Some(76), "pi bad={bad}");
    }
    // Conflicting explicit raise above smaller pinned declaration rejected with 76.
    write_pi_with_window(65_536);
    let out = fx.launch(&fx.repo, &["--context-window", "98304"], "{}");
    assert_eq!(out.status.code(), Some(76));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("exceeds pinned pi-models.json contextWindow")
    );

    // 2. OpenCode: sandbox limit.context updated while pinned policy and output cap stay intact.
    let oc_fx = SandboxFixture::new("lmloop-oc-ctx");
    let oc_cfg_path = oc_fx.proj_dir.join("opencode.jsonc");
    write_mode(&oc_cfg_path, OPENCODE_POLICY.as_bytes(), 0o600);
    let mock_oc = oc_fx._tmp.path().join("opencode");
    let oc_script = r#"#!/bin/sh
exec /opt/node-bin/node -e '
const fs = require("fs");
const assert = require("assert");
const want = Number(process.argv[process.argv.length - 1]);
const cfg = JSON.parse(fs.readFileSync("/sbhome/.config/opencode/opencode.jsonc", "utf8"));
const lim = cfg.providers["9router"].models["agent-local"].limit;
assert.strictEqual(lim.context, want, "context mismatch: " + lim.context);
assert.strictEqual(lim.output, 16384, "output cap changed: " + lim.output);
console.log(JSON.stringify({ type: "step_start", sessionID: "oc-ctx-1" }));
console.log(JSON.stringify({ type: "step_finish", sessionID: "oc-ctx-1", part: { reason: "stop" } }));
' "$@"
"#;
    write_mode(&mock_oc, oc_script.as_bytes(), 0o700);
    let oc_runner = json!({
        "harness": "opencode",
        "opencode": mock_oc,
        "node": oc_fx.node,
        "upstream": upstream.url(),
        "model": "agent-local",
        "vault_env": oc_fx.vault_env,
        "vault_profile": "default",
        "sha256": {
            "opencode": hash_file(&mock_oc).unwrap(),
            "node": hash_file(&oc_fx.node).unwrap(),
            "vault_env": hash_file(&oc_fx.vault_env).unwrap(),
            "opencode_config": hash_file(&oc_cfg_path).unwrap(),
        }
    });
    write_mode(&oc_fx.config_path, oc_runner.to_string().as_bytes(), 0o600);
    for w in [65_536u64, 1_048_576] {
        let ws = w.to_string();
        let out = oc_fx.launch(&oc_fx.repo, &["--context-window", &ws], &ws);
        assert_eq!(
            out.status.code(),
            Some(0),
            "oc w={w} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let bad = oc_fx.launch(&oc_fx.repo, &["--context-window", "1048577"], "1048577");
    assert_eq!(bad.status.code(), Some(76));
}

#[test]
fn optional_browser_is_pinned_and_read_only() {
    let fx = SandboxFixture::new("lmloop-browser");
    let upstream = MockUpstream::start(Arc::new(|_, _| sse_text_response("ok")));
    let (bundle, pkg) = create_mock_pi_bundle(fx._tmp.path());
    fx.write_pi_config(&upstream.url(), &bundle, &pkg);
    let browser = fx._tmp.path().join("browser");
    mkdir_700(&browser);
    write_mode(&browser.join("cli.js"), b"1;\n", 0o644);

    let plan_file = fx.plan_dir.join("plan.md");
    write_mode(&plan_file, b"initial\n", 0o600);
    let plan = plan_file.to_str().unwrap();
    let prompt = json!({ "host_home": std::env::var("HOME").unwrap(), "plan_file": plan,
        "marker": "pkill-me-c0ffee", "browser": true })
    .to_string();
    let base: Value = serde_json::from_slice(&fs::read(&fx.config_path).unwrap()).unwrap();
    let launch = |pin: Option<String>| {
        let mut c = base.clone();
        c["browser"] = json!(browser);
        if let Some(p) = pin {
            c["sha256"]["browser"] = json!(p);
        }
        write_mode(&fx.config_path, c.to_string().as_bytes(), 0o600);
        fx.launch(&fx.repo, &["--plan-file", plan], &prompt)
    };
    let pin = hash_dir_tree(&browser).unwrap();
    let out = launch(Some(pin.clone()));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(launch(None).status.code(), Some(76), "unpinned");
    write_mode(&browser.join("cli.js"), b"2;\n", 0o644);
    assert_eq!(launch(Some(pin)).status.code(), Some(76), "tampered");
}

#[test]
fn critic_and_compare_peer_reject_invalid_configurations() {
    let fx = SandboxFixture::new("lmloop-critic-reject");
    let peer = fx.add_worktree("run2", "peer\n");
    let bundle = fx._tmp.path().join("pi_bundle");
    mkdir_700(&bundle);
    write_mode(&bundle.join("cli.js"), b"process.exit(0);\n", 0o644);
    let pkg = fx._tmp.path().join("package.json");
    write_mode(&pkg, b"{\"name\":\"mock-pi\"}\n", 0o600);

    let critic_upstream = "https://9router.levangie.dev/v1/chat/completions";
    fx.write_pi_config_for(critic_upstream, "pc-llama-swap/builder-a", &bundle, &pkg);

    // 1. --critic-image without --critic-model -> 76.
    let out = fx.launch(&fx.repo, &["--critic-image"], "hi");
    assert_eq!(out.status.code(), Some(76));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--critic-image requires --critic-model")
    );

    // 2. --swap-pair without --compare-peer -> 76.
    let out = fx.launch(&fx.repo, &["--swap-pair"], "hi");
    assert_eq!(out.status.code(), Some(76));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--swap-pair requires --compare-peer"));

    // 3. Invalid / cloud critic model IDs -> 76.
    for bad in [
        "agent-local",
        "openai/gpt-5",
        "pc-llama-swap/",
        "pc-llama-swap/a/b",
        "pc-llama-swap/..",
        "pc-llama-swap/bad space",
    ] {
        let out = fx.launch(&fx.repo, &["--critic-model", bad], "hi");
        assert_eq!(out.status.code(), Some(76), "bad critic model {bad}");
    }

    // 4. Non-pc-llama-swap builder model rejected with --critic-model and --local-only -> 76.
    fx.write_pi_config_for(critic_upstream, "agent-local", &bundle, &pkg);
    let out = fx.launch(
        &fx.repo,
        &["--critic-model", "pc-llama-swap/critic-1"],
        "hi",
    );
    assert_eq!(out.status.code(), Some(76));
    assert!(String::from_utf8_lossy(&out.stderr).contains("pinned pc-llama-swap"));
    let out = fx.launch(&fx.repo, &["--local-only"], "hi");
    assert_eq!(out.status.code(), Some(76));
    assert!(String::from_utf8_lossy(&out.stderr).contains("pinned pc-llama-swap"));

    // 5. Non-9router.levangie.dev upstream rejected with --critic-model and --local-only -> 76.
    fx.write_pi_config_for(
        "http://127.0.0.1:18080/v1/chat/completions",
        "pc-llama-swap/builder-a",
        &bundle,
        &pkg,
    );
    let out = fx.launch(
        &fx.repo,
        &["--critic-model", "pc-llama-swap/critic-1"],
        "hi",
    );
    assert_eq!(out.status.code(), Some(76));
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires upstream"));
    let out = fx.launch(&fx.repo, &["--local-only"], "hi");
    assert_eq!(out.status.code(), Some(76));
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires upstream"));

    // 6. Compare peer validation: same worktree, unapproved repo, non-private dir, relative path, plan inside peer.
    fx.write_pi_config_for(
        "http://127.0.0.1:18080/v1/chat/completions",
        "pc-llama-swap/builder-a",
        &bundle,
        &pkg,
    );
    let out = fx.launch(
        &fx.repo,
        &["--compare-peer", fx.repo.to_str().unwrap()],
        "hi",
    );
    assert_eq!(out.status.code(), Some(76));
    assert!(String::from_utf8_lossy(&out.stderr).contains("distinct non-overlapping"));

    let rogue = fx._tmp.path().join("rogue");
    init_git_repo(&rogue);
    let out = fx.launch(&fx.repo, &["--compare-peer", rogue.to_str().unwrap()], "hi");
    assert_eq!(out.status.code(), Some(76));
    assert!(String::from_utf8_lossy(&out.stderr).contains("compare peer checkout guard rejected"));

    let out = fx.launch(&fx.repo, &["--compare-peer", "relative/path"], "hi");
    assert_eq!(out.status.code(), Some(76));

    fs::set_permissions(&peer, fs::Permissions::from_mode(0o755)).unwrap();
    let out = fx.launch(&fx.repo, &["--compare-peer", peer.to_str().unwrap()], "hi");
    assert_eq!(out.status.code(), Some(76));
    fs::set_permissions(&peer, fs::Permissions::from_mode(0o700)).unwrap();

    let bad_plan = peer.join("plan.md");
    let out = fx.launch(
        &fx.repo,
        &[
            "--compare-peer",
            peer.to_str().unwrap(),
            "--plan-file",
            bad_plan.to_str().unwrap(),
        ],
        "hi",
    );
    assert_eq!(out.status.code(), Some(76));

    // 7. OpenCode harness rejects --critic-model / --local-only with non-local model (agent-local)
    //    and rejects invalid --compare-peer paths, while accepting valid --compare-peer.
    let oc_cfg_path = fx.proj_dir.join("opencode.jsonc");
    write_mode(&oc_cfg_path, OPENCODE_POLICY.as_bytes(), 0o600);
    let mock_oc = fx._tmp.path().join("opencode");
    write_mode(&mock_oc, b"#!/bin/sh\nexit 0\n", 0o700);
    let oc_cfg = json!({
        "harness": "opencode",
        "opencode": mock_oc,
        "node": fx.node,
        "upstream": critic_upstream,
        "model": "agent-local",
        "vault_env": fx.vault_env,
        "vault_profile": "default",
        "sha256": {
            "opencode": hash_file(&mock_oc).unwrap(),
            "node": hash_file(&fx.node).unwrap(),
            "vault_env": hash_file(&fx.vault_env).unwrap(),
            "opencode_config": hash_file(&oc_cfg_path).unwrap(),
        }
    });
    write_mode(&fx.config_path, oc_cfg.to_string().as_bytes(), 0o600);
    let out = fx.launch(&fx.repo, &["--critic-model", "pc-llama-swap/c1"], "hi");
    assert_eq!(out.status.code(), Some(76));
    let out = fx.launch(&fx.repo, &["--local-only"], "hi");
    assert_eq!(out.status.code(), Some(76));
    let out = fx.launch(&fx.repo, &["--compare-peer", rogue.to_str().unwrap()], "hi");
    assert_eq!(out.status.code(), Some(76));
}

#[test]
fn critic_mode_mounts_read_only_routes_derived_model_and_allows_plan_dir() {
    let fx = SandboxFixture::new("lmloop-critic-sbx");
    let bundle = fx._tmp.path().join("critic_bundle");
    mkdir_700(&bundle);
    let cli_js = r#"
const fs = require('fs');
const assert = require('assert');
const args = process.argv.slice(2);
const cfg = JSON.parse(fs.readFileSync(0, 'utf8'));

// Verify Pi --model flag matches the derived critic model.
const modelIdx = args.indexOf('--model');
assert(modelIdx >= 0, 'missing --model');
assert.strictEqual(args[modelIdx + 1], '9router/' + cfg.want_model);

// Verify derived sandbox models.json has exactly one critic entry with expected input & clamped window.
const models = JSON.parse(fs.readFileSync('/sbcfg/pi-agent/models.json', 'utf8'));
const list = models.providers['9router'].models;
assert.strictEqual(list.length, 1);
assert.strictEqual(list[0].id, cfg.want_model);
if (cfg.want_name !== undefined) {
  assert.strictEqual(list[0].name, cfg.want_name);
}
assert.deepStrictEqual(list[0].input, cfg.want_input);
assert.strictEqual(list[0].contextWindow, cfg.want_ctx);
assert.strictEqual(list[0].maxTokens, 16384);

// Source worktree and .git must both be read-only; /work/other must not exist.
if (cfg.expect_writable) {
  fs.writeFileSync('/work/site/builder-local-ok.txt', 'ok\n');
} else {
  assert.throws(() => fs.writeFileSync('/work/site/pwn.txt', 'x'), '/work/site must be read-only');
}
assert.throws(() => fs.writeFileSync('/work/site/.git/pwn', 'x'), '/work/site/.git must be read-only');
assert(!fs.existsSync('/work/other'), '/work/other must not be mounted without --compare-peer');

// Plan dir stays writable (serial passes a separate empty report dir).
fs.writeFileSync(cfg.plan_file, 'critic-report-ok\n');

console.log(JSON.stringify({ type: 'session', id: 'critic-sbx-1' }));
console.log(JSON.stringify({ type: 'turn_start' }));
console.log(JSON.stringify({ type: 'turn_end', message: { stopReason: 'stop' } }));
console.log(JSON.stringify({ type: 'agent_end', willRetry: false }));
console.log(JSON.stringify({ type: 'agent_settled', aborted: false }));
"#;
    write_mode(&bundle.join("cli.js"), cli_js.as_bytes(), 0o644);
    let pkg = fx._tmp.path().join("package.json");
    write_mode(&pkg, b"{\"name\":\"mock-pi\"}\n", 0o600);

    // Pinned builder config uses https://9router.levangie.dev/v1/chat/completions and a 262k declared window;
    // the mock Pi CLI does not make live network requests.
    let models = json!({
        "providers": {
            "9router": {
                "baseUrl": "http://127.0.0.1:18080/v1",
                "api": "openai-completions",
                "apiKey": "synthetic",
                "models": [{
                    "id": "pc-llama-swap/builder-1",
                    "input": ["text"],
                    "contextWindow": 262_144,
                    "maxTokens": 32_768
                }]
            }
        }
    });
    let models_path = fx.proj_dir.join("pi-models.json");
    write_mode(&models_path, models.to_string().as_bytes(), 0o600);
    let cfg = json!({
        "node": fx.node,
        "upstream": "https://9router.levangie.dev/v1/chat/completions",
        "model": "pc-llama-swap/builder-1",
        "vault_env": fx.vault_env,
        "vault_profile": "default",
        "pi_bundle": bundle,
        "pi_package_json": pkg,
        "sha256": {
            "node": hash_file(&fx.node).unwrap(),
            "vault_env": hash_file(&fx.vault_env).unwrap(),
            "pi_bundle": hash_dir_tree(&bundle).unwrap(),
            "pi_package_json": hash_file(&pkg).unwrap(),
            "pi_models": hash_file(&models_path).unwrap(),
        }
    });
    write_mode(&fx.config_path, cfg.to_string().as_bytes(), 0o600);

    let plan_file = fx.plan_dir.join("plan.md");
    let plan_s = plan_file.to_str().unwrap();

    // Case 1: distinct critic model, text-only, 1M context override clamped to 98304.
    let prompt1 = json!({
        "plan_file": plan_s,
        "want_model": "pc-llama-swap/critic-2",
        "want_name": "pc-llama-swap/critic-2",
        "want_input": ["text"],
        "want_ctx": 98_304,
    })
    .to_string();
    let out1 = fx.launch(
        &fx.repo,
        &[
            "--plan-file",
            plan_s,
            "--context-window",
            "1048576",
            "--critic-model",
            "pc-llama-swap/critic-2",
        ],
        &prompt1,
    );
    assert_eq!(
        out1.status.code(),
        Some(0),
        "stderr={}\nstdout={}",
        String::from_utf8_lossy(&out1.stderr),
        String::from_utf8_lossy(&out1.stdout)
    );
    assert_eq!(
        fs::read_to_string(&plan_file).unwrap(),
        "critic-report-ok\n"
    );
    assert!(!fx.repo.join("pwn.txt").exists());

    // Case 2: same ID as builder + --critic-image + smaller 65536 window preserved.
    let prompt2 = json!({
        "plan_file": plan_s,
        "want_model": "pc-llama-swap/builder-1",
        "want_name": "pc-llama-swap/builder-1",
        "want_input": ["text", "image"],
        "want_ctx": 65_536,
    })
    .to_string();
    let out2 = fx.launch(
        &fx.repo,
        &[
            "--plan-file",
            plan_s,
            "--context-window",
            "65536",
            "--local-only",
            "--critic-model",
            "pc-llama-swap/builder-1",
            "--critic-image",
        ],
        &prompt2,
    );
    assert_eq!(
        out2.status.code(),
        Some(0),
        "stderr={}\nstdout={}",
        String::from_utf8_lossy(&out2.stderr),
        String::from_utf8_lossy(&out2.stdout)
    );

    // Case 3: builder session with --local-only alone keeps /work/site writable and uses builder model.
    let prompt3 = json!({
        "plan_file": plan_s,
        "want_model": "pc-llama-swap/builder-1",
        "want_input": ["text"],
        "want_ctx": 98_304,
        "expect_writable": true,
    })
    .to_string();
    let out3 = fx.launch(&fx.repo, &["--plan-file", plan_s, "--local-only"], &prompt3);
    assert_eq!(
        out3.status.code(),
        Some(0),
        "stderr={}\nstdout={}",
        String::from_utf8_lossy(&out3.stderr),
        String::from_utf8_lossy(&out3.stdout)
    );
    assert_eq!(
        fs::read_to_string(fx.repo.join("builder-local-ok.txt")).unwrap(),
        "ok\n"
    );

    // Original pinned host files stay untouched.
    let on_disk: Value = serde_json::from_slice(&fs::read(&models_path).unwrap()).unwrap();
    assert_eq!(
        on_disk["providers"]["9router"]["models"][0]["id"],
        "pc-llama-swap/builder-1"
    );
    assert_eq!(
        on_disk["providers"]["9router"]["models"][0]["input"],
        json!(["text"])
    );
}

#[test]
fn compare_peer_mounts_both_read_only_anonymized_and_swaps_cleanly() {
    let fx = SandboxFixture::new("lmloop-compare-sbx");
    write_mode(&fx.repo.join("marker.txt"), b"TREE_PRIMARY\n", 0o600);
    let peer = fx.add_worktree("run2", "TREE_PEER\n");

    let upstream = MockUpstream::start(Arc::new(|_, _| sse_text_response("ok")));
    let bundle = fx._tmp.path().join("cmp_bundle");
    mkdir_700(&bundle);
    let cli_js = r#"
const fs = require('fs');
const assert = require('assert');
const cfg = JSON.parse(fs.readFileSync(0, 'utf8'));

assert.strictEqual(process.cwd(), '/work/site');
assert.strictEqual(fs.readFileSync('/work/site/marker.txt', 'utf8'), cfg.want_site);
assert.strictEqual(fs.readFileSync('/work/other/marker.txt', 'utf8'), cfg.want_other);

// Both trees must be read-only.
assert.throws(() => fs.writeFileSync('/work/site/pwn', 'x'), '/work/site must be read-only');
assert.throws(() => fs.writeFileSync('/work/other/pwn', 'x'), '/work/other must be read-only');

// Both .git pointers must be masked identically and leak neither worktree name.
const gitSite = fs.readFileSync('/work/site/.git', 'utf8');
const gitOther = fs.readFileSync('/work/other/.git', 'utf8');
assert.strictEqual(gitSite, '', '/work/site/.git must be masked empty');
assert.strictEqual(gitOther, '', '/work/other/.git must be masked empty');
assert.throws(() => fs.writeFileSync('/work/site/.git', 'x'));
assert.throws(() => fs.writeFileSync('/work/other/.git', 'x'));

// Only /work/site and /work/other exist under /work.
assert.deepStrictEqual(fs.readdirSync('/work').sort(), ['other', 'site']);

// Host worktree paths are not visible.
assert(!fs.existsSync(cfg.host_repo), 'host repo path leaked');
assert(!fs.existsSync(cfg.host_peer), 'host peer path leaked');

// Bridge still works with pinned model.
(async () => {
  const resp = await fetch('http://127.0.0.1:18080/v1/chat/completions', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      model: 'agent-local',
      tools: [{ name: 'read' }],
      messages: [{ role: 'user', content: 'compare' }],
      stream: true
    })
  });
  assert.strictEqual(resp.status, 200);
  await resp.text();
  console.log(JSON.stringify({ type: 'session', id: 'cmp-sbx-1' }));
  console.log(JSON.stringify({ type: 'turn_start' }));
  console.log(JSON.stringify({ type: 'turn_end', message: { stopReason: 'stop' } }));
  console.log(JSON.stringify({ type: 'agent_end', willRetry: false }));
  console.log(JSON.stringify({ type: 'agent_settled', aborted: false }));
})().catch((e) => { console.error(e); process.exit(1); });
"#;
    write_mode(&bundle.join("cli.js"), cli_js.as_bytes(), 0o644);
    let pkg = fx._tmp.path().join("package.json");
    write_mode(&pkg, b"{\"name\":\"mock-pi\"}\n", 0o600);
    fx.write_pi_config(&upstream.url(), &bundle, &pkg);

    // Unswapped: /work/site = repo, /work/other = peer.
    let prompt_a = json!({
        "want_site": "TREE_PRIMARY\n",
        "want_other": "TREE_PEER\n",
        "host_repo": fx.repo,
        "host_peer": peer,
    })
    .to_string();
    let out_a = fx.launch(
        &fx.repo,
        &["--compare-peer", peer.to_str().unwrap()],
        &prompt_a,
    );
    assert_eq!(
        out_a.status.code(),
        Some(0),
        "unswapped stderr={}\nstdout={}",
        String::from_utf8_lossy(&out_a.stderr),
        String::from_utf8_lossy(&out_a.stdout)
    );

    // Swapped: /work/site = peer, /work/other = repo.
    let prompt_b = json!({
        "want_site": "TREE_PEER\n",
        "want_other": "TREE_PRIMARY\n",
        "host_repo": fx.repo,
        "host_peer": peer,
    })
    .to_string();
    let out_b = fx.launch(
        &fx.repo,
        &["--compare-peer", peer.to_str().unwrap(), "--swap-pair"],
        &prompt_b,
    );
    assert_eq!(
        out_b.status.code(),
        Some(0),
        "swapped stderr={}\nstdout={}",
        String::from_utf8_lossy(&out_b.stderr),
        String::from_utf8_lossy(&out_b.stdout)
    );
    upstream.assert_clean();
    assert_eq!(upstream.requests.lock().unwrap().len(), 2);
}

#[test]
fn opencode_local_review_and_compare_peer_enforce_ro_and_model_pin() {
    let fx = SandboxFixture::new("lmloop-oc-critic");
    write_mode(&fx.repo.join("marker.txt"), b"PRIMARY\n", 0o600);
    let peer = fx.add_worktree("run2", "PEER\n");

    let oc_cfg_path = fx.proj_dir.join("opencode.jsonc");
    write_mode(&oc_cfg_path, OPENCODE_POLICY.as_bytes(), 0o600);

    let mock_oc = fx._tmp.path().join("opencode");
    let oc_script = r#"#!/bin/sh
exec /opt/node-bin/node -e '
const fs = require("fs");
const assert = require("assert");
const argv = process.argv.slice(1);
const mi = argv.indexOf("--model");
assert(mi >= 0, "missing --model");
const cliModel = argv[mi + 1];
const cfg = JSON.parse(argv[argv.length - 1]);
assert.strictEqual(cliModel, "9router/" + cfg.want_model);
const oc = JSON.parse(fs.readFileSync("/sbhome/.config/opencode/opencode.jsonc", "utf8"));
assert.strictEqual(oc.model, "9router/" + cfg.want_model);
const entry = oc.providers["9router"].models[cfg.want_model];
assert(entry, "missing model entry in opencode.jsonc");
assert.strictEqual(entry.limit.context, cfg.want_ctx);
if (cfg.want_image) {
  assert.deepStrictEqual(entry.modalities.input, ["text", "image"]);
}
if (cfg.expect_ro) {
  assert.throws(() => fs.writeFileSync("/work/site/pwn", "x"), "/work/site must be read-only");
} else {
  fs.writeFileSync("/work/site/builder-ok.txt", "ok\n");
}
if (cfg.want_other) {
  assert.strictEqual(fs.readFileSync("/work/site/marker.txt", "utf8"), cfg.want_site);
  assert.strictEqual(fs.readFileSync("/work/other/marker.txt", "utf8"), cfg.want_other);
  assert.throws(() => fs.writeFileSync("/work/other/pwn", "x"), "/work/other must be read-only");
}
console.log(JSON.stringify({ type: "step_start", sessionID: "oc-critic-1" }));
console.log(JSON.stringify({ type: "step_finish", sessionID: "oc-critic-1", part: { reason: "stop" } }));
' "$@"
"#;
    write_mode(&mock_oc, oc_script.as_bytes(), 0o700);

    let cfg = json!({
        "harness": "opencode",
        "opencode": mock_oc,
        "node": fx.node,
        "upstream": "https://9router.levangie.dev/v1/chat/completions",
        "model": "pc-llama-swap/original",
        "builder_model": "pc-llama-swap/builder-1",
        "vault_env": fx.vault_env,
        "vault_profile": "default",
        "sha256": {
            "opencode": hash_file(&mock_oc).unwrap(),
            "node": hash_file(&fx.node).unwrap(),
            "vault_env": hash_file(&fx.vault_env).unwrap(),
            "opencode_config": hash_file(&oc_cfg_path).unwrap(),
        }
    });
    write_mode(&fx.config_path, cfg.to_string().as_bytes(), 0o600);

    // 1. Critic session: read-only /work/site, critic model pinned, context clamped to 98304.
    let p1 = json!({
        "want_model": "pc-llama-swap/critic-2",
        "want_ctx": 98_304,
        "want_image": true,
        "expect_ro": true,
    })
    .to_string();
    let o1 = fx.launch(
        &fx.repo,
        &[
            "--context-window",
            "1048576",
            "--local-only",
            "--critic-model",
            "pc-llama-swap/critic-2",
            "--critic-image",
        ],
        &p1,
    );
    assert_eq!(
        o1.status.code(),
        Some(0),
        "stderr={}\nstdout={}",
        String::from_utf8_lossy(&o1.stderr),
        String::from_utf8_lossy(&o1.stdout)
    );

    // 2. Compare-peer session with swap: both trees RO and swapped.
    let p2 = json!({
        "want_model": "pc-llama-swap/critic-2",
        "want_ctx": 98_304,
        "want_image": false,
        "expect_ro": true,
        "want_site": "PEER\n",
        "want_other": "PRIMARY\n",
    })
    .to_string();
    let o2 = fx.launch(
        &fx.repo,
        &[
            "--local-only",
            "--critic-model",
            "pc-llama-swap/critic-2",
            "--compare-peer",
            peer.to_str().unwrap(),
            "--swap-pair",
        ],
        &p2,
    );
    assert_eq!(
        o2.status.code(),
        Some(0),
        "stderr={}\nstdout={}",
        String::from_utf8_lossy(&o2.stderr),
        String::from_utf8_lossy(&o2.stdout)
    );

    // 3. Builder session with --local-only: /work/site writable, builder model active.
    let p3 = json!({
        "want_model": "pc-llama-swap/builder-1",
        "want_ctx": 98_304,
        "want_image": false,
        "expect_ro": false,
    })
    .to_string();
    let o3 = fx.launch(&fx.repo, &["--local-only"], &p3);
    assert_eq!(
        o3.status.code(),
        Some(0),
        "stderr={}\nstdout={}",
        String::from_utf8_lossy(&o3.stderr),
        String::from_utf8_lossy(&o3.stdout)
    );
    assert_eq!(
        fs::read_to_string(fx.repo.join("builder-ok.txt")).unwrap(),
        "ok\n"
    );
}
