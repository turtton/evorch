#!/usr/bin/env bash
# Tests of scripts/release/mark-candidate.sh (K1-K10) against a bare remote, temporary
# keys and stubs of gh and date. No network.
# shellcheck disable=SC2154 # rc, out and err are set by fx_in_work
set -uo pipefail
# shellcheck source=scripts/tests/release_ops_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_fixture.sh"
fx_init

mark() { fx_script mark-candidate.sh "$@"; }
push_calls() { fx_count_calls 'git push'; }
BTS=$(fx_ts "$FX_BUILT")
NOWTS=$(fx_ts "$FX_NOW")
# Another valid message for the same tag name (a different object: signatures are deterministic).
OTHER_BTS=$(fx_ts $((FX_BUILT - 1)))

# A reset with an accepted run tag built FX_BUILT (two days before FX_NOW).
setup() {
  fx_reset
  fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT"
  : >"$FX_CALLS"
}
candidates() { fx_remote_tags | grep '^refs/tags/candidate/' || true; }

# ---- K1: the normal run, and the confirmation
setup
printf '#!/bin/sh\necho "hook banner on stdout"\ncat >/dev/null\n' >"$FX_WORK/work/.git/hooks/pre-push"
chmod +x "$FX_WORK/work/.git/hooks/pre-push"
mark --rev "$FX_S" --yes
eq 'K1 rc' "$rc" 0
eq 'K1 the complete stdout' "$out" "created candidate/$NOWTS"
has 'K1 commit (stderr)' "$err" "$FX_S"
has 'K1 subject (stderr)' "$err" 'second commit'
has 'K1 built-at (stderr)' "$err" "built-at $BTS"
has 'K1 the hook did run (stderr)' "$err" 'hook banner on stdout'
o=$(fx_remote_oid "candidate/$NOWTS")
eq 'K1 local = remote' "$(fx_local_oid "candidate/$NOWTS")" "$o"
raw=$("$FX_REAL_GIT" -C "$FX_WORK/work" cat-file tag "$o")
has 'K1 signed' "$raw" '-----BEGIN PGP SIGNATURE-----'
has 'K1 tagger date is now' "$raw" "> $FX_NOW +0000"
has 'K1 message' "$raw" "evorch candidate
sha $FX_S
built-at $BTS
"
eq 'K1 one push, of the checked object only' "$(grep '^git push' "$FX_CALLS")" "git push --no-follow-tags origin $o:refs/tags/candidate/$NOWTS"

setup
mark --rev "$FX_S" <<<n
eq 'K1 answer n: rc' "$rc" 1
eq 'K1 answer n: no tag' "$(candidates)" ''
mark --rev "$FX_S" </dev/null
eq 'K1 EOF: rc' "$rc" 1
eq 'K1 EOF: no tag' "$(candidates)" ''
eq 'K1 declined: nothing pushed' "$(push_calls)" 0
mark --rev "$FX_S" <<<y
eq 'K1 answer y: rc' "$rc" 0
eq 'K1 answer y: the complete stdout' "$out" "created candidate/$NOWTS"
eq 'K1 answer y: tag' "$(candidates)" "refs/tags/candidate/$NOWTS"

# ---- K2, K3: the 24 hour boundary and a build time in the future
setup
FAKE_NOW=$((FX_BUILT + 86399)) mark --rev "$FX_S" --yes
eq 'K2 B + 86399: rc' "$rc" 1
has 'K2 F5' "$err" F5
eq 'K2 no tag' "$(candidates)" ''
eq 'K2 not pushed' "$(push_calls)" 0
FAKE_NOW=$((FX_BUILT + 86400)) mark --rev "$FX_S" --yes
eq 'K2 B + 86400: rc' "$rc" 0
eq 'K2 B + 86400: tag' "$(candidates)" "refs/tags/candidate/$(fx_ts $((FX_BUILT + 86400)))"
setup
FAKE_NOW=$((FX_BUILT - 1)) mark --rev "$FX_S" --yes
eq 'K3 B > now: rc' "$rc" 1
has 'K3 F5' "$err" F5
eq 'K3 no tag' "$(candidates)" ''

# ---- K4: no accepted run tag
fx_reset
mark --rev "$FX_S" --yes
eq 'K4 no run tag' "$rc" 1
setup
GH_VERIFIED=false mark --rev "$FX_S" --yes
eq 'K4 refused run tag' "$rc" 1
GH_FAIL=1 mark --rev "$FX_S" --yes
eq 'K4 gh failure' "$rc" 2
eq 'K4 no tag' "$(candidates)" ''
fx_reset
fx_plant_lightweight "run/$FX_S" "$FX_S"
mark --rev "$FX_S" --yes
eq 'K4 lightweight run tag' "$rc" 1
fx_reset
fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT" other@example.com
mark --rev "$FX_S" --yes
eq 'K4 run tag of another email' "$rc" 1

# ---- K5: arguments and main
setup
# The commit off main has an accepted run tag, so only its reachability can refuse it.
fx_plant "run/$FX_SIDE" "$FX_SIDE" "$(fx_run_msg "$FX_SIDE" "$BTS")" "$FX_BUILT"
mark --rev "$FX_SIDE" --yes
eq 'K5 not reachable from main' "$rc" 1
has 'K5 the reason is the reachability' "$err" 'not reachable from origin/main'
eq 'K5 nothing pushed' "$(push_calls)" 0
mark --rev '' --yes
eq 'K5 empty --rev' "$rc" 2
mark --rev
eq 'K5 --rev without a value' "$rc" 2
mark --rev "$FX_S" --bogus
eq 'K5 unknown argument' "$rc" 2
"$FX_REAL_GIT" -C "$FX_WORK/work" config remote.origin.url https://github.com/someone/evorch.git
mark --rev "$FX_S" --yes
eq 'K5 origin mismatch' "$rc" 2
eq 'K5 nothing pushed' "$(push_calls)" 0

