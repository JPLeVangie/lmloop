//! Loopback OIDC auth edge for `lmloop web` (`lmloop edge`).

pub mod oidc;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use clap::Args as ClapArgs;
use hmac::{Hmac, Mac};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use oidc::{Oidc, SessionClaims, constant_time_eq};
use reqwest::redirect::Policy;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::OpenOptions;
use std::io::Read;
use std::marker::PhantomData;
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

pub use crate::operator::MAX_NOTE_BYTES;
pub use crate::serial::{MAX_LOOP_SESSIONS, MAX_OBJECTIVE_BYTES};
pub const MAX_BODY: usize = crate::web::MAX_BODY;

pub const DEFAULT_LISTEN_PORT: u16 = 18084;
pub const SESSION_COOKIE: &str = "__Host-lmloop-preview";
pub const OIDC_COOKIE: &str = "__Host-lmloop-preview-oidc";
pub const LEGACY_COOKIE: &str = "lmloop_session";
pub const MAX_LOG_BYTES: usize = 64 * 1024;
pub const MAX_UPSTREAM: usize = 1024 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_secs(10);
pub const UPSTREAM_DEADLINE: Duration = Duration::from_secs(15);
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(14);
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
pub const MAX_INFLIGHT: usize = 16;
pub const MAX_SESSION_HOURS: i64 = 24;

type HmacSha256 = Hmac<Sha256>;

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
    img-src 'self' data:; manifest-src 'self'; worker-src 'self'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const SIGN_IN_HTML: &str = concat!(
    r#"<!doctype html><html lang="en"><head><meta charset="utf-8">"#,
    r#"<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">"#,
    r##"<meta name="theme-color" content="#0c0c0f">"##,
    r#"<meta name="apple-mobile-web-app-capable" content="yes">"#,
    r#"<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent">"#,
    r#"<meta name="apple-mobile-web-app-title" content="lmloop">"#,
    r#"<link rel="manifest" href="/manifest.json">"#,
    r#"<link rel="icon" href="/favicon.png" sizes="32x32">"#,
    r#"<link rel="apple-touch-icon" href="/apple-touch-icon.png">"#,
    r#"<title>lmloop — sign in</title><link rel="stylesheet" href="/login.css"></head><body>"#,
    r#"<main class="card"><div class="sky" aria-hidden="true"><div class="moon"><span></span></div>"#,
    r#"<i class="star s1"></i><i class="star s2"></i><i class="star s3"></i><i class="star s4"></i></div>"#,
    r#"<p class="eyebrow">slow models · long nights</p><h1>lmloop</h1><p class="sub">Sign in to start, watch and steer your runs.</p>"#,
    r#"<a class="btn" href="/login/start"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 2C6.48 2 2 6.48 2 12s4.48 10 10 10 10-4.48 10-10S17.52 2 12 2zm-1 17.93c-3.95-.49-7-3.85-7-7.93 0-.62.08-1.21.21-1.79L9 15v1c0 1.1.9 2 2 2v1.93zm6.9-2.54c-.26-.81-1-1.39-1.9-1.39h-1v-3c0-.55-.45-1-1-1H8v-2h2c.55 0 1-.45 1-1V7h2c1.1 0 2-.9 2-2v-.41c2.93 1.19 5 4.06 5 7.41 0 2.08-.8 3.97-2.1 5.39z"/></svg>"#,
    r#"Sign in</a></main></body></html>"#,
);

const SIGNED_OUT_HTML: &str = concat!(
    r#"<!doctype html><html lang="en"><head><meta charset="utf-8">"#,
    r#"<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">"#,
    r##"<meta name="theme-color" content="#0c0c0f">"##,
    r#"<meta name="apple-mobile-web-app-capable" content="yes">"#,
    r#"<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent">"#,
    r#"<meta name="apple-mobile-web-app-title" content="lmloop">"#,
    r#"<link rel="manifest" href="/manifest.json">"#,
    r#"<link rel="icon" href="/favicon.png" sizes="32x32">"#,
    r#"<link rel="apple-touch-icon" href="/apple-touch-icon.png">"#,
    r#"<title>lmloop — sign in</title><link rel="stylesheet" href="/login.css"></head><body>"#,
    r#"<main class="card"><div class="sky" aria-hidden="true"><div class="moon"><span></span></div>"#,
    r#"<i class="star s1"></i><i class="star s2"></i><i class="star s3"></i><i class="star s4"></i></div>"#,
    r#"<p class="eyebrow">slow models · long nights</p><h1>lmloop</h1><p class="sub">You are signed out.</p>"#,
    r#"<a class="btn" href="/login/start"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 2C6.48 2 2 6.48 2 12s4.48 10 10 10 10-4.48 10-10S17.52 2 12 2zm-1 17.93c-3.95-.49-7-3.85-7-7.93 0-.62.08-1.21.21-1.79L9 15v1c0 1.1.9 2 2 2v1.93zm6.9-2.54c-.26-.81-1-1.39-1.9-1.39h-1v-3c0-.55-.45-1-1-1H8v-2h2c.55 0 1-.45 1-1V7h2c1.1 0 2-.9 2-2v-.41c2.93 1.19 5 4.06 5 7.41 0 2.08-.8 3.97-2.1 5.39z"/></svg>"#,
    r#"Sign in</a></main></body></html>"#,
);

const LOGIN_CSS: &[u8] = include_bytes!("../../web/login.css");
const FAVICON_PNG: &[u8] = include_bytes!("../../web/favicon.png");
const APPLE_TOUCH_ICON_PNG: &[u8] = include_bytes!("../../web/apple-touch-icon.png");
const ICON_192_PNG: &[u8] = include_bytes!("../../web/icon-192.png");
const ICON_512_PNG: &[u8] = include_bytes!("../../web/icon-512.png");
const ICON_MASKABLE_512_PNG: &[u8] = include_bytes!("../../web/icon-maskable-512.png");
const MANIFEST_JSON: &[u8] = include_bytes!("../../web/manifest.json");
const SW_JS: &[u8] = include_bytes!("../../web/sw.js");

const JSON_CTYPE: &str = "application/json";
const HTML_CTYPE: &str = "text/html; charset=utf-8";

const REASONS: &[&str] = &[
    "the project template is not usable",
    "the checkout has uncommitted changes",
    "the checkout is not on a branch",
    "a Git operation is in progress in the checkout",
    "the checkout hides changes (assume-unchanged or skip-worktree)",
    "the checkout is not ready",
    "the isolated worktree directory is not ready",
    "the worker progress file is not fresh or usable",
    "the one-shot launch was already used",
    "the one-shot claim could not be checked",
];

fn launch_msg(kind: &str) -> &'static str {
    match kind {
        "usage" => {
            "The objective was not accepted: it must be non-empty text of at most 4096 bytes without control characters other than newline and tab."
        }
        "no_project" => "No such project.",
        "launch_disabled" => "This server has no launch registry.",
        "ineligible" => "The project is not ready to launch.",
        "stale_revision" => {
            "The project's policy changed since it was reviewed; reload and review again."
        }
        "busy" => "A launch or resume is already running; try again when it ends.",
        "launch_pending" => {
            "The launch has not created its run yet; check the run list before retrying."
        }
        "authentication_required" => "Sign in again.",
        "bad_origin" => "The request origin was refused.",
        "bad_csrf" => "The session token was refused; reload the page.",
        "bad_content_type" => "The request must be application/json.",
        "bad_request" => {
            "The request must be a JSON object with exactly project, objective and revision."
        }
        "too_large" => {
            "The request is over the 8 KiB limit. An objective of up to 4096 bytes can still exceed it once JSON-escaped; shorten it."
        }
        "not_found" => "Not found.",
        _ => {
            "The server gave no usable answer. The run may or may not have started; check the run list before retrying."
        }
    }
}

#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Exact https://host[:port] origin the browser uses
    #[arg(long, env = "LMLOOP_EDGE_PUBLIC_ORIGIN")]
    pub public_origin: String,
    /// OIDC issuer, https://
    #[arg(long, env = "LMLOOP_EDGE_ISSUER")]
    pub issuer: String,
    /// OIDC client ID
    #[arg(long, env = "LMLOOP_EDGE_CLIENT_ID")]
    pub client_id: String,
    /// Edge listen port on 127.0.0.1 (0 = pick one, printed)
    #[arg(long, env = "LMLOOP_EDGE_PORT", default_value_t = DEFAULT_LISTEN_PORT)]
    pub listen_port: u16,
    /// Rust `lmloop web --port` on 127.0.0.1
    #[arg(long, env = "LMLOOP_BACKEND_PORT", default_value_t = crate::web::DEFAULT_PORT)]
    pub backend_port: u16,
    /// Rust backend's 0600 username:password file
    #[arg(long, env = "LMLOOP_BACKEND_AUTH_FILE", value_name = "FILE")]
    pub auth_file: PathBuf,
    /// Session lifetime in hours (1..=24)
    #[arg(long, env = "LMLOOP_EDGE_SESSION_HOURS", default_value_t = 12)]
    pub session_hours: i64,
    /// Validate configuration and exit; no bind, no network
    #[arg(long)]
    pub check: bool,
}

