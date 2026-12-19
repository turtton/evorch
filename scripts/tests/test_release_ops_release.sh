#!/usr/bin/env bash
# Tests of scripts/release/ci/ci-lib.sh and release.sh (C1, S1-S9d, P1-P8, N1) against a
# bare remote, temporary keys and stubs of gh, git and date. No network.
# shellcheck disable=SC2154,SC2016,SC2034 # rc, out and err are set by fx_in_work; the eval-ed commands are single-quoted on purpose
set -uo pipefail
# shellcheck source=scripts/tests/release_ops_ci_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_ci_fixture.sh"
fxc_init

rel() { fx_script ci/release.sh "$@"; }
V=$(fxc_date_of "$FX_NOW")
E0=$((FX_NOW + 57599)) # the last second of the UTC day V
E1=$((FX_NOW + 57600)) # the first second of the next day
eq 'fixture: E0 is still the day V' "$(fxc_date_of "$E0")" "$V"
eq 'fixture: E1 is the next day' "$(fxc_date_of "$E1")" "$(fxc_date_of $((FX_NOW + 86400)))"
tag_oid() { "$FX_REAL_GIT" --git-dir="$FX_BARE" rev-parse -q --verify "refs/tags/$1" || true; }
release_count() { jq length "$FX_STATE/releases.json"; }
setup() { fxc_reset; }
with_candidate() { # [S|FIRST|SIDE] [epoch]; the commit is chosen after the reset
  local sha
  fxc_reset
  case ${1:-S} in S) sha=$FX_S ;; FIRST) sha=$FX_FIRST ;; SIDE) sha=$FX_SIDE ;; esac
  fxc_candidate "$sha" ${2:+"$2"}
  : >"$FX_CALLS"
}

# ---- C1: the CalVer functions
# shellcheck source=scripts/release/ci/ci-lib.sh
source "$FX_ROOT/scripts/release/ci/ci-lib.sh"
at() { "$FX_REAL_DATE" -u -d "$1" +%s; }
eq 'C1 of: a day boundary' "$(rel_calver_of "$(at 2027-03-01T00:00:00Z)")" 2027.3.1
eq 'C1 of: one second before' "$(rel_calver_of "$(($(at 2027-03-01T00:00:00Z) - 1))")" 2027.2.28
eq 'C1 of: a leap day' "$(rel_calver_of "$(at 2028-02-29T23:59:59Z)")" 2028.2.29
eq 'C1 of: a year boundary' "$(rel_calver_of "$(at 2026-12-31T23:59:59Z)") $(rel_calver_of "$(at 2027-01-01T00:00:00Z)")" '2026.12.31 2027.1.1'
for v in 2027.1.15 2026.12.31 2028.2.29 1999.9.9; do rel_calver_valid "$v" || fail "C1 valid [$v]"; done
for v in 2027.01.5 2027.1.05 2027.2.30 2027.2.29 0.1.0 2027.13.1 2027.1.32 2027.0.1 2027-1-5 27.1.5 '' 2027.1 2027.1.1.1 v2027.1.1; do
  rel_calver_valid "$v" && fail "C1 invalid [$v] accepted"
done
eq 'C1 cmp: year' "$(rel_calver_cmp 2026.12.31 2027.1.1)" -1
eq 'C1 cmp: numeric, not lexical' "$(rel_calver_cmp 2027.1.10 2027.1.9)" 1
eq 'C1 cmp: month' "$(rel_calver_cmp 2027.2.1 2027.10.1)" -1
eq 'C1 cmp: equal' "$(rel_calver_cmp 2027.1.15 2027.1.15)" 0
rel_calver_cmp 2027.1.15 2027.01.15 >/dev/null
eq 'C1 cmp: an invalid argument is rc 2' "$?" 2

# ---- arguments
setup
rel --bogus
eq 'args: rc' "$rc" 2
eq 'args: no stdout' "$out" ''
"$FX_REAL_GIT" -C "$FX_WORK/work" config remote.origin.url https://example.com/other.git
rel --dry-run
eq 'origin: not the project repository is rc 2' "$rc" 2