# ---- K6: signing fails (M3)
setup
fx_local_tag other-local "$FX_FIRST" "$(fx_run_msg "$FX_FIRST" "$BTS")" "$FX_BUILT"
other=$FX_OID
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=gpg.program GIT_CONFIG_VALUE_0=false mark --rev "$FX_S" --yes
eq 'K6 rc' "$rc" 1
eq 'K6 no new local ref' "$("$FX_REAL_GIT" -C "$FX_WORK/work" tag --list 'candidate/*')" ''
eq 'K6 the existing local tag is unchanged' "$(fx_local_oid other-local)" "$other"
eq 'K6 no remote candidate' "$(candidates)" ''
eq 'K6 not pushed' "$(push_calls)" 0

# ---- K7: name collisions (M3) and a swap after the push (P3)
setup
fx_local_tag "candidate/$NOWTS" "$FX_FIRST" "$(fx_candidate_msg "$FX_FIRST" "$BTS")" "$FX_NOW"
mine=$FX_OID
mark --rev "$FX_S" --yes
eq 'K7 local name exists: rc' "$rc" 1
has 'K7 F6' "$err" F6
eq 'K7 local unchanged' "$(fx_local_oid "candidate/$NOWTS")" "$mine"
eq 'K7 not pushed' "$(push_calls)" 0

setup
fx_plant "candidate/$NOWTS" "$FX_S" "$(fx_candidate_msg "$FX_S" "$OTHER_BTS")" "$FX_NOW"
theirs=$FX_OID
mark --rev "$FX_S" --yes
eq 'K7 the remote has another object of that name: rc' "$rc" 1
eq 'K7 remote unchanged' "$(fx_remote_oid "candidate/$NOWTS")" "$theirs"
eq 'K7 own object dropped' "$(fx_local_oid "candidate/$NOWTS")" ''

setup
fx_plant "candidate/$NOWTS" "$FX_S" "$(fx_candidate_msg "$FX_S" "$OTHER_BTS")" "$FX_NOW" "$FX_EMAIL" refs/spare/c
o2=$FX_OID
printf 'refs/tags/candidate/%s %s\n' "$NOWTS" "$o2" >"$FX_STATE/swap"
mark --rev "$FX_S" --yes
eq 'K7/P3 swapped after the push: rc' "$rc" 1
has 'K7/P3 F7' "$err" F7
lacks 'K7/P3 not reported as created' "$out" 'created candidate'
eq 'K7/P3 the remote has the other object' "$(fx_remote_oid "candidate/$NOWTS")" "$o2"
own=$(fx_local_oid "candidate/$NOWTS")
[[ -n $own && $own != "$o2" ]] || fail 'K7/P3 the local object must be kept and different'

# ---- K9: a configured remote.origin.fetch mapping never touches a local signed tag
setup
fx_local_tag unpushed-tag "$FX_FIRST" "$(fx_run_msg "$FX_FIRST" "$BTS")" "$FX_BUILT"
signed=$FX_OID
"$FX_REAL_GIT" -C "$FX_WORK/work" config --add remote.origin.fetch '+refs/heads/main:refs/tags/unpushed-tag'
mark --rev "$FX_S" --yes
eq 'K9 rc' "$rc" 0
eq 'K9 the local signed tag is unchanged' "$(fx_local_oid unpushed-tag)" "$signed"

# ---- K10: without --rev, the run tag with the newest built-at
# The tag date decides, not the commit order: both directions.
setup
fx_plant "run/$FX_FIRST" "$FX_FIRST" "$(fx_run_msg "$FX_FIRST" "$OTHER_BTS")" $((FX_BUILT - 1))
mark --yes
eq 'K10 rc' "$rc" 0
eq 'K10 stdout' "$out" "created candidate/$NOWTS"
has 'K10 the newest run tag (stderr)' "$err" "commit  $FX_S"
eq 'K10 no local run tag' "$("$FX_REAL_GIT" -C "$FX_WORK/work" tag --list 'run/*')" ''
setup
fx_plant "run/$FX_FIRST" "$FX_FIRST" "$(fx_run_msg "$FX_FIRST" "$(fx_ts $((FX_BUILT + 1)))")" $((FX_BUILT + 1))
mark --yes
eq 'K10 reversed: rc' "$rc" 0
has 'K10 reversed: the newest run tag' "$err" "commit  $FX_FIRST"
# The newest run tag is too young: refused, no fallback to the older one.
setup
fx_plant "run/$FX_FIRST" "$FX_FIRST" "$(fx_run_msg "$FX_FIRST" "$(fx_ts $((FX_NOW - 60)))")" $((FX_NOW - 60))
mark --yes
eq 'K10 young newest: rc' "$rc" 1
has 'K10 young newest: F5' "$err" F5
eq 'K10 young newest: no candidate' "$(candidates)" ''
fx_reset
mark --yes
eq 'K10 no run tag: rc' "$rc" 1
has 'K10 no run tag: reason' "$err" 'no run tag'
GIT_WRAP_LSREMOTE_FAIL=1 mark --yes
eq 'K10 query failure: rc' "$rc" 2

# ---- K8: a second mark of the same commit
setup
mark --rev "$FX_S" --yes
eq 'K8 first rc' "$rc" 0
FAKE_NOW=$((FX_NOW + 1)) mark --rev "$FX_S" --yes
eq 'K8 second rc' "$rc" 0
eq 'K8 two candidates' "$(candidates | wc -l | tr -d ' ')" 2

finish
