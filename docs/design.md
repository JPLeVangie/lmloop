# Why lmloop is shaped like this

## Rust harness contract (TARGET, not implemented)

This section is the canonical contract for the Rust harness. It describes the
**target**. Nothing here is approved as shipped behaviour, and the Rust code does
not yet match it; the "Current vs missing" table says where. Sections after it
are the original Python rationale and are **historical** unless restated here.

**Premise.** One objective goes to one local worker. Work runs in bounded fresh
sessions. The worker writes a durable plan and findings. Git is the witness.
Work is never lost. Fixed task manifests (`pilot-run`, `run --manifest`,
`fixture-run`) are a legacy executor mode, not the product.

### Target flow

1. Objective plus trusted project policy (scopes, tools, model, gate, session
   budget).
2. The operator reviews that exact policy, then the run starts in an isolated
   worktree.
3. The worker tackles one behaviour. It predicts the result from the objective,
   checks it through the real entry point and records what happened in the
   findings. The final checks, one per area, should cover every requirement in the goal and its specs.
4. The gate checks the exact candidate tree. A failed attempt leaves the
   accepted checklist in place. If budget allows, a fresh session gets one
   retry with the retained edits and gate output. Only a passing tree is
   committed. A clean checklist-only checkpoint needs no new commit.
5. A fresh session gets the objective, accepted checklist, findings and recent
   commits. Back to 3.
6. The run ends at candidate complete, budget exhausted, stop or failure.
7. Completion reports the result, checks and unresolved work. No final approval
   is required.

Before implementation, the same worker proposes a short plan for one operator
review. Show 3–5 core decisions, the recommended approach and exclusions; keep
its detailed checklist under Details. The operator can approve or give plain
language edits. Approval starts bounded autonomous execution without step-by-step
approval. Interrupt only for a consequential decision outside the agreement;
plan text and operator feedback never widen trusted policy.

### States

| State | Meaning | Next |
|---|---|---|
| `reviewed` | Policy accepted, nothing started | `running` |
| `running` | Worker, gate or commit in progress (`Worker`, `Gate`, `Committing` today) | `idle`, `failed`, `stopped` |
| `idle` | Between sessions; checkpoint is the last commit | `running`, `paused`, `stopped`, `complete` |
| `paused` | Parked at a session boundary by PAUSE | `running` on resume |
| `awaiting_plan_approval` | Short plan review; no implementation commit yet | Approve or Edit, then same-ID resume |
| `stopped` | STOP, STOP-NOW or budget exhausted; reason recorded | `running` on resume |
| `failed` | Worker or gate failed; work kept in the worktree | `running` on resume |
| `complete` | Candidate complete (see Completion) | none |

Review-enabled objective runs park at `awaiting_plan_approval` before any
implementation commit. Approve or Edit applies only to the displayed review
revision. Approve permits execution; Edit supplies feedback for another planning
session. Both are durable before the browser requests a same-ID resume. A failed
resume leaves the decision recorded and can be resumed manually. No final
approval is offered for objective loops. Legacy executor decisions are unchanged.

### Rules

- **Authority.** The worker can propose the next step or propose completion. It
  cannot widen scopes, tools, model, gate or budget. Those come only from the
  reviewed policy.
- **Plan.** One small, versioned plan file that the worker may write, kept out
  of commit scopes and apart from trusted run state. The engine validates it
  at a clean checkpoint or after the gate passes. Reviewed plans start unchecked.
  A session may tick only the first open line. To split it, insert smaller steps
  immediately before it, retaining the original outcome. Reject malformed updates,
  deleted or rewritten open items and extra ticks. Finished lines are the
  worker's notes and may be reworded or merged. Preserve the prior checklist and
  any gate-passed edits. The engine never parses the worker's final message.
- **Handoff.** Bounded worker-written findings, plus a receipt the engine builds
  from the commits it made. If the findings are missing or too large, the last
  good handoff is kept. The receipt only lists commits the engine recorded.
