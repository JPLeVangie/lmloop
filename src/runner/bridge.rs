//! Pinned one-endpoint relay: Unix socket -> one upstream URL.
//!
//! Allows exactly `POST <path>` with JSON body whose `"model"` == pinned model;
//! caps body size, request count, concurrency, per-request time and response size.
//! Injects the upstream key (read from stdin, never argv/env/disk), forwards no
//! client headers, hides upstream error bodies, logs metadata only.

use crate::runner::sse::{ProgressSink, SseDecoder};
use bytes::Bytes;
use clap::Args;
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use std::convert::Infallible;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::FromRawFd;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixListener;
use tokio::sync::{Semaphore, mpsc};

#[derive(Args)]
pub struct BridgeArgs {
    /// Unix domain socket path to listen on
    #[arg(long, value_name = "PATH")]
    pub sock: PathBuf,
    /// Full upstream URL incl. path, e.g. https://host/v1/chat/completions
    #[arg(long, value_name = "URL")]
    pub upstream: String,
    /// Pinned model name required in every request body
    #[arg(long)]
    pub model: String,
    /// Allowed request path
    #[arg(long, default_value = "/v1/chat/completions")]
    pub path: String,
    /// Metadata log path (empty disables logging)
    #[arg(long, default_value = "")]
    pub log: String,
    /// Inherited writable fd receiving 'ready\n' once listening
    #[arg(long, value_name = "FD")]
    pub ready_fd: Option<i32>,
    /// Read upstream bearer key from stdin
    #[arg(long)]
    pub key_stdin: bool,
    /// Max request body bytes
    #[arg(long, default_value_t = 1 << 20)]
    pub max_body: usize,
    /// Max response bytes per request
    #[arg(long, default_value_t = 16 << 20)]
    pub max_out: usize,
    /// Max total requests forwarded
    #[arg(long, default_value_t = 200)]
    pub max_requests: u64,
    /// Max concurrent upstream requests
    #[arg(long, default_value_t = 2)]
    pub max_concurrent: usize,
    /// Per-request wall time in seconds
    #[arg(long, default_value_t = 300.0)]
    pub max_secs: f64,
    /// If >0: no absolute per-request deadline; fail after this many seconds without upstream bytes
    #[arg(long, default_value_t = 0.0)]
    pub idle_secs: f64,
    /// Refuse requests that carry no tools (title/summary/compaction)
    #[arg(long)]
    pub block_aux: bool,
    /// Bridge exits after this many seconds
    #[arg(long, default_value_t = 3600.0)]
    pub lifetime: f64,
    /// Request bytes forwarded, all requests
    #[arg(long, default_value_t = 8 << 20)]
    pub max_total_in: usize,
    /// Response bytes relayed, all requests
    #[arg(long, default_value_t = 8 << 20)]
    pub max_total_out: usize,
    /// Refusals (and malformed/stalled requests) before the bridge closes everything
    #[arg(long, default_value_t = 20)]
    pub max_rejects: u64,
    /// Simultaneous connections handled; extras are closed unread
    #[arg(long, default_value_t = 4)]
    pub max_conns: usize,
    /// Absolute deadline in seconds to receive one whole request
    #[arg(long, default_value_t = 10.0)]
    pub read_secs: f64,
    /// Max metadata log bytes
    #[arg(long, default_value_t = 65536)]
    pub max_log_bytes: usize,
    /// Precreated 0600 (or shared 0620) file receiving count-only 'model\n' progress lines
    #[arg(long, value_name = "PATH")]
    pub progress_file: Option<PathBuf>,
    /// Opt in to shared 0620 progress file: its owning (backend) uid
    #[arg(long, requires = "writer_gid")]
    pub owner_uid: Option<u32>,
    /// Opt in to shared 0620 progress file: its dedicated writer gid
    #[arg(long, requires = "owner_uid")]
    pub writer_gid: Option<u32>,
    /// Refuse upstream responses whose reported `model` does not match `--model` (or its local suffix)
    #[arg(long)]
    pub enforce_upstream_model: bool,
}

