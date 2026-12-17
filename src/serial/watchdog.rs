//! Worker watchdog, progress-file allocation, and scoped-file activity tracking.

use super::policy::{Policy, Task, Watchdog};
use super::{Files, digest, paths_overlap, write_json};
use crate::protocol::{Progress, ToolEvent, ToolStarts, tool_event};
use crate::state::{self, Error, Result, io_err};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};
use std::time::{Duration, Instant};

pub(super) const WATCHDOG_FILE: &str = "watchdog.json";
const PROGRESS_TEMPLATE: &str = "{run_id}";
pub(super) const PROGRESS_ARG: &str = "{progress_file}";
const WATCH_WRITE_EVERY: Duration = Duration::from_secs(1);
const MAX_TOOL_LINE: usize = 1 << 20;
/// The advisory scoped-file fingerprint runs on the supervising thread, so it is tiny: a few
/// literal file scopes and 1 MiB in all, once per stdout chunk. Anything else is "unknown".
pub(super) const WATCH_FP_SCOPES: usize = 8;
pub(super) const WATCH_FP_BYTES: u64 = 1 << 20;
/// Consecutive identical completed tool calls, over unchanged scoped files, that earn a warning.
const REPEAT_WARN: u64 = 3;
const WATCH_RECENT_MAX: usize = 20;

/// An explicit final-component template opts into engine-owned, create-new progress files.
/// The trusted launcher consumes PROGRESS_ARG before entering the worker sandbox.
pub fn progress_template(w: &Watchdog) -> bool {
    w.progress_file
        .file_name()
        .is_some_and(|n| n == PROGRESS_TEMPLATE)
}

pub fn progress_ready(w: &Watchdog, repo: &Path) -> Result<bool> {
    if !progress_template(w) {
        return match w.writer_gid {
            Some(gid) => Progress::open_shared(&w.progress_file, repo, gid),
            None => Progress::open(&w.progress_file, repo),
        }
        .map(|g| g.was_empty_at_open());
    }
    let parent = w.progress_file.parent().expect("absolute progress path");
    if w.writer_gid.is_some() {
        return Err(Error::new(
            "watchdog",
            "per-run progress does not support writer_gid",
        ));
    }
    let canonical = fs::canonicalize(parent).map_err(io_err(parent))?;
    let repo = fs::canonicalize(repo).map_err(io_err(repo))?;
    if canonical != parent || paths_overlap(&canonical, &repo) || !state::private_dir(parent)? {
        return Err(Error::new(
            "watchdog",
            "per-run progress requires a canonical private directory outside the checkout",
        ));
    }
    Ok(true)
}

pub(super) fn allocate_progress(
    policy: &mut Policy,
    wt_root: Option<&Path>,
    run_id: &str,
) -> Result<()> {
    let repo = policy.repo.clone();
    let Some(w) = policy
        .worker
        .watchdog
        .as_mut()
        .filter(|w| progress_template(w))
    else {
        return Ok(());
    };
    progress_ready(w, &repo)?;
    let parent = w.progress_file.parent().expect("validated parent");
    if wt_root.is_some_and(|r| paths_overlap(r, parent)) {
        return Err(Error::new(
            "watchdog",
            "per-run progress must be outside the worktree root",
        ));
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent)
        .map_err(io_err(parent))?;
    let metadata = directory.metadata().map_err(io_err(parent))?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err(Error::new("watchdog", "unsafe per-run progress directory"));
    }
    let name = format!("{run_id}.progress");
    let cname = CString::new(name.as_str()).expect("generated name");
    // SAFETY: the pinned directory and generated NUL-free filename live through openat.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            cname.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io_err(parent)(std::io::Error::last_os_error()));
    }
    // SAFETY: successful openat returned a new owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    file.sync_all().map_err(io_err(parent))?;
    directory.sync_all().map_err(io_err(parent))?;
    let current = fs::symlink_metadata(parent).map_err(io_err(parent))?;
    if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
        return Err(Error::new(
            "watchdog",
            "per-run progress directory moved; retained file requires inspection",
        ));
    }
    w.progress_file = parent.join(name);
    Ok(())
}

