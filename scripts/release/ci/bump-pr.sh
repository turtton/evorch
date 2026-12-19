#!/usr/bin/env bash
# Open the bump PR after a release: set the workspace version (Cargo.toml and the lock
# entries of the workspace members) and CHANGELOG.md to the newest published version T.
# CI only; see docs/dev/release.md, section 8.
#
# Usage: scripts/release/ci/bump-pr.sh [--dry-run]
#
# Needs git, gh (GH_TOKEN of the release App: contents and pull requests write), jq,
# awk and base64. Every input comes from the tree of one commit M of origin/main, fixed
# once; the checked-out files are never read. --dry-run prints the diff and writes nothing.
#
# stdout: `result <word> ...` (no-release | up-to-date | pending | would-open | opened).
# exit:   0 done or nothing to do; 1 refused or inconsistent (F12 the version of main is
#         unexpected, F11 the branch or the commit is not as expected); 2 bad arguments,
#         environment, a failed query or an input that does not fit.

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
      rel_err "unknown argument: $1 (usage: bump-pr.sh [--dry-run])"
      exit 2
      ;;
  esac
done

rel_check_origin || exit 2
export GH_REPO=$REL_REPO
rel_fetch_main || exit 2
rel_state || exit 2
# M is read once; from here on only M is used, never the name origin/main.
M=$(git rev-parse --verify 'refs/remotes/origin/main^{commit}') || { rel_err 'origin/main is unknown'; exit 2; }
[[ $M =~ ^[0-9a-f]{40}$ ]] || { rel_err "origin/main is not a 40-hex commit: $M"; exit 2; }
T=$ST_L
[[ -n $T ]] || { rel_result no-release; exit 0; }
BR="release/bump-$T"
HEADLINE="chore(release): set version to $T"

# ---- what main has
MV=$(rel_ws_version "$M")
[[ -n $MV ]] || { rel_err "no version in [workspace.package] of Cargo.toml at $M"; exit 2; }
mv_none=false # the initial state: the version 0.1.0 is older than every CalVer
if [[ $MV == 0.1.0 ]]; then
  mv_none=true
elif ! rel_calver_valid "$MV"; then
  rel_fix F12 "the workspace version $MV of main is neither 0.1.0 nor a CalVer"
  exit 1
fi
CH=''
ch_exists=false
if git cat-file -e "$M:CHANGELOG.md" 2>/dev/null; then
  ch_exists=true
  while IFS= read -r h; do
    rel_calver_valid "$h" || continue
    if [[ -z $CH || $(rel_calver_cmp "$h" "$CH") == 1 ]]; then CH=$h; fi
  done < <(git show "$M:CHANGELOG.md" | sed -n 's/^## \(.*\)$/\1/p')
fi

if [[ $MV == "$T" && $CH == "$T" ]]; then
  rel_result up-to-date "$T"
  exit 0
fi
if [[ $mv_none == false && $(rel_calver_cmp "$MV" "$T") == 1 ]] ||
  [[ -n $CH && $(rel_calver_cmp "$CH" "$T") == 1 ]]; then
  rel_fix F12 "main is newer than the release $T (version $MV, CHANGELOG $CH)"
  exit 1
fi
# Every open PR, page by page (--paginate): a bump PR on a later page still counts.
prs=$(gh api --paginate "repos/$REL_REPO/pulls?state=open&per_page=100") || { rel_err 'listing the open PRs failed'; exit 2; }
prs=$(printf '%s' "$prs" | jq -s 'add // []') || { rel_err 'the open PRs are not JSON'; exit 2; }
if printf '%s' "$prs" | jq -e 'any(.[]; .head.ref | startswith("release/bump-"))' >/dev/null; then
  rel_result pending
  exit 0
fi
heads=$(git ls-remote --heads origin "refs/heads/$BR") || { rel_err "listing $BR failed"; exit 2; }
if [[ $heads == *$'\t'"refs/heads/$BR" ]]; then
  rel_fix F11 "the branch $BR exists without an open PR"
  exit 1
fi

# ---- the new files, from the tree of M
tmp=$(mktemp -d "${TMPDIR:-/tmp}/bump.XXXXXXXX") || exit 2
trap 'rm -rf -- "$tmp"' EXIT
mkdir "$tmp/new" "$tmp/old" || exit 2

