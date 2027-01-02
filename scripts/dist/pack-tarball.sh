#!/usr/bin/env bash
# Archive a tree of scripts/dist/build-tree.sh as <outdir>/<tree name>.tar.gz. Its path is the
# only line on stdout. SOURCE_DATE_EPOCH (the commit time of S) dates every entry.
#
# Usage: scripts/dist/pack-tarball.sh <tree> <outdir>
set -euo pipefail
tree=${1:?usage: pack-tarball.sh <tree> <outdir>}
out=${2:?usage: pack-tarball.sh <tree> <outdir>}
: "${SOURCE_DATE_EPOCH:?}"
[[ -x $tree/AppRun ]] || { echo "pack-tarball: $tree is not a tree" >&2; exit 1; }
mkdir -p "$out"
archive=$(cd "$out" && pwd -P)/$(basename "$tree").tar.gz
tar --owner=0 --group=0 --numeric-owner --sort=name --mtime="@$SOURCE_DATE_EPOCH" \
  -C "$(dirname "$tree")" -czf "$archive" "$(basename "$tree")"
printf '%s\n' "$archive"
