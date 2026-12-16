#!/bin/sh
# Scaffold a new lmloop project by copying an existing one's runner, sandbox policy,
# gate and manifest, and add it to the web server's --launch-registry file.
# Usage: new-project.sh NEW_ID "Label" FROM_ID REGISTRY [ROOT]
# ROOT defaults to ~/.local/share/lmloop-rust/projects. Review cfg/manifest.json
# afterwards: its loop.prompt is copied verbatim from FROM_ID. Restart
# lmloop-rust-web to pick up the registry change.
set -eu
[ $# -ge 4 ] || { echo "usage: $0 NEW_ID LABEL FROM_ID REGISTRY [ROOT]" >&2; exit 2; }
ID=$1 LABEL=$2 FROM=$3 REG=$4 ROOT=${5:-$HOME/.local/share/lmloop-rust/projects}
case $ID in *[!a-z0-9-]*|'') echo "NEW_ID must be [a-z0-9-]+" >&2; exit 2;; esac
SRC=$ROOT/$FROM DST=$ROOT/$ID
[ -d "$SRC/cfg" ] || { echo "no project at $SRC" >&2; exit 2; }
[ ! -e "$DST" ] || { echo "$DST already exists" >&2; exit 2; }
umask 077
mkdir -p "$DST/cfg" "$DST/pin" "$DST/plans" "$DST/prog" "$DST/project" "$DST/worktrees" "$DST/site/app"
sed "s#$SRC/#$DST/#g" "$SRC/cfg/manifest.json" > "$DST/cfg/manifest.json"
cp "$SRC/cfg/runner.json" "$DST/cfg/"
cp "$SRC/project/opencode.jsonc" "$DST/project/"   # pinned by sha256 in runner.json
printf '%s\n' "$DST/site" > "$DST/project/approved_base"
printf '%s\n' "$DST/worktrees" > "$DST/project/approved_wt_root"
cp "$SRC/pin/gate.sh" "$DST/pin/" && chmod 500 "$DST/pin/gate.sh" && chmod 500 "$DST/pin"
printf '# %s\n\nThe app lives in app/. Built by lmloop.\n' "$LABEL" > "$DST/site/README.md"
echo "Empty. Build the app here." > "$DST/site/app/README.md"
git -C "$DST/site" init -q -b main
git -C "$DST/site" add -A
git -C "$DST/site" -c user.name=lmloop -c user.email=lmloop@local commit -qm "Empty baseline"
python3 - "$REG" "$ID" "$LABEL" "$DST/cfg/manifest.json" <<'EOF'
import json, os, sys
path, pid, label, manifest = sys.argv[1:]
reg = json.load(open(path)) if os.path.exists(path) else {"registry_version": 1, "projects": []}
if any(p["id"] == pid for p in reg["projects"]):
    sys.exit(f"{pid} is already registered in {path}")
reg["projects"].append({"id": pid, "label": label, "manifest": manifest})
tmp = path + ".tmp"
with open(tmp, "w") as f:
    json.dump(reg, f, indent=1)
    f.write("\n")
os.replace(tmp, path)
EOF
echo "created $DST; registered in $REG"