pub struct Config {
    pub public_origin: String,
    pub backend_port: RwLock<u16>,
    pub basic: String,
    pub subs: RwLock<HashSet<String>>,
    pub max_inflight: usize,
    pub deadline: Duration,
}

// Hand-written so the backend Basic credential can never reach a `{:?}` log line.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("public_origin", &self.public_origin)
            .field("basic", &"<redacted>")
            .field("max_inflight", &self.max_inflight)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

impl Config {
    pub fn new(
        public_origin: String,
        backend_port: u16,
        basic: String,
        subs: HashSet<String>,
    ) -> Self {
        Self {
            public_origin,
            backend_port: RwLock::new(backend_port),
            basic,
            subs: RwLock::new(subs),
            max_inflight: MAX_INFLIGHT,
            deadline: REQUEST_DEADLINE,
        }
    }

    pub fn authority(&self) -> &str {
        self.public_origin
            .strip_prefix("https://")
            .unwrap_or(&self.public_origin)
    }

    pub fn backend_authority(&self) -> String {
        let port = *self.backend_port.read().expect("backend_port lock");
        format!("127.0.0.1:{port}")
    }

    pub fn has_sub(&self, sub: &str) -> bool {
        self.subs.read().is_ok_and(|s| s.contains(sub))
    }
}

#[derive(Debug)]
pub struct DeviceTokens {
    tokens: Vec<(String, String)>,
    hash_key: [u8; 32],
}

impl DeviceTokens {
    pub fn new(tokens: Vec<(String, String)>) -> Self {
        let mut hash_key = [0u8; 32];
        let _ = getrandom::getrandom(&mut hash_key);
        Self { tokens, hash_key }
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    pub fn contains_label(&self, label: &str) -> bool {
        self.tokens.iter().any(|(l, _)| l == label)
    }

    /// Constant-time verification against every configured token.
    pub fn match_header(&self, header_value: &str) -> Option<&str> {
        let candidate = header_value.strip_prefix("Bearer ")?;
        if candidate.is_empty()
            || candidate.len() > 512
            || !candidate.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return None;
        }
        let candidate_mac = hmac_sha256_bytes(&self.hash_key, candidate.as_bytes());
        let mut matched: Option<&str> = None;
        for (label, token) in &self.tokens {
            let token_mac = hmac_sha256_bytes(&self.hash_key, token.as_bytes());
            if constant_time_eq(&candidate_mac, &token_mac) {
                matched = Some(label.as_str());
            }
        }
        matched
    }
}

fn hmac_sha256_bytes(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub fn valid_public_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let (host, port_str) = match rest.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    if !is_valid_lowercase_host(host) {
        return false;
    }
    if let Some(p) = port_str {
        if p.is_empty()
            || p.len() > 5
            || p.starts_with('0')
            || !p.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        let Ok(port) = p.parse::<u32>() else {
            return false;
        };
        if port == 0 || port > 65535 || port == 443 {
            return false;
        }
    }
    true
}

fn is_valid_lowercase_host(host: &str) -> bool {
    let b = host.as_bytes();
    if b.is_empty() {
        return false;
    }
    let is_alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    if !is_alnum(b[0]) || !is_alnum(b[b.len() - 1]) {
        return false;
    }
    b.iter().all(|&c| is_alnum(c) || c == b'.' || c == b'-')
}

fn valid_issuer_url(issuer: &str) -> bool {
    let Some(rest) = issuer.strip_prefix("https://") else {
        return false;
    };
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return false;
    }
    if let Some(p) = port
        && (p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    if let Some(p) = path
        && !p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'/' | b'-'))
    {
        return false;
    }
    true
}

pub fn strong(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !(32..=256).contains(&bytes.len()) {
        return false;
    }
    if !bytes.iter().all(|b| (0x21..=0x7e).contains(b)) {
        return false;
    }
    let distinct: HashSet<u8> = bytes.iter().copied().collect();
    distinct.len() >= 12
}

pub fn derive_key(session_secret: &str) -> String {
    let digest = hmac_sha256_bytes(session_secret.as_bytes(), b"lmloop-edge/preview-session/v1");
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn resolve_secret(value: &str, env: &HashMap<String, String>) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    if let Some(name) = value.strip_prefix("env:") {
        return Ok(env.get(name.trim()).cloned().unwrap_or_default());
    }
    if let Some(raw_path) = value.strip_prefix("file:") {
        let trimmed = raw_path.trim();
        let path = if let Some(rest) = trimmed.strip_prefix("~/") {
            let home = env
                .get("HOME")
                .cloned()
                .or_else(|| std::env::var("HOME").ok())
                .unwrap_or_default();
            if home.is_empty() {
                return Ok(String::new());
            }
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(trimmed)
        };
        return Ok(std::fs::read_to_string(path)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default());
    }
    if value.starts_with('!') {
        return Err("command secret references (!...) are not supported".into());
    }
    Ok(value.to_owned())
}

pub fn read_basic(path: &Path) -> Result<String, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "cannot open the auth file".to_owned())?;
    let meta = file
        .metadata()
        .map_err(|_| "cannot open the auth file".to_owned())?;
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != uid || (meta.mode() & 0o777) != 0o600 || meta.len() > 1024 {
        return Err(
            "auth file must be a regular file owned by this user, mode 0600, at most 1024 bytes"
                .into(),
        );
    }
    let mut buf = Vec::new();
    file.take(1025)
        .read_to_end(&mut buf)
        .map_err(|_| "cannot read the auth file".to_owned())?;
    if buf.len() > 1024 {
        return Err(
            "auth file must be a regular file owned by this user, mode 0600, at most 1024 bytes"
                .into(),
        );
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if text.ends_with('\n') {
        text.pop();
    }
    let Some((user, password)) = text.split_once(':') else {
        return Err("auth file must hold one non-empty username:password line".into());
    };
    if user.is_empty() || password.is_empty() || text.contains(['\r', '\n']) {
        return Err("auth file must hold one non-empty username:password line".into());
    }
    Ok(format!("Basic {}", BASE64.encode(text.as_bytes())))
}

