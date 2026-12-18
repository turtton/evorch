#!/usr/bin/env bash
# Tests of scripts/release/lib.sh: time/TS conversion (L1), the origin check (L2), the
# trust decision rel_validate_tag with a real bare remote and a gh stub (L3, L4) and the
# local ref ownership of rel_sign_push (L5). Temporary repositories and keys, no network.
# shellcheck disable=SC2154 # rc, out and err are set by fx_in_work
set -uo pipefail
# shellcheck source=scripts/tests/release_ops_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_fixture.sh"
fx_init
# shellcheck source=scripts/release/lib.sh
source "$FX_ROOT/scripts/release/lib.sh"

BTS=$(fx_ts "$FX_BUILT")

# ---- L1: TS <-> epoch
eq 'L1 ts' "$(rel_ts 1800000000)" 20270115T080000Z
eq 'L1 epoch' "$(rel_ts_epoch 20270115T080000Z)" 1800000000
eq 'L1 round trip' "$(rel_ts "$(rel_ts_epoch 20240229T235959Z)")" 20240229T235959Z
for bad in 20261318T000000Z 20270115T080000z 2027011T080000Z 20270115T08000Z 20270230T000000Z 20270115T086000Z '' x; do
  if rel_ts_epoch "$bad" >/dev/null 2>&1; then fail "L1 accepted TS [$bad]"; fi
done
if rel_ts abc >/dev/null 2>&1; then fail 'L1 rel_ts accepted a non-number'; fi

# ---- L2: the raw origin URL
fx_reset
scratch=$FX_WORK/scratch
"$FX_REAL_GIT" init -q "$scratch"
origin_rc() {
  "$FX_REAL_GIT" -C "$scratch" config remote.origin.url "$1"
  (cd "$scratch" && rel_check_origin >/dev/null 2>&1)
  echo $?
}
for good in https://github.com/turtton/evorch https://github.com/turtton/evorch.git git@github.com:turtton/evorch \
  git@github.com:turtton/evorch.git ssh://git@github.com/turtton/evorch ssh://git@github.com/turtton/evorch.git; do
  eq "L2 accepts $good" "$(origin_rc "$good")" 0
done
for bad in https://github.com/someone/evorch.git https://github.com/turtton/evorch-fork.git https://github.com/turtton/evorch/x \
  https://gitlab.com/turtton/evorch.git git@github.com.evil:turtton/evorch.git /tmp/evorch.git ''; do
  eq "L2 rejects [$bad]" "$(origin_rc "$bad")" 2
done
# insteadOf rewrites the effective URL only; the raw value decides.
"$FX_REAL_GIT" -C "$scratch" config url.https://github.com/turtton/evorch.git.insteadOf https://example.com/x.git
eq 'L2 raw URL decides' "$(origin_rc https://example.com/x.git)" 2
fx_in_work rel_check_origin
eq 'L2 the work clone (github URL with insteadOf to the bare repo)' "$rc" 0

# ---- L3: run tag trust decision
validate_run() { fx_in_work rel_validate_tag "run/$FX_S" "$FX_S" run; }
plant_run() { # [message file] [epoch] [email]
  local msg=${1:-$(fx_run_msg "$FX_S" "$BTS")}
  fx_plant "run/$FX_S" "$FX_S" "$msg" "${2:-$FX_BUILT}" "${3:-$FX_EMAIL}"
}

fx_reset
plant_run
validate_run
eq 'L3 good rc' "$rc" 0
eq 'L3 good output' "$out" "$FX_OID $BTS"
# P5: the message with the signature (default) and without it are the same tag.
GH_MSG_MODE=no-sig validate_run
eq 'L3/P5 message without the signature' "$rc" 0
GH_MSG_MODE=with-sig validate_run
eq 'L3/P5 message with the signature' "$rc" 0
GH_SIG_HEADER='-----BEGIN SSH SIGNATURE-----' validate_run
eq 'L3 SSH signature accepted' "$rc" 0
GH_VERIFIED=false validate_run
eq 'L3 verified=false' "$rc" 1
GH_SIG_HEADER='-----BEGIN SIGNED MESSAGE-----' validate_run
eq 'L3 S/MIME header (verified=true)' "$rc" 1
GH_VERIFIED=false GH_REASON=gpgverify_unavailable validate_run
eq 'L3 gpgverify_unavailable' "$rc" 2
GH_VERIFIED=false GH_REASON=gpgverify_error validate_run
eq 'L3 gpgverify_error' "$rc" 2
GH_FAIL=1 validate_run
eq 'L3 gh failure' "$rc" 2
GIT_WRAP_LSREMOTE_FAIL=1 validate_run
eq 'L3 ls-remote failure' "$rc" 2
FAKE_NOW=$((FX_BUILT - 1)) validate_run
eq 'L3 built-at in the future' "$rc" 1
FAKE_NOW=$FX_BUILT validate_run
eq 'L3 built-at = now' "$rc" 0
fx_in_work rel_validate_tag "run/$FX_S" "$FX_FIRST" run
eq 'L3 another commit than the tagged one' "$rc" 1
fx_in_work rel_validate_tag "run/$FX_S" notasha run
eq 'L3 not a SHA' "$rc" 1

