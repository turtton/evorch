#!/usr/bin/env bash
# Tests of scripts/release/ci/bump-pr.sh (V1-V8) against a bare remote and stubs of gh,
# git and date. No network.
# shellcheck disable=SC2154,SC2016,SC2034 # rc, out and err are set by fx_in_work; the eval-ed commands are single-quoted on purpose
set -uo pipefail
# shellcheck source=scripts/tests/release_ops_ci_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_ci_fixture.sh"
fxc_init

bump() { fx_script ci/bump-pr.sh "$@"; }
T=2027.1.8
BR=release/bump-$T
cat_at() { "$FX_REAL_GIT" --git-dir="$FX_BARE" show "$1:$2"; }
branch_head() { "$FX_REAL_GIT" --git-dir="$FX_BARE" rev-parse -q --verify "refs/heads/$BR" || true; }
# The version of the lock entry NAME (the line after its name line) in the file REV:PATH.
lock_version() { cat_at "$1" Cargo.lock | awk -v n="$2" '$0 == "name = \"" n "\"" { getline; print; exit }'; }
no_commit() { compgen -G "$FX_STATE/graphql.*" >/dev/null && echo no || echo yes; }
no_writes_beyond_get() { eq "$1: no DELETE, PATCH, PUT or push" "$(grep -cE -- '-X (DELETE|PATCH|PUT)|^git push|update-ref -d' "$FX_CALLS" || true)" 0; }

# The initial state (version 0.1.0, no CHANGELOG.md) with the release T published.
state_initial() {
  fxc_reset
  fxc_pub "$T" "$FX_S"
  : >"$FX_CALLS"
  M=$(fxc_remote_main)
}
# main at the CalVer 2026.12.1 with a CHANGELOG.md; v2026.12.1 on the commit before it.
state_calver() {
  local layout
  fxc_reset
  layout=$FX_S
  fxc_main_calver 2026.12.1
  fxc_pub 2026.12.1 "$layout"
  fxc_pub "$T" "$FX_S"
  : >"$FX_CALLS"
  M=$(fxc_remote_main)
}

# ---- V1: only the members change; the checked-out files are never read
state_calver
printf 'garbage\n' >"$FX_WORK/work/Cargo.toml"
printf 'garbage\n' >"$FX_WORK/work/Cargo.lock"
printf 'garbage\n' >"$FX_WORK/work/CHANGELOG.md"
bump
eq 'V1 rc' "$rc" 0
has 'V1 opened' "$out" "result opened $BR https://github.com/turtton/evorch/pull/1"
C=$(branch_head)
exp_toml=$(cat_at "$M" Cargo.toml | sed 's/^version = "2026.12.1"/version = "'"$T"'"/')
exp_lock=$(cat_at "$M" Cargo.lock | sed '/^name = "evo-/{n;s/^version = .*/version = "'"$T"'"/}')
eq 'V1 Cargo.toml = the version of M with T' "$(cat_at "$C" Cargo.toml)" "$exp_toml"
eq 'V1 Cargo.lock = the lock of M with the members at T' "$(cat_at "$C" Cargo.lock)" "$exp_lock"
eq 'V1 the external crate is unchanged' "$(lock_version "$C" ext)" 'version = "0.1.0"'
eq 'V1 the path dependency that is no member is unchanged' "$(lock_version "$C" helper)" 'version = "0.1.0"'
eq 'V1 the member evo-a' "$(lock_version "$C" evo-a)" "version = \"$T\""
eq 'V1 the member evo-b' "$(lock_version "$C" evo-b)" "version = \"$T\""
cl=$(cat_at "$C" CHANGELOG.md)
eq 'V1 CHANGELOG starts with its title' "$(head -n 1 <<<"$cl")" '# Changelog'
has 'V1 CHANGELOG has the new section' "$cl" "## $T"
has 'V1 CHANGELOG keeps the old section' "$cl" '- earlier'
eq 'V1 the new section is above the old one' "$(grep -n -E '^## ' <<<"$cl" | cut -d: -f2 | tr '\n' ' ')" "## $T ## 2026.12.1 "
eq 'V1 only the three files differ' "$("$FX_REAL_GIT" --git-dir="$FX_BARE" diff --name-only "$M" "$C" | tr '\n' ' ')" 'CHANGELOG.md Cargo.lock Cargo.toml '
eq 'V1 the work tree was not touched' "$(<"$FX_WORK/work/Cargo.toml")" garbage