- **Completion.** A task count, including running out of manifest tasks, never
  means the objective is complete. A planning session commits nothing; before
  approval it cannot complete the run. Candidate complete means the worker
  marked every plan item done and the clean tree matches the last gated commit.
  The final tick in a reviewed run needs updated findings from that session.
  This is the model's account of the check, not proof the objective was met.
  Completion keeps the branch and worktree. It is checked before budget exhaustion,
  including recovery of a landed final-session commit. Otherwise a spent budget
  is `stopped`. Approval never merges or pushes.
- **Failure and stop.** Failed and stopped runs keep every byte of uncommitted
  work. A failing gate commits nothing. A loop retries once if budget remains,
  then stops as `failed` if the retry fails. Resume reuses the same run ID from a safe, exclusively
  owned checkpoint, and the fresh session starts from the retained edits. Work
  is never reset or deleted to make resume easier. Stopped and failed runs
  share one resume path (`lm-1x4.8.5`). An owner lost mid-session is
  refused until reconciled. An uncertain browser POST is never retried
  automatically.
- **Trust.** The runner owns every process it starts and confirms the worker's
  bridge is ready before the worker runs. Each run gets its own progress file,
  which is retained and used only as a liveness signal. No credentials enter the
  sandbox. The app does not defend against other processes running as the same
  host user; a separately protected runtime checkout, `.git`, config and tooling
  are an infrastructure precondition. The gate is trusted policy that tests the
  exact candidate tree.
- **Status.** One engine reports the objective, actual state, committed
  evidence, why a run is blocked and which controls are available. The CLI,
  the terminal console and the browser use the same rules.

### Acceptance scenarios

Each needs a fixture test with no live model.

1. The objective is stored in `run.json`, shown by the status API, and appears
   once in every worker prompt.
2. Objective run: a planning session commits nothing and bumps the plan version;
   two later sessions each commit a tree whose hash matches the tree the gate
   passed. Each session is a new process whose prompt holds the objective, the
   accepted plan and the handoff.
3. A failing gate commits nothing. A retry or resume continues the same item
   with the edits in place, even if the worker ticked it before the failure.
4. STOP-NOW after tracked and untracked edits, then resume: every edited byte is
   still present and earlier commits are unchanged.
5. A plan that is oversize, malformed or claims extra scope is rejected, the
   previous plan is kept and the policy is unchanged.
6. Oversize or missing findings keep the last good handoff.
7. Budget exhaustion ends `stopped` with reason `budget`, not `complete`.
8. Every plan item done plus a passing clean tree gives `complete`; an unchecked
   item or a dirty tree does not.
9. A review-enabled planning session parks without a commit. Approve or Edit
   requires the current review revision; stale and duplicate decisions cannot
   start workers. Edit feedback reaches a fresh same-ID planning session and
   spends budget. The browser shows 3–5 decisions, approach and exclusions, with
   the checklist collapsed. Approval resumes autonomous work; completion needs
   no final approval.
10. Two launches get different progress files.
11. After owner SIGKILL, no process the runner started survives, including a
    `setsid` grandchild.
12. The worker does not start until the bridge reports ready.
13. The worker's environment contains no credential variables.
14. Restarting the web server leaves the worker process alive, and the
    restarted server reports the same run state.
15. Starting a run needs review plus acknowledgement; CSRF, revision and
    uncertain-write locks each refuse a bad request.
16. A run whose owner was lost mid-session refuses resume until reconciled.

### Current vs missing (checked against code on December 5, 2026)