/// Open `rel` (normal components only) under `root` one component at a time with `openat`, so a
/// symlink at any level is refused (`ELOOP`/`ENOTDIR`) rather than followed, and a FIFO cannot
/// hang the open. `Ok(None)` is absent.
fn open_under(root: &Path, rel: &Path) -> std::io::Result<Option<File>> {
    let mut cur = File::open(root)?;
    let n = rel.components().count();
    for (i, c) in rel.components().enumerate() {
        let name = CString::new(c.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let dir = if i + 1 < n { libc::O_DIRECTORY } else { 0 };
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | dir;
        // SAFETY: `cur` is an open directory fd and `name` a NUL-terminated string; a
        // non-negative result is a fresh fd we own.
        let fd = unsafe { libc::openat(cur.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return if e.kind() == std::io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e)
            };
        }
        cur = unsafe { File::from_raw_fd(fd) };
    }
    Ok(Some(cur))
}

/// One hash of the task's literal file scopes as they are now, or `None` ("unknown": no warning
/// is made) for anything ambiguous: an odd path, a directory scope, a symlink at any level, a
/// non-regular entry, or over the small bound. Absent scopes hash as absent.
pub(super) fn scoped_fingerprint(repo: &Path, scopes: &[String]) -> Option<u64> {
    if scopes.len() > WATCH_FP_SCOPES {
        return None;
    }
    let (mut all, mut budget) = (Files::new(), WATCH_FP_BYTES);
    for s in scopes {
        let rel = Path::new(s);
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            return None;
        }
        let v = match open_under(repo, rel).ok()? {
            None => (0, 0, 0),
            Some(f) => {
                let m = f.metadata().ok()?;
                if !m.is_file() || m.len() > budget {
                    return None;
                }
                let (len, d) = digest(&mut &f, &mut budget, rel).ok()?;
                (m.mode(), len, d)
            }
        };
        all.insert(s.clone(), v);
    }
    let mut h = DefaultHasher::new();
    std::hash::Hash::hash(&all, &mut h);
    Some(h.finish())
}

/// One completed tool action observed in the worker's output stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityItem {
    pub at_unix: u64,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// The latest worker-watchdog state, persisted as `watchdog.json` (written by the lease holder,
/// at most once a second while watching, and always at the end). It survives a failed task, so
/// the evidence of why a worker was cut off is still there; a later task replaces it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchdogEvidence {
    pub schema_version: u32,
    pub task: String,
    /// `watching`, `tripped` (the watchdog ended the worker) or `ended` (anything else).
    pub state: String,
    pub startup_secs: u64,
    pub idle_secs: u64,
    pub started_unix: u64,
    pub updated_at_unix: u64,
    /// Complete `model` records seen this task, past the baseline already in the file.
    pub model_pulses: u64,
    pub baseline_pulses: u64,
    pub last_pulse_unix: Option<u64>,
    pub tools_completed: u64,
    pub last_tool: Option<String>,
    pub last_tool_unix: Option<u64>,
    /// Always `completed_only`: no in-flight tool state exists to report.
    pub tools_observed: String,
    /// Consecutive identical completed tool calls over unchanged scoped files.
    pub repeat_count: u64,
    /// Advisory only; it never stops the worker.
    pub warning: Option<String>,
    pub trip: Option<String>,
    /// Most recent completed tool calls for this task (oldest first, capped at 20).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<ActivityItem>,
}

pub fn read_watchdog(dir: &Path) -> Result<Option<WatchdogEvidence>> {
    let Some(text) = state::read_bounded(&dir.join(WATCHDOG_FILE))? else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| Error::new("malformed", format!("{WATCHDOG_FILE}: {e}")))
}