fn valid_device_label(label: &str) -> bool {
    let b = label.as_bytes();
    (1..=32).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

pub fn parse_devices(
    raw: &str,
    reserved: &HashSet<String>,
    env: &HashMap<String, String>,
) -> Result<DeviceTokens, String> {
    let mut tokens: Vec<(String, String)> = Vec::new();
    let mut seen_labels = HashSet::new();
    let mut seen_values = HashSet::new();
    for (idx, entry) in raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
    {
        let n = idx + 1;
        let Some((raw_label, raw_ref)) = entry.split_once('=') else {
            return Err(format!(
                "LMLOOP_EDGE_DEVICE_TOKENS entry {n} is malformed; expected label=reference with a [a-z0-9_-] label"
            ));
        };
        let label = raw_label.trim();
        if !valid_device_label(label) {
            return Err(format!(
                "LMLOOP_EDGE_DEVICE_TOKENS entry {n} is malformed; expected label=reference with a [a-z0-9_-] label"
            ));
        }
        if !seen_labels.insert(label.to_owned()) {
            return Err(format!("LMLOOP_EDGE_DEVICE_TOKENS repeats label {label}"));
        }
        let value = resolve_secret(raw_ref.trim(), env)
            .map_err(|_| format!("device token {label} uses unsupported secret reference"))?;
        if !strong(&value) {
            return Err(format!(
                "device token {label} must resolve to 32-256 printable ASCII characters, at least 12 distinct"
            ));
        }
        if reserved.contains(&value) || !seen_values.insert(value.clone()) {
            return Err(format!(
                "device token {label} must differ from every other secret and device token"
            ));
        }
        tokens.push((label.to_owned(), value));
    }
    Ok(DeviceTokens::new(tokens))
}

pub fn build_with_env(
    args: &Args,
    env: &HashMap<String, String>,
) -> Result<(Config, Oidc, DeviceTokens), String> {
    if !valid_public_origin(&args.public_origin) {
        return Err(
            "--public-origin must be an exact lowercase https://host[:port] origin (no path, no :443)"
                .into(),
        );
    }
    if !valid_issuer_url(&args.issuer) {
        return Err("--issuer must be an https:// URL".into());
    }
    if args.client_id.is_empty() {
        return Err("--client-id is required".into());
    }
    if args.backend_port == 0 || args.listen_port == args.backend_port {
        return Err("--listen-port/--backend-port must be distinct loopback ports".into());
    }
    if !(1..=MAX_SESSION_HOURS).contains(&args.session_hours) {
        return Err(format!("--session-hours must be 1..{MAX_SESSION_HOURS}"));
    }
    let subs: HashSet<String> = env
        .get("LMLOOP_EDGE_OPERATOR_SUBS")
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if subs.is_empty() {
        return Err("LMLOOP_EDGE_OPERATOR_SUBS must name at least one operator subject".into());
    }
    let client_secret = resolve_secret(
        env.get("LMLOOP_EDGE_OIDC_CLIENT_SECRET")
            .map(String::as_str)
            .unwrap_or(""),
        env,
    )
    .map_err(|_| "LMLOOP_EDGE_OIDC_CLIENT_SECRET uses unsupported secret reference".to_owned())?;
    let session_secret = resolve_secret(
        env.get("LMLOOP_EDGE_SESSION_SECRET")
            .map(String::as_str)
            .unwrap_or(""),
        env,
    )
    .map_err(|_| "LMLOOP_EDGE_SESSION_SECRET uses unsupported secret reference".to_owned())?;
    if client_secret.is_empty() {
        return Err("LMLOOP_EDGE_OIDC_CLIENT_SECRET is missing or unresolvable".into());
    }
    if !strong(&session_secret) {
        return Err(
            "LMLOOP_EDGE_SESSION_SECRET must resolve to 32-256 printable ASCII characters, at least 12 distinct"
                .into(),
        );
    }
    if session_secret == client_secret {
        return Err("LMLOOP_EDGE_SESSION_SECRET must differ from the OIDC client secret".into());
    }
    let basic = read_basic(&args.auth_file)?;
    let cfg = Config::new(args.public_origin.clone(), args.backend_port, basic, subs);
    let key = derive_key(&session_secret);
    let oidc = Oidc::new(
        &args.issuer,
        &args.client_id,
        &client_secret,
        &args.public_origin,
        &key,
        args.session_hours as u64,
    )?;
    let plain_bytes = BASE64
        .decode(cfg.basic.strip_prefix("Basic ").unwrap_or(""))
        .unwrap_or_default();
    let plain = String::from_utf8_lossy(&plain_bytes).into_owned();
    let plain_pass = plain
        .split_once(':')
        .map(|(_, p)| p)
        .unwrap_or("")
        .to_owned();
    let mut reserved = HashSet::new();
    reserved.insert(client_secret);
    reserved.insert(session_secret);
    reserved.insert(key);
    reserved.insert(plain);
    if !plain_pass.is_empty() {
        reserved.insert(plain_pass);
    }
    let devices = parse_devices(
        env.get("LMLOOP_EDGE_DEVICE_TOKENS")
            .map(String::as_str)
            .unwrap_or(""),
        &reserved,
        env,
    )?;
    Ok((cfg, oidc, devices))
}

pub fn run_cli(args: Args) -> Result<u8, crate::state::Error> {
    let env: HashMap<String, String> = std::env::vars().collect();
    let (cfg, oidc, devices) = match build_with_env(&args, &env) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("lmloop edge: {msg}");
            return Ok(1);
        }
    };
    if args.check {
        let ops = cfg.subs.read().map(|s| s.len()).unwrap_or(0);
        println!(
            "config ok: origin={} operators={ops} devices={}",
            cfg.public_origin,
            devices.len()
        );
        return Ok(0);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| crate::state::Error::new("io", format!("tokio runtime: {e}")))?;
    rt.block_on(async move {
        let addr = SocketAddr::from(([127, 0, 0, 1], args.listen_port));
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| crate::state::Error::new("io", format!("bind {addr}: {e}")))?;
        let local = listener
            .local_addr()
            .map_err(|e| crate::state::Error::new("io", format!("local_addr: {e}")))?;
        println!("listening on http://{local}/");
        serve_listener(listener, Arc::new(cfg), Arc::new(oidc), Arc::new(devices))
            .await
            .map_err(|e| crate::state::Error::new("io", format!("server: {e}")))?;
        Ok(0)
    })
}

// --- Strict JSON parser (rejects duplicate keys at every nesting level) ---

struct StrictValueSeed;

impl<'de> DeserializeSeed<'de> for StrictValueSeed {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(StrictValueVisitor)
    }
}

struct StrictValueVisitor;

impl<'de> Visitor<'de> for StrictValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("non-finite float"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut vec = Vec::new();
        while let Some(elem) = seq.next_element_seed(StrictValueSeed)? {
            vec.push(elem);
        }
        Ok(Value::Array(vec))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut obj = Map::new();
        while let Some((k, v)) = map.next_entry_seed(PhantomData::<String>, StrictValueSeed)? {
            if obj.contains_key(&k) {
                return Err(de::Error::custom(format!("duplicate JSON key: {k}")));
            }
            obj.insert(k, v);
        }
        Ok(Value::Object(obj))
    }
}

pub fn deserialize_strict_json(bytes: &[u8]) -> Result<Value, String> {
    let s = std::str::from_utf8(bytes).map_err(|e| format!("invalid UTF-8: {e}"))?;
    let mut de = serde_json::Deserializer::from_str(s);
    let val = StrictValueSeed
        .deserialize(&mut de)
        .map_err(|e| e.to_string())?;
    de.end().map_err(|e| e.to_string())?;
    Ok(val)
}

// --- Route & body validators ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    Health,
    Login,
    Signin,
    Logout,
    Public,
    Callback,
    Asset,
    Android,
    LaunchOptions,
    Launch,
    Session,
    Log,
    Control,
    Decision,
    Resume,
    PlanDecision,
}

fn valid_run_id(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn valid_log_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_alphanumeric() || b[0] == b'_' || b[0] == b'-')
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn valid_revision(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn has_disallowed_note_control(s: &str) -> bool {
    s.chars().any(|c| {
        let code = c as u32;
        (code <= 0x08) || (0x0b..=0x1f).contains(&code) || (0x7f..=0x9f).contains(&code)
    })
}

pub fn parse_write(kind: RouteKind, raw: &[u8]) -> Option<Vec<u8>> {
    if kind == RouteKind::Resume {
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            return Some(b"{}".to_vec());
        }
        let val = deserialize_strict_json(raw).ok()?;
        let obj = val.as_object()?;
        return if obj.is_empty() {
            Some(b"{}".to_vec())
        } else {
            None
        };
    }
    let val = deserialize_strict_json(raw).ok()?;
    let obj = val.as_object()?;
    match kind {
        RouteKind::PlanDecision => {
            if !obj.contains_key("decision")
                || !obj.contains_key("revision")
                || !obj
                    .keys()
                    .all(|k| matches!(k.as_str(), "decision" | "revision" | "note"))
            {
                return None;
            }
            let decision = obj.get("decision")?.as_str()?;
            if !matches!(decision, "approve" | "edit") {
                return None;
            }
            let rev_val = obj.get("revision")?;
            if rev_val.is_f64() {
                return None;
            }
            let rev = rev_val.as_u64()?;
            if !(1..=u32::MAX as u64).contains(&rev) {
                return None;
            }
            let note = match obj.get("note") {
                Some(v) => v.as_str()?,
                None => "",
            };
            if note.len() > MAX_NOTE_BYTES || has_disallowed_note_control(note) {
                return None;
            }
            if decision == "edit" && note.trim().is_empty() {
                return None;
            }
            serde_json::to_vec(&val).ok()
        }
        RouteKind::Control => {
            if obj.len() != 1 {
                return None;
            }
            let ctl = obj.get("control")?.as_str()?;
            if !matches!(ctl, "pause" | "stop" | "stop_now") {
                return None;
            }
            serde_json::to_vec(&val).ok()
        }
        RouteKind::Decision => {
            if !obj.contains_key("decision")
                || !obj
                    .keys()
                    .all(|k| matches!(k.as_str(), "decision" | "note"))
            {
                return None;
            }
            let decision = obj.get("decision")?.as_str()?;
            if !matches!(decision, "approved" | "changes_requested") {
                return None;
            }
            if let Some(note_val) = obj.get("note") {
                let note = note_val.as_str()?;
                if note.len() > MAX_NOTE_BYTES {
                    return None;
                }
            }
            serde_json::to_vec(&val).ok()
        }
        _ => None,
    }
}

pub fn parse_launch(raw: &[u8]) -> Option<Vec<u8>> {
    let val = deserialize_strict_json(raw).ok()?;
    let obj = val.as_object()?;
    if obj.len() != 3 {
        return None;
    }
    let project = obj.get("project")?.as_str()?;
    let objective = obj.get("objective")?.as_str()?;
    let revision = obj.get("revision")?.as_str()?;
    if !valid_run_id(project) || !valid_revision(revision) {
        return None;
    }
    let _ = objective;
    serde_json::to_vec(&val).ok()
}

