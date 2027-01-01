#!/usr/bin/env bash
# Tests of scripts/release/build-and-tag.sh (B1-B16) against a bare remote, temporary
# keys and stubs of nix, gh and date. No network, no real nix build.
# shellcheck disable=SC2154 # rc, out and err are set by fx_in_work
set -uo pipefail
# shellcheck source=scripts/tests/release_ops_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_fixture.sh"
fx_init

build() { fx_script build-and-tag.sh "$@"; }
nix_calls() { fx_count_calls 'nix '; }
push_calls() { fx_count_calls 'git push'; }
NOWTS=$(fx_ts "$FX_NOW")
BTS=$(fx_ts "$FX_BUILT")
STORE=/nix/store/0123456789abcdfghijklmnpqrsvwxyz-evorch
EVORCH_STORE=/nix/store/abcdefghijklmnopqrstuvwxyz0123456789abcd-evorch
no_sign() { GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=gpg.program GIT_CONFIG_VALUE_0=false "$@"; }

# A tag object another party created (reachable under refs/spare, not yet a tag).
spare() { # <email> -> FX_OID
  fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT" "$1" refs/spare/other
}
# Replace the remote tag $1 by the object $2, as a push of another clone would.
nix_hook_set() { # <ref> <oid>
  printf '#!/bin/sh\nexec "%s" --git-dir="%s" update-ref %s %s\n' "$FX_REAL_GIT" "$FX_BARE" "$1" "$2" >"$FX_WORK/nixhook.sh"
  chmod +x "$FX_WORK/nixhook.sh"
  export NIX_HOOK=$FX_WORK/nixhook.sh
}

# ---- B1: the normal run (also P1, P2)
fx_reset
msg=$(fx_run_msg "$FX_FIRST" "$BTS")
fx_local_tag unpushed-tag "$FX_FIRST" "$msg" "$FX_BUILT"
build
eq 'B1 rc' "$rc" 0
eq 'B1 stdout' "$out" "sha $FX_S
out $STORE
created run/$FX_S"
eq 'B1 nix arguments' "$(grep '^nix ' "$FX_CALLS")" "nix build github:turtton/evorch/$FX_S#default --out-link $("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse --show-toplevel)/result --print-out-paths"
o=$(fx_remote_oid "run/$FX_S")
eq 'B1 the local tag is the remote tag' "$(fx_local_oid "run/$FX_S")" "$o"
raw=$("$FX_REAL_GIT" -C "$FX_WORK/work" cat-file tag "$o")
has 'B1 signed' "$raw" '-----BEGIN PGP SIGNATURE-----'
has 'B1 tagger date is the build time' "$raw" "> $FX_NOW +0000"
has 'B1 message' "$raw" "evorch run
sha $FX_S
built-at $NOWTS
out $STORE
"
if ! "$FX_REAL_GIT" -C "$FX_WORK/work" verify-tag "run/$FX_S" >/dev/null 2>&1; then fail 'B1 the signature does not verify locally'; fi
queries=$(grep '^git ls-remote' "$FX_CALLS" | sort -u)
eq 'B1/P1 ls-remote arguments' "$queries" "git ls-remote origin refs/tags/run/$FX_S refs/tags/run/$FX_S^{}"
eq 'B1/P2 one push, of the checked object only' "$(grep '^git push' "$FX_CALLS")" "git push --no-follow-tags origin $o:refs/tags/run/$FX_S"
eq 'B1/P2 followTags is on but the unpushed annotated tag was not sent' "$(fx_remote_tags)" "refs/tags/run/$FX_S"
eq 'B1 tag.gpgSign=false does not matter' "$("$FX_REAL_GIT" -C "$FX_WORK/work" config --get tag.gpgSign)" false

# ---- B2: run again
build
eq 'B2 rc' "$rc" 0
eq 'B2 stdout' "$out" "sha $FX_S
exists run/$FX_S"
eq 'B2 nix was not called again' "$(nix_calls)" 1
eq 'B2 nothing pushed again' "$(push_calls)" 1
eq 'B2 remote unchanged' "$(fx_remote_oid "run/$FX_S")" "$o"

# ---- B3: not reachable from main
fx_reset
build --rev "$FX_SIDE"
eq 'B3 rc' "$rc" 1
eq 'B3 no nix' "$(nix_calls)" 0
eq 'B3 no tag' "$(fx_remote_tags)" ''

# ---- B4: signing fails
fx_reset
no_sign build
eq 'B4 rc' "$rc" 1
eq 'B4 no local ref' "$(fx_local_oid "run/$FX_S")" ''
eq 'B4 no remote ref' "$(fx_remote_tags)" ''
eq 'B4 nothing pushed' "$(push_calls)" 0

