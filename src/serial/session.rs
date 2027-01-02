//! Explicit single-session lifecycle: prepare -> execute -> evaluate -> gate -> commit.

use super::checks::{self, Progress};
use super::prompt::{self, PromptInput};
use super::{
    Ctx, Dog, Finish, Intent, MAX_OBSERVED_SESSION_IDS, PartialRetry, PlanReview, Policy,
    REVIEW_FILE, RunPhase, Stage, Task, WORKER_STREAM_BYTES, accepted_findings, accepted_plan,
    context_handoff, crash_point, fingerprint, finish_commit, ingest_findings, ingest_plan,
    next_item, no_diff, notes, park_for_review, quality, record_handoff, retry_repo,
    session_window, short, stop_now, supervised, sync_export, unsynced, worker_verdict,
};
use crate::gate::{self, GateRecord, Outcome};
use crate::git::{Repo, Snapshot};
use crate::protocol::{self, Summary};
use crate::state::{self, Result};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

struct Prepared {
    policy: Policy,
    looped: bool,
    task: Task,
    first_session: bool,
    plan_before: u32,
    planning: bool,
    stage: Option<Stage>,
    critic: bool,
    summary_only: bool,
    report: Option<PathBuf>,
    active_repo: PathBuf,
    repo: Repo,
    accepted: Option<String>,
    findings: Option<String>,
    batch: bool,
    check_header: String,
    batching_checks: bool,
    argv: Vec<String>,
}

struct Executed {
    rec: GateRecord,
    stdout: Vec<u8>,
    tripped: Option<String>,
    boundary: Option<u64>,
    used: Vec<String>,
    progress: Progress,
    fresh_findings: bool,
}

enum Evaluated {
    Done(Option<Finish>),
    ReadyForGate {
        summary: Summary,
        progress: Progress,
        fresh_findings: bool,
    },
}

enum GateOutcome {
    Done(Option<Finish>),
    Verified(Box<(Snapshot, GateRecord)>),
}

pub(super) fn run(c: &mut Ctx) -> Result<Option<Finish>> {
    let prep = match prepare(c)? {
        Ok(p) => p,
        Err(fin) => return Ok(fin),
    };
    let exec = match execute(c, &prep)? {
        Ok(e) => e,
        Err(fin) => return Ok(fin),
    };
    let (summary, progress, fresh_findings) = match evaluate(c, &prep, exec)? {
        Evaluated::Done(fin) => return Ok(fin),
        Evaluated::ReadyForGate {
            summary,
            progress,
            fresh_findings,
        } => (summary, progress, fresh_findings),
    };
    let (snap, grec) = match gate_stage(c, &prep, progress, fresh_findings)? {
        GateOutcome::Done(fin) => return Ok(fin),
        GateOutcome::Verified(v) => *v,
    };
    commit_stage(c, &prep, summary, snap, grec, fresh_findings)
}