struct LogSink {
    file: File,
    bytes: usize,
    max_bytes: usize,
    full: bool,
}

struct Counters {
    count: u64,
    active: usize,
    tin: usize,
    tout: usize,
    rejects: u64,
    timed_out: bool,
    closed: bool,
}

struct State {
    upstream: reqwest::Url,
    client: reqwest::Client,
    key: String,
    model: String,
    path: String,
    max_body: usize,
    max_out: usize,
    max_requests: u64,
    max_concurrent: usize,
    max_secs: f64,
    idle_secs: f64,
    block_aux: bool,
    max_total_in: usize,
    max_total_out: usize,
    max_rejects: u64,
    read_secs: f64,
    counters: StdMutex<Counters>,
    log: Option<StdMutex<LogSink>>,
    progress: Option<Arc<ProgressSink>>,
    enforce_upstream_model: bool,
}

impl State {
    fn write_log(&self, val: Value) {
        let Some(ref log_mutex) = self.log else {
            return;
        };
        let Ok(mut line) = serde_json::to_string(&val) else {
            return;
        };
        line.push('\n');
        let mut guard = log_mutex.lock().unwrap();
        if guard.full {
            return;
        }
        if guard.bytes + line.len() > guard.max_bytes {
            guard.full = true;
            line = "{\"log\":\"cap reached; further lines dropped\"}\n".to_string();
        }
        let _ = guard.file.write_all(line.as_bytes());
        guard.bytes += line.len();
    }

    fn reject(&self, why: &str) {
        let trip = {
            let mut c = self.counters.lock().unwrap();
            c.rejects += 1;
            let trip = c.rejects == self.max_rejects;
            c.closed = c.closed || trip;
            trip
        };
        if trip {
            self.write_log(json!({
                "closed": "reject budget",
                "last": why,
                "ts": now_ts(),
            }));
        }
    }

    fn is_closed(&self) -> bool {
        self.counters.lock().unwrap().closed
    }
}

fn now_ts() -> f64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    (secs * 1000.0).round() / 1000.0
}

