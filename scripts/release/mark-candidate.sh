#!/usr/bin/env bash
# Mark a commit that has been used for at least 24 hours as a release candidate:
# publish the signed tag candidate/<TS> for a commit that has an accepted run tag.
#
# Usage: scripts/release/mark-candidate.sh --rev REV [--yes]
#
# Run it from a terminal of the host, by the person who owns the signing key (not from
# a sandbox or an agent). Check that `ci` and `nix-build` succeeded for the commit
# before marking it. Needs git, gh and jq.
#
# stdout: `created candidate/<TS>` and nothing else (the commit, its subject and the run
#         time shown for the confirmation, and all other messages, go to stderr).
# exit:   0 the candidate is on the remote and the accepted object is the one this run
#         signed; 1 refused, inconsistent state or failure (nothing written except the
#         local object this run created and deletes again; F2/F7 as in
#         build-and-tag.sh); 2 bad arguments, environment or query failure.

set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/release/lib.sh
source "$here/lib.sh"

rev=''
yes=false
while (($# > 0)); do
  case $1 in
    --rev)
      (($# >= 2)) || { rel_err '--rev needs a value'; exit 2; }
      rev=$2
      shift 2
      ;;
    --yes)
      yes=true
      shift
      ;;
    *)
      rel_err "unknown argument: $1 (usage: mark-candidate.sh --rev REV [--yes])"
      exit 2
      ;;
  esac
done
[[ -n $rev ]] || { rel_err '--rev is required (usage: mark-candidate.sh --rev REV [--yes])'; exit 2; }

rel_check_origin || exit 2
rel_check_signer || exit 2
rel_fetch_main || exit 2
s=$(rel_resolve_rev "$rev") || exit 2
if ! rel_on_main "$s"; then
  rel_err "$s is not reachable from origin/main"
  exit 1
fi

v=$(rel_validate_tag "run/$s" "$s" run); rc=$?
case $rc in
  0) ;;
  1) rel_err "there is no accepted run tag run/$s (a built-at in the future is refused too: see F5, check the clock)"; exit 1 ;;
  *) rel_fix F3 "the trust check of run/$s could not be completed"; exit 2 ;;
esac
read -r _ built_ts <<<"$v"
built=$(rel_ts_epoch "$built_ts") || exit 1

now=$(rel_now_epoch) || exit 1
if ((built > now || now < built + REL_SOAK_SECONDS)); then
  rel_fix F5 "run/$s is not at least 24 hours old (built-at $built_ts)"
  exit 1
fi
name="candidate/$(rel_ts "$now")"
if git rev-parse -q --verify "refs/tags/$name" >/dev/null; then
  rel_fix F6 "the local tag $name already exists"
  exit 1
fi

printf 'commit  %s\nsubject %s\nbuilt-at %s (%d hours ago)\nnew tag %s\n' \
  "$s" "$(git log -1 --format=%s "$s")" "$built_ts" $(((now - built) / 3600)) "$name" >&2
if [[ $yes != true ]]; then
  printf 'Mark this commit as a release candidate? [y/N] ' >&2
  read -r answer || answer=''
  case $answer in
    y | Y | yes | YES) ;;
    *) rel_err 'not confirmed'; exit 1 ;;
  esac
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/mark-candidate.XXXXXXXX") || exit 2
trap 'rm -rf -- "$tmp"' EXIT
printf 'evorch candidate\nsha %s\nbuilt-at %s\n' "$s" "$built_ts" >"$tmp/msg"

rel_sign_push "$name" "$s" "$tmp/msg" "$now"; rc=$?
case $rc in
  0) ;;
  3) rel_fix F6 "the remote already has a tag $name"; exit 1 ;;
  *) exit 1 ;;
esac

own=$REL_SIGNED_OID
v=$(rel_validate_tag "$name" "$s" candidate); rc=$?
case $rc in
  0) ;;
  1) rel_fix F2 "the pushed tag $name was refused by the trust check; it stays on the remote"; exit 1 ;;
  *) rel_fix F3 "the trust check of the pushed tag $name could not be completed"; exit 2 ;;
esac
read -r accepted _ <<<"$v"
if [[ $accepted != "$own" ]]; then
  rel_fix F7 "the remote tag $name is not the object this run signed ($own); nothing was changed"
  exit 1
fi
printf 'created %s\n' "$name"