fn prepare(c: &mut Ctx) -> Result<std::result::Result<Prepared, Option<Finish>>> {
    let policy = c.st.policy.clone();
    let looped = policy.loop_.is_some();
    let task = match &policy.loop_ {
        Some(l) => Task {
            id: format!(
                "s{}",
                c.st.loop_state.as_ref().map_or(0, |s| s.sessions_started) + 1
            ),
            prompt: l.prompt.clone(),
            scopes: l.scopes.clone(),
        },
        None => policy.tasks[c.st.next_task].clone(),
    };
    let first_session = match &c.st.loop_state {
        Some(ls) => ls.sessions_started == 0,
        None => c.st.next_task == 0,
    };
    let plan_before = c.st.plan.as_ref().map_or(0, |p| p.version);
    let review_state: Option<PlanReview> = c.st.loop_state.as_ref().and_then(|l| l.review.clone());
    let planning = policy
        .loop_
        .as_ref()
        .is_some_and(|l| l.require_plan_approval)
        && !review_state.as_ref().is_some_and(|r| r.approved);
    let id = task.id.as_str();
    let stage = quality::stage(&c.st);
    let critic = stage.is_some_and(Stage::critic);
    // Revise saves the plan and contracts before validating review.json. On
    // retry the next stage is Build, but approval still requires a fresh summary.
    let summary_only = planning && stage == Some(Stage::Build);
    let report = if critic {
        let path =
            c.st.plan
                .as_ref()
                .unwrap()
                .dir
                .with_file_name(format!("{}.review-{id}", c.st.run_id));
        if fs::symlink_metadata(&path).is_ok() {
            return Ok(Err(c.fail(
                id,
                "report_exists",
                "review directory already exists",
            )?));
        }
        state::ensure_private_dir(&path, false)?;
        Some(path)
    } else {
        None
    };
    let active_repo = c.st.active_repo().to_path_buf();
    let opened = if let Some(retry) = &c.st.partial_retry {
        retry_repo(&c.st, c.dir, retry)
    } else {
        Repo::open(&active_repo)
    };
    let repo = match opened {
        Ok(r) => r,
        Err(e) => return Ok(Err(c.fail(id, e.kind, &e.message)?)),
    };
    if looped && c.st.expected_head().is_some_and(|h| h != repo.head) {
        return Ok(Err(c.fail(
            id,
            "head_moved",
            "HEAD is not the loop's last committed head",
        )?));
    }
    if !planning && policy.loop_.as_ref().is_some_and(|l| l.batch_related) {
        let open = match accepted_plan(c) {
            Ok(p) => p.map_or(0, |p| p.lines().filter(|l| l.starts_with("- [ ] ")).count()),
            Err(e) => return Ok(Err(c.fail(id, "plan_invalid", &e.message)?)),
        };
        let progressed_handoff = c.st.partial_retry.is_some();
        if notes::stalled(c.st.loop_state.as_mut().unwrap(), open, progressed_handoff) {
            return Ok(Err(c.fail(
                id,
                "stalled",
                &format!(
                    "{} sessions closed no checklist item; check the first open item, then resume",
                    notes::STALL_SESSIONS
                ),
            )?));
        }
    }
    if let Some(ls) = c.st.loop_state.as_mut() {
        // Budget is spent durably, with the Worker phase, before any worker can spawn.
        ls.sessions_started += 1;
        ls.start_head.get_or_insert_with(|| repo.head.clone());
    }
    c.st.phase = RunPhase::Worker;
    c.save()?;
    c.emit(
        "task_started",
        Some(id),
        json!({ "ref": repo.ref_name, "head": repo.head }),
    )?;

    let accepted = match accepted_plan(c) {
        Ok(a) => a,
        Err(e) => return Ok(Err(c.fail(id, "plan_invalid", &e.message)?)),
    };
    let findings = match accepted_findings(c) {
        Ok(a) => a,
        Err(e) => return Ok(Err(c.fail(id, "findings_invalid", &e.message)?)),
    };
    let batch = !planning && notes::batching(&c.st);
    let at_final = !planning
        && c.st.policy.loop_.as_ref().is_some_and(|l| {
            l.require_plan_approval
                && (l.batch_related
                    || accepted
                        .as_deref()
                        .and_then(next_item)
                        .is_some_and(|item| item.trim_start().starts_with("Final check")))
        })
        && accepted.as_deref().is_some_and(notes::at_final_check);
    let check_header = format!("# Check v{plan_before} {}", short(&repo.head));
    let batching_checks =
        at_final && matches!(stage, None | Some(Stage::Build)) && c.st.partial_retry.is_none();
    let pending = findings
        .as_deref()
        .and_then(|s| checks::Batch::parse(s, &check_header));
    // Let a final check form its own expectation, without injecting the
    // implementer's verdict. Keep the notes on disk and include them on retries.
    let final_check = batch && at_final && pending.is_none();
    let context_cutoff = c.st.loop_state.as_ref().and_then(|ls| ls.context_tokens);

    let prompt_text = match prompt::build_prompt(
        c,
        &PromptInput {
            policy: &policy,
            task: &task,
            repo: &repo,
            looped,
            planning,
            stage,
            critic,
            report: report.as_deref(),
            review_state: review_state.as_ref(),
            accepted: accepted.as_deref(),
            findings: findings.as_deref(),
            batch,
            at_final,
            final_check,
            batching_checks,
            check_header: &check_header,
            pending: pending.as_ref(),
            context_cutoff,
        },
    ) {
        Ok(s) => s,
        Err(e) => return Ok(Err(c.fail(id, e.kind, &e.message)?)),
    };

    if planning
        && !critic
        && let Some(ps) = &c.st.plan
    {
        // A stale summary must never be re-read as this session's: the worker rewrites it.
        match fs::remove_file(ps.dir.join(REVIEW_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Ok(Err(c.fail(
                    id,
                    "review_store",
                    &format!("review.json: {e}"),
                )?));
            }
        }
    }

    let argv = match prompt::build_argv(
        c,
        &policy,
        looped,
        stage,
        critic,
        report.as_deref(),
        prompt_text,
    ) {
        Ok(a) => a,
        Err(e) => return Ok(Err(c.fail(id, e.kind, &e.message)?)),
    };

    Ok(Ok(Prepared {
        policy,
        looped,
        task,
        first_session,
        plan_before,
        planning,
        stage,
        critic,
        summary_only,
        report,
        active_repo,
        repo,
        accepted,
        findings,
        batch,
        check_header,
        batching_checks,
        argv,
    }))
}

