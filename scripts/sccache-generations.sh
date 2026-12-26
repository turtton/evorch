#!/usr/bin/env bash
# The sccache cache generations of CI (the single place that knows the key
# grammar), and their retirement.
#
# A generation is one `actions/cache` entry of one purpose, saved by the main
# push that wrote new sccache entries:
#
#   evorch-ci-sccache-v1-<purpose>-<OS>-<ARCH>-<sha256 of rustc -vV>-sc<version>-g<run number>
#
# (scripts/sccache-ci.sh builds the key). Generations are ordered by the numeric
# run number of the main workflow, whose runs on main are serialised. Only
# entries of `refs/heads/main` whose whole key fits this grammar, for a purpose
# that CI has introduced, are ever looked at: another ref, a similar key, an
# older namespace and every other cache (rust-cache, the Nix and CEF caches,
# apt) are neither counted nor deleted.
#
# Usage:
#   sccache-generations.sh fetch <out.json>
#       List the main caches of the sccache namespace through the API, every
#       page, into a JSON array. Fails (writing nothing) if the listing cannot
#       be read, is incomplete (the pages disagree on the total, or the entries
#       gathered differ from it), has an entry without id, key, ref or size, or
#       repeats an id.
#   sccache-generations.sh count <list.json> <purpose>
#       Print `<n> <max run number>`: the valid generations of that purpose
#       (any OS, architecture, toolchain and sccache version), and the highest
#       run number among them (0 for none).
#   sccache-generations.sh plan <list.json>
#       Print the retention plan as JSON: per (purpose, OS, arch) the kept and
#       the superseded entries. Every entry with the highest run number is kept
#       (a tie keeps all); only strictly lower ones are superseded.
#   sccache-generations.sh prune
#       fetch, plan, delete the superseded entries by id, and write what was kept,
#       what was deleted (count and bytes) and what failed to the job summary.
#       Nothing is deleted when the listing is incomplete.
#
# Environment: GITHUB_REPOSITORY, and GH_TOKEN (actions: read for fetch,
# actions: write for prune).
set -euo pipefail

namespace=evorch-ci-sccache-v1
ref=refs/heads/main
# The purposes whose writers exist in ci.yml. A later purpose is added here by
# the change that introduces its writer.
installed_purposes=(product-release expiry runtime-debug darwin-release)

