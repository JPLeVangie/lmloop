# lmloop

lmloop gives a coding agent one objective and checks its work. You describe the
goal in the browser. The model drafts a plan, and you approve or edit it. Fresh
agent sessions then work through the checklist one task at a time. A task is
committed only after the project's gate passes on that exact tree.

It is a single Rust binary, `lmloop`. The same binary runs the backend, the auth
edge, the sandboxed worker launcher and the project scaffolder. New projects run
[Pi](https://www.npmjs.com/package/@earendil-works/pi-coding-agent); OpenCode is
still available per project.

Gate results are exact, but nothing here is tamper-resistant against other
processes running as the same user.

Read [ETHOS.md](ETHOS.md) for the purpose of the project and
[ARCHITECTURE.md](ARCHITECTURE.md) for how a goal becomes a reviewed plan
and a candidate on its own branch.

## Commands

| Command | What it does |
|---|---|
| `lmloop web` | Backend: JSON API and browser console. Binds 127.0.0.1 only. |
| `lmloop edge` | OIDC and device-token edge in front of `web`. Binds 127.0.0.1 only. |
| `lmloop project new ID LABEL [--harness opencode]` | Create `~/lmloop/ID/` with an empty web app and register it for launch. |
| `lmloop project new ID LABEL --from REPO --gate CMD` | Register an existing Git repo. Runs work on a clone; `CMD` must pass before each commit. |
| `lmloop runner launch\|bridge\|relay` | Pinned worker launcher (bubblewrap sandbox), model bridge and in-sandbox relay. The engine calls these; you don't. |
| `lmloop tui` (or bare `lmloop`) | Terminal console: every run in one table; open, start, approve, pause, stop or resume them. Press `?` for keys. New runs use the projects in `~/lmloop/registry.json` (or `LMLOOP_LAUNCH_REGISTRY`). |
| `lmloop status RUN` / `resume RUN` / `plan-decision` | Inspect, resume or decide on a run from the shell. |
| `lmloop run --manifest`, `pilot-run`, `fixture-*`, `diagnostic-gate` | Lower-level and test entry points. |

`lmloop --help` and `lmloop <command> --help` list every flag, its `LMLOOP_*`
environment variable and the exit codes.

State lives under `--state-root` (default `$XDG_STATE_HOME/lmloop`, else
`~/.local/state/lmloop`). Directories must be 0700 and files 0600, owned by you;
symlinks are refused.

## Build and test

The toolchain sits in a user-local prefix:

```sh
export CARGO_HOME="$HOME/.local/share/lmloop-rust/cargo"
export RUSTUP_HOME="$HOME/.local/share/lmloop-rust/rustup"
export PATH="$CARGO_HOME/bin:$PATH"

cargo build --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
node --check web/app.js && node --test web/app.csrf.test.js
```

`tests/tui.rs` drives a PTY through `python3`, so the test host needs it. Nothing
else does. CI (`.gitea/workflows/ci.yml`) runs the same checks.

## Deploy

See [`deploy/README.md`](deploy/README.md): two user units, `lmloop-web` and
`lmloop-edge`, run the binary of an immutable release behind your TLS proxy.

## Where things are

| Path | Role |
|---|---|
| `src/cli.rs` | Command line and exit codes |
| `src/serial/`, `src/git.rs`, `src/gate.rs`, `src/protocol.rs` | Task lifecycle, Git snapshots and commits, gate execution, worker stream parsing (Pi and OpenCode) |
| `src/state.rs`, `src/lease.rs` | State root guards, run store, `owner.lock` |
| `src/operator.rs`, `src/web.rs`, `src/tui.rs` | Shared operator API and its two front ends |
| `src/worker.rs` | Starts and resumes runs that outlive either front end |
| `src/edge/` | OIDC (PKCE, RS256) and device-token edge |
| `src/runner/` | Launcher, bridge, relay, checkout guard, SSE progress beacon |
| `src/project/` | Launch registry and `project new` |
| `web/` | Browser console (embedded in the binary) and its design notes |
| `deploy/` | User units, `edge.env.example`, project gate template |
| `tests/` | Integration tests, including real-bwrap launcher tests and the edge suite |
| `docs/` | Design contract and failure modes |
| `android/` | Read-only Android client |

## History

The Python implementation and the Rust rewrite's build log were removed when the
Rust binary took over (bead `lm-r41`). Both are in Git:
`git show fac1d4c:rust/README.md` has the rewrite's milestone notes and evidence.