# ---- S1, S1b: no candidate is a success (M2)
setup
rel
eq 'S1 rc' "$rc" 0
eq 'S1 stdout' "$out" 'result no-candidate'
has 'S1 summary' "$(<"$FX_WORK/summary")" 'No candidate'
eq 'S1 no write' "$(fxc_writes)" 0

setup
fxc_vtag 2027.1.1 "$FX_S"
fxc_release 2027.1.2 draft
fxc_release 2027.1.3 pub
rel
eq 'S1b(a) rc' "$rc" 0
eq 'S1b(a) stdout' "$out" 'result no-candidate'
has 'S1b(a) unpublished tag' "$err" 'warning: the tag v2027.1.1 has no Release (manual fix F9)'
has 'S1b(a) draft' "$err" 'warning: the draft Release v2027.1.2 exists (manual fix F9)'
has 'S1b(a) tagless' "$err" 'warning: the published Release v2027.1.3 has no tag (manual fix F9)'
has 'S1b(a) summary has the warnings' "$(<"$FX_WORK/summary")" 'the tag v2027.1.1 has no Release'
eq 'S1b(a) no write' "$(fxc_writes)" 0

with_candidate
fxc_pub 2026.12.1 "$FX_S"
fxc_vtag 2027.1.1 "$FX_FIRST"
rel
eq 'S1b(b) rc' "$rc" 0
eq 'S1b(b) stdout' "$out" 'result no-candidate'
has 'S1b(b) warning' "$err" 'the tag v2027.1.1 has no Release (manual fix F9)'
eq 'S1b(b) no write' "$(fxc_writes)" 0

with_candidate FIRST
fxc_pub 2026.12.1 "$FX_S"
rel
eq 'S1b(c) rc (the candidate is an ancestor of the last release)' "$rc" 0
eq 'S1b(c) stdout' "$out" 'result no-candidate'
eq 'S1b(c) no write' "$(fxc_writes)" 0

# ---- S5: the candidate is the published commit, and its signature is invalid
with_candidate
fxc_pub 2026.12.1 "$FX_S"
GH_VERIFIED=false GH_REASON=unknown_key rel
eq 'S5 rc' "$rc" 0
eq 'S5 stdout' "$out" 'result no-candidate'

# ---- S2: a valid candidate
with_candidate
cand=$FXC_CAND
rel --dry-run
eq 'S2 rc' "$rc" 0
eq 'S2 stdout' "$out" "result would-publish v$V $FX_S $cand"
eq 'S2 no write' "$(fxc_writes)" 0
eq 'S2 no v tag' "$(tag_oid "v$V")" ''
jq '. + [{tag_name: "beta", draft: false}]' "$FX_STATE/releases.json" >"$FX_STATE/releases.new" && mv "$FX_STATE/releases.new" "$FX_STATE/releases.json"
rel --dry-run
eq 'S2 a published Release of a tag outside v*: rc' "$rc" 0
eq 'S2 a published Release of a tag outside v*: stdout' "$out" "result would-publish v$V $FX_S $cand"

