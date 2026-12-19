#!/usr/bin/env bash
# Publish the newest release candidate: create the lightweight tag v<CalVer> on the
# candidate commit and the GitHub Release (CI only; see docs/dev/release.md, section 8).
#
# Usage: scripts/release/ci/release.sh [--dry-run]
#
# Needs git, gh (GH_TOKEN) and jq. --dry-run reads only: it ends with `would-publish`
# and the full notes (stderr and job summary).
#
# stdout: `result <word> ...` (no-candidate | would-publish vV S C | published vV S).
# exit:   0 done, or nothing to publish (no newer candidate; anomalies are warnings);
#         1 refused, inconsistent state or a failed write (F8 candidate refused, F9 v tags
#         and Releases disagree, F10 same UTC day as the last release, F13 the UTC day
#         changed, F3 the remote changed or a request failed); 2 bad arguments,
#         environment or a failed query.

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
      rel_err "unknown argument: $1 (usage: release.sh [--dry-run])"
      exit 2
      ;;
  esac
done

rel_check_origin || exit 2
export GH_REPO=$REL_REPO
# V is decided once, by the first read of the real clock, before anything is fetched.
now=$(rel_now_epoch) || exit 2
V=$(rel_calver_of "$now") || exit 2
rel_fetch_main || exit 2
rel_state || exit 2

no_candidate() {
  local n
  for n in "${ST_UNPUB[@]}"; do rel_summary "warning: the tag $n has no Release (manual fix F9)"; done
  for n in "${ST_DRAFTS[@]}"; do rel_summary "warning: the draft Release $n exists (manual fix F9)"; done
  for n in "${ST_TAGLESS[@]}"; do rel_summary "warning: the published Release $n has no tag (manual fix F9)"; done
  rel_summary 'No candidate: nothing to publish'
  rel_result no-candidate
  exit 0
}

