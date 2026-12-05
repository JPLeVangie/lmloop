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
3. The worker writes or updates the plan, then does the next bounded step.
4. The gate runs on the exact tree. Only a passing tree is committed.
5. A fresh session gets the objective, the accepted plan, the handoff and the
   checkpoint commit. Back to 3.
6. The run ends at candidate complete, budget exhausted, stop or failure.
7. The operator approves or requests changes. Both are only recorded.

### States

| State | Meaning | Next |
|---|---|---|
| `reviewed` | Policy accepted, nothing started | `running` |
| `running` | Worker, gate or commit in progress (`Worker`, `Gate`, `Committing` today) | `idle`, `failed`, `stopped` |
| `idle` | Between sessions; checkpoint is the last commit | `running`, `paused`, `stopped`, `complete` |
| `paused` | Parked at a session boundary by PAUSE | `running` on resume |
| `stopped` | STOP, STOP-NOW or budget exhausted; reason recorded | `running` on resume |
| `failed` | Worker or gate failed; work kept in the worktree | `running` on resume |
| `complete` | Candidate complete (see Completion) | none |

A decision can be recorded on `complete`, `stopped` or `failed`. Approval is
only offered on `complete`.

### Rules

- **Authority.** The worker can propose the next step or propose completion. It
  cannot widen scopes, tools, model, gate or budget. Those come only from the
  reviewed policy.
- **Plan.** One small, versioned plan file that the worker may write, kept out
  of commit scopes and apart from trusted run state. The engine validates it
  after every session. A malformed or oversize plan is rejected and the previous
  version stays. The engine never parses the worker's final message to authorize
  anything.
- **Handoff.** Bounded worker-written findings, plus a receipt the engine builds
  from the commits it made. If the findings are missing or too large, the last
  good handoff is kept. The receipt only lists commits the engine recorded.
- **Completion.** A task count, including running out of manifest tasks, never
  means the objective is complete. A planning session with no diff commits
  nothing and cannot complete the run. Candidate complete means the worker
  marked every plan item done and the gate passed on a clean tree. That does not
  prove the objective is met, and it is not approval. A spent budget is
  `stopped`, never `complete`. Approval never merges or pushes.
- **Failure and stop.** Failed and stopped runs keep every byte of uncommitted
  work. A failing gate commits nothing; the run becomes `failed` and the edits
  stay in the worktree. Resume reuses the same run ID from a safe, exclusively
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
  evidence, why a run is blocked and which controls are available. CLI and
  browser use the same rules. Full TUI parity is deferred (`lm-1x4.1`).

### Acceptance scenarios

Each needs a fixture test with no live model.

1. The objective is stored in `run.json`, shown by the status API, and appears
   once in every worker prompt.
2. Objective run: a planning session commits nothing and bumps the plan version;
   two later sessions each commit a tree whose hash matches the tree the gate
   passed. Each session is a new process whose prompt holds the objective, the
   accepted plan and the handoff.
3. A failing gate commits nothing, leaves the run `failed` with the edits in
   place, and resume continues from those edits.
4. STOP-NOW after tracked and untracked edits, then resume: every edited byte is
   still present and earlier commits are unchanged.
5. A plan that is oversize, malformed or claims extra scope is rejected, the
   previous plan is kept and the policy is unchanged.
6. Oversize or missing findings keep the last good handoff.
7. Budget exhaustion ends `stopped` with reason `budget`, not `complete`.
8. Every plan item done plus a passing clean tree gives `complete`; an unchecked
   item or a dirty tree does not.