# ---- B5: nix fails or prints no single path
for mode in fail zero two; do
  fx_reset
  case $mode in
    fail) NIX_FAIL=1 build ;;
    *) NIX_OUT=$mode build ;;
  esac
  eq "B5 $mode rc" "$rc" 1
  eq "B5 $mode no local ref" "$(fx_local_oid "run/$FX_S")" ''
  eq "B5 $mode no remote ref" "$(fx_remote_tags)" ''
done

# ---- B6: the remote rejects the push
fx_reset
: >"$FX_STATE/reject"
build
eq 'B6 rc' "$rc" 1
eq 'B6 own object removed' "$(fx_local_oid "run/$FX_S")" ''
eq 'B6 nothing on the remote' "$(fx_remote_tags)" ''

# ---- B7: another clone wins while this one builds
fx_reset
spare "$FX_EMAIL"
nix_hook_set "refs/tags/run/$FX_S" "$FX_OID"
build
eq 'B7 an accepted tag of the other clone: rc' "$rc" 0
eq 'B7 stdout' "$out" "sha $FX_S
exists run/$FX_S"
eq 'B7 own object dropped' "$(fx_local_oid "run/$FX_S")" ''
eq 'B7 the other tag stays' "$(fx_remote_oid "run/$FX_S")" "$FX_OID"
fx_reset
spare other@example.com
nix_hook_set "refs/tags/run/$FX_S" "$FX_OID"
build
eq 'B7 a refused tag of the other clone: rc' "$rc" 1
eq 'B7 refused: own object dropped' "$(fx_local_oid "run/$FX_S")" ''
eq 'B7 refused: the other tag stays' "$(fx_remote_oid "run/$FX_S")" "$FX_OID"

# ---- B8: an existing remote tag that is refused (P1)
fx_reset
fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT"
x=$FX_OID
GH_VERIFIED=false build
eq 'B8 verified=false: rc' "$rc" 1
eq 'B8 verified=false: nix not called' "$(nix_calls)" 0
eq 'B8 verified=false: remote unchanged' "$(fx_remote_oid "run/$FX_S")" "$x"
GH_VERIFIED=false GH_REASON=gpgverify_unavailable build
eq 'B8 verification unavailable: rc' "$rc" 2
GH_FAIL=1 build
eq 'B8 gh failure: rc' "$rc" 2
eq 'B8 nix never called' "$(nix_calls)" 0
fx_reset
fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT" other@example.com
build
eq 'B8 another email: rc' "$rc" 1
eq 'B8 another email: nix not called' "$(nix_calls)" 0
fx_reset
fx_plant_lightweight "run/$FX_S" "$FX_S"
build
eq 'B8 lightweight (parent line only): rc' "$rc" 1
eq 'B8 lightweight: nix not called' "$(nix_calls)" 0
eq 'B8 lightweight: remote unchanged' "$(fx_remote_oid "run/$FX_S")" "$FX_S"

# ---- B9: the push response is lost, the remote has our object
fx_reset
GIT_WRAP_PUSH_LOSE=1 build
eq 'B9 rc' "$rc" 0
has 'B9 created' "$out" "created run/$FX_S"
eq 'B9 local = remote' "$(fx_local_oid "run/$FX_S")" "$(fx_remote_oid "run/$FX_S")"

# ---- B10: the response is lost and the query fails
fx_reset
GIT_WRAP_PUSH_LOSE=1 GIT_WRAP_LSREMOTE_FAIL_AFTER_PUSH=1 build
eq 'B10 rc' "$rc" 1
eq 'B10 own object removed' "$(fx_local_oid "run/$FX_S")" ''
lost=$(fx_remote_oid "run/$FX_S")
[[ -n $lost ]] || fail 'B10 the push did reach the remote'
build
eq 'B10 rerun rc' "$rc" 0
eq 'B10 rerun' "$out" "sha $FX_S
exists run/$FX_S"
eq 'B10 nix called once' "$(nix_calls)" 1

# ---- B11: refused or unverifiable after the push; swapped right after the push (P3)
fx_reset
GH_VERIFIED=false build
eq 'B11 verified=false after the push: rc' "$rc" 1
eq 'B11 the tag stays on the remote' "$([[ -n $(fx_remote_oid "run/$FX_S") ]] && echo yes)" yes
GH_FAIL=1 build
eq 'B11 gh failure (the first run left its tag): rc' "$rc" 2
build
eq 'B11 acceptable again: rerun is exists' "$out" "sha $FX_S
exists run/$FX_S"
eq 'B11 nix called once' "$(nix_calls)" 1
fx_reset
GH_FAIL=1 build
eq 'B11 gh failure after the push: rc' "$rc" 2
build
eq 'B11 rerun after the failure' "$out" "sha $FX_S
exists run/$FX_S"
fx_reset
spare "$FX_EMAIL"
o2=$FX_OID
printf 'refs/tags/run/%s %s\n' "$FX_S" "$o2" >"$FX_STATE/swap"
build
eq 'B11/P3 swapped after the push: rc' "$rc" 1
has 'B11/P3 F7' "$err" F7
lacks 'B11/P3 not reported as created or exists' "$out" "run/$FX_S"
eq 'B11/P3 the remote has the other object' "$(fx_remote_oid "run/$FX_S")" "$o2"
own=$(fx_local_oid "run/$FX_S")
[[ -n $own && $own != "$o2" ]] || fail 'B11/P3 the local object must be kept and different'

