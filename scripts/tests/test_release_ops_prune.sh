#!/usr/bin/env bash
# Tests of scripts/release/ci/prune-runs.sh (R1-R5) against a bare remote, temporary
# keys and stubs of gh, git and date. No network.
# shellcheck disable=SC2154 # rc, out and err are set by fx_in_work
set -uo pipefail
# shellcheck source=scripts/tests/release_ops_ci_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_ci_fixture.sh"
fxc_init

prune() { fx_script ci/prune-runs.sh "$@"; }
KEEP=$((56 * 86400))
OLD=$((FX_NOW - KEEP - 1)) # one second over the limit
EDGE=$((FX_NOW - KEEP))    # exactly 56 days
run_tag() { # <sha> <built epoch> [email] -> sets FX_OID
  fx_plant "run/$1" "$1" "$(fx_run_msg "$1" "$(fx_ts "$2")")" "$2" ${3:+"$3"}
}
remote_refs() { "$FX_REAL_GIT" --git-dir="$FX_BARE" for-each-ref --format='%(refname) %(objectname)' refs/tags refs/heads; }
has_ref() { "$FX_REAL_GIT" --git-dir="$FX_BARE" rev-parse -q --verify "refs/tags/$1" >/dev/null && echo yes || echo no; }
# A reset with the refs a prune must never touch.
setup() {
  fxc_reset
  fxc_candidate
  fxc_vtag 2026.12.1 "$FX_FIRST"
  fx_plant_lightweight run/not-a-sha "$FX_S"
  : >"$FX_CALLS"
}

# ---- R1: the 56 day limit, tags that fail the check, failed queries
setup
a=$FX_S b=$FX_FIRST c=$FX_SIDE
run_tag "$a" "$OLD"
run_tag "$b" "$EDGE"
run_tag "$c" "$OLD" other@example.com
before=$(remote_refs)
prune
eq 'R1 rc' "$rc" 0
eq 'R1 stdout' "$out" 'result prune 1'
eq 'R1 the old tag is gone' "$(has_ref "run/$a")" no
eq 'R1 exactly 56 days stays' "$(has_ref "run/$b")" yes
eq 'R1 a tag that fails the check stays' "$(has_ref "run/$c")" yes
has 'R1 a warning for it' "$err" "warning: run/$c was not accepted by the trust check and is kept"
eq 'R1 everything else is unchanged' "$(remote_refs)" "$(grep -v "^refs/tags/run/$a " <<<"$before")"
eq 'R1 one push' "$(grep -c '^git push' "$FX_CALLS" || true)" 1
eq 'R1 the summary' "$(grep -c '^result prune 1$' "$FX_WORK/summary")" 1

setup
run_tag "$FX_S" "$OLD"
before=$(remote_refs)
GH_FAIL=1 prune
eq 'R1 a failed query: rc' "$rc" 2
eq 'R1 a failed query: nothing is deleted' "$(remote_refs)" "$before"
eq 'R1 a failed query: no push' "$(grep -c '^git push' "$FX_CALLS" || true)" 0
setup
run_tag "$FX_S" "$OLD"
before=$(remote_refs)
GIT_WRAP_LSREMOTE_FAIL=1 prune
eq 'R1 ls-remote fails: rc' "$rc" 2
eq 'R1 ls-remote fails: nothing is deleted' "$(remote_refs)" "$before"

# ---- R2: a tag that was replaced before the push is kept (the lease)
setup
a=$FX_S b=$FX_FIRST
run_tag "$a" "$OLD"
oa=$FX_OID
run_tag "$b" "$OLD"
fx_plant "run/$a" "$a" "$(fx_run_msg "$a" "$(fx_ts "$OLD")" /nix/store/0123456789abcdfghijklmnpqrsvwxyz-other)" "$OLD" "$FX_EMAIL" refs/tags/hold/one
replacement=$FX_OID
[[ $replacement != "$oa" ]] || fail 'R2 fixture: the replacement equals the original'
export FXC_PRE_PUSH_HOOK="\"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref refs/tags/run/$a $replacement"
prune
eq 'R2 rc' "$rc" 0
eq 'R2 stdout (the other tag is still deleted)' "$out" 'result prune 1'
eq 'R2 the replaced tag is kept' "$(fx_remote_oid "run/$a")" "$replacement"
eq 'R2 the other tag is deleted' "$(has_ref "run/$b")" no
has 'R2 a warning' "$err" "warning: run/$a changed during the deletion and is kept"
unset FXC_PRE_PUSH_HOOK

# ---- R3: the remote refuses the push
setup
run_tag "$FX_S" "$OLD"
: >"$FX_STATE/reject"
prune
eq 'R3 rc' "$rc" 1
has 'R3 F3' "$err" F3
eq 'R3 the tag is still there' "$(has_ref "run/$FX_S")" yes

# ---- R4: nothing is due
setup
run_tag "$FX_S" "$EDGE"
prune
eq 'R4 rc' "$rc" 0
eq 'R4 stdout' "$out" 'result prune 0'
eq 'R4 no push' "$(grep -c '^git push' "$FX_CALLS" || true)" 0
setup
prune
eq 'R4 no run tag at all: rc' "$rc" 0
eq 'R4 no run tag at all: no push' "$(grep -c '^git push' "$FX_CALLS" || true)" 0

# ---- R5: the push names exactly the verified tags; local tags are not sent
setup
a=$FX_S b=$FX_FIRST
run_tag "$a" "$OLD"
oa=$FX_OID
run_tag "$b" "$EDGE"
fx_local_tag extra "$FX_S" "$(fx_run_msg "$FX_S" "$(fx_ts "$FX_NOW")")" "$FX_NOW"
before=$(remote_refs)
prune
eq 'R5 rc' "$rc" 0
eq 'R5 the push' "$(grep '^git push' "$FX_CALLS")" "git push --no-follow-tags --force-with-lease=refs/tags/run/$a:$oa origin :refs/tags/run/$a"
eq 'R5 the remote lost only that tag' "$(remote_refs)" "$(grep -v "^refs/tags/run/$a " <<<"$before")"
eq 'R5 the unsent local tag was not pushed' "$(has_ref extra)" no
eq 'R5 the local tag is still there' "$(fx_local_oid extra | cut -c1-1 | grep -c .)" 1
setup
run_tag "$FX_S" "$OLD"
run_tag "$FX_FIRST" "$((OLD - 5))"
before=$(remote_refs)
prune --dry-run
eq 'R5 dry run: rc' "$rc" 0
eq 'R5 dry run: stdout' "$out" 'result would-delete 2'
has 'R5 dry run: lists the first' "$err" "would-delete run/$FX_S "
has 'R5 dry run: lists the second' "$err" "would-delete run/$FX_FIRST "
eq 'R5 dry run: the remote is unchanged' "$(remote_refs)" "$before"
eq 'R5 dry run: no push' "$(grep -c '^git push' "$FX_CALLS" || true)" 0
setup
run_tag "$FX_S" "$OLD"
run_tag "$FX_FIRST" "$((OLD - 5))"
prune
eq 'R5 two tags: rc' "$rc" 0
eq 'R5 two tags: stdout' "$out" 'result prune 2'
eq 'R5 two tags: one push with one lease per tag' "$(grep '^git push' "$FX_CALLS" | grep -o -- '--force-with-lease=' | wc -l | tr -d ' ')" 2
eq 'R5 two tags: one push' "$(grep -c '^git push' "$FX_CALLS" || true)" 1

finish