# ---- S3: the newest candidate is refused; the older valid one is not used instead
refused() { # <description> [setup command] -> the newest candidate is made invalid by the command
  fxc_reset
  fxc_candidate "$FX_S" $((FX_NOW - 7200)) # the older one is valid
  eval "${2:-:}"
  : >"$FX_CALLS"
  FX_BEFORE=$(fxc_snapshot)
  rel
  eq "S3 $1: rc" "$rc" 1
  has "S3 $1: F8" "$err" F8
  eq "S3 $1: nothing written" "$(fxc_writes)" 0
  eq "S3 $1: the remote is unchanged" "$(fxc_snapshot)" "$FX_BEFORE"
}
NEWER=$((FX_NOW - 3600))
newer_name() { printf 'candidate/%s' "$(fx_ts "$NEWER")"; }
bts=$(fx_ts "$FX_BUILT")
refused 'wrong email' 'fx_plant "$(newer_name)" "$FX_S" "$(fx_candidate_msg "$FX_S" "$bts")" "$NEWER" other@example.com'
refused 'unsigned' 'fx_plant_unsigned "$(newer_name)" "$FX_S"'
refused 'lightweight' 'fx_plant_lightweight "$(newer_name)" "$FX_S"'
refused 'sha of the message' 'fx_plant "$(newer_name)" "$FX_S" "$(fx_candidate_msg "$FX_FIRST" "$bts")" "$NEWER"'
refused 'not verified' 'fx_plant "$(newer_name)" "$FX_S" "$(fx_candidate_msg "$FX_S" "$bts")" "$NEWER"; export GH_VERIFIED=false GH_REASON=unknown_key'
unset GH_VERIFIED GH_REASON
refused 'not on main' 'fx_plant "$(newer_name)" "$FX_SIDE" "$(fx_candidate_msg "$FX_SIDE" "$bts")" "$NEWER"'
refused 'ci failed' 'fxc_candidate "$FX_S" "$NEWER"; printf "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"failure\",\"app\":{\"slug\":\"github-actions\"}},{\"name\":\"nix-build\",\"status\":\"completed\",\"conclusion\":\"success\",\"app\":{\"slug\":\"github-actions\"}}]}" >"$FX_STATE/checks.json"'
refused 'nix-build missing' 'fxc_candidate "$FX_S" "$NEWER"; printf "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"success\",\"app\":{\"slug\":\"github-actions\"}}]}" >"$FX_STATE/checks.json"'
refused 'ci of another app' 'fxc_candidate "$FX_S" "$NEWER"; printf "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"success\",\"app\":{\"slug\":\"other\"}},{\"name\":\"nix-build\",\"status\":\"completed\",\"conclusion\":\"success\",\"app\":{\"slug\":\"github-actions\"}}]}" >"$FX_STATE/checks.json"'
refused 'a future name' 'fxc_candidate "$FX_S" $((FX_NOW + 1))'
# The soak boundary (the only candidate; an older one would not be the newest).
with_candidate S $((FX_BUILT + 86399))
rel
eq 'S3 soak one second short: rc' "$rc" 1
has 'S3 soak one second short: F8' "$err" F8
eq 'S3 soak one second short: nothing written' "$(fxc_writes)" 0
# The valid boundaries: soak exactly 24 hours, and a name equal to now.
with_candidate S $((FX_BUILT + 86400))
rel --dry-run
eq 'S3 soak exactly 24 h: rc' "$rc" 0
with_candidate S "$FX_NOW"
rel --dry-run
eq 'S3 name = now: rc' "$rc" 0
# A failed query is rc 2, not a refusal.
with_candidate
GH_FAIL=1 rel
eq 'S3 tag API failure: rc' "$rc" 2
unset GH_FAIL
with_candidate
FXC_FAIL=check_runs rel
eq 'S3 check-run API failure: rc' "$rc" 2
setup
FXC_FAIL=releases rel
eq 'S3 Releases API failure: rc' "$rc" 2

# ---- S4: a malformed candidate name
with_candidate
fx_plant_lightweight candidate/foo "$FX_S"
rel
eq 'S4 rc' "$rc" 1
has 'S4 F8' "$err" F8
eq 'S4 no write' "$(fxc_writes)" 0

# ---- S6: L is the numeric maximum; drafts; the commit of L
with_candidate
fxc_pub 2026.12.9 "$FX_S"
fxc_pub 2026.12.10 "$FX_FIRST"
rel --dry-run
eq 'S6 numeric L (2026.12.10, not the lexical maximum 2026.12.9): rc' "$rc" 0
has 'S6 would publish' "$out" 'result would-publish'
with_candidate
fxc_release 2026.12.1 draft
rel
eq 'S6 draft: rc' "$rc" 1
has 'S6 draft: F9' "$err" F9
eq 'S6 draft: no write' "$(fxc_writes)" 0
with_candidate
fxc_pub 2026.12.1 "$FX_SIDE"
rel
eq 'S6 diverged: rc' "$rc" 1
has 'S6 diverged: F8' "$err" F8
eq 'S6 diverged: no write' "$(fxc_writes)" 0

