#!/usr/bin/env bash
# Fixture of the tests of scripts/release/ci/*.sh (sourced, not run). It builds on
# release_ops_fixture.sh (bare remote, work clone, keys, the git/gh/date stubs of U2)
# and wraps three of its stubs; nothing here touches the network, cargo or nix.
#
# The new stubs sit in front of the U2 ones, which stay reachable as git-u2, gh-tags
# and date-u2:
#   git   records `git fetch ...`, then the U2 git (FXC_PRE_PUSH_HOOK runs before a push).
#   date  FXC_NOW_SEQ="E1 E2 ..": the k-th `date -u +%s` answers the k-th value (the last
#         one repeats) and is recorded as `date k E`; otherwise the U2 date.
#   gh    answers from the bare repository and from $FX_STATE/releases.json, prs.json
#         and checks.json. Every call is recorded; a call that writes is recorded with
#         the prefix `WRITE `. `gh api repos/turtton/evorch/git/tags/<oid>` is U2's.
#
# Switches of the gh stub (environment, cleared by fxc_reset):
#   FXC_FAIL="releases check_runs commits ref post_refs graphql release_tag release_create
#             pr_list pr_create pr_view"   these calls fail
#   FXC_HOOK_<call>=<command>   runs once, right before the call (call: git_tags
#         check_runs post_refs graphql release_create pr_create); FXC_AFTER_post_refs runs
#         once right after the ref was created
#   FXC_POST_LOSE=1             POST git/refs creates the ref and reports a failure
#   FXC_RELEASE_LOSE=1          `release create` creates the Release and reports a failure
#   FXC_COMMIT_VERIFIED=true|false|missing, FXC_COMMIT_PARENTS="<sha> ..."|none,
#   FXC_REF_SHA, FXC_PR_HEAD_OID   answers of commits/<C>, git/ref/heads/... and the PR
# fxc_advance_main puts a second commit M1 on the remote main behind the back of the work clone.

# shellcheck disable=SC2034 # FX_M1 is read by the tests that source this file
# shellcheck source=scripts/tests/release_ops_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_fixture.sh"

fxc_init() {
  fx_init
  local b=$FX_WORK/bin
  mv "$b/gh" "$b/gh-tags" && mv "$b/git" "$b/git-u2" && mv "$b/date" "$b/date-u2" || exit 1
  mkdir -p "$FX_WORK/lib" || exit 1
  fxc_write_stubs || exit 1
}

