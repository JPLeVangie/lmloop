//! Contract tests for `lmloop::edge` (`src/edge/mod.rs` and `oidc.rs`),
//! ported from the retired Python `gateway.py`.
//!
//! No network beyond 127.0.0.1, no live service, works under both `umask 077` and `umask 022`.

#[path = "common/mod.rs"]
mod common;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use common::{git_in, init_git, mkdir_private, scratch_dir, write_private};
use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use lmloop::edge::oidc::{Oidc, OidcMetadata, SessionClaims};
use lmloop::edge::{
    Args, Config, DeviceTokens, LAUNCH_TIMEOUT, MAX_BODY, MAX_OBJECTIVE_BYTES, MAX_UPSTREAM,
    OIDC_COOKIE, REQUEST_DEADLINE, RouteKind, SESSION_COOKIE, build_with_env, derive_key,
    launch_reply, serve_listener,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

const ORIGIN: &str = "https://preview.example.test";
const HOST: &str = "preview.example.test";
const SECRET: &str = "Sess-Secret-0123456789-abcdefghijklmnop";
const DEVICE: &str = "Fx-device-token-0123456789-QRSTUVWX";
const DEVICE2: &str = "Fx-other-device-9876543210-ZYXWVUTS";
const OPERATOR: &str = "op-sub-1";
const STRANGER: &str = "someone-else";
const REV: &str = "0123456789abcdef0123456789abcdef";

const TEST_RSA_PEM: &str = include_str!("fixtures/test-rsa.pem");
const TEST_RSA_N_B64: &str = "y6EunTZCe-Oo8Rzg0oqjxyHn9cTLHfcGxWJnxwbKjnGWyka8KzTnzF3zp-wAKaIlPJsM6CUAeTILlNdv6QaaBgo5IHP561yvqvu9ZbqP02wHjCT-8ORhf67hzPmW2o8tEMDtE7Va4z8fjnY4rKwYgUEV1BQcgL4NqIR6-MGkaV4rsEuzhhCsysXaiWIlYVDLmCNNjTmXoyRM-IDUCwU5ORHCpvrM1FzPPI99iprDNB_IFenNyjgl3CLsahnaEAU084DFyMb_OCGV17mnc8HSUwD6O_pht-Ad6LFcr7OtKNUJhIGZO7wtXJwyV0_dvKVx5pi4bMU8JDt0Uuc47LchGw";
const TEST_RSA_E_B64: &str = "AQAB";

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn basic_auth() -> String {
    format!("Basic {}", BASE64.encode(b"be-user:be-pass"))
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct RecordedReq {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct MockRoute {
    status: u16,
    ctype: String,
    body: Vec<u8>,
    extra: Vec<(String, String)>,
    delay: Duration,
}

impl MockRoute {
    fn json(status: u16, body: &[u8]) -> Self {
        Self {
            status,
            ctype: "application/json".into(),
            body: body.to_vec(),
            extra: Vec::new(),
            delay: Duration::ZERO,
        }
    }

    fn with_ctype(status: u16, ctype: &str, body: &[u8]) -> Self {
        Self {
            status,
            ctype: ctype.into(),
            body: body.to_vec(),
            extra: Vec::new(),
            delay: Duration::ZERO,
        }
    }

    fn with_extra(mut self, k: &str, v: &str) -> Self {
        self.extra.push((k.into(), v.into()));
        self
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

#[derive(Default)]
struct BackendState {
    routes: HashMap<(String, String), MockRoute>,
    seen: Vec<RecordedReq>,
}

#[allow(dead_code)]
struct EdgeHarness {
    rt: Runtime,
    edge_port: u16,
    backend_port: u16,
    cfg: Arc<Config>,
    oidc: Arc<Oidc>,
    backend: Arc<Mutex<BackendState>>,
    _edge_task: JoinHandle<()>,
    _backend_task: Option<JoinHandle<()>>,
}

impl EdgeHarness {
    fn new() -> Self {
        Self::with_limits(
            16,
            Duration::from_secs(30),
            "https://issuer.example.test",
            true,
        )
    }

    fn with_limits(
        max_inflight: usize,
        deadline: Duration,
        issuer: &str,
        test_issuer: bool,
    ) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let backend = Arc::new(Mutex::new(BackendState::default()));
        let b_clone = Arc::clone(&backend);

        let (backend_port, backend_task) = rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let state = Arc::clone(&b_clone);
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let state = Arc::clone(&state);
                            async move {
                                let method = req.method().to_string();
                                let path = req.uri().to_string();
                                let headers: Vec<(String, String)> = req
                                    .headers()
                                    .iter()
                                    .map(|(k, v)| {
                                        (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned())
                                    })
                                    .collect();
                                let body = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|c| c.to_bytes().to_vec())
                                    .unwrap_or_default();
                                let route = {
                                    let mut guard = state.lock().unwrap();
                                    guard.seen.push(RecordedReq {
                                        method: method.clone(),
                                        path: path.clone(),
                                        headers,
                                        body,
                                    });
                                    guard.routes.get(&(method, path)).cloned()
                                };
                                let route = route.unwrap_or_else(|| {
                                    MockRoute::json(404, br#"{"error":{"kind":"no_run"}}"#)
                                });
                                if !route.delay.is_zero() {
                                    tokio::time::sleep(route.delay).await;
                                }
                                let mut builder = Response::builder()
                                    .status(route.status)
                                    .header("Content-Type", route.ctype);
                                for (k, v) in route.extra {
                                    builder = builder.header(k, v);
                                }
                                Ok::<_, std::convert::Infallible>(
                                    builder.body(Full::new(Bytes::from(route.body))).unwrap(),
                                )
                            }
                        });
                        let _ = http1::Builder::new()
                            .keep_alive(false)
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            (port, task)
        });

        Self::with_backend_port(
            rt,
            backend_port,
            Some(backend_task),
            backend,
            max_inflight,
            deadline,
            issuer,
            test_issuer,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_backend_port(
        rt: Runtime,
        backend_port: u16,
        backend_task: Option<JoinHandle<()>>,
        backend: Arc<Mutex<BackendState>>,
        max_inflight: usize,
        deadline: Duration,
        issuer: &str,
        test_issuer: bool,
    ) -> Self {
        let mut subs = HashSet::new();
        subs.insert(OPERATOR.to_owned());
        let mut cfg = Config::new(ORIGIN.to_owned(), backend_port, basic_auth(), subs);
        cfg.max_inflight = max_inflight;
        cfg.deadline = deadline;
        let cfg = Arc::new(cfg);

        let key = derive_key(SECRET);
        let oidc = if test_issuer {
            Oidc::with_test_issuer(issuer, "cid", "csecret", ORIGIN, &key, 1).unwrap()
        } else {
            Oidc::new(issuer, "cid", "csecret", ORIGIN, &key, 1).unwrap()
        };
        let oidc = Arc::new(oidc);
        let devices = Arc::new(DeviceTokens::new(vec![(
            "android".to_owned(),
            DEVICE.to_owned(),
        )]));

        let cfg_c = Arc::clone(&cfg);
        let oidc_c = Arc::clone(&oidc);
        let dev_c = Arc::clone(&devices);
        let (edge_port, edge_task) = rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let task = tokio::spawn(async move {
                let _ = serve_listener(listener, cfg_c, oidc_c, dev_c).await;
            });
            (port, task)
        });

        Self {
            rt,
            edge_port,
            backend_port,
            cfg,
            oidc,
            backend,
            _edge_task: edge_task,
            _backend_task: backend_task,
        }
    }

    fn set_route(&self, method: &str, path: &str, route: MockRoute) {
        self.backend
            .lock()
            .unwrap()
            .routes
            .insert((method.to_owned(), path.to_owned()), route);
    }

    fn seen(&self) -> Vec<RecordedReq> {
        self.backend.lock().unwrap().seen.clone()
    }

    fn cookie_for(&self, sub: &str, csrf: &str, exp: Option<f64>) -> String {
        let claims = SessionClaims {
            sub: sub.to_owned(),
            name: "Op".to_owned(),
            email: String::new(),
            csrf: csrf.to_owned(),
            exp: exp.unwrap_or_else(|| now_secs() + 300.0),
        };
        let val = self.oidc.sign(&claims).unwrap();
        format!("{SESSION_COOKIE}={val}")
    }

    fn session_headers(&self) -> Vec<(String, String)> {
        vec![(
            "Cookie".into(),
            self.cookie_for(OPERATOR, "csrf-token-value-123", None),
        )]
    }

    fn post_headers(&self) -> Vec<(String, String)> {
        vec![
            (
                "Cookie".into(),
                self.cookie_for(OPERATOR, "csrf-token-value-123", None),
            ),
            ("Origin".into(), ORIGIN.into()),
            ("X-CSRF-Token".into(), "csrf-token-value-123".into()),
            ("Content-Type".into(), "application/json".into()),
        ]
    }

    fn call(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> HttpReply {
        let owned: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self.call_owned(method, path, &owned, body, Some(HOST))
    }

    fn call_owned(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: &[u8],
        host: Option<&str>,
    ) -> HttpReply {
        let mut raw = Vec::new();
        raw.extend_from_slice(format!("{method} {path} HTTP/1.1\r\n").as_bytes());
        if let Some(h) = host {
            raw.extend_from_slice(format!("Host: {h}\r\n").as_bytes());
        }
        for (k, v) in headers {
            raw.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        if !body.is_empty() || method == "POST" {
            raw.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        }
        raw.extend_from_slice(b"Connection: close\r\n\r\n");
        raw.extend_from_slice(body);
        raw_http_exchange(self.edge_port, &raw)
    }

    fn raw(&self, bytes: &[u8]) -> u16 {
        raw_http_exchange(self.edge_port, bytes).status
    }
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        let low = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == low)
            .map(|(_, v)| v.as_str())
    }

    fn headers_all(&self, name: &str) -> Vec<&str> {
        let low = name.to_ascii_lowercase();
        self.headers
            .iter()
            .filter(|(k, _)| k.to_ascii_lowercase() == low)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "invalid json ({e}): {}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

fn raw_http_exchange_inner(port: u16, raw: &[u8], shutdown_write: bool) -> HttpReply {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // Launch and follow-up requests spawn a worker and wait up to LAUNCH_TIMEOUT (30s)
    // for run publication; under parallel test load 10s can flake with WouldBlock.
    s.set_read_timeout(Some(Duration::from_secs(35))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(raw).unwrap();
    if shutdown_write {
        let _ = s.shutdown(Shutdown::Write);
    }
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    parse_http_response(&buf)
}

fn raw_http_exchange(port: u16, raw: &[u8]) -> HttpReply {
    raw_http_exchange_inner(port, raw, false)
}

fn raw_http_exchange_eof(port: u16, raw: &[u8]) -> HttpReply {
    raw_http_exchange_inner(port, raw, true)
}

fn parse_http_response(raw: &[u8]) -> HttpReply {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no header terminator in {:?}", String::from_utf8_lossy(raw)));
    let head = std::str::from_utf8(&raw[..sep]).unwrap();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let body = raw[sep + 4..].to_vec();
    HttpReply {
        status,
        headers,
        body,
    }
}

fn typed_kind(r: &HttpReply) -> String {
    let v = r.json();
    let obj = v["error"]
        .as_object()
        .unwrap_or_else(|| panic!("no error obj: {v}"));
    assert_eq!(obj.len(), 2, "unexpected error keys: {v}");
    assert!(obj["message"].is_string(), "missing message: {v}");
    obj["kind"].as_str().unwrap().to_owned()
}

// ============================================================================
// TestReads (11 tests)
// ============================================================================

#[test]
fn test_reads_health_is_fixed_and_never_contacts_backend() {
    let h = EdgeHarness::new();
    let r = h.call("GET", "/health", &[], b"");
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json(),
        json!({"status": "ok", "auth": "oidc", "oidc": true, "read_only": true})
    );
    assert!(h.seen().is_empty());
    for k in [
        "Cache-Control",
        "X-Content-Type-Options",
        "X-Frame-Options",
        "Content-Security-Policy",
        "Referrer-Policy",
    ] {
        assert!(r.header(k).is_some(), "missing header {k}");
    }
    assert_eq!(r.header("Cache-Control"), Some("no-store"));
}

#[test]
fn test_reads_foreign_or_missing_host_is_refused() {
    let h = EdgeHarness::new();
    let local_host = format!("127.0.0.1:{}", h.edge_port);
    for host in [Some("evil.example"), Some(local_host.as_str()), None] {
        let r = h.call_owned("GET", "/health", &[], b"", host);
        assert_eq!(r.status, 421, "host={host:?}");
    }
}

#[test]
fn test_reads_anonymous_is_denied_without_touching_backend() {
    let h = EdgeHarness::new();
    for p in [
        "/api/config",
        "/api/runs",
        "/api/runs/lmloop/r1",
        "/api/runs/r1",
        "/api/runs/r1/logs/x.log",
        "/app.js",
        "/app.css",
    ] {
        assert_eq!(h.call("GET", p, &[], b"").status, 401, "{p}");
    }
    let r = h.call("GET", "/", &[], b"");
    assert_eq!(r.status, 302);
    assert_eq!(r.header("Location"), Some("/login"));
    assert!(h.seen().is_empty());
}

#[test]
fn test_reads_forged_tampered_expired_and_foreign_sessions_are_denied() {
    let h = EdgeHarness::new();
    let good = h.cookie_for(OPERATOR, "csrf-token-value-123", None);
    let tampered = format!("{}AAA", &good[..good.len() - 3]);
    let legacy = format!("lmloop_session={}", good.split_once('=').unwrap().1);
    let expired = h.cookie_for(OPERATOR, "csrf-token-value-123", Some(now_secs() - 5.0));
    let stranger = h.cookie_for(STRANGER, "csrf-token-value-123", None);
    let empty_sub = h.cookie_for("", "csrf-token-value-123", None);
    for cookie in [
        tampered,
        format!("{SESSION_COOKIE}=x.y"),
        legacy,
        expired,
        stranger,
        empty_sub,
        "\x01garbage; ;;=".to_owned(),
    ] {
        let r = h.call("GET", "/api/runs", &[("Cookie", &cookie)], b"");
        assert!(
            r.status == 401 || r.status == 400,
            "cookie={cookie:?} got {}",
            r.status
        );
    }
    assert!(h.seen().is_empty());
}

#[test]
fn test_reads_allowlist_is_checked_on_every_request() {
    let h = EdgeHarness::new();
    h.set_route("GET", "/api/runs", MockRoute::json(200, br#"{"runs":[]}"#));
    let sh = h.session_headers();
    assert_eq!(
        h.call_owned("GET", "/api/runs", &sh, b"", Some(HOST))
            .status,
        200
    );
    {
        let mut guard = h.cfg.subs.write().unwrap();
        guard.clear();
        guard.insert("someone-new".into());
    }
    assert_eq!(
        h.call_owned("GET", "/api/runs", &sh, b"", Some(HOST))
            .status,
        401
    );
}

#[test]
fn test_reads_session_reads_and_config_shape() {
    let h = EdgeHarness::new();
    h.set_route(
        "GET",
        "/api/config",
        MockRoute::json(200, br#"{"poll_seconds":5.0,"read_only":false}"#),
    );
    h.set_route("GET", "/api/runs", MockRoute::json(200, br#"{"runs":[]}"#));
    h.set_route(
        "GET",
        "/api/runs/lmloop/r1",
        MockRoute::json(200, br#"{"route_id":"r1"}"#),
    );
    h.set_route(
        "GET",
        "/api/runs/r1",
        MockRoute::json(200, br#"{"summary":{}}"#),
    );
    h.set_route(
        "GET",
        "/api/runs/r1/logs/gate.log?bytes=100",
        MockRoute::json(200, br#"{"text":""}"#),
    );
    h.set_route(
        "GET",
        "/api/runs/r1/logs/gate.log",
        MockRoute::json(200, br#"{"text":""}"#),
    );
    h.set_route(
        "GET",
        "/app.js",
        MockRoute::with_ctype(200, "text/javascript; charset=utf-8", b"//js"),
    );

    let sh = h.session_headers();
    let r = h.call_owned("GET", "/api/config", &sh, b"", Some(HOST));
    assert_eq!(r.status, 200);
    let cfg = r.json();
    assert_eq!(cfg["read_only"], false);
    assert_eq!(cfg["csrf"], "csrf-token-value-123");
    assert_eq!(cfg["poll_seconds"], 5.0);

    for p in [
        "/api/runs",
        "/api/runs/lmloop/r1",
        "/api/runs/r1",
        "/api/runs/r1/logs/gate.log",
        "/api/runs/r1/logs/gate.log?bytes=100",
        "/app.js",
    ] {
        assert_eq!(
            h.call_owned("GET", p, &sh, b"", Some(HOST)).status,
            200,
            "{p}"
        );
    }
}

#[test]
fn test_reads_bearer_is_read_only_and_limited_to_android_reads() {
    let h = EdgeHarness::new();
    h.set_route(
        "GET",
        "/api/config",
        MockRoute::json(200, br#"{"poll_seconds":5.0,"read_only":false}"#),
    );
    h.set_route("GET", "/api/runs", MockRoute::json(200, br#"{"runs":[]}"#));
    h.set_route("GET", "/api/runs/lmloop/r1", MockRoute::json(200, b"{}"));

    let auth = format!("Bearer {DEVICE}");
    let bh = [("Authorization", auth.as_str())];
    let r = h.call("GET", "/api/config", &bh, b"");
    assert_eq!(r.status, 200);
    let cfg = r.json();
    assert_eq!(cfg["read_only"], true);
    assert_eq!(cfg["csrf"], "disabled");

    for p in ["/api/runs", "/api/runs/lmloop/r1"] {
        assert_eq!(h.call("GET", p, &bh, b"").status, 200, "{p}");
    }
    for p in ["/api/runs/r1", "/api/runs/r1/logs/x.log", "/app.js", "/"] {
        let s = h.call("GET", p, &bh, b"").status;
        assert!(s == 401 || s == 302, "{p} -> {s}");
    }
    let bad_dev = format!("Bearer {DEVICE}x");
    assert_eq!(
        h.call("GET", "/api/runs", &[("Authorization", &bad_dev)], b"")
            .status,
        401
    );
    assert_eq!(
        h.call(
            "GET",
            "/api/runs",
            &[("Authorization", "Bearer be-pass")],
            b""
        )
        .status,
        401
    );
    let basic = basic_auth();
    assert_eq!(
        h.call("GET", "/api/runs", &[("Authorization", &basic)], b"")
            .status,
        401
    );
    let long_bearer = format!("Bearer {}", "A".repeat(600));
    let lower_bearer = format!("bearer {DEVICE}");
    let double_space = format!("Bearer  {DEVICE}");
    for bad in [
        "Bearer",
        "Bearer ",
        lower_bearer.as_str(),
        double_space.as_str(),
        long_bearer.as_str(),
    ] {
        assert_eq!(
            h.call("GET", "/api/runs", &[("Authorization", bad)], b"")
                .status,
            401,
            "{bad}"
        );
    }
}

#[test]
fn test_reads_target_grammar_is_closed() {
    let h = EdgeHarness::new();
    let sh = h.session_headers();
    let long_id = format!("/api/runs/{}", "a".repeat(65));
    let very_long = format!("/{}", "a".repeat(3000));
    let bad_paths = [
        "/api/runs?x=1",
        "/api/runs?",
        "/api/config?a=b",
        "/api/runs/r1?x=1",
        "/api/runs/r1/logs/x.log?bytes=0",
        "/api/runs/r1/logs/x.log?bytes=65537",
        "/api/runs/r1/logs/x.log?bytes=1&x=2",
        "/api/runs/r1/logs/x.log?bytes=-1",
        "/api/runs/r1/logs/x.log?bytes=1&bytes=2",
        "/api/runs/../x",
        "/api/runs/%2e%2e/x",
        "/api/runs/r1/logs/..%2fx",
        "/api/runs/r1/logs/.hidden",
        "/api/runs/r1/logs/",
        "/api/runs/-r/x",
        long_id.as_str(),
        "/api/runs/lmloop/r1/extra",
        "/api/runs/other/r1/extra",
        "/api/models",
        "/api/projects",
        "/static/app.js",
        "/logout?x=1",
        "/login?x=1",
        "/index.html",
        "//api/runs",
        "/api//runs",
        "/api/runs/",
        "/health?x=1",
        "/login/start?x=1",
        "/api/runs/r1/events",
        "/api/runs/r1/preview",
        very_long.as_str(),
        "/app.js?v=1",
        "/?x=1",
    ];
    for p in bad_paths {
        let s = h.call_owned("GET", p, &sh, b"", Some(HOST)).status;
        assert!(s == 404 || s == 400, "{p} -> {s}");
    }
    assert_eq!(h.call("GET", "/health?x=1", &[], b"").status, 404);
    assert!(h.seen().is_empty());
}

#[test]
fn test_reads_methods_other_than_get_and_post_are_refused() {
    let h = EdgeHarness::new();
    let ph = h.post_headers();
    for m in ["PUT", "PATCH", "DELETE", "OPTIONS", "HEAD"] {
        let r = h.call_owned(m, "/api/runs", &ph, b"", Some(HOST));
        assert_eq!(r.status, 405, "{m}");
    }
    assert!(h.seen().is_empty());
    assert_eq!(h.call("POST", "/health", &[], b"").status, 404);
    assert!(h.seen().is_empty());
}

#[test]
fn test_reads_upstream_request_is_rebuilt_not_relayed() {
    let h = EdgeHarness::new();
    h.set_route("GET", "/api/runs", MockRoute::json(200, br#"{"runs":[]}"#));
    let mut headers = h.session_headers();
    for (k, v) in [
        ("X-Forwarded-User", "root"),
        ("Forwarded", "for=1.1.1.1"),
        ("Origin", "https://evil.example"),
        ("Referer", "https://evil.example/"),
        ("X-Forwarded-For", "1.2.3.4"),
        ("Range", "bytes=0-1"),
        ("Accept-Encoding", "gzip"),
        ("X-Real-Ip", "9.9.9.9"),
        ("Proxy-Authorization", "x"),
        ("Upgrade", "websocket"),
        ("Accept", "text/evil"),
    ] {
        headers.push((k.into(), v.into()));
    }
    let r = h.call_owned("GET", "/api/runs", &headers, b"", Some(HOST));
    assert_eq!(r.status, 200);
    let seen = h.seen();
    let req = seen.last().unwrap();
    assert_eq!(req.path, "/api/runs");
    let map: HashMap<String, String> = req
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    assert_eq!(
        map.get("host").map(String::as_str),
        Some(format!("127.0.0.1:{}", h.backend_port).as_str())
    );
    assert_eq!(
        map.get("authorization").map(String::as_str),
        Some(basic_auth().as_str())
    );
    assert_eq!(
        map.get("accept").map(String::as_str),
        Some("application/json")
    );
    for k in map.keys() {
        assert!(
            matches!(
                k.as_str(),
                "host" | "authorization" | "accept" | "accept-encoding"
            ),
            "unexpected relayed header: {k}"
        );
    }
}

#[test]
fn test_reads_upstream_redirect_oversize_wrong_type_and_error_are_502() {
    let h = EdgeHarness::new();
    let sh = h.session_headers();
    let oversize = vec![b'x'; MAX_UPSTREAM + 10];
    let routes = [
        MockRoute::json(302, b"").with_extra("Location", "http://127.0.0.1:9/"),
        MockRoute::with_ctype(200, "text/html", b"<html>"),
        MockRoute::json(200, &oversize),
        MockRoute::json(500, br#"{"secret":"/home/x"}"#),
        MockRoute::json(401, b"{}").with_extra("WWW-Authenticate", "Basic"),
    ];
    for route in routes {
        h.set_route("GET", "/api/runs", route);
        let r = h.call_owned("GET", "/api/runs", &sh, b"", Some(HOST));
        assert_eq!(r.status, 502);
        assert_eq!(r.json(), json!({"error": "upstream_error"}));
        assert!(r.header("Location").is_none());
        assert!(r.header("WWW-Authenticate").is_none());
    }
    assert_eq!(h.seen().len(), 5);

    // Dead backend port -> 502
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    *h.cfg.backend_port.write().unwrap() = dead_port;
    let r = h.call_owned("GET", "/api/runs", &sh, b"", Some(HOST));
    assert_eq!(r.status, 502);
}

// ============================================================================
// TestFraming (7 tests)
// ============================================================================

#[test]
fn test_framing_duplicate_singleton_headers_rejected() {
    let h = EdgeHarness::new();
    let base = format!("GET /api/runs HTTP/1.1\r\nHost: {HOST}\r\n");
    assert_eq!(h.raw(format!("{base}Host: {HOST}\r\n\r\n").as_bytes()), 400);
    assert_eq!(
        h.raw(format!("{base}Cookie: a=1\r\nCookie: b=2\r\n\r\n").as_bytes()),
        400
    );
    assert_eq!(
        h.raw(
            format!("{base}Authorization: Bearer a\r\nAuthorization: Bearer b\r\n\r\n").as_bytes()
        ),
        400
    );
    assert_eq!(
        h.raw(
            format!("POST /api/runs/r1/control HTTP/1.1\r\nHost: {HOST}\r\nOrigin: {ORIGIN}\r\nOrigin: {ORIGIN}\r\n\r\n")
                .as_bytes()
        ),
        400
    );
    assert!(h.seen().is_empty());
}

#[test]
fn test_framing_transfer_encoding_rejected() {
    let h = EdgeHarness::new();
    let raw = format!(
        "GET /api/runs HTTP/1.1\r\nHost: {HOST}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    assert_eq!(h.raw(raw.as_bytes()), 400);
    assert!(h.seen().is_empty());
}

#[test]
fn test_framing_content_length_grammar_and_413() {
    let h = EdgeHarness::new();
    assert_eq!(
        h.raw(
            format!("GET /api/runs HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 4\r\n\r\nabcd")
                .as_bytes()
        ),
        400
    );
    let post = format!("POST /api/runs/r1/control HTTP/1.1\r\nHost: {HOST}\r\n");
    assert_eq!(
        h.raw(format!("{post}Content-Length: abc\r\n\r\n").as_bytes()),
        400
    );
    assert_eq!(
        h.raw(format!("{post}Content-Length: -1\r\n\r\n").as_bytes()),
        400
    );
    assert_eq!(
        h.raw(format!("{post}Content-Length: 1\r\nContent-Length: 1\r\n\r\n{{").as_bytes()),
        400
    );
    assert_eq!(
        h.raw(format!("{post}Content-Length: 999999\r\n\r\n").as_bytes()),
        413
    );
    assert_eq!(
        raw_http_exchange_eof(
            h.edge_port,
            format!("{post}Content-Length: 10\r\n\r\n{{}}").as_bytes()
        )
        .status,
        400
    );
    assert!(h.seen().is_empty());
}

#[test]
fn test_framing_raw_target_grammar_rejected() {
    let h = EdgeHarness::new();
    for bad_target in [
        "//api/runs",
        "/api/%2e%2e/runs",
        "/api\\runs",
        "/api/runs#frag",
        "/api/runs?",
    ] {
        let raw = format!("GET {bad_target} HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
        let s = h.raw(raw.as_bytes());
        assert!(s == 400 || s == 404, "{bad_target} -> {s}");
    }
    let too_long = format!("GET /{} HTTP/1.1\r\nHost: {HOST}\r\n\r\n", "a".repeat(2100));
    assert_eq!(h.raw(too_long.as_bytes()), 400);
}

#[test]
fn test_framing_non_ascii_authorization_rejected() {
    let h = EdgeHarness::new();
    let mut raw =
        format!("GET /api/runs HTTP/1.1\r\nHost: {HOST}\r\nAuthorization: Bearer ").into_bytes();
    raw.push(0xe9);
    raw.extend_from_slice(DEVICE.as_bytes());
    raw.extend_from_slice(b"\r\n\r\n");
    assert_eq!(h.raw(&raw), 400);
}

#[test]
fn test_framing_misdirected_host_421() {
    let h = EdgeHarness::new();
    assert_eq!(
        h.raw(b"GET /health HTTP/1.1\r\nHost: evil.example\r\n\r\n"),
        421
    );
    assert_eq!(h.raw(b"GET /health HTTP/1.1\r\n\r\n"), 421);
}

#[test]
fn test_framing_http_1_0_closes_cleanly() {
    let h = EdgeHarness::new();
    let r = raw_http_exchange(
        h.edge_port,
        format!("GET /health HTTP/1.0\r\nHost: {HOST}\r\n\r\n").as_bytes(),
    );
    assert_eq!(r.status, 200);
}

// ============================================================================
// TestDeadlineAndSessions (3 tests)
// ============================================================================

#[test]
fn test_deadline_max_inflight_saturation_and_slow_drip_client() {
    let h = EdgeHarness::with_limits(
        2,
        Duration::from_millis(900),
        "https://issuer.example.test",
        true,
    );
    let started = Instant::now();
    let mut conns = Vec::new();
    for _ in 0..2 {
        let mut s = TcpStream::connect(("127.0.0.1", h.edge_port)).unwrap();
        s.write_all(format!("GET /health HTTP/1.1\r\nHost: {HOST}\r\n").as_bytes())
            .unwrap();
        conns.push(s);
    }
    std::thread::sleep(Duration::from_millis(150));

    // 3rd connection is immediately refused with 503 {"error":"busy"}
    let mut s3 = TcpStream::connect(("127.0.0.1", h.edge_port)).unwrap();
    s3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = Vec::new();
    s3.read_to_end(&mut buf).unwrap();
    let head = std::str::from_utf8(&buf).unwrap();
    assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    assert!(head.contains(r#"{"error":"busy"}"#), "{head}");
    drop(s3);

    // Wait for the 900ms deadline to cut off the slow-drip connections
    for mut s in conns {
        for _ in 0..20 {
            if s.write_all(b"X").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }
    assert!(started.elapsed() < Duration::from_secs(4));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(h.call("GET", "/health", &[], b"").status, 200);
}

#[test]
fn test_deadline_slow_upstream_is_cut_off_and_frees_slot() {
    let h = EdgeHarness::with_limits(
        1,
        Duration::from_millis(700),
        "https://issuer.example.test",
        true,
    );
    h.set_route(
        "GET",
        "/api/runs",
        MockRoute::json(200, br#"{"runs":[]}"#).with_delay(Duration::from_secs(3)),
    );
    let sh = h.session_headers();
    let started = Instant::now();
    let mut s = TcpStream::connect(("127.0.0.1", h.edge_port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let req = format!(
        "GET /api/runs HTTP/1.1\r\nHost: {HOST}\r\nCookie: {}\r\nConnection: close\r\n\r\n",
        sh[0].1
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    assert!(started.elapsed() < Duration::from_secs(2));
    // Slot is freed
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.call("GET", "/health", &[], b"").status, 200);
}

#[test]
fn test_session_lifetime_is_capped_even_for_validly_signed_cookie() {
    let h = EdgeHarness::new();
    h.set_route("GET", "/api/runs", MockRoute::json(200, br#"{"runs":[]}"#));
    let sh = h.session_headers();
    assert_eq!(
        h.call_owned("GET", "/api/runs", &sh, b"", Some(HOST))
            .status,
        200
    );

    let long_lived = h.cookie_for(
        OPERATOR,
        "csrf-token-value-123",
        Some(now_secs() + 30.0 * 86400.0),
    );
    assert_eq!(
        h.call("GET", "/api/runs", &[("Cookie", &long_lived)], b"")
            .status,
        401
    );
    let inf_cookie = h.cookie_for(OPERATOR, "csrf-token-value-123", Some(f64::INFINITY));
    assert_eq!(
        h.call("GET", "/api/runs", &[("Cookie", &inf_cookie)], b"")
            .status,
        401
    );
}

// ============================================================================
// TestWrites (9 tests)
// ============================================================================

#[test]
fn test_writes_plan_decision_forwards_valid_and_fails_closed() {
    let h = EdgeHarness::new();
    let p = "/api/runs/r1/plan-decision";
    h.set_route("POST", p, MockRoute::json(200, br#"{"ok":true}"#));
    let ph = h.post_headers();

    let too_long_note = format!(
        r#"{{"decision":"approve","revision":1,"note":"{}"}}"#,
        "a".repeat(2001)
    );
    let bad = [
        "{}",
        "[]",
        r#"{"decision":"approve"}"#,
        r#"{"revision":1}"#,
        r#"{"decision":"approved","revision":1}"#,
        r#"{"decision":"approve","revision":0}"#,
        r#"{"decision":"approve","revision":-1}"#,
        r#"{"decision":"approve","revision":true}"#,
        r#"{"decision":"approve","revision":1.0}"#,
        r#"{"decision":"approve","revision":"1"}"#,
        r#"{"decision":"approve","revision":4294967296}"#,
        r#"{"decision":"approve","revision":1,"x":1}"#,
        r#"{"decision":"approve","revision":1,"note":5}"#,
        r#"{"decision":"approve","revision":1,"note":null}"#,
        r#"{"decision":"edit","revision":1}"#,
        r#"{"decision":"edit","revision":1,"note":"  \n"}"#,
        r#"{"decision":"approve","revision":1,"note":"a\u0000b"}"#,
        r#"{"decision":"approve","revision":1,"note":"a\u007fb"}"#,
        r#"{"decision":"approve","revision":1,"note":"\ud800"}"#,
        too_long_note.as_str(),
        r#"{"decision":"approve","revision":1,"revision":2}"#,
    ];
    for body in bad {
        assert_eq!(
            h.call_owned("POST", p, &ph, body.as_bytes(), Some(HOST))
                .status,
            400,
            "{body}"
        );
    }
    assert_eq!(
        h.call_owned(
            "POST",
            "/api/runs/r1/plan-decision?x=1",
            &ph,
            b"{}",
            Some(HOST)
        )
        .status,
        404
    );
    assert!(h.seen().is_empty());

    let ok_note = format!("déjà\n{}", "a".repeat(1990));
    let ok_body = format!(
        " {}",
        json!({"decision": "edit", "revision": 4294967295u64, "note": ok_note})
    );
    let r = h.call_owned("POST", p, &ph, ok_body.as_bytes(), Some(HOST));
    assert_eq!(r.status, 200);
    assert_eq!(r.json(), json!({"ok": true}));
    let r2 = h.call_owned(
        "POST",
        p,
        &ph,
        br#"{"decision":"approve","revision":7}"#,
        Some(HOST),
    );
    assert_eq!(r2.status, 200);
    assert_eq!(h.seen().len(), 2);
}

#[test]
fn test_writes_every_guard_blocks_before_backend() {
    let h = EdgeHarness::new();
    let p = "/api/runs/r1/control";
    let ctl = br#"{"control":"pause"}"#;
    let base = h.post_headers();

    let without = |drop_k: &str| -> Vec<(String, String)> {
        base.iter().filter(|(k, _)| k != drop_k).cloned().collect()
    };
    let with = |k: &str, v: &str| -> Vec<(String, String)> {
        let mut out = without(k);
        out.push((k.into(), v.into()));
        out
    };

    type GuardCase<'a> = (&'a str, Vec<(String, String)>, u16);
    let cases: Vec<GuardCase<'_>> = vec![
        (
            "anonymous",
            vec![
                ("Origin".into(), ORIGIN.into()),
                ("Content-Type".into(), "application/json".into()),
                ("X-CSRF-Token".into(), "x".into()),
            ],
            401,
        ),
        (
            "bearer only",
            vec![
                ("Authorization".into(), format!("Bearer {DEVICE}")),
                ("Origin".into(), ORIGIN.into()),
                ("Content-Type".into(), "application/json".into()),
            ],
            401,
        ),
        (
            "bearer beside session",
            with("Authorization", &format!("Bearer {DEVICE}")),
            401,
        ),
        (
            "basic beside session",
            with("Authorization", &basic_auth()),
            401,
        ),
        (
            "foreign-sub session",
            with(
                "Cookie",
                &h.cookie_for(STRANGER, "csrf-token-value-123", None),
            ),
            401,
        ),
        ("no origin", without("Origin"), 403),
        (
            "foreign origin",
            with("Origin", "https://evil.example"),
            403,
        ),
        (
            "origin trailing slash",
            with("Origin", &format!("{ORIGIN}/")),
            403,
        ),
        ("origin null", with("Origin", "null"), 403),
        (
            "origin http",
            with("Origin", &format!("http://{HOST}")),
            403,
        ),
        (
            "origin backend",
            with("Origin", &format!("http://127.0.0.1:{}", h.backend_port)),
            403,
        ),
        ("no csrf", without("X-CSRF-Token"), 403),
        (
            "wrong csrf",
            with("X-CSRF-Token", "csrf-token-value-124"),
            403,
        ),
        ("csrf disabled", with("X-CSRF-Token", "disabled"), 403),
        ("cross-site", with("Sec-Fetch-Site", "cross-site"), 403),
        ("same-site", with("Sec-Fetch-Site", "same-site"), 403),
        ("text/plain", with("Content-Type", "text/plain"), 415),
        (
            "form",
            with("Content-Type", "application/x-www-form-urlencoded"),
            415,
        ),
        ("no content type", without("Content-Type"), 415),
    ];

    for (name, hdrs, want) in cases {
        let s = h.call_owned("POST", p, &hdrs, ctl, Some(HOST)).status;
        assert_eq!(s, want, "{name}");
    }
    assert!(h.seen().is_empty());
}

#[test]
fn test_writes_body_grammar() {
    let h = EdgeHarness::new();
    let ph = h.post_headers();
    let p = "/api/runs/r1/control";
    let deep = "{".repeat(100_000);
    let long_ctl = format!(r#"{{"control":"{}"}}"#, "a".repeat(9000));
    let bad_ctl: Vec<&[u8]> = vec![
        b"",
        b"{}",
        b"[]",
        b"null",
        b"\"x\"",
        b"{",
        br#"{"control":"resume"}"#,
        br#"{"control":"PAUSE"}"#,
        br#"{"control":["pause"]}"#,
        br#"{"control":"pause","x":1}"#,
        br#"{"control":"pause","control":"stop"}"#,
        br#"{"control":"pause"} {}"#,
        b"{\"control\":\"pause\"}\xff",
        b"\xff\xfe",
        deep.as_bytes(),
        long_ctl.as_bytes(),
    ];
    for b in bad_ctl {
        let s = h.call_owned("POST", p, &ph, b, Some(HOST)).status;
        assert!(s == 400 || s == 413, "got {s}");
    }

    let d = "/api/runs/r1/decision";
    let long_note = format!(r#"{{"decision":"approved","note":"{}"}}"#, "a".repeat(2001));
    for b in [
        "{}",
        r#"{"decision":"merge"}"#,
        r#"{"decision":"approved","x":1}"#,
        r#"{"decision":"approved","note":5}"#,
        long_note.as_str(),
        r#"{"decision":"approved","decision":"changes_requested"}"#,
        r#"{"note":"x"}"#,
        r#"{"decision":"approved","note":"\ud800"}"#,
        r#"{"decision":"approved","note":"a\udfffb"}"#,
    ] {
        assert_eq!(
            h.call_owned("POST", d, &ph, b.as_bytes(), Some(HOST))
                .status,
            400,
            "{b}"
        );
    }
    assert!(h.seen().is_empty());
}

#[test]
fn test_writes_target_grammar() {
    let h = EdgeHarness::new();
    let ph = h.post_headers();
    let ctl = br#"{"control":"pause"}"#;
    for p in [
        "/api/runs/r1/resume?x=1",
        "/api/runs/r1/control?x=1",
        "/api/runs/r1/decision?x=1",
        "/api/runs/../control",
        "/api/runs/lmloop/r1/control",
        "/api/runs/r1/control/",
        "/api/runs/r%31/control",
        "/api/runs/",
        "/api/runs?x=1",
        "/api/projects",
        "/api/runs/r1/preview",
        "/api/system-prompt",
        "/api/push/subscribe",
        "/api/runs/-r1/control",
    ] {
        let s = h.call_owned("POST", p, &ph, ctl, Some(HOST)).status;
        assert!(s == 404 || s == 400, "{p} -> {s}");
    }
    assert_eq!(
        h.call_owned("POST", "/api/runs/r1/resume", &ph, ctl, Some(HOST))
            .status,
        400
    );
    assert!(h.seen().is_empty());
}

#[test]
fn test_writes_valid_writes_are_rebuilt_and_forwarded_once() {
    let h = EdgeHarness::new();
    h.set_route(
        "POST",
        "/api/runs/r1/control",
        MockRoute::json(200, br#"{"ok":true}"#),
    );
    h.set_route(
        "POST",
        "/api/runs/r1/decision",
        MockRoute::json(200, br#"{"ok":true}"#),
    );
    let mut ph = h.post_headers();
    ph.push(("Sec-Fetch-Site".into(), "same-origin".into()));
    ph.push(("X-Forwarded-User".into(), "root".into()));
    ph.push(("Referer".into(), "https://evil.example/".into()));

    let r1 = h.call_owned(
        "POST",
        "/api/runs/r1/control",
        &ph,
        br#" { "control" : "stop_now" } "#,
        Some(HOST),
    );
    assert_eq!(r1.status, 200);
    assert_eq!(r1.json(), json!({"ok": true}));

    let r2 = h.call_owned(
        "POST",
        "/api/runs/r1/decision",
        &ph,
        r#"{"decision":"changes_requested","note":"redo é"}"#.as_bytes(),
        Some(HOST),
    );
    assert_eq!(r2.status, 200);

    let r3 = h.call_owned(
        "POST",
        "/api/runs/r1/decision",
        &ph,
        br#"{"decision":"approved"}"#,
        Some(HOST),
    );
    assert_eq!(r3.status, 200);

    let seen = h.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].path, "/api/runs/r1/control");
    assert_eq!(
        serde_json::from_slice::<Value>(&seen[0].body).unwrap(),
        json!({"control": "stop_now"})
    );
    let hdrs: HashMap<String, String> = seen[0]
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    assert_eq!(
        hdrs.get("origin").map(String::as_str),
        Some(format!("http://127.0.0.1:{}", h.backend_port).as_str())
    );
    assert_eq!(
        hdrs.get("authorization").map(String::as_str),
        Some(basic_auth().as_str())
    );
    assert_eq!(
        hdrs.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&seen[1].body).unwrap(),
        json!({"decision": "changes_requested", "note": "redo é"})
    );
}

#[test]
fn test_writes_upstream_write_refusals_stay_generic_or_allowlisted() {
    let h = EdgeHarness::new();
    let ph = h.post_headers();
    h.set_route(
        "POST",
        "/api/runs/r1/control",
        MockRoute::json(
            409,
            br#"{"error":{"kind":"unavailable","message":"not held"}}"#,
        ),
    );
    assert_eq!(
        h.call_owned(
            "POST",
            "/api/runs/r1/control",
            &ph,
            br#"{"control":"pause"}"#,
            Some(HOST)
        )
        .status,
        409
    );
    h.set_route(
        "POST",
        "/api/runs/r1/control",
        MockRoute::json(500, br#"{"leak":"/home"}"#),
    );
    let r = h.call_owned(
        "POST",
        "/api/runs/r1/control",
        &ph,
        br#"{"control":"pause"}"#,
        Some(HOST),
    );
    assert_eq!(r.status, 502);
    assert_eq!(r.json(), json!({"error": "upstream_error"}));
}

#[test]
fn test_writes_resume_and_note_validation() {
    let h = EdgeHarness::new();
    let ph = h.post_headers();
    h.set_route(
        "POST",
        "/api/runs/r1/resume",
        MockRoute::json(202, br#"{"outcome":"resuming"}"#),
    );
    assert_eq!(
        h.call_owned("POST", "/api/runs/r1/resume", &ph, b"{}", Some(HOST))
            .status,
        202
    );
    assert_eq!(
        h.call_owned("POST", "/api/runs/r1/resume", &ph, b"  ", Some(HOST))
            .status,
        202
    );
    assert_eq!(
        h.call_owned(
            "POST",
            "/api/runs/r1/resume",
            &ph,
            br#"{"x":1}"#,
            Some(HOST)
        )
        .status,
        400
    );
    h.set_route(
        "POST",
        "/api/runs/r1/merge",
        MockRoute::json(200, br#"{"landed":true}"#),
    );
    assert_eq!(
        h.call_owned("POST", "/api/runs/r1/merge", &ph, b"{}", Some(HOST))
            .status,
        200
    );
    assert_eq!(
        h.call_owned("POST", "/api/runs/r1/merge", &ph, b"  ", Some(HOST))
            .status,
        200
    );
    assert_eq!(
        h.call_owned("POST", "/api/runs/r1/merge", &ph, br#"{"x":1}"#, Some(HOST))
            .status,
        400
    );
    h.set_route(
        "POST",
        "/api/runs/r1/follow-up",
        MockRoute::json(202, br#"{"id":"web-child"}"#),
    );
    assert_eq!(
        h.call_owned(
            "POST",
            "/api/runs/r1/follow-up",
            &ph,
            br#"{"objective":"tighten spacing"}"#,
            Some(HOST)
        )
        .status,
        202
    );
    for bad in [
        b"{}".as_slice(),
        br#"{"objective":"   "}"#,
        br#"{"objective":"ok","extra":1}"#,
        br#"{"objective":"bad\u0007bell"}"#,
        format!(r#"{{"objective":"{}"}}"#, "x".repeat(2001)).as_bytes(),
    ] {
        assert_eq!(
            h.call_owned("POST", "/api/runs/r1/follow-up", &ph, bad, Some(HOST))
                .status,
            400
        );
    }
}

#[test]
fn test_writes_device_token_never_allowed_for_writes() {
    let h = EdgeHarness::new();
    let auth = format!("Bearer {DEVICE}");
    for path in [
        "/api/runs/r1/control",
        "/api/runs/r1/decision",
        "/api/runs/r1/resume",
        "/api/runs/r1/plan-decision",
        "/api/runs/r1/merge",
        "/api/runs/r1/follow-up",
    ] {
        let s = h
            .call(
                "POST",
                path,
                &[
                    ("Authorization", &auth),
                    ("Origin", ORIGIN),
                    ("Content-Type", "application/json"),
                ],
                b"{}",
            )
            .status;
        assert_eq!(s, 401, "{path}");
    }
    assert!(h.seen().is_empty());
}

#[test]
fn test_writes_audit_is_actor_correlated_and_leaks_nothing() {
    let dir = scratch_dir("edge-audit", "stderr");
    mkdir_private(&dir);
    let auth = dir.join("auth");
    write_private(&auth, "be-user:be-pass\n");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let be_port = rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let svc = service_fn(|_req: Request<Incoming>| async move {
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(200)
                                .header("Content-Type", "application/json")
                                .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
                                .unwrap(),
                        )
                    });
                    let _ = http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        port
    });

    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let edge_port = probe.local_addr().unwrap().port();
    drop(probe);

    let mut child = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .args([
            "edge",
            "--public-origin",
            ORIGIN,
            "--issuer",
            "https://issuer.example.test",
            "--client-id",
            "cid",
            "--listen-port",
            &edge_port.to_string(),
            "--backend-port",
            &be_port.to_string(),
            "--auth-file",
            auth.to_str().unwrap(),
        ])
        .env("LMLOOP_EDGE_OPERATOR_SUBS", OPERATOR)
        .env("LMLOOP_EDGE_OIDC_CLIENT_SECRET", "csecret")
        .env("LMLOOP_EDGE_SESSION_SECRET", SECRET)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", edge_port)) {
            let _ = s.write_all(
                format!("GET /health HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
            let mut b = Vec::new();
            if s.read_to_end(&mut b).is_ok() && !b.is_empty() {
                break;
            }
        }
        assert!(Instant::now() < deadline, "edge did not start");
        std::thread::sleep(Duration::from_millis(25));
    }

    let key = derive_key(SECRET);
    let oidc = Oidc::new(
        "https://issuer.example.test",
        "cid",
        "csecret",
        ORIGIN,
        &key,
        1,
    )
    .unwrap();
    let claims = SessionClaims {
        sub: OPERATOR.into(),
        name: "Op".into(),
        email: String::new(),
        csrf: "csrf-token-value-123".into(),
        exp: now_secs() + 300.0,
    };
    let cookie = format!("{SESSION_COOKIE}={}", oidc.sign(&claims).unwrap());
    let body = br#"{"decision":"changes_requested","note":"secret note content"}"#;
    let raw = format!(
        "POST /api/runs/r1/decision HTTP/1.1\r\nHost: {HOST}\r\nCookie: {cookie}\r\nOrigin: {ORIGIN}\r\nX-CSRF-Token: csrf-token-value-123\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut payload = raw.into_bytes();
    payload.extend_from_slice(body);
    let reply = raw_http_exchange(edge_port, &payload);
    assert_eq!(reply.status, 200);

    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("lmloop edge: audit actor="), "{stderr}");
    assert!(!stderr.contains(OPERATOR), "{stderr}");
    assert!(stderr.contains("run=r1"), "{stderr}");
    assert!(stderr.contains("decision=changes_requested"), "{stderr}");
    assert!(stderr.contains("note_bytes=19"), "{stderr}");
    assert!(stderr.contains("status=200"), "{stderr}");
    assert!(!stderr.contains("secret note content"), "{stderr}");
    assert!(!stderr.contains("csrf-token-value-123"), "{stderr}");
    assert!(!stderr.contains("be-pass"), "{stderr}");
    assert!(!stderr.contains(SECRET), "{stderr}");
    let _ = fs::remove_dir_all(&dir);
}
// ============================================================================

fn sample_options() -> Value {
    json!({
        "enabled": true,
        "objective_max_bytes": 4096,
        "projects": [{
            "id": "demo",
            "label": "Demo",
            "eligible": true,
            "scopes": ["src/one.txt", "a b/é.txt"],
            "revision": REV,
            "budget": {
                "tasks": 1,
                "worker_timeout_secs": 30,
                "worker_startup_secs": null,
                "worker_idle_secs": null,
                "gate_timeout_secs": 30
            }
        }]
    })
}

#[test]
fn test_launch_options_need_session_never_bearer_and_are_reprojected() {
    let h = EdgeHarness::new();
    let bh = [("Authorization", format!("Bearer {DEVICE}"))];
    for hdrs in [
        vec![],
        bh.iter().map(|(k, v)| ((*k).into(), v.clone())).collect(),
    ] {
        let r = h.call_owned("GET", "/api/launch-options", &hdrs, b"", Some(HOST));
        assert_eq!(r.status, 401);
        assert_eq!(typed_kind(&r), "authentication_required");
    }
    let mut bad_origin = h.session_headers();
    bad_origin.push(("Origin".into(), "https://evil.example".into()));
    assert_eq!(
        h.call_owned("GET", "/api/launch-options", &bad_origin, b"", Some(HOST))
            .status,
        403
    );
    assert_eq!(
        h.call_owned(
            "GET",
            "/api/launch-options?x=1",
            &h.session_headers(),
            b"",
            Some(HOST)
        )
        .status,
        404
    );
    assert!(h.seen().is_empty());

    let mut leaky = sample_options();
    leaky["leak"] = json!("/home/x");
    leaky["projects"][0]["manifest"] = json!("/secret/m.json");
    h.set_route(
        "GET",
        "/api/launch-options",
        MockRoute::json(200, leaky.to_string().as_bytes()),
    );
    let r = h.call_owned(
        "GET",
        "/api/launch-options",
        &h.session_headers(),
        b"",
        Some(HOST),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.json(), sample_options());
    assert_eq!(r.header("Cache-Control"), Some("no-store"));
}

#[test]
fn test_launch_options_disabled_and_backend_surprises() {
    let h = EdgeHarness::new();
    let sh = h.session_headers();
    h.set_route(
        "GET",
        "/api/launch-options",
        MockRoute::json(200, br#"{"enabled":false,"projects":[],"x":1}"#),
    );
    assert_eq!(
        h.call_owned("GET", "/api/launch-options", &sh, b"", Some(HOST))
            .json(),
        json!({"enabled": false, "projects": []})
    );

    let bad_bodies = [
        json!({"enabled": true, "objective_max_bytes": "4096", "projects": []}),
        json!({"enabled": true, "objective_max_bytes": 4096, "projects": "x"}),
        json!([]),
        json!({"enabled": true}),
        json!({"enabled": true, "objective_max_bytes": 4096, "projects": [{"id": "../x", "label": "x", "eligible": false}]}),
        json!({"enabled": true, "objective_max_bytes": 4096, "projects": [{"id": "a", "label": "a", "eligible": true}]}),
    ];
    for b in bad_bodies {
        h.set_route(
            "GET",
            "/api/launch-options",
            MockRoute::json(200, b.to_string().as_bytes()),
        );
        let r = h.call_owned("GET", "/api/launch-options", &sh, b"", Some(HOST));
        assert_eq!(r.status, 502);
        assert_eq!(typed_kind(&r), "upstream_error");
    }

    for (n, want) in [(32, 200), (33, 502)] {
        let mut opts = sample_options();
        opts["projects"][0]["budget"]["tasks"] = json!(n);
        opts["projects"][0]["budget"]["sessions"] = json!(n);
        h.set_route(
            "GET",
            "/api/launch-options",
            MockRoute::json(200, opts.to_string().as_bytes()),
        );
        assert_eq!(
            h.call_owned("GET", "/api/launch-options", &sh, b"", Some(HOST))
                .status,
            want
        );
    }

    // Ineligible reason allowlist
    for (reason, want) in [
        (
            "the checkout has uncommitted changes",
            "the checkout has uncommitted changes",
        ),
        ("/home/user/secret", "The project is not ready to launch."),
    ] {
        let body = json!({
            "enabled": true,
            "objective_max_bytes": 4096,
            "projects": [{"id": "a", "label": "A", "eligible": false, "reason": reason}]
        });
        h.set_route(
            "GET",
            "/api/launch-options",
            MockRoute::json(200, body.to_string().as_bytes()),
        );
        let r = h.call_owned("GET", "/api/launch-options", &sh, b"", Some(HOST));
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["projects"][0]["reason"], want);
    }
}

#[test]
fn test_launch_every_guard_blocks_before_backend() {
    let h = EdgeHarness::new();
    let base = h.post_headers();
    let body = json!({"project": "demo", "objective": "add", "revision": REV}).to_string();
    let without = |k: &str| -> Vec<(String, String)> {
        base.iter().filter(|(x, _)| x != k).cloned().collect()
    };
    let with = |k: &str, v: &str| -> Vec<(String, String)> {
        let mut out = without(k);
        out.push((k.into(), v.into()));
        out
    };
    let cases = [
        (without("Cookie"), 401),
        (with("Authorization", &format!("Bearer {DEVICE}")), 401),
        (without("Origin"), 403),
        (with("Origin", "https://evil.example"), 403),
        (without("X-CSRF-Token"), 403),
        (with("X-CSRF-Token", "nope"), 403),
        (with("Sec-Fetch-Site", "cross-site"), 403),
        (with("Content-Type", "text/plain"), 415),
    ];
    for (hdrs, want) in cases {
        let r = h.call_owned("POST", "/api/runs", &hdrs, body.as_bytes(), Some(HOST));
        assert_eq!(r.status, want);
        let _ = typed_kind(&r);
    }
    assert!(h.seen().is_empty());
}

#[test]
fn test_launch_body_is_exact_and_bounded() {
    let h = EdgeHarness::new();
    let ph = h.post_headers();
    h.set_route(
        "POST",
        "/api/runs",
        MockRoute::json(202, br#"{"id":"web-1-2-3"}"#),
    );

    let dup = format!(r#"{{"project":"demo","project":"x","objective":"o","revision":"{REV}"}}"#);
    for b in [
        "",
        "{}",
        "[]",
        "null",
        "{",
        dup.as_str(),
        &json!({"project": "../x", "objective": "x", "revision": REV}).to_string(),
        &json!({"project": "demo", "objective": "x", "revision": "abc"}).to_string(),
        &json!({"project": "demo", "objective": "x", "revision": REV, "argv": ["sh"]}).to_string(),
    ] {
        let r = h.call_owned("POST", "/api/runs", &ph, b.as_bytes(), Some(HOST));
        assert_eq!(r.status, 400, "{b}");
        assert_eq!(typed_kind(&r), "bad_request");
    }
    assert!(h.seen().is_empty());

    // Only a body no valid objective can need is refused for its size
    let huge =
        json!({"project": "demo", "objective": "x".repeat(MAX_BODY), "revision": REV}).to_string();
    let r = h.call_owned("POST", "/api/runs", &ph, huge.as_bytes(), Some(HOST));
    assert_eq!(r.status, 413);
    assert_eq!(typed_kind(&r), "too_large");

    // The longest objective fits even when every character is escaped, and is forwarded
    let wire =
        json!({"project": "demo", "objective": "\n".repeat(MAX_OBJECTIVE_BYTES), "revision": REV})
            .to_string();
    let r2 = h.call_owned("POST", "/api/runs", &ph, wire.as_bytes(), Some(HOST));
    assert_eq!(r2.status, 202);
}

#[test]
fn test_launch_success_is_202_with_rebuilt_request() {
    let h = EdgeHarness::new();
    h.set_route(
        "POST",
        "/api/runs",
        MockRoute::json(202, br#"{"id":"web-1-2-3"}"#),
    );
    let mut ph = h.post_headers();
    ph.push(("X-Forwarded-User".into(), "root".into()));
    let body =
        format!(r#" {{ "revision" : "{REV}", "project":"demo","objective":"add the file" }} "#);
    let r = h.call_owned("POST", "/api/runs", &ph, body.as_bytes(), Some(HOST));
    assert_eq!(r.status, 202);
    assert_eq!(r.json(), json!({"id": "web-1-2-3"}));
    assert_eq!(h.seen().len(), 1);
}

#[test]
fn test_launch_backend_errors_are_typed_and_fixed() {
    let h = EdgeHarness::new();
    let ph = h.post_headers();
    let body = json!({"project": "demo", "objective": "add", "revision": REV}).to_string();
    for (status, kind) in [
        (400, "usage"),
        (404, "no_project"),
        (404, "launch_disabled"),
        (409, "ineligible"),
        (409, "stale_revision"),
        (409, "busy"),
        (504, "launch_pending"),
    ] {
        let err =
            json!({"error": {"kind": kind, "message": "/home/user/secret hunter2"}}).to_string();
        h.set_route("POST", "/api/runs", MockRoute::json(status, err.as_bytes()));
        let r = h.call_owned("POST", "/api/runs", &ph, body.as_bytes(), Some(HOST));
        assert_eq!(r.status, status);
        assert_eq!(typed_kind(&r), kind);
        let s = String::from_utf8_lossy(&r.body);
        assert!(!s.contains("secret") && !s.contains("hunter2"));
    }

    let (st, val) = launch_reply(
        409,
        br#"{"error":{"kind":"ineligible","message":"the one-shot launch was already used"}}"#,
    );
    assert_eq!(st, 409);
    assert_eq!(
        val["error"]["message"],
        "the one-shot launch was already used"
    );
    let (st2, val2) = launch_reply(
        409,
        br#"{"error":{"kind":"ineligible","message":"/home/user/secret"}}"#,
    );
    assert_eq!(st2, 409);
    assert_eq!(
        val2["error"]["message"],
        "The project is not ready to launch."
    );
}

#[test]
fn test_launch_timeout_and_other_routes_closed() {
    assert!(LAUNCH_TIMEOUT > Duration::from_secs(10));
    assert!(LAUNCH_TIMEOUT <= REQUEST_DEADLINE);

    let h = EdgeHarness::new();
    let ph = h.post_headers();
    let body = json!({"project": "demo", "objective": "add", "revision": REV}).to_string();
    assert_eq!(
        h.call_owned("POST", "/api/runs/web-1", &ph, body.as_bytes(), Some(HOST))
            .status,
        404
    );
    assert_eq!(
        h.call_owned(
            "POST",
            "/api/launch-options",
            &ph,
            body.as_bytes(),
            Some(HOST)
        )
        .status,
        404
    );
    assert_eq!(
        h.call_owned(
            "POST",
            "/api/runs/web-1/resume",
            &ph,
            body.as_bytes(),
            Some(HOST)
        )
        .status,
        400
    );
    assert_eq!(
        h.call_owned(
            "GET",
            "/api/launch-options/x",
            &h.session_headers(),
            b"",
            Some(HOST)
        )
        .status,
        404
    );
    let sh = h.session_headers();
    for (hdrs, path, want) in [
        (&sh, "/api/beads/", 404),
        (&sh, "/api/beads/a/b", 404),
        (&sh, "/api/beads/demo?x=1", 404),
        (&vec![], "/api/beads/demo", 401),
    ] {
        let r = h.call_owned("GET", path, hdrs, b"", Some(HOST));
        assert_eq!(r.status, want, "{path}");
    }
    assert!(h.seen().is_empty());
}

// ============================================================================
// TestLogin (5 tests)
// ============================================================================

#[test]
fn test_login_start_redirects_with_transaction_cookie_and_pkce() {
    let h = EdgeHarness::new();
    h.oidc.set_metadata_for_test(OidcMetadata {
        issuer: "https://issuer.example.test".into(),
        authorization_endpoint: "https://issuer.example.test/authorize".into(),
        token_endpoint: "https://issuer.example.test/token".into(),
        jwks_uri: "https://issuer.example.test/jwks".into(),
        end_session_endpoint: None,
    });
    let r = h.call("GET", "/login/start", &[], b"");
    assert_eq!(r.status, 302);
    let loc = r.header("Location").unwrap();
    assert!(loc.starts_with("https://issuer.example.test/authorize?"));
    assert!(loc.contains("code_challenge_method=S256"));
    let c = r.header("Set-Cookie").unwrap();
    assert!(c.contains(&format!("{OIDC_COOKIE}=")));
    assert!(c.contains("HttpOnly"));
    assert!(c.contains("Secure"));
    assert!(c.contains("SameSite=Lax"));
}

#[test]
fn test_login_logout_clears_cookies_and_serves_sign_in_page() {
    let h = EdgeHarness::new();
    let sh = h.session_headers();
    let r = h.call_owned("GET", "/logout", &sh, b"", Some(HOST));
    assert_eq!(r.status, 200);
    assert_eq!(r.header("Content-Type"), Some("text/html; charset=utf-8"));
    assert!(r.header("Location").is_none());
    let body = String::from_utf8_lossy(&r.body);
    assert!(body.contains(r#"href="/login/start""#));
    assert!(!body.contains("<script"));
    let cookies = r.headers_all("Set-Cookie");
    assert_eq!(cookies.len(), 3);
    for name in [SESSION_COOKIE, "lmloop_session", OIDC_COOKIE] {
        assert!(
            cookies
                .iter()
                .any(|c| c.starts_with(&format!("{name}=;")) && c.contains("Max-Age=0")),
            "missing cleared cookie {name}"
        );
    }

    let r2 = h.call("GET", "/login", &[], b"");
    assert_eq!(r2.status, 200);
    assert!(r2.header("Set-Cookie").is_none());
    assert!(h.call("POST", "/logout", &[], b"{}").status == 404);
    assert!(h.seen().is_empty());
}

#[test]
fn test_login_sign_in_page_and_all_8_anonymous_assets() {
    let h = EdgeHarness::new();
    let r = h.call("GET", "/login", &[], b"");
    assert_eq!(r.status, 200);
    let body = String::from_utf8_lossy(&r.body);
    assert!(body.contains(r#"href="/login.css""#));
    assert!(body.contains(r#"class="moon""#));
    assert!(body.contains("Sign in to start"));
    assert!(!body.contains("<script"));

    let rust_web = Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
    let assets = [
        ("/login.css", "text/css; charset=utf-8", "login.css"),
        ("/favicon.png", "image/png", "favicon.png"),
        ("/apple-touch-icon.png", "image/png", "apple-touch-icon.png"),
        ("/icon-192.png", "image/png", "icon-192.png"),
        ("/icon-512.png", "image/png", "icon-512.png"),
        (
            "/icon-maskable-512.png",
            "image/png",
            "icon-maskable-512.png",
        ),
        (
            "/manifest.json",
            "application/manifest+json; charset=utf-8",
            "manifest.json",
        ),
        ("/sw.js", "text/javascript; charset=utf-8", "sw.js"),
    ];
    for (path, ctype, file) in assets {
        let r = h.call("GET", path, &[], b"");
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.header("Content-Type"), Some(ctype), "{path}");
        assert_eq!(r.body, fs::read(rust_web.join(file)).unwrap(), "{path}");
        assert_eq!(r.header("X-Content-Type-Options"), Some("nosniff"));
        assert!(r.header("Set-Cookie").is_none());
        if path == "/sw.js" {
            assert_eq!(r.header("Service-Worker-Allowed"), Some("/"));
        }
        assert_eq!(h.call("GET", &format!("{path}?v=1"), &[], b"").status, 404);
        assert_eq!(h.call("POST", path, &[], b"{}").status, 404);
    }
    assert_eq!(
        h.call_owned("GET", "/login.css", &[], b"", Some("evil.example"))
            .status,
        421
    );
    assert!(h.seen().is_empty());
}

#[test]
fn test_login_callback_sets_session_only_for_allowlisted_subject() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let next_sub = Arc::new(Mutex::new(OPERATOR.to_owned()));
    let next_nonce = Arc::new(Mutex::new(String::new()));
    let sub_c = Arc::clone(&next_sub);
    let nonce_c = Arc::clone(&next_nonce);

    let (issuer, issuer_task) = rt.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let issuer = format!("http://127.0.0.1:{port}");
        let iss_c = issuer.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let iss = iss_c.clone();
                let sub_c = Arc::clone(&sub_c);
                let nonce_c = Arc::clone(&nonce_c);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let iss = iss.clone();
                        let sub_c = Arc::clone(&sub_c);
                        let nonce_c = Arc::clone(&nonce_c);
                        async move {
                            let path = req.uri().path().to_owned();
                            let body = match path.as_str() {
                                "/.well-known/openid-configuration" => json!({
                                    "issuer": iss,
                                    "authorization_endpoint": format!("{iss}/authorize"),
                                    "token_endpoint": format!("{iss}/token"),
                                    "jwks_uri": format!("{iss}/jwks"),
                                })
                                .to_string(),
                                "/jwks" => json!({
                                    "keys": [{
                                        "kty": "RSA",
                                        "kid": "k1",
                                        "alg": "RS256",
                                        "use": "sig",
                                        "n": TEST_RSA_N_B64,
                                        "e": TEST_RSA_E_B64,
                                    }]
                                })
                                .to_string(),
                                "/token" => {
                                    let sub = sub_c.lock().unwrap().clone();
                                    let nonce = nonce_c.lock().unwrap().clone();
                                    let mut hdr = Header::new(Algorithm::RS256);
                                    hdr.kid = Some("k1".into());
                                    let claims = json!({
                                        "iss": iss,
                                        "aud": "cid",
                                        "sub": sub,
                                        "nonce": nonce,
                                        "exp": (now_secs() as u64) + 300,
                                    });
                                    let key =
                                        EncodingKey::from_rsa_pem(TEST_RSA_PEM.as_bytes()).unwrap();
                                    let id_token = encode(&hdr, &claims, &key).unwrap();
                                    json!({ "id_token": id_token }).to_string()
                                }
                                _ => "{}".into(),
                            };
                            Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .status(200)
                                    .header("Content-Type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        (issuer, task)
    });

    let h = EdgeHarness::with_backend_port(
        rt,
        1,
        None,
        Arc::new(Mutex::new(BackendState::default())),
        16,
        Duration::from_secs(30),
        &issuer,
        true,
    );

    // 1. Begin login -> get state, nonce, and tx cookie
    let start = h.call("GET", "/login/start", &[], b"");
    assert_eq!(start.status, 302);
    let loc = start.header("Location").unwrap();
    let parsed = url::Url::parse(loc).unwrap();
    let qp: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    let state = qp.get("state").unwrap().clone();
    *next_nonce.lock().unwrap() = qp.get("nonce").unwrap().clone();
    let tx_cookie = start
        .header("Set-Cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    // 2. Allowlisted operator succeeds, with the percent-encoded RFC 9207
    // `iss` Keycloak sends (a whole-target `%` ban broke live login).
    let cb = h.call(
        "GET",
        &format!(
            "/oauth/callback?state={state}&session_state=s&iss=https%3A%2F%2Fsso.example%2Frealms%2Fm&code=c"
        ),
        &[("Cookie", &tx_cookie)],
        b"",
    );
    assert_eq!(cb.status, 302);
    assert_eq!(cb.header("Location"), Some("/"));
    let cookies = cb.headers_all("Set-Cookie");
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with(&format!("{SESSION_COOKIE}=")) && c.contains("Max-Age=3600"))
    );
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with(&format!("{OIDC_COOKIE}=;")) && c.contains("Max-Age=0"))
    );

    // 3. Stranger gets 403 and no session cookie
    *next_sub.lock().unwrap() = STRANGER.to_owned();
    let cb2 = h.call(
        "GET",
        &format!("/oauth/callback?code=c&state={state}"),
        &[("Cookie", &tx_cookie)],
        b"",
    );
    assert_eq!(cb2.status, 403);
    assert!(cb2.header("Set-Cookie").is_none());

    issuer_task.abort();
}

#[test]
fn test_login_callback_rejects_malformed_queries_and_issuer_failures() {
    let h = EdgeHarness::new();
    let many: String = (0..20)
        .map(|i| format!("iss{i}=1"))
        .collect::<Vec<_>>()
        .join("&");
    let many_q = format!("?code=c&state=s&{many}");
    for q in [
        "",
        "?code=c",
        "?state=s",
        "?code=c&state=s&code=d",
        "?code=c&state=s&x=1",
        "?code=c&state=s&error=access_denied",
        "?code=&state=s",
        "?code",
        many_q.as_str(),
    ] {
        let r = h.call("GET", &format!("/oauth/callback{q}"), &[], b"");
        assert_eq!(r.status, 400, "{q}");
        assert!(r.header("Set-Cookie").is_none());
        assert_eq!(r.json(), json!({"error": "login_failed"}));
    }
}

// ============================================================================
// TestBuild (5 tests)
// ============================================================================

fn build_fixture(name: &str) -> (PathBuf, PathBuf, Args, HashMap<String, String>) {
    let dir = scratch_dir("edge-build", name);
    mkdir_private(&dir);
    let auth = dir.join("auth");
    write_private(&auth, "u:p\n");
    let args = Args {
        public_origin: ORIGIN.into(),
        issuer: "https://issuer.example.test".into(),
        client_id: "cid".into(),
        listen_port: 0,
        backend_port: 18083,
        auth_file: auth.clone(),
        session_hours: 12,
        check: true,
    };
    let env = HashMap::from([
        (
            "LMLOOP_EDGE_OPERATOR_SUBS".into(),
            format!(" {OPERATOR}, ,b"),
        ),
        ("LMLOOP_EDGE_OIDC_CLIENT_SECRET".into(), "csecret".into()),
        ("LMLOOP_EDGE_SESSION_SECRET".into(), SECRET.into()),
    ]);
    (dir, auth, args, env)
}

#[test]
fn test_build_good_configuration_and_cli_check() {
    let (dir, auth, args, env) = build_fixture("good");
    let (cfg, oidc, devices) = build_with_env(&args, &env).unwrap();
    assert_eq!(cfg.authority(), HOST);
    assert!(cfg.has_sub(OPERATOR) && cfg.has_sub("b"));
    assert!(oidc.enabled);
    assert!(devices.is_empty());

    let out = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .args([
            "edge",
            "--public-origin",
            ORIGIN,
            "--issuer",
            "https://issuer.example.test",
            "--client-id",
            "c",
            "--listen-port",
            "0",
            "--backend-port",
            "18083",
            "--auth-file",
            auth.to_str().unwrap(),
            "--check",
        ])
        .envs(&env)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_build_device_tokens_strong_distinct_ascii_never_echoed() {
    let (dir, _, args, mut env) = build_fixture("tokens");
    env.insert("EDGE_T1".into(), DEVICE.into());
    env.insert("EDGE_T2".into(), DEVICE2.into());
    env.insert(
        "LMLOOP_EDGE_DEVICE_TOKENS".into(),
        "a=env:EDGE_T1, b-2=env:EDGE_T2".into(),
    );
    let (_, _, devices) = build_with_env(&args, &env).unwrap();
    assert!(devices.contains_label("a") && devices.contains_label("b-2"));

    for bad_val in [
        "short-token",
        &"a".repeat(40),
        &format!("é{}", DEVICE),
        &format!("has space {DEVICE}"),
        &"A1".repeat(200),
        SECRET,
    ] {
        env.insert("EDGE_BAD".into(), bad_val.into());
        env.insert("LMLOOP_EDGE_DEVICE_TOKENS".into(), "x=env:EDGE_BAD".into());
        let err = build_with_env(&args, &env).unwrap_err();
        assert!(!err.contains(bad_val), "leaked bad_val in {err}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_build_weak_or_non_ascii_session_secret_refused_without_echo() {
    let (dir, _, mut args, mut env) = build_fixture("secret");
    for bad in [
        &"a".repeat(40),
        &"é".repeat(40),
        "short",
        &"x".repeat(300),
        "has space in it 0123456789 abcdefghijklmnop",
    ] {
        env.insert("LMLOOP_EDGE_SESSION_SECRET".into(), (*bad).into());
        let err = build_with_env(&args, &env).unwrap_err();
        assert!(!err.contains(bad));
    }
    for hours in [0, -1, 25, 1_000_000] {
        args.session_hours = hours;
        let err = build_with_env(&args, &env).unwrap_err();
        assert!(err.contains("session-hours"));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_build_legacy_raw_secret_cookies_rejected() {
    let key = derive_key(SECRET);
    let edge_oidc = Oidc::new(
        "https://issuer.example.test",
        "cid",
        "csecret",
        ORIGIN,
        &key,
        12,
    )
    .unwrap();
    let legacy_oidc = Oidc::new(
        "https://issuer.example.test",
        "cid",
        "csecret",
        ORIGIN,
        SECRET,
        12,
    )
    .unwrap();
    let claims = SessionClaims {
        sub: OPERATOR.into(),
        name: "n".into(),
        email: String::new(),
        csrf: "c".repeat(20),
        exp: now_secs() + 60.0,
    };
    assert!(
        edge_oidc
            .session(Some(&legacy_oidc.sign(&claims).unwrap()))
            .is_none()
    );
    assert_eq!(
        edge_oidc
            .session(Some(&edge_oidc.sign(&claims).unwrap()))
            .unwrap()
            .sub,
        OPERATOR
    );
}

#[test]
fn test_build_every_missing_or_unsafe_setting_refuses_to_start() {
    let (dir, auth, args, env) = build_fixture("unsafe");
    fs::set_permissions(&auth, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(build_with_env(&args, &env).is_err());
    fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();

    let link = dir.join("link");
    std::os::unix::fs::symlink(&auth, &link).unwrap();
    let mut a2 = args.clone();
    a2.auth_file = link;
    assert!(build_with_env(&a2, &env).is_err());

    write_private(&auth, "nocolon\n");
    assert!(build_with_env(&args, &env).is_err());
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// TestRealBackend (2 tests) & TestRealBackendLaunch (1 test, resolving lm-7pe)
// ============================================================================

fn spawn_web(state: &Path, auth: &Path, registry: Option<&Path>) -> (Child, u16) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lmloop"));
    cmd.env_remove("LMLOOP_STATE_ROOT")
        .arg("--state-root")
        .arg(state)
        .args(["web", "--port", "0", "--auth-file"])
        .arg(auth);
    if let Some(reg) = registry {
        cmd.arg("--launch-registry").arg(reg);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("listening on http://")
        .and_then(|s| s.strip_suffix('/'))
        .unwrap_or_else(|| panic!("bad listening line: {line:?}"));
    let port: u16 = addr.rsplit_once(':').unwrap().1.parse().unwrap();
    (child, port)
}

#[test]
fn test_real_backend_reads_and_guarded_writes() {
    let dir = scratch_dir("edge-real", "web");
    let state = dir.join("state");
    let repo = dir.join("repo");
    mkdir_private(&dir);
    mkdir_private(&state);
    mkdir_private(&repo);
    init_git(&repo);
    fs::write(repo.join("README"), "base\n").unwrap();
    git_in(&repo, &["add", "-A"]);
    git_in(&repo, &["commit", "-q", "-m", "base"]);

    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let pause = state.join("v1/runs/r1/PAUSE");
    let manifest = json!({
        "manifest_version": 1,
        "repo": repo,
        "worker": {"argv": [fx.join("fake-opencode")], "timeout_secs": 30},
        "gate": {"argv": [fx.join("gate-no-fail")], "timeout_secs": 30},
        "tasks": [
            {"id": "t1", "prompt": format!("ctl|src/one.txt|{}", pause.display()), "scopes": ["src/one.txt"]},
            {"id": "t2", "prompt": "ok|docs/two.txt|second", "scopes": ["docs/two.txt"]}
        ]
    });
    let mpath = dir.join("m.json");
    write_private(&mpath, &manifest.to_string());
    let done = Command::new(env!("CARGO_BIN_EXE_lmloop"))
        .arg("--state-root")
        .arg(&state)
        .args(["fixture-run", "r1", "--manifest"])
        .arg(&mpath)
        .output()
        .unwrap();
    assert_eq!(done.status.code(), Some(12));

    let auth = dir.join("auth");
    write_private(&auth, "be-user:be-pass\n");
    let (mut child, be_port) = spawn_web(&state, &auth, None);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let h = EdgeHarness::with_backend_port(
        rt,
        be_port,
        None,
        Arc::new(Mutex::new(BackendState::default())),
        16,
        Duration::from_secs(30),
        "https://issuer.example.test",
        true,
    );

    let sh = h.session_headers();
    assert_eq!(h.call_owned("GET", "/", &sh, b"", Some(HOST)).status, 200);
    assert_eq!(
        h.call_owned("GET", "/app.css", &sh, b"", Some(HOST))
            .header("Content-Type"),
        Some("text/css; charset=utf-8")
    );
    assert_eq!(
        h.call_owned("GET", "/app.js", &sh, b"", Some(HOST)).status,
        200
    );
    assert_eq!(
        h.call_owned("GET", "/api/config", &sh, b"", Some(HOST))
            .json()["read_only"],
        false
    );

    let bh = [("Authorization", format!("Bearer {DEVICE}"))];
    let bh_owned: Vec<(String, String)> =
        bh.iter().map(|(k, v)| ((*k).into(), v.clone())).collect();
    assert_eq!(
        h.call_owned("GET", "/api/config", &bh_owned, b"", Some(HOST))
            .json()["read_only"],
        true
    );
    let runs = h
        .call_owned("GET", "/api/runs", &bh_owned, b"", Some(HOST))
        .json();
    assert_eq!(runs["runs"][0]["run_id"], "r1");
    assert_eq!(runs["runs"][0]["state"], "paused");

    let ph = h.post_headers();
    let dec = h.call_owned(
        "POST",
        "/api/runs/r1/decision",
        &ph,
        br#"{"decision":"approved","note":"fixture"}"#,
        Some(HOST),
    );
    assert_eq!(dec.status, 409);
    assert_eq!(dec.json()["error"]["kind"], "unavailable");

    let res = h.call_owned("POST", "/api/runs/r1/resume", &ph, b"{}", Some(HOST));
    assert_eq!(res.status, 202);
    assert_eq!(res.json()["outcome"], "resuming");

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_real_backend_security_headers_and_404_passthrough() {
    let dir = scratch_dir("edge-real", "headers");
    let state = dir.join("state");
    mkdir_private(&dir);
    mkdir_private(&state);
    let auth = dir.join("auth");
    write_private(&auth, "be-user:be-pass\n");
    let (mut child, be_port) = spawn_web(&state, &auth, None);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let h = EdgeHarness::with_backend_port(
        rt,
        be_port,
        None,
        Arc::new(Mutex::new(BackendState::default())),
        16,
        Duration::from_secs(30),
        "https://issuer.example.test",
        true,
    );
    let sh = h.session_headers();
    let r = h.call_owned("GET", "/api/runs/nope", &sh, b"", Some(HOST));
    assert_eq!(r.status, 404);
    assert_eq!(r.header("Cache-Control"), Some("no-store"));
    assert_eq!(r.header("X-Content-Type-Options"), Some("nosniff"));

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_real_backend_launch_end_to_end() {
    let dir = scratch_dir("edge-real", "launch");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let bin = dir.join("bin");
    mkdir_private(&dir);
    mkdir_private(&state);
    mkdir_private(&repo);
    mkdir_private(&bin);
    init_git(&repo);
    fs::write(repo.join("README"), "base\n").unwrap();
    git_in(&repo, &["add", "-A"]);
    git_in(&repo, &["commit", "-q", "-m", "base"]);

    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    fs::copy(fx.join("fake-opencode"), bin.join("opencode")).unwrap();
    let template = dir.join("template.json");
    let set_mode = |mode: &str| {
        let val = json!({
            "manifest_version": 1,
            "repo": repo,
            "worker": {"argv": [bin.join("opencode")], "timeout_secs": 30},
            "gate": {"argv": [fx.join("gate-no-fail")], "timeout_secs": 30},
            "tasks": [{"id": "t1", "prompt": mode, "scopes": ["src/one.txt"]}]
        });
        write_private(&template, &val.to_string());
    };
    set_mode("ok|src/one.txt|from-template");
    let registry = dir.join("registry.json");
    write_private(
        &registry,
        &json!({"registry_version": 1, "projects": [{"id": "demo", "label": "Demo", "manifest": template}]})
            .to_string(),
    );
    let auth = dir.join("auth");
    write_private(&auth, "be-user:be-pass\n");

    let (mut child, be_port) = spawn_web(&state, &auth, Some(&registry));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let h = EdgeHarness::with_backend_port(
        rt,
        be_port,
        None,
        Arc::new(Mutex::new(BackendState::default())),
        16,
        Duration::from_secs(30),
        "https://issuer.example.test",
        true,
    );
    let sh = h.session_headers();
    let ph = h.post_headers();

    let opts = h.call_owned("GET", "/api/launch-options", &sh, b"", Some(HOST));
    assert_eq!(opts.status, 200);
    let opts_json = opts.json();
    assert_eq!(opts_json["enabled"], true);
    assert_eq!(opts_json["objective_max_bytes"], MAX_OBJECTIVE_BYTES);
    let rev = opts_json["projects"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!String::from_utf8_lossy(&opts.body).contains(dir.to_str().unwrap()));

    // Refusals create nothing
    let stale = h.call_owned(
        "POST",
        "/api/runs",
        &ph,
        json!({"project": "demo", "objective": "add", "revision": "0".repeat(32)})
            .to_string()
            .as_bytes(),
        Some(HOST),
    );
    assert_eq!(stale.status, 409);
    assert_eq!(typed_kind(&stale), "stale_revision");
    assert!(!state.join("v1/runs").exists());

    // Launch succeeds -> 202 {id}, commits through gate
    let head = git_in(&repo, &["rev-parse", "HEAD"]);
    let ok = h.call_owned(
        "POST",
        "/api/runs",
        &ph,
        json!({"project": "demo", "objective": "add the file", "revision": rev})
            .to_string()
            .as_bytes(),
        Some(HOST),
    );
    assert_eq!(ok.status, 202);
    let run_id = ok.json()["id"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let v = h
            .call_owned("GET", &format!("/api/runs/{run_id}"), &sh, b"", Some(HOST))
            .json();
        if v["phase"] == "complete" {
            assert_eq!(v["kind"], "serial_pilot");
            break;
        }
        assert!(Instant::now() < deadline, "run never completed: {v}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(git_in(&repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(repo.join("src/one.txt")).unwrap(),
        "from-template\n"
    );

    // Dirty checkout -> 409 ineligible
    fs::write(repo.join("src/one.txt"), "operator edit\n").unwrap();
    let rev2 = h
        .call_owned("GET", "/api/launch-options", &sh, b"", Some(HOST))
        .json()["projects"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let dirty = h.call_owned(
        "POST",
        "/api/runs",
        &ph,
        json!({"project": "demo", "objective": "x", "revision": rev2})
            .to_string()
            .as_bytes(),
        Some(HOST),
    );
    assert_eq!(dirty.status, 409);
    assert_eq!(
        dirty.json()["error"]["message"],
        "the checkout has uncommitted changes"
    );
    fs::write(repo.join("src/one.txt"), "from-template\n").unwrap();

    // Slow worker + busy + stop_now
    set_mode("slow|src/one.txt|x");
    let rev3 = h
        .call_owned("GET", "/api/launch-options", &sh, b"", Some(HOST))
        .json()["projects"][0]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let slow = h.call_owned(
        "POST",
        "/api/runs",
        &ph,
        json!({"project": "demo", "objective": "x", "revision": rev3})
            .to_string()
            .as_bytes(),
        Some(HOST),
    );
    assert_eq!(slow.status, 202);
    let slow_id = slow.json()["id"].as_str().unwrap().to_owned();
    let d2 = Instant::now() + Duration::from_secs(20);
    loop {
        let v = h
            .call_owned("GET", &format!("/api/runs/{slow_id}"), &sh, b"", Some(HOST))
            .json();
        if v["actions"]["stop_now"]["available"] == true {
            break;
        }
        assert!(Instant::now() < d2, "worker never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    let busy = h.call_owned(
        "POST",
        "/api/runs",
        &ph,
        json!({"project": "demo", "objective": "x", "revision": rev3})
            .to_string()
            .as_bytes(),
        Some(HOST),
    );
    assert_eq!(busy.status, 409);
    assert_eq!(typed_kind(&busy), "busy");

    assert_eq!(
        h.call_owned(
            "POST",
            &format!("/api/runs/{slow_id}/control"),
            &ph,
            br#"{"control":"stop_now"}"#,
            Some(HOST),
        )
        .status,
        200
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[allow(dead_code)]
fn _keep_route_kind_imported() {
    let _ = RouteKind::Health;
    let _ = MAX_BODY;
    let _ = UnixStream::pair;
}