fn open_log(path: &str, max_bytes: usize) -> Result<LogSink, String> {
    let abs = std::path::absolute(path).map_err(|e| format!("log rejected: {e}"))?;
    let parent = abs
        .parent()
        .ok_or_else(|| "log rejected: missing parent directory".to_string())?;
    let canon = fs::canonicalize(parent).map_err(|e| format!("log rejected: {e}"))?;
    if canon != parent {
        return Err("log rejected: parent directory must not traverse symlinks".into());
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("log rejected: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("log rejected: {e}"))?;
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_file()
        || meta.uid() != euid
        || meta.nlink() != 1
        || (meta.mode() & 0o177) != 0
    {
        return Err("must be private 0600 regular file, owned by us, one link".into());
    }
    Ok(LogSink {
        file,
        bytes: 0,
        max_bytes,
        full: false,
    })
}

fn classify(j: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let msgs = j.get("messages").and_then(Value::as_array);
    let msg_count = msgs.map_or(0, Vec::len);
    let mut sysmsg = String::new();
    if let Some(arr) = msgs {
        for x in arr {
            if let Some(obj) = x.as_object()
                && obj.get("role").and_then(Value::as_str) == Some("system")
                && let Some(content) = obj.get("content")
            {
                let text = match content.as_str() {
                    Some(s) => s.to_string(),
                    None => content.to_string(),
                };
                if !sysmsg.is_empty() {
                    sysmsg.push(' ');
                }
                let snippet: String = text.chars().take(4000).collect();
                sysmsg.push_str(&snippet.to_lowercase());
            }
        }
    }
    let hint = ["title", "summar", "compact"]
        .into_iter()
        .find(|k| sysmsg.contains(k));
    let nt = j.get("tools").and_then(Value::as_array).map_or(0, Vec::len);
    out.insert(
        "kind".into(),
        Value::String(if nt > 0 { "main" } else { "aux" }.into()),
    );
    out.insert("tools".into(), json!(nt));
    out.insert("msgs".into(), json!(msg_count));
    out.insert(
        "stream".into(),
        json!(j.get("stream").and_then(Value::as_bool) == Some(true)),
    );
    out.insert(
        "hint".into(),
        hint.map_or(Value::Null, |h| Value::String(h.into())),
    );
    out
}

struct Deny {
    status: u16,
    msg: &'static str,
}

impl Deny {
    fn new(status: u16, msg: &'static str) -> Self {
        Self { status, msg }
    }
}

fn reply_json(status: u16, msg: &str) -> Response<BoxBody<Bytes, io::Error>> {
    let body = serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default();
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header("Content-Type", "application/json")
        .header("Content-Length", body.len().to_string())
        .body(Full::new(Bytes::from(body)).map_err(|e| match e {}).boxed())
        .unwrap()
}

struct ChannelBody {
    rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.rx.poll_recv(cx)
    }
}

struct DeadlineReader<R> {
    inner: R,
    deadline: Pin<Box<tokio::time::Sleep>>,
    active: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
}

impl<R> DeadlineReader<R> {
    fn new(inner: R, secs: f64, active: Arc<AtomicBool>, timed_out: Arc<AtomicBool>) -> Self {
        let dur = Duration::from_secs_f64(secs.max(0.0));
        Self {
            inner,
            deadline: Box::pin(tokio::time::sleep(dur)),
            active,
            timed_out,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for DeadlineReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.active.load(Ordering::Relaxed) && Pin::new(&mut self.deadline).poll(cx).is_ready() {
            self.timed_out.store(true, Ordering::Relaxed);
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "read deadline",
            )));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<R: AsyncWrite + Unpin> AsyncWrite for DeadlineReader<R> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct ActiveGuard {
    state: Arc<State>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.state.counters.lock().unwrap().active -= 1;
    }
}

fn finalize_log(state: &State, r: &mut Map<String, Value>, method: &str, path: &str, t0: Instant) {
    r.insert("ts".into(), json!(now_ts()));
    let m: String = method.chars().take(8).collect();
    let p: String = path.chars().take(80).collect();
    r.insert("method".into(), Value::String(m));
    r.insert("path".into(), Value::String(p));
    r.insert("ms".into(), json!(t0.elapsed().as_millis() as u64));
    state.write_log(Value::Object(r.clone()));
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<State>,
    read_active: Arc<AtomicBool>,
    read_timed_out: Arc<AtomicBool>,
) -> Result<Response<BoxBody<Bytes, io::Error>>, Infallible> {
    let t0 = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path_and_query().map_or_else(
        || req.uri().path().to_string(),
        |pq| pq.as_str().to_string(),
    );

    let mut r = Map::new();
    r.insert("status".into(), json!(0));
    r.insert("model_ok".into(), Value::Null);
    r.insert("in".into(), json!(0));
    r.insert("out".into(), json!(0));

    match forward(req, &state, &read_active, t0, &mut r).await {
        Ok(resp) => Ok(resp),
        Err(d) => {
            read_active.store(false, Ordering::Relaxed);
            r.insert("status".into(), json!(d.status));
            state.reject(if read_timed_out.load(Ordering::Relaxed) {
                "read deadline"
            } else {
                d.msg
            });
            finalize_log(&state, &mut r, method.as_str(), &path, t0);
            Ok(reply_json(d.status, d.msg))
        }
    }
}

async fn forward(
    req: Request<Incoming>,
    state: &Arc<State>,
    read_active: &Arc<AtomicBool>,
    t0: Instant,
    r: &mut Map<String, Value>,
) -> Result<Response<BoxBody<Bytes, io::Error>>, Deny> {
    if req.method() != Method::POST {
        return Err(Deny::new(405, "method not allowed"));
    }
    let req_path = req
        .uri()
        .path_and_query()
        .map_or_else(|| req.uri().path(), |pq| pq.as_str());
    if req_path != state.path {
        return Err(Deny::new(403, "path not allowed"));
    }
    if req.headers().contains_key(http::header::TRANSFER_ENCODING) {
        return Err(Deny::new(411, "content-length required"));
    }
    let content_len = req
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .ok_or_else(|| Deny::new(411, "content-length required"))?;

    if content_len > state.max_body {
        return Err(Deny::new(413, "body too large"));
    }

    let method_str = req.method().as_str().to_string();
    let path_str = req_path.to_string();

    let collected = req
        .into_body()
        .collect()
        .await
        .map_err(|_| Deny::new(400, "short body"))?;
    read_active.store(false, Ordering::Relaxed);
    let body = collected.to_bytes();
    r.insert("in".into(), json!(body.len()));
    if body.len() != content_len {
        return Err(Deny::new(400, "short body"));
    }

    let parsed: Value = serde_json::from_slice(&body).map_err(|_| Deny::new(400, "bad body"))?;
    let model_val = parsed
        .as_object()
        .and_then(|o| o.get("model"))
        .ok_or_else(|| Deny::new(400, "bad body"))?;
    let model_ok = model_val.as_str() == Some(state.model.as_str());
    r.insert("model_ok".into(), json!(model_ok));
    if !model_ok {
        return Err(Deny::new(403, "model not allowed"));
    }

    let cls = classify(&parsed);
    let is_main = cls.get("kind").and_then(Value::as_str) == Some("main");
    r.extend(cls);
    if !is_main && state.block_aux {
        r.insert("blocked".into(), json!(true));
        return Err(Deny::new(403, "auxiliary request blocked"));
    }

    {
        let mut c = state.counters.lock().unwrap();
        if c.timed_out {
            r.insert("blocked".into(), json!("latched"));
            return Err(Deny::new(403, "forwarding closed after upstream timeout"));
        }
        if c.count >= state.max_requests {
            return Err(Deny::new(429, "request budget exhausted"));
        }
        if c.active >= state.max_concurrent {
            return Err(Deny::new(429, "busy"));
        }
        if c.tin + body.len() > state.max_total_in {
            return Err(Deny::new(429, "input budget exhausted"));
        }
        c.count += 1;
        c.active += 1;
        c.tin += body.len();
    }
    let active_guard = ActiveGuard {
        state: Arc::clone(state),
    };

    let deadline = if state.idle_secs > 0.0 {
        None
    } else {
        Some(t0 + Duration::from_secs_f64(state.max_secs))
    };

    let mut req_builder = state
        .client
        .post(state.upstream.clone())
        .header("Content-Type", "application/json")
        .header("Accept", "*/*")
        .body(body);
    if !state.key.is_empty() {
        req_builder = req_builder.header("Authorization", format!("Bearer {}", state.key));
    }

    let first_timeout = step_timeout(state.idle_secs, deadline);
    let mut upstream_resp = match first_timeout {
        Some(dur) => match tokio::time::timeout(dur, req_builder.send()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => {
                state.counters.lock().unwrap().timed_out = true;
                r.insert("err".into(), json!("RequestError"));
                return Err(Deny::new(502, "bridge error"));
            }
            Err(_) => {
                state.counters.lock().unwrap().timed_out = true;
                r.insert("err".into(), json!("TimeoutError"));
                return Err(Deny::new(502, "bridge error"));
            }
        },
        None => {
            state.counters.lock().unwrap().timed_out = true;
            r.insert("err".into(), json!("deadline"));
            return Err(Deny::new(502, "bridge error"));
        }
    };

    let code = upstream_resp.status().as_u16();
    if code != 200 {
        let st = if (400..600).contains(&code) {
            code
        } else {
            502
        };
        return Err(Deny::new(st, "upstream error"));
    }

    r.insert("status".into(), json!(200));
    let content_type = upstream_resp
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(4);

    let state_pump = Arc::clone(state);
    let mut r_pump = r.clone();
    let ct_pump = content_type.clone();

    tokio::spawn(async move {
        let _guard = active_guard;
        let mut decoder = state_pump
            .progress
            .as_ref()
            .map(|s| SseDecoder::new(Arc::clone(s)));
        let mut model_guard = state_pump
            .enforce_upstream_model
            .then(|| ModelGuard::new(state_pump.model.clone(), &ct_pump));
        let mut out_bytes: usize = 0;
        let mut saw_mismatch = false;

        loop {
            let total_out = state_pump.counters.lock().unwrap().tout;
            if out_bytes >= state_pump.max_out || total_out >= state_pump.max_total_out {
                r_pump.insert("err".into(), json!("out_cap"));
                state_pump.counters.lock().unwrap().timed_out = true;
                break;
            }
            let Some(dur) = step_timeout(state_pump.idle_secs, deadline) else {
                r_pump.insert("err".into(), json!("deadline"));
                state_pump.counters.lock().unwrap().timed_out = true;
                break;
            };
            match tokio::time::timeout(dur, upstream_resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    let allowed = {
                        let mut c = state_pump.counters.lock().unwrap();
                        let n = chunk
                            .len()
                            .min(state_pump.max_out.saturating_sub(out_bytes))
                            .min(state_pump.max_total_out.saturating_sub(c.tout));
                        c.tout += n;
                        n
                    };
                    let chunk = chunk.slice(..allowed);
                    let Some(dur) = step_timeout(state_pump.idle_secs, deadline) else {
                        state_pump.counters.lock().unwrap().timed_out = true;
                        r_pump.insert("err".into(), json!("deadline"));
                        break;
                    };
                    if let Some(ref mut mg) = model_guard
                        && let Err(reported) = mg.feed(&chunk)
                    {
                        state_pump.counters.lock().unwrap().timed_out = true;
                        r_pump.insert("err".into(), json!("upstream_model_mismatch"));
                        r_pump.insert("upstream_model".into(), json!(reported));
                        saw_mismatch = true;
                        break;
                    }
                    if let Some(ref mut dec) = decoder {
                        dec.feed(&chunk);
                    }
                    match tokio::time::timeout(dur, tx.send(Ok(Frame::data(chunk)))).await {
                        Ok(Ok(())) => out_bytes += allowed,
                        Ok(Err(_)) => break,
                        Err(_) => {
                            state_pump.counters.lock().unwrap().timed_out = true;
                            r_pump.insert("err".into(), json!("deadline"));
                            break;
                        }
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(_)) => {
                    state_pump.counters.lock().unwrap().timed_out = true;
                    r_pump.insert("err".into(), json!("StreamError"));
                    break;
                }
                Err(_) => {
                    state_pump.counters.lock().unwrap().timed_out = true;
                    r_pump.insert("err".into(), json!("deadline"));
                    break;
                }
            }
        }

        if saw_mismatch {
            // Abort chunked body with an error frame so the client never treats a
            // truncated stream as a clean EOF.
            let _ = tx
                .send(Err(std::io::Error::other("upstream model mismatch")))
                .await;
        }
        r_pump.insert("out".into(), json!(out_bytes));
        finalize_log(&state_pump, &mut r_pump, &method_str, &path_str, t0);
    });

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Cache-Control", "no-cache")
        .body(ChannelBody { rx }.boxed())
        .unwrap())
}

