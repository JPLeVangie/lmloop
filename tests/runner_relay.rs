//! Integration tests for `lmloop runner relay`.

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_lmloop");

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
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
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn connect_with_retry(port: u16) -> TcpStream {
    for _ in 0..50 {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", port)) {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
            return s;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("relay did not start listening on 127.0.0.1:{port}");
}

#[test]
fn relay_forwards_bidirectionally_and_enforces_four_conn_cap() {
    let tmp = TempDir::new("lmloop-relay-fwd");
    let sock = tmp.path().join("upstream.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv = thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 64];
                    if let Ok(n) = stream.read(&mut buf) {
                        if &buf[..n] == b"ping" {
                            let _ = stream.write_all(b"pong");
                            let _ = stream.flush();
                        } else if &buf[..n] == b"hold" {
                            held.push(stream);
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

    let port = free_port();
    let _relay = ChildGuard::new(
        Command::new(BIN)
            .args(["runner", "relay", sock.to_str().unwrap(), &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    // Bidirectional forwarding
    let mut c = connect_with_retry(port);
    c.write_all(b"ping").unwrap();
    let mut reply = [0u8; 16];
    let n = c.read(&mut reply).unwrap();
    assert_eq!(&reply[..n], b"pong");
    drop(c);

    // 4-connection cap: 5th connection is closed unread
    let mut held_clients = Vec::new();
    for _ in 0..4 {
        let mut s = connect_with_retry(port);
        s.write_all(b"hold").unwrap();
        held_clients.push(s);
    }
    // Give accept_loop a moment to settle all 4 slots
    thread::sleep(Duration::from_millis(50));
    let mut fifth = TcpStream::connect(("127.0.0.1", port)).unwrap();
    fifth
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut extra = Vec::new();
    let n = fifth.read_to_end(&mut extra).unwrap_or(0);
    assert_eq!(
        n, 0,
        "5th connection should be closed unread, got {extra:?}"
    );

    stop.store(true, Ordering::Relaxed);
    drop(held_clients);
    let _ = srv.join();
}

#[test]
fn relay_propagates_half_close_in_both_directions() {
    let tmp = TempDir::new("lmloop-relay-half");
    let sock = tmp.path().join("half.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut req = Vec::new();
        stream.read_to_end(&mut req).unwrap();
        assert_eq!(req, b"hello-half-close");
        stream.write_all(b"world-after-eof").unwrap();
        let _ = stream.shutdown(Shutdown::Write);
    });

    let port = free_port();
    let _relay = ChildGuard::new(
        Command::new(BIN)
            .args(["runner", "relay", sock.to_str().unwrap(), &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let mut c = connect_with_retry(port);
    c.write_all(b"hello-half-close").unwrap();
    c.shutdown(Shutdown::Write).unwrap();

    let mut resp = Vec::new();
    c.read_to_end(&mut resp).unwrap();
    assert_eq!(resp, b"world-after-eof");
    srv.join().unwrap();
}

#[test]
fn relay_binds_before_spawning_and_preserves_exit_and_signal_status() {
    let tmp = TempDir::new("lmloop-relay-cmd");
    let sock = tmp.path().join("unused.sock");

    // 1. Bind failure prevents worker spawn
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let busy_port = occupied.local_addr().unwrap().port();
    let marker = tmp.path().join("spawned");
    let out = Command::new(BIN)
        .args([
            "runner",
            "relay",
            sock.to_str().unwrap(),
            &busy_port.to_string(),
            "--",
            "touch",
            marker.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected bind failure");
    assert!(!marker.exists(), "worker must not spawn when bind fails");
    drop(occupied);

    // 2. Normal exit code preserved
    let port = free_port();
    let out = Command::new(BIN)
        .args([
            "runner",
            "relay",
            sock.to_str().unwrap(),
            &port.to_string(),
            "--",
            "sh",
            "-c",
            "exit 42",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42));

    // 3. Signal status preserved as 128 + sig (SIGTERM = 15 -> 143)
    let port = free_port();
    let out = Command::new(BIN)
        .args([
            "runner",
            "relay",
            sock.to_str().unwrap(),
            &port.to_string(),
            "--",
            "sh",
            "-c",
            "kill -TERM $$",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(143));
}