/// Per-task watchdog: fed the worker's stdout as it arrives, polls the progress file, and
/// answers `Some(reason)` when the worker must be cut off. Every clock is `Instant`.
pub(super) struct Dog<'a> {
    dir: &'a Path,
    repo: &'a Path,
    scopes: &'a [String],
    progress: Progress,
    started: Instant,
    last_pulse: Instant,
    last_write: Option<Instant>,
    dirty: bool,
    line: Vec<u8>,
    skipping: bool,
    /// Pi `tool_execution_start` targets awaiting their `tool_execution_end` (bounded).
    starts: ToolStarts,
    prev: Option<(String, u64, u64)>,
    /// Scoped-file fingerprint, taken lazily at most once per stdout chunk.
    fp: Option<Option<u64>>,
    ev: WatchdogEvidence,
}

impl<'a> Dog<'a> {
    /// Open the progress file (this task's baseline) before the worker exists. The first task of
    /// a run requires an empty file: a reused one could not be told from a live writer's.
    pub(super) fn start(
        dir: &'a Path,
        repo: &'a Path,
        t: &'a Task,
        cfg: &Watchdog,
        first_task: bool,
    ) -> Result<Self> {
        let progress = match cfg.writer_gid {
            Some(gid) => Progress::open_shared(&cfg.progress_file, repo, gid)?,
            None => Progress::open(&cfg.progress_file, repo)?,
        };
        if first_task && !progress.was_empty_at_open() {
            return Err(Error::new(
                "progress_unsafe",
                format!(
                    "{} already holds records; the operator must create a fresh file for each run",
                    cfg.progress_file.display()
                ),
            ));
        }
        let now = state::now_unix();
        let mut d = Self {
            dir,
            repo,
            scopes: &t.scopes,
            started: Instant::now(),
            last_pulse: Instant::now(),
            last_write: None,
            dirty: true,
            line: Vec::new(),
            skipping: false,
            starts: ToolStarts::default(),
            prev: None,
            fp: None,
            ev: WatchdogEvidence {
                schema_version: 1,
                task: t.id.clone(),
                state: "watching".into(),
                startup_secs: cfg.startup_secs,
                idle_secs: cfg.idle_secs,
                started_unix: now,
                updated_at_unix: now,
                model_pulses: 0,
                baseline_pulses: progress.baseline(),
                last_pulse_unix: None,
                tools_completed: 0,
                last_tool: None,
                last_tool_unix: None,
                tools_observed: "completed_only".into(),
                repeat_count: 0,
                warning: None,
                trip: None,
                recent: Vec::new(),
            },
            progress,
        };
        d.flush(true)?;
        Ok(d)
    }

    fn flush(&mut self, force: bool) -> Result<()> {
        let due = self
            .last_write
            .is_none_or(|t| t.elapsed() >= WATCH_WRITE_EVERY);
        if self.dirty && (force || due) {
            self.ev.updated_at_unix = state::now_unix();
            write_json(self.dir, WATCHDOG_FILE, &self.ev)?;
            (self.dirty, self.last_write) = (false, Some(Instant::now()));
        }
        Ok(())
    }

    fn ingest(&mut self, fresh: &[u8]) {
        self.fp = None;
        for part in fresh.split_inclusive(|b| *b == b'\n') {
            if !self.skipping {
                self.line.extend_from_slice(part);
                if self.line.len() > MAX_TOOL_LINE {
                    self.line.clear();
                    self.skipping = true;
                }
            }
            if part.last() == Some(&b'\n') {
                if !self.skipping
                    && let Some(t) = tool_event(&self.line, &mut self.starts)
                {
                    self.tool(t);
                }
                self.line.clear();
                self.skipping = false;
            }
        }
    }