fn upstream_model_allowed(expected: &str, reported: &str) -> bool {
    reported == expected
        || expected
            .strip_prefix("pc-llama-swap/")
            .is_some_and(|bare| reported == bare)
}

struct ModelGuard {
    expected: String,
    is_sse: bool,
    buf: Vec<u8>,
    scan: usize,
    mismatch: Option<String>,
}

impl ModelGuard {
    fn new(expected: String, content_type: &str) -> Self {
        Self {
            expected,
            is_sse: content_type
                .to_ascii_lowercase()
                .contains("text/event-stream"),
            buf: Vec::new(),
            scan: 0,
            mismatch: None,
        }
    }

    /// Inspect a response chunk before relaying it; returns `Err(reported)` on mismatch.
    fn feed(&mut self, chunk: &[u8]) -> Result<(), String> {
        if let Some(ref m) = self.mismatch {
            return Err(m.clone());
        }
        if self.is_sse {
            self.buf.extend_from_slice(chunk);
            let mut pos = 0;
            while let Some(rel) = self.buf[self.scan..].iter().position(|&b| b == b'\n') {
                let end = self.scan + rel;
                let line = self.buf[pos..end]
                    .strip_suffix(b"\r")
                    .unwrap_or(&self.buf[pos..end]);
                if let Some(rest) = line.strip_prefix(b"data:") {
                    let data = rest.trim_ascii();
                    if data != b"[DONE]"
                        && let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(data)
                        && let Some(reported) = obj.get("model").and_then(Value::as_str)
                        && !upstream_model_allowed(&self.expected, reported)
                    {
                        self.mismatch = Some(reported.to_string());
                        return Err(reported.to_string());
                    }
                }
                pos = end + 1;
                self.scan = pos;
            }
            if pos > 0 {
                self.buf.drain(..pos);
                self.scan = 0;
            }
            if self.buf.len() > 1 << 18 {
                self.buf.clear();
                self.scan = 0;
            }
            Ok(())
        } else {
            // ponytail: non-streaming JSON responses are checked once buffered up to 256 KiB;
            // larger single-shot JSON objects fall back to SSE-only enforcement.
            if self.buf.len() < 1 << 18 {
                let take = chunk.len().min((1 << 18) - self.buf.len());
                self.buf.extend_from_slice(&chunk[..take]);
                if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&self.buf)
                    && let Some(reported) = obj.get("model").and_then(Value::as_str)
                    && !upstream_model_allowed(&self.expected, reported)
                {
                    self.mismatch = Some(reported.to_string());
                    return Err(reported.to_string());
                }
            }
            Ok(())
        }
    }
}