# ---- V2: nothing to do, and the refusals
fxc_reset
bump
eq 'V2 no release: rc' "$rc" 0
eq 'V2 no release: stdout' "$out" 'result no-release'
eq 'V2 no release: no write' "$(fxc_writes)" 0
fxc_reset
fxc_main_calver "$T"
fxc_pub "$T" "$FX_S"
: >"$FX_CALLS"
bump
eq 'V2 up to date: rc' "$rc" 0
eq 'V2 up to date: stdout' "$out" "result up-to-date $T"
eq 'V2 up to date: no write' "$(fxc_writes)" 0
fxc_reset
fxc_main_calver 2027.2.1
fxc_pub "$T" "$FX_FIRST"
bump
eq 'V2 main is newer: rc' "$rc" 1
has 'V2 main is newer: F12' "$err" F12
eq 'V2 main is newer: no write' "$(fxc_writes)" 0
fxc_reset
fxc_main_calver 2026.12.1
printf '# Changelog\n\n## 2027.3.1\n\n- later\n' >"$FX_WORK/work/CHANGELOG.md"
"$FX_REAL_GIT" -C "$FX_WORK/work" commit -q -am 'a later changelog' && "$FX_REAL_GIT" -C "$FX_WORK/work" push -q origin main
fxc_pub "$T" "$FX_FIRST"
bump
eq 'V2 the CHANGELOG is newer: rc' "$rc" 1
has 'V2 the CHANGELOG is newer: F12' "$err" F12
eq 'V2 the CHANGELOG is newer: no write' "$(fxc_writes)" 0
for bad in 0.2.0 2026.01.05 2026.2.30 v2026.1.1; do
  fxc_reset
  sed -i "s/^version = \"0.1.0\"/version = \"$bad\"/" "$FX_WORK/work/Cargo.toml"
  "$FX_REAL_GIT" -C "$FX_WORK/work" commit -q -am "version $bad" && "$FX_REAL_GIT" -C "$FX_WORK/work" push -q origin main
  fxc_pub "$T" "$FX_FIRST"
  bump
  eq "V2 version [$bad] is neither 0.1.0 nor a CalVer: rc" "$rc" 1
  has "V2 version [$bad]: F12" "$err" F12
  eq "V2 version [$bad]: no write" "$(fxc_writes)" 0
done
state_initial
printf '[{"url":"https://github.com/turtton/evorch/pull/9","headRefName":"release/bump-2026.12.1","baseRefName":"main","headRefOid":"x","state":"OPEN"}]' >"$FX_STATE/prs.json"
bump
eq 'V2 an open bump PR: rc' "$rc" 0
eq 'V2 an open bump PR: stdout' "$out" 'result pending'
eq 'V2 an open bump PR: no write' "$(fxc_writes)" 0
state_initial
# 250 open PRs of other branches come first: the bump PR is on the third page of 100 and the
# list is cut off after the first page when --paginate is not used.
jq -n --arg h "release/bump-$T" '[range(0; 250) | {url: "https://github.com/turtton/evorch/pull/\(.)", headRefName: "feature/f\(.)", baseRefName: "main", headRefOid: "x", state: "OPEN"}]
  + [{url: "https://github.com/turtton/evorch/pull/900", headRefName: $h, baseRefName: "main", headRefOid: "x", state: "OPEN"}]' >"$FX_STATE/prs.json"
bump
eq 'V2 the bump PR on a later page: rc' "$rc" 0
eq 'V2 the bump PR on a later page: stdout' "$out" 'result pending'
eq 'V2 the bump PR on a later page: no write' "$(fxc_writes)" 0
state_initial
"$FX_REAL_GIT" --git-dir="$FX_BARE" update-ref "refs/heads/$BR" "$M"
bump
eq 'V2 a branch without a PR: rc' "$rc" 1
has 'V2 a branch without a PR: F11' "$err" F11
eq 'V2 a branch without a PR: no write' "$(fxc_writes)" 0
state_initial
FXC_FAIL=pr_list bump
eq 'V2 listing the PRs fails: rc' "$rc" 2

