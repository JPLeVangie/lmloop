# Rust user-systemd packaging (lm-1x4)

**Current deployment:** Rust runs from an immutable release through `lmloop-rust-web` and `lmloop-rust-edge`. A deployment drop-in enables browser launch; the base unit alone does not. The scratch-only rollout notes below record earlier checkpoints.

## Resume a settled failed run

Use `~/lmloop-rust/current/rust/target/release/lmloop --state-root ~/.local/state/lmloop-rust resume RUN_ID --idle-secs 600` to retry a failed multi-task run with an explicit idle limit. Browser/operator resume keeps the saved limit. Both paths check ownership and the recorded checkpoint before retrying. In-scope unstaged partial edits are snapshotted and left in place for the fresh session to continue; staged, hidden, out-of-scope, unsafe, moved or ambiguous work is refused. The failure archive records the retained export/tree. Accepted failed retries archive leftover PAUSE/STOP controls. A durable pending-resume record binds the archive and partial snapshot before controls are consumed; an interrupted publication reuses that evidence on the next resume. Audit events may repeat with the same evidence ID. Snapshot validation refusals preserve the worktree, state and controls and report the retained diagnostic export path. Failure snapshots are archived before live state changes; incomplete archives retain `.pending`. An archival or journal I/O failure can retain evidence without completing resume: inspect `run.json` before retrying. Logs and earlier events are preserved; no merge or deploy occurs.

Two user units, `lmloop-rust-web` (Rust backend, 127.0.0.1) and `lmloop-rust-edge`
(OIDC edge, 127.0.0.1), run from an immutable release. Both bind loopback only and
neither can be told otherwise, so a TLS proxy on another machine cannot reach them
directly (see Topology). Nothing here touches the Python `lmloop-web` unit, its
checkout or its state (`~/.local/state/lmloop`).

## Topology

```
browser/Android -> HTTPS proxy (e.g. Caddy) -> private transport -> 127.0.0.1:<edge port> -> 127.0.0.1:<backend port>
```

Pick one way to make that middle hop; this repo configures none of them:

- **Proxy on the same host as the edge.** `reverse_proxy 127.0.0.1:<edge port>`. Nothing else is needed.
- **Proxy on another host.** The hop must be an authenticated, encrypted private link that *ends at this host's loopback*, such as an SSH tunnel or a VPN with a forwarder that listens on the VPN address only. The edge speaks plain HTTP and trusts nobody by network position, so do not forward its port onto a LAN or public interface.
  - If the tunnel's listening end is on the proxy host, the proxy upstream is that tunnel's local address.
  - A forwarder on this host needs its own firewall rule limiting it to the proxy host.

Whichever you choose, the proxy must send the public `Host` unchanged (the edge answers 421 otherwise), keep the browser's `Origin` and cookies, and terminate TLS. The edge does no TLS and does not read `X-Forwarded-*`.

## Layout

```
~/lmloop-rust/releases/<commit>/    tracked tree of one commit + rust/target/release/lmloop; chmod -R a-w
~/lmloop-rust/current -> releases/<commit>
~/.config/lmloop-rust/edge.env          0600  from edge.env.example
~/.config/lmloop-rust/backend-auth      0600  one line `username:password`, <= 1024 bytes
~/.config/lmloop-rust/oidc-client-secret, session-secret   0600
~/.local/state/lmloop-rust/             0700  Rust state, fresh (systemd StateDirectory)
```

The edge imports `config.py`, `harness*.py`, `models.py` and `web/` from the
release root, so a release is the whole tree, not just `rust/`.

## Build a release (from a commit, never the dirty checkout)

```sh
export CARGO_HOME="$HOME/.local/share/lmloop-rust/cargo" RUSTUP_HOME="$HOME/.local/share/lmloop-rust/rustup"
export PATH="$CARGO_HOME/bin:$PATH"
REL=~/lmloop-rust/releases/<commit>
mkdir -p "$REL" && git -C <repo> archive <commit> | tar -x -C "$REL"
cargo build --release --locked --manifest-path "$REL/rust/Cargo.toml"
chmod -R a-w "$REL"
ln -sfn "$REL" ~/lmloop-rust/current
```

## Install and start

