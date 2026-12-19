#!/usr/bin/env bash
# Shared functions of the CI release scripts (release.sh, bump-pr.sh, prune-runs.sh).
# Sourced, never executed; the caller chooses the shell options. It sources ../lib.sh
# and uses its functions as they are (rel_validate_tag, rel_remote_ref, ...); nothing
# of lib.sh is defined again here.
#
# Exit codes of the three scripts: 0 success (also when there was nothing to do),
# 1 refused, inconsistent state or a failed write (message with `rel_fix F<n>`),
# 2 bad arguments, environment or a failed query. stdout is `result ...` and nothing
# else; the same line is appended to the job summary ($GITHUB_STEP_SUMMARY).

# shellcheck disable=SC2034 # ST_* are read by the scripts that source this file
_ci_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/release/lib.sh
source "$_ci_dir/../lib.sh"

# The text goes to stderr and to the job summary.
rel__summary_file() {
  [[ -n ${GITHUB_STEP_SUMMARY:-} ]] || return 0
  printf '%s\n' "$1" >>"$GITHUB_STEP_SUMMARY"
}
rel_summary() {
  printf '%s\n' "$*" >&2
  rel__summary_file "$*"
}
# The result line: stdout and the job summary.
rel_result() {
  printf 'result %s\n' "$*"
  rel__summary_file "result $*"
}

# EPOCH -> the CalVer (UTC date) YYYY.M.D without zero padding.
rel_calver_of() {
  [[ ${1:-} =~ ^[0-9]+$ ]] || return 1
  date -u -d "@$1" +%Y.%-m.%-d
}

# 0 when the argument is a CalVer of an existing date (no zero padding, 4-digit year).
rel_calver_valid() {
  local v=${1:-} re iso back
  re='^([1-9][0-9]{3})\.([1-9]|1[0-2])\.([1-9]|[12][0-9]|3[01])$'
  [[ $v =~ $re ]] || return 1
  printf -v iso '%s-%02d-%02d' "${BASH_REMATCH[1]}" "$((10#${BASH_REMATCH[2]}))" "$((10#${BASH_REMATCH[3]}))"
  back=$(date -u -d "$iso" +%Y.%-m.%-d 2>/dev/null) || return 1
  [[ $back == "$v" ]]
}

