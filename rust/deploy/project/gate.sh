#!/bin/sh
# Built-in lmloop gate for an offline vanilla-JS app in app/. `lmloop project new` pins a copy per
# project with @NODE@ filled in. It checks only what exists, so a scaffold-only item passes;
# tests run whenever app/test/*.test.mjs exist (the loop prompt asks for them).
set -eu
N=@NODE@
cd app
[ ! -e manifest.json ] || "$N" -e 'JSON.parse(require("fs").readFileSync("manifest.json","utf8"))'
find . \( -name '*.js' -o -name '*.mjs' \) -print0 | xargs -0 -r -n 1 "$N" --check
if grep -rIoE 'https?://[^"'"'"' )>]+' . | grep -v 'www.w3.org'; then echo 'external URL found' >&2; exit 1; fi
ls test/*.test.mjs >/dev/null 2>&1 || exit 0
# Model-written tests run sandboxed: no network, read-only system, only the app dir writable.
exec /usr/bin/bwrap --die-with-parent --unshare-all --new-session --clearenv --setenv PATH /usr/bin \
  --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib64 /lib64 --symlink usr/bin /bin \
  --ro-bind "${N%/bin/node}" "${N%/bin/node}" --proc /proc --dev /dev --tmpfs /tmp \
  --bind "$PWD" /w --chdir /w "$N" --test test/*.test.mjs
