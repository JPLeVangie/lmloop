# How lmloop finishes a long job

[ETHOS.md](ETHOS.md) explains why the loop exists. This is the contract for
changing it. A local model needs the goal in view and one small job in hand.
Pi or OpenCode already knows how to read, edit and run code. Leave that to it.

```text
short goal → proposed checklist → operator approval
                                     ↓
                       fresh session, first open item ←─────┐
                                     ↓                      │
                        predict a result and test it        │
                        (last items: final checks)          │
                                     ↓                      │
                        gate and commit if changed          │
                                     ↓                      │
                           short handoff ─── more items ────┘
                                     ↓
                           candidate on its branch
```

## Who does what

- **The operator** sets the goal and approves the scope. Feedback goes back
  to planning before implementation starts.
- **The model** chooses the steps, implements one and checks what happened.
  It owns the judgement about whether the behaviour meets the goal.
- **lmloop** owns the budget, sandbox, run lease, accepted checklist and Git
  checkpoint. It chooses the first open item and starts a fresh session.
  Worker notes cannot change permissions or policy.
- **The project gate** checks repeatable facts about the exact tree that
  would be committed. It runs outside the model's context. A green suite
  cannot tell us whether we built the right thing.

## What crosses a session boundary

Keep the objective, approved decisions and checklist. Add the current item,
recent commits and a few lines of findings: where to look, expected versus
observed, and what remains uncertain. Keep logs and history on disk. A new
session should not need the previous conversation.

When a tool turn reaches two thirds of the local context window, hand the
same item to a fresh session. Keep the edits and notes, but accept no tick
or commit from the interrupted session. Spending the last session still
stops the run. Never trade a larger timeout for a fresh context.
A session whose last reply is cut off at the output limit is handed off the
same way. Two handoffs in a row without new edits stop the run.

Plan one observable result per line. “Build the API” is too large. “Starting
a timer on one device shows it running on another” has a clear check. Split
an oversized item by inserting steps before it. Keep the original outcome
and the rest of the plan intact. Files, components and routine gate commands
are not milestones.

By default only the first open line can be ticked. With `loop.batch_related`,
a session that changes code may tick several consecutive open lines after one
passing gate, if it also updated the findings. Steps it split off count too.
It can never tick a final check in a batch, or batch during a retry or context
handoff. The first attempt at a final check does not get the earlier findings
in its prompt, so it forms its own expectation.

If a checklist update is refused, the next session is told why. With
`loop.batch_related`, a run also stops as `stalled` after eight sessions that
leave no fewer items open, even if they committed. Splitting an item and
ticking the pieces does not hide that. Resume starts a new count.

Plan the whole goal, including the final check. `loop.max_sessions` (1–32)
limits consecutive sessions without a commit. Planning, retries and handoffs
count. Each gated commit resets the count. A run stops after 1,024 sessions
in total if the checklist is still open.

## What counts as done

Predict the result from the goal before testing. Try a case that would expose
a bad assumption. For example, start the server with its defaults and request
`/`. A test that supplies the right document root can hide a broken default.

A changed tree gets a gate and, only on success, a commit. On gate failure,
keep the edits and retry the same item once if budget remains. On interruption,
resume from a validated checkpoint. Never spend a failed attempt's tick.

The plan ends with final checks: one `Final check, AREA:` line per area a user
touches, each covering about 15 requirements at most. The last open line is
always a final check, whatever its label. Together they cover every requirement
in the approved goal and its specs. One check of everything does not work: a
small model lists 60 requirements, tests some and ticks them all. The worker
lists its area's requirements before testing, so nothing is skipped because an
earlier step was ticked. A small fix adds a ticked line before the check and a
large gap adds an open step. Both leave the check open, so a fresh session
repeats that area after any code change. Areas already ticked are not repeated.
Each tick of a final check requires updated findings. Show the model's account
separately from the Git receipt. Leave gaps open. If the check needs a fix, it
goes through the same gate. A check that changes no code needs no empty commit
or duplicate suite run.

A candidate needs a finished checklist and a clean tree at the last gated
commit. A spent budget means stopped, not done. Publishing is a separate
operator decision. Keep the run branch and worktree until then.

## Opt-in local refinement (target design)

This section describes intended behavior for opt-in local refinement. Legacy
runs without `loop.local_review` remain unchanged.

A run opts in with `loop.local_review`:

```json
"loop": {
  "local_review": {
    "reviewer": "pc-llama-swap/Qwen4-35B-A3B",
    "vision": false,
    "refinement_rounds": 2
  }
}
```

- **Local routing and isolation:** Pin an explicit `pc-llama-swap` builder
  through `9router` with no fallback. Using the same model as builder and
  reviewer is allowed as a control. Models swap sequentially on a single GPU so
  100% offline operation stays possible on a private network with no frontier
  dependencies. Runs stay in their worktree with `require_plan_approval = true`
  and `batch_related = false`.
- **Plan and contracts:** Draft the plan and a bounded `CONTRACTS.md`, run an
  independent critique, revise, and wait for operator approval.
- **Build and review:** Complete one cohesive item per session as gated
  changes. Run an isolated read-only review without prior findings, then
  reproduce, repair, and recheck defects before integration.
- **Refinement and blind comparison:** A green checklist alone is not enough.
  Run up to 3 refinement rounds (`refinement_rounds`) of ranked improvement and
  blind read-only A/B comparison. Retain both candidates; ties keep the old
  candidate.
- **Vision prerequisite:** Keep `vision = false` unless a real PNG capability
  check passes first.

## Where to change it

`src/serial/` drives the loop and builds prompts. `src/plan.rs` reads bounded
notes. `src/runner/` launches the sandboxed agent. `src/git.rs` and `src/gate.rs`
protect the checkpoint. `src/operator.rs` gives the consoles one view of it.
Use `tests/objective_loop.rs` to exercise the boundaries with real Git and a
scripted worker. Use a real model run to judge whether the steps are small
enough. If a new mechanism helps neither, leave it out.

The sandbox has no browser unless the runner config pins one. `browser` is a
playwright-core folder with headless Chromium in `chrome/`, checked by hash on
every launch and mounted read-only at `/opt/browser`. Set `BROWSER=` in
`runner.conf` and `lmloop project new` adds the pin and tells the worker how to
use it. Without it, a worker can only read UI code, not click through it.