```sh
mkdir -p ~/.config/systemd/user ~/.config/lmloop-rust && chmod 700 ~/.config/lmloop-rust
cp lmloop-rust-web.service lmloop-rust-edge.service ~/.config/systemd/user/
cp edge.env.example ~/.config/lmloop-rust/edge.env   # edit, chmod 600, create the secret files
systemctl --user daemon-reload
systemctl --user enable --now lmloop-rust-web lmloop-rust-edge
```

Edge needs `PyJWT[crypto]` and `requests` for `/usr/bin/python3`. To roll a new
release, repoint `current` and `systemctl --user restart lmloop-rust-web lmloop-rust-edge`.

## Check without starting

```sh
systemd-analyze verify --user ./lmloop-rust-web.service ./lmloop-rust-edge.service
```
(`ExecStart` paths are reported missing until a release exists.)

## New run: current status

Checked on December 5, 2026. Update this section after a deployment change.

- **Live release:** `3aeed71`, via the `current` symlink to `/home/pierce/lmloop-rust/releases/3aeed71-partial-resume-20261129030925`.
- **Launch enabled:** a deployment drop-in passes `--launch-registry`. The base units do not.
- **No new browser run is available now.** An authenticated GET reports the sole registered project, `slots-pwa-long-20261127234847`, as ineligible: "the one-shot launch was already used". Do not clear the claim, progress file or run evidence to re-arm it.
- **Last proven real run:** the earlier six-task run completed in a previous session. That is history, not a current launch.
- **Not deployed:** source through `c3b70ad` includes per-run progress provisioning, retained partial work, objective sessions, concise upfront plan review and autonomous completion. The reusable runner under `rust/deploy/runner/` is still being verified locally; no registry or service has changed.
- **Remaining launch blockers:** runner verification and independent review, plus protected runtime checkout, `.git`, config and tooling that unrelated processes sharing the host UID cannot modify. That identity/access boundary belongs to infra. Application checks and SHA-256 pins cannot replace it.
- **Tracking:** `lm-1x4.8` regular use and `lm-1x4.8.2` runner repair remain in progress. `lm-1x4.8.1` launch-dialog usability and `lm-1x4.8.3` restart-test synchronization are closed with verification and independent review.
- **Checks:** formatting, Clippy, 157 Rust tests, 42 edge tests, 22 SSE tests and 36 Node tests pass. Rust tests were run under `umask 077`. Chromium passed 54 UI checks at 390×844 and 1440×900 using local API fixtures, with no real launch requests.

### Reusable runner (local verification only)

`runner/launcher.py` replaces the shell spike. Pass explicit `--config`,
`--project-dir` and `--progress-file` arguments; objective loops also pass
`--plan-file` and `--findings-file`. The engine appends the prompt last.
`runner/runner.json.example` lists the required non-secret configuration and
SHA-256 digests. No shell config is sourced.

The private project directory contains `approved_base`, `approved_wt_root` and
`opencode.jsonc`. Copy `runner/opencode.json` byte-for-byte to `opencode.jsonc`
and pin its digest as `opencode_config`. This bounded runner supports only the
reviewed `agent-local` bridge policy. Updating that policy requires a source
change and new fixture evidence.

The worker receives the literal `NINEROUTER_API_KEY=synthetic` provider
placeholder. It never receives the upstream key. The host bridge reads that key
from the scoped Vault helper and receives a fresh Unix socket per session.
An inherited pipe reports readiness after the bridge listens and opens its log;
a bound socket alone is insufficient. Losing the bridge stops the worker.
Logging may be disabled or use only `<progress-file>.bridge.log`.

Bubblewrap puts the relay and worker in a private PID namespace, including
children that call `setsid()`. The per-run plan directory is writable at its
exact host path inside the sandbox, so plan, review and findings paths in the
engine prompt remain valid. Progress and project-control directories stay
outside the sandbox. A launcher SIGKILL may leave an empty private socket
directory; process teardown and directory cleanup are separate guarantees.

**Deployment remains blocked.** Digest checks inside the launcher assume the
launcher, its JSON trust anchor and OS runtime are already trusted. They cannot
protect their own verifier from another process with the same host UID.
Infra must provide a separately owned runtime checkout, Git metadata, config
and tooling (or an equivalent protected snapshot service), including the
launcher, Python, bubblewrap and their runtime dependencies. Preserve existing
runs and the current release. No account, ACL, platform or live registry change
is part of this application patch.