| Area | Exists | Missing |
|---|---|---|
| Objective | `policy.objective` stores the trimmed objective separately from prompts; CLI, console and browser share validation (80 KiB, no controls except newline and tab). Every worker prompt, including resumed sessions, gets one objective block. Legacy state without it still loads. CLI stdin rejects raw input over 320 KiB before UTF-8 decoding. An opt-in `loop` block replaces `tasks` with trusted `max_sessions` (1–32 consecutive sessions without a commit, with a separate cap of 1,024 total sessions), `prompt` and `scopes`; it requires an objective and a plan. Browser templates and `run --manifest` use this policy. | `run` without a manifest still exits 69. No reusable live project is enabled. |
| Plan | `policy.plan.dir` allocates a private per-run worker directory outside repo, worktree and state roots. `{plan_file}` supplies `plan.md`. After each settled session the engine validates a UTF-8 checklist of at most 8 KiB, stores changed text as `plan.vN.md`, and injects that accepted version into later prompts. Invalid or absent updates emit `plan_rejected` and keep the last good version. A successful loop session with a changed plan and no diff records `planning_checkpoint`, spends budget and commits nothing; no diff without a plan change fails with `no_progress`. Labels carry no policy authority. | Sandbox path mapping and writable binds belong to runner integration; these slices grant no filesystem containment. |
| Handoff | `{findings_file}` supplies `findings.md` beside the worker plan. Nonempty UTF-8 text up to 8 KiB, with no controls except newline and tab, is saved as immutable `findings.vN.md`. Missing, unsafe or invalid updates emit `findings_rejected` and keep the accepted version. Prompts label findings as untrusted notes and include a separate engine receipt of recorded commits, current HEAD and scopes. The receipt is bounded to 4 KiB; the loop prompt is bounded to 39 KiB plus the objective, below Linux's 128 KiB for one argument. | Findings and plan path mapping into the real worker sandbox. |
| Completion | Opt-in `loop.require_plan_approval` (default on for browser objective templates, off for legacy fixtures) runs one planning-only session that writes `plan.md` plus `review.json` (3–5 decisions <=160 B, approach and exclusions <=240 B, 2 KiB cap) and parks at `awaiting_plan_approval` with no commit. `POST /api/runs/:id/plan-decision` (and CLI `plan-decision`) records Approve or Edit for the current revision under the run lease without spawning; explicit `resume` continues. Edit sends plain-language feedback (<=2,000 B) into a fresh same-ID planning session that spends budget and bumps the review revision. Approval retains the approved bit and runs autonomously. Completion triggers automatically only when every accepted checklist item is checked, the repo is clean, and HEAD matches the last gate-passed commit tree — checked before budget exhaustion and after final-session CAS recovery. Exhausted budget with unchecked work ends `Stopped(budget)`. Upfront-review loops have no post-completion approval gate. | Live model runs and runner sandbox path mapping remain separate (`lm-1x4.8.2`, `lm-1x4.8`). |
| Failed run | Gate failure commits nothing. Failed and stopped loop runs validate, snapshot and retain partial work for a fresh same-ID session when budget remains. The loop records its start HEAD before spawning, including in shared-repo mode. Owner loss mid-worker or mid-gate refuses resume; exhausted runs refuse without changing state. | Automatic reconciliation remains unsupported. Failed single-task legacy pilots still refuse resume. |
| Stopped run | Edits stay until resume. | Done (`lm-1x4.8.5`): stopped resume uses the failed-run path. It refuses out-of-scope, staged or moved-HEAD state, archives a validated snapshot, and lets the fresh session continue on the retained edits. A legacy shared-repo run stopped before its first commit has no recorded checkpoint, so it resumes from the current HEAD and cannot detect a moved HEAD; if that retry then fails, the failed run is refused. Loop runs record their start HEAD before the first worker. `stop_now_in_worktree_keeps_partial_work_refuses_unsafe_state_and_continues` covers it (4). `Repo::discard_uncommitted` is deleted. |
| Teardown | `run_monitored` arms parent death before exec. The reusable Python launcher wraps bridge and bubblewrap children with expected-parent checks; bubblewrap's PID namespace contains `setsid` descendants. An explicit readiness pipe gates worker startup, bridge loss stops it, and the worker receives a cleared environment with a non-secret provider placeholder. Eighteen offline runner tests pass, including owner SIGKILL, STOP-NOW, bridge loss, separate progress files, plan approval and retained-edit resume. | Local source checkpoint only. Protected runtime identity/checkout/config/OS trust anchor belongs to infra; real installed OpenCode startup and live model behavior remain unverified. No deployment or registry changes. |
| Tests | `cargo test --locked --offline` 190, `node --test web/app.csrf.test.js` 48 and the edge suite (then Python, now `cargo test --test edge_gateway`) pass; fmt and Clippy with `-D warnings` are clean. Eighteen objective-loop fixtures plus web and edge tests cover planning, upfront review, stale/duplicate refusal, edit feedback, dirty planning, exact-tree commits, budget, findings rejection, retries, STOP-NOW, lost ownership, final-budget no-diff and CAS-recovery completion, CLI launch, browser template preparation and operator fields. Real headless Chromium verified 44 compact plan-review UI checks against mocked API fixtures. | Real bubblewrap runner integration passes offline fixtures; installed OpenCode and live objective launches remain unverified. |

