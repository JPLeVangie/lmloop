# Deploying lmloop

Two systemd user units run one binary: `lmloop-web` (backend) and `lmloop-edge`
(OIDC and device-token edge). Both bind 127.0.0.1 only, and neither can be told
otherwise.

## Topology

```
browser/Android -> HTTPS proxy (e.g. Caddy) -> private transport -> 127.0.0.1:<edge port> -> 127.0.0.1:<backend port>
```

Pick one way to make the middle hop; this repo configures none of them:

- **Proxy on the same host as the edge.** `reverse_proxy 127.0.0.1:<edge port>`. Nothing else is needed.
- **Proxy on another host.** The hop must be an authenticated, encrypted private link that *ends at this host's loopback*, such as an SSH tunnel or a VPN with a forwarder that listens on the VPN address only. The edge speaks plain HTTP and trusts nobody by network position, so do not forward its port onto a LAN or public interface.
  - If the tunnel's listening end is on the proxy host, the proxy upstream is that tunnel's local address.
  - A forwarder on this host needs its own firewall rule limiting it to the proxy host.

Whichever you choose, the proxy must send the public `Host` unchanged (the edge
answers 421 otherwise), keep the browser's `Origin` and cookies, and terminate
TLS. The edge does no TLS and does not read `X-Forwarded-*`.

## Layout

```
~/.local/share/lmloop/releases/<id>/lmloop   one release binary, read-only
~/.local/share/lmloop/current -> releases/<id>
~/.config/lmloop/edge.env                    0600  from edge.env.example
~/.config/lmloop/backend-auth                0600  one line `username:password`, <= 1024 bytes
~/.config/lmloop/oidc-client-secret, session-secret   0600
~/.config/lmloop/runner.conf                 0600  host tool paths for `project new`
~/.local/state/lmloop/                       0700  run state (systemd StateDirectory)
~/lmloop/registry.json, ~/lmloop/<id>/       launchable projects
```

The browser console, login page and sandbox policy are compiled into the
binary, so a release is that one file.

## Build a release (from a commit, never the dirty checkout)

```sh
export CARGO_HOME="$HOME/.local/share/lmloop-rust/cargo" RUSTUP_HOME="$HOME/.local/share/lmloop-rust/rustup"
export PATH="$CARGO_HOME/bin:$PATH"
C=<commit>; ID=$C-$(date +%Y%m%d%H%M%S)
SRC=$(mktemp -d); git -C <repo> archive "$C" | tar -x -C "$SRC"
cargo build --release --locked --manifest-path "$SRC/Cargo.toml"
REL=~/.local/share/lmloop/releases/$ID; mkdir -p "$REL"
install -m 0555 "$SRC/target/release/lmloop" "$REL/lmloop"; chmod 0555 "$REL"
ln -sfn "$REL" ~/.local/share/lmloop/current.new && mv -T ~/.local/share/lmloop/current.new ~/.local/share/lmloop/current
```

To roll back, repoint `current` at the previous release and restart both units.

## Install and start

```sh
mkdir -p ~/.config/systemd/user ~/.config/lmloop && chmod 700 ~/.config/lmloop
cp lmloop-web.service lmloop-edge.service ~/.config/systemd/user/
cp edge.env.example ~/.config/lmloop/edge.env   # edit, chmod 600, create the secret files
systemctl --user daemon-reload
systemctl --user enable --now lmloop-web lmloop-edge
```

Check the units without starting them (`ExecStart` is reported missing until a
release exists):

```sh
systemd-analyze verify --user ./lmloop-web.service ./lmloop-edge.service
```

Every setting is an `LMLOOP_*` variable from `edge.env`; `lmloop web --help` and
`lmloop edge --help` list them. `lmloop edge --check` validates the edge
configuration without listening, and the unit runs it before every start.

**Restarting `lmloop-web` stops browser runs.** They execute inside that
process. Check that no run is active first; a stopped run can be resumed.

## Add a project

```sh
~/.local/share/lmloop/current/lmloop project new ID "Label" [--harness opencode]
~/.local/share/lmloop/current/lmloop project new ID "Label" --from REPO --gate 'npm test'
```

The second form registers an existing repo. It clones the committed branch into
`site/` and leaves the original alone. `--gate` is the check that must pass before
each commit; it runs offline with `/usr`, the pinned Node and the original's
`node_modules`, and must already pass when you register. Each launch first
fast-forwards the clone from the original. A finished run stays on its own
branch in the clone; to merge it into the original, run
`git -C REPO pull --no-rebase ~/lmloop/ID/site lmloop/RUN_ID`.

