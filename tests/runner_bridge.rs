//! Integration tests for `lmloop runner bridge` (spawns `env!("CARGO_BIN_EXE_lmloop")`
//! against an in-test fake HTTP upstream on `127.0.0.1`).

use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_lmloop");
const SECRET_KEY: &str = "test-vault-key-never-leak-987654";

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("{prefix}.{n}.{seq}"));
        fs::create_dir_all(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(c: Child) -> Self {
        Self(Some(c))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn make_pipe() -> (File, File) {
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
}

struct FakeUpstream {
    port: u16,
    received_auth: Arc<Mutex<Vec<Option<String>>>>,
    received_client_secret_header: Arc<Mutex<bool>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeUpstream {
    fn start(mode: UpstreamMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let received_auth = Arc::new(Mutex::new(Vec::new()));
        let received_client_secret_header = Arc::new(Mutex::new(false));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let auth_clone = Arc::clone(&received_auth);
        let hdr_clone = Arc::clone(&received_client_secret_header);
        let stop_clone = Arc::clone(&stop);

        thread::spawn(move || {
            while !stop_clone.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 8192];
                        let mut req_bytes = Vec::new();
                        loop {
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            req_bytes.extend_from_slice(&buf[..n]);
                            if let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                let headers_str =
                                    String::from_utf8_lossy(&req_bytes[..pos]).to_string();
                                let mut cl = 0usize;
                                let mut auth = None;
                                for line in headers_str.lines().skip(1) {
                                    if let Some((k, v)) = line.split_once(':') {
                                        let kl = k.trim().to_ascii_lowercase();
                                        if kl == "content-length" {
                                            cl = v.trim().parse().unwrap_or(0);
                                        } else if kl == "authorization" {
                                            auth = Some(v.trim().to_string());
                                        } else if kl == "x-client-secret" {
                                            *hdr_clone.lock().unwrap() = true;
                                        }
                                    }
                                }
                                while req_bytes.len() < pos + 4 + cl {
                                    let m = stream.read(&mut buf).unwrap_or(0);
                                    if m == 0 {
                                        break;
                                    }
                                    req_bytes.extend_from_slice(&buf[..m]);
                                }
                                auth_clone.lock().unwrap().push(auth);
                                break;
                            }
                        }

                        match &mode {
                            UpstreamMode::Sse(chunks) => {
                                let total: usize = chunks.iter().map(|c| c.len()).sum();
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(head.as_bytes());
                                for ch in chunks {
                                    let _ = stream.write_all(ch);
                                    let _ = stream.flush();
                                }
                            }
                            UpstreamMode::Error(status, body) => {
                                let resp = format!(
                                    "HTTP/1.1 {status} ERR\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            received_auth,
            received_client_secret_header,
            stop,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/chat/completions", self.port)
    }
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Clone)]
enum UpstreamMode {
    Sse(Vec<Vec<u8>>),
    Error(u16, String),
}

fn spawn_bridge(
    sock: &Path,
    upstream: &str,
    log_path: &str,
    extra: &[&str],
    key: &[u8],
) -> (ChildGuard, File) {
    let (mut r_fd, w_fd) = make_pipe();
    let w_raw = w_fd.as_raw_fd();
    let w_str = w_raw.to_string();

    let mut cmd = Command::new(BIN);
    cmd.args([
        "runner",
        "bridge",
        "--sock",
        sock.to_str().unwrap(),
        "--ready-fd",
        &w_str,
        "--upstream",
        upstream,
        "--model",
        "agent-local",
        "--log",
        log_path,
        "--key-stdin",
    ]);
    cmd.args(extra);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(w_raw, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(w_raw, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().unwrap();
    drop(w_fd);
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(key).unwrap();
    }

    let mut guard = ChildGuard::new(child);
    let mut ready_buf = [0u8; 16];
    let n = r_fd.read(&mut ready_buf).unwrap();
    assert_eq!(
        &ready_buf[..n],
        b"ready\n",
        "bridge did not become ready: stderr={:?}",
        {
            let mut s = String::new();
            if let Some(ref mut err) = guard.as_mut().stderr {
                let _ = err.read_to_string(&mut s);
            }
            s
        }
    );
    (guard, r_fd)
}

fn unix_request(sock: &Path, raw_req: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = UnixStream::connect(sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw_req).unwrap();
    stream.flush().unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).unwrap();
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("missing HTTP header terminator");
    let head = String::from_utf8_lossy(&resp[..split]).to_string();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let body = resp[split + 4..].to_vec();
    (status, head, body)
}

fn run_bridge_expect_fail(dir: &Path, log_path: &str, extra: &[&str], stdin_bytes: &[u8]) {
    let sock = dir.join(format!(
        "fail-{}.sock",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut child = Command::new(BIN)
        .args([
            "runner",
            "bridge",
            "--sock",
            sock.to_str().unwrap(),
            "--upstream",
            "http://127.0.0.1:1/v1/chat/completions",
            "--model",
            "agent-local",
            "--log",
            log_path,
            "--key-stdin",
        ])
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin_bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success(), "expected failure, got success");
}

#[test]
fn bridge_rejects_symlink_fifo_hardlink_bad_mode_and_bad_ready_fd() {
    let tmp = TempDir::new("lmloop-bridge-safe");
    let d = tmp.path();

    let victim = d.join("victim");
    fs::write(&victim, "untouched\n").unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();

    // Symlink log
    let sym = d.join("sym.log");
    std::os::unix::fs::symlink(&victim, &sym).unwrap();
    run_bridge_expect_fail(d, sym.to_str().unwrap(), &[], b"secret\n");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched\n");

    // FIFO log
    let fifo = d.join("fifo.log");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    run_bridge_expect_fail(d, fifo.to_str().unwrap(), &[], b"secret\n");

    // Hardlink log
    let hl = d.join("hardlink.log");
    fs::hard_link(&victim, &hl).unwrap();
    run_bridge_expect_fail(d, hl.to_str().unwrap(), &[], b"secret\n");
    fs::remove_file(&hl).unwrap();

    // Group/world readable log
    let wide = d.join("wide.log");
    fs::write(&wide, "").unwrap();
    fs::set_permissions(&wide, fs::Permissions::from_mode(0o644)).unwrap();
    run_bridge_expect_fail(d, wide.to_str().unwrap(), &[], b"secret\n");

    // Symlinked parent dir
    let real_sub = d.join("real_sub");
    fs::create_dir(&real_sub).unwrap();
    fs::set_permissions(&real_sub, fs::Permissions::from_mode(0o700)).unwrap();
    let sym_sub = d.join("sym_sub");
    std::os::unix::fs::symlink(&real_sub, &sym_sub).unwrap();
    run_bridge_expect_fail(d, sym_sub.join("b.log").to_str().unwrap(), &[], b"secret\n");

    // ready-fd < 3 refused
    run_bridge_expect_fail(d, "", &["--ready-fd", "1"], b"secret\n");

    // empty key or whitespace in key refused
    run_bridge_expect_fail(d, "", &[], b"\n");
    run_bridge_expect_fail(d, "", &[], b"bad key\n");
}

#[test]
fn bridge_ready_fd_fires_only_once_listening_and_log_is_0600() {
    let tmp = TempDir::new("lmloop-bridge-ready");
    let sock = tmp.path().join("ok.sock");
    let log_path = tmp.path().join("ok.log");

    let (_guard, _r_fd) = spawn_bridge(
        &sock,
        "http://127.0.0.1:1/v1/chat/completions",
        log_path.to_str().unwrap(),
        &[],
        b"secret\n",
    );

    let _conn = UnixStream::connect(&sock).unwrap();
    let sock_mode = fs::metadata(&sock).unwrap().mode() & 0o777;
    assert_eq!(sock_mode, 0o600);
    let log_mode = fs::metadata(&log_path).unwrap().mode() & 0o777;
    assert_eq!(log_mode, 0o600);
}

#[test]
fn bridge_forwards_sse_byte_for_byte_with_progress_and_no_key_leak() {
    let tmp = TempDir::new("lmloop-bridge-sse");
    let sock = tmp.path().join("b.sock");
    let log_path = tmp.path().join("b.log");
    let prog_path = tmp.path().join("run.progress");
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&prog_path)
        .unwrap();

    let chunk1 =
        b": keepalive\n\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n".to_vec();
    let chunk2 = b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n".to_vec();
    let chunk3 = b"data: [DONE]\n\n".to_vec();
    let mut expected_sse = Vec::new();
    expected_sse.extend_from_slice(&chunk1);
    expected_sse.extend_from_slice(&chunk2);
    expected_sse.extend_from_slice(&chunk3);

    let upstream = FakeUpstream::start(UpstreamMode::Sse(vec![chunk1, chunk2, chunk3]));
    let key_stdin = format!("{SECRET_KEY}\n");
    let (_guard, _r_fd) = spawn_bridge(
        &sock,
        &upstream.url(),
        log_path.to_str().unwrap(),
        &["--progress-file", prog_path.to_str().unwrap()],
        key_stdin.as_bytes(),
    );

    let payload = serde_json::to_vec(&json!({
        "model": "agent-local",
        "tools": [{"name": "t"}],
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true
    }))
    .unwrap();
    let req = format!(
        "POST /v1/chat/completions HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Client-Secret: leak-me\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(&payload);

    let (status, _head, body) = unix_request(&sock, &raw);
    assert_eq!(status, 200);
    assert_eq!(body, expected_sse);
    assert_eq!(
        *upstream.received_auth.lock().unwrap(),
        vec![Some(format!("Bearer {SECRET_KEY}"))]
    );
    assert!(!*upstream.received_client_secret_header.lock().unwrap());

    assert_eq!(fs::read_to_string(&prog_path).unwrap(), "model\n");

    // Wait briefly for the async log pump to flush its metadata line
    let mut log_text = String::new();
    for _ in 0..40 {
        log_text = fs::read_to_string(&log_path).unwrap();
        if log_text.contains("\"status\":200") {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(log_text.contains("\"status\":200"), "log={log_text}");
    assert!(!log_text.contains(SECRET_KEY));
    assert!(!log_text.contains("leak-me"));
}

#[test]
fn bridge_rejects_invalid_durations_without_panicking() {
    let tmp = TempDir::new("bridge-time-args");
    for flag in ["max-secs", "idle-secs", "read-secs", "lifetime"] {
        for value in ["-1", "NaN", "inf", "1e300"] {
            let out = Command::new(BIN)
                .args(["runner", "bridge", "--sock"])
                .arg(tmp.path().join("b.sock"))
                .args(["--upstream", "http://127.0.0.1:1", "--model", "test"])
                .arg(format!("--{flag}={value}"))
                .output()
                .unwrap();
            assert!(!out.status.success(), "accepted {flag}={value}");
            assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked"));
            assert!(!tmp.path().join("b.sock").exists());
        }
    }
}

#[test]
fn bridge_stalled_headers_and_body_spend_exactly_one_reject_each() {
    let tmp = TempDir::new("bridge-read-deadline");
    let sock = tmp.path().join("b.sock");
    let log = tmp.path().join("b.log");
    let (_child, _ready) = spawn_bridge(
        &sock,
        "http://127.0.0.1:1",
        log.to_str().unwrap(),
        &["--read-secs", "0.1", "--max-rejects", "3"],
        b"secret\n",
    );
    for request in [
        &b"POST /v1/chat/completions HTTP/1.0\r\n"[..],
        &b"POST /v1/chat/completions HTTP/1.0\r\nContent-Length: 100\r\n\r\n{"[..],
    ] {
        let mut stream = UnixStream::connect(&sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(request).unwrap();
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
    }
    // Neither timeout was counted twice: a third request still gets a response.
    let (status, _, _) = unix_request(&sock, b"GET / HTTP/1.0\r\n\r\n");
    assert_eq!(status, 405);
    let mut stream = UnixStream::connect(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let _ = stream.write_all(b"GET / HTTP/1.0\r\n\r\n");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    assert!(
        response.is_empty(),
        "reject budget did not close the bridge"
    );
    let lines: Vec<Value> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines
            .iter()
            .filter(|v| v["closed"] == "reject budget")
            .count(),
        1
    );
    assert_eq!(
        lines.len(),
        4,
        "two timeouts, budget marker and GET: {lines:?}"
    );
}

#[test]
fn bridge_output_caps_never_forward_an_oversized_chunk() {
    let upstream = FakeUpstream::start(UpstreamMode::Sse(vec![vec![b'x'; 65536]]));
    for cap in ["--max-out", "--max-total-out"] {
        let tmp = TempDir::new("bridge-out-cap");
        let sock = tmp.path().join("b.sock");
        let (_child, _ready) = spawn_bridge(&sock, &upstream.url(), "", &[cap, "17"], b"secret\n");
        let body = br#"{"model":"agent-local"}"#;
        let mut req = format!(
            "POST /v1/chat/completions HTTP/1.0\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(body);
        let (status, _, response) = unix_request(&sock, &req);
        assert_eq!(status, 200);
        assert_eq!(response, vec![b'x'; 17], "{cap} overshot");
        let (status, _, _) = unix_request(&sock, &req);
        assert_eq!(status, 403, "output cap must latch forwarding closed");
    }
}

#[test]
fn bridge_refusal_rules_and_reject_budget() {
    let tmp = TempDir::new("lmloop-bridge-refuse");
    let sock = tmp.path().join("b.sock");
    let log_path = tmp.path().join("b.log");

    let upstream = FakeUpstream::start(UpstreamMode::Error(
        500,
        "SECRET_UPSTREAM_STACK_TRACE".into(),
    ));
    let (_guard, _r_fd) = spawn_bridge(
        &sock,
        &upstream.url(),
        log_path.to_str().unwrap(),
        &["--block-aux", "--max-body", "256", "--max-rejects", "5"],
        b"secret\n",
    );

    let post_json = |path: &str, val: Value| -> (u16, Value) {
        let b = serde_json::to_vec(&val).unwrap();
        let mut raw = format!(
            "POST {path} HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            b.len()
        )
        .into_bytes();
        raw.extend_from_slice(&b);
        let (st, _, resp) = unix_request(&sock, &raw);
        (st, serde_json::from_slice(&resp).unwrap())
    };

    // 1. Model mismatch -> 403
    let (st, body) = post_json(
        "/v1/chat/completions",
        json!({"model": "other-model", "tools": [{"name": "t"}]}),
    );
    assert_eq!(st, 403);
    assert_eq!(body["error"], "model not allowed");

    // 2. Wrong path -> 403
    let (st, body) = post_json(
        "/v1/embeddings",
        json!({"model": "agent-local", "tools": [{"name": "t"}]}),
    );
    assert_eq!(st, 403);
    assert_eq!(body["error"], "path not allowed");

    // 3. Aux request blocked -> 403
    let (st, body) = post_json(
        "/v1/chat/completions",
        json!({"model": "agent-local", "messages": [{"role": "user", "content": "title"}]}),
    );
    assert_eq!(st, 403);
    assert_eq!(body["error"], "auxiliary request blocked");

    // 4. Oversize body -> 413
    let big = "x".repeat(300);
    let (st, body) = post_json(
        "/v1/chat/completions",
        json!({"model": "agent-local", "tools": [{"name": "t"}], "pad": big}),
    );
    assert_eq!(st, 413);
    assert_eq!(body["error"], "body too large");

    // 5. Upstream 500 -> 500 with generic message, no upstream body leaked (5th reject trips budget!)
    let (st, body) = post_json(
        "/v1/chat/completions",
        json!({"model": "agent-local", "tools": [{"name": "t"}]}),
    );
    assert_eq!(st, 500);
    assert_eq!(body["error"], "upstream error");

    // 6. Reject budget exhausted -> bridge closes new connections unread
    let mut stream = UnixStream::connect(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let _ = stream.write_all(b"POST /v1/chat/completions HTTP/1.0\r\nContent-Length: 2\r\n\r\n{}");
    let mut extra = Vec::new();
    let n = stream.read_to_end(&mut extra).unwrap_or(0);
    assert_eq!(n, 0, "expected closed unread connection, got {extra:?}");

    let log_text = fs::read_to_string(&log_path).unwrap();
    assert!(log_text.contains("\"closed\":\"reject budget\""));
    assert!(!log_text.contains("SECRET_UPSTREAM_STACK_TRACE"));
}