# ---- S7: the same day, an unpublished tag on another commit
with_candidate
fxc_pub "$V" "$FX_FIRST"
rel
eq 'S7 L = V: rc' "$rc" 1
has 'S7 L = V: F10' "$err" F10
eq 'S7 L = V: no write' "$(fxc_writes)" 0
with_candidate
fxc_pub 2027.1.16 "$FX_FIRST"
rel
eq 'S7 L after V: rc' "$rc" 1
has 'S7 L after V: F10' "$err" F10
with_candidate
fxc_vtag "$V" "$FX_FIRST"
rel
eq 'S7 unpublished v<V> on another commit: rc' "$rc" 1
has 'S7 F9' "$err" F9
eq 'S7 no write' "$(fxc_writes)" 0

# ---- S8: an unpublished v<V> on the candidate is reused; other days are not
with_candidate
fxc_vtag "$V" "$FX_S"
rel
eq 'S8 rc' "$rc" 0
eq 'S8 stdout' "$out" "result published v$V $FX_S"
eq 'S8 no POST' "$(grep -c 'api -X POST' "$FX_CALLS" || true)" 0
eq 'S8 one release create' "$(grep -c 'gh release create' "$FX_CALLS" || true)" 1
for d in 2027.1.14 2027.1.16; do
  with_candidate
  fxc_vtag "$d" "$FX_S"
  rel
  eq "S8 unpublished v$d on the candidate: rc" "$rc" 1
  has "S8 v$d: F9" "$err" F9
  eq "S8 v$d: no write" "$(fxc_writes)" 0
done

# ---- S9a-d: the UTC day is fixed first and checked again before each write (M1, P1)
with_candidate
FX_BEFORE=$(fxc_snapshot)
FXC_NOW_SEQ="$E0 $E0 $E1" rel
eq 'S9a rc' "$rc" 1
has 'S9a F13' "$err" F13
eq 'S9a no write' "$(fxc_writes)" 0
eq 'S9a the remote is unchanged' "$(fxc_snapshot)" "$FX_BEFORE"
eq 'S9a the reads of the clock' "$(grep '^date' "$FX_CALLS")" "date 1 $E0
date 2 $E0
date 3 $E1"
fxc_in_order 'S9a the day is read before the fetch' "^date 1 $E0\$" '^git fetch' "^date 3 $E1\$"
fxc_before 'S9a the first read is before every fetch' "^date 1 $E0\$" '^git fetch'

with_candidate
FXC_NOW_SEQ="$E0 $E0 $E0 $E1" rel
eq 'S9b rc' "$rc" 1
has 'S9b F13' "$err" F13
fxc_in_order 'S9b order' "^date 1 $E0\$" '^git fetch' '^WRITE gh api -X POST repos/turtton/evorch/git/refs' "^date 4 $E1\$"
fxc_before 'S9b the first read is before every fetch' "^date 1 $E0\$" '^git fetch'
eq 'S9b no release create' "$(grep -c 'gh release create' "$FX_CALLS" || true)" 0
eq 'S9b the unpublished tag stays on the candidate' "$(tag_oid "v$V")" "$FX_S"
eq 'S9b no Release' "$(release_count)" 0
FXC_NOW_SEQ="$E1" rel
eq 'S9b: running again on the next day: rc' "$rc" 1
has 'S9b: F9' "$err" F9

with_candidate
fxc_vtag "$V" "$FX_S"
: >"$FX_CALLS"
FXC_NOW_SEQ="$E0 $E0 $E1" rel
eq 'S9c rc' "$rc" 1
has 'S9c F13' "$err" F13
eq 'S9c no write' "$(fxc_writes)" 0
fxc_in_order 'S9c the day is read before the fetch' "^date 1 $E0\$" '^git fetch' "^date 3 $E1\$"
fxc_before 'S9c the first read is before every fetch' "^date 1 $E0\$" '^git fetch'

