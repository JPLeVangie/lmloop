//! Opt-in local review lifecycle: contracts, bounded critique, audit/repair, and refinement.

use super::notes::{accepted_plan, next_item, review_block};
use super::policy::objective_block;
use super::{
    Ctx, FINDINGS_FILE, Finish, LoopConfig, LoopState, RunPhase, RunState, write_new_private,
};
use crate::git::Repo;
use crate::plan;
use crate::state::{self, Error, Result, io_err};
use crate::strict_json::deserialize_strict_json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::File;
use std::path::Path;

const CONTRACTS_FILE: &str = "CONTRACTS.md";
const VERDICT_FILE: &str = "verdict.json";
const MAX_CONTRACTS_BYTES: usize = 8192;
const MAX_VERDICT_BYTES: usize = 8192;
const MAX_NOTE_BYTES: usize = 2048;
const MAX_REPAIR_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    #[default]
    Draft,
    Critique,
    Revise,
    Build,
    Audit,
    Repair,
    Integration,
    Improve,
    Compare,
    Accepted,
}

impl Stage {
    pub(super) fn critic(self) -> bool {
        matches!(
            self,
            Stage::Critique | Stage::Audit | Stage::Integration | Stage::Compare
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Quality {
    pub(super) stage: Stage,
    #[serde(default)]
    pub(super) round: u8,
    #[serde(default)]
    contracts_version: u32,
    #[serde(default)]
    repair_attempts: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    critique: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    milestone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
}

impl Quality {
    /// Reset planning stages on operator plan-edit feedback while keeping `contracts_version`
    /// monotonic so the next Draft writes `contracts.v{N+1}.md` instead of colliding with `v1`.
    pub(super) fn reset_for_plan_edit(&mut self) {
        self.stage = Stage::Draft;
        self.critique = None;
        self.milestone = None;
        self.issue = None;
        self.repair_attempts = 0;
        self.round = 0;
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    verdict: String,
    summary: String,
    #[serde(default)]
    issues: Vec<String>,
    #[serde(default)]
    winner: Option<char>,
}

pub(super) fn stage(st: &RunState) -> Option<Stage> {
    st.loop_state.as_ref()?.quality.as_ref().map(|q| q.stage)
}

fn safe_text(s: &str) -> bool {
    !s.trim().is_empty()
        && !s.contains('\0')
        && !s
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

fn bounded_text(s: &str, max: usize) -> bool {
    s.len() <= max && safe_text(s)
}

fn clip_utf8(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max {
        trimmed.to_string()
    } else {
        trimmed[..trimmed.floor_char_boundary(max)]
            .trim_end()
            .to_string()
    }
}

pub(super) fn valid(l: &LoopConfig, ls: &LoopState) -> bool {
    let Some(r) = &l.local_review else {
        return ls.quality.is_none();
    };
    let Some(q) = &ls.quality else {
        return false;
    };
    if q.round > r.refinement_rounds || q.repair_attempts > MAX_REPAIR_ATTEMPTS {
        return false;
    }
    if q.critique
        .as_deref()
        .is_some_and(|s| !bounded_text(s, MAX_NOTE_BYTES))
        || q.milestone
            .as_deref()
            .is_some_and(|s| !bounded_text(s, MAX_NOTE_BYTES))
        || q.issue
            .as_deref()
            .is_some_and(|s| !bounded_text(s, MAX_NOTE_BYTES))
    {
        return false;
    }
    let approved = ls.review.as_ref().is_some_and(|rv| rv.approved);
    if approved {
        !matches!(q.stage, Stage::Draft | Stage::Critique | Stage::Revise)
    } else {
        matches!(
            q.stage,
            Stage::Draft | Stage::Critique | Stage::Revise | Stage::Build
        )
    }
}

fn contracts_name(version: u32) -> String {
    format!("contracts.v{version}.md")
}

fn accepted_contracts(c: &Ctx) -> Result<Option<String>> {
    let version =
        c.st.loop_state
            .as_ref()
            .and_then(|ls| ls.quality.as_ref())
            .map_or(0, |q| q.contracts_version);
    if version == 0 {
        return Ok(None);
    }
    let name = contracts_name(version);
    let bytes = plan::read_in_cap(c.dir, &name, true, MAX_CONTRACTS_BYTES)
        .ok()
        .flatten()
        .ok_or_else(|| Error::new("contracts", format!("accepted {name} is missing or unsafe")))?;
    let text = parse_contracts(&bytes)
        .map_err(|r| Error::new("contracts", format!("accepted {name} is invalid: {r}")))?;
    Ok(Some(text.to_string()))
}

fn parse_contracts(bytes: &[u8]) -> std::result::Result<&str, &'static str> {
    if bytes.len() > MAX_CONTRACTS_BYTES {
        return Err("oversize");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "not_utf8")?;
    if !bounded_text(text, MAX_CONTRACTS_BYTES) {
        return Err("invalid_text");
    }
    Ok(text.trim())
}

fn contracts_block(contracts: Option<&str>) -> String {
    match contracts {
        Some(text) => {
            format!("\n\nAccepted CONTRACTS.md (invariants and interfaces to uphold):\n{text}")
        }
        None => String::new(),
    }
}

fn work_path(c: &Ctx, file: &str) -> String {
    if let Some(ps) = &c.st.plan {
        ps.dir.join(file).display().to_string()
    } else {
        file.to_string()
    }
}

fn verdict_path_for(report_dir: &Path) -> String {
    report_dir.join(VERDICT_FILE).display().to_string()
}

pub(super) fn prompt(c: &Ctx, original: String, report_dir: Option<&Path>) -> Result<String> {
    let Some(q) = c.st.loop_state.as_ref().and_then(|ls| ls.quality.as_ref()) else {
        return Ok(original);
    };
    let _ps =
        c.st.plan
            .as_ref()
            .ok_or_else(|| Error::new("quality", "local_review requires plan state"))?;
    let contracts = accepted_contracts(c)?;
    let review = c.st.loop_state.as_ref().and_then(|ls| ls.review.as_ref());
    let scopes =
        c.st.policy
            .loop_
            .as_ref()
            .map(|l| l.scopes.join(", "))
            .unwrap_or_default();

    if !q.stage.critic() {
        let contracts_path = work_path(c, CONTRACTS_FILE);
        return match q.stage {
            Stage::Draft => Ok(format!(
                "{original}\n\nAlso write a concise, bounded {CONTRACTS_FILE} at {contracts_path} (UTF-8, max {MAX_CONTRACTS_BYTES} bytes) defining key interfaces, invariants, and edge-case contracts."
            )),
            Stage::Revise => {
                let critique = q.critique.as_deref().unwrap_or("Address critic feedback.");
                Ok(format!(
                    "{original}\n\nRevise both plan.md and {contracts_path} (max {MAX_CONTRACTS_BYTES} bytes) to address this critique:\n{critique}\n\nBefore finishing, write a fresh review.json for the revised plan in the same directory. The draft summary was removed. Verify all three files."
                ))
            }
            Stage::Build => Ok(format!(
                "{original}{}",
                contracts_block(contracts.as_deref())
            )),
            Stage::Repair | Stage::Improve => {
                let kind = if q.stage == Stage::Repair {
                    "REPAIR"
                } else {
                    "IMPROVE"
                };
                let target = q.issue.as_deref().unwrap_or("Address the reported issue.");
                let milestone = q
                    .milestone
                    .as_deref()
                    .map(|m| format!("\nMilestone under review: {m}"))
                    .unwrap_or_default();
                let findings_path = work_path(c, FINDINGS_FILE);
                Ok(format!(
                    "{kind} SESSION: Do NOT modify plan.md or tick checklist items.\nAllowed scopes: {scopes}.{}\n{}{}{milestone}\n\nRequested {kind} issue:\n{target}\n\nFix/implement the issue, add regression checks, and update findings at {findings_path}.",
                    objective_block(&c.st.policy),
                    review_block(&c.st, false, review),
                    contracts_block(contracts.as_deref()),
                ))
            }
            _ => Ok(original),
        };
    }

    let dir = report_dir.ok_or_else(|| Error::new("quality", "critic requires report_dir"))?;
    let verdict_path = verdict_path_for(dir);
    // Keep the full plan if after_work may have clipped the milestone at a UTF-8 boundary.
    let plan_text = if q.stage == Stage::Audit
        && q.milestone
            .as_ref()
            .is_some_and(|m| m.len() + char::MAX.len_utf8() <= MAX_NOTE_BYTES)
    {
        let files = c.st.done.last().map_or(&[][..], |d| &d.changed[..]);
        let paths = format!("{:?}", &files[..files.len().min(8)]);
        format!(
            "Current milestone below. Recent paths (partial): {}",
            &paths[..paths.floor_char_boundary(512)]
        )
    } else {
        accepted_plan(c)?.unwrap_or_default()
    };
    let vision_note = if q.stage == Stage::Compare
        && c.st
            .policy
            .loop_
            .as_ref()
            .and_then(|l| l.local_review.as_ref())
            .is_some_and(|r| r.vision)
    {
        "\nVision is enabled: explicitly inspect matched states/screenshots using Pi `read` before deciding."
    } else {
        ""
    };

    let task_desc = match q.stage {
        Stage::Critique => {
            "Critique the draft plan and CONTRACTS.md for completeness, testability, scope adherence, and edge cases. Return verdict `revise` with concrete issues."
                .to_string()
        }
        Stage::Audit => {
            let m = q.milestone.as_deref().unwrap_or("(unspecified milestone)");
            format!(
                "Audit milestone `{m}` read-only. Check only this milestone, not later items or integration. Inspect relevant lines and run targeted regression checks, then probe the riskiest edge. Keep output short. Return `approve` with evidence or `repair` with a concrete counterexample. Never approve unverified behavior."
            )
        }
        Stage::Integration => {
            "Perform a whole-goal integration audit against the objective, contracts, and accepted plan. Return `accept` if complete, `repair` for defects, or `improve` with up to 3 ranked weaknesses."
                .to_string()
        }
        Stage::Compare => format!(
            "Blind A/B comparison of candidate A (/work/site) vs candidate B (/work/other) against the objective and contracts.{vision_note} Return verdict `compare` with `winner`: \"A\", \"B\", or \"T\" (tie) and evidence."
        ),
        _ => String::new(),
    };

    Ok(format!(
        "INDEPENDENT CRITIC SESSION ({:?}): Do not modify repository files.\nAllowed scopes: {scopes}.{}\n{}{}\n\nAccepted plan:\n{plan_text}\n\nTask:\n{task_desc}\n\nWrite ONLY a JSON object to {verdict_path} (max {MAX_VERDICT_BYTES} bytes) with keys:\n{{\"verdict\": \"approve\"|\"revise\"|\"repair\"|\"improve\"|\"accept\"|\"compare\", \"summary\": \"...\" (concise, <= {MAX_NOTE_BYTES} bytes), \"issues\": [\"...\" (at most 8 concise strings, each <= {MAX_NOTE_BYTES} bytes)], \"winner\": \"A\"|\"B\"|\"T\" (only for compare)}}",
        q.stage,
        objective_block(&c.st.policy),
        review_block(&c.st, false, review),
        contracts_block(contracts.as_deref()),
    ))
}

pub(super) fn after_plan(c: &mut Ctx, id: &str, head: &str) -> Result<Option<Finish>> {
    match Repo::open(c.st.active_repo()) {
        Ok(r) if r.head == head => {}
        Ok(_) => return c.fail(id, "head_moved", "HEAD moved during planning"),
        Err(e) => {
            return c.fail(
                id,
                "planning_changed",
                &format!("planning changed the repository ({})", e.kind),
            );
        }
    }
    let Some(ps) = c.st.plan.clone().filter(|p| p.version > 0) else {
        return c.fail(id, "plan_missing", "planning produced no accepted plan");
    };
    let bytes = match plan::read_in_cap(&ps.dir, CONTRACTS_FILE, false, MAX_CONTRACTS_BYTES) {
        Ok(Some(b)) => b,
        Ok(None) => return c.fail(id, "contracts_missing", "CONTRACTS.md is absent"),
        Err(r) => return c.fail(id, "contracts_invalid", &format!("CONTRACTS.md: {r}")),
    };
    let text = match parse_contracts(&bytes) {
        Ok(t) => t.to_string(),
        Err(r) => return c.fail(id, "contracts_invalid", &format!("CONTRACTS.md: {r}")),
    };
    let current = accepted_contracts(c)?;
    if current.as_deref() != Some(text.as_str()) {
        let cur_ver =
            c.st.loop_state
                .as_ref()
                .and_then(|ls| ls.quality.as_ref())
                .map_or(0, |q| q.contracts_version);
        let Some(next_ver) = cur_ver.checked_add(1) else {
            return c.fail(id, "contracts_store", "contracts version overflow");
        };
        let path = c.dir.join(contracts_name(next_ver));
        write_new_private(&path, text.as_bytes())?;
        File::open(c.dir)
            .and_then(|d| d.sync_all())
            .map_err(io_err(c.dir))?;
        if let Some(q) = c.st.loop_state.as_mut().and_then(|ls| ls.quality.as_mut()) {
            q.contracts_version = next_ver;
        }
    }
    let cur_stage =
        c.st.loop_state
            .as_ref()
            .and_then(|ls| ls.quality.as_ref())
            .map(|q| q.stage);
    match cur_stage {
        Some(Stage::Draft) => {
            if let Some(q) = c.st.loop_state.as_mut().and_then(|ls| ls.quality.as_mut()) {
                q.stage = Stage::Critique;
            }
            c.st.partial_retry = None;
            c.st.failure = None;
            c.st.phase = RunPhase::Idle;
            c.save()?;
            c.emit("plan_critique_ready", Some(id), json!({ "head": head }))?;
            Ok(None)
        }
        Some(Stage::Revise) => {
            if let Some(q) = c.st.loop_state.as_mut().and_then(|ls| ls.quality.as_mut()) {
                q.stage = Stage::Build;
                q.critique = None;
            }
            super::notes::park_for_review(c, id, head)
        }
        _ => c.fail(id, "quality_stage", "unexpected stage in after_plan"),
    }
}

fn open_count(plan: &str) -> usize {
    plan.lines().filter(|l| l.starts_with("- [ ] ")).count()
}

pub(super) fn after_work(c: &mut Ctx, previous_plan: &str, changed: bool) -> Result<()> {
    let current_plan = accepted_plan(c)?.unwrap_or_default();
    let q =
        c.st.loop_state
            .as_mut()
            .and_then(|ls| ls.quality.as_mut())
            .ok_or_else(|| Error::new("quality", "missing quality state"))?;
    match q.stage {
        Stage::Build => {
            let closed = open_count(&current_plan) < open_count(previous_plan);
            if changed || closed {
                q.milestone = next_item(previous_plan).map(|s| {
                    let end = s.floor_char_boundary(MAX_NOTE_BYTES);
                    s[..end].to_string()
                });
                q.repair_attempts = 0;
                q.stage = Stage::Audit;
            }
            Ok(())
        }
        Stage::Repair => {
            q.stage = if q.milestone.is_some() {
                Stage::Audit
            } else {
                Stage::Integration
            };
            Ok(())
        }
        Stage::Improve => {
            q.stage = Stage::Compare;
            Ok(())
        }
        _ => Err(Error::new("quality", "unexpected stage in after_work")),
    }
}

fn parse_verdict(bytes: &[u8]) -> std::result::Result<Verdict, String> {
    if bytes.len() > MAX_VERDICT_BYTES {
        return Err("oversize".into());
    }
    let val = deserialize_strict_json(bytes)?;
    let mut v: Verdict = serde_json::from_value(val).map_err(|e| format!("malformed: {e}"))?;
    if !safe_text(&v.summary) {
        return Err("invalid summary".into());
    }
    if v.issues.len() > 8 || v.issues.iter().any(|i| !safe_text(i)) {
        return Err("invalid issues".into());
    }
    if let Some(w) = v.winner
        && !matches!(w, 'A' | 'B' | 'T')
    {
        return Err("invalid winner".into());
    }
    // File size is already capped at MAX_VERDICT_BYTES; clip verbose safe text rather than
    // failing a valid verdict because a local model wrote >2048 bytes of evidence.

    v.summary = clip_utf8(&v.summary, MAX_NOTE_BYTES);
    for issue in &mut v.issues {
        *issue = clip_utf8(issue, MAX_NOTE_BYTES);
    }
    Ok(v)
}

fn format_note(v: &Verdict, max_issues: usize) -> String {
    let mut out = clip_utf8(&v.summary, MAX_NOTE_BYTES);
    for issue in v.issues.iter().take(max_issues) {
        let next = format!("{out}\n- {}", issue.trim());
        if next.len() > MAX_NOTE_BYTES {
            break;
        }
        out = next;
    }
    out
}

pub(super) fn check_critic(c: &mut Ctx, id: &str, repo: &Repo) -> Result<Option<Finish>> {
    match Repo::open(c.st.active_repo()) {
        Ok(r) if r.head == repo.head && r.ref_name == repo.ref_name => Ok(None),
        Ok(_) => c.fail(
            id,
            "head_moved",
            "HEAD or branch moved during critic session",
        ),
        Err(e) => c.fail(
            id,
            "critic_changed",
            &format!("critic session changed the repository ({})", e.kind),
        ),
    }
}

pub(super) fn verdict(c: &mut Ctx, id: &str, report_dir: &Path) -> Result<Option<Finish>> {
    let bytes = match plan::read_in_cap(report_dir, VERDICT_FILE, false, MAX_VERDICT_BYTES) {
        Ok(Some(b)) => b,
        Ok(None) => return c.fail(id, "verdict_missing", "verdict.json is absent"),
        Err(r) => return c.fail(id, "verdict_invalid", &format!("verdict.json: {r}")),
    };
    let v = match parse_verdict(&bytes) {
        Ok(v) => v,
        Err(why) => return c.fail(id, "verdict_invalid", &format!("verdict.json: {why}")),
    };
    let archive_dir = c.dir.join("verdicts");
    state::ensure_private_dir(&archive_dir, false)?;
    write_new_private(&archive_dir.join(format!("{id}.json")), &bytes)?;

    let plan_done = accepted_plan(c)?.as_deref().and_then(next_item).is_none();
    let max_rounds =
        c.st.policy
            .loop_
            .as_ref()
            .and_then(|l| l.local_review.as_ref())
            .map_or(0, |r| r.refinement_rounds);

    let cur_stage = stage(&c.st).ok_or_else(|| Error::new("quality", "missing quality stage"))?;
    match cur_stage {
        Stage::Critique => match v.verdict.as_str() {
            "revise" | "approve" => {
                let note = format_note(&v, 8);
                let q = c.st.loop_state.as_mut().unwrap().quality.as_mut().unwrap();
                q.critique = Some(note);
                q.stage = Stage::Revise;
            }
            other => {
                return c.fail(
                    id,
                    "verdict_invalid",
                    &format!("unexpected critique verdict: {other}"),
                );
            }
        },
        Stage::Audit => match v.verdict.as_str() {
            "approve" | "accept" => {
                let q = c.st.loop_state.as_mut().unwrap().quality.as_mut().unwrap();
                q.milestone = None;
                q.repair_attempts = 0;
                q.issue = None;
                q.stage = if plan_done {
                    Stage::Integration
                } else {
                    Stage::Build
                };
            }
            "repair" | "reject" => {
                let q = c.st.loop_state.as_mut().unwrap().quality.as_mut().unwrap();
                if q.repair_attempts >= MAX_REPAIR_ATTEMPTS {
                    return c.fail(id, "repair_exhausted", "milestone repair limit reached");
                }
                q.repair_attempts += 1;
                q.issue = Some(format_note(&v, 3));
                q.stage = Stage::Repair;
            }
            other => {
                return c.fail(
                    id,
                    "verdict_invalid",
                    &format!("unexpected audit verdict: {other}"),
                );
            }
        },
        Stage::Integration => match v.verdict.as_str() {
            "accept" | "approve" => {
                let q = c.st.loop_state.as_mut().unwrap().quality.as_mut().unwrap();
                q.stage = Stage::Accepted;
            }
            "repair" | "reject" => {
                let q = c.st.loop_state.as_mut().unwrap().quality.as_mut().unwrap();
                if q.repair_attempts >= MAX_REPAIR_ATTEMPTS {
                    return c.fail(id, "repair_exhausted", "integration repair limit reached");
                }
                q.milestone = None;
                q.repair_attempts += 1;
                q.issue = Some(format_note(&v, 3));
                q.stage = Stage::Repair;
            }
            "improve" => {
                let q = c.st.loop_state.as_mut().unwrap().quality.as_mut().unwrap();
                if q.round >= max_rounds {
                    q.stage = Stage::Accepted;
                } else {
                    q.round += 1;
                    q.issue = Some(format_note(&v, 3));
                    q.stage = Stage::Improve;
                }
            }
            other => {
                return c.fail(
                    id,
                    "verdict_invalid",
                    &format!("unexpected integration verdict: {other}"),
                );
            }
        },
        Stage::Compare => {
            if v.verdict != "compare" {
                return c.fail(
                    id,
                    "verdict_invalid",
                    &format!("unexpected compare verdict: {}", v.verdict),
                );
            }
            let Some(winner) = v.winner else {
                return c.fail(id, "verdict_invalid", "compare verdict missing winner");
            };
            let won = super::candidate::select(c, winner)?;
            let q = c.st.loop_state.as_mut().unwrap().quality.as_mut().unwrap();
            q.stage = if won {
                Stage::Integration
            } else {
                Stage::Accepted
            };
        }
        _ => return c.fail(id, "quality_stage", "unexpected stage in verdict"),
    }

    c.st.partial_retry = None;
    c.st.failure = None;
    c.st.phase = RunPhase::Idle;
    c.save()?;
    c.emit(
        "local_verdict",
        Some(id),
        json!({ "verdict": v.verdict, "stage": stage(&c.st) }),
    )?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_parser_rejects_duplicates_and_bad_winners() {
        let dup = br#"{"verdict":"approve","summary":"ok","summary":"dup"}"#;
        assert!(parse_verdict(dup).is_err());

        let bad_win = br#"{"verdict":"compare","summary":"ok","winner":"X"}"#;
        assert!(parse_verdict(bad_win).is_err());

        let good = br#"{"verdict":"compare","summary":"A is cleaner","winner":"T"}"#;
        let parsed = parse_verdict(good).unwrap();
        assert_eq!(parsed.winner, Some('T'));
    }

    #[test]
    fn verdict_parser_clips_verbose_safe_text_and_rejects_unsafe() {
        let long_summary = format!("{}é{}", "a".repeat(MAX_NOTE_BYTES - 1), "z".repeat(200));
        let long_issue = format!("{}—{}", "b".repeat(MAX_NOTE_BYTES), "y".repeat(50));
        let payload = json!({
            "verdict": "repair",
            "summary": long_summary,
            "issues": [long_issue],
        })
        .to_string();
        assert!(payload.len() <= MAX_VERDICT_BYTES);
        let parsed = parse_verdict(payload.as_bytes()).unwrap();
        assert_eq!(parsed.summary, "a".repeat(MAX_NOTE_BYTES - 1));
        assert_eq!(parsed.issues[0], "b".repeat(MAX_NOTE_BYTES));
        let unsafe_tail = json!({"verdict":"repair", "summary":"ok",
            "issues":[format!("{}\0", "b".repeat(MAX_NOTE_BYTES))]});
        assert!(parse_verdict(unsafe_tail.to_string().as_bytes()).is_err());
        assert!(format_note(&parsed, 3).len() <= MAX_NOTE_BYTES);

        // Fail closed on empty, control chars, >8 issues, and file > MAX_VERDICT_BYTES.
        let empty = br#"{"verdict":"approve","summary":"   ","issues":[]}"#;
        assert!(parse_verdict(empty).is_err());

        let ctrl = br#"{"verdict":"approve","summary":"ok\u0007","issues":[]}"#;
        assert!(parse_verdict(ctrl).is_err());

        let too_many = json!({
            "verdict": "revise",
            "summary": "ok",
            "issues": ["1", "2", "3", "4", "5", "6", "7", "8", "9"],
        })
        .to_string();
        assert!(parse_verdict(too_many.as_bytes()).is_err());

        let too_big = json!({
            "verdict": "approve",
            "summary": "x".repeat(MAX_VERDICT_BYTES + 1),
            "issues": [],
        })
        .to_string();
        assert!(parse_verdict(too_big.as_bytes()).is_err());
    }

    #[test]
    fn stage_critic_classification() {
        assert!(Stage::Critique.critic());
        assert!(Stage::Audit.critic());
        assert!(Stage::Integration.critic());
        assert!(Stage::Compare.critic());
        assert!(!Stage::Draft.critic());
        assert!(!Stage::Revise.critic());
        assert!(!Stage::Build.critic());
        assert!(!Stage::Repair.critic());
        assert!(!Stage::Improve.critic());
        assert!(!Stage::Accepted.critic());
    }
}
