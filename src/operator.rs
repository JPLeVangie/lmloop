//! Operator control API (M3 vertical slice): the one local seam a TUI and a web
//! server both call. It reads the same native run store, lease, status and
//! control files the engine uses and adds no second source of truth.
//!
//! * Views are plain serde structs. Anything that came from a worker, a log or
//!   a note is stripped of control characters and bounded before it is exposed.
//! * Availability is computed from the persisted state and the lease, and the
//!   same computation gates every action, so a UI cannot offer what the API
//!   would refuse. An unavailable action fails with kind `unavailable` and
//!   carries the reason.
//! * `pause`, `stop` and `stop_now` only drop the control file the engine
//!   already honours; the lease holder acts on it and archives it.
//! * `resume` calls the engine's `serial::resume`. It blocks for as long as the
//!   resumed run takes: call it from a worker thread (`spawn_blocking`), never
//!   from a UI or async executor thread. While it runs, SIGTERM/SIGINT/SIGHUP in
//!   this process are the engine's (they tear down the worker), not the host's.
//! * `approve` / `request_changes` record `decision.json` and nothing else: no
//!   Git change, no run-state change, no completion claim. A decision is final
//!   per run. Approval is offered only for a finished run with every task
//!   committed, and a fixture run is never production evidence.
//!
//! shortcut: a control written just as the owner exits stays in the run directory
//! and is honoured by the next owner (STOP/STOP-NOW end the resumed run at its first
//! boundary); upgrade by clearing stale controls at resume if that surprises anyone.
//! Bidi override characters are not stripped from text views.

use crate::lease::{self, Claim, LeaseInfo, LeaseState};
use crate::serial::{self, Finish, RunPhase, RunState};
use crate::state::{self, Error, Phase, Result, Snapshot, Store, io_err};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const MAX_NOTE_BYTES: usize = 2000;
/// Hard cap on one `read_log` answer, whatever the caller asks for.
pub const MAX_LOG_TAIL: usize = 64 * 1024;
const MAX_LOGS: usize = 50;
const MAX_RUNS: usize = 100;
const EVENT_TAIL_BYTES: u64 = 256 * 1024;
const EVENT_TAIL_LINES: usize = 50;
const EVENT_DATA_CHARS: usize = 300;
const DECISION_FILE: &str = "decision.json";
const DECISION_EFFECT: &str = "recorded_only_no_git_change";
/// What a finished serial run is worth: operator-gated and committed, but fixture-only.
pub const SERIAL_EVIDENCE: &str = "fixture_runner_not_production_evidence";
/// A one-shot `pilot-run`: gate-checked commit, still not production verification.
pub const PILOT_EVIDENCE: &str = "serial_pilot_not_production_verification";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    Pause,
    Stop,
    StopNow,
}