# ---- B12: bad environment or arguments
fx_reset
"$FX_REAL_GIT" -C "$FX_WORK/work" config remote.origin.url https://github.com/someone/evorch.git
build
eq 'B12 origin mismatch' "$rc" 2
fx_reset
for args in '--rev .' '--rev path:x' "--rev $FX_TREE" '--bogus' '--rev'; do
  # shellcheck disable=SC2086
  build $args
  eq "B12 [$args]" "$rc" 2
done
build --bogus
has 'B12 unknown-argument usage includes the option' "$err" 'usage: build-and-tag.sh [--rev REV] [--print-evorch]'
GIT_COMMITTER_EMAIL=evil@example.com build
eq 'B12 untrusted email' "$rc" 2
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=gpg.format GIT_CONFIG_VALUE_0=x509 build
eq 'B12 x509' "$rc" 2
eq 'B12 nix never called' "$(nix_calls)" 0

# ---- B13: a stale local tag after a prune (M3)
fx_reset
fx_local_tag "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT"
stale=$FX_OID
build
eq 'B13 rc' "$rc" 1
has 'B13 F1' "$err" F1
eq 'B13 nix not called' "$(nix_calls)" 0
eq 'B13 local unchanged' "$(fx_local_oid "run/$FX_S")" "$stale"
"$FX_REAL_GIT" -C "$FX_WORK/work" tag -d "run/$FX_S" >/dev/null
build
eq 'B13 after removing the stale tag' "$rc" 0
has 'B13 created' "$out" "created run/$FX_S"
[[ $(fx_local_oid "run/$FX_S") != "$stale" ]] || fail 'B13 expected a new object'

# ---- B14: the local and the remote tag differ (M3)
fx_reset
fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT"
x=$FX_OID
fx_local_tag "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" $((FX_BUILT - 5))
y=$FX_OID
build
eq 'B14 local differs: rc' "$rc" 1
eq 'B14 local unchanged' "$(fx_local_oid "run/$FX_S")" "$y"
eq 'B14 remote unchanged' "$(fx_remote_oid "run/$FX_S")" "$x"
eq 'B14 nix not called' "$(nix_calls)" 0
"$FX_REAL_GIT" -C "$FX_WORK/work" update-ref "refs/tags/run/$FX_S" "$x" "$y"
build
eq 'B14 local = remote: exists' "$out" "sha $FX_S
exists run/$FX_S"

# ---- B15: two runs at the same time in one clone (M3)
fx_reset
mkdir "$FX_WORK/barrier"
mkfifo "$FX_WORK/barrier/fifo"
export NIX_BARRIER=$FX_WORK/barrier
(cd "$FX_WORK/work" && "$FX_ROOT/scripts/release/build-and-tag.sh" >"$FX_WORK/p1.out" 2>"$FX_WORK/p1.err"; echo $? >"$FX_WORK/p1.rc") &
pid1=$!
(cd "$FX_WORK/work" && "$FX_ROOT/scripts/release/build-and-tag.sh" >"$FX_WORK/p2.out" 2>"$FX_WORK/p2.err"; echo $? >"$FX_WORK/p2.rc") &
pid2=$!
wait "$pid1" "$pid2"
unset NIX_BARRIER
rcs=$(sort "$FX_WORK/p1.rc" "$FX_WORK/p2.rc" | tr '\n' ' ')
eq 'B15 one winner and one loser' "$rcs" '0 1 '
eq 'B15 both reached nix' "$(nix_calls)" 2
winner=$(fx_remote_oid "run/$FX_S")
eq 'B15 local = remote' "$(fx_local_oid "run/$FX_S")" "$winner"
eq 'B15 exactly one tag' "$(fx_remote_tags)" "refs/tags/run/$FX_S"
eq 'B15 one push' "$(push_calls)" 1
eq 'B15 the loser deleted nothing' "$("$FX_REAL_GIT" -C "$FX_WORK/work" cat-file -t "$winner")" tag