fxc_write_stubs() {
  local b=$FX_WORK/bin
  cat >"$FX_WORK/lib/hooks.sh" <<'EOF'
# A hook runs once per reset; its marker lives in $FX_STATE.
fxc_hook() { # NAME
  local var=FXC_HOOK_$1 mark=$FX_STATE/hook.$1
  [[ -n ${!var:-} && ! -e $mark ]] || return 0
  : >"$mark"
  eval "${!var}"
}
fxc_after() { # NAME
  local var=FXC_AFTER_$1 mark=$FX_STATE/after.$1
  [[ -n ${!var:-} && ! -e $mark ]] || return 0
  : >"$mark"
  eval "${!var}"
}
fxc_failing() { [[ " ${FXC_FAIL:-} " == *" $1 "* ]]; }
EOF
  cat >"$b/date" <<'EOF'
#!/usr/bin/env bash
if [[ "$*" == "-u +%s" && -n ${FXC_NOW_SEQ:-} ]]; then
  read -r -a seq <<<"$FXC_NOW_SEQ"
  n=$(($(cat "$FX_STATE/date.n" 2>/dev/null || echo 0) + 1))
  echo "$n" >"$FX_STATE/date.n"
  i=$((n - 1))
  ((i < ${#seq[@]})) || i=$((${#seq[@]} - 1))
  echo "date $n ${seq[i]}" >>"$FX_CALLS"
  echo "${seq[i]}"
  exit 0
fi
exec "$FX_WORK/bin/date-u2" "$@"
EOF
  cat >"$b/git" <<'EOF'
#!/usr/bin/env bash
source "$FX_WORK/lib/hooks.sh"
case ${1:-} in
  fetch) echo "git $*" >>"$FX_CALLS" ;;
  push) [[ -n ${FXC_PRE_PUSH_HOOK:-} && ! -e $FX_STATE/hook.pre_push ]] && { : >"$FX_STATE/hook.pre_push"; eval "$FXC_PRE_PUSH_HOOK"; } ;;
esac
exec "$FX_WORK/bin/git-u2" "$@"
EOF
  cat >"$b/gh" <<'EOF'
#!/usr/bin/env bash
source "$FX_WORK/lib/hooks.sh"
bare() { "$FX_REAL_GIT" --git-dir="$FX_BARE" "$@"; }
log() { echo "gh $*" >>"$FX_CALLS"; }
logw() { echo "WRITE gh $*" >>"$FX_CALLS"; }
fail() { echo "simulated: gh $1 failed" >&2; exit 1; }
notfound() { echo '{"message":"Not Found"}'; exit 1; }
releases=$FX_STATE/releases.json prs=$FX_STATE/prs.json
all=$*

api() {
  local method='' endpoint='' input='' f k
  local -A fld=()
  while (($#)); do
    case $1 in
      --paginate) shift ;;
      -X) method=$2; shift 2 ;;
      -f) k=${2%%=*}; fld[$k]=${2#*=}; shift 2 ;;
      --input) input=$2; shift 2 ;;
      *) endpoint=$1; shift ;;
    esac
  done
  if [[ -z $method ]]; then
    if [[ -n $input || ${#fld[@]} -gt 0 ]]; then method=POST; else method=GET; fi
  fi
  local query='' per=30
  [[ $endpoint == *\?* ]] && query=${endpoint#*\?}
  endpoint=${endpoint%%\?*}
  [[ $query =~ per_page=([0-9]+) ]] && per=${BASH_REMATCH[1]}
  case $endpoint in
    repos/turtton/evorch/pulls)
      # Like GitHub: the first per_page items, or with --paginate every page, one array each.
      log "$all"
      fxc_failing pr_list && fail pr_list
      if [[ $all == *--paginate* ]]; then
        jq -c --argjson n "$per" '[.[] | select(.state == "OPEN") | {head: {ref: .headRefName}}] | . as $a | if length == 0 then [] else [range(0; length; $n) | $a[.:(. + $n)]] end | .[]' "$prs"
      else
        jq -c --argjson n "$per" '[.[] | select(.state == "OPEN") | {head: {ref: .headRefName}}][:$n]' "$prs"
      fi
      ;;
    repos/turtton/evorch/git/tags/*)
      fxc_hook git_tags
      exec "$FX_WORK/bin/gh-tags" api "$endpoint"
      ;;
    repos/turtton/evorch/git/refs)
      [[ $method == POST ]] || exit 64
      logw "$all"
      fxc_hook post_refs
      fxc_failing post_refs && fail post_refs
      bare update-ref "${fld[ref]}" "${fld[sha]}" '' 2>/dev/null || { echo '{"message":"Reference already exists"}'; exit 1; }
      fxc_after post_refs
      [[ ${FXC_POST_LOSE:-} == 1 ]] && { echo 'simulated: the response was lost' >&2; exit 1; }
      jq -n --arg r "${fld[ref]}" --arg s "${fld[sha]}" '{ref: $r, object: {sha: $s, type: "commit"}}'
      ;;
    repos/turtton/evorch/git/ref/*)
      log "$all"
      fxc_failing ref && fail ref
      local sha
      sha=${FXC_REF_SHA:-$(bare rev-parse -q --verify "refs/${endpoint#repos/turtton/evorch/git/ref/}")} || notfound
      jq -n --arg r "refs/${endpoint#repos/turtton/evorch/git/ref/}" --arg s "$sha" '{ref: $r, object: {sha: $s, type: "commit"}}'
      ;;
    repos/turtton/evorch/releases/tags/*)
      log "$all"
      fxc_failing release_tag && fail release_tag
      jq -e --arg t "${endpoint##*/}" 'map(select(.tag_name == $t)) | first // empty' "$releases" || notfound
      ;;
    repos/turtton/evorch/releases)
      log "$all"
      fxc_failing releases && fail releases
      cat "$releases"
      ;;
    repos/turtton/evorch/commits/*/check-runs)
      log "$all"
      fxc_hook check_runs
      fxc_failing check_runs && fail check_runs
      if [[ -e $FX_STATE/checks.json ]]; then
        cat "$FX_STATE/checks.json"
      else
        echo '{"check_runs":[{"name":"ci","status":"completed","conclusion":"success","app":{"slug":"github-actions"}},{"name":"nix-build","status":"completed","conclusion":"success","app":{"slug":"github-actions"}}]}'
      fi
      ;;
    repos/turtton/evorch/commits/*)
      log "$all"
      fxc_failing commits && fail commits
      local sha=${endpoint##*/} parents
      bare cat-file -e "$sha^{commit}" 2>/dev/null || notfound
      if [[ -n ${FXC_COMMIT_PARENTS:-} ]]; then parents=${FXC_COMMIT_PARENTS}; else parents=$(bare rev-list --parents -n 1 "$sha" | cut -d' ' -f2-); fi
      [[ $parents == none ]] && parents=''
      jq -n --arg sha "$sha" --arg v "${FXC_COMMIT_VERIFIED:-true}" --arg nop "${FXC_COMMIT_PARENTS:-}" --arg p "$parents" '
        {sha: $sha, parents: ($p | split(" ") | map(select(. != "")) | map({sha: .}))}
        + (if $v == "missing" then {commit: {}} else {commit: {verification: {verified: ($v == "true"), reason: "valid"}}} end)
        | if $nop == "none" then del(.parents) else . end'
      ;;
    graphql)
      logw "$all"
      fxc_hook graphql
      fxc_failing graphql && fail graphql
      local n br exp head idx path blob tree c headline i
      n=$(($(cat "$FX_STATE/graphql.n" 2>/dev/null || echo 0) + 1))
      echo "$n" >"$FX_STATE/graphql.n"
      cp "$input" "$FX_STATE/graphql.$n.json"
      br=$(jq -r .variables.input.branch.branchName "$input")
      exp=$(jq -r .variables.input.expectedHeadOid "$input")
      headline=$(jq -r .variables.input.message.headline "$input")
      head=$(bare rev-parse -q --verify "refs/heads/$br") || { echo '{"errors":[{"message":"no such branch"}]}'; exit 1; }
      [[ $head == "$exp" ]] || { echo '{"errors":[{"message":"expectedHeadOid does not match"}]}'; exit 1; }
      idx=$FX_STATE/index.$n
      export GIT_INDEX_FILE=$idx
      bare read-tree "$head"
      for ((i = 0; i < $(jq '.variables.input.fileChanges.additions | length' "$input"); i++)); do
        path=$(jq -r ".variables.input.fileChanges.additions[$i].path" "$input")
        blob=$(jq -r ".variables.input.fileChanges.additions[$i].contents" "$input" | base64 -d | bare hash-object -w --stdin)
        bare update-index --add --cacheinfo "100644,$blob,$path"
      done
      tree=$(bare write-tree)
      c=$(bare commit-tree "$tree" -p "$head" -m "$headline")
      bare update-ref "refs/heads/$br" "$c" "$head"
      rm -f "$idx"
      jq -n --arg c "$c" '{data: {createCommitOnBranch: {commit: {oid: $c}}}}'
      ;;
    *) echo "gh stub: unexpected: $all" >&2; exit 64 ;;
  esac
}