### Implementation order

Each slice is one bead with its own fixture tests. Do them in order.

1. `lm-1x4.8.5`: stopped resume keeps partial work (scenario 4).
2. `lm-1x4.8.6`: objective as a stored run input (1).
3. `lm-1x4.8.7`: worker plan file with validation and versions (5).
4. `lm-1x4.8.8`: objective loop with fresh sessions, planning checkpoint,
   handoff findings and budget stop (2, 3, 6, 7). Manifest mode stays as a
   legacy executor.
5. `lm-1x4.8.9`: concise upfront plan review, edit feedback and autonomous completion (8, 9).
6. `lm-1x4.8.2` and `lm-1x4.8`: runner tree teardown, readiness, clean
   environment, committed launcher (10–13). Can run alongside 2–5.

Scenarios 14–16 already pass in today's suite and must keep passing.

### Plan storage limits

Accepted versions and `run.json` are trusted engine state. File checks reject
missing, unsafe or malformed accepted versions; they do not authenticate valid
content rewritten by another process with the same host UID. A digest stored
beside that state would not protect against that process rewriting both. The
protected runtime ownership required above remains an infrastructure prerequisite.
Unicode format characters are allowed in checklist labels; only control
characters other than newline and tab are refused.

Version files are create-new and never overwritten or automatically adopted.
A crash or write failure before the state save can leave an orphan `plan.vN.md`.
A later attempt to publish that version fails with `plan_store`; retries do not
repair it. There is no supported automatic recovery in this slice. Preserve the
run state, journal, plan files and worktree for operator reconciliation; do not
remove the orphan or edit the version counter merely to make resume proceed.

### Confirmed and proposed decisions

- **Plan format (confirmed for slice 3).** A Markdown checklist (`- [ ]` / `- [x]`),
  UTF-8, at most 8 KiB, at a runner-provided path outside commit scopes. Paths,
  scopes or commands in labels have no authority. Dependencies are not supported.
  The detailed format stays unchanged by the concise review.
- **Planning session (confirmed for slice 4).** A successful session with no
  diff and a changed, accepted plan records a checkpoint event and spends one
  session of budget, without a commit. No diff and no accepted plan change
  fails with `no_progress`. Failed and cancelled sessions also spend budget;
  resume never refunds it. Exhaustion stops the run with reason `budget`.
  Slice 4 (`lm-1x4.8.8`) implements these rules; fixture tests and independent
  QC passed. Live runner integration remains separate.
- **Upfront review (confirmed for slice 5).** Browser objective templates require
  one plan review. CLI manifests opt in with `loop.require_plan_approval`; old
  manifests keep their behavior. The planning worker writes `review.json` beside
  `plan.md`: 3–5 decisions (160 bytes each), approach and exclusions (240 bytes
  each), at most 2 KiB total. The engine validates and retains the summary with
  its accepted checklist version. It is display-only text, not policy. Each
  review has a monotonically increasing revision; Approve or Edit must name it.
  Edit feedback is nonempty and capped at 2,000 bytes. Replanning uses the same
  run ID and spends another session. Dirty planning attempts fail without
  committing or deleting the edits. After approval, routine checklist updates
  do not request another review.
- **Completion (confirmed for slice 5).** Every item checked at a clean HEAD
  matching an engine-recorded, gate-passed commit means `complete`, even on the
  final session. No recorded gate-passed commit means no completion. Report the
  result and checks; no final approval or judge model. Completion does not prove
  that the objective was met.