The sections from here to "Still open" are the original scratch-rollout notes. They stay as evidence and safety gates. Read them as design and history, not as live availability. Background: [Native pilot
run](../README.md#native-pilot-run), [Basic TUI](../README.md#basic-tui),
[Auth edge, units and CI](../README.md#auth-edge-units-and-ci).

**Inputs**

- An explicit state root, a `0600` `--auth-file` and a `0600` `--launch-registry` (version 1). `--launch-registry` without `--auth-file` is refused at startup.
- The registry points at private, external manifests with 1-16 tasks (`MAX_PILOT_TASKS`, per `project.rs`). The registry is read at startup only. The manifests are reread on both review and launch.
- Each manifest carries a reviewed repository-relative scope and caps. See [Worker watchdog](../README.md#worker-watchdog-opt-in) for the caps.
- Template scopes are checked with `git::check_scope`. An invalid scope makes the template unusable ("the project template is not usable"). So does a template with no room for a 4096-byte objective.
- A static watchdog progress file (the rule for the live deployment) must be zero-byte at preflight and again at launch, on both options. An absent, partial or used file makes the run ineligible ("the worker progress file is not fresh or usable"). `Dog::start` applies the same zero-byte check.
- Optional `watchdog.writer_gid` selects the trusted progress-file writer group. For the backend CLI, pass `--owner-uid` and `--writer-gid` together to enable the identity handoff. The progress file must be a fresh, single-link file with exact mode `0620`, owned by the backend UID, under a protected parent outside the checkout. Only the dedicated relay is trusted to write it; do not give the backend a worker path or relay credentials. Without the pair, legacy mode is unchanged. Separate backend and relay identities have not yet been runtime-proven; no unit or account changes were made, and launch was not enabled at that checkpoint.

**Behaviour**

- Launch goes through the edge's authenticated browser session. Nothing else can start a run. (A direct call to the backend uses Basic auth instead.)
- `202` means the run was published. `504` means the outcome is uncertain. Check the run list. Nothing retries automatically.
- STOP-NOW takes effect immediately, except while a commit is being published.
- Failed edits are kept. Multi-task pilot runs can resume after a settled task failure under the same run ID; single-task pilots remain launch-only. No merge or deploy is performed.
- One run slot per server process. Separately, an advisory, nonblocking lock (`lmloop-checkout.lock` in the worktree's own Git directory) excludes a second run on the same Git worktree across Rust processes and state roots. Linked worktrees have separate Git directories, so they are independent.
- A busy checkout returns a typed `409` (`busy`) before launch, with no run directory created. A standalone resume that may write also returns `409` when the checkout is held. The run's own lease metadata may still be updated on a busy resume.
- The lock file is never unlinked or truncated, and a symlinked or hard-linked one is refused.
- **Limit.** The lock is advisory and dies with the process that holds it. It does not protect against a worker orphaned after its launcher dies, or against arbitrary Git writers that never take it. No NFS or other network filesystem was verified.
- Without a `worktree` policy, the worker edits the approved checkout in place. The review screen says so and labels the field "Policy revision". The source also supports an optional `worktree` policy (`project.rs`, `git.rs`): the run gets a linked worktree and branch `<prefix>/<run id>` under a private `0700` `worktree.root` outside the repo and state root, so the base checkout stays clean. A busy-checkout pre-check applies only to the in-place case. Source-level only: this pass did not confirm it in release `3aeed71` or the registered project.
- **Per-run progress template (source only, uncommitted, not installed).** A `progress_file` whose final component is `{run_id}`, with `{progress_file}` once in the worker argv, makes the engine create a fresh `<run id>.progress` file for each launch in a canonical private directory outside the checkout. It does not support `writer_gid`. The static zero-byte rule above still governs the live deployment.

**One-shot projects (optional).** A registry entry may add `"one_shot": true`. Without it, nothing changes: opt-in stays the default and existing entries and revisions are untouched. The registry is read at startup, so changing the flag needs a restart. The flag is part of the reviewed "Policy revision", so a page reviewed before the change gets `stale_revision`.

- **Scope.** The claim is the file `v1/one-shot/<project id>` under the private state root (mode `0600`, in a private directory). It is keyed to that state root and project ID. It applies only to browser launch through the backend API (`POST /api/runs`). The CLI and TUI launch paths, other project IDs and other state roots do not consult it.
- **Timing.** Checks for objective, revision and eligibility run first, and none of them spends the claim. The claim is then rechecked and taken under the engine's checkout guard, before the run is published and before a worker starts. The guard stays held through the run. The file, its directory, `v1` and the state root are fsynced before the launch continues.
- **Fixed `409` outcomes.** All are typed, with fixed text and no paths. The edge relays a reason only if it is on its fixed allowlist; anything else, such as a path or claim contents, becomes the generic "The project is not ready to launch."
  - `ineligible`, "the one-shot launch was already used": the claim exists. Review shows the same reason and the project is not eligible.
  - `ineligible`, "the one-shot claim could not be checked": the claim file or its directory is unreadable, malformed, for another project, a symlink, or in a shared (non-private) directory. Nothing is created, removed or rewritten.
  - `ineligible` with a checkout reason, or `busy` ("another run holds this checkout; nothing was started"): refused under the guard, no run directory and no claim.
- **What keeps the claim.** Once taken, it is never removed by code. A run that fails, never produces a worker pulse, is stopped with STOP-NOW, or ends with an ambiguous outcome still holds it. A `504` (`launch_pending`) is ambiguous: the launch may still take the claim and create a run after the reply, so treat the claim as possibly held. Two processes sharing one state root cannot both launch: one gets `202`, the other `409`.
- **Operator duty.** A spent or unverifiable claim is not cleared automatically and nothing here recommends clearing it. Before any deliberate offline re-arm, look at the Runs list, the processes and the run evidence (events, checkout, progress file) to learn what the earlier launch did. Keep the old claim and that evidence rather than discarding either.
- **Limit.** Durability rests on fsync. Power loss was not simulated.

**Production gate.** All of these must hold before this runs in a live unit, and Pierce must approve it:

- A pinned, isolated launcher and relay that protect state, auth and config, and make no auxiliary inference calls.
- A fresh watchdog file for each run, provisioned per run. A nonempty or unusable file is rejected. A static path passes if the file is zero-byte, but production still requires a fresh file each run.
- Immutable gate and tooling.
- An exclusive checkout. The advisory lock above is not enough: it cannot stop an orphaned worker or an arbitrary Git writer.
- Policy approval and a rollout decision.

**Historical scratch checkpoint ("Tested so far", kept as evidence, not current state).** Parent-verified final pass, after the follow-ups above landed. All of it is scratch and local; none of it ran in a live unit. Counts below are from that checkpoint.

- Full local suite green: `cargo fmt --check`, `clippy -D warnings`, 140 Rust tests (15 in web), gateway 41 (including a real-Rust dirty-checkout refusal with HEAD and the edit preserved), `sse_progress` 14, Node 29, `git diff --check` clean.
- Fresh Chromium rerun against the rebuilt binary, at 390x844 and 1440x900: one POST returning 202 each, no POST before acknowledgement, no overflow or page errors, run detail "1 of 1 committed". Scratch commits `695fa4e` (tree `86952012`) and `4a230148` (tree `63845ff1`) each match `snapshot_captured` and the `commit_intent` tree with the gate passed. Only `notes/objective.txt` changed. The scratch repo is clean and all QA listeners are down.
- At that checkpoint, live was login-only, a release without this feature, and healthy. That is no longer true; see "New run: current status".
- Checkout exclusion, parent-verified separately: `cargo fmt --check`, 54 serial tests and 17 web tests. No production change.
- One-shot claim, parent-verified: five one-shot web tests, one serial hook test and 42 gateway tests. Independent security review cleared the earlier lock and durability blockers. Power loss was not simulated. Scratch only at that checkpoint; live was disabled then.

**Still open.** An exclusive checkout (the advisory lock does not cover orphaned workers, arbitrary Git writers or NFS), a pinned isolated launcher and relay, per-run watchdog provisioning, the watchdog handoff, a failed authenticated model smoke, policy approval and rollout, a real device, and hosted CI.
