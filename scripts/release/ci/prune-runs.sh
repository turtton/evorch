#!/usr/bin/env bash
# Delete the run/<SHA> tags whose verified built-at is older than 56 days (CI only; see
# docs/dev/release.md, section 8). Candidate and v tags are never touched.
#
# Usage: scripts/release/ci/prune-runs.sh [--dry-run]
#
# Needs git (write access to tags for the real run), gh and jq. A tag that fails the
# trust check (rel_validate_tag run/S S run) is kept with a warning. The deletion is one
# push whose refspecs are only `:refs/tags/run/<S>`, each guarded by a lease on the
# verified object, so a tag that changed meanwhile is not deleted.
#
# stdout: `result prune <deleted>` | `result would-delete <n>`.
# exit:   0 done (also when nothing was due); 1 a tag that was due is still there (F3);
#         2 bad arguments, environment or a failed query (nothing is deleted then).

set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/release/ci/ci-lib.sh
source "$here/ci-lib.sh"

dry=false
while (($# > 0)); do
  case $1 in
    --dry-run)
      dry=true
      shift
      ;;
    *)
      rel_err "unknown argument: $1 (usage: prune-runs.sh [--dry-run])"
      exit 2
      ;;
  esac
done

rel_check_origin || exit 2
export GH_REPO=$REL_REPO
KEEP_SECONDS=$((56 * 86400))
now=$(rel_now_epoch) || exit 2
listing=$(git ls-remote --refs origin 'refs/tags/run/*') || { rel_err 'listing the run tags failed'; exit 2; }

sha=()
oid=()
while IFS=$'\t' read -r -u 3 _ ref; do
  [[ $ref =~ ^refs/tags/run/([0-9a-f]{40})$ ]] || continue
  s=${BASH_REMATCH[1]}
  v=$(rel_validate_tag "run/$s" "$s" run); rc=$?
  case $rc in
    0) ;;
    1)
      rel_summary "warning: run/$s was not accepted by the trust check and is kept"
      continue
      ;;
    *) exit 2 ;;
  esac
  read -r o built_ts <<<"$v"
  built=$(rel_ts_epoch "$built_ts") || exit 2
  if ((built < now - KEEP_SECONDS)); then
    sha+=("$s")
    oid+=("$o")
  fi
done 3<<<"$listing"

if ((${#sha[@]} == 0)); then
  rel_result prune 0
  exit 0
fi
if [[ $dry == true ]]; then
  for i in "${!sha[@]}"; do rel_summary "would-delete run/${sha[i]} ${oid[i]}"; done
  rel_result would-delete "${#sha[@]}"
  exit 0
fi

lease=()
del=()
for i in "${!sha[@]}"; do
  lease+=("--force-with-lease=refs/tags/run/${sha[i]}:${oid[i]}")
  del+=(":refs/tags/run/${sha[i]}")
done
git push --no-follow-tags "${lease[@]}" origin "${del[@]}" >&2
# The answer of push is not trusted: the remote is asked again, per tag.
deleted=0
failed=0
for i in "${!sha[@]}"; do
  rr=$(rel_remote_ref "run/${sha[i]}"); rc=$?
  case $rc in
    1) deleted=$((deleted + 1)) ;;
    0 | 3)
      if [[ $rc == 0 && ${rr%% *} == "${oid[i]}" ]]; then
        rel_fix F3 "run/${sha[i]} is still on the remote"
        failed=1
      else
        rel_summary "warning: run/${sha[i]} changed during the deletion and is kept"
      fi
      ;;
    *)
      rel_err "querying run/${sha[i]} after the deletion failed"
      exit 2
      ;;
  esac
done
((failed == 0)) || exit 1
rel_result prune "$deleted"