case ${1:-} in
  api) shift; api "$@" ;;
  release)
    [[ ${2:-} == create ]] || { echo "gh stub: unexpected: $all" >&2; exit 64; }
    shift 2
    tag=$1 title='' notes='' verify=false
    shift
    while (($#)); do
      case $1 in
        --verify-tag) verify=true; shift ;;
        --title) title=$2; shift 2 ;;
        --notes-file) notes=$2; shift 2 ;;
        *) echo "gh stub: unexpected release option: $1" >&2; exit 64 ;;
      esac
    done
    logw "$all"
    fxc_hook release_create
    fxc_failing release_create && fail release_create
    [[ $verify == true ]] && { bare rev-parse -q --verify "refs/tags/$tag" >/dev/null || { echo "tag $tag does not exist" >&2; exit 1; }; }
    jq -e --arg t "$tag" 'any(.[]; .tag_name == $t)' "$releases" >/dev/null && { echo 'Release already exists' >&2; exit 1; }
    jq --arg t "$tag" --arg n "$title" --rawfile b "$notes" '. + [{tag_name: $t, draft: false, name: $n, body: $b}]' "$releases" >"$releases.new" && mv "$releases.new" "$releases"
    [[ ${FXC_RELEASE_LOSE:-} == 1 ]] && { echo 'simulated: the response was lost' >&2; exit 1; }
    echo "https://github.com/turtton/evorch/releases/tag/$tag"
    ;;
  pr)
    sub=${2:-}
    shift 2
    case $sub in
      create)
        head='' base='' title=''
        while (($#)); do
          case $1 in
            --head) head=$2; shift 2 ;;
            --base) base=$2; shift 2 ;;
            --title) title=$2; shift 2 ;;
            --body) shift 2 ;;
            *) echo "gh stub: unexpected pr option: $1" >&2; exit 64 ;;
          esac
        done
        logw "$all"
        fxc_hook pr_create
        fxc_failing pr_create && fail pr_create
        n=$(($(jq length "$prs") + 1))
        oid=${FXC_PR_HEAD_OID:-$(bare rev-parse -q --verify "refs/heads/$head")}
        jq --arg u "https://github.com/turtton/evorch/pull/$n" --arg h "$head" --arg b "$base" --arg o "$oid" \
          '. + [{url: $u, headRefName: $h, baseRefName: $b, headRefOid: $o, state: "OPEN"}]' "$prs" >"$prs.new" && mv "$prs.new" "$prs"
        echo "https://github.com/turtton/evorch/pull/$n"
        ;;
      view)
        log "$all"
        fxc_failing pr_view && fail pr_view
        jq -e --arg u "$1" 'map(select(.url == $u)) | first | {headRefOid, headRefName, baseRefName, state}' "$prs" || notfound
        ;;
      *) echo "gh stub: unexpected: $all" >&2; exit 64 ;;
    esac
    ;;
  *) echo "gh stub: unexpected: $all" >&2; exit 64 ;;