fn execute(c: &mut Ctx, prep: &Prepared) -> Result<std::result::Result<Executed, Option<Finish>>> {
    let id = prep.task.id.as_str();
    let mut dog = match &prep.policy.worker.watchdog {
        Some(cfg) => match Dog::start(
            c.dir,
            &prep.active_repo,
            &prep.task,
            cfg,
            c.fresh_run && prep.first_session,
        ) {
            Ok(d) => Some(d),
            Err(e) => return Ok(Err(c.fail(id, "watchdog_unavailable", &e.message)?)),
        },
        None => None,
    };
    let context_window = session_window(&c.st);
    let watched = dog.is_some() || prep.looped;
    // The monitor receives disjoint chunks of bounded stdout, including a final drain.
    let mut line = Vec::new();
    let mut boundary = None;
    let looped = prep.looped;
    let mut watch = |out: &[u8]| {
        if let Some(why) = dog.as_mut().and_then(|d| d.observe(out)) {
            return Some(why);
        }
        if looped && boundary.is_none() {
            for part in out.split_inclusive(|b| *b == b'\n') {
                line.extend_from_slice(part);
                if part.last() == Some(&b'\n') {
                    boundary = protocol::context_boundary(&line, context_window);
                    line.clear();
                    if boundary.is_some() {
                        return Some("context boundary".into());
                    }
                }
            }
        }
        None
    };
    let (rec, stdout) = supervised(
        c.dir,
        &prep.argv,
        &prep.active_repo,
        prep.policy.worker.timeout_secs.map(Duration::from_secs),
        WORKER_STREAM_BYTES,
        watched.then_some(&mut watch),
    )?;
    let tripped = dog.map(Dog::finish).transpose()?.flatten();
    // Snapshot before recording this stream: a clean worker must not reject its own fresh ID.
    let used: Vec<String> = match &c.st.loop_state {
        Some(ls) => ls.seen_session_ids.clone(),
        None => c.st.done.iter().map(|d| d.session_id.clone()).collect(),
    };
    if let Some(ls) = c.st.loop_state.as_mut() {
        match protocol::observed_session_ids(&stdout, MAX_OBSERVED_SESSION_IDS) {
            Ok(observed) => {
                for session_id in observed {
                    if !ls.seen_session_ids.contains(&session_id) {
                        if ls.seen_session_ids.len() == MAX_OBSERVED_SESSION_IDS {
                            ls.session_id_overflow = true;
                            break;
                        }
                        ls.seen_session_ids.push(session_id);
                    }
                }
            }
            Err(_) => ls.session_id_overflow = true,
        }
        c.save()?;
        if c.st
            .loop_state
            .as_ref()
            .is_some_and(|ls| ls.session_id_overflow)
        {
            return Ok(Err(c.fail(
                id,
                "worker_rejected",
                "worker named too many sessionIDs",
            )?));
        }
    }
    // A failed attempt can leave a tick in the worker's file. Keep the accepted
    // checklist on the same item until the candidate passes or a clean checkpoint settles.
    if !prep.looped
        && let Some(f) = ingest_plan(c, id, false, false)?
    {
        return Ok(Err(Some(f)));
    }
    let previous = c.st.loop_state.as_ref().map(|ls| ls.findings_version);
    let pending = prep
        .findings
        .as_deref()
        .and_then(|s| checks::Batch::parse(s, &prep.check_header));
    let mut progress = if prep.batching_checks {
        checks::progress(pending.as_ref(), None, &prep.check_header)
    } else {
        Progress::Normal
    };
    if !prep.critic
        && !prep.summary_only
        && let Some(f) = ingest_findings(c, id, |text| {
            if prep.batching_checks {
                progress = checks::progress(pending.as_ref(), Some(text), &prep.check_header);
            }
            progress != Progress::Invalid
        })?
    {
        return Ok(Err(Some(f)));
    }
    let fresh_findings = previous != c.st.loop_state.as_ref().map(|ls| ls.findings_version)
        || (prep.batching_checks && pending.as_ref().is_some_and(checks::Batch::is_finished));
    Ok(Ok(Executed {
        rec,
        stdout,
        tripped,
        boundary,
        used,
        progress,
        fresh_findings,
    }))
}