If the project uses Beads, New run lists its ready beads and picking one fills
the objective. lmloop only reads them; close the bead yourself.

This creates `~/lmloop/ID/` (sandbox policy, `gate.sh`, manifest and runner
pins computed on the spot from `~/.config/lmloop/runner.conf`), an empty `site/`
repo, and a `~/lmloop/registry.json` entry. New projects run Pi; `--harness
opencode` picks OpenCode. Run it through `current` so the recorded worker argv
survives a release switch. You type the objective in the browser's New run
dialog.

`runner.conf` is `KEY=VALUE` lines with no secrets: `NODE`, `VAULT_ENV`,
`VAULT_PROFILE`, `UPSTREAM`, `MODEL`, plus `OPENCODE` for OpenCode projects and
optionally `PI_ROOT` (default `~/.local/lib/node_modules/@earendil-works/pi-coding-agent`)
and `BROWSER` (a playwright-core folder with headless Chromium in `chrome/`). Without
`BROWSER`, new projects' workers cannot click through the pages they build.

Each run keeps its worktree at `~/lmloop/ID/worktrees/RUN`. Completion leaves
the candidate on `lmloop/RUN` without moving `site/main`. Review the changes
with `git -C ~/lmloop/ID/site diff main...lmloop/RUN` and the model's findings
in the run handoff before deciding whether to merge. Stopped and failed runs
keep the same checkout for resume.

## Resume a failed run

```sh
~/.local/share/lmloop/current/lmloop --state-root ~/.local/state/lmloop resume RUN_ID --idle-secs 600
```

The browser's resume keeps the saved idle limit. Both paths check ownership and
the recorded checkpoint first. In-scope unstaged partial edits are snapshotted
and left for the fresh session to continue; staged, hidden, out-of-scope or
ambiguous work is refused, and the worktree, state and controls are left as
they were. If an archival or journal write fails, read `run.json` before
retrying. Nothing is merged or deployed.

## Worker sandbox

The engine starts each session through `lmloop runner launch`, which checks
every pinned digest in the run's copy of `cfg/runner.json`, then runs the agent
under bubblewrap:
private PID namespace (children that call `setsid()` included), no network
except a relay to the host bridge, the worktree at `/work/site`, and the per-run
plan directory at its exact host path. Progress and project-control directories
stay outside the sandbox.

New runs copy the manifest's `--config` profile into the run directory as
`runner.json`. Ordinary resumes use that copy. Older runs without a snapshot
still read the live file. When migrating a project, leave `cfg/runner.json`
intact and point `cfg/manifest.json` at `cfg/runner-pi.json` for new runs.

After switching a project to Pi, use `lmloop resume RUN_ID --pi` to continue
a failed or stopped OpenCode loop on Pi. The model, upstream, Node and Vault settings
must match. lmloop saves a separate Pi snapshot for this and later sessions,
keeps the original, and records the switch in `run_resume_requested`. Browser
Resume alone keeps the current harness. Keep both project policy files.

At 65,536 tokens in a tool turn, `context_handoff` starts a fresh session
on the same item. The 98,304-token window leaves room for a large tool result.
Handoffs count against the session limit. Two consecutive handoffs with no
new edits on the second stop for review.

Model route: worker → `lmloop runner relay` (in the sandbox) → Unix socket →
`lmloop runner bridge` (host, one endpoint) → the upstream in `runner.json`. The
worker sees only the placeholder key `synthetic`. The bridge reads the real key
from the scoped Vault helper. Losing the bridge stops the worker.

The OpenCode policy is compiled into the binary; a project's `opencode.jsonc`
must match it byte for byte. Changing that policy needs a source change.

**Trust limit.** The launcher's digest checks assume the launcher, its config
and the OS are already trusted. They cannot protect the verifier from another
process running as the same user.

## Launch rules

- A launch goes through the edge's authenticated browser session. A direct call to the backend needs its Basic auth.
- The registry and manifests are reread on review and on launch.
- `202` means the run was published. `504` means the outcome is uncertain: check the run list. Nothing retries automatically.
- STOP-NOW takes effect at once, except while a commit is being published.
- A busy checkout returns `409` (`busy`) before anything is created. The lock (`lmloop-checkout.lock` in the worktree's Git directory) is advisory: it does not stop an orphaned worker or a Git writer that never takes it.
- A registry entry with `"one_shot": true` allows a single browser launch per state root. The claim (`v1/one-shot/<project id>`) is never removed by code, even when the run fails. Look at the run's evidence before clearing it by hand.