# ---- V3: the writes, in this order
state_calver
bump
eq 'V3 rc' "$rc" 0
C=$(branch_head)
fxc_in_order 'V3 order' \
  "^WRITE gh api -X POST repos/turtton/evorch/git/refs -f ref=refs/heads/$BR -f sha=$M\$" \
  '^WRITE gh api graphql --input ' \
  "^gh api repos/turtton/evorch/commits/$C\$" \
  "^gh api repos/turtton/evorch/git/ref/heads/$BR\$" \
  "^WRITE gh pr create --base main --head $BR --title chore.release.: set version to $T --body " \
  '^gh pr view https://github.com/turtton/evorch/pull/1 --json headRefOid,headRefName,baseRefName,state$'
eq 'V3 three writes before the PR (branch, commit, PR)' "$(fxc_writes)" 3
no_writes_beyond_get V3
body=$FX_STATE/graphql.1.json
eq 'V3 the expected head of the branch is M' "$(jq -r .variables.input.expectedHeadOid "$body")" "$M"
eq 'V3 the branch' "$(jq -r .variables.input.branch.branchName "$body")" "$BR"
eq 'V3 the repository' "$(jq -r .variables.input.branch.repositoryNameWithOwner "$body")" turtton/evorch
eq 'V3 the headline' "$(jq -r .variables.input.message.headline "$body")" "chore(release): set version to $T"
eq 'V3 the three files' "$(jq -r '[.variables.input.fileChanges.additions[].path] | join(" ")' "$body")" 'Cargo.toml Cargo.lock CHANGELOG.md'
for i in 0 1 2; do
  p=$(jq -r ".variables.input.fileChanges.additions[$i].path" "$body")
  eq "V3 the contents of $p are the file of M, converted" "$(jq -r ".variables.input.fileChanges.additions[$i].contents" "$body" | base64 -d)" "$(cat_at "$C" "$p")"
done
eq 'V3 the commit has M as its only parent' "$("$FX_REAL_GIT" --git-dir="$FX_BARE" rev-list --parents -n 1 "$C")" "$C $M"
eq 'V3 the PR' "$(jq -c '.[] | {headRefName, baseRefName, state}' "$FX_STATE/prs.json")" "{\"headRefName\":\"$BR\",\"baseRefName\":\"main\",\"state\":\"OPEN\"}"

# ---- V4: every doubt is a stop (M4, M6)
stops() { # <description> [setup command] [checked: 'no-pr'] -> rc 1 with F11, and nothing after the failing call
  state_calver
  eval "${2:-:}"
  bump
  eq "V4 $1: rc" "$rc" 1
  has "V4 $1: F11" "$err" F11
  no_writes_beyond_get "V4 $1"
  [[ ${3:-} != no-pr ]] || eq "V4 $1: no PR was created" "$(grep -c 'gh pr create' "$FX_CALLS" || true)" 0
}
stops 'not verified' 'export FXC_COMMIT_VERIFIED=false' no-pr
stops 'no verification at all' 'export FXC_COMMIT_VERIFIED=missing' no-pr
stops 'another parent' 'export FXC_COMMIT_PARENTS=$FX_FIRST' no-pr
stops 'no parents' 'export FXC_COMMIT_PARENTS=none' no-pr
stops 'the branch is not at the commit' 'export FXC_REF_SHA=$M' no-pr
stops 'the PR head is not the commit' 'export FXC_PR_HEAD_OID=$M'
stops 'the branch was created by someone else just before' 'export FXC_HOOK_post_refs="\"\$FX_REAL_GIT\" --git-dir=\"\$FX_BARE\" update-ref refs/heads/$BR $M"'
eq 'V4 the branch of someone else: no commit was made' "$(no_commit)" yes
stops 'the answer of the branch creation is lost' 'export FXC_POST_LOSE=1' no-pr
eq 'V4 lost answer: no commit was made' "$(no_commit)" yes
stops 'the commit fails' 'export FXC_FAIL=graphql' no-pr
stops 'no PR URL' 'export FXC_FAIL=pr_create'