fn evaluate(c: &mut Ctx, prep: &Prepared, exec: Executed) -> Result<Evaluated> {
    let id = prep.task.id.as_str();
    if exec.rec.outcome == Outcome::Cancelled {
        return Ok(Evaluated::Done(stop_now(c, id, "the worker")?));
    }
    if let Some(why) = exec.tripped {
        return Ok(Evaluated::Done(c.fail(id, "worker_watchdog", &why)?));
    }
    if prep.critic
        && let Some(f) = quality::check_critic(c, id, &prep.repo)?
    {
        return Ok(Evaluated::Done(Some(f)));
    }
    if let Some(tokens) = exec.boundary.or_else(|| {
        prep.looped
            .then(|| protocol::reply_cut_off(&exec.stdout))
            .flatten()
    }) && !exec.rec.output_incomplete
        && !exec.rec.log_truncated
        && (exec.rec.outcome == Outcome::Passed
            || (exec.rec.outcome == Outcome::TimedOut
                && exec.rec.detail.as_deref() == Some("watchdog: context boundary")))
    {
        let ids = protocol::observed_session_ids(&exec.stdout, 1);
        if !matches!(&ids, Ok(ids) if ids.len() == 1 && !exec.used.contains(&ids[0])) {
            return Ok(Evaluated::Done(c.fail(
                id,
                "worker_rejected",
                "context handoff requires one fresh session ID",
            )?));
        }
        if prep.critic {
            // Discard any incomplete report. A fresh session gets its own report directory.
            if !c.st.loop_exhausted() && c.st.loop_state.as_ref().unwrap().context_tokens.is_some()
            {
                return Ok(Evaluated::Done(c.fail(
                    id,
                    "critic_context_limit",
                    "focused review also hit the context limit; narrow the review before resuming",
                )?));
            }
            return Ok(Evaluated::Done(record_handoff(c, id, tokens, &exec.rec)?));
        }
        if exec.progress.advanced() {
            c.st.loop_state.as_mut().unwrap().context_tokens = None;
        }
        return Ok(Evaluated::Done(context_handoff(
            c,
            &prep.repo,
            &prep.task,
            prep.planning,
            tokens,
            &exec.rec,
        )?));
    }
    let summary = match worker_verdict(&exec.rec, &exec.stdout, &exec.used) {
        Ok(s) => s,
        Err(why) => return Ok(Evaluated::Done(c.fail(id, "worker_rejected", &why)?)),
    };
    if let Some(ls) = c.st.loop_state.as_mut() {
        ls.context_tokens = None;
    }
    debug_assert!(
        c.st.loop_state
            .as_ref()
            .is_none_or(|ls| ls.seen_session_ids.contains(&summary.session_id))
    );
    c.emit("worker_finished", Some(id), json!({
        "session_id": summary.session_id, "events": summary.events, "tools": summary.tools, "log": exec.rec.log,
    }))?;

    if let Some(dir) = &prep.report {
        return Ok(Evaluated::Done(quality::verdict(c, id, dir)?));
    }
    if prep.summary_only {
        return Ok(Evaluated::Done(park_for_review(c, id, &prep.repo.head)?));
    }
    if prep.planning {
        if let Some(f) = ingest_plan(c, id, false, false)? {
            return Ok(Evaluated::Done(Some(f)));
        }
        if prep.stage.is_some() {
            return Ok(Evaluated::Done(quality::after_plan(
                c,
                id,
                &prep.repo.head,
            )?));
        }
        return Ok(Evaluated::Done(park_for_review(c, id, &prep.repo.head)?));
    }
    Ok(Evaluated::ReadyForGate {
        summary,
        progress: exec.progress,
        fresh_findings: exec.fresh_findings,
    })
}

