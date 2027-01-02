//! Worker prompt assembly and runner argv construction for a single session.

use super::{
    Ctx, FINDINGS_ARG, FINDINGS_FILE, HANDOFF_HEADER, LOOP_RECEIPT_HEADER, PLAN_ARG, PLAN_FILE,
    PROGRESS_ARG, PlanReview, Policy, RETRY_NOTE, Stage, Task, candidate, checks, findings_block,
    focus_block, gate_failure_block, is_runner_launch, notes, objective_block, plan_block, quality,
    render_handoff, review_block, short,
};
use crate::git::Repo;
use crate::state::Result;
use serde_json::json;
use std::path::Path;

pub(super) struct PromptInput<'a> {
    pub policy: &'a Policy,
    pub task: &'a Task,
    pub repo: &'a Repo,
    pub looped: bool,
    pub planning: bool,
    pub stage: Option<Stage>,
    pub critic: bool,
    pub report: Option<&'a Path>,
    pub review_state: Option<&'a PlanReview>,
    pub accepted: Option<&'a str>,
    pub findings: Option<&'a str>,
    pub batch: bool,
    pub at_final: bool,
    pub final_check: bool,
    pub batching_checks: bool,
    pub check_header: &'a str,
    pub pending: Option<&'a checks::Batch<'a>>,
    pub context_cutoff: Option<u64>,
}

pub(super) fn build_prompt(c: &mut Ctx, inp: &PromptInput<'_>) -> Result<String> {
    let task_prompt = format!(
        "{}{}{}{}{}{}",
        inp.task.prompt,
        objective_block(inp.policy),
        notes::parent_plan_block(c, inp.planning)?,
        plan_block(&c.st, inp.accepted),
        findings_block(&c.st, inp.findings.filter(|_| !inp.final_check)),
        review_block(&c.st, inp.planning, inp.review_state)
    );
    let task_prompt = if inp.looped && !inp.planning {
        task_prompt + &focus_block(inp.accepted, inp.batch) + &notes::rejected_block(&c.st)
    } else {
        task_prompt
    };
    let mut prompt = if inp.looped {
        // Keep the full history on disk, not in every model request.
        let done = &c.st.done;
        let receipt = if let Some(retry) = &c.st.partial_retry {
            let files = &retry.snapshot.changed;
            let names = format!("{:?}", &files[..files.len().min(8)]);
            format!(
                "Base HEAD: {}. Allowed scopes: {:?}. Retained files: {}{}",
                short(&inp.repo.head),
                inp.task.scopes,
                &names[..names.floor_char_boundary(512)],
                if files.len() > 8 || names.len() > 512 {
                    " (partial list)"
                } else {
                    ""
                }
            )
        } else {
            render_handoff(
                &done[done.len().saturating_sub(2)..],
                &inp.repo.head,
                &inp.task.scopes,
            )
        };
        format!("{task_prompt}{LOOP_RECEIPT_HEADER}{receipt}")
    } else if c.st.done.is_empty() {
        task_prompt
    } else {
        format!(
            "{}{HANDOFF_HEADER}{}",
            task_prompt,
            render_handoff(&c.st.done, &inp.repo.head, &inp.task.scopes)
        )
    };
    if let Some(role) = inp.stage {
        c.emit(
            "local_session",
            Some(inp.task.id.as_str()),
            json!({"stage":role,"critic":inp.critic}),
        )?;
        prompt = quality::prompt(c, prompt, inp.report)?;
    }
    if let Some(retry) = &c.st.partial_retry {
        prompt.push_str(RETRY_NOTE);
        if let Some(log) = &retry.gate_log {
            prompt.push_str(&gate_failure_block(&c.dir.join(log)));
        }
    }
    if let Some(tokens) = inp.context_cutoff {
        if inp.critic {
            prompt.push_str(&format!("\nFocused retry after cutoff at {tokens} tokens. Stay read-only. Use targeted excerpts, short test output and one compact probe instead of broad exploration. Aim for at most 10 tool calls. Write a fresh verdict.json as soon as you have evidence, then stop. Do not pass a check you could not verify.\n"));
        } else if inp.at_final && c.st.partial_retry.is_none() {
            prompt.push_str(&format!("\nPrevious final-check session ran out of room at {tokens} tokens. Reuse the harness notes in findings, run one compact verification script, update findings and tick the item if every check passes (or fix a real defect in the repo) before running out of room.\n"));
        } else {
            prompt.push_str(&format!("\nPrevious session ran out of room at {tokens} tokens. Continue the same item in smaller steps. Write a small working piece to disk first instead of designing it all up front. Verify retained work before ticking.\n"));
        }
    }
    if inp.batching_checks {
        prompt.push_str(&format!("\nFinal-check batch: findings.md must start with this exact line:\n{}\nUse one `- [ ] label` per requirement for THIS session's single Final check item only (do not list later Final check items from plan.md). Preserve this batch's existing labels, order and observations. Check only the first four open rows through real defaults. Start a compact probe immediately; avoid broad reads and large outputs. After EACH observation immediately save `- [x] label => input and observed value` in findings.md. If open rows remain in findings.md after the batch, leave plan.md unchanged and end the session normally. Once all rows in findings.md are `[x]` and no code changed, tick this session's Final check item `- [x]` in plan.md before ending; fixes require a fresh check.\n", inp.check_header));
        if let Some(batch) = inp.pending {
            let rows = &batch.open;
            if rows.is_empty() {
                prompt.push_str(
                    "All rows in this final-check batch are already `[x]` in findings.md. Tick this session's Final check item `- [x]` in plan.md now (do not re-run passing checks unless you found a defect to fix).\n",
                );
            } else {
                prompt.push_str(&format!(
                    "Continue without rebuilding the list. Next rows: {:?}\n",
                    &rows[..rows.len().min(4)]
                ));
            }
        }
    }
    Ok(prompt)
}