# Prints -1, 0 or 1 (numeric comparison of year, month and day); rc 2 and no output
# when an argument is not a valid CalVer.
rel_calver_cmp() {
  local -a a b
  local i
  { rel_calver_valid "${1:-}" && rel_calver_valid "${2:-}"; } || return 2
  IFS=. read -r -a a <<<"$1"
  IFS=. read -r -a b <<<"$2"
  for i in 0 1 2; do
    if ((10#${a[i]} > 10#${b[i]})); then
      echo 1
      return 0
    fi
    if ((10#${a[i]} < 10#${b[i]})); then
      echo -1
      return 0
    fi
  done
  echo 0
}

# 0: `ci` and `nix-build` each have at least one latest check run of the github-actions
# app for the commit S and every one of them succeeded. 1: not so. 2: the query failed.
rel_ci_ok() {
  local s=$1 raw json
  raw=$(gh api --paginate "repos/$REL_REPO/commits/$s/check-runs?filter=latest&per_page=100") || {
    rel_err "querying the check runs of $s failed"
    return 2
  }
  json=$(printf '%s' "$raw" | jq -s '[.[].check_runs[]?]') || { rel_err 'the check runs are not JSON'; return 2; }
  printf '%s' "$json" | jq -e '
    def ok($n): [.[] | select(.name == $n and .app.slug == "github-actions")]
      | (length >= 1 and all(.status == "completed" and .conclusion == "success"));
    ok("ci") and ok("nix-build")' >/dev/null
  case $? in
    0) return 0 ;;
    1) return 1 ;;
    *) rel_err 'evaluating the check runs failed'; return 2 ;;
  esac
}

# The state of the releases and the v tags. 0, or 2 when a query failed (a mismatch
# between the two is not a failure: it is reported by the caller).
#   ST_PUB      CalVers of the published Releases whose v tag exists
#   ST_UNPUB    v* tags without any Release
#   ST_DRAFTS   draft Releases (tag names)
#   ST_TAGLESS  published Releases without a tag
#   ST_L        the greatest CalVer of ST_PUB ('' when none), ST_LSHA its commit
#   ST_TAG      v tag name -> the commit it points to (peeled), ST_ANN: 1 when annotated
rel_state() {
  local rel tags o r name draft pub
  local -A direct=() peel=() hasrel=()
  ST_PUB=()
  ST_UNPUB=()
  ST_DRAFTS=()
  ST_TAGLESS=()
  ST_L=''
  ST_LSHA=''
  declare -gA ST_TAG=() ST_ANN=()
  rel=$(gh api --paginate "repos/$REL_REPO/releases?per_page=100") || { rel_err 'listing the Releases failed'; return 2; }
  rel=$(printf '%s' "$rel" | jq -s 'add // []') || { rel_err 'the Releases are not JSON'; return 2; }
  printf '%s' "$rel" | jq -e 'type == "array"' >/dev/null || { rel_err 'the Releases are not a list'; return 2; }
  tags=$(git ls-remote origin 'refs/tags/v*') || { rel_err 'listing the v tags failed'; return 2; }
  while IFS=$'\t' read -r o r; do
    [[ $r == refs/tags/v* ]] || continue
    if [[ $r == *'^{}' ]]; then
      name=${r#refs/tags/}
      peel[${name%'^{}'}]=$o
    else
      direct[${r#refs/tags/}]=$o
    fi
  done <<<"$tags"
  for name in "${!direct[@]}"; do
    if [[ -n ${peel[$name]:-} ]]; then
      ST_TAG[$name]=${peel[$name]}
      ST_ANN[$name]=1
    else
      ST_TAG[$name]=${direct[$name]}
    fi
  done
  while IFS=$'\t' read -r name draft; do
    [[ -n $name ]] || continue
    hasrel[$name]=1
    if [[ $draft == true ]]; then
      ST_DRAFTS+=("$name")
    elif [[ $name == v* && -z ${ST_TAG[$name]:-} ]]; then
      ST_TAGLESS+=("$name")
    elif [[ $name == v* ]] && rel_calver_valid "${name#v}"; then
      ST_PUB+=("${name#v}")
    fi
  done < <(printf '%s' "$rel" | jq -r '.[] | [.tag_name, (.draft | tostring)] | @tsv')
  while IFS= read -r name; do
    [[ -n $name ]] || continue
    [[ -n ${hasrel[$name]:-} ]] || ST_UNPUB+=("$name")
  done < <(printf '%s\n' "${!ST_TAG[@]}" | sort)
  for pub in "${ST_PUB[@]}"; do
    if [[ -z $ST_L || $(rel_calver_cmp "$pub" "$ST_L") == 1 ]]; then ST_L=$pub; fi
  done
  if [[ -n $ST_L ]]; then ST_LSHA=${ST_TAG[v$ST_L]}; fi
  return 0
}

# The workspace version in [workspace.package] of Cargo.toml at REV (not the work tree).
rel_ws_version() {
  git show "$1:Cargo.toml" 2>/dev/null | awk '
    /^\[/ { sec = ($0 == "[workspace.package]"); next }
    sec && /^version[[:space:]]*=/ {
      if (match($0, /"[^"]*"/)) { print substr($0, RSTART + 1, RLENGTH - 2); exit }
    }'
}

# The first-parent commits of FROM..TO (TO alone when FROM is empty), at most 500 lines.
rel_commit_list() {
  local from=$1 to=$2 out
  local -a lines
  if [[ -n $from ]]; then
    out=$(git log --first-parent --format='- %h %s' "$from..$to") || return 1
  else
    out=$(git log --first-parent --format='- %h %s' -n 501 "$to") || return 1
  fi
  [[ -n $out ]] || return 0
  mapfile -t lines <<<"$out"
  printf '%s\n' "${lines[@]:0:500}"
  if ((${#lines[@]} > 500)); then printf '%s\n' '- (the list stops at 500 entries)'; fi
}

# The notes of the Release: V (CalVer), S (commit), PREV (CalVer of the previous
# published version or ''), PREVSHA (its commit or '').
rel_notes() {
  local v=$1 s=$2 prev=$3 prevsha=$4 list
  list=$(rel_commit_list "$prevsha" "$s") || return 1
  printf '## evorch %s\n\n' "$v"
  # shellcheck disable=SC2016 # the backticks are Markdown
  printf 'Install with Nix: `nix run github:%s/v%s`\n\n' "$REL_REPO" "$v"
  # shellcheck disable=SC2016 # the backticks are Markdown
  printf 'Built from commit `%s`. The workspace version and CHANGELOG.md still show the previous release until the bump PR merges.\n\n' "$s"
  printf '### Changes\n\n'
  if [[ -n $list ]]; then printf '%s\n\n' "$list"; else printf '(none)\n\n'; fi
  if [[ -n $prev ]]; then
    printf 'Full changes: https://github.com/%s/compare/v%s...v%s\n' "$REL_REPO" "$prev" "$v"
  else
    printf 'First release. Commit: https://github.com/%s/commit/%s\n' "$REL_REPO" "$s"
  fi
}

# One section of CHANGELOG.md: X (CalVer), SHA (commit of vX), PREVSHA ('' for the first).
rel_changelog_section() {
  local x=$1 sha=$2 prevsha=$3 list
  list=$(rel_commit_list "$prevsha" "$sha") || return 1
  printf '## %s\n\n' "$x"
  if [[ -n $list ]]; then printf '%s\n\n' "$list"; else printf '(no changes listed)\n\n'; fi
}