Out of scope: extra planner, reviewer or judge models (`lm-1x4.6` stays
deferred), plugin frameworks, DAGs, parallel workers, auto-merge, push, deploy
and legacy-state migration. `lm-1x4.4` is a historical scratch pilot and is not
part of this contract.

# Historical Python rationale

Every decision below was forced by one fact: **an iteration costs an hour, not
ninety seconds.** Loops built for fast cloud agents can afford to throw away a
bad iteration and try again. At an hour, that trade inverts, and almost
everything else follows.

## The four invariants

### 1. Nothing is ever discarded *(historical; Rust has kept this since `lm-1x4.8.5` and has no reset or clean)*

There is no `git reset --hard` and no `git clean` anywhere in this codebase.
Grep `src/git.rs` for "reset" and you should find only comments saying so.
No worktree is ever removed automatically, including one that produced nothing —
a run that failed still has to be diagnosable, and deleting its worktree takes
the only record of *why* with it.

*Historical rationale; the Rust contract above supersedes the commit policy: a
failing gate commits nothing and the work is retained.* Every iteration that
leaves a diff is committed, labelled with what actually happened. Unwanted work
is one `git revert` away at a time of your choosing rather than the loop's.

The origin: a predecessor discarded 87 minutes of correct, coherent edits
because the agent's final message was not parseable JSON. The code was fine. The
envelope was not.

### 2. Git is the only witness

Not iteration counts, not the agent's own summary, not tool-call counts.

* A cloud routing combo once reported twelve successful iterations across 479
  tool calls and **zero writes**, naming files it had never created.
* The write-tool counter under-counts by design: an agent that appends with a
  bash heredoc changes the tree without touching an edit tool. Observed live.

`git diff` against the run's base commit is the only honest progress signal, and
it is what the stop conditions read.

### 3. The handoff is a file, not a parsed message

(Python mechanism; the Rust target adds a separate engine Git receipt.) The agent writes `handoff.md` with its own write tool. There is no envelope to
fail to parse. Never reintroduce a parse-the-final-message contract.

If the file is missing the loop synthesises one and marks the iteration
degraded — never discarded. If the iteration *overflowed its context*, the loop
harvests the summary pi wrote on the way out and carries that instead: an agent
that ran out of room did write a handoff, just into the event stream rather than
to disk. And a barren iteration never overwrites a good handoff with its own
silence.

### 4. The status line must fit the terminal

This is correctness, not tidiness. An overlong line wraps; after wrapping, `\r`
returns only to the start of the last visual line, the clear leaves the remnant,
and every refresh scrolls a new line. A 61-column terminal turned one model load
into ~30 lines of spam. `display.compose()` drops segments by priority to
prevent it, and every width calculation measures around colour escapes.

## The two files that carry a run

Long-horizon work needs somewhere to keep what it knows. A fresh session every
iteration keeps context bounded, but it also means the agent wakes up knowing
nothing.

| File | Holds | Written by |
|---|---|---|
| `plan.md` | what is *left* — the objective decomposed into steps | the agent, maintained across iterations |
| `handoff.md` | what *happened* — findings, decisions, where to start | the agent, or synthesised |

Both are files for the same reason: nothing here parses a model's prose, and a
file survives a context overflow that a chain of reasoning does not.

`plan.md` is the newer of the two and the one that made big objectives work at
all. Before it, every iteration re-derived "what do I do now" from the whole
objective, which meant surveying the whole codebase, which meant overflowing
before writing anything.

## What the loop does *not* do

* **It does not choose tools, prompts, skills or models for the agent.** It
  drives the selected harness (`pi`, `omp`, or OpenCode); those choices belong
  to the operator and agent configuration.
* **(Historical; superseded for Rust by the contract above.) It does not block
  commits on a failing gate** by default. The gate result is
  recorded in the commit message and the next prompt. Work is never held hostage
  to a check.
* **It does not judge correctness.** `src/serial/checks.rs` (and the retired
  Python `checks.py`) asks only "did the edit land intact". Whether the program
  is *right* is what a project's own gate is for.