with_candidate
FXC_NOW_SEQ="$E0 $E1" rel --dry-run
eq 'S9d rc' "$rc" 0
eq 'S9d the day of the first read' "$out" "result would-publish v$V $FX_S $FXC_CAND"
fxc_in_order 'S9d the first read is before the first fetch' "^date 1 $E0\$" '^git fetch'
fxc_before 'S9d the first read is before every fetch' "^date 1 $E0\$" '^git fetch'
eq 'S9d no write' "$(fxc_writes)" 0

# ---- P1: the normal run
with_candidate
FXC_NOW_SEQ="$FX_NOW" rel
eq 'P1 rc' "$rc" 0
eq 'P1 stdout' "$out" "result published v$V $FX_S"
fxc_in_order 'P1 order' "^git ls-remote origin refs/tags/candidate/[0-9T]*Z refs/tags/candidate/" '^date 3 ' \
  '^WRITE gh api -X POST repos/turtton/evorch/git/refs -f ref=refs/tags/v'"$V"' -f sha='"$FX_S" \
  "^git ls-remote origin refs/tags/v$V " '^date 4 ' "^WRITE gh release create v$V --verify-tag --title evorch $V --notes-file "
eq 'P1 the tag is a lightweight tag on the candidate' "$(tag_oid "v$V")" "$FX_S"
eq 'P1 the tag object type' "$("$FX_REAL_GIT" --git-dir="$FX_BARE" cat-file -t "refs/tags/v$V")" commit
eq 'P1 the Release' "$(jq -c '[.[] | {tag_name, draft}]' "$FX_STATE/releases.json")" "[{\"tag_name\":\"v$V\",\"draft\":false}]"
eq 'P1 no --target, --draft or asset' "$(grep -cE -- '--target|--draft| asset' "$FX_CALLS" || true)" 0
eq 'P1 two writes' "$(fxc_writes)" 2
rel
eq 'P2 run again: rc' "$rc" 0
eq 'P2 run again: stdout' "$out" 'result no-candidate'
eq 'P2 run again: no more writes' "$(fxc_writes)" 2

# ---- P3, P4: lost answers
with_candidate
FXC_POST_LOSE=1 rel
eq 'P3 the tag exists although the answer was lost: rc' "$rc" 0
eq 'P3 published' "$out" "result published v$V $FX_S"
with_candidate
FXC_FAIL=post_refs rel
eq 'P3 the tag was not created: rc' "$rc" 1
has 'P3 F3' "$err" F3
eq 'P3 no Release' "$(release_count)" 0
with_candidate
FXC_RELEASE_LOSE=1 rel
eq 'P4 the Release exists although the answer was lost: rc' "$rc" 0
eq 'P4 published' "$out" "result published v$V $FX_S"
with_candidate
FXC_FAIL=release_create rel
eq 'P4 no Release was created: rc' "$rc" 1
eq 'P4 the unpublished tag stays' "$(tag_oid "v$V")" "$FX_S"
rel
eq 'P4 run again the same day: rc' "$rc" 0
eq 'P4 run again: published' "$out" "result published v$V $FX_S"