esac
EOF
  chmod +x "$b/date" "$b/git" "$b/gh"
}

# The initial state of main: version 0.1.0, two members, a lock file with the member
# entries, an external crate and a path dependency that is not a member (both 0.1.0),
# and no CHANGELOG.md.
fxc_layout() {
  (
    cd "$FX_WORK/work" || exit 1
    mkdir -p crates/a crates/b
    cat >Cargo.toml <<'EOF'
[workspace]
resolver = "2"
members = ["crates/*"]

[workspace.package]
version = "0.1.0"
edition = "2024"

[workspace.dependencies]
serde = "1"
EOF
    printf '[package]\nname = "evo-a"\nversion.workspace = true\n' >crates/a/Cargo.toml
    printf '[package]\nname = "evo-b"\nversion.workspace = true\n' >crates/b/Cargo.toml
    cat >Cargo.lock <<'EOF'
# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "evo-a"
version = "0.1.0"
dependencies = [
 "ext",
 "helper",
]

[[package]]
name = "evo-b"
version = "0.1.0"

[[package]]
name = "ext"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"

[[package]]
name = "helper"
version = "0.1.0"
EOF
    "$FX_REAL_GIT" add -A
    "$FX_REAL_GIT" commit -q -m 'workspace layout'
    "$FX_REAL_GIT" push -q origin main
  ) || exit 1
  FX_S=$("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse main)
  "$FX_REAL_GIT" -C "$FX_WORK/other" pull -q --ff-only
}

# main moves to the version T0 with a CHANGELOG.md that has `## T0` (the state after a
# bump PR was merged).
fxc_main_calver() { # T0
  (
    cd "$FX_WORK/work" || exit 1
    sed -i "s/^version = \"0.1.0\"/version = \"$1\"/" Cargo.toml
    awk -v t="$1" '/^name = "evo-/ { m = 1 } /^name = / && !/evo-/ { m = 0 } m && /^version = "0.1.0"/ { print "version = \"" t "\""; next } { print }' Cargo.lock >Cargo.lock.new && mv Cargo.lock.new Cargo.lock
    printf '# Changelog\n\n## %s\n\n- earlier\n' "$1" >CHANGELOG.md
    "$FX_REAL_GIT" add -A
    "$FX_REAL_GIT" commit -q -m "chore(release): set version to $1"
    "$FX_REAL_GIT" push -q origin main
  ) || exit 1
  FX_S=$("$FX_REAL_GIT" -C "$FX_WORK/work" rev-parse main)
  "$FX_REAL_GIT" -C "$FX_WORK/other" pull -q --ff-only
}

# Another commit M1 on the remote main (made from the second clone): the work clone
# keeps the work tree of M0. M1 changes the three files the bump PR rewrites, each in a
# place the bump does not touch. Sets FX_M1.
fxc_advance_main() {
  (
    cd "$FX_WORK/other" || exit 1
    "$FX_REAL_GIT" pull -q --ff-only
    sed -i 's#^edition = "2024"#edition = "2024"\nhomepage = "https://example.invalid"#' Cargo.toml
    printf '\n[[package]]\nname = "extra"\nversion = "0.1.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "1111111111111111111111111111111111111111111111111111111111111111"\n' >>Cargo.lock
    if [[ -e CHANGELOG.md ]]; then printf -- '- added by M1\n' >>CHANGELOG.md; else printf '# Changelog\n\n## 2020.1.1\n\n- added by M1\n' >CHANGELOG.md; fi
    "$FX_REAL_GIT" add -A
    "$FX_REAL_GIT" commit -q -m 'M1: unrelated changes'
    "$FX_REAL_GIT" push -q origin main
  ) || exit 1
  FX_M1=$("$FX_REAL_GIT" --git-dir="$FX_BARE" rev-parse main)
}

fxc_reset() {
  local v
  fx_reset
  for v in $(compgen -v FXC_); do unset "$v"; done
  rm -f "$FX_WORK/summary"
  : >"$FX_WORK/summary"
  export GITHUB_STEP_SUMMARY=$FX_WORK/summary
  printf '[]' >"$FX_STATE/releases.json"
  printf '[]' >"$FX_STATE/prs.json"
  fxc_layout
  : >"$FX_CALLS"
}

# A valid candidate on S (default: main) named by the time E (default: an hour before FX_NOW).
fxc_candidate() { # [S] [E]
  local s=${1:-$FX_S} e=${2:-$((FX_NOW - 3600))}
  FXC_CAND=candidate/$(fx_ts "$e")
  fx_plant "$FXC_CAND" "$s" "$(fx_candidate_msg "$s" "$(fx_ts "$FX_BUILT")")" "$e"
}
# A lightweight tag vX on S and, with `pub`, a published Release (`draft`: a draft one).
fxc_vtag() { fx_plant_lightweight "v$1" "$2"; }
fxc_release() { # X [pub|draft]
  jq --arg t "v$1" --argjson d "$([[ ${2:-pub} == draft ]] && echo true || echo false)" '. + [{tag_name: $t, draft: $d}]' "$FX_STATE/releases.json" >"$FX_STATE/releases.new" &&
    mv "$FX_STATE/releases.new" "$FX_STATE/releases.json"
}
fxc_pub() { fxc_vtag "$1" "$2"; fxc_release "$1" pub; }

fxc_writes() { grep -cE '^(WRITE |git push)' "$FX_CALLS" || true; }
fxc_snapshot() { # everything the remote side holds
  "$FX_REAL_GIT" --git-dir="$FX_BARE" for-each-ref --format='%(refname) %(objectname)'
  cat "$FX_STATE/releases.json" "$FX_STATE/prs.json"
}
fxc_remote_main() { "$FX_REAL_GIT" --git-dir="$FX_BARE" rev-parse main; }
fxc_date_of() { "$FX_REAL_DATE" -u -d "@$1" +%Y.%-m.%-d; }
fxc_line() { # the line number of the first call-log line that matches the regex $1; empty when none
  awk -v p="$1" '$0 ~ p { print NR; exit }' "$FX_CALLS"
}
# The regexes match call-log lines in this order (each after the previous match).
fxc_in_order() { # <description> <regex>...
  local d=$1 pos=0 p ln
  shift
  for p in "$@"; do
    ln=$(awk -v p="$p" -v from="$pos" 'NR > from && $0 ~ p { print NR; exit }' "$FX_CALLS")
    [[ -n $ln ]] || { fail "$d: [$p] not found after line $pos"; return 0; }
    pos=$ln
  done
}
# The first call-log line that matches $2 is before the first one that matches $3.
fxc_before() { # <description> <regex> <regex>
  local a b
  a=$(fxc_line "$2")
  b=$(fxc_line "$3")
  [[ -n $a && -n $b ]] || { fail "$1: [$2] or [$3] not found"; return 0; }
  ((a < b)) || fail "$1: [$2] (line $a) is not before [$3] (line $b)"
}
