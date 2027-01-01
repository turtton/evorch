#!/usr/bin/env bash
# Build one commit of main with Nix on this host and publish the signed tag run/<SHA>.
#
# Usage: scripts/release/build-and-tag.sh [--rev REV] [--print-evorch]
#        (REV defaults to origin/main; --print-evorch builds and prints #evorch after
#        the tag step succeeds, including when the tag already exists)
#
# The #default build is linked at ./result in the repository root (a nix GC root).
# When the run tag already exists, nothing is built by default and the link is not
# touched; --print-evorch still builds #evorch without changing the link.
#
# Run it from a terminal of the host, by the person who owns the signing key: it
# needs the nix daemon, the signing key, an authenticated `gh` and the network. Not
# from a sandbox or an agent. Needs git, nix, gh and jq.
#
# stdout: `sha <S>`, `out <store path>` (only when the tag was created), and
#         `created run/<S>` or `exists run/<S>`; with --print-evorch, one additional
#         `evorch <store path>` line.
# exit:   0 the tag is on the remote and accepted (created: the accepted object is the
#         one signed by this run); 1 refused, inconsistent state or failure (nothing
#         is written, except the local object this run created and deletes again; a
#         tag that failed verification after the push stays on the remote, F2; a
#         tag replaced right after the push is left as it is, F7). A #evorch build
#         failure also exits 1 after the tag step has succeeded; the accepted tag is
#         left in place. 2 bad arguments, environment or query failure.

set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/release/lib.sh
source "$here/lib.sh"

rev=refs/remotes/origin/main
print_evorch=false
while (($# > 0)); do
  case $1 in
    --rev)
      (($# >= 2)) || { rel_err '--rev needs a value'; exit 2; }
      rev=$2
      shift 2
      ;;
    --print-evorch)
      print_evorch=true
      shift
      ;;
    *)
      rel_err "unknown argument: $1 (usage: build-and-tag.sh [--rev REV] [--print-evorch])"
      exit 2
      ;;
  esac
done

rel_check_origin || exit 2
rel_check_signer || exit 2
root=$(git rev-parse --show-toplevel) || exit 2
rel_fetch_main || exit 2
s=$(rel_resolve_rev "$rev") || exit 2
if ! rel_on_main "$s"; then
  rel_err "$s is not reachable from origin/main"
  exit 1
fi
name="run/$s"
evorch_out=

build_evorch() {
  if ! evorch_out=$(nix build --no-link --print-out-paths "github:turtton/evorch/$s#evorch"); then
    rel_err "#evorch build failed after the tag step succeeded for $name; the accepted tag is left in place"
    return 1
  fi
  if [[ $evorch_out == *$'\n'* || ! $evorch_out =~ ^/nix/store/[^[:space:]]+$ ]]; then
    rel_err "#evorch build did not print exactly one store path after the tag step succeeded for $name; the accepted tag is left in place"
    return 1
  fi
}

# What is already there. 10: nothing, build; 0: accepted (exists); 1, 2: stop.
check_existing() {
  local rr rc v
  rr=$(rel_remote_ref "$name"); rc=$?
  case $rc in
    0)
      v=$(rel_validate_tag "$name" "$s" run); rc=$?
      case $rc in
        0) ;;
        1) rel_fix F2 "the remote tag $name was refused by the trust check"; return 1 ;;
        *) rel_fix F3 "the trust check of $name could not be completed"; return 2 ;;
      esac
      read -r remote_oid _ <<<"$v"
      if local_oid=$(git rev-parse -q --verify "refs/tags/$name"); then
        if [[ $local_oid != "$remote_oid" ]]; then
          rel_fix F1 "the local tag $name differs from the accepted remote tag"
          return 1
        fi
      fi
      return 0
      ;;
    3) rel_fix F2 "the remote tag $name is not an annotated tag"; return 1 ;;
    1)
      if git rev-parse -q --verify "refs/tags/$name" >/dev/null; then
        rel_fix F1 "the local tag $name exists but the remote has none"
        return 1
      fi
      return 10
      ;;
    *) rel_fix F3 "querying the remote tag $name failed"; return 2 ;;
  esac
}

check_existing; rc=$?
case $rc in
  0)
    if [[ $print_evorch == true ]]; then
      build_evorch || exit 1
    fi
    printf 'sha %s\nexists %s\n' "$s" "$name"
    if [[ $print_evorch == true ]]; then
      printf 'evorch %s\n' "$evorch_out"
    fi
    exit 0
    ;;
  10) ;;
  *) exit "$rc" ;;
esac

if ! out=$(nix build "github:turtton/evorch/$s#default" --out-link "$root/result" --print-out-paths); then
  rel_err 'nix build failed'
  exit 1
fi
if [[ $out == *$'\n'* || ! $out =~ ^/nix/store/[^[:space:]]+$ ]]; then
  rel_err 'nix build did not print exactly one store path'
  exit 1
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/build-and-tag.XXXXXXXX") || exit 2
trap 'rm -rf -- "$tmp"' EXIT
e=$(rel_now_epoch) || exit 1
ts=$(rel_ts "$e") || exit 1
printf 'evorch run\nsha %s\nbuilt-at %s\nout %s\n' "$s" "$ts" "$out" >"$tmp/msg"

rel_sign_push "$name" "$s" "$tmp/msg" "$e"; rc=$?
case $rc in
  0) ;;
  3)
    check_existing; rc=$?
    case $rc in
      0)
        if [[ $print_evorch == true ]]; then
          build_evorch || exit 1
        fi
        printf 'sha %s\nexists %s\n' "$s" "$name"
        if [[ $print_evorch == true ]]; then
          printf 'evorch %s\n' "$evorch_out"
        fi
        exit 0
        ;;
      10) exit 1 ;;
      *) exit "$rc" ;;
    esac
    ;;
  *) exit 1 ;;
esac

own=$REL_SIGNED_OID
v=$(rel_validate_tag "$name" "$s" run); rc=$?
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
if [[ $print_evorch == true ]]; then
  build_evorch || exit 1
fi
printf 'sha %s\nout %s\ncreated %s\n' "$s" "$out" "$name"
if [[ $print_evorch == true ]]; then
  printf 'evorch %s\n' "$evorch_out"
fi