fx_reset
fx_plant_unsigned "run/$FX_S" "$FX_S"
validate_run
eq 'L3 unsigned annotated tag' "$rc" 1

fx_reset
fx_plant_lightweight "run/$FX_S" "$FX_S"
validate_run
eq 'L3 lightweight tag' "$rc" 1

fx_reset
plant_run '' "$FX_BUILT" other@example.com
validate_run
eq 'L3 another tagger email' "$rc" 1

fx_reset
fx_plant other/name "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" "$FX_BUILT" "$FX_EMAIL" "refs/tags/run/$FX_S"
validate_run
eq 'L3 an object of another tag name under this ref' "$rc" 1

fx_reset
plant_run "$(fx_run_msg "$FX_FIRST" "$BTS")"
validate_run
eq 'L3 sha line of another commit' "$rc" 1

fx_reset
msg=$FX_WORK/msgs/extra
{ cat "$(fx_run_msg "$FX_S" "$BTS")"; echo 'note extra'; } >"$msg"
plant_run "$msg"
validate_run
eq 'L3 an extra line' "$rc" 1

fx_reset
msg=$FX_WORK/msgs/dup
{ cat "$(fx_run_msg "$FX_S" "$BTS")"; echo "sha $FX_S"; } >"$msg"
plant_run "$msg"
validate_run
eq 'L3 a duplicated item' "$rc" 1

fx_reset
# P5: a forged signature header line inside the body, followed by the real signature.
msg=$FX_WORK/msgs/forged
{ cat "$(fx_run_msg "$FX_S" "$BTS")"; printf '%s\nextra\n' '-----BEGIN PGP SIGNATURE-----'; } >"$msg"
plant_run "$msg"
validate_run
eq 'L3/P5 forged BEGIN line with an extra body' "$rc" 1
GH_MSG_MODE=no-sig validate_run
eq 'L3/P5 forged BEGIN line, signature stripped' "$rc" 1

fx_reset
plant_run '' $((FX_BUILT + 1))
validate_run
eq 'L3 tagger date differs from built-at' "$rc" 1

fx_reset
plant_run "$(fx_run_msg "$FX_S" "$BTS" 'not-a-store-path')"
validate_run
eq 'L3 out is not a store path' "$rc" 1

fx_reset
printf 'evorch run\nsha %s\nbuilt-at %s\nout /nix/store/0123456789abcdfghijklmnpqrsvwxyz-evorch' "$FX_S" "$BTS" >"$FX_WORK/msgs/nonl"
plant_run "$FX_WORK/msgs/nonl"
validate_run
eq 'L3 message without the final newline (git adds one: still accepted)' "$rc" 0

# P1: the remote query itself, against a real bare repository.
fx_reset
fx_in_work rel_remote_ref "run/$FX_S"
eq 'L3/P1 none: rc' "$rc" 1
"$FX_REAL_GIT" -C "$FX_WORK/work" push -q origin "$FX_S:refs/heads/x/refs/tags/run/$FX_S"
fx_in_work rel_remote_ref "run/$FX_S"
eq 'L3/P1 only a tail match of another ref: rc' "$rc" 1
plant_run
fx_in_work rel_remote_ref "run/$FX_S"
eq 'L3/P1 annotated: rc' "$rc" 0
eq 'L3/P1 annotated: output' "$out" "$FX_OID $FX_S"
eq 'L3/P1 the query' "$(fx_calls | grep -c "^git ls-remote origin refs/tags/run/$FX_S refs/tags/run/$FX_S^{}\$")" 3
fx_reset
fx_plant_lightweight "run/$FX_S" "$FX_S"
fx_in_work rel_remote_ref "run/$FX_S"
eq 'L3/P1 lightweight (the ref only): rc' "$rc" 3
eq 'L3/P1 lightweight: output' "$out" "$FX_S"
GIT_WRAP_LSREMOTE_FAIL=1 fx_in_work rel_remote_ref "run/$FX_S"
eq 'L3/P1 query failure' "$rc" 2

# ---- L4: candidate tag
CTS=$(fx_ts $((FX_BUILT + 86400)))
fx_reset
fx_plant "candidate/$CTS" "$FX_S" "$(fx_candidate_msg "$FX_S" "$BTS")" $((FX_BUILT + 86400))
fx_in_work rel_validate_tag "candidate/$CTS" "$FX_S" candidate
eq 'L4 C = B + 86400' "$rc" 0
eq 'L4 output' "$out" "$FX_OID $BTS"
FAKE_NOW=$((FX_BUILT + 86399)) fx_in_work rel_validate_tag "candidate/$CTS" "$FX_S" candidate
eq 'L4 now < C' "$rc" 1
FAKE_NOW=$((FX_BUILT + 86400)) fx_in_work rel_validate_tag "candidate/$CTS" "$FX_S" candidate
eq 'L4 now = C' "$rc" 0