git show "$M:Cargo.toml" >"$tmp/old/Cargo.toml" || { rel_err "no Cargo.toml at $M"; exit 2; }
awk -v t="$T" '
  /^\[/ { sec = ($0 == "[workspace.package]") }
  sec && /^version[[:space:]]*=/ { print "version = \"" t "\""; n++; next }
  { print }
  END { exit (n == 1 ? 0 : 1) }' "$tmp/old/Cargo.toml" >"$tmp/new/Cargo.toml" ||
  { rel_err 'Cargo.toml does not have exactly one version line in [workspace.package]'; exit 2; }

members=''
while IFS= read -r d; do
  [[ -n $d ]] || continue
  name=$(git show "$M:$d/Cargo.toml" 2>/dev/null | awk '
    /^\[/ { sec = ($0 == "[package]"); next }
    sec && /^name[[:space:]]*=/ { if (match($0, /"[^"]*"/)) { print substr($0, RSTART + 1, RLENGTH - 2); exit } }') || true
  [[ -n $name ]] && members+="$name"$'\n'
done < <(git ls-tree -d --name-only "$M" crates/)
[[ -n $members ]] || { rel_err "no workspace members under crates/ at $M"; exit 2; }
git show "$M:Cargo.lock" >"$tmp/old/Cargo.lock" || { rel_err "no Cargo.lock at $M"; exit 2; }
MEMBERS=$members awk -v t="$T" -v mv="$MV" -v counts="$tmp/counts" '
  BEGIN {
    n = split(ENVIRON["MEMBERS"], arr, "\n")
    for (i = 1; i <= n; i++) if (arr[i] != "") want[arr[i]] = 1
  }
  function flush(   i, name, ver, src, vi) {
    if (nb == 0) return
    name = ""; ver = ""; src = 0; vi = 0
    for (i = 1; i <= nb; i++) {
      if (name == "" && buf[i] ~ /^name = "/) { name = buf[i]; sub(/^name = "/, "", name); sub(/"$/, "", name) }
      else if (vi == 0 && buf[i] ~ /^version = "/) { vi = i; ver = buf[i]; sub(/^version = "/, "", ver); sub(/"$/, "", ver) }
      else if (buf[i] ~ /^source = /) src = 1
    }
    if ((name in want) && !src && ver == mv) { buf[vi] = "version = \"" t "\""; cnt[name]++ }
    for (i = 1; i <= nb; i++) print buf[i]
    nb = 0
  }
  /^\[\[package\]\]$/ { flush(); inpkg = 1 }
  inpkg { buf[++nb] = $0; next }
  { print }
  END {
    flush()
    for (m in want) { c = (m in cnt) ? cnt[m] : 0; print m "\t" c > counts }
  }' "$tmp/old/Cargo.lock" >"$tmp/new/Cargo.lock" || { rel_err 'rewriting Cargo.lock failed'; exit 2; }
while IFS=$'\t' read -r m c; do
  [[ $c == 1 ]] || { rel_err "Cargo.lock: the member $m has $c entries without a source and with the version $MV (expected 1)"; exit 2; }
done <"$tmp/counts"

mapfile -t pubs < <(printf '%s\n' "${ST_PUB[@]}" | sort -t. -k1,1n -k2,2n -k3,3n)
sections=''
for ((i = ${#pubs[@]} - 1; i >= 0; i--)); do
  x=${pubs[i]}
  if [[ -n $CH && $(rel_calver_cmp "$x" "$CH") != 1 ]]; then continue; fi
  prevsha=''
  if ((i > 0)); then prevsha=${ST_TAG[v${pubs[i - 1]}]}; fi
  sec=$(rel_changelog_section "$x" "${ST_TAG[v$x]}" "$prevsha") || { rel_err "listing the commits of v$x failed"; exit 2; }
  sections+="$sec"$'\n\n'
done
if [[ $ch_exists == true ]]; then
  git show "$M:CHANGELOG.md" >"$tmp/old/CHANGELOG.md" || exit 2
  [[ $(head -n 1 "$tmp/old/CHANGELOG.md") == '# Changelog' ]] || { rel_err 'CHANGELOG.md does not start with "# Changelog"'; exit 2; }
  rest=$(tail -n +2 "$tmp/old/CHANGELOG.md" | sed '/./,$!d')
else
  : >"$tmp/old/CHANGELOG.md"
  rest=''
fi
{
  printf '# Changelog\n\n%s' "$sections"
  [[ -z $rest ]] || printf '%s\n' "$rest"
} >"$tmp/new/CHANGELOG.md"

if [[ $dry == true ]]; then
  for f in Cargo.toml Cargo.lock CHANGELOG.md; do
    diff -u --label "a/$f" --label "b/$f" "$tmp/old/$f" "$tmp/new/$f" >&2
  done
  rel_result would-open "$BR"
  exit 0
fi

# ---- writes: the branch, one verified commit on it, the PR
resp=$(gh api -X POST "repos/$REL_REPO/git/refs" -f "ref=refs/heads/$BR" -f "sha=$M") ||
  { rel_fix F11 "creating the branch $BR failed or its result is unknown"; exit 1; }
printf '%s' "$resp" | jq -e --arg m "$M" '.object.sha == $m' >/dev/null ||
  { rel_fix F11 "the new branch $BR does not point to $M"; exit 1; }

for f in Cargo.toml Cargo.lock CHANGELOG.md; do base64 -w0 "$tmp/new/$f" >"$tmp/$f.b64" || exit 2; done
jq -n --arg repo "$REL_REPO" --arg br "$BR" --arg m "$M" --arg head "$HEADLINE" \
  --rawfile a "$tmp/Cargo.toml.b64" --rawfile b "$tmp/Cargo.lock.b64" --rawfile c "$tmp/CHANGELOG.md.b64" '{
    query: "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
    variables: {input: {
      branch: {repositoryNameWithOwner: $repo, branchName: $br},
      expectedHeadOid: $m,
      message: {headline: $head},
      fileChanges: {additions: [
        {path: "Cargo.toml", contents: $a},
        {path: "Cargo.lock", contents: $b},
        {path: "CHANGELOG.md", contents: $c}]}}}}' >"$tmp/body.json" || exit 2
resp=$(gh api graphql --input "$tmp/body.json") || { rel_fix F11 "committing to $BR failed"; exit 1; }
C=$(printf '%s' "$resp" | jq -r '.data.createCommitOnBranch.commit.oid // empty')
[[ $C =~ ^[0-9a-f]{40}$ ]] || { rel_fix F11 "committing to $BR returned no commit"; exit 1; }

info=$(gh api "repos/$REL_REPO/commits/$C") || { rel_fix F11 "reading the commit $C failed"; exit 1; }
printf '%s' "$info" | jq -e --arg c "$C" --arg m "$M" \
  '.sha == $c and .commit.verification.verified == true and ([.parents[].sha] == [$m])' >/dev/null ||
  { rel_fix F11 "the commit $C is not verified or its parent is not $M"; exit 1; }
ref=$(gh api "repos/$REL_REPO/git/ref/heads/$BR") || { rel_fix F11 "reading $BR failed"; exit 1; }
printf '%s' "$ref" | jq -e --arg c "$C" '.object.sha == $c' >/dev/null ||
  { rel_fix F11 "the branch $BR does not point to $C"; exit 1; }

url=$(gh pr create --base main --head "$BR" --title "$HEADLINE" \
  --body "Sets the workspace version and CHANGELOG.md to $T after the release v$T. Opened by the release workflow from main at $M." | tail -n 1) ||
  { rel_fix F11 "creating the PR failed"; exit 1; }
[[ $url =~ ^https://github\.com/turtton/evorch/pull/[0-9]+$ ]] || { rel_fix F11 "gh pr create printed no PR URL"; exit 1; }
view=$(gh pr view "$url" --json headRefOid,headRefName,baseRefName,state) || { rel_fix F11 "reading the PR $url failed"; exit 1; }
printf '%s' "$view" | jq -e --arg c "$C" --arg br "$BR" \
  '.headRefOid == $c and .headRefName == $br and .baseRefName == "main" and .state == "OPEN"' >/dev/null ||
  { rel_fix F11 "the PR $url does not have the expected head $C on $BR"; exit 1; }
rel_result opened "$BR" "$url"