fn gate_stage(
    c: &mut Ctx,
    prep: &Prepared,
    progress: Progress,
    fresh_findings: bool,
) -> Result<GateOutcome> {
    let id = prep.task.id.as_str();
    let must_change = matches!(prep.stage, Some(Stage::Repair | Stage::Improve));
    let scopes: Vec<&str> = prep.task.scopes.iter().map(String::as_str).collect();
    let scratch = c.dir.join("scratch");
    state::ensure_private_dir(&scratch, false)?;
    let snap = match prep.repo.capture(&scopes, &scratch) {
        Ok(s) => s,
        Err(e) if prep.looped && !must_change && e.kind == "no_changes" => match progress {
            Progress::Invalid => {
                return Ok(GateOutcome::Done(c.fail(
                    id,
                    "no_progress",
                    "invalid final-check rows; previous checkpoint retained",
                )?));
            }
            Progress::Pending => {
                return Ok(GateOutcome::Done(c.fail(
                    id,
                    "no_progress",
                    "final check needs new observations",
                )?));
            }
            Progress::Normal | Progress::Finished => {
                return Ok(GateOutcome::Done(no_diff(
                    c,
                    &prep.active_repo,
                    &prep.repo.head,
                    id,
                    prep.plan_before,
                    fresh_findings,
                    progress == Progress::Finished,
                )?));
            }
            Progress::Advanced => {
                let checked = Repo::open(&prep.active_repo)?;
                if checked.head != prep.repo.head || checked.ref_name != prep.repo.ref_name {
                    return Ok(GateOutcome::Done(c.fail(
                        id,
                        "head_moved",
                        "repository moved during final check",
                    )?));
                }
                c.st.phase = RunPhase::Idle;
                c.save()?;
                c.emit(
                    "check_checkpoint",
                    Some(id),
                    json!({"plan_version":prep.plan_before}),
                )?;
                return Ok(GateOutcome::Done(None));
            }
        },
        Err(e) => return Ok(GateOutcome::Done(c.fail(id, e.kind, &e.message)?)),
    };
    c.st.phase = RunPhase::Gate;
    c.save()?;
    c.emit(
        "snapshot_captured",
        Some(id),
        json!({ "tree": snap.tree, "changed": snap.changed }),
    )?;

    let before = fingerprint(&snap.export)?;
    let (grec, _) = supervised(
        c.dir,
        &prep.policy.gate.argv,
        &snap.export,
        prep.policy.gate.timeout_secs.map(Duration::from_secs),
        gate::MAX_STREAM_BYTES,
        None,
    )?;
    c.emit(
        "gate_finished",
        Some(id),
        json!({ "outcome": grec.outcome, "exit_code": grec.exit_code, "log": grec.log }),
    )?;
    if grec.outcome == Outcome::Cancelled {
        return Ok(GateOutcome::Done(stop_now(c, id, "the gate")?));
    }
    if grec.outcome != Outcome::Passed {
        let reason = format!("gate_{:?}", grec.outcome).to_lowercase();
        // One automatic retry per item: keep the edits, show the next session why it failed.
        let first_try =
            c.st.partial_retry
                .as_ref()
                .is_none_or(|r| r.gate_log.is_none());
        if prep.looped && first_try && !c.st.loop_exhausted() {
            sync_export(&snap.export)?;
            c.st.partial_retry = Some(PartialRetry {
                task: id.into(),
                snapshot: snap,
                gate_log: grec.log.clone(),
            });
            c.st.phase = RunPhase::Idle;
            c.save()?;
            c.emit(
                "task_retry",
                Some(id),
                json!({ "reason": reason, "log": grec.log }),
            )?;
            return Ok(GateOutcome::Done(None));
        }
        return Ok(GateOutcome::Done(c.fail(
            id,
            &reason,
            "gate did not pass; nothing committed",
        )?));
    }
    if grec.output_incomplete {
        return Ok(GateOutcome::Done(c.fail(
            id,
            "gate_output_incomplete",
            "a pipe outlived the gate",
        )?));
    }
    if fingerprint(&snap.export).ok().as_ref() != Some(&before) {
        return Ok(GateOutcome::Done(c.fail(
            id,
            "export_modified",
            "the gate changed the exported tree",
        )?));
    }
    if let Err(e) = prep.repo.verify_snapshot_export(&snap) {
        return Ok(GateOutcome::Done(c.fail(
            id,
            "export_modified",
            &e.message,
        )?));
    }
    match prep.repo.capture(&scopes, &scratch) {
        Ok(again) if again.tree == snap.tree && again.head == snap.head => {}
        Ok(_) => {
            return Ok(GateOutcome::Done(c.fail(
                id,
                "candidate_changed",
                "the candidate changed while the gate ran",
            )?));
        }
        Err(e) => {
            return Ok(GateOutcome::Done(c.fail(
                id,
                "candidate_changed",
                &e.message,
            )?));
        }
    }
    if c.ctl("STOP-NOW") {
        return Ok(GateOutcome::Done(stop_now(
            c,
            id,
            "verification, before the commit",
        )?));
    }
    Ok(GateOutcome::Verified(Box::new((snap, grec))))
}