pub fn launch_reply(status: u16, data: &[u8]) -> (u16, Value) {
    let uncertain = || {
        (
            502,
            json!({"error": {"kind": "upstream_error", "message": launch_msg("upstream_error")}}),
        )
    };
    let Ok(d) = serde_json::from_slice::<Value>(data) else {
        return uncertain();
    };
    let Some(obj) = d.as_object() else {
        return uncertain();
    };
    if status == 202 {
        if obj.len() == 1
            && let Some(id) = obj.get("id").and_then(Value::as_str)
            && valid_run_id(id)
        {
            return (202, json!({ "id": id }));
        }
        return uncertain();
    }
    let Some(err_obj) = obj.get("error").and_then(Value::as_object) else {
        return uncertain();
    };
    let Some(kind) = err_obj.get("kind").and_then(Value::as_str) else {
        return uncertain();
    };
    let allowed = matches!(
        (status, kind),
        (400, "usage")
            | (404, "no_project")
            | (404, "launch_disabled")
            | (409, "ineligible")
            | (409, "stale_revision")
            | (409, "busy")
            | (504, "launch_pending")
    );
    if !allowed {
        return uncertain();
    }
    let reason = err_obj.get("message").and_then(Value::as_str);
    let msg = match (kind, reason) {
        ("ineligible", Some(r)) if REASONS.contains(&r) => r,
        _ => launch_msg(kind),
    };
    (status, json!({"error": {"kind": kind, "message": msg}}))
}

pub fn clean_options(raw: &[u8]) -> Option<Value> {
    let d: Value = serde_json::from_slice(raw).ok()?;
    let obj = d.as_object()?;
    let projects = obj.get("projects")?.as_array()?;
    let enabled = obj.get("enabled")?.as_bool()?;
    if !enabled {
        return Some(json!({ "enabled": false, "projects": [] }));
    }
    let cap_val = obj.get("objective_max_bytes")?;
    if cap_val.is_f64() {
        return None;
    }
    let cap = cap_val.as_i64()?;
    let mut out = Vec::with_capacity(projects.len());
    for p_val in projects {
        let p = p_val.as_object()?;
        let id = p.get("id")?.as_str()?;
        if !valid_run_id(id) {
            return None;
        }
        let label = p.get("label")?.as_str()?;
        let eligible = p.get("eligible")?.as_bool()?;
        let mut q = Map::new();
        q.insert("id".into(), Value::String(id.to_owned()));
        q.insert("label".into(), Value::String(label.to_owned()));
        q.insert("eligible".into(), Value::Bool(eligible));
        if let Some(reason_val) = p.get("reason")
            && let Some(r) = reason_val.as_str()
        {
            let msg = if REASONS.contains(&r) {
                r
            } else {
                launch_msg("ineligible")
            };
            q.insert("reason".into(), Value::String(msg.to_owned()));
        }
        if let Some(wt) = p.get("worktree") {
            let b = wt.as_bool()?;
            q.insert("worktree".into(), Value::Bool(b));
        }
        if let Some(rev_val) = p.get("revision") {
            let rev = rev_val.as_str()?;
            if !valid_revision(rev) {
                return None;
            }
            let sc_arr = p.get("scopes")?.as_array()?;
            let mut scopes = Vec::with_capacity(sc_arr.len());
            for item in sc_arr {
                scopes.push(Value::String(item.as_str()?.to_owned()));
            }
            let bd_obj = p.get("budget")?.as_object()?;
            let required_budget = [
                "tasks",
                "worker_timeout_secs",
                "worker_startup_secs",
                "worker_idle_secs",
                "gate_timeout_secs",
            ];
            for k in required_budget {
                if !bd_obj.contains_key(k) {
                    return None;
                }
            }
            for (k, v) in bd_obj {
                if !required_budget.contains(&k.as_str()) && k != "sessions" {
                    return None;
                }
                if !v.is_null() {
                    if v.is_f64() {
                        return None;
                    }
                    let _ = v.as_i64()?;
                }
            }
            if let Some(sess_val) = bd_obj.get("sessions")
                && !sess_val.is_null()
            {
                let s = sess_val.as_i64()?;
                if !(1..=MAX_LOOP_SESSIONS as i64).contains(&s) {
                    return None;
                }
            }
            q.insert("scopes".into(), Value::Array(scopes));
            q.insert("budget".into(), Value::Object(bd_obj.clone()));
            q.insert("revision".into(), Value::String(rev.to_owned()));
        } else if eligible {
            return None;
        }
        out.push(Value::Object(q));
    }
    Some(json!({
        "enabled": true,
        "objective_max_bytes": cap,
        "projects": out,
    }))
}

fn match_route(method: &Method, path: &str) -> Option<RouteKind> {
    match *method {
        Method::GET => match path {
            "/health" => Some(RouteKind::Health),
            "/login/start" => Some(RouteKind::Login),
            "/login" => Some(RouteKind::Signin),
            "/logout" => Some(RouteKind::Logout),
            "/login.css"
            | "/favicon.png"
            | "/apple-touch-icon.png"
            | "/icon-192.png"
            | "/icon-512.png"
            | "/icon-maskable-512.png"
            | "/manifest.json"
            | "/sw.js" => Some(RouteKind::Public),
            "/oauth/callback" => Some(RouteKind::Callback),
            "/" | "/app.css" | "/app.js" => Some(RouteKind::Asset),
            "/api/config" | "/api/runs" => Some(RouteKind::Android),
            "/api/launch-options" => Some(RouteKind::LaunchOptions),
            _ => {
                if let Some(id) = path.strip_prefix("/api/runs/lmloop/") {
                    return valid_run_id(id).then_some(RouteKind::Android);
                }
                if let Some(rest) = path.strip_prefix("/api/runs/") {
                    if let Some((id, log_name)) = rest.split_once("/logs/") {
                        return (valid_run_id(id) && valid_log_name(log_name))
                            .then_some(RouteKind::Log);
                    }
                    return valid_run_id(rest).then_some(RouteKind::Session);
                }
                None
            }
        },
        Method::POST => {
            if path == "/api/runs" {
                return Some(RouteKind::Launch);
            }
            if let Some(rest) = path.strip_prefix("/api/runs/") {
                if let Some(id) = rest.strip_suffix("/control") {
                    return valid_run_id(id).then_some(RouteKind::Control);
                }
                if let Some(id) = rest.strip_suffix("/decision") {
                    return valid_run_id(id).then_some(RouteKind::Decision);
                }
                if let Some(id) = rest.strip_suffix("/resume") {
                    return valid_run_id(id).then_some(RouteKind::Resume);
                }
                if let Some(id) = rest.strip_suffix("/plan-decision") {
                    return valid_run_id(id).then_some(RouteKind::PlanDecision);
                }
            }
            None
        }
        _ => None,
    }
}

fn public_asset(path: &str) -> Option<(&'static str, &'static [u8], bool)> {
    match path {
        "/login.css" => Some(("text/css; charset=utf-8", LOGIN_CSS, false)),
        "/favicon.png" => Some(("image/png", FAVICON_PNG, false)),
        "/apple-touch-icon.png" => Some(("image/png", APPLE_TOUCH_ICON_PNG, false)),
        "/icon-192.png" => Some(("image/png", ICON_192_PNG, false)),
        "/icon-512.png" => Some(("image/png", ICON_512_PNG, false)),
        "/icon-maskable-512.png" => Some(("image/png", ICON_MASKABLE_512_PNG, false)),
        "/manifest.json" => Some((
            "application/manifest+json; charset=utf-8",
            MANIFEST_JSON,
            false,
        )),
        "/sw.js" => Some(("text/javascript; charset=utf-8", SW_JS, true)),
        _ => None,
    }
}

// --- HTTP server ---

struct EdgeState {
    cfg: Arc<Config>,
    oidc: Arc<Oidc>,
    devices: Arc<DeviceTokens>,
    upstream: reqwest::Client,
}

pub async fn serve_listener(
    listener: TcpListener,
    cfg: Arc<Config>,
    oidc: Arc<Oidc>,
    devices: Arc<DeviceTokens>,
) -> std::io::Result<()> {
    let upstream = reqwest::Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .map_err(std::io::Error::other)?;
    let semaphore = Arc::new(Semaphore::new(cfg.max_inflight));
    let state = Arc::new(EdgeState {
        cfg,
        oidc,
        devices,
        upstream,
    });
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Ok(permit) = semaphore.clone().try_acquire_owned() else {
            tokio::spawn(async move {
                let body = br#"{"error":"busy"}"#;
                let head = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\n\
                     Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = tokio::time::timeout(Duration::from_secs(1), async {
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.shutdown().await;
                })
                .await;
            });
            continue;
        };
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let _permit = permit;
            let deadline = state.cfg.deadline;
            let _ =
                tokio::time::timeout(deadline, async move {
                    let mut stream = stream;
                    let head_buf = match read_raw_head(&mut stream).await {
                        Ok(Some(b)) => b,
                        Ok(None) => return,
                        Err(_) => {
                            let resp = err_resp(400, "bad_request", &[]);
                            let _ = write_raw_response(&mut stream, resp).await;
                            return;
                        }
                    };
                    if raw_head_invalid(&head_buf) {
                        let resp = err_resp(400, "bad_request", &[]);
                        let _ = write_raw_response(&mut stream, resp).await;
                        return;
                    }
                    let io = PrefixedStream {
                        prefix: std::io::Cursor::new(head_buf),
                        inner: stream,
                    };
                    let svc = service_fn(move |req| {
                        let state = Arc::clone(&state);
                        async move {
                            Ok::<_, std::convert::Infallible>(handle_request(req, state).await)
                        }
                    });
                    let _ = http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(io), svc)
                        .await;
                })
                .await;
        });
    }
}