# ---- P5, P6: the candidate changes while it is checked (M5)
with_candidate
cand=$FXC_CAND
export FXC_HOOK_git_tags="\"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref -d refs/tags/$cand"
rel
eq 'P5 the candidate was deleted: rc' "$rc" 1
has 'P5 F3' "$err" F3
has 'P5 X1 noticed it just before the write' "$err" 'changed before the tag was created'
eq 'P5 no write' "$(fxc_writes)" 0
unset FXC_HOOK_git_tags
with_candidate
cand=$FXC_CAND
fx_plant "$cand" "$FX_S" "$(fx_candidate_msg "$FX_S" "$(fx_ts $((FX_BUILT - 1)))")" "$((FX_NOW - 3600))" "$FX_EMAIL" refs/tags/held/one
other=$FX_OID
export FXC_HOOK_git_tags="\"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref refs/tags/$cand $other"
rel
eq 'P5 the candidate was replaced by another valid tag: rc' "$rc" 1
has 'P5 replaced: F3' "$err" F3
has 'P5 replaced: X1 noticed it just before the write' "$err" 'changed before the tag was created'
eq 'P5 replaced: no write' "$(fxc_writes)" 0
unset FXC_HOOK_git_tags
with_candidate
cand=$FXC_CAND
first=$(tag_oid "$cand")
fx_plant "$cand" "$FX_S" "$(fx_candidate_msg "$FX_S" "$(fx_ts $((FX_BUILT - 1)))")" "$((FX_NOW - 3600))" "$FX_EMAIL" refs/tags/held/one
other=$FX_OID
[[ $other != "$first" ]] || fail 'P6 fixture: the two candidate objects are equal'
export FXC_HOOK_check_runs="\"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref refs/tags/$cand $other"
rel
eq 'P6 the candidate changed after the first look: rc' "$rc" 1
has 'P6 F3' "$err" F3
has 'P6 the comparison of the two looks (O1, O2) noticed it' "$err" 'changed while it was checked'
eq 'P6 no write' "$(fxc_writes)" 0
unset FXC_HOOK_check_runs

# ---- P7, P8: the v tag is not what the script created (M5)
with_candidate
export FXC_AFTER_post_refs="\"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref -d refs/tags/v$V && \"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref refs/tags/v$V $FX_FIRST"
rel
eq 'P7 rc' "$rc" 1
has 'P7 F9' "$err" F9
eq 'P7 no release create' "$(grep -c 'gh release create' "$FX_CALLS" || true)" 0
unset FXC_AFTER_post_refs
with_candidate
fx_plant_unsigned "v$V" "$FX_S"
rel
eq 'P8(a) an unpublished annotated v<V>: rc' "$rc" 1
has 'P8(a) F9' "$err" F9
eq 'P8(a) no release create' "$(grep -c 'gh release create' "$FX_CALLS" || true)" 0
with_candidate
fx_plant_unsigned hold-annotated "$FX_S"
export FXC_AFTER_post_refs="\"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref -d refs/tags/v$V && \"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref refs/tags/v$V $FX_OID"
rel
eq 'P8(b) v<V> became an annotated tag: rc' "$rc" 1
has 'P8(b) F9' "$err" F9
eq 'P8(b) no release create' "$(grep -c 'gh release create' "$FX_CALLS" || true)" 0
unset FXC_AFTER_post_refs

# ---- N1: the notes
with_candidate
fxc_pub 2026.12.1 "$FX_FIRST"
rel --dry-run
has 'N1 title' "$err" "## evorch $V"
has 'N1 install' "$err" "nix run github:turtton/evorch/v$V"
has 'N1 built from' "$err" "Built from commit \`$FX_S\`"
has 'N1 the bump PR notice' "$err" 'until the bump PR merges'
has 'N1 a listed commit' "$err" 'workspace layout'
has 'N1 a listed commit' "$err" 'second commit'
lacks 'N1 the previous release is not listed again' "$err" 'first commit'
has 'N1 compare' "$err" "https://github.com/turtton/evorch/compare/v2026.12.1...v$V"
has 'N1 the full notes are in the job summary' "$(<"$FX_WORK/summary")" 'until the bump PR merges'
eq 'N1 dry run: no write' "$(fxc_writes)" 0
rel
body=$(jq -r '.[] | select(.tag_name == "v'"$V"'") | .body' "$FX_STATE/releases.json")
has 'N1 the Release has the notes' "$body" "Built from commit \`$FX_S\`"
has 'N1 the Release has the compare link' "$body" "compare/v2026.12.1...v$V"
with_candidate
rel --dry-run
has 'N1 first release' "$err" 'First release.'

finish
