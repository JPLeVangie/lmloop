# ETHOS

lmloop exists so a small local model can finish long-horizon work.

Small models fail at big tasks. They lose the thread, they wander, they rewrite
what already worked, and they say "done" when it isn't. They are fine at one
small, clear, checkable step. lmloop turns a big goal into a long run of those
steps and holds the model to them.

## The loop

1. **A short goal goes in.** One or two sentences from a person, e.g. "a project
   time tracker with a big round start/stop button".
2. **The first session plans and does nothing else.** It expands the goal into a
   full spec and writes it down as a checklist. Each item is a bite one session
   can finish and check: one screen, one module, one behaviour with its test.
   No code changes in this session.
3. **A person approves the plan.** Or sends it back with a note. This is the
   only place a human has to steer, so the plan is kept short enough to read on
   a phone.
4. **Each later session gets exactly one item.** The engine picks the first
   unchecked item and tells the model to finish it, verify it, tick it, and
   stop. The rest of the checklist is context, not an invitation.
5. **The gate decides, not the model.** Work is committed only when the
   project's gate script passes. A session that changed nothing, or failed the
   gate, commits nothing.
6. **The run ends when every item is ticked** or the session budget runs out.
   Unfinished work stays in the worktree; nothing is thrown away.

## Rules this implies

- **Bite size beats cleverness.** If the model can't finish an item in one
  session, the item was too big. Fix the plan, not the model.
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

Follow the same ethos: pick one item, finish it, verify it, commit it. Don't
widen scope mid-task or move the goalposts. Fixes you spot along the way go in
the backlog (`bd create`), not into the current change.