impl Control {
    fn file(self) -> &'static str {
        match self {
            Control::Pause => "PAUSE",
            Control::Stop => "STOP",
            Control::StopNow => "STOP-NOW",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approved,
    ChangesRequested,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub decision: Decision,
    pub note: String,
    pub at_unix: u64,
    /// Always `recorded_only_no_git_change`.
    pub effect: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Available {
    pub available: bool,
    /// Why not, or what the action will do.
    pub reason: String,
}

impl Available {
    fn yes(reason: &str) -> Self {
        Self {
            available: true,
            reason: reason.into(),
        }
    }
    fn no(reason: &str) -> Self {
        Self {
            available: false,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Actions {
    pub pause: Available,
    pub stop: Available,
    pub stop_now: Available,
    pub resume: Available,
    pub approve: Available,
    pub request_changes: Available,
    pub merge: Available,
    pub follow_up: Available,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    SerialFixture,
    /// One-shot `pilot-run`: never resumable; only Stop now interrupts it.
    SerialPilot,
    DiagnosticGate,
    /// The directory exists but its state could not be read; see `problem`.
    Invalid,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub run_id: String,
    pub kind: RunKind,
    /// Snake-case engine phase; a diagnostic run whose owner died reads `interrupted`.
    pub phase: String,
    pub lease: Option<LeaseInfo>,
    pub owner_lost: bool,
    pub tasks_done: usize,
    pub tasks_total: usize,
    /// Objective loop only: sessions started and the budget of sessions in a row without a
    /// commit (`tasks_total` is 0: a loop has no fixed total).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_started: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<u32>,
    pub failure: Option<String>,
    /// Control files waiting for the owner: PAUSE, STOP, STOP-NOW.
    pub pending_controls: Vec<String>,
    pub problem: Option<String>,
    /// Short project/checkout label derived from the repo path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_label: Option<String>,
    /// Task id currently running, paused on, or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_task: Option<String>,
    /// Most recent persisted state/watchdog timestamp (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_unix: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Committed,
    Running,
    Failed,
    Pending,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskView {
    pub id: String,
    pub state: TaskState,
    pub commit: Option<String>,
    /// Name for `read_log`; only committed tasks have one.
    pub gate_log: Option<String>,
    /// Exact changed paths committed by this task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventView {
    pub seq: u64,
    pub at_unix: u64,
    pub kind: String,
    pub task: Option<String>,
    /// Compact JSON of the event payload, clipped.
    pub data: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunView {
    #[serde(flatten)]
    pub summary: RunSummary,
    pub actions: Actions,
    pub tasks: Vec<TaskView>,
    /// True only for a serial run in `complete` with every task committed.
    pub complete: bool,
    /// The run's stored objective (from policy), if it has one.
    pub objective: Option<String>,
    pub evidence: String,
    pub decision: Option<DecisionRecord>,
    /// Log file names, oldest first, at most the newest 50.
    pub logs: Vec<String>,
    /// The last 50 events, oldest first.
    pub events: Vec<EventView>,
    /// Latest worker-watchdog evidence (kept after a failure), if the run used one.
    pub watchdog: Option<serial::WatchdogEvidence>,
    /// Recent human-readable completed tool actions (live from watchdog or parsed from newest log).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activity: Vec<serial::ActivityItem>,
    /// Committed-task handoff summary (`handoff.md`), if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
    /// Latest model notes, separate from the engine's Git receipt.
    pub findings: Option<String>,
    /// Start timestamp (Unix seconds) of the current or latest task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_started_unix: Option<u64>,
    /// Isolated Git worktree branch name, if this run executed in an isolated worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Bounded `git diff --stat` between the base branch and the run's worktree branch, when retained.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diffstat: Option<String>,
    /// If a follow-up run adopted this run's worktree, the child run ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub followed_by: Option<String>,
    /// If this run started as a follow-up adopting an earlier run's worktree, the parent run ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<String>,
    pub warnings: Vec<String>,
    /// Upfront plan review of an opted-in objective loop, else null.
    pub plan_review: Option<PlanReviewView>,
    /// The loop's current accepted checklist (`- [ ]`/`- [x]` lines), else null.
    pub checklist: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanReviewView {
    pub revision: u32,
    pub plan_version: u32,
    /// True only while the latest review awaits a decision.
    pub pending: bool,
    pub approved: bool,
    pub decisions: Vec<String>,
    pub approach: String,
    pub exclusions: String,
    /// The accepted checklist of the reviewed version (display only).
    pub plan: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// Feedback on the previous revision that this one was rewritten from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_feedback: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogTail {
    pub name: String,
    pub text: String,
    pub size: u64,
    /// Earlier bytes of the file were left out.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Receipt {
    pub run_id: String,
    pub action: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResumeOutcome {
    pub run_id: String,
    /// complete | task_failed | stopped | paused | owned_elsewhere | checkout_busy | needs_reconciliation | no_run | usage
    pub outcome: &'static str,
    pub message: String,
}

#[allow(clippy::large_enum_variant)] // one short-lived value per inspect; boxing only moves the size
enum Loaded {
    Serial(RunState),
    Diagnostic(Snapshot),
}

struct Inspected {
    loaded: Loaded,
    lease: LeaseInfo,
    pending: Vec<String>,
    decision: Option<DecisionRecord>,
    warnings: Vec<String>,
    actions: Actions,
    owner_lost: bool,
}

pub struct Operator {
    store: Store,
}

impl Operator {
    /// `root` is a state root as returned by `state::resolve_root`.
    pub fn new(root: &Path) -> Self {
        Self {
            store: Store::new(root),
        }
    }

    /// Newest-modified runs first, at most 100. An unreadable run is listed as `invalid`.
    pub fn list_runs(&self) -> Result<Vec<RunSummary>> {
        let runs = self.store.base().join("runs");
        if !state::private_dir(self.store.base())? || !state::private_dir(&runs)? {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for entry in fs::read_dir(&runs).map_err(io_err(&runs))? {
            let entry = entry.map_err(io_err(&runs))?;
            let Some(name) = entry.file_name().to_str().map(String::from) else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if state::validate_run_id(&name).is_ok() && meta.is_dir() {
                found.push((meta.modified().ok(), name));
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        found.truncate(MAX_RUNS);
        Ok(found
            .into_iter()
            .map(|(_, id)| match self.inspect_run(&id) {
                Ok((dir, ins)) => summarize(&id, &dir, &ins),
                Err(e) => invalid_summary(&id, &e),
            })
            .collect())
    }

    /// Full read-only view of one run: state, availability, tasks, evidence, logs, recent events.
    pub fn view(&self, run_id: &str) -> Result<RunView> {
        let (id, dir) = self.dir(run_id)?;
        let lease = lease::peek(&dir)?;
        let mut ins = self.inspect(&id, &dir, lease)?;
        let mut warnings = std::mem::take(&mut ins.warnings);
        let logs = list_logs(&dir).unwrap_or_else(|e| {
            warnings.push(clean(&e.to_string(), false));
            Vec::new()
        });
        let events = recent_events(&dir).unwrap_or_else(|e| {
            warnings.push(clean(&e.to_string(), false));
            Vec::new()
        });
        let watchdog = serial::read_watchdog(&dir).unwrap_or_else(|e| {
            warnings.push(clean(&e.to_string(), false));
            None
        });
        let activity = recent_activity(&dir, &logs, watchdog.as_ref());
        let handoff = read_handoff(&dir);
        let task_started_unix = watchdog.as_ref().map(|w| w.started_unix).or_else(|| {
            events
                .iter()
                .rev()
                .find(|e| e.kind == "task_started")
                .map(|e| e.at_unix)
        });
        let objective = match &ins.loaded {
            Loaded::Serial(st) => st.policy.objective.as_deref().map(|o| clean(o, true)),
            Loaded::Diagnostic(_) => None,
        };
        let (tasks, complete, evidence, branch) = match &ins.loaded {
            Loaded::Serial(st) => (
                tasks(st),
                st.phase == RunPhase::Complete
                    && st.failure.is_none()
                    && if st.policy.loop_.is_some() {
                        !st.done.is_empty()
                    } else {
                        st.done.len() == st.policy.tasks.len()
                    },
                if st.pilot {
                    PILOT_EVIDENCE
                } else {
                    SERIAL_EVIDENCE
                },
                st.worktree.as_ref().map(|w| clean(&w.branch, false)),
            ),
            Loaded::Diagnostic(_) => (Vec::new(), false, state::EVIDENCE, None),
        };
        let plan_review = match &ins.loaded {
            Loaded::Serial(st) => st
                .loop_state
                .as_ref()
                .and_then(|l| l.review.as_ref())
                .map(|r| PlanReviewView {
                    revision: r.revision,
                    plan_version: r.plan_version,
                    pending: st.phase == RunPhase::AwaitingPlanApproval
                        && !r.approved
                        && r.feedback.is_none()
                        && st.has_remaining(),
                    approved: r.approved,
                    decisions: r.decisions.iter().map(|d| clean(d, false)).collect(),
                    approach: clean(&r.approach, true),
                    exclusions: clean(&r.exclusions, true),
                    plan: serial::plan_at(&dir, r.plan_version)
                        .ok()
                        .flatten()
                        .map_or_else(String::new, |p| clean(&p, true)),
                    feedback: r.feedback.as_deref().map(|f| clean(f, true)),
                    prior_feedback: r.prior_feedback.as_deref().map(|f| clean(f, true)),
                }),
            Loaded::Diagnostic(_) => None,
        };
        let checklist = match &ins.loaded {
            Loaded::Serial(st) if st.policy.loop_.is_some() => st
                .plan
                .as_ref()
                .and_then(|p| serial::plan_at(&dir, p.version).ok().flatten())
                .map(|p| clean(&p, true)),
            _ => None,
        };
        let findings = match &ins.loaded {
            Loaded::Serial(st) => st
                .loop_state
                .as_ref()
                .and_then(|ls| {
                    serial::findings_at(&dir, ls.findings_version)
                        .ok()
                        .flatten()
                })
                .map(|text| clean(&text, true)),
            Loaded::Diagnostic(_) => None,
        };
        let diffstat = match &ins.loaded {
            Loaded::Serial(st) => st.worktree.as_ref().and_then(|w| {
                crate::git::diffstat_between(&st.policy.repo, &w.base_ref, &w.branch, 4096)
                    .map(|s| clean(&s, true))
            }),
            Loaded::Diagnostic(_) => None,
        };
        let (followed_by, parent_run) = match &ins.loaded {
            Loaded::Serial(st) => (st.followed_by.clone(), st.parent_run.clone()),
            Loaded::Diagnostic(_) => (None, None),
        };
        Ok(RunView {
            findings,
            plan_review,
            checklist,
            summary: summarize(&id, &dir, &ins),
            actions: ins.actions,
            tasks,
            complete,
            objective,
            evidence: evidence.into(),
            decision: ins.decision,
            logs,
            events,
            watchdog,
            activity,
            handoff,
            task_started_unix,
            branch,
            diffstat,
            followed_by,
            parent_run,
            warnings,
        })
    }

    /// The last `max_bytes` (capped at `MAX_LOG_TAIL`) of one file under the run's `logs/`.
    /// `name` is a listed log name, or a task's `gate_log` (`logs/<name>`).
    pub fn read_log(&self, run_id: &str, name: &str, max_bytes: usize) -> Result<LogTail> {
        let (_, dir) = self.dir(run_id)?;
        let name = name.strip_prefix("logs/").unwrap_or(name);
        let simple = !name.is_empty()
            && name.len() <= 128
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !simple {
            return Err(Error::new("usage", "log name must be a simple file name"));
        }
        let logs = dir.join("logs");
        let path = logs.join(name);
        let tail = if state::private_dir(&logs)? {
            tail_bytes(&path, max_bytes.min(MAX_LOG_TAIL) as u64)?
        } else {
            None
        };
        let (bytes, size) = tail.ok_or_else(|| Error::new("no_log", format!("no log {name}")))?;
        Ok(LogTail {
            name: name.into(),
            text: clean(&String::from_utf8_lossy(&bytes), true),
            size,
            truncated: size > bytes.len() as u64,
        })
    }

    /// Ask the lease holder to pause, stop or stop-now. Writes the control file only.
    pub fn control(&self, run_id: &str, control: Control) -> Result<Receipt> {
        let (id, dir) = self.dir(run_id)?;
        let ins = self.inspect(&id, &dir, lease::peek(&dir)?)?;
        let a = match control {
            Control::Pause => &ins.actions.pause,
            Control::Stop => &ins.actions.stop,
            Control::StopNow => &ins.actions.stop_now,
        };
        if !a.available {
            return Err(Error::new("unavailable", a.reason.clone()));
        }
        let path = dir.join(control.file());
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(_) => {}
            // A concurrent operator asked for the same thing; the request stands.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io_err(&path)(e)),
        }
        Ok(Receipt {
            run_id: id,
            action: control.file(),
            message: format!("{}: {}", control.file(), a.reason),
        })
    }

    /// Record an explicit operator decision. Takes the run lease while it checks and
    /// writes, so it cannot race the engine; changes nothing but `decision.json`.
    pub fn decide(&self, run_id: &str, decision: Decision, note: &str) -> Result<Receipt> {
        if note.len() > MAX_NOTE_BYTES {
            return Err(Error::new(
                "usage",
                format!("note is over {MAX_NOTE_BYTES} bytes"),
            ));
        }
        let note = clean(note.trim(), true);
        if decision == Decision::ChangesRequested && note.is_empty() {
            return Err(Error::new(
                "note_required",
                "say what needs to change; an empty request is not recorded",
            ));
        }
        let pick = |a: &Actions| match decision {
            Decision::Approved => a.approve.clone(),
            Decision::ChangesRequested => a.request_changes.clone(),
        };
        let refuse = |a: Available| Error::new("unavailable", a.reason);
        let (id, dir) = self.dir(run_id)?;
        let first = pick(&self.inspect(&id, &dir, lease::peek(&dir)?)?.actions);
        if !first.available {
            return Err(refuse(first));
        }
        let _lease = match lease::claim(&dir, "operator-decision")? {
            Claim::Won(l) => l,
            Claim::Lost(_) => {
                return Err(Error::new("unavailable", "run is owned by a live process"));
            }
        };
        // We hold the only lock now, so the lease reads as free; recheck under it.
        let free = LeaseInfo {
            state: LeaseState::Free,
            pid: None,
            command: None,
            started_at_unix: None,
        };
        let again = pick(&self.inspect(&id, &dir, free)?.actions);
        if !again.available {
            return Err(refuse(again));
        }
        let record = DecisionRecord {
            schema_version: 1,
            run_id: id.clone(),
            decision,
            note,
            at_unix: state::now_unix(),
            effect: DECISION_EFFECT.into(),
        };
        publish_decision(&dir, &record)?;
        Ok(Receipt {
            run_id: id,
            action: match decision {
                Decision::Approved => "approve",
                Decision::ChangesRequested => "request_changes",
            },
            message: "decision recorded; no Git change was made".into(),
        })
    }

    /// Record approve/edit for the pending plan review (revision-bound). Records only: it never
    /// spawns or resumes; call `resume` afterwards.
    pub fn plan_decision(
        &self,
        run_id: &str,
        approve: bool,
        revision: u32,
        note: &str,
    ) -> Result<Receipt> {
        let (id, _) = self.dir(run_id)?;
        serial::record_plan_decision(&self.store, &id, approve, revision, note)?;
        Ok(Receipt {
            run_id: id,
            action: if approve { "plan_approve" } else { "plan_edit" },
            message: "plan decision recorded; resume to continue".into(),
        })
    }

    /// Merge a completed run's worktree branch onto its base branch (fast-forward only).
    pub fn merge(&self, run_id: &str) -> Result<serial::MergeOutcome> {
        let (id, _) = self.dir(run_id)?;
        serial::merge_run(&self.store, &id)
    }

    /// Start a follow-up run adopting `parent_id`'s completed, unmerged worktree.
    /// `on_ready` fires once parent and child state are durably linked and the parent lease is released.
    pub fn follow_up_with_ready(
        &self,
        parent_id: &str,
        child_id: &str,
        objective: &str,
        on_ready: impl FnOnce(),
    ) -> Result<ResumeOutcome> {
        let (parent_id, _) = self.dir(parent_id)?;
        let child_id = state::validate_run_id(child_id).map_err(|m| Error::new("usage", m))?;
        Ok(outcome(
            child_id.clone(),
            serial::start_follow_up(&self.store, &parent_id, &child_id, objective, on_ready)?,
            true,
        ))
    }

    /// Continue a paused, stopped, or owner-lost run through the engine.
    /// BLOCKING for the whole resumed run; see the module note.
    pub fn resume(&self, run_id: &str) -> Result<ResumeOutcome> {
        self.resume_with_ready(run_id, || {})
    }

    /// Like `resume`, calling `on_ready` right after ownership, checkout guard, stopped-worktree
    /// reset and journal recovery succeed — just before task execution begins.
    pub fn resume_with_ready(
        &self,
        run_id: &str,
        on_ready: impl FnOnce(),
    ) -> Result<ResumeOutcome> {
        let (id, dir) = self.dir(run_id)?;
        let ins = self.inspect(&id, &dir, lease::peek(&dir)?)?;
        if !ins.actions.resume.available {
            return Err(Error::new("unavailable", ins.actions.resume.reason));
        }
        let pilot = matches!(ins.loaded, Loaded::Serial(ref st) if st.pilot);
        Ok(outcome(
            id.clone(),
            serial::resume_with_ready(&self.store, &id, on_ready)?,
            pilot,
        ))
    }

    /// Run one pilot to the end through the engine, as `pilot-run` does; blocks like `resume`.
    /// The caller loaded the policy once and owns its guards. The hook runs under the engine's
    /// checkout guard, before the run directory exists (see `serial::start_pilot_guarded`).
    pub fn launch_pilot_guarded(
        &self,
        run_id: &str,
        policy: serial::Policy,
        under_guard: impl FnOnce(&serial::Policy) -> Result<()>,
    ) -> Result<ResumeOutcome> {
        let id = state::validate_run_id(run_id).map_err(|m| Error::new("usage", m))?;
        Ok(outcome(
            id.clone(),
            serial::start_pilot_guarded(&self.store, &id, policy, under_guard)?,
            true,
        ))
    }

    fn dir(&self, run_id: &str) -> Result<(String, PathBuf)> {
        let id = state::validate_run_id(run_id).map_err(|m| Error::new("usage", m))?;
        match self.store.run_dir(&id, false)? {
            Some(dir) => Ok((id, dir)),
            None => Err(Error::new("no_run", format!("no such run: {id}"))),
        }
    }

    fn inspect_run(&self, id: &str) -> Result<(PathBuf, Inspected)> {
        let (id, dir) = self.dir(id)?;
        let lease = lease::peek(&dir)?;
        let ins = self.inspect(&id, &dir, lease)?;
        Ok((dir, ins))
    }

    fn inspect(&self, id: &str, dir: &Path, lease: LeaseInfo) -> Result<Inspected> {
        let loaded = match serial::read_state(dir, id)? {
            Some(st) => Loaded::Serial(st),
            None => Loaded::Diagnostic(state::read_snapshot(dir, id)?),
        };
        let held = lease.state == LeaseState::Held;
        let pending: Vec<String> = ["PAUSE", "STOP", "STOP-NOW"]
            .iter()
            .filter(|n| fs::symlink_metadata(dir.join(n)).is_ok())
            .map(|n| n.to_string())
            .collect();
        let mut warnings = Vec::new();
        // An unreadable decision file still counts as a decision: never record over it.
        let (decision, decided) = match read_decision(dir, id) {
            Ok(d) => (d.clone(), d.is_some()),
            Err(e) => {
                warnings.push(clean(&e.to_string(), false));
                (None, true)
            }
        };
        let owner_lost = match &loaded {
            Loaded::Serial(st) => {
                matches!(
                    st.phase,
                    RunPhase::Worker | RunPhase::Gate | RunPhase::Committing
                ) && !held
            }
            Loaded::Diagnostic(s) => s.phase == Phase::GateRunning && !held,
        };
        let actions = actions(&loaded, held, &pending, decided);
        Ok(Inspected {
            loaded,
            lease,
            pending,
            decision,
            warnings,
            actions,
            owner_lost,
        })
    }
}

fn actions(loaded: &Loaded, held: bool, pending: &[String], decided: bool) -> Actions {
    let Loaded::Serial(st) = loaded else {
        let no = Available::no(
            "diagnostic-gate run: it honours no controls, resumes nothing and verifies nothing (not bound to a Git snapshot)",
        );
        return Actions {
            pause: no.clone(),
            stop: no.clone(),
            stop_now: no.clone(),
            resume: no.clone(),
            approve: no.clone(),
            request_changes: no.clone(),
            merge: no.clone(),
            follow_up: no,
        };
    };
    use RunPhase::*;
    let phase = st.phase;
    let active = matches!(phase, Idle | Worker | Gate | Committing);
    let has = |n: &str| pending.iter().any(|p| p == n);
    let live = |blocked: Option<&str>, will: &str| {
        if !held {
            Available::no(
                "not owned by a live process; controls are only honoured by the lease holder",
            )
        } else if !active {
            Available::no(&format!("run is {phase:?}").to_lowercase())
        } else if let Some(b) = blocked {
            Available::no(b)
        } else {
            Available::yes(will)
        }
    };
    let stop_pending = has("STOP") || has("STOP-NOW");
    let pause = live(
        if has("PAUSE") {
            Some("PAUSE already requested")
        } else if stop_pending {
            Some("a stop is already requested")
        } else {
            None
        },
        "parks the run at the next task boundary; resume continues it",
    );
    let stop = live(
        stop_pending.then_some("a stop is already requested"),
        "finishes the current task, then stops; any commits already made are preserved",
    );
    let stop_now = live(
        has("STOP-NOW").then_some("STOP-NOW already requested"),
        "interrupts only the in-flight worker or gate (not the commit window); any commits already made are preserved",
    );
    let resume = if held {
        Available::no("owned by a live process")
    } else if decided {
        Available::no("a decision is already recorded")
    } else {
        match phase {
            Paused => Available::yes("continues from the persisted manifest"),
            Stopped if st.has_remaining() => Available::yes(
                "keeps the interrupted task's uncommitted work, snapshots it and continues it in a fresh session; unsafe or out-of-scope work is refused",
            ),
            Stopped => Available::no("stopped with no remaining tasks"),
            Idle => Available::yes("the owner exited between tasks; the engine continues"),
            AwaitingPlanApproval if st.has_remaining() => {
                match st.loop_state.as_ref().and_then(|l| l.review.as_ref()) {
                    Some(r) if r.approved => {
                        Available::yes("the plan is approved; build sessions continue autonomously")
                    }
                    Some(r) if r.feedback.is_some() => Available::yes(
                        "a planning-only session rewrites the plan from your feedback; the new revision comes back for your approval before anything is built",
                    ),
                    _ => Available::no("the plan awaits an operator decision"),
                }
            }
            AwaitingPlanApproval => Available::no("the plan awaits an operator decision"),
            Committing => Available::yes(
                "the engine completes a landed commit, or refuses without changing anything",
            ),
            Worker | Gate => Available::no(
                "the owner was lost mid-task and the worktree may hold unverified work; needs manual reconciliation",
            ),
            Failed
                if st.has_remaining()
                    && (!st.pilot || st.policy.loop_.is_some() || st.policy.tasks.len() > 1) =>
            {
                Available::yes(
                    "request retry in the same run; checkpoint, branch, progress and ownership are checked on request and unsafe work is refused",
                )
            }
            Failed => Available::no("terminal; this run is one-shot or has no remaining tasks"),
            Complete => Available::no("already complete"),
        }
    };
    let blocked = if held {
        Some("run is owned by a live process")
    } else if decided {
        Some("a decision is already recorded")
    } else {
        None
    };
    let approve = if let Some(b) = blocked {
        Available::no(b)
    } else if phase != Complete
        || st.policy.loop_.is_some()
        || st.done.len() != st.policy.tasks.len()
        || st.failure.is_some()
    {
        Available::no("run is not complete: approval needs every task committed")
    } else {
        Available::yes(if st.pilot {
            "records approval only: no Git change"
        } else {
            "records approval only: no Git change (fixture runner)"
        })
    };
    let request_changes = if let Some(b) = blocked {
        Available::no(b)
    } else if st
        .policy
        .loop_
        .as_ref()
        .is_some_and(|l| l.require_plan_approval)
    {
        Available::no("upfront-review loop runs have no post-completion approval gate")
    } else if !matches!(phase, Complete | Failed | Stopped) {
        Available::no("run is not finished; pause or stop it first")
    } else {
        Available::yes("records the request only; nothing is changed, discarded or relaunched")
    };
    // Single-task pilots have no task boundary to pause or stop at; multi-task pilots allow
    // graceful task-boundary PAUSE/STOP, and any stopped/paused run can be resumed.
    let single_task_pilot = |a: Available| {
        if st.pilot && st.policy.loop_.is_none() && st.policy.tasks.len() <= 1 && a.available {
            Available::no(
                "single-task run: no task boundary to pause or stop at; Stop now interrupts it",
            )
        } else {
            a
        }
    };
    let merge = if held {
        Available::no("run is owned by a live process")
    } else if phase != Complete {
        Available::no("run is not complete")
    } else if let Some(child) = &st.followed_by {
        Available::no(&format!("continued by run {child}"))
    } else if let Some(w) = &st.worktree {
        let base_label = w
            .base_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(&w.base_ref);
        Available::yes(&format!(
            "fast-forwards {base_label} to {} and removes the worktree; refuses without changing anything if {base_label} moved or the worktree is dirty",
            w.branch
        ))
    } else {
        Available::no("no worktree to merge (already merged or ran directly in base checkout)")
    };
    let follow_up = if held {
        Available::no("run is owned by a live process")
    } else if phase != Complete {
        Available::no("run is not complete")
    } else if let Some(child) = &st.followed_by {
        Available::no(&format!("continued by run {child}"))
    } else if st.policy.loop_.is_none() {
        Available::no("only objective loop runs support follow-up")
    } else if let Some(w) = &st.worktree {
        if !w.path.is_dir() {
            Available::no("worktree directory no longer exists")
        } else {
            Available::yes(&format!(
                "starts a follow-up run on branch {} with a short plan for your edit; waits for your approval before building",
                w.branch
            ))
        }
    } else {
        Available::no("no worktree to follow up (already merged or ran directly in base checkout)")
    };
    Actions {
        pause: single_task_pilot(pause),
        stop: single_task_pilot(stop),
        stop_now,
        resume,
        approve,
        request_changes,
        merge,
        follow_up,
    }
}

fn outcome(run_id: String, f: Finish, pilot: bool) -> ResumeOutcome {
    let (outcome, message) = match f {
        Finish::Complete if pilot => (
            "complete",
            "committed after the gate passed".into(),
        ),
        Finish::Complete => ("complete", "all tasks committed (fixture runner)".into()),
        Finish::TaskFailed => (
            "task_failed",
            "a task failed; nothing was committed for it".into(),
        ),
        Finish::Stopped => (
            "stopped",
            "stopped; nothing further committed, worktree preserved".into(),
        ),
        Finish::Paused => ("paused", "paused again at a task boundary".into()),
        Finish::AwaitingPlanApproval => (
            "awaiting_plan_approval",
            "planning finished; the plan awaits an operator decision".into(),
        ),
        Finish::OwnedElsewhere => (
            "owned_elsewhere",
            "owned by another process; nothing was changed".into(),
        ),
        Finish::CheckoutBusy => (
            "checkout_busy",
            "another lmloop process holds this Git checkout; the journal, run.json and Git were not changed".into(),
        ),
        Finish::NeedsReconciliation(m) => ("needs_reconciliation", clean(&m, false)),
        Finish::NoRun => ("no_run", "no such fixture run".into()),
        Finish::Usage(m) => ("usage", clean(&m, false)),
    };
    ResumeOutcome {
        run_id,
        outcome,
        message,
    }
}

fn snake<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// Worker, log and operator text is untrusted terminal input: no control characters.
pub fn clean(s: &str, multiline: bool) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && !(multiline && matches!(c, '\n' | '\t')) {
                '\u{FFFD}'
            } else {
                c
            }
        })
        .collect()
}

fn invalid_summary(id: &str, e: &Error) -> RunSummary {
    RunSummary {
        run_id: id.into(),
        kind: RunKind::Invalid,
        phase: "invalid".into(),
        lease: None,
        owner_lost: false,
        tasks_done: 0,
        tasks_total: 0,
        sessions_started: None,
        max_sessions: None,
        failure: None,
        pending_controls: Vec::new(),
        problem: Some(clean(&e.to_string(), false)),
        repo_label: None,
        active_task: None,
        updated_at_unix: None,
    }
}

fn project_label(repo: &Path) -> Option<String> {
    let leaf = repo.file_name().and_then(|s| s.to_str())?;
    let chosen = if leaf == "site" {
        repo.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(leaf)
    } else {
        leaf
    };
    let s = clean(chosen, false);
    if s.is_empty() { None } else { Some(s) }
}

fn dir_updated_unix(dir: &Path) -> Option<u64> {
    ["watchdog.json", "run.json", "events.jsonl", ""]
        .into_iter()
        .filter_map(|name| {
            let p = if name.is_empty() {
                dir.to_path_buf()
            } else {
                dir.join(name)
            };
            fs::symlink_metadata(p)
                .ok()?
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs())
        })
        .max()
}

fn summarize(id: &str, dir: &Path, ins: &Inspected) -> RunSummary {
    let (kind, phase, done, total, failure, project, active_task) = match &ins.loaded {
        Loaded::Serial(st) => {
            let active = if st.phase != RunPhase::Complete {
                st.policy
                    .tasks
                    .get(st.next_task)
                    .map(|t| clean(&t.id, false))
            } else {
                None
            };
            (
                if st.pilot {
                    RunKind::SerialPilot
                } else {
                    RunKind::SerialFixture
                },
                snake(&st.phase),
                st.done.len(),
                // A loop has no fixed total: it runs until its plan is done.
                st.policy.tasks.len(),
                st.failure
                    .as_ref()
                    .map(|f| clean(&format!("{}: {} ({})", f.task, f.reason, f.detail), false)),
                project_label(&st.policy.repo),
                active,
            )
        }
        Loaded::Diagnostic(s) => (
            RunKind::DiagnosticGate,
            if ins.owner_lost {
                "interrupted".into()
            } else {
                snake(&s.phase)
            },
            0,
            0,
            None,
            None,
            None,
        ),
    };
    RunSummary {
        run_id: id.into(),
        kind,
        phase,
        lease: Some(ins.lease.clone()),
        owner_lost: ins.owner_lost,
        tasks_done: done,
        tasks_total: total,
        sessions_started: match &ins.loaded {
            Loaded::Serial(st) => st.loop_state.as_ref().map(|l| l.sessions_started),
            Loaded::Diagnostic(_) => None,
        },
        max_sessions: match &ins.loaded {
            Loaded::Serial(st) => st.policy.loop_.as_ref().map(|l| l.max_sessions),
            Loaded::Diagnostic(_) => None,
        },
        failure,
        pending_controls: ins.pending.clone(),
        problem: None,
        repo_label: project,
        active_task,
        updated_at_unix: dir_updated_unix(dir),
    }
}

fn tasks(st: &RunState) -> Vec<TaskView> {
    st.policy
        .tasks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let done = st.done.get(i);
            let state = if done.is_some() {
                TaskState::Committed
            } else if i == st.next_task {
                match st.phase {
                    RunPhase::Worker | RunPhase::Gate | RunPhase::Committing => TaskState::Running,
                    RunPhase::Failed => TaskState::Failed,
                    _ => TaskState::Pending,
                }
            } else {
                TaskState::Pending
            };
            TaskView {
                id: t.id.clone(),
                state,
                commit: done.map(|d| d.commit.clone()),
                gate_log: done.map(|d| clean(&d.gate_log, false)),
                changed: done
                    .map(|d| d.changed.iter().map(|p| clean(p, false)).collect())
                    .unwrap_or_default(),
            }
        })
        .collect()
}

/// Newest `MAX_LOGS` regular `*.log` files with simple names, oldest first.
fn list_logs(dir: &Path) -> Result<Vec<String>> {
    let logs = dir.join("logs");
    if !state::private_dir(&logs)? {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&logs).map_err(io_err(&logs))? {
        let entry = entry.map_err(io_err(&logs))?;
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        let simple = name.len() <= 128
            && name.ends_with(".log")
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if simple && fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file()) {
            names.push(name);
        }
    }
    names.sort();
    names.drain(..names.len().saturating_sub(MAX_LOGS));
    Ok(names)
}

/// The last `max` bytes of a private regular file, with the file's full size; `None` if absent.
fn tail_bytes(path: &Path, max: u64) -> Result<Option<(Vec<u8>, u64)>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(path)(e)),
    };
    state::check_file(&file, path)?;
    let size = file.metadata().map_err(io_err(path))?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(max)))
        .map_err(io_err(path))?;
    let mut buf = Vec::new();
    file.take(max).read_to_end(&mut buf).map_err(io_err(path))?;
    Ok(Some((buf, size)))
}