    fn tool(&mut self, t: ToolEvent) {
        let now = state::now_unix();
        self.ev.tools_completed += 1;
        self.ev.last_tool_unix = Some(now);
        // No tool fingerprint, nothing to compare: do not touch the files at all.
        let key = t.fingerprint.and_then(|f| {
            let sf = *self
                .fp
                .get_or_insert_with(|| scoped_fingerprint(self.repo, self.scopes));
            Some((t.name.clone(), f, sf?))
        });
        self.ev.repeat_count = match (&self.prev, &key) {
            (Some(p), Some(k)) if p == k => self.ev.repeat_count + 1,
            (_, Some(_)) => 1,
            _ => 0, // no input/output to compare, or the files could not be read: claim nothing
        };
        self.prev = key;
        if self.ev.repeat_count >= REPEAT_WARN {
            self.ev.warning = Some(format!(
                "tool {:?} completed {} times in a row with the same input and result and no change to the task's scoped files; the worker may be looping (advisory only)",
                t.name, self.ev.repeat_count
            ));
        }
        self.ev.recent.push(ActivityItem {
            at_unix: t.at_unix.unwrap_or(now),
            tool: t.name.clone(),
            target: t.target,
        });
        if self.ev.recent.len() > WATCH_RECENT_MAX {
            let drop_n = self.ev.recent.len() - WATCH_RECENT_MAX;
            self.ev.recent.drain(..drop_n);
        }
        self.ev.last_tool = Some(t.name);
        self.dirty = true;
    }

    pub(super) fn observe(&mut self, fresh: &[u8]) -> Option<String> {
        self.ingest(fresh);
        let pulses = match self.progress.poll() {
            Ok(n) => n,
            Err(e) => return Some(self.trip(format!("progress source failed closed: {e}"))),
        };
        if pulses > self.ev.model_pulses {
            self.ev.model_pulses = pulses;
            self.ev.last_pulse_unix = Some(state::now_unix());
            (self.last_pulse, self.dirty) = (Instant::now(), true);
        }
        let (limit, what) = if pulses == 0 {
            (self.ev.startup_secs, "startup stall: no model activity")
        } else {
            (self.ev.idle_secs, "idle: no model activity")
        };
        if self.last_pulse.elapsed() >= Duration::from_secs(limit) {
            let spent = self.started.elapsed().as_secs();
            return Some(self.trip(format!(
                "{what} for {limit}s ({pulses} model records, {spent}s into the task)"
            )));
        }
        let _ = self.flush(false); // best effort while watching; `finish` reports a failure
        None
    }

    fn trip(&mut self, why: String) -> String {
        (self.ev.state, self.ev.trip, self.dirty) = ("tripped".into(), Some(why.clone()), true);
        let _ = self.flush(true);
        why
    }

    /// The final write; returns why the watchdog ended the worker, if it did.
    pub(super) fn finish(mut self) -> Result<Option<String>> {
        if self.ev.trip.is_none() {
            // Records written between the last poll and the worker's exit still count as evidence.
            if let Ok(n) = self.progress.poll()
                && n > self.ev.model_pulses
            {
                (self.ev.model_pulses, self.ev.last_pulse_unix) = (n, Some(state::now_unix()));
            }
            self.ev.state = "ended".into();
        }
        self.dirty = true;
        self.flush(true)?;
        Ok(self.ev.trip)
    }
}

/// One plain line for the CLI and TUI. Times are wall-clock facts the writer recorded.
pub fn watchdog_line(w: &WatchdogEvidence) -> String {
    let at = |t: Option<u64>| t.map_or("never".into(), |t| format!("unix {t}"));
    format!(
        "watchdog: {} task {} model records {} (last {}); completed tools {} (last {:?}, {}); startup {}s idle {}s{}{}",
        w.state,
        w.task,
        w.model_pulses,
        at(w.last_pulse_unix),
        w.tools_completed,
        w.last_tool,
        w.tools_observed,
        w.startup_secs,
        w.idle_secs,
        w.trip
            .as_ref()
            .map_or(String::new(), |t| format!("; TRIPPED: {t}")),
        w.warning
            .as_ref()
            .map_or(String::new(), |t| format!("; WARNING: {t}")),
    )
}