tmp=$(mktemp -d "${TMPDIR:-/tmp}/sccache-generations.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT

die() { echo "sccache-generations: $*" >&2; exit 1; }

purpose_alternation() {
  local IFS='|'
  echo "${installed_purposes[*]}"
}

# The whole key, anchored at the start and the end of the string (\A and \z: in
# jq's regex dialect ^ and $ also match at line breaks, so a key with a trailing
# or leading line would pass them).
key_regex() {
  printf '%s' "\\A$namespace-(?<purpose>$(purpose_alternation))-(?<os>[A-Za-z0-9]+)-(?<arch>[A-Za-z0-9]+)-(?<tool>[0-9a-f]{64})-sc(?<sc>[0-9]+[.][0-9]+[.][0-9]+)-g(?<gen>[1-9][0-9]{0,14})\\z"
}

# jq filter (reads $re and $ref): the list array -> the valid generations with the key fields split out.
generations_filter() {
  cat <<'EOF'
  [ .[]
    | select(.ref == $ref and (.id | type == "number") and (.key | type == "string"))
    | . as $e
    | (.key | capture($re; "")) as $k
    | { id: $e.id, key: $e.key, bytes: $e.size_in_bytes, purpose: $k.purpose,
        os: $k.os, arch: $k.arch, gen: ($k.gen | tonumber) } ]
EOF
}

# jq with the variables of generations_filter.
jqg() {
  jq --arg re "$(key_regex)" --arg ref "$ref" "$@"
}

fetch() { # <out.json>
  local out=${1:?fetch needs <out.json>} pages="$tmp/pages.json"
  [[ -n "${GITHUB_REPOSITORY:-}" ]] || { echo "sccache-generations: GITHUB_REPOSITORY is required" >&2; return 1; }
  gh api --method GET --paginate --slurp "repos/$GITHUB_REPOSITORY/actions/caches" \
    -f ref="$ref" -f key="$namespace-" -F per_page=100 > "$pages" \
    || { echo "sccache-generations: the cache listing could not be read" >&2; return 1; }
  # The listing is trusted only when it is whole and consistent: every page says
  # the same total, the entries gathered equal that total, every entry carries
  # the fields the decision reads, and no id appears twice (a duplicate would
  # mean another entry is missing).
  jq -e '
    type == "array" and length > 0
    and all(.[]; type == "object" and (.actions_caches | type == "array") and (.total_count | type == "number"))
    and ([.[].total_count] | unique | length) == 1
    and ([.[].actions_caches[]] as $all
      | ($all | length) == .[0].total_count
        and all($all[]; type == "object" and (.id | type == "number") and (.key | type == "string")
                        and (.ref | type == "string") and (.size_in_bytes | type == "number"))
        and ($all | map(.id) | unique | length) == ($all | length))' "$pages" > /dev/null \
    || { echo "sccache-generations: the cache listing is incomplete or inconsistent" >&2; return 1; }
  jq '[.[].actions_caches[]]' "$pages" > "$out"
}

# Every generation of the purpose counts, whatever its OS, architecture, toolchain
# or sccache version: the save decision limits the purpose, not one platform.
count() { # <list.json> <purpose>
  local list=${1:?count needs <list.json>} purpose=${2:?purpose}
  jqg -r --arg p "$purpose" "
    $(generations_filter)
    | map(select(.purpose == \$p))
    | \"\(length) \(map(.gen) | max // 0)\"" "$list"
}

# What is kept is decided per purpose, OS and architecture.
plan() { # <list.json>
  local list=${1:?plan needs <list.json>}
  jqg "
    $(generations_filter)
    | group_by([.purpose, .os, .arch])
    | map((map(.gen) | max) as \$max
        | { purpose: .[0].purpose, os: .[0].os, arch: .[0].arch, newest: \$max,
            kept: map(select(.gen == \$max)) | sort_by(.id),
            superseded: map(select(.gen < \$max)) | sort_by(.gen, .id) })" "$list"
}

prune() {
  local list plan_json summary group id bytes deleted_n=0 deleted_bytes=0 failed_n=0 line
  summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
  list="$tmp/list.json"
  plan_json="$tmp/plan.json"
  if ! fetch "$list"; then
    {
      echo "### sccache generations"
      echo
      echo "The cache listing could not be read completely, so the kept generations cannot be determined."
      echo
      echo "deleted 0 cache(s), 0 bytes; 0 deletion(s) failed. Kept: unconfirmed."
    } >> "$summary"
    return 1
  fi
  plan "$list" > "$plan_json"
  {
    echo "### sccache generations"
    echo
    echo "| purpose | OS/arch | kept (id, run number, bytes) | deleted | failed |"
    echo "| --- | --- | --- | --- | --- |"
  } >> "$summary"
  while read -r group; do
    local purpose os arch kept g_n=0 g_bytes=0 g_failed=''
    purpose=$(jq -r .purpose <<< "$group")
    os=$(jq -r .os <<< "$group")
    arch=$(jq -r .arch <<< "$group")
    kept=$(jq -r '.kept | map("\(.id) (g\(.gen), \(.bytes))") | join(", ")' <<< "$group")
    while read -r line; do
      [[ -n "$line" ]] || continue
      id=${line%% *}
      bytes=${line#* }
      # Never delete what the same plan keeps.
      if jq -e --argjson id "$id" '.kept | any(.id == $id)' <<< "$group" > /dev/null; then
        die "refusing to delete the kept entry $id"
      fi
      if gh api --method DELETE "repos/$GITHUB_REPOSITORY/actions/caches/$id" > /dev/null; then
        g_n=$((g_n + 1))
        g_bytes=$((g_bytes + bytes))
      else
        failed_n=$((failed_n + 1))
        g_failed="$g_failed $id"
      fi
    done < <(jq -r '.superseded[] | "\(.id) \(.bytes)"' <<< "$group")
    deleted_n=$((deleted_n + g_n))
    deleted_bytes=$((deleted_bytes + g_bytes))
    echo "| $purpose | $os/$arch | $kept | $g_n ($g_bytes bytes) | ${g_failed:-none} |" >> "$summary"
  done < <(jq -c '.[]' "$plan_json")
  {
    echo
    echo "deleted $deleted_n cache(s), $deleted_bytes bytes; $failed_n deletion(s) failed."
    if [[ "$(jq length "$plan_json")" == 0 ]]; then
      echo "No sccache generation exists yet."
    fi
  } >> "$summary"
  echo "sccache-generations: deleted $deleted_n cache(s), $deleted_bytes bytes, $failed_n failed" >&2
  [[ "$failed_n" == 0 ]]
}

command -v jq > /dev/null || die "jq is required"
case "${1:-}" in
  fetch) fetch "${2:-}" ;;
  count) count "${2:-}" "${3:-}" ;;
  plan) plan "${2:-}" ;;
  prune) prune ;;
  *) echo "usage: $0 fetch <out.json> | count <list.json> <purpose> | plan <list.json> | prune" >&2; exit 2 ;;
esac
