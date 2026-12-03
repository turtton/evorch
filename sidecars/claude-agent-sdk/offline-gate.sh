#!/bin/sh
# Test launcher only. No package acquisition or production sandbox here.
set -eu
umask 077
test "$#" -ge 5
packages=$(realpath "$1")
node=$(realpath "$2")
ip=$(realpath "$3")
loader=$(realpath "$4")
shift 4
test -f "$packages/sdk/sdk.mjs"
test -x "$packages/native/claude"
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
scratch=$(mktemp -d "${TMPDIR:?}/mcp-offline.XXXXXXXX")
trap 'rm -r -- "$scratch"' EXIT
mkdir "$scratch/home" "$scratch/config" "$scratch/work" "$scratch/tmp"
shell=$(realpath "$(command -v sh)")

bwrap --unshare-user --unshare-net --unshare-pid --unshare-ipc --unshare-uts \
    --die-with-parent --new-session \
    --ro-bind /nix/store /nix/store --proc /proc --dev /dev \
    --tmpfs /tmp --dir /home --dir /root --dir /run --dir /etc \
    --ro-bind "$loader" /lib64/ld-linux-x86-64.so.2 \
    --symlink "$shell" /bin/sh \
    --ro-bind "$packages" /packages \
    --ro-bind "$here/offline-gate.mjs" /offline-gate.mjs \
    --bind "$scratch" /scratch \
    --chdir /scratch/work --clearenv \
    --setenv PATH "${ip%/*}" --setenv HOME /scratch/home \
    --setenv CLAUDE_CONFIG_DIR /scratch/config \
    --setenv TMPDIR /scratch/tmp --setenv LANG C.UTF-8 \
    --setenv GATE_CLI_LIBRARY_PATH "${loader%/*}" \
    -- "$node" /offline-gate.mjs "$ip" "$@"