C1=$((FX_BUILT + 86399))
fx_reset
fx_plant "candidate/$(fx_ts "$C1")" "$FX_S" "$(fx_candidate_msg "$FX_S" "$BTS")" "$C1"
fx_in_work rel_validate_tag "candidate/$(fx_ts "$C1")" "$FX_S" candidate
eq 'L4 C = B + 86399' "$rc" 1

fx_reset
fx_plant "candidate/$CTS" "$FX_S" "$(fx_candidate_msg "$FX_S" "$BTS")" $((FX_BUILT + 86401))
fx_in_work rel_validate_tag "candidate/$CTS" "$FX_S" candidate
eq 'L4 name TS differs from the tagger date' "$rc" 1

fx_reset
fx_plant "candidate/$CTS" "$FX_S" "$(fx_run_msg "$FX_S" "$BTS")" $((FX_BUILT + 86400))
fx_in_work rel_validate_tag "candidate/$CTS" "$FX_S" candidate
eq 'L4 a run message under a candidate name' "$rc" 1

# ---- L5: local ref ownership of rel_sign_push
fx_reset
msg=$(fx_run_msg "$FX_S" "$BTS")
fx_local_tag "run/$FX_S" "$FX_FIRST" "$msg" "$FX_BUILT"
before=$FX_OID
fx_in_work rel_sign_push "run/$FX_S" "$FX_S" "$msg" "$FX_NOW"
eq 'L5 an existing local tag: rc' "$rc" 1
eq 'L5 an existing local tag stays' "$(fx_local_oid "run/$FX_S")" "$before"
eq 'L5 nothing pushed' "$(fx_count_calls 'git push')" 0
eq 'L5 nothing on the remote' "$(fx_remote_tags)" ''

fx_reset
msg=$(fx_run_msg "$FX_S" "$BTS")
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=gpg.program GIT_CONFIG_VALUE_0=false fx_in_work rel_sign_push "run/$FX_S" "$FX_S" "$msg" "$FX_NOW"
eq 'L5 signing fails: rc' "$rc" 1
eq 'L5 signing fails: no local ref' "$(fx_local_oid "run/$FX_S")" ''
eq 'L5 signing fails: no remote ref' "$(fx_remote_tags)" ''
eq 'L5 signing fails: nothing pushed' "$(fx_count_calls 'git push')" 0

fx_reset
msg=$(fx_run_msg "$FX_S" "$BTS")
fx_local_tag "run/$FX_S" "$FX_FIRST" "$msg" "$FX_BUILT"
before=$FX_OID
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=gpg.program GIT_CONFIG_VALUE_0=false fx_in_work rel_sign_push "run/$FX_S" "$FX_S" "$msg" "$FX_NOW"
eq 'L5 existing ref and failing signature: rc' "$rc" 1
eq 'L5 existing ref and failing signature: the ref is unchanged' "$(fx_local_oid "run/$FX_S")" "$before"

# ---- L7: a failing mktemp stops the test setups before anything is written or deleted
# PATH gets a mktemp that always fails and recording stand-ins (which do nothing) for
# every command that writes or deletes; the setups must exit non-zero without calling one.
guard=$FX_WORK/guard
mkdir -p "$guard/bin" "$guard/tmp" || exit 1
for c in mkdir touch cat tee chmod rm mv cp ln gpg git; do
  printf '#!/bin/sh\necho "%s $*" >>"%s/calls"\nexit 99\n' "$c" "$guard" >"$guard/bin/$c"
  chmod +x "$guard/bin/$c"
done
printf '#!/bin/sh\necho "mktemp $*" >>"%s/mktemp-calls"\nexit 1\n' "$guard" >"$guard/bin/mktemp"
chmod +x "$guard/bin/mktemp"
mktemp_fail() { # <description> <command...>
  local d=$1
  shift
  : >"$guard/calls"
  : >"$guard/mktemp-calls"
  (cd "$guard/tmp" && PATH=$guard/bin:$PATH TMPDIR=$guard/tmp "$@" >/dev/null 2>&1)
  rc=$?
  [[ $rc != 0 ]] || fail "L7 $d: a failing mktemp did not fail the setup"
  [[ -s $guard/mktemp-calls ]] || fail "L7 $d: mktemp was not even called"
  eq "L7 $d: no write or delete command ran" "$(<"$guard/calls")" ''
  eq "L7 $d: nothing was created" "$(find "$guard/tmp" -mindepth 1 | wc -l | tr -d ' ')" 0
}
# shellcheck disable=SC2016 # the inner shell expands $1
mktemp_fail 'fixture' bash -c 'source "$1" && fx_init' _ "$FX_ROOT/scripts/tests/release_ops_fixture.sh"
mktemp_fail 'prepush test' bash "$FX_ROOT/scripts/tests/test_release_ops_prepush.sh"

finish