# ---- B17: a configured remote.origin.fetch mapping never touches a local signed tag
fx_reset
fx_local_tag unpushed-tag "$FX_FIRST" "$(fx_run_msg "$FX_FIRST" "$BTS")" "$FX_BUILT"
signed=$FX_OID
"$FX_REAL_GIT" -C "$FX_WORK/work" config --add remote.origin.fetch '+refs/heads/main:refs/tags/unpushed-tag'
build
eq 'B17 rc' "$rc" 0
eq 'B17 the local signed tag is unchanged' "$(fx_local_oid unpushed-tag)" "$signed"
eq 'B17 it is still the tag object' "$("$FX_REAL_GIT" -C "$FX_WORK/work" cat-file -t "$signed")" tag
has 'B17 the build went on' "$out" "created run/$FX_S"

# ---- B18: the output of push and of its hooks never reaches stdout
fx_reset
printf '#!/bin/sh\necho "hook banner on stdout"\ncat >/dev/null\n' >"$FX_WORK/work/.git/hooks/pre-push"
chmod +x "$FX_WORK/work/.git/hooks/pre-push"
build
eq 'B18 rc' "$rc" 0
eq 'B18 the complete stdout' "$out" "sha $FX_S
out $STORE
created run/$FX_S"
has 'B18 the hook did run (stderr)' "$err" 'hook banner on stdout'

# ---- B19: --print-evorch builds after creating the tag, with options in either order
fx_reset
build --print-evorch --rev "$FX_S"
eq 'B19 rc' "$rc" 0
eq 'B19 stdout' "$out" "sha $FX_S
out $STORE
created run/$FX_S
evorch $EVORCH_STORE"
eq 'B19 nix calls' "$(nix_calls)" 2
eq 'B19 nix arguments' "$(grep '^nix ' "$FX_CALLS")" "nix build github:turtton/evorch/$FX_S#default --out-link $("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse --show-toplevel)/result --print-out-paths
nix build --no-link --print-out-paths github:turtton/evorch/$FX_S#evorch"
raw=$("$FX_REAL_GIT" -C "$FX_WORK/work" cat-file tag "$(fx_remote_oid "run/$FX_S")")
has 'B19 default build remains in the tag message' "$raw" "out $STORE"

# ---- B20: an already-existing accepted tag still builds and prints #evorch
fx_reset
fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT"
build --rev "$FX_S" --print-evorch
eq 'B20 rc' "$rc" 0
eq 'B20 stdout' "$out" "sha $FX_S
exists run/$FX_S
evorch $EVORCH_STORE"
eq 'B20 nix calls' "$(nix_calls)" 1
eq 'B20 nix arguments' "$(grep '^nix ' "$FX_CALLS")" "nix build --no-link --print-out-paths github:turtton/evorch/$FX_S#evorch"

# ---- B21: a tag that wins during the default build still gets its #evorch output
fx_reset
spare "$FX_EMAIL"
nix_hook_set "refs/tags/run/$FX_S" "$FX_OID"
build --print-evorch
eq 'B21 rc' "$rc" 0
eq 'B21 stdout' "$out" "sha $FX_S
exists run/$FX_S
evorch $EVORCH_STORE"
eq 'B21 nix calls' "$(nix_calls)" 2

# ---- B22: failure or non-single-path output after the tag leaves the accepted tag in place
for mode in fail zero two; do
  fx_reset
  case $mode in
    fail) NIX_EVORCH_FAIL=1 build --print-evorch ;;
    *) NIX_EVORCH_OUT=$mode build --print-evorch ;;
  esac
  eq "B22 $mode rc" "$rc" 1
  has "B22 $mode tag is reported as accepted" "$err" 'tag step succeeded'
  [[ -n $(fx_remote_oid "run/$FX_S") ]] || fail "B22 $mode tag remains on the remote"
  lacks "B22 $mode no evorch stdout line" "$out" 'evorch '
done

# ---- B16: what the scripts never do (static)
code=$(cat "$FX_ROOT"/scripts/release/*.sh | grep -v '^[[:space:]]*#')
for pat in '--no-sign' '--no-verify' '--tags' 'gpgSign' 'tag -a' 'tag -f' 'tag -d' '--force' '+refs/tags' 'git fetch --tags' 'git tag --delete'; do
  lacks "B16 [$pat]" "$code" "$pat"
done
bad=$(grep -E 'git push' <<<"$code" | grep -vE 'git push --no-follow-tags origin "\$[a-z_]+:refs/tags/\$[a-z_]+"' || true)
eq 'B16/P2 every push names the checked object and the remote ref' "$bad" ''
bad=$(grep -E 'update-ref -d' <<<"$code" | grep -vE 'update-ref -d "refs/tags/\$[a-z_]+" "\$[a-z_]+"$' || true)
eq 'B16 every deletion states the old value' "$bad" ''
eq 'B16 the only tag creation is a signed one' "$(grep -cE 'git tag ' <<<"$code")" 1
# shellcheck disable=SC2016 # the text of the command is searched for, not expanded
has 'B16 signed tag creation' "$code" 'git tag -s -F "$msg" "$name" "$s"'

finish