fn commit_stage(
    c: &mut Ctx,
    prep: &Prepared,
    summary: Summary,
    snap: Snapshot,
    grec: GateRecord,
    fresh_findings: bool,
) -> Result<Option<Finish>> {
    let id = prep.task.id.as_str();
    let must_change = matches!(prep.stage, Some(Stage::Repair | Stage::Improve));
    let label = "lmloop";
    let oid = match prep.repo.commit_tree(&snap, &format!("{label}: {id}\n")) {
        Ok(o) => o,
        Err(e) => return c.fail(id, e.kind, &e.message),
    };
    if prep.looped
        && !must_change
        && let Some(f) = ingest_plan(c, id, fresh_findings, prep.batch)?
    {
        return Ok(Some(f));
    }
    if prep.stage.is_some()
        && let Err(e) = quality::after_work(c, prep.accepted.as_deref().unwrap_or_default(), true)
    {
        return c.fail(id, e.kind, &e.message);
    }
    c.st.intent = Some(Intent {
        task: id.into(),
        ref_name: snap.ref_name.clone(),
        head: snap.head.clone(),
        tree: snap.tree.clone(),
        commit: oid.clone(),
        session_id: summary.session_id,
        gate_log: grec.log.clone().unwrap_or_default(),
        changed: snap.changed.clone(),
    });
    c.st.phase = RunPhase::Committing;
    c.save()?; // durable before the ref moves
    c.emit(
        "commit_intent",
        Some(id),
        json!({ "commit": oid, "tree": snap.tree, "parent": snap.head }),
    )?;
    crash_point("before_cas");
    // On error the state stays `committing`; resume decides from the ref.
    prep.repo.advance_ref(&snap, &oid)?;
    crash_point("after_cas");
    match finish_commit(c) {
        Ok(()) => Ok(None),
        Err(e) => unsynced(c, e).map(Some),
    }
}