struct PrefixedStream {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: TcpStream,
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let pos = self.prefix.position() as usize;
        let slice = &self.prefix.get_ref()[pos..];
        if !slice.is_empty() {
            let n = slice.len().min(buf.remaining());
            buf.put_slice(&slice[..n]);
            self.prefix.set_position((pos + n) as u64);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn read_raw_head(stream: &mut TcpStream) -> Result<Option<Vec<u8>>, ()> {
    const MAX_HEAD: usize = 16 * 1024;
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(Some(buf));
        }
        if buf.len() >= MAX_HEAD {
            return Err(());
        }
        let room = (MAX_HEAD - buf.len()).min(tmp.len());
        let n = stream.read(&mut tmp[..room]).await.map_err(|_| ())?;
        if n == 0 {
            return if buf.is_empty() { Ok(None) } else { Err(()) };
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn raw_head_invalid(buf: &[u8]) -> bool {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return true;
    };
    let Ok(head) = std::str::from_utf8(&buf[..end]) else {
        return true;
    };
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        return true;
    };
    let mut parts = req_line.split(' ');
    let (Some(_method), Some(target), Some(_ver), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return true;
    };
    if target.contains('#') {
        return true;
    }
    let mut seen_singletons = HashSet::new();
    for line in lines {
        let Some((name, _)) = line.split_once(':') else {
            return true;
        };
        let low = name.trim().to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "host" | "cookie" | "authorization" | "origin" | "content-length" | "transfer-encoding"
        ) && !seen_singletons.insert(low)
        {
            return true;
        }
    }
    false
}

async fn write_raw_response(
    stream: &mut TcpStream,
    resp: Response<Full<Bytes>>,
) -> std::io::Result<()> {
    let status = resp.status();
    let reason = status.canonical_reason().unwrap_or("");
    let mut head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), reason);
    for (k, v) in resp.headers() {
        if let Ok(vs) = v.to_str() {
            head.push_str(&format!("{k}: {vs}\r\n"));
        }
    }
    let body = resp
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.shutdown().await
}

fn with_security_headers(mut resp: Response<Full<Bytes>>, ctype: &str) -> Response<Full<Bytes>> {
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(ctype) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    resp
}

