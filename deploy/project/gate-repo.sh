#!/bin/sh
# lmloop gate for an existing repo. `lmloop project new --from` pins a copy per project with the
# quoted @VALUES@ filled in. The command runs offline on a scratch copy, so caches and build
# output never change the export that gets committed.
# ponytail: tools come from /usr, the pinned Node and the source repo's node_modules; bind more
# here when a project needs another toolchain (cargo, a Python venv).
set -eu
N=@NODE@
DEPS=@SOURCE@/node_modules
set --
# Node looks in every parent directory, so /node_modules serves /w without touching the copy.
[ ! -d "$DEPS" ] || set -- --ro-bind "$DEPS" /node_modules
exec /usr/bin/bwrap --die-with-parent --unshare-all --new-session --clearenv \
  --setenv PATH "${N%/node}:/node_modules/.bin:/usr/bin" --setenv HOME /tmp \
  --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib64 /lib64 --symlink usr/bin /bin \
  --ro-bind "${N%/bin/node}" "${N%/bin/node}" --proc /proc --dev /dev --tmpfs /tmp --tmpfs /w \
  --ro-bind "$PWD" /src "$@" --chdir /w \
  /bin/sh -c 'cp -a /src/. /w/ && exec /bin/sh -c "$1"' gate @CMD@