# ---- the candidate: the newest name only
listing=$(git ls-remote --refs origin 'refs/tags/candidate/*') || { rel_err 'listing the candidate tags failed'; exit 2; }
names=()
while IFS=$'\t' read -r _ ref; do
  [[ $ref == refs/tags/candidate/* ]] && names+=("${ref#refs/tags/}")
done <<<"$listing"
((${#names[@]} > 0)) || no_candidate
for n in "${names[@]}"; do
  [[ $n =~ ^candidate/[0-9]{8}T[0-9]{6}Z$ ]] || { rel_fix F8 "the candidate tag name $n is malformed"; exit 1; }
done
C=$(printf '%s\n' "${names[@]}" | sort | tail -n 1)
rr=$(rel_remote_ref "$C"); rc=$?
case $rc in
  0) ;;
  2) rel_err "querying $C failed"; exit 2 ;;
  *) rel_fix F8 "the candidate $C is not an annotated tag"; exit 1 ;;
esac
read -r O1 S1 <<<"$rr"

if [[ -n $ST_L ]]; then
  if git merge-base --is-ancestor "$S1" "$ST_LSHA" 2>/dev/null; then no_candidate; fi
fi
if ((${#ST_DRAFTS[@]} > 0 || ${#ST_TAGLESS[@]} > 0)); then
  rel_fix F9 "a draft Release or a published Release without a tag exists: ${ST_DRAFTS[*]} ${ST_TAGLESS[*]}"
  exit 1
fi
rel_on_main "$S1" || { rel_fix F8 "the candidate commit $S1 is not on origin/main"; exit 1; }
rel_ci_ok "$S1"; rc=$?
case $rc in
  0) ;;
  1) rel_fix F8 "ci and nix-build did not both succeed for $S1"; exit 1 ;;
  *) exit 2 ;;
esac
v2=$(rel_validate_tag "$C" "$S1" candidate); rc=$?
case $rc in
  0) ;;
  1) rel_fix F8 "the candidate $C was refused by the trust check"; exit 1 ;;
  *) exit 2 ;;
esac
read -r O2 _ <<<"$v2"
if [[ $O2 != "$O1" ]]; then
  rel_fix F3 "the candidate $C changed while it was checked ($O1 -> $O2)"
  exit 1
fi

reuse=false
if ((${#ST_UNPUB[@]} > 0)); then
  if [[ ${#ST_UNPUB[@]} -ne 1 || ${ST_UNPUB[0]} != "v$V" || ${ST_TAG[v$V]} != "$S1" ]]; then
    rel_fix F9 "v tags without a Release: ${ST_UNPUB[*]} (only v$V on $S1 may be unpublished)"
    exit 1
  fi
  reuse=true
fi
if [[ -n $ST_L ]]; then
  git merge-base --is-ancestor "$ST_LSHA" "$S1" 2>/dev/null ||
    { rel_fix F8 "the candidate commit $S1 does not descend from v$ST_L ($ST_LSHA)"; exit 1; }
  [[ $(rel_calver_cmp "$V" "$ST_L") == 1 ]] ||
    { rel_fix F10 "v$ST_L was released on or after the UTC day $V; run again on a later day"; exit 1; }
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/release.XXXXXXXX") || exit 2
trap 'rm -rf -- "$tmp"' EXIT
rel_notes "$V" "$S1" "$ST_L" "$ST_LSHA" >"$tmp/notes" || { rel_err 'building the notes failed'; exit 2; }
if [[ $dry == true ]]; then
  rel_summary "$(<"$tmp/notes")"
  rel_result would-publish "v$V" "$S1" "$C"
  exit 0
fi

# ---- writes
rr=$(rel_remote_ref "$C"); rc=$?
[[ $rc == 2 ]] && exit 2
if [[ $rc != 0 || $rr != "$O1 $S1" ]]; then
  rel_fix F3 "the candidate $C changed before the tag was created"
  exit 1
fi
if [[ $reuse == false ]]; then
  now=$(rel_now_epoch) || exit 2
  [[ $(rel_calver_of "$now") == "$V" ]] ||
    { rel_fix F13 "the UTC day changed (it was $V); nothing was written, run again"; exit 1; }
  if ! gh api -X POST "repos/$REL_REPO/git/refs" -f "ref=refs/tags/v$V" -f "sha=$S1" >/dev/null; then
    rr=$(rel_remote_ref "v$V"); rc=$?
    if [[ $rc != 3 || $rr != "$S1" ]]; then
      rel_fix F3 "creating the tag v$V failed"
      exit 1
    fi
  fi
fi
rr=$(rel_remote_ref "v$V"); rc=$?
case $rc in
  3) [[ $rr == "$S1" ]] || { rel_fix F9 "the tag v$V does not point to $S1"; exit 1; } ;;
  2) exit 2 ;;
  *) rel_fix F9 "the tag v$V is not a lightweight tag on $S1"; exit 1 ;;
esac
now=$(rel_now_epoch) || exit 2
[[ $(rel_calver_of "$now") == "$V" ]] ||
  { rel_fix F13 "the UTC day changed (it was $V) after the tag v$V was created; the tag is unpublished"; exit 1; }
release_published() { # the Release of the tag v<V> exists and is not a draft
  local json
  json=$(gh api "repos/$REL_REPO/releases/tags/v$V") || return 1
  printf '%s' "$json" | jq -e '.draft == false' >/dev/null
}
if ! gh release create "v$V" --verify-tag --title "evorch $V" --notes-file "$tmp/notes" >/dev/null; then
  release_published ||
    { rel_fix F3 "creating the Release v$V failed (run again on the same UTC day; see F13 otherwise)"; exit 1; }
fi
rr=$(rel_remote_ref "v$V"); rc=$?
if [[ $rc != 3 || $rr != "$S1" ]]; then
  rel_fix F9 "after the Release the tag v$V does not point to $S1"
  exit 1
fi
release_published || { rel_fix F9 "the Release v$V is not published"; exit 1; }
rel_result published "v$V" "$S1"
