//! Refine on a sibling branch. Selection changes the engine pointer, never Git history.
use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pair {
    incumbent: WorktreeState,
    head: String,
    swap: bool,
    findings: u32,
}

fn bad() -> Error {
    Error::new(
        "candidate",
        "comparison needs two distinct, clean, pinned sibling worktrees",
    )
}

fn check(w: &WorktreeState, head: &str) -> Result<()> {
    let r = Repo::open(&w.path)?;
    if r.head != head || r.ref_name != format!("refs/heads/{}", w.branch) {
        return Err(bad());
    }
    Ok(())
}

pub(super) fn begin(c: &mut Ctx, guards: &mut Vec<lease::Lease>) -> Result<()> {
    let ls = c.st.loop_state.as_ref().ok_or_else(bad)?;
    if ls.pair.is_some() {
        return Ok(());
    }
    let incumbent = c.st.worktree.clone().ok_or_else(bad)?;
    let head = c.st.done.last().ok_or_else(bad)?.commit.clone();
    check(&incumbent, &head)?;
    let cfg = c.st.policy.worktree.as_ref().ok_or_else(bad)?;
    let id = format!(
        "{}-r{}",
        c.st.run_id,
        ls.quality.as_ref().ok_or_else(bad)?.round
    );
    let mut coin = [0u8];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut coin))
        .map_err(|_| bad())?;
    let new =
        git::create_worktree_at(&c.st.policy.repo, &cfg.root, &id, &cfg.branch_prefix, &head)?;
    guards.push(checkout(&new.path)?.ok().flatten().ok_or_else(bad)?);
    if new.base_head != head {
        return Err(bad());
    }
    let pair = Pair {
        incumbent: incumbent.clone(),
        head,
        swap: coin[0] & 1 != 0,
        findings: ls.findings_version,
    };
    c.st.worktree = Some(WorktreeState {
        path: new.path,
        branch: new.branch,
        ..incumbent
    });
    c.st.loop_state.as_mut().unwrap().pair = Some(pair);
    c.save()?;
    c.emit("refinement_started", None, json!({"branch":id}))
}

fn checked(st: &RunState) -> Result<&Pair> {
    let pair = st
        .loop_state
        .as_ref()
        .and_then(|l| l.pair.as_ref())
        .ok_or_else(bad)?;
    let trial = st.worktree.as_ref().ok_or_else(bad)?;
    let tip = st.done.last().ok_or_else(bad)?;
    if pair.incumbent.path.parent() != trial.path.parent()
        || pair.incumbent.path == trial.path
        || pair.head != tip.head
    {
        return Err(bad());
    }
    check(&pair.incumbent, &pair.head)?;
    check(trial, &tip.commit)?;
    Ok(pair)
}

pub(super) fn flags(st: &RunState, argv: &mut Vec<String>) -> Result<()> {
    let p = checked(st)?;
    argv.extend([
        "--compare-peer".into(),
        p.incumbent.path.to_str().ok_or_else(bad)?.into(),
    ]);
    if p.swap {
        argv.push("--swap-pair".into());
    }
    Ok(())
}

pub(super) fn select(c: &mut Ctx, winner: char) -> Result<bool> {
    let p = checked(&c.st)?.clone();
    let improved = winner == if p.swap { 'B' } else { 'A' };
    let trial = c.st.done.last().ok_or_else(bad)?;
    c.emit("comparison",None,json!({"trial":trial.commit,"incumbent":p.head,"winner":winner,"swap":p.swap,"improved":improved,"trial_branch":c.st.worktree.as_ref().map(|w|&w.branch)}))?;
    let ls = c.st.loop_state.as_mut().unwrap();
    ls.pair = None;
    if !improved {
        c.st.worktree = Some(p.incumbent);
        c.st.done.pop();
        c.st.next_task = c.st.done.len();
        ls.findings_version = p.findings;
    }
    Ok(improved)
}