fn step_timeout(idle_secs: f64, deadline: Option<Instant>) -> Option<Duration> {
    if let Some(dl) = deadline {
        dl.checked_duration_since(Instant::now())
    } else {
        Some(Duration::from_secs_f64(idle_secs.max(0.0)))
    }
}

pub fn run(args: BridgeArgs) -> Result<u8, String> {
    for (name, secs) in [
        ("max-secs", args.max_secs),
        ("idle-secs", args.idle_secs),
        ("read-secs", args.read_secs),
        ("lifetime", args.lifetime),
    ] {
        let duration = Duration::try_from_secs_f64(secs)
            .map_err(|_| format!("{name} must be finite, non-negative and representable"))?;
        if Instant::now().checked_add(duration).is_none() {
            return Err(format!("{name} is too large"));
        }
    }
    let key = if args.key_stdin {
        let mut s = String::new();
        io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| format!("key read failed: {e}"))?;
        let trimmed = s.trim().to_string();
        if trimmed.is_empty() {
            return Err("key rejected: empty".into());
        }
        if trimmed.chars().any(|ch| {
            let cp = ch as u32;
            !(33..=126).contains(&cp)
        }) {
            return Err("key rejected: must be printable ASCII, no whitespace".into());
        }
        trimmed
    } else {
        String::new()
    };

    if args.ready_fd.is_some_and(|fd| fd < 3) {
        return Err("ready-fd rejected: must be >= 3".into());
    }

    let upstream =
        reqwest::Url::parse(&args.upstream).map_err(|e| format!("upstream rejected: {e}"))?;
    if !matches!(upstream.scheme(), "http" | "https") || upstream.host_str().is_none() {
        return Err("upstream rejected: must be http or https with host".into());
    }

    let shared = match (args.owner_uid, args.writer_gid) {
        (Some(u), Some(g)) => {
            if args.progress_file.is_none() {
                return Err("--owner-uid/--writer-gid require --progress-file".into());
            }
            Some((u, g))
        }
        (None, None) => None,
        _ => return Err("--owner-uid and --writer-gid go together".into()),
    };

    let progress = match args.progress_file {
        Some(ref p) => Some(Arc::new(ProgressSink::open(p, shared)?)),
        None => None,
    };

    let log = if args.log.is_empty() {
        None
    } else {
        Some(StdMutex::new(open_log(&args.log, args.max_log_bytes)?))
    };

    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("http client: {e}"))?;

    let state = Arc::new(State {
        upstream,
        client,
        key,
        model: args.model,
        path: args.path,
        max_body: args.max_body,
        max_out: args.max_out,
        max_requests: args.max_requests,
        max_concurrent: args.max_concurrent,
        max_secs: args.max_secs,
        idle_secs: args.idle_secs,
        block_aux: args.block_aux,
        max_total_in: args.max_total_in,
        max_total_out: args.max_total_out,
        max_rejects: args.max_rejects,
        read_secs: args.read_secs,
        counters: StdMutex::new(Counters {
            count: 0,
            active: 0,
            tin: 0,
            tout: 0,
            rejects: 0,
            timed_out: false,
            closed: false,
        }),
        log,
        progress,
        enforce_upstream_model: args.enforce_upstream_model,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;

    rt.block_on(async move {
        let listener = UnixListener::bind(&args.sock)
            .map_err(|e| format!("bind {}: {e}", args.sock.display()))?;
        fs::set_permissions(&args.sock, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod {}: {e}", args.sock.display()))?;

        if let Some(fd) = args.ready_fd {
            let mut f = unsafe { File::from_raw_fd(fd) };
            let _ = f.write_all(b"ready\n");
            drop(f);
        }
        println!("bridge ready");
        let _ = io::stdout().flush();

        let conns = Arc::new(Semaphore::new(args.max_conns));
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs_f64(args.lifetime.max(0.0));

        loop {
            let stream = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                res = listener.accept() => match res {
                    Ok((s, _)) => s,
                    Err(_) => continue,
                }
            };

            if state.is_closed() {
                drop(stream);
                continue;
            }
            let Ok(permit) = Arc::clone(&conns).try_acquire_owned() else {
                state.reject("connection cap");
                drop(stream);
                continue;
            };

            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let _permit = permit;
                let read_active = Arc::new(AtomicBool::new(true));
                let read_timed_out = Arc::new(AtomicBool::new(false));
                let io = TokioIo::new(DeadlineReader::new(
                    stream,
                    st.read_secs,
                    Arc::clone(&read_active),
                    Arc::clone(&read_timed_out),
                ));
                let st_svc = Arc::clone(&st);
                let active_svc = Arc::clone(&read_active);
                let timed_out_svc = Arc::clone(&read_timed_out);
                let svc = service_fn(move |req| {
                    handle_request(
                        req,
                        Arc::clone(&st_svc),
                        Arc::clone(&active_svc),
                        Arc::clone(&timed_out_svc),
                    )
                });
                let res = hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(io, svc)
                    .await;
                if res.is_err() && read_active.swap(false, Ordering::Relaxed) {
                    if read_timed_out.load(Ordering::Relaxed) {
                        st.reject("read deadline");
                        st.write_log(json!({ "err": "read deadline", "ts": now_ts() }));
                    } else {
                        st.reject("parse");
                        st.write_log(json!({ "err": "parse", "ts": now_ts() }));
                    }
                }
            });
        }
        Ok(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_model_guard_accepts_pinned_local_and_rejects_cloud_fallback() {
        assert!(upstream_model_allowed(
            "pc-llama-swap/Qwen4-35B-A3B",
            "pc-llama-swap/Qwen4-35B-A3B"
        ));
        assert!(upstream_model_allowed(
            "pc-llama-swap/Qwen4-35B-A3B",
            "Qwen4-35B-A3B"
        ));
        assert!(!upstream_model_allowed(
            "pc-llama-swap/Qwen4-35B-A3B",
            "mimo-v2.6-flash-free"
        ));

        let mut sse = ModelGuard::new("pc-llama-swap/Qwen4-35B-A3B".into(), "text/event-stream");
        assert!(sse.feed(b"data: {\"model\":\"Qwen4-35B-A3B\"}\n\n").is_ok());
        assert_eq!(
            sse.feed(b"data: {\"model\":\"mimo-v2.6-flash-free\"}\n\n"),
            Err("mimo-v2.6-flash-free".into())
        );

        let mut json_guard = ModelGuard::new(
            "pc-llama-swap/Muse-Glimmer-1.5-30B-1M".into(),
            "application/json",
        );
        assert_eq!(
            json_guard.feed(br#"{"id":"1","model":"cloud-fallback"}"#),
            Err("cloud-fallback".into())
        );
    }
}
