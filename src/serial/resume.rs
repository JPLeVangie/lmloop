//! Resume validation, reconciliation, and recovery for serial runs.

use super::{
    Ctx, Finish, MAX_TIMEOUT_SECS, PartialRetry, Progress, RUNNER_SNAPSHOT, RunPhase,
    archive_controls, archive_failed_attempt, check_plan_root, checkout, claim, crash_point, drive,
    fingerprint, finish_commit, git, io_err, is_runner_launch, journal, pi_override, plan_at,
    read_state, retry_repo, sync_export, unsynced, write_new_private,
};
use crate::gate;
use crate::git::Repo;
use crate::state::{self, Error, Result, Store};
use serde_json::json;
use std::fs::{self, File};
use std::path::Path;

/// Continue a paused, stopped, idle, or committing run. `on_ready` fires once ownership,
/// checkout guard, state checks, retained-work snapshot, and journal recovery have
/// all succeeded — right before `drive` begins executing tasks.
pub fn resume_with_ready(store: &Store, run_id: &str, on_ready: impl FnOnce()) -> Result<Finish> {
    resume_with_options(store, run_id, None, false, None, on_ready)
}

pub fn resume_with_options(
    store: &Store,
    run_id: &str,
    idle_secs: Option<u64>,
    pi: bool,
    model: Option<&str>,
    on_ready: impl FnOnce(),
) -> Result<Finish> {
    if idle_secs.is_some_and(|n| n == 0 || n > MAX_TIMEOUT_SECS) {
        return Ok(Finish::Usage(format!(
            "idle-secs must be 1-{MAX_TIMEOUT_SECS}"
        )));
    }
    let Some(dir) = store.run_dir(run_id, false)? else {
        return Ok(Finish::NoRun);
    };
    let Ok(_lease) = claim(&dir, "resume")? else {
        return Ok(Finish::OwnedElsewhere);
    };
    let _signals = gate::SignalScope::install();
    let Some(st) = read_state(&dir, run_id)? else {
        return Ok(Finish::NoRun);
    };
    if let Some(ps) = st.plan.as_ref().filter(|_| st.phase != RunPhase::Complete) {
        let wt = match &st.policy.worktree {
            Some(w) => Some(fs::canonicalize(&w.root).map_err(io_err(&w.root))?),
            None => None,
        };
        let ok = check_plan_root(store, &st.policy, wt.as_deref()).and_then(|()| {
            if fs::canonicalize(&ps.dir).ok().as_deref() == Some(ps.dir.as_path()) {
                state::private_dir(&ps.dir)
            } else {
                Ok(false)
            }
        });
        if !matches!(ok, Ok(true)) {
            return Ok(Finish::NeedsReconciliation(format!(
                "run {run_id}: plan directory is missing or unsafe; nothing was changed"
            )));
        }
    }
    if pi && model.is_some() {
        return Ok(Finish::Usage("--pi and --model cannot be combined".into()));
    }
    let replacement = if let Some(model) = model {
        if !matches!(st.phase, RunPhase::Failed | RunPhase::Stopped)
            || st.loop_state.is_none()
            || st.resume_pending.is_some()
        {
            return Ok(Finish::Usage(
                "--model requires a failed or stopped loop with no pending resume".into(),
            ));
        }
        let argv = &st.policy.worker.argv;
        if !is_runner_launch(argv) || argv.get(3).map(String::as_str) != Some("--config") {
            return Ok(Finish::Usage(
                "--model requires a saved runner launch".into(),
            ));
        }
        let Some(path) = argv.get(4).map(Path::new) else {
            return Ok(Finish::Usage(
                "--model requires a saved runner snapshot".into(),
            ));
        };
        if path.parent() != Some(dir.as_path())
            || !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n == RUNNER_SNAPSHOT
                    || ((n.starts_with("runner-pi-") || n.starts_with("runner-model-"))
                        && n.ends_with(".json"))
            })
        {
            return Ok(Finish::Usage(
                "--model requires a run-local runner snapshot".into(),
            ));
        }
        match crate::runner::launcher::model_replacement(path, model) {
            Ok(bytes) => Some(bytes),
            Err((_, msg)) => return Ok(Finish::Usage(msg)),
        }
    } else if pi {
        if !matches!(st.phase, RunPhase::Failed | RunPhase::Stopped)
            || st.loop_state.is_none()
            || st.resume_pending.is_some()
        {
            return Ok(Finish::Usage(
                "--pi requires a failed or stopped loop with no pending resume".into(),
            ));
        }
        match pi_override(&dir, &st.policy.worker.argv) {
            Ok(bytes) => Some(bytes),
            Err(msg) => return Ok(Finish::Usage(msg)),
        }
    } else {
        None
    };
    if idle_secs.is_some() && (st.phase != RunPhase::Failed || st.policy.worker.watchdog.is_none())
    {
        return Ok(Finish::Usage(
            "idle-secs requires a failed run with a worker watchdog".into(),
        ));
    }
    // Only a resume that may go on to write takes the checkout; complete/lost runs stay
    // read-only refusals even while another process holds it.
    let _checkout = if matches!(
        st.phase,
        RunPhase::Paused
            | RunPhase::AwaitingPlanApproval
            | RunPhase::Stopped
            | RunPhase::Idle
            | RunPhase::Committing
            | RunPhase::Failed
    ) {
        match checkout(st.active_repo())? {
            Ok(Some(g)) => Some(g),
            Ok(None) => {
                // A resume that may commit never goes on unguarded.
                return Ok(Finish::NeedsReconciliation(format!(
                    "run {run_id}: the run's repo is not a Git repository, so its checkout cannot be guarded; the journal, run.json and Git were not changed"
                )));
            }
            Err(()) => return Ok(Finish::CheckoutBusy),
        }
    } else {
        None
    };
    let refuse = |why: &str| {
        Ok(Finish::NeedsReconciliation(format!(
            "run {run_id}: {why}; nothing was changed"
        )))
    };
    let expected_head = || st.expected_head();
    // A spent loop budget refuses before any control, journal or run-state write. A landed
    // commit intent (`committing`) may still be recovered; the drive then stops on budget.
    if st.loop_exhausted() && !matches!(st.phase, RunPhase::Committing | RunPhase::Complete) {
        return refuse("the loop's session budget is exhausted");
    }
    let mut partial_retry = None;
    // Only resumable phases reach the journal; every refusal below preserves live state and Git.
    match st.phase {
        RunPhase::Complete => return Ok(Finish::Complete),
        // Failed and stopped runs share one retry path: retained edits are validated and
        // snapshotted, never reset (docs/design.md, Failure and stop).
        RunPhase::Failed | RunPhase::Stopped => {
            let what = if st.phase == RunPhase::Failed {
                "failed"
            } else {
                "stopped"
            };
            if !st.has_remaining() {
                return refuse(&format!("the {what} run has no remaining tasks"));
            }
            if st.intent.is_some() {
                return refuse(&format!("the {what} run has an unresolved commit intent"));
            }
            // ponytail: a shared-repo run stopped before its first commit has no recorded
            // checkpoint, so HEAD movement since launch is undetectable; the scope and index
            // checks below still apply. Upgrade: record the start head in run.json.
            let start_head = (st.phase == RunPhase::Stopped && expected_head().is_none())
                .then(|| git(st.active_repo(), &["rev-parse", "--verify", "-q", "HEAD"]).ok())
                .flatten();
            let Some(head) = expected_head().or(start_head.as_deref()) else {
                return refuse(&format!(
                    "the {what} run has no trustworthy committed checkpoint"
                ));
            };
            if st.done.len() != st.next_task
                || st
                    .done
                    .iter()
                    .zip(&st.policy.tasks)
                    .any(|(d, t)| d.task != t.id)
            {
                return refuse(&format!(
                    "the {what} run has no trustworthy committed checkpoint"
                ));
            }
            let (cp_id, cp_scopes) = st.checkpoint_task().expect("remaining work");
            let scopes: Vec<&str> = cp_scopes.iter().map(String::as_str).collect();
            let checked = Repo::open_failed_retry(st.active_repo(), head, &scopes);
            if let Err(e) = &checked {
                return refuse(&format!(
                    "cannot safely resume {what} worktree ({}): {}",
                    e.kind, e.message
                ));
            }
            if let Some(w) = &st.worktree {
                let expected_ref = format!("refs/heads/{}", w.branch);
                if git(st.active_repo(), &["symbolic-ref", "-q", "HEAD"])
                    .ok()
                    .as_deref()
                    != Some(expected_ref.as_str())
                {
                    return refuse(&format!("the {what} worktree is on another branch"));
                }
            }
            if let Some(w) = &st.policy.worker.watchdog {
                let progress = match w.writer_gid {
                    Some(gid) => Progress::open_shared(&w.progress_file, st.active_repo(), gid),
                    None => Progress::open(&w.progress_file, st.active_repo()),
                };
                if let Err(e) = progress {
                    return refuse(&format!(
                        "worker progress is unusable ({}): {}",
                        e.kind, e.message
                    ));
                }
            }
            if st.phase == RunPhase::Failed
                && st.pilot
                && st.policy.loop_.is_none()
                && st.policy.tasks.len() <= 1
            {
                return refuse("single-task run is one-shot");
            }
            if st.resume_pending.is_some() {
                if let Some(retry) = &st.partial_retry {
                    if let Err(e) = retry_repo(&st, &dir, retry) {
                        return refuse(&format!("interrupted retry cannot be recovered: {e}"));
                    }
                    partial_retry = Some(retry.clone());
                } else if let Err(e) = Repo::open(st.active_repo()) {
                    return refuse(&format!("interrupted clean retry changed: {e}"));
                }
            } else {
                match Repo::open(st.active_repo()) {
                    Ok(_) => {}
                    Err(e) if e.kind == "git_dirty" => {
                        let repo = checked.expect("checked above");
                        let scratch = dir.join("scratch");
                        state::ensure_private_dir(&scratch, false)?;
                        let snapshot = match repo.capture(&scopes, &scratch) {
                            Ok(s) => s,
                            Err(e) => {
                                return refuse(&format!(
                                    "partial work cannot be snapshotted ({}): {}",
                                    e.kind, e.message
                                ));
                            }
                        };
                        // Bound/validate before syncing. Snapshot is evidence, not a successful task.
                        if let Err(e) = fingerprint(&snapshot.export)
                            .and_then(|_| repo.verify_snapshot_export(&snapshot))
                        {
                            return Ok(Finish::NeedsReconciliation(format!(
                                "run {run_id}: partial snapshot validation failed ({}): {}; worktree, controls and run state were not changed; diagnostic snapshot retained at {}",
                                e.kind,
                                e.message,
                                snapshot.export.display()
                            )));
                        }
                        sync_export(&snapshot.export)?;
                        for p in [
                            snapshot.export.parent().expect("snapshot parent"),
                            &scratch,
                            &dir,
                        ] {
                            File::open(p)
                                .and_then(|f| f.sync_all())
                                .map_err(io_err(p))?;
                        }
                        partial_retry = Some(PartialRetry {
                            task: cp_id.clone(),
                            snapshot,
                            gate_log: None,
                        });
                    }
                    Err(e) => {
                        return refuse(&format!(
                            "unsafe retry baseline ({}): {}",
                            e.kind, e.message
                        ));
                    }
                }
            }
        }
        RunPhase::Worker | RunPhase::Gate => {
            return refuse(
                "the previous owner was lost mid-task; the worktree may hold unverified work",
            );
        }
        RunPhase::Paused | RunPhase::Idle => {}
        RunPhase::AwaitingPlanApproval => {
            if !st.has_remaining() {
                return refuse("the session budget is exhausted");
            }
            let decided = st
                .loop_state
                .as_ref()
                .and_then(|l| l.review.as_ref())
                .is_some_and(|r| r.approved || r.feedback.is_some());
            if !decided {
                return refuse("the plan awaits an operator decision");
            }
            if let Err(e) = plan_at(&dir, st.plan.as_ref().map_or(0, |p| p.version)) {
                return refuse(&format!("accepted plan is unsafe: {e}"));
            }
            match Repo::open(st.active_repo()) {
                Ok(r) if expected_head().is_none_or(|h| h == r.head) => {}
                _ => return refuse("the repository is dirty or HEAD moved since planning"),
            }
        }
        RunPhase::Committing => {
            let i = st
                .intent
                .clone()
                .ok_or_else(|| Error::new("malformed", "committing without intent"))?;
            let repo = st.active_repo();
            let rev = |spec: &str| git(repo, &["rev-parse", "--verify", "-q", spec]).ok();
            let attached = git(repo, &["symbolic-ref", "-q", "HEAD"]).ok().as_deref()
                == Some(i.ref_name.as_str());
            let landed = attached
                && rev(&i.ref_name).as_deref() == Some(i.commit.as_str())
                && rev(&format!("{}^", i.commit)).as_deref() == Some(i.head.as_str())
                && rev(&format!("{}^{{tree}}", i.commit)).as_deref() == Some(i.tree.as_str());
            if !landed {
                // Nothing is written: run.json keeps the intent, and the commit object stays in Git.
                return refuse(&format!(
                    "a commit ({}) was intended but the ref is not at it (CAS did not complete, or the ref moved)",
                    i.commit
                ));
            }
        }
    }
    // Under the lease, before controls or the engine change: repair a torn journal tail.
    let log = match journal(&dir, run_id, true)? {
        Ok(l) => l,
        Err(f) => return Ok(f),
    };
    let phase = st.phase;
    let mut c = Ctx {
        dir: &dir,
        log,
        st,
        fresh_run: false,
    };
    match phase {
        RunPhase::AwaitingPlanApproval => {
            c.st.phase = RunPhase::Idle;
            c.st.failure = None;
            c.save()?;
            c.emit("run_resumed", None, json!({ "after": "plan_decision" }))?;
        }
        RunPhase::Paused => {
            // Resuming is the operator's answer to PAUSE; a leftover file must not re-pause us.
            archive_controls(&dir, &["PAUSE"])?;
            c.st.phase = RunPhase::Idle;
            c.st.failure = None;
            c.save()?;
            c.emit("run_resumed", None, json!({ "next_task": c.st.next_task }))?;
        }
        RunPhase::Failed | RunPhase::Stopped => {
            let retry = if let Some(pending) = c.st.resume_pending.clone() {
                pending
            } else {
                let archive = archive_failed_attempt(&dir, partial_retry.as_ref())?;
                let previous_idle = c.st.policy.worker.watchdog.as_ref().map(|w| w.idle_secs);
                let from = if phase == RunPhase::Failed {
                    "failed"
                } else {
                    "stopped"
                };
                let mut retry = json!({ "from": from, "next_task": c.st.next_task,
                    "evidence": archive, "previous_idle_secs": previous_idle, "idle_secs": idle_secs.or(previous_idle) });
                if let Some(bytes) = replacement {
                    // Publish the new argv with the retry intent. Crash recovery never rereads live config.
                    let kind = if pi { "pi" } else { "model" };
                    let name = format!("runner-{kind}-{}.json", state::now_nanos());
                    let path = dir.join(&name);
                    write_new_private(&path, &bytes)?;
                    c.st.policy.worker.argv[4] = path.to_string_lossy().into_owned();
                    retry["runner_snapshot"] = json!(name);
                    if pi {
                        retry["harness"] = json!("pi");
                    }
                    if let Some(model) = model {
                        retry["model"] = json!(model);
                    }
                }
                c.st.partial_retry = partial_retry;
                c.st.resume_pending = Some(retry.clone());
                c.save()?; // durable intent and snapshot before controls or events change
                retry
            };
            crash_point("retry_prepared");
            // Recovery may repeat audit events with the same evidence ID, never task execution.
            c.emit("run_resume_requested", None, retry.clone())?;
            archive_controls(&dir, &["PAUSE", "STOP", "STOP-NOW"])?;
            crash_point("retry_controls");
            c.emit("run_resumed", None, retry.clone())?;
            crash_point("retry_event");
            if let (Some(w), Some(idle)) = (
                &mut c.st.policy.worker.watchdog,
                retry["idle_secs"].as_u64(),
            ) {
                w.idle_secs = idle;
            }
            if let Some(ls) = c.st.loop_state.as_mut() {
                ls.context_tokens = None;
            }
            c.st.phase = RunPhase::Idle;
            c.st.failure = None;
            c.st.resume_pending = None;
            c.save()?;
        }
        RunPhase::Committing => {
            let i =
                c.st.intent
                    .clone()
                    .ok_or_else(|| Error::new("malformed", "committing without intent"))?;
            match finish_commit(&mut c) {
                Ok(()) => {}
                Err(e) => return unsynced(&c, e),
            }
            c.emit(
                "cas_recovered",
                Some(&i.task),
                json!({ "commit": i.commit }),
            )?;
        }
        _ => {}
    }
    on_ready();
    drive(&mut c)
}