fn recent_events(dir: &Path) -> Result<Vec<EventView>> {
    let Some((bytes, size)) = tail_bytes(&dir.join("events.jsonl"), EVENT_TAIL_BYTES)? else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8_lossy(&bytes);
    // A tail that starts mid-file starts mid-line: drop that fragment.
    let skip = usize::from(size > bytes.len() as u64);
    let lines: Vec<&str> = text.lines().skip(skip).collect();
    let from = lines.len().saturating_sub(EVENT_TAIL_LINES);
    Ok(lines[from..]
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| EventView {
            seq: v["seq"].as_u64().unwrap_or(0),
            at_unix: v["at_unix"].as_u64().unwrap_or(0),
            kind: clean(v["kind"].as_str().unwrap_or(""), false),
            task: v["task"].as_str().map(|t| clean(t, false)),
            data: v["data"]
                .to_string()
                .chars()
                .take(EVENT_DATA_CHARS)
                .collect(),
        })
        .collect())
}

const ACTIVITY_LOG_BYTES: u64 = 256 * 1024;
const ACTIVITY_MAX_ITEMS: usize = 20;
const HANDOFF_MAX_BYTES: u64 = 16 * 1024;

/// Recent completed tool calls for the run: live from `watchdog.json` when populated,
/// falling back to scanning the tail of the newest worker log so finished/older runs
/// also show a human-readable action feed.
fn recent_activity(
    dir: &Path,
    logs: &[String],
    watchdog: Option<&serial::WatchdogEvidence>,
) -> Vec<serial::ActivityItem> {
    if let Some(wd) = watchdog
        && !wd.recent.is_empty()
    {
        return wd.recent.clone();
    }
    let logs_dir = dir.join("logs");
    if !state::private_dir(&logs_dir).unwrap_or(false) {
        return Vec::new();
    }
    // Check newest logs first (a committed task writes a gate log right after its worker log).
    for name in logs.iter().rev().take(3) {
        let Ok(Some((bytes, size))) = tail_bytes(&logs_dir.join(name), ACTIVITY_LOG_BYTES) else {
            continue;
        };
        let skip = usize::from(size > bytes.len() as u64);
        let mut items = Vec::new();
        let mut starts = crate::protocol::ToolStarts::default();
        for line in bytes.split(|b| *b == b'\n').skip(skip) {
            if let Some(ev) = crate::protocol::tool_event(line, &mut starts) {
                items.push(serial::ActivityItem {
                    at_unix: ev.at_unix.unwrap_or(0),
                    tool: ev.name,
                    target: ev.target,
                });
            }
        }
        if !items.is_empty() {
            if items.len() > ACTIVITY_MAX_ITEMS {
                items.drain(..items.len() - ACTIVITY_MAX_ITEMS);
            }
            return items;
        }
    }
    Vec::new()
}

