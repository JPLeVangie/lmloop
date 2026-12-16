#!/bin/sh
# Create an lmloop project from the templates built into this release; nothing is copied from
# another project. Usage: new-project.sh ID "Label" [ROOT]   (ROOT defaults to ~/lmloop)
#   ROOT/registry.json      web --launch-registry (restart lmloop-rust-web after adding)
#   ROOT/ID/site            the project's Git repo; finished runs land on main
#   ROOT/ID/worktrees/RUN   one worktree per run, removed when the run lands
#   ROOT/ID/{cfg,pin,project,plans,prog}  manifest+runner, gate, sandbox policy, run notes
# Host tool paths come from ~/.config/lmloop-rust/runner.conf; every digest is computed here.
set -eu
[ $# -ge 2 ] || { echo "usage: $0 ID LABEL [ROOT]" >&2; exit 2; }
ID=$1 LABEL=$2 ROOT=${3:-$HOME/lmloop}
case $ID in *[!a-z0-9-]*|''|-*) echo "ID must be [a-z0-9-]+" >&2; exit 2;; esac
HERE=$(cd "$(dirname "$0")" && pwd -P)   # the release, resolved through ~/lmloop-rust/current
DST=$ROOT/$ID REG=$ROOT/registry.json
[ ! -e "$DST" ] || { echo "$DST already exists" >&2; exit 2; }
. "$HOME/.config/lmloop-rust/runner.conf"
umask 077
mkdir -p "$ROOT" && chmod 700 "$ROOT"
mkdir -p "$DST/cfg" "$DST/pin" "$DST/plans" "$DST/prog" "$DST/project" "$DST/worktrees" "$DST/site/app"
cp "$HERE/runner/opencode.json" "$DST/project/opencode.jsonc"
printf '%s\n' "$DST/site" > "$DST/project/approved_base"
printf '%s\n' "$DST/worktrees" > "$DST/project/approved_wt_root"
sed "s#@NODE@#$NODE#" "$HERE/project/gate.sh" > "$DST/pin/gate.sh"
chmod 500 "$DST/pin/gate.sh" "$DST/pin"
printf '# %s\n\nThe app lives in app/. Built by lmloop.\n' "$LABEL" > "$DST/site/README.md"
echo "Empty. Build the app here." > "$DST/site/app/README.md"
git -C "$DST/site" init -q -b main
git -C "$DST/site" add -A
git -C "$DST/site" -c user.name=lmloop -c user.email=lmloop@local commit -qm "Empty baseline"
OPENCODE=$OPENCODE NODE=$NODE UPSTREAM=$UPSTREAM MODEL=$MODEL VAULT_ENV=$VAULT_ENV \
VAULT_PROFILE=$VAULT_PROFILE python3 - "$HERE" "$DST" "$REG" "$ID" "$LABEL" <<'EOF'
import hashlib, json, os, sys
here, dst, reg_path, pid, label = sys.argv[1:]
e = os.environ
sha = lambda p: hashlib.sha256(open(p, "rb").read()).hexdigest()
r = f"{here}/runner"
def write(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f, indent=1)
        f.write("\n")
    os.replace(tmp, path)
write(f"{dst}/cfg/runner.json", {
    "opencode": e["OPENCODE"], "node": e["NODE"], "vault_env": e["VAULT_ENV"],
    "upstream": e["UPSTREAM"], "model": e["MODEL"], "vault_profile": e["VAULT_PROFILE"],
    "sha256": {
        "opencode": sha(e["OPENCODE"]), "node": sha(e["NODE"]), "vault_env": sha(e["VAULT_ENV"]),
        "sse_progress": sha(f"{here}/../tools/sse_progress.py"),
        "bridge": sha(f"{r}/bridge.py"), "relay": sha(f"{r}/relay.py"), "guard": sha(f"{r}/guard.py"),
        "pdeath": sha(f"{r}/pdeath.py"), "passwd": sha(f"{r}/passwd"), "group": sha(f"{r}/group"),
        "opencode_config": sha(f"{r}/opencode.json"),
    },
})
write(f"{dst}/cfg/manifest.json", {
    "manifest_version": 1,
    "repo": f"{dst}/site",
    "objective": "Set from the browser at launch.",
    "worktree": {"root": f"{dst}/worktrees", "branch_prefix": "lmloop"},
    "worker": {
        "argv": [f"{r}/launcher.py", "--config", f"{dst}/cfg/runner.json", "--project-dir",
                 f"{dst}/project", "--progress-file", "{progress_file}", "--plan-file",
                 "{plan_file}", "--findings-file", "{findings_file}"],
        "timeout_secs": 3600,
        "watchdog": {"progress_file": f"{dst}/prog/{{run_id}}", "startup_secs": 300, "idle_secs": 600},
    },
    "gate": {"argv": [f"{dst}/pin/gate.sh"], "timeout_secs": 180},
    "plan": {"dir": f"{dst}/plans"},
    # ponytail: one built-in profile (offline vanilla-JS PWA); add a --kind flag when a project needs another stack.
    "loop": {
        "max_sessions": 24,
        "prompt": "You are working in /work/site. Build and edit ONLY inside app/: an offline, dependency-free vanilla HTML/CSS/ES-module PWA (no build step, no npm, no external URLs or CDNs). Required by the end: app/index.html, app/manifest.json, app/sw.js (cache every asset; bump the cache name when assets change), and node:test tests in app/test/*.test.mjs for the pure logic. Keep modules small (JS <= 500 lines, CSS <= 600). When a file must end with exact bytes, write it with a shell command. Before finishing a session, use the shell tool to run: cd app && find . -name '*.js' -o -name '*.mjs' | xargs -r -n 1 node --check, then (once app/test/*.test.mjs exist) node --test test/*.test.mjs, and fix failures. When writing review.json, check it before finishing: 3-5 decisions, each <= 160 bytes; approach and exclusions each <= 240 bytes.",
        "scopes": ["app"],
    },
})
reg = json.load(open(reg_path)) if os.path.exists(reg_path) else {"registry_version": 1, "projects": []}
if any(p["id"] == pid for p in reg["projects"]):
    sys.exit(f"{pid} is already registered in {reg_path}")
reg["projects"].append({"id": pid, "label": label, "manifest": f"{dst}/cfg/manifest.json"})
write(reg_path, reg)
EOF
echo "created $DST; registered in $REG (restart lmloop-rust-web)"