# ---- V5: several releases that the CHANGELOG does not list yet, newest first
fxc_reset
layout=$FX_S
fxc_main_calver 2026.12.1
fxc_pub 2026.12.1 "$layout"
fxc_pub 2026.12.8 "$FX_S"
fxc_pub "$T" "$FX_S"
: >"$FX_CALLS"
bump
eq 'V5 rc' "$rc" 0
C=$(branch_head)
eq 'V5 the sections, newest first' "$(cat_at "$C" CHANGELOG.md | grep -E '^## ' | tr '\n' ' ')" "## $T ## 2026.12.8 ## 2026.12.1 "
has 'V5 the commits of the release' "$(cat_at "$C" CHANGELOG.md)" 'set version to 2026.12.1'

# ---- V6, V7: the initial state (0.1.0, no CHANGELOG.md)
state_initial
bump --dry-run
eq 'V6 rc' "$rc" 0
eq 'V6 stdout' "$out" "result would-open $BR"
eq 'V6 no write' "$(fxc_writes)" 0
has 'V6 the version of Cargo.toml' "$err" '-version = "0.1.0"'
eq 'V6 the new version in Cargo.toml and in the two member entries' "$(grep -c "^+version = \"$T\"" <<<"$err")" 3
has 'V6 the new CHANGELOG' "$err" '+# Changelog'
has 'V6 the section' "$err" "+## $T"
state_initial
bump
eq 'V7 rc' "$rc" 0
has 'V7 opened' "$out" "result opened $BR"
C=$(branch_head)
has 'V7 the workspace version' "$(cat_at "$C" Cargo.toml)" "version = \"$T\""
eq 'V7 evo-a' "$(lock_version "$C" evo-a)" "version = \"$T\""
eq 'V7 evo-b' "$(lock_version "$C" evo-b)" "version = \"$T\""
eq 'V7 the external crate is unchanged' "$(lock_version "$C" ext)" 'version = "0.1.0"'
has 'V7 its source is kept' "$(cat_at "$C" Cargo.lock)" 'source = "registry+https://github.com/rust-lang/crates.io-index"'
eq 'V7 the path dependency is unchanged' "$(lock_version "$C" helper)" 'version = "0.1.0"'
cl=$(cat_at "$C" CHANGELOG.md)
eq 'V7 the new CHANGELOG starts with its title' "$(head -n 1 <<<"$cl")" '# Changelog'
has 'V7 the section' "$cl" "## $T"
bump
eq 'V7 run again: rc' "$rc" 0
eq 'V7 run again: pending' "$out" 'result pending'
eq 'V7 run again: no more writes' "$(fxc_writes)" 3

# ---- V8: main moved on after the checkout; its changes survive
state_calver
fxc_advance_main
: >"$FX_CALLS"
bump --dry-run
eq 'V8 dry run: rc' "$rc" 0
has 'V8 dry run: the diff is based on M1 (context)' "$err" ' homepage = "https://example.invalid"'
lacks 'V8 dry run: the change of M1 is not reverted' "$err" '-homepage'
eq 'V8 dry run: no write' "$(fxc_writes)" 0
bump
eq 'V8 rc' "$rc" 0
has 'V8 opened' "$out" "result opened $BR"
C=$(branch_head)
eq 'V8 the parent is M1' "$("$FX_REAL_GIT" --git-dir="$FX_BARE" rev-parse "$C^")" "$FX_M1"
has 'V8 Cargo.toml keeps the change of M1' "$(cat_at "$C" Cargo.toml)" 'homepage = "https://example.invalid"'
has 'V8 Cargo.toml has the new version' "$(cat_at "$C" Cargo.toml)" "version = \"$T\""
has 'V8 Cargo.lock keeps the change of M1' "$(cat_at "$C" Cargo.lock)" 'name = "extra"'
eq 'V8 Cargo.lock has the members at T' "$(lock_version "$C" evo-a) $(lock_version "$C" evo-b)" "version = \"$T\" version = \"$T\""
has 'V8 CHANGELOG keeps the change of M1' "$(cat_at "$C" CHANGELOG.md)" '- added by M1'
has 'V8 CHANGELOG has the new section' "$(cat_at "$C" CHANGELOG.md)" "## $T"
lacks 'V8 the work tree is still M0' "$(<"$FX_WORK/work/Cargo.toml")" homepage

finish
