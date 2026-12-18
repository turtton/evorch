#!/usr/bin/env bash
# pre-push job of lefthook.yml. git feeds one line per pushed ref on stdin:
#   <local ref> <local oid> <remote ref> <remote oid>
# A push of tags only (at least one line, every remote ref under refs/tags/) skips the
# workspace clippy: creating or deleting a tag changes no code. Anything else, an empty
# stdin included (an up-to-date push), runs the same clippy as before.
set -uo pipefail

lines=0
only_tags=true
while read -r _ _ remote_ref _ || [[ -n ${remote_ref:-} ]]; do
  lines=$((lines + 1))
  [[ ${remote_ref:-} == refs/tags/* ]] || only_tags=false
  remote_ref=''
done

if ((lines > 0)) && [[ $only_tags == true ]]; then
  exit 0
fi
exec cargo clippy --workspace --all-targets -- -D warnings