fn read_handoff(dir: &Path) -> Option<String> {
    let (bytes, _) = tail_bytes(&dir.join("handoff.md"), HANDOFF_MAX_BYTES).ok()??;
    let text = clean(&String::from_utf8_lossy(&bytes), true);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_decision(dir: &Path, id: &str) -> Result<Option<DecisionRecord>> {
    let Some(text) = state::read_bounded(&dir.join(DECISION_FILE))? else {
        return Ok(None);
    };
    let rec: DecisionRecord = serde_json::from_str(&text)
        .map_err(|e| Error::new("malformed", format!("{DECISION_FILE}: {e}")))?;
    if rec.schema_version != 1 || rec.run_id != id || rec.effect != DECISION_EFFECT {
        return Err(Error::new(
            "malformed",
            format!("{DECISION_FILE} is not a decision for this run"),
        ));
    }
    Ok(Some(rec))
}

/// Exclusive atomic publish: write a temp file, then hard-link it into place, which
/// fails if a decision already exists.
fn publish_decision(dir: &Path, rec: &DecisionRecord) -> Result<()> {
    let tmp = dir.join(format!("{DECISION_FILE}.{}.tmp", std::process::id()));
    let dest = dir.join(DECISION_FILE);
    let mut body = serde_json::to_vec_pretty(rec).map_err(|e| Error::new("io", e.to_string()))?;
    body.push(b'\n');
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(io_err(&tmp))?;
    file.write_all(&body)
        .and_then(|()| file.sync_all())
        .map_err(io_err(&tmp))?;
    let linked = fs::hard_link(&tmp, &dest);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::new("unavailable", "a decision is already recorded"));
        }
        Err(e) => return Err(io_err(&dest)(e)),
    }
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_err(dir))
}

#[cfg(test)]
mod tests;