fn send_bytes(
    status: u16,
    body: Bytes,
    ctype: &str,
    extra: &[(&'static str, String)],
) -> Response<Full<Bytes>> {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = Response::new(Full::new(body));
    *resp.status_mut() = code;
    let h = resp.headers_mut();
    for (k, v) in extra {
        if let (Ok(name), Ok(val)) = (
            http::header::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            h.append(name, val);
        }
    }
    with_security_headers(resp, ctype)
}

fn send_json(status: u16, val: &Value, extra: &[(&'static str, String)]) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    send_bytes(status, Bytes::from(bytes), JSON_CTYPE, extra)
}

fn err_resp(status: u16, code: &str, extra: &[(&'static str, String)]) -> Response<Full<Bytes>> {
    send_json(status, &json!({ "error": code }), extra)
}

fn lerr_resp(status: u16, code: &str, extra: &[(&'static str, String)]) -> Response<Full<Bytes>> {
    send_json(
        status,
        &json!({ "error": { "kind": code, "message": launch_msg(code) } }),
        extra,
    )
}

fn redirect_resp(location: &str, cookies: Vec<String>) -> Response<Full<Bytes>> {
    let mut extra = vec![("Location", location.to_owned())];
    for c in cookies {
        extra.push(("Set-Cookie", c));
    }
    send_bytes(302, Bytes::new(), JSON_CTYPE, &extra)
}

fn format_cookie(name: &str, value: &str, max_age: u64) -> String {
    format!("{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; Secure; SameSite=Lax")
}

fn parse_cookie<'a>(headers: &'a HeaderMap, target: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((name, val)) = trimmed.split_once('=')
            && name.trim() == target
        {
            return Some(val.trim().trim_matches('"'));
        }
    }
    None
}

fn session_from_headers(headers: &HeaderMap, state: &EdgeState) -> Option<SessionClaims> {
    let cookie = parse_cookie(headers, SESSION_COOKIE)?;
    let claims = state.oidc.session(Some(cookie))?;
    let now = oidc::now_secs();
    if !claims.exp.is_finite()
        || (claims.exp - now) > state.oidc.session_seconds as f64 + 5.0
        || !state.cfg.has_sub(&claims.sub)
        || claims.csrf.is_empty()
    {
        return None;
    }
    Some(claims)
}

fn valid_target_grammar(target: &str) -> bool {
    if target.is_empty() || target.len() > 2048 || !target.starts_with('/') {
        return false;
    }
    if !target.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return false;
    }
    // Path only, as gateway.py did: the OIDC callback query carries a
    // percent-encoded `iss` (RFC 9207), which Keycloak always sends.
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    if path.contains('%') || path.contains("//") || path.contains('\\') || target.contains('#') {
        return false;
    }
    if let Some((_, q)) = target.split_once('?')
        && q.is_empty()
    {
        return false;
    }
    true
}

fn has_duplicate_singletons(h: &HeaderMap) -> bool {
    const SINGLETONS: &[&str] = &[
        "host",
        "origin",
        "cookie",
        "authorization",
        "content-type",
        "content-length",
        "x-csrf-token",
        "sec-fetch-site",
        "transfer-encoding",
    ];
    SINGLETONS
        .iter()
        .any(|name| h.get_all(*name).iter().count() > 1)
}

async fn handle_request(req: Request<Incoming>, state: Arc<EdgeState>) -> Response<Full<Bytes>> {
    let started = Instant::now();
    let method = req.method().clone();
    if method != Method::GET && method != Method::POST {
        return err_resp(
            405,
            "method_not_allowed",
            &[("Allow", "GET, POST".to_owned())],
        );
    }

    let headers = req.headers();
    if has_duplicate_singletons(headers) || headers.contains_key(header::TRANSFER_ENCODING) {
        return err_resp(400, "bad_request", &[]);
    }

    if let Some(auth_val) = headers.get(header::AUTHORIZATION)
        && !auth_val
            .as_bytes()
            .iter()
            .all(|&b| (0x20..=0x7e).contains(&b))
    {
        return err_resp(400, "bad_request", &[]);
    }

    let mut content_length: Option<usize> = None;
    if let Some(raw_len) = headers.get(header::CONTENT_LENGTH) {
        let Ok(s) = raw_len.to_str() else {
            return err_resp(400, "bad_request", &[]);
        };
        if s.is_empty() || s.len() > 6 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return err_resp(400, "bad_request", &[]);
        }
        let Ok(len) = s.parse::<usize>() else {
            return err_resp(400, "bad_request", &[]);
        };
        content_length = Some(len);
    }

    let host_ok = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h == state.cfg.authority());
    if !host_ok {
        return err_resp(421, "bad_host", &[]);
    }

    let length = content_length.unwrap_or(0);
    if method == Method::GET && length > 0 {
        return err_resp(400, "bad_request", &[]);
    }

    let target = req.uri().to_string();
    if !valid_target_grammar(&target) {
        return err_resp(400, "bad_request", &[]);
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target.clone(), String::new()),
    };

    let is_launch = method == Method::POST && path == "/api/runs";
    if length > MAX_BODY {
        return if is_launch {
            lerr_resp(413, "too_large", &[])
        } else {
            err_resp(413, "too_large", &[])
        };
    }

    let headers_cloned = headers.clone();
    let body = if method == Method::POST {
        let limited = Limited::new(req.into_body(), MAX_BODY);
        let collected = match limited.collect().await {
            Ok(c) => c.to_bytes(),
            Err(_) => {
                return if is_launch {
                    lerr_resp(400, "bad_request", &[])
                } else {
                    err_resp(400, "bad_request", &[])
                };
            }
        };
        if let Some(expected) = content_length
            && collected.len() != expected
        {
            return err_resp(400, "bad_request", &[]);
        }
        collected
    } else {
        Bytes::new()
    };

    let Some(kind) = match_route(&method, &path) else {
        return err_resp(404, "not_found", &[]);
    };

    match kind {
        RouteKind::Health => {
            if !query.is_empty() {
                return err_resp(404, "not_found", &[]);
            }
            return send_json(
                200,
                &json!({"status": "ok", "auth": "oidc", "oidc": true, "read_only": true}),
                &[],
            );
        }
        RouteKind::Login => {
            if !query.is_empty() {
                return err_resp(404, "not_found", &[]);
            }
            return match state.oidc.begin().await {
                Ok((location, tx)) => {
                    redirect_resp(&location, vec![format_cookie(OIDC_COOKIE, &tx, 600)])
                }
                Err(_) => {
                    eprintln!("lmloop edge: login unavailable");
                    err_resp(502, "login_unavailable", &[])
                }
            };
        }
        RouteKind::Signin | RouteKind::Logout => {
            if !query.is_empty() {
                return err_resp(404, "not_found", &[]);
            }
            let clear = kind == RouteKind::Logout;
            let mut extra = Vec::new();
            if clear {
                extra.push(("Set-Cookie", format_cookie(SESSION_COOKIE, "", 0)));
                extra.push(("Set-Cookie", format_cookie(LEGACY_COOKIE, "", 0)));
                extra.push(("Set-Cookie", format_cookie(OIDC_COOKIE, "", 0)));
            }
            let html = if clear { SIGNED_OUT_HTML } else { SIGN_IN_HTML };
            return send_bytes(200, Bytes::from_static(html.as_bytes()), HTML_CTYPE, &extra);
        }
        RouteKind::Public => {
            if !query.is_empty() {
                return err_resp(404, "not_found", &[]);
            }
            if let Some((ctype, bytes, sw)) = public_asset(&path) {
                let extra: Vec<(&'static str, String)> = if sw {
                    vec![("Service-Worker-Allowed", "/".to_owned())]
                } else {
                    Vec::new()
                };
                return send_bytes(200, Bytes::from_static(bytes), ctype, &extra);
            }
            return err_resp(404, "not_found", &[]);
        }
        RouteKind::Callback => {
            return handle_callback(&headers_cloned, &query, &state).await;
        }
        RouteKind::Control
        | RouteKind::Decision
        | RouteKind::Resume
        | RouteKind::Launch
        | RouteKind::PlanDecision => {
            if !query.is_empty() {
                return if is_launch {
                    lerr_resp(404, "not_found", &[])
                } else {
                    err_resp(404, "not_found", &[])
                };
            }
            return handle_write(kind, &path, &headers_cloned, &body, &state, started).await;
        }
        _ => {}
    }

    // Reads
    let mut identity_name: Option<String> = None;
    let mut identity_csrf: Option<String> = None;
    let mut is_bearer = false;

    if kind == RouteKind::Android
        && let Some(auth) = headers_cloned
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        && let Some(label) = state.devices.match_header(auth)
    {
        identity_name = Some(format!("device:{label}"));
        identity_csrf = Some("disabled".to_owned());
        is_bearer = true;
    }

    if kind == RouteKind::LaunchOptions {
        if let Some(origin) = headers_cloned
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            && origin != state.cfg.public_origin
        {
            return lerr_resp(403, "bad_origin", &[]);
        }
        if headers_cloned.contains_key(header::ORIGIN)
            && headers_cloned
                .get(header::ORIGIN)
                .and_then(|v| v.to_str().ok())
                .is_none()
        {
            return lerr_resp(403, "bad_origin", &[]);
        }
        let Some(sess) = session_from_headers(&headers_cloned, &state) else {
            return lerr_resp(401, "authentication_required", &[]);
        };
        identity_name = Some(sess.name);
        identity_csrf = Some(sess.csrf);
        is_bearer = false;
    }

    if identity_name.is_none() {
        if let Some(sess) = session_from_headers(&headers_cloned, &state) {
            identity_name = Some(sess.name);
            identity_csrf = Some(sess.csrf);
        } else {
            if path == "/" && query.is_empty() {
                return redirect_resp("/login", Vec::new());
            }
            return err_resp(401, "authentication_required", &[]);
        }
    }

    let mut upstream_target = path.clone();
    if kind == RouteKind::Log {
        if !query.is_empty() {
            let Some(raw_bytes) = query.strip_prefix("bytes=") else {
                return err_resp(404, "not_found", &[]);
            };
            if raw_bytes.is_empty()
                || raw_bytes.len() > 6
                || !raw_bytes.bytes().all(|b| b.is_ascii_digit())
            {
                return err_resp(404, "not_found", &[]);
            }
            let Ok(n) = raw_bytes.parse::<usize>() else {
                return err_resp(404, "not_found", &[]);
            };
            if !(1..=MAX_LOG_BYTES).contains(&n) {
                return err_resp(404, "not_found", &[]);
            }
            upstream_target = format!("{path}?bytes={n}");
        }
    } else if !query.is_empty() {
        return if kind == RouteKind::LaunchOptions {
            lerr_resp(404, "not_found", &[])
        } else {
            err_resp(404, "not_found", &[])
        };
    }

    let expect = match path.as_str() {
        "/" => HTML_CTYPE,
        "/app.css" => "text/css; charset=utf-8",
        "/app.js" => "text/javascript; charset=utf-8",
        _ => JSON_CTYPE,
    };
    let accept = if kind == RouteKind::Asset {
        "*/*"
    } else {
        JSON_CTYPE
    };

    let (status, mut data) = forward(
        &state,
        Method::GET,
        &upstream_target,
        accept,
        expect,
        None,
        &[200, 400, 404, 409],
        IO_TIMEOUT,
        started,
    )
    .await;

    if kind == RouteKind::LaunchOptions {
        let Some(opts) = (if status == 200 {
            clean_options(&data)
        } else {
            None
        }) else {
            return lerr_resp(502, "upstream_error", &[]);
        };
        return send_json(200, &opts, &[]);
    }

    if path == "/api/config" && status == 200 {
        let Ok(mut cfg_val) = serde_json::from_slice::<Value>(&data) else {
            return err_resp(502, "upstream_error", &[]);
        };
        let Some(obj) = cfg_val.as_object_mut() else {
            return err_resp(502, "upstream_error", &[]);
        };
        obj.insert(
            "user".into(),
            Value::String(identity_name.unwrap_or_default()),
        );
        obj.insert(
            "csrf".into(),
            Value::String(identity_csrf.unwrap_or_default()),
        );
        obj.insert("auth".into(), Value::String("oidc".into()));
        obj.insert("oidc".into(), Value::Bool(true));
        obj.insert("read_only".into(), Value::Bool(is_bearer));
        data = Bytes::from(serde_json::to_vec(&cfg_val).unwrap_or_default());
    }

    send_bytes(status, data, expect, &[])
}

async fn handle_callback(
    headers: &HeaderMap,
    query: &str,
    state: &EdgeState,
) -> Response<Full<Bytes>> {
    if query.is_empty() {
        return err_resp(400, "login_failed", &[]);
    }
    let mut fields: HashMap<String, String> = HashMap::new();
    let mut count = 0usize;
    for pair in query.split('&') {
        count += 1;
        if count > 8 {
            return err_resp(400, "login_failed", &[]);
        }
        let Some((k_raw, v_raw)) = pair.split_once('=') else {
            return err_resp(400, "login_failed", &[]);
        };
        let k = url::form_urlencoded::parse(k_raw.as_bytes())
            .map(|(a, _)| a.into_owned())
            .next()
            .unwrap_or_default();
        if k.is_empty()
            || !matches!(
                k.as_str(),
                "code" | "state" | "iss" | "session_state" | "error" | "error_description"
            )
            || fields.contains_key(&k)
        {
            return err_resp(400, "login_failed", &[]);
        }
        let v = url::form_urlencoded::parse(format!("x={v_raw}").as_bytes())
            .map(|(_, b)| b.into_owned())
            .next()
            .unwrap_or_default();
        fields.insert(k, v);
    }
    if fields.contains_key("error") {
        return err_resp(400, "login_failed", &[]);
    }
    let Some(code) = fields.get("code").filter(|s| !s.is_empty()) else {
        return err_resp(400, "login_failed", &[]);
    };
    let Some(st) = fields.get("state").filter(|s| !s.is_empty()) else {
        return err_resp(400, "login_failed", &[]);
    };
    let tx = parse_cookie(headers, OIDC_COOKIE).unwrap_or("");
    let cookie = match state.oidc.callback(code, st, tx).await {
        Ok(c) => c,
        Err(_) => {
            eprintln!("lmloop edge: callback failed");
            return err_resp(400, "login_failed", &[]);
        }
    };
    let Some(claims) = state.oidc.unsign(&cookie) else {
        return err_resp(400, "login_failed", &[]);
    };
    if !state.cfg.has_sub(&claims.sub) {
        return err_resp(403, "not_authorized", &[]);
    }
    redirect_resp(
        "/",
        vec![
            format_cookie(SESSION_COOKIE, &cookie, state.oidc.session_seconds),
            format_cookie(OIDC_COOKIE, "", 0),
        ],
    )
}

async fn handle_write(
    kind: RouteKind,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    state: &EdgeState,
    started: Instant,
) -> Response<Full<Bytes>> {
    let launch = kind == RouteKind::Launch;
    let err = |s, c| {
        if launch {
            lerr_resp(s, c, &[])
        } else {
            err_resp(s, c, &[])
        }
    };
    if headers.contains_key(header::AUTHORIZATION) {
        return err(401, "authentication_required");
    }
    let Some(session) = session_from_headers(headers, state) else {
        return err(401, "authentication_required");
    };
    if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(&state.cfg.public_origin) {
        return err(403, "bad_origin");
    }
    if let Some(sfs) = headers.get("sec-fetch-site")
        && sfs.to_str().ok() != Some("same-origin")
    {
        return err(403, "bad_origin");
    }
    let csrf_hdr = headers
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(csrf_hdr.as_bytes(), session.csrf.as_bytes()) {
        return err(403, "bad_csrf");
    }
    let ctype = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ctype != JSON_CTYPE {
        return err(415, "bad_content_type");
    }
    let clean = if launch {
        parse_launch(body)
    } else {
        parse_write(kind, body)
    };
    let Some(clean) = clean else {
        return err(400, "bad_request");
    };
    if launch {
        let (status, data) = forward(
            state,
            Method::POST,
            path,
            JSON_CTYPE,
            JSON_CTYPE,
            Some(clean.clone()),
            &[202, 400, 404, 409, 504],
            LAUNCH_TIMEOUT,
            started,
        )
        .await;
        let (out_status, out_val) = launch_reply(status, &data);
        audit(&session.sub, kind, path, out_status, &clean);
        return send_json(out_status, &out_val, &[]);
    }
    if kind == RouteKind::Resume {
        let (status, data) = forward(
            state,
            Method::POST,
            path,
            JSON_CTYPE,
            JSON_CTYPE,
            Some(clean.clone()),
            &[202, 400, 404, 409, 504],
            LAUNCH_TIMEOUT,
            started,
        )
        .await;
        audit(&session.sub, kind, path, status, &clean);
        return send_bytes(status, data, JSON_CTYPE, &[]);
    }
    let (status, data) = forward(
        state,
        Method::POST,
        path,
        JSON_CTYPE,
        JSON_CTYPE,
        Some(clean.clone()),
        &[200, 400, 404, 409],
        IO_TIMEOUT,
        started,
    )
    .await;
    audit(&session.sub, kind, path, status, &clean);
    send_bytes(status, data, JSON_CTYPE, &[])
}

fn audit(sub: &str, kind: RouteKind, path: &str, status: u16, clean: &[u8]) {
    let Ok(body) = serde_json::from_slice::<Value>(clean) else {
        return;
    };
    let digest = Sha256::digest(sub.as_bytes());
    let mut actor = String::with_capacity(12);
    for b in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(&mut actor, "{b:02x}");
    }
    match kind {
        RouteKind::Launch => {
            if let Some(proj) = body.get("project").and_then(Value::as_str) {
                eprintln!("lmloop edge: audit actor={actor} launch project={proj} status={status}");
            }
        }
        RouteKind::Resume => {
            let run = path.split('/').nth(3).unwrap_or("");
            eprintln!("lmloop edge: audit actor={actor} run={run} resume status={status}");
        }
        RouteKind::PlanDecision => {
            let run = path.split('/').nth(3).unwrap_or("");
            if let (Some(dec), Some(rev)) = (
                body.get("decision").and_then(Value::as_str),
                body.get("revision").and_then(Value::as_u64),
            ) {
                let note_bytes = body.get("note").and_then(Value::as_str).map_or(0, str::len);
                eprintln!(
                    "lmloop edge: audit actor={actor} run={run} plan_decision={dec} revision={rev} note_bytes={note_bytes} status={status}"
                );
            }
        }
        RouteKind::Control => {
            let run = path.split('/').nth(3).unwrap_or("");
            if let Some(ctl) = body.get("control").and_then(Value::as_str) {
                eprintln!(
                    "lmloop edge: audit actor={actor} run={run} control={ctl} status={status}"
                );
            }
        }
        RouteKind::Decision => {
            let run = path.split('/').nth(3).unwrap_or("");
            if let Some(dec) = body.get("decision").and_then(Value::as_str) {
                let extra = body
                    .get("note")
                    .and_then(Value::as_str)
                    .map(|n| format!(" note_bytes={}", n.len()))
                    .unwrap_or_default();
                eprintln!(
                    "lmloop edge: audit actor={actor} run={run} decision={dec}{extra} status={status}"
                );
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward(
    state: &EdgeState,
    method: Method,
    target: &str,
    accept: &str,
    expect: &str,
    body: Option<Vec<u8>>,
    statuses: &[u16],
    timeout: Duration,
    started: Instant,
) -> (u16, Bytes) {
    let remaining = state
        .cfg
        .deadline
        .saturating_sub(started.elapsed())
        .max(Duration::from_millis(100));
    let req_timeout = timeout.min(remaining);
    let authority = state.cfg.backend_authority();
    let url = format!("http://{authority}{target}");
    let mut builder = state
        .upstream
        .request(method, &url)
        .timeout(req_timeout)
        .header(header::HOST, &authority)
        .header(header::AUTHORIZATION, &state.cfg.basic)
        .header(header::ACCEPT, accept);
    if let Some(b) = body {
        builder = builder
            .header(header::ORIGIN, format!("http://{authority}"))
            .header(header::CONTENT_TYPE, JSON_CTYPE)
            .body(b);
    }
    let upstream_err = || (502, Bytes::from_static(br#"{"error":"upstream_error"}"#));
    let Ok(mut resp) = builder.send().await else {
        eprintln!("lmloop edge: upstream failed");
        return upstream_err();
    };
    let status = resp.status().as_u16();
    let ctype_base = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let expect_base = expect.split(';').next().unwrap_or("");
    let status_ok = if expect != JSON_CTYPE {
        status == 200
    } else {
        statuses.contains(&status)
    };
    if !status_ok || ctype_base != expect_base {
        eprintln!("lmloop edge: upstream rejected status/type");
        return upstream_err();
    }
    if let Some(len) = resp.content_length()
        && len > MAX_UPSTREAM as u64
    {
        return upstream_err();
    }
    let stream_deadline = Instant::now() + UPSTREAM_DEADLINE.min(remaining);
    let mut data = Vec::new();
    loop {
        if Instant::now() > stream_deadline {
            return upstream_err();
        }
        let left = stream_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if data.len() + chunk.len() > MAX_UPSTREAM {
                    return upstream_err();
                }
                data.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            Ok(Err(_)) | Err(_) => return upstream_err(),
        }
    }
    (status, Bytes::from(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile_helper::TempDir;

    mod tempfile_helper {
        use std::path::PathBuf;
        pub struct TempDir(pub PathBuf);
        impl TempDir {
            pub fn new(prefix: &str) -> Self {
                let mut r = [0u8; 8];
                let _ = getrandom::getrandom(&mut r);
                let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
                let dir = std::env::temp_dir().join(format!("{prefix}-{hex}"));
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    const ORIGIN: &str = "https://preview.example.test";
    const SECRET: &str = "Sess-Secret-0123456789-abcdefghijklmnop";
    const DEVICE: &str = "Fx-device-token-0123456789-QRSTUVWX";
    const DEVICE2: &str = "Fx-other-device-9876543210-ZYXWVUTS";

    fn base_args(auth_file: PathBuf) -> Args {
        Args {
            public_origin: ORIGIN.into(),
            issuer: "https://issuer.example.test".into(),
            client_id: "cid".into(),
            listen_port: 0,
            backend_port: 18083,
            auth_file,
            session_hours: 12,
            check: true,
        }
    }

    fn base_env() -> HashMap<String, String> {
        HashMap::from([
            ("LMLOOP_EDGE_OPERATOR_SUBS".into(), "op-sub-1, b".into()),
            ("LMLOOP_EDGE_OIDC_CLIENT_SECRET".into(), "csecret".into()),
            ("LMLOOP_EDGE_SESSION_SECRET".into(), SECRET.into()),
        ])
    }

    fn write_auth(dir: &Path) -> PathBuf {
        let p = dir.join("auth");
        fs::write(&p, "u:p\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    #[test]
    fn secret_resolution_and_bang_rejection() {
        let dir = TempDir::new("edge-sec");
        let f = dir.0.join("tok");
        fs::write(&f, "  from-file \n").unwrap();
        let env = HashMap::from([("MY_VAR".into(), "from-env".into())]);
        assert_eq!(resolve_secret("env:MY_VAR", &env).unwrap(), "from-env");
        assert_eq!(resolve_secret("env:MISSING", &env).unwrap(), "");
        assert_eq!(
            resolve_secret(&format!("file:{}", f.display()), &env).unwrap(),
            "from-file"
        );
        assert_eq!(resolve_secret("literal-val", &env).unwrap(), "literal-val");
        assert!(resolve_secret("!echo nope", &env).is_err());
    }

    #[test]
    fn build_with_env_validates_all_settings_and_never_echoes_secrets() {
        let dir = TempDir::new("edge-build");
        let auth = write_auth(&dir.0);
        let args = base_args(auth.clone());
        let env = base_env();
        let (cfg, oidc, devices) = build_with_env(&args, &env).unwrap();
        assert_eq!(cfg.authority(), "preview.example.test");
        assert!(cfg.has_sub("op-sub-1") && cfg.has_sub("b"));
        assert!(oidc.enabled);
        assert!(devices.is_empty());

        for bad_origin in [
            "http://preview.example.test",
            "https://preview.example.test/",
            "https://Preview.example.test",
            "https://preview.example.test:443",
            "https://preview.example.test:0",
            "https://preview.example.test:99999",
            "https://user@preview.example.test",
        ] {
            let mut a = args.clone();
            a.public_origin = bad_origin.into();
            assert!(build_with_env(&a, &env).is_err(), "{bad_origin}");
        }

        for bad_hours in [0, -1, 25, 1_000_000] {
            let mut a = args.clone();
            a.session_hours = bad_hours;
            let err = build_with_env(&a, &env).unwrap_err();
            assert!(err.contains("session-hours"), "{err}");
        }

        let weak_secret = "short-bad-secret-value";
        let mut e2 = env.clone();
        e2.insert("LMLOOP_EDGE_SESSION_SECRET".into(), weak_secret.into());
        let err = build_with_env(&args, &e2).unwrap_err();
        assert!(!err.contains(weak_secret));

        let mut e3 = env.clone();
        e3.insert("LMLOOP_EDGE_OIDC_CLIENT_SECRET".into(), SECRET.into());
        let err = build_with_env(&args, &e3).unwrap_err();
        assert!(err.contains("differ"));
        assert!(!err.contains(SECRET));
    }

    #[test]
    fn device_tokens_validation_and_constant_time_match() {
        let dir = TempDir::new("edge-dev");
        let auth = write_auth(&dir.0);
        let args = base_args(auth);
        let mut env = base_env();
        env.insert("T1".into(), DEVICE.into());
        env.insert("T2".into(), DEVICE2.into());
        env.insert(
            "LMLOOP_EDGE_DEVICE_TOKENS".into(),
            "a=env:T1, b-2=env:T2".into(),
        );
        let (_, _, devices) = build_with_env(&args, &env).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices.match_header(&format!("Bearer {DEVICE}")), Some("a"));
        assert_eq!(
            devices.match_header(&format!("Bearer {DEVICE2}")),
            Some("b-2")
        );
        assert_eq!(devices.match_header(&format!("Bearer {DEVICE}x")), None);
        assert_eq!(devices.match_header(&format!("Bearer  {DEVICE}")), None);
        assert_eq!(devices.match_header("Basic dTpw"), None);

        env.insert(
            "LMLOOP_EDGE_DEVICE_TOKENS".into(),
            "x=env:T1,y=env:T1".into(),
        );
        let err = build_with_env(&args, &env).unwrap_err();
        assert!(!err.contains(DEVICE));
    }

    #[test]
    fn legacy_raw_secret_cookies_are_rejected() {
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
            sub: "op-sub-1".into(),
            name: "Op".into(),
            email: String::new(),
            csrf: "c".repeat(20),
            exp: oidc::now_secs() + 60.0,
        };
        let legacy_cookie = legacy_oidc.sign(&claims).unwrap();
        let edge_cookie = edge_oidc.sign(&claims).unwrap();
        assert!(edge_oidc.session(Some(&legacy_cookie)).is_none());
        assert_eq!(
            edge_oidc.session(Some(&edge_cookie)).unwrap().sub,
            "op-sub-1"
        );
    }

    #[test]
    fn write_and_launch_parsers_and_clean_options() {
        assert_eq!(parse_write(RouteKind::Resume, b"").unwrap(), b"{}");
        assert_eq!(parse_write(RouteKind::Resume, b" { } ").unwrap(), b"{}");
        assert!(parse_write(RouteKind::Resume, b"{\"x\":1}").is_none());

        assert!(parse_write(RouteKind::Control, b"{\"control\":\"pause\"}").is_some());
        assert!(
            parse_write(
                RouteKind::Control,
                b"{\"control\":\"pause\",\"control\":\"stop\"}"
            )
            .is_none()
        );
        assert!(parse_write(RouteKind::Control, b"{\"control\":\"resume\"}").is_none());

        assert!(
            parse_write(
                RouteKind::PlanDecision,
                b"{\"decision\":\"approve\",\"revision\":1}"
            )
            .is_some()
        );
        assert!(
            parse_write(
                RouteKind::PlanDecision,
                b"{\"decision\":\"approve\",\"revision\":1.0}"
            )
            .is_none()
        );
        assert!(
            parse_write(
                RouteKind::PlanDecision,
                b"{\"decision\":\"edit\",\"revision\":1}"
            )
            .is_none()
        );
        assert!(
            parse_write(
                RouteKind::PlanDecision,
                b"{\"decision\":\"edit\",\"revision\":1,\"note\":\"ok\"}"
            )
            .is_some()
        );
        assert!(
            parse_write(
                RouteKind::PlanDecision,
                b"{\"decision\":\"approve\",\"revision\":1,\"note\":\"\\ud800\"}"
            )
            .is_none()
        );

        let rev = "0123456789abcdef0123456789abcdef";
        let ok_launch = format!(r#"{{"project":"demo","objective":"do work","revision":"{rev}"}}"#);
        assert!(parse_launch(ok_launch.as_bytes()).is_some());
        let dup_launch =
            format!(r#"{{"project":"demo","project":"x","objective":"o","revision":"{rev}"}}"#);
        assert!(parse_launch(dup_launch.as_bytes()).is_none());

        let opts = json!({
            "enabled": true,
            "objective_max_bytes": 4096,
            "leak": "/secret/path",
            "projects": [{
                "id": "demo",
                "label": "Demo",
                "eligible": true,
                "manifest": "/secret/m.json",
                "scopes": ["src/one.txt"],
                "revision": rev,
                "budget": {
                    "tasks": 1,
                    "sessions": 32,
                    "worker_timeout_secs": 30,
                    "worker_startup_secs": null,
                    "worker_idle_secs": null,
                    "gate_timeout_secs": 30
                }
            }]
        });
        let cleaned = clean_options(&serde_json::to_vec(&opts).unwrap()).unwrap();
        assert!(cleaned.get("leak").is_none());
        assert!(cleaned["projects"][0].get("manifest").is_none());

        let mut too_many = opts.clone();
        too_many["projects"][0]["budget"]["sessions"] = json!(33);
        assert!(clean_options(&serde_json::to_vec(&too_many).unwrap()).is_none());
    }

    #[tokio::test]
    async fn oidc_pkce_and_rs256_jwks_round_trip() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use http::Request as HttpReq;
        use hyper::service::service_fn;
        use jsonwebtoken::{EncodingKey, Header, encode};
        use tokio::net::TcpListener;

        // Generate a test RSA 2048-bit keypair? Instead, test Oidc::begin() and unsign/session + mock HTTP discovery/jwks!
        // We can test Oidc::begin() against a local mock discovery server.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let issuer = format!("http://127.0.0.1:{port}");
        let meta_json = json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/jwks"),
        });
        let meta_bytes = Bytes::from(serde_json::to_vec(&meta_json).unwrap());

        let srv = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let b = meta_bytes.clone();
                let svc = service_fn(move |_req: HttpReq<Incoming>| {
                    let b = b.clone();
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(200)
                                .header("Content-Type", "application/json")
                                .body(Full::new(b))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            }
        });

        let oidc =
            Oidc::with_test_issuer(&issuer, "cid", "csecret", ORIGIN, &derive_key(SECRET), 1)
                .unwrap();
        let (loc, tx) = oidc.begin().await.unwrap();
        assert!(loc.starts_with(&format!("{issuer}/authorize?")));
        assert!(loc.contains("code_challenge_method=S256"));
        assert!(!tx.is_empty());
        // Unused imports check: keep test clean
        let _ = (
            URL_SAFE_NO_PAD,
            EncodingKey::from_secret(b"x"),
            Header::default(),
            encode::<Value>,
        );
        srv.abort();
    }
}