pub(super) fn build_argv(
    c: &Ctx,
    policy: &Policy,
    looped: bool,
    stage: Option<Stage>,
    critic: bool,
    report: Option<&Path>,
    prompt: String,
) -> Result<Vec<String>> {
    let mut argv = policy.worker.argv.clone();
    if let Some(ps) = &c.st.plan {
        for arg in argv.iter_mut().filter(|a| *a == PLAN_ARG) {
            *arg = report
                .unwrap_or(&ps.dir)
                .join(PLAN_FILE)
                .to_string_lossy()
                .into_owned();
        }
    }
    if let Some(ps) = c.st.plan.as_ref().filter(|_| looped) {
        for arg in argv.iter_mut().filter(|a| *a == FINDINGS_ARG) {
            *arg = report
                .unwrap_or(&ps.dir)
                .join(FINDINGS_FILE)
                .to_string_lossy()
                .into_owned();
        }
    }
    if let Some(w) = &policy.worker.watchdog {
        for arg in &mut argv {
            if arg == PROGRESS_ARG {
                *arg = w.progress_file.to_string_lossy().into_owned();
            }
        }
    }
    if let Some(window) = policy.loop_.as_ref().and_then(|l| l.context_window)
        && is_runner_launch(&argv)
    {
        argv.push("--context-window".into());
        argv.push(window.to_string());
    }
    if let Some(r) = policy.loop_.as_ref().and_then(|l| l.local_review.as_ref())
        && is_runner_launch(&argv)
    {
        argv.push("--local-only".into());
        if critic {
            argv.extend(["--critic-model".into(), r.reviewer.clone()]);
            if r.vision {
                argv.push("--critic-image".into());
            }
            if stage == Some(Stage::Compare) {
                candidate::flags(&c.st, &mut argv)?;
            }
        }
    }
    argv.push(prompt);
    Ok(argv)
}