9. Approval is offered only on `complete` and changes no Git state.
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
| Objective | `policy.objective` stores the trimmed objective separately from prompts; CLI and browser share validation (4 KiB, no controls except newline and tab). Every worker prompt, including resumed sessions, gets one objective block. Legacy state without it still loads. CLI stdin rejects raw input over 16 KiB before UTF-8 decoding. An opt-in `loop` block replaces `tasks` with trusted `max_sessions` (1–16), `prompt` and `scopes`; it requires an objective and a plan. Browser templates and `run --manifest` use this policy. | `run` without a manifest still exits 69. No reusable live project is enabled. |
| Plan | `policy.plan.dir` allocates a private per-run worker directory outside repo, worktree and state roots. `{plan_file}` supplies `plan.md`. After each settled session the engine validates a UTF-8 checklist of at most 8 KiB, stores changed text as `plan.vN.md`, and injects that accepted version into later prompts. Invalid or absent updates emit `plan_rejected` and keep the last good version. A successful loop session with a changed plan and no diff records `planning_checkpoint`, spends budget and commits nothing; no diff without a plan change fails with `no_progress`. Labels carry no policy authority. | Sandbox path mapping and writable binds belong to runner integration; these slices grant no filesystem containment. |
| Handoff | `{findings_file}` supplies `findings.md` beside the worker plan. Nonempty UTF-8 text up to 4 KiB, with no controls except newline and tab, is saved as immutable `findings.vN.md`. Missing, unsafe or invalid updates emit `findings_rejected` and keep the accepted version. Prompts label findings as untrusted notes and include a separate engine receipt of recorded commits, current HEAD and scopes. The receipt is bounded to 4 KiB; the combined loop prompt is bounded to 32 KiB. | Findings and plan path mapping into the real worker sandbox. |
| Completion | A loop exhausts its durable session budget as `Stopped` with reason `budget`, never `Complete`, even when all checklist items are checked. Failed and cancelled sessions spend budget; resume never refunds it. A landed final-session commit intent can still be recovered. Operator JSON reports sessions started and maximum, and disables approval for loops. Legacy `Complete` still means the manifest ran out. | Plan-based candidate completion and recorded decisions (`lm-1x4.8.9`, scenarios 8–9). |
| Failed run | Gate failure commits nothing. Failed and stopped loop runs validate, snapshot and retain partial work for a fresh same-ID session when budget remains. The loop records its start HEAD before spawning, including in shared-repo mode. Owner loss mid-worker or mid-gate refuses resume; exhausted runs refuse without changing state. | Automatic reconciliation remains unsupported. Failed single-task legacy pilots still refuse resume. |
| Stopped run | Edits stay until resume. | Done (`lm-1x4.8.5`): stopped resume uses the failed-run path. It refuses out-of-scope, staged or moved-HEAD state, archives a validated snapshot, and lets the fresh session continue on the retained edits. A legacy shared-repo run stopped before its first commit has no recorded checkpoint, so it resumes from the current HEAD and cannot detect a moved HEAD; if that retry then fails, the failed run is refused. Loop runs record their start HEAD before the first worker. `stop_now_in_worktree_keeps_partial_work_refuses_unsafe_state_and_continues` covers it (4). `Repo::discard_uncommitted` is deleted. |
| Teardown | `run_monitored` (`gate.rs` 228) arms parent death on its direct child; fresh progress file per run (`a_per_run_progress_template_allocates_a_fresh_file_for_each_launch`). | A `setsid` descendant escapes the group kill (`gate.rs` 5–9); launcher uncommitted; no readiness handshake or env check (11–13). |
| Tests | `cargo test --locked --offline` 183 and `node --test rust/web/app.csrf.test.js` 36 pass; fmt and Clippy with `-D warnings` are clean. Twelve objective-loop fixtures cover planning, exact-tree commits, budget, findings rejection, retries, STOP-NOW, lost ownership, final-budget CAS recovery, CLI launch, browser template preparation and operator fields. The earlier UI check reported 54 Chromium fixture checks. | Candidate completion, real runner integration and live objective launches remain unverified. |

### Implementation order

Each slice is one bead with its own fixture tests. Do them in order.

1. `lm-1x4.8.5`: stopped resume keeps partial work (scenario 4).
2. `lm-1x4.8.6`: objective as a stored run input (1).
3. `lm-1x4.8.7`: worker plan file with validation and versions (5).
4. `lm-1x4.8.8`: objective loop with fresh sessions, planning checkpoint,
   handoff findings and budget stop (2, 3, 6, 7). Manifest mode stays as a
   legacy executor.
5. `lm-1x4.8.9`: candidate complete and decisions (8, 9).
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
  The completion decision below still needs confirmation before slice 5.
- **Planning session (confirmed for slice 4).** A successful session with no
  diff and a changed, accepted plan records a checkpoint event and spends one
  session of budget, without a commit. No diff and no accepted plan change
  fails with `no_progress`. Failed and cancelled sessions also spend budget;
  resume never refunds it. Exhaustion stops the run with reason `budget`.
  Slice 4 (`lm-1x4.8.8`) implements these rules; fixture tests and independent
  QC passed. Live runner integration remains separate.
- **Completion.** Every item checked plus a passing gate on a clean tree means
  `complete`. Request changes records a note; an explicit resume of the same run
  adds the note to the next handoff and reopens it. Approve only records. No
  judge model; the operator is the final check.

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
Grep `gitops.py` for "reset" and you should find only its docstring saying so.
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
* **It does not judge correctness.** `checks.py` asks only "did the edit land
  intact". Whether the program is *right* is what a project's own gate is for.
