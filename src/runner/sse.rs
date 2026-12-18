//! Count-only model-progress beacon for an OpenAI-style SSE relay.
//!
//! Appends `b"model\n"` to a precreated bridge file whenever the upstream SSE stream
//! carries a real text / reasoning / tool-call delta, at most once per second (events
//! inside the window are dropped, not queued). No upstream text ever reaches the file.

use serde_json::Value;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const MAX_LINE: usize = 1 << 18; // 256 KiB; longer lines are skipped whole
pub const MAX_EVENT: usize = 1 << 20; // 1 MiB; larger events are skipped whole
pub const INTERVAL_SECS: f64 = 1.0;

#[derive(Clone)]
pub enum Clock {
    Monotonic(Instant),
    #[cfg(test)]
    Manual(Arc<Mutex<f64>>),
}

impl Clock {
    pub fn monotonic() -> Self {
        Self::Monotonic(Instant::now())
    }

    fn now(&self) -> f64 {
        match self {
            Self::Monotonic(start) => start.elapsed().as_secs_f64(),
            #[cfg(test)]
            Self::Manual(v) => *v.lock().unwrap(),
        }
    }
}

struct SinkInner {
    file: Option<File>,
    last: Option<f64>,
}

impl SinkInner {
    fn retire(&mut self) {
        if let Some(file) = self.file.take() {
            // A concurrent fork may hold a duplicate until exec. Close alone won't unlock it.
            let _ = file.unlock();
        }
    }
}

impl Drop for SinkInner {
    fn drop(&mut self) {
        self.retire();
    }
}

pub struct ProgressSink {
    path: PathBuf,
    shared: Option<(u32, u32)>,
    ident: (u64, u64),
    clock: Clock,
    inner: Mutex<SinkInner>,
}

impl ProgressSink {
    pub fn open(path: &Path, shared: Option<(u32, u32)>) -> Result<Self, String> {
        Self::open_with_clock(path, Clock::monotonic(), shared)
    }

    pub fn open_with_clock(
        path: &Path,
        clock: Clock,
        shared: Option<(u32, u32)>,
    ) -> Result<Self, String> {
        let file = OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("progress file {}: {e}", path.display()))?;

        let meta = file
            .metadata()
            .map_err(|e| format!("progress file stat: {e}"))?;
        if !trusted(&meta, shared) {
            return Err(if shared.is_none() {
                "progress file must be a private 0600 regular file, owned by us, one link".into()
            } else {
                "shared progress file must be a regular 0620 file with the expected owner and gid, one link".into()
            });
        }

        if shared.is_some() {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                    return Err("another writer holds the progress file".into());
                }
                return Err(format!("progress file flock: {err}"));
            }
        }

        let ident = (meta.dev(), meta.ino());
        Ok(Self {
            path: path.to_path_buf(),
            shared,
            ident,
            clock,
            inner: Mutex::new(SinkInner {
                file: Some(file),
                last: None,
            }),
        })
    }

    fn still_ours(&self, file: &File) -> bool {
        let Ok(disk) = fs::symlink_metadata(&self.path) else {
            return false;
        };
        let Ok(st) = file.metadata() else {
            return false;
        };
        (disk.dev(), disk.ino()) == self.ident
            && (st.dev(), st.ino()) == self.ident
            && trusted(&st, self.shared)
    }

    pub fn tick(&self) {
        let mut inner = self.inner.lock().unwrap();
        let now = self.clock.now();
        if inner.file.is_none() || inner.last.is_some_and(|l| now - l < INTERVAL_SECS) {
            return;
        }
        inner.last = Some(now);
        if self.shared.is_some() {
            let ok = inner.file.as_ref().is_some_and(|f| self.still_ours(f));
            if !ok {
                inner.retire();
                return;
            }
        }
        if let Some(ref mut f) = inner.file
            && f.write_all(b"model\n").is_err()
        {
            inner.retire();
        }
    }

    #[cfg(test)]
    fn retire(&self) {
        self.inner.lock().unwrap().retire();
    }

    #[cfg(test)]
    fn is_retired(&self) -> bool {
        self.inner.lock().unwrap().file.is_none()
    }
}

