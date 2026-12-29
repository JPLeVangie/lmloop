# ETHOS

lmloop exists to turn additional inference time into better software, allowing
small, entirely local models to accomplish work beyond their single-session
capabilities.

Small models fail at big tasks. They lose the thread, they wander, they rewrite
what already worked, and they say "done" when it isn't. They are fine at one
small, clear, checkable step. lmloop turns a big goal into a long run of those
steps and holds the model to them.

## The loop

1. **A short goal goes in.** One or two sentences from a person, e.g. "a project
   time tracker with a big round start/stop button".
2. **The first session plans and does nothing else.** Each checklist item names
   one behaviour and the result a user should see. Split independent changes
   before coding. Leave room for retries and final checks, one per area a
   user touches, with the real defaults. No code changes in this session.
3. **A person approves the plan.** Or sends it back with a note. This is the
   only place a human has to steer, so the plan is kept short enough to read on
   a phone.
4. **Each later session starts at the first open item.** With
   `loop.batch_related` on, it may finish the related items that follow in the
   same session, as one gated change. Without it, a session does one item and
   stops. Each final check gets its own fresh session.
5. **The model checks the behaviour. The gate protects the commit.** Predict
   the result from the goal and try a case that could prove it wrong. Record
   what happened. The project gate checks the exact candidate tree. A failed
   gate leaves the edits in place and the same item open for repair.
6. **Completion leaves a candidate on its branch.** Check the whole journey
   before the last tick. If the budget runs out with work open, the run stops.
   Either way, keep the worktree.

## Rules this implies

- **100% offline on a private network is non-negotiable.** lmloop must work
  with no frontier-model dependencies. On a single GPU, local models run
  through sequential swaps rather than concurrent hosting.
- **Keep related work together.** A fresh session costs the model everything it
  just learned. Plan the fewest milestones that can each be checked, and split
  one when a session shows it is too big.
- **A green checklist alone is not enough when quality matters.** Opt-in local
  refinement is intended to spend extra inference time on independent review,
  repair, and blind comparison while leaving legacy runs unchanged.
- **State lives in files the engine owns:** the accepted checklist, the
  findings notes and git. Never the model's memory, never its summary.
- **Git is the only witness.** Claims of progress count for nothing; commits
  and a passing gate do.
- **Never discard work.** No hard resets, no cleans, no automatic deletes.
- **The operator UI answers three questions, top to bottom:** what is it doing,
  how far along is it, and does it need me?
- **The harness stays boring.** Before adding a feature, check it helps a small
  model finish the next item. If it doesn't, it doesn't belong here.

## For agents working on lmloop itself

Read [ARCHITECTURE.md](ARCHITECTURE.md) before changing the loop.
Pick one item, finish it, verify it, commit it. Don't
widen scope mid-task or move the goalposts. Fixes you spot along the way go in
the backlog (`bd create`), not into the current change.