fn trusted(st: &Metadata, shared: Option<(u32, u32)>) -> bool {
    if !st.file_type().is_file() || st.nlink() != 1 {
        return false;
    }
    match shared {
        None => (st.mode() & 0o177) == 0 && st.uid() == unsafe { libc::geteuid() },
        Some((owner_uid, writer_gid)) => {
            (st.mode() & 0o7777) == 0o620 && st.uid() == owner_uid && st.gid() == writer_gid
        }
    }
}

fn is_non_empty_str(obj: &serde_json::Map<String, Value>, key: &str) -> bool {
    obj.get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

fn semantic(obj: &Value) -> bool {
    let Some(choices) = obj
        .as_object()
        .and_then(|o| o.get("choices"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    for ch in choices.iter().take(16) {
        let Some(ch) = ch.as_object() else {
            continue;
        };
        if is_non_empty_str(ch, "text") {
            return true;
        }
        let Some(d) = ch.get("delta").and_then(Value::as_object) else {
            continue;
        };
        if is_non_empty_str(d, "content")
            || is_non_empty_str(d, "reasoning_content")
            || is_non_empty_str(d, "reasoning")
        {
            return true;
        }
        if let Some(tcs) = d.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs.iter().take(16) {
                if let Some(f) = tc
                    .as_object()
                    .and_then(|o| o.get("function"))
                    .and_then(Value::as_object)
                    && (is_non_empty_str(f, "name") || is_non_empty_str(f, "arguments"))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// One per upstream response. Incremental: chunk boundaries may fall anywhere.
pub struct SseDecoder {
    sink: Arc<ProgressSink>,
    buf: Vec<u8>,
    skip_lf: bool,
    scan: usize,
    data: Vec<Vec<u8>>,
    size: usize,
    bad: bool,
    overlong: bool,
}

impl SseDecoder {
    pub fn new(sink: Arc<ProgressSink>) -> Self {
        Self {
            sink,
            buf: Vec::new(),
            skip_lf: false,
            scan: 0,
            data: Vec::new(),
            size: 0,
            bad: false,
            overlong: false,
        }
    }

    pub fn feed(&mut self, mut chunk: &[u8]) {
        if self.skip_lf && !chunk.is_empty() {
            self.skip_lf = false;
            if chunk[0] == b'\n' {
                chunk = &chunk[1..];
            }
        }
        self.buf.extend_from_slice(chunk);

        let mut pos = 0;
        let mut i = self.scan;
        while i < self.buf.len() {
            let (line_end, eol_end, trail_cr) = match self.buf[i] {
                b'\r' => {
                    if i + 1 < self.buf.len() && self.buf[i + 1] == b'\n' {
                        (i, i + 2, false)
                    } else {
                        (i, i + 1, i + 1 == self.buf.len())
                    }
                }
                b'\n' => (i, i + 1, false),
                _ => {
                    i += 1;
                    continue;
                }
            };

            if self.overlong {
                self.overlong = false;
            } else if line_end - pos <= MAX_LINE {
                // Copy slice or split borrow via index range
                let line = self.buf[pos..line_end].to_vec();
                self.line(Some(&line));
            } else {
                self.line(None);
            }

            pos = eol_end;
            self.skip_lf = trail_cr;
            i = eol_end;
        }

        if pos > 0 {
            self.buf.drain(..pos);
        }
        self.scan = self.buf.len();
        if self.buf.len() > MAX_LINE {
            self.buf.clear();
            self.scan = 0;
            self.overlong = true;
            self.bad = true;
        }
    }

    fn line(&mut self, line: Option<&[u8]>) {
        let Some(line) = line else {
            self.bad = true;
            return;
        };
        if line.is_empty() {
            if !self.bad && !self.data.is_empty() {
                let payload = self.data.join(&b'\n');
                self.event(&payload);
            }
            self.data.clear();
            self.size = 0;
            self.bad = false;
            return;
        }
        if line[0] == b':' {
            return;
        }
        let (field, value) = match line.iter().position(|&b| b == b':') {
            Some(idx) => (&line[..idx], &line[idx + 1..]),
            None => (line, &[][..]),
        };
        if field == b"data" && !self.bad {
            self.size += value.len() + 1;
            if self.size > MAX_EVENT {
                self.data.clear();
                self.bad = true;
            } else {
                let val = value.strip_prefix(b" ").unwrap_or(value);
                self.data.push(val.to_vec());
            }
        }
    }

    fn event(&self, payload: &[u8]) {
        if payload.trim_ascii() == b"[DONE]" {
            return;
        }
        let Ok(obj) = serde_json::from_slice::<Value>(payload) else {
            return;
        };
        if semantic(&obj) {
            self.sink.tick();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    const SECRET: &str = "SECRET-PROMPT-TEXT-xyz";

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
            Self(p)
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

    fn ev(obj: Value) -> Vec<u8> {
        let mut out = b"data: ".to_vec();
        out.extend_from_slice(serde_json::to_string(&obj).unwrap().as_bytes());
        out.extend_from_slice(b"\n\n");
        out
    }

    fn delta(d: Value) -> Vec<u8> {
        ev(json!({"choices": [{"index": 0, "delta": d}]}))
    }

    struct Harness {
        _dir: TempDir,
        dir: PathBuf,
        path: PathBuf,
        clock_val: Arc<Mutex<f64>>,
        sink: Arc<ProgressSink>,
    }

    impl Harness {
        fn new() -> Self {
            let dir_guard = TempDir::new("sse_progress");
            let dir = dir_guard.path().to_path_buf();
            let path = dir.join("progress");
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .unwrap();
            let clock_val = Arc::new(Mutex::new(100.0));
            let sink = Arc::new(
                ProgressSink::open_with_clock(&path, Clock::Manual(Arc::clone(&clock_val)), None)
                    .unwrap(),
            );
            Self {
                _dir: dir_guard,
                dir,
                path,
                clock_val,
                sink,
            }
        }

        fn reset(&mut self) {
            self.sink.retire();
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.path)
                .unwrap();
            self.sink = Arc::new(
                ProgressSink::open_with_clock(
                    &self.path,
                    Clock::Manual(Arc::clone(&self.clock_val)),
                    None,
                )
                .unwrap(),
            );
        }

        fn written(&self) -> Vec<u8> {
            fs::read(&self.path).unwrap()
        }

        fn advance(&self, dt: f64) {
            *self.clock_val.lock().unwrap() += dt;
        }

        fn count(&self, stream: &[u8], step: usize) -> usize {
            let mut d = SseDecoder::new(Arc::clone(&self.sink));
            let mut out = 0;
            for chunk in stream.chunks(step) {
                let before = self.written().len();
                d.feed(chunk);
                out += (self.written().len() - before) / 6;
                self.advance(2.0);
            }
            out
        }
    }

    #[test]
    fn semantic_events_count() {
        let h = Harness::new();
        for d in [
            json!({"content": "hi"}),
            json!({"reasoning_content": "t"}),
            json!({"reasoning": "t"}),
            json!({"tool_calls": [{"index": 0, "function": {"name": "bash"}}]}),
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "{"}}]}),
        ] {
            assert_eq!(h.count(&delta(d.clone()), 1), 1, "{d}");
        }
        assert_eq!(h.count(&ev(json!({"choices": [{"text": "legacy"}]})), 1), 1);
    }

    #[test]
    fn ignored_events() {
        let h = Harness::new();
        let mut s = Vec::new();
        s.extend_from_slice(b": keepalive\n\n");
        s.extend_from_slice(&delta(json!({"role": "assistant"})));
        s.extend_from_slice(&delta(json!({"content": ""})));
        s.extend_from_slice(&delta(json!({})));
        s.extend_from_slice(&delta(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": ""}}]}),
        ));
        s.extend_from_slice(&ev(json!({"choices": [], "usage": {"total_tokens": 5}})));
        s.extend_from_slice(b"data: [DONE]\n\n");
        s.extend_from_slice(b"event: ping\ndata:\n\n");
        s.extend_from_slice(b"data: not json\n\ndata: {\"choices\":\n\n");
        assert_eq!(h.count(&s, 1), 0);
        assert_eq!(h.written(), b"");
    }

    #[test]
    fn fragmented_every_split() {
        let mut h = Harness::new();
        let mut s = Vec::new();
        s.extend_from_slice(b": ka\r\n\r\n");
        s.extend_from_slice(&delta(json!({"content": "a"})));
        s.extend_from_slice(&delta(json!({"role": "assistant"})));
        let crlf = String::from_utf8(delta(json!({"content": "b"})))
            .unwrap()
            .replace('\n', "\r\n");
        s.extend_from_slice(crlf.as_bytes());
        for step in [1, 2, 3, 7] {
            h.reset();
            assert_eq!(h.count(&s, step), 2, "step={step}");
        }
    }

    #[test]
    fn crlf_split_and_cr_only() {
        let mut h = Harness::new();
        let mut d = SseDecoder::new(Arc::clone(&h.sink));
        d.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\r");
        d.feed(b"\n\r");
        d.feed(b"\n");
        assert_eq!(h.written(), b"model\n");

        h.reset();
        let mut d2 = SseDecoder::new(Arc::clone(&h.sink));
        d2.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\r\r");
        assert_eq!(h.written(), b"model\n");
    }

    #[test]
    fn multiline_data_joined() {
        let h = Harness::new();
        let mut d = SseDecoder::new(Arc::clone(&h.sink));
        d.feed(b"data: {\"choices\":\ndata: [{\"delta\":{\"content\":\"x\"}}]}\n\n");
        assert_eq!(h.written(), b"model\n");
    }

    #[test]
    fn cadence_once_per_second() {
        let h = Harness::new();
        let mut d = SseDecoder::new(Arc::clone(&h.sink));
        let ev_bytes = delta(json!({"content": "x"}));
        for _ in 0..50 {
            d.feed(&ev_bytes);
        }
        assert_eq!(h.written(), b"model\n");
        h.advance(0.99);
        d.feed(&ev_bytes);
        assert_eq!(h.written(), b"model\n");
        h.advance(0.02);
        d.feed(&ev_bytes);
        assert_eq!(h.written(), b"model\nmodel\n");
    }

    #[test]
    fn no_text_in_file() {
        let h = Harness::new();
        let mut s = Vec::new();
        s.extend_from_slice(&delta(json!({"content": SECRET})));
        s.extend_from_slice(&delta(json!({"reasoning_content": SECRET})));
        s.extend_from_slice(&delta(
            json!({"tool_calls": [{"function": {"name": SECRET, "arguments": SECRET}}]}),
        ));
        h.count(&s, 1);
        let w = h.written();
        assert!(
            w.split(|&b| b == b'\n')
                .all(|p| p == b"model" || p.is_empty())
        );
        assert!(!w.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()));
    }

    #[test]
    fn bounded_garbage() {
        let h = Harness::new();
        let mut d = SseDecoder::new(Arc::clone(&h.sink));
        let chunk = vec![b'x'; 256 * 1024];
        for _ in 0..40 {
            d.feed(&chunk);
            assert!(d.buf.len() <= MAX_LINE);
        }
        d.feed(b"\n\n");
        d.feed(&delta(json!({"content": "ok"})));
        assert_eq!(h.written(), b"model\n");
    }

    #[test]
    fn overlong_line_and_event_drop_that_event_only() {
        let mut h = Harness::new();
        let mut big = b"data: {\"choices\":[{\"delta\":{\"content\":\"".to_vec();
        big.extend(std::iter::repeat_n(b'a', MAX_LINE + 10));
        big.extend_from_slice(b"\"}}]}\n\n");
        big.extend_from_slice(&delta(json!({"content": "b"})));
        assert_eq!(h.count(&big, 4096), 1);

        h.reset();
        let mut lines = Vec::new();
        for _ in 0..(MAX_EVENT / 1000 + 5) {
            lines.extend_from_slice(b"data: ");
            lines.extend(std::iter::repeat_n(b'z', 1000));
            lines.push(b'\n');
        }
        lines.push(b'\n');
        let mut d = SseDecoder::new(Arc::clone(&h.sink));
        d.feed(&lines);
        assert!(d.size <= MAX_EVENT + 1100);
        assert_eq!(h.written(), b"");
    }

    #[test]
    fn deep_nesting_does_not_fail() {
        let h = Harness::new();
        let mut payload = b"data: ".to_vec();
        payload.extend(std::iter::repeat_n(b'[', 100_000));
        payload.extend_from_slice(b"\n\n");
        SseDecoder::new(Arc::clone(&h.sink)).feed(&payload);
        assert_eq!(h.written(), b"");
    }

    #[test]
    fn odd_shapes_do_not_fail() {
        let h = Harness::new();
        for o in [
            json!(null),
            json!(1),
            json!("s"),
            json!([]),
            json!({"choices": "x"}),
            json!({"choices": [1, null]}),
            json!({"choices": [{"delta": 3}]}),
            json!({"choices": [{"delta": {"tool_calls": [null, 1, {"function": 2}]}}]}),
        ] {
            SseDecoder::new(Arc::clone(&h.sink)).feed(&ev(o));
        }
        assert_eq!(h.written(), b"");
    }

    #[test]
    fn rejects_unsafe_files() {
        let h = Harness::new();
        let bad = h.dir.join("bad");

        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&bad)
            .unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(ProgressSink::open(&bad, None).is_err());
        fs::remove_file(&bad).unwrap();

        std::os::unix::fs::symlink(&h.path, &bad).unwrap();
        assert!(ProgressSink::open(&bad, None).is_err());
        fs::remove_file(&bad).unwrap();

        fs::hard_link(&h.path, &bad).unwrap();
        assert!(ProgressSink::open(&bad, None).is_err());
        fs::remove_file(&bad).unwrap();

        fs::create_dir(&bad).unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(ProgressSink::open(&bad, None).is_err());
        fs::remove_dir(&bad).unwrap();

        assert!(ProgressSink::open(&bad, None).is_err());
    }

    #[test]
    fn write_failure_is_silent() {
        let h = Harness::new();
        // Replace inner file with a read-only fd so write_all fails cleanly with EBADF.
        {
            let mut inner = h.sink.inner.lock().unwrap();
            inner.file = Some(File::open(&h.path).unwrap());
        }
        SseDecoder::new(Arc::clone(&h.sink)).feed(&delta(json!({"content": "x"})));
        assert!(h.sink.is_retired());
    }

    struct SharedHarness {
        _dir: TempDir,
        dir: PathBuf,
        path: PathBuf,
        ids: (u32, u32),
        clock_val: Arc<Mutex<f64>>,
    }

    impl SharedHarness {
        fn new() -> Self {
            let dir_guard = TempDir::new("sse_progress_shared");
            let dir = dir_guard.path().to_path_buf();
            let path = dir.join("progress");
            let ids = unsafe { (libc::geteuid(), libc::getegid()) };
            let h = Self {
                _dir: dir_guard,
                dir,
                path,
                ids,
                clock_val: Arc::new(Mutex::new(100.0)),
            };
            h.make(0o620, None);
            h
        }

        fn make(&self, mode: u32, path: Option<&Path>) {
            let p = path.unwrap_or(&self.path);
            let _ = fs::remove_file(p);
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(p)
                .unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        }

        fn sink(
            &self,
            ids: Option<(u32, u32)>,
            path: Option<&Path>,
        ) -> Result<ProgressSink, String> {
            ProgressSink::open_with_clock(
                path.unwrap_or(&self.path),
                Clock::Manual(Arc::clone(&self.clock_val)),
                Some(ids.unwrap_or(self.ids)),
            )
        }

        fn written(&self) -> Vec<u8> {
            fs::read(&self.path).unwrap()
        }
    }

    #[test]
    fn shared_default_stays_owner_only() {
        let h = SharedHarness::new();
        assert!(ProgressSink::open(&h.path, None).is_err());
        h.make(0o600, None);
        assert!(h.sink(None, None).is_err());
    }

    #[test]
    fn shared_same_checks_at_open_and_at_every_tick() {
        let h = SharedHarness::new();
        let s = h.sink(None, None).unwrap();
        s.tick();
        assert_eq!(h.written(), b"model\n");

        fs::set_permissions(&h.path, fs::Permissions::from_mode(0o660)).unwrap();
        *h.clock_val.lock().unwrap() += 2.0;
        s.tick();
        assert!(s.is_retired());
        assert_eq!(h.written(), b"model\n");
        drop(s);

        for mode in [0o660, 0o621, 0o720, 0o2620] {
            h.make(mode, None);
            assert!(h.sink(None, None).is_err(), "mode {mode:#o}");
        }
        h.make(0o620, None);
        assert!(h.sink(Some((h.ids.0, h.ids.1 + 1)), None).is_err());
        assert!(h.sink(Some((h.ids.0 + 1, h.ids.1)), None).is_err());
    }

    #[test]
    fn shared_rejects_unsafe_file_kinds() {
        let h = SharedHarness::new();
        let link = h.dir.join("link");
        let other = h.dir.join("other");
        std::os::unix::fs::symlink(&h.path, &link).unwrap();
        assert!(h.sink(None, Some(&link)).is_err());
        fs::create_dir(&other).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o620)).unwrap();
        assert!(h.sink(None, Some(&other)).is_err());
    }

    #[test]
    fn shared_hard_link_refused_at_open_and_retires_a_live_sink() {
        let h = SharedHarness::new();
        let s = h.sink(None, None).unwrap();
        fs::hard_link(&h.path, h.dir.join("alias")).unwrap();
        s.tick();
        assert!(s.is_retired());
        assert_eq!(h.written(), b"");
        assert!(h.sink(None, None).is_err());
    }

    #[test]
    fn shared_replacement_or_deletion_retires_the_stale_inode() {
        let h = SharedHarness::new();
        let s = h.sink(None, None).unwrap();
        let new_path = h.dir.join("new");
        h.make(0o620, Some(&new_path));
        fs::rename(&new_path, &h.path).unwrap();
        s.tick();
        assert!(s.is_retired());
        assert_eq!(h.written(), b"");
        drop(s);

        let s2 = h.sink(None, None).unwrap();
        fs::remove_file(&h.path).unwrap();
        s2.tick();
        assert!(s2.is_retired());
    }

    #[test]
    fn shared_concurrent_sink_is_refused_and_lock_is_released_on_retire() {
        let h = SharedHarness::new();
        let a = h.sink(None, None).unwrap();
        assert!(h.sink(None, None).is_err());
        // Like a concurrent fork before exec, this keeps the open file description alive.
        let _inherited = a
            .inner
            .lock()
            .unwrap()
            .file
            .as_ref()
            .unwrap()
            .try_clone()
            .unwrap();
        a.retire();
        let b = h.sink(None, None).unwrap();
        b.tick();
        assert_eq!(h.written(), b"model\n");
    }
}
