#!/usr/bin/env bash
# Regression tests of scripts/sccache-generations.sh against a mock `gh`
# (no network, no token): which cache entries are counted, kept and deleted.
#
# The fixtures use the shape of the real API (`id`, `ref`, `key`,
# `size_in_bytes`, ...) and are listed the way `gh api --paginate --slurp`
# returns them: an array of pages. The mock records every DELETE; each case
# states the exact set of ids that may be deleted, so a deletion of a newest
# generation, of another ref's entry or of a similar-looking key fails it.
set -euo pipefail
cd "$(dirname "$0")/../.."
work=$(mktemp -d "${TMPDIR:-/tmp}/test-sccache-generations.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
script=$PWD/scripts/sccache-generations.sh

mkdir -p "$work/bin"
cat > "$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
# Mock gh: the listing is $MOCK_GH_LIST (the slurped pages) unless MOCK_GH_LIST_FAILS
# is set; every DELETE is appended to $MOCK_GH_DELETES and fails for the ids
# in $MOCK_GH_DELETE_FAILS.
set -euo pipefail
args=" $* "
case "$args" in
  *" api "*"--method DELETE"*)
    id=${*: -1}
    id=${id##*/}
    echo "$id" >> "$MOCK_GH_DELETES"
    [[ " ${MOCK_GH_DELETE_FAILS:-} " != *" $id "* ]] || exit 1
    echo '{}' ;;
  *" api "*"--method GET"*)
    [[ "$args" == *" --paginate "* && "$args" == *" --slurp "* ]] || { echo "mock gh: the listing must be paginated and slurped" >&2; exit 2; }
    [[ "$args" == *" ref=refs/heads/main "* && "$args" == *" key=evorch-ci-sccache-v1- "* ]] || { echo "mock gh: the listing must ask for main and the namespace" >&2; exit 2; }
    [[ -z "${MOCK_GH_LIST_FAILS:-}" ]] || { echo "mock gh: HTTP 502" >&2; exit 1; }
    cat "$MOCK_GH_LIST" ;;
  *) echo "mock gh: unexpected call: $*" >&2; exit 2 ;;
esac
EOF
chmod +x "$work/bin/gh"

tool_a=$(printf 'a%.0s' {1..64})
tool_b=$(printf 'b%.0s' {1..64})
key() { # <purpose> <os> <arch> <tool> <sc> <gen>
  echo "evorch-ci-sccache-v1-$1-$2-$3-$4-sc$5-g$6"
}
entry() { # <id> <ref> <key> <bytes>
  jq -cn --argjson id "$1" --arg ref "$2" --arg key "$3" --argjson bytes "$4" \
    '{id: $id, ref: $ref, key: $key, size_in_bytes: $bytes, version: "v", created_at: "2026-11-28T00:00:00Z", last_accessed_at: "2026-11-28T00:00:00Z"}'
}
main=refs/heads/main
pk() { key product-release Linux X64 "$tool_a" 0.18.0 "$1"; } # product-release, the current toolchain

# Writes the slurped listing of the given entries (JSON lines) on one page.
listing() { # <file> <entry...>
  local file=$1
  shift
  printf '%s\n' "$@" | jq -s '[{total_count: length, actions_caches: .}]' > "$file"
}

fails=0
case_dir() { # <name>: a clean case directory, printed
  local d="$work/$1"
  rm -rf "$d"
  mkdir -p "$d"
  : > "$d/deletes"
  echo "$d"
}
run_prune() { # <case dir>: runs prune in the case, exit status in $d/status
  local d=$1 status=0
  PATH="$work/bin:$PATH" GITHUB_REPOSITORY=turtton/evorch GITHUB_STEP_SUMMARY="$d/summary" \
    MOCK_GH_LIST="$d/list.json" MOCK_GH_DELETES="$d/deletes" "$script" prune > "$d/out" 2>&1 || status=$?
  echo "$status" > "$d/status"
}
expect_deletes() { # <what> <case dir> <ids sorted, space separated> <status>
  local what=$1 d=$2 want=$3 status=$4 got
  got=$(sort -n "$d/deletes" | tr '\n' ' ' | sed 's/ $//')
  if [[ "$got" != "$want" ]]; then
    echo "FAIL: $what: deleted [$got], expected [$want]" >&2
    sed 's/^/  | /' "$d/out" >&2
    fails=$((fails + 1))
  fi
  if [[ "$(cat "$d/status")" != "$status" ]]; then
    echo "FAIL: $what: exit status $(cat "$d/status"), expected $status" >&2
    sed 's/^/  | /' "$d/out" >&2
    fails=$((fails + 1))
  fi
}
expect_summary() { # <what> <case dir> <fixed string>
  grep -qF -- "$3" "$2/summary" || { echo "FAIL: $1: the summary lacks: $3" >&2; sed 's/^/  | /' "$2/summary" >&2; fails=$((fails + 1)); }
}

# 9 and 10 are compared as numbers, not as text.
d=$(case_dir nine-ten)
listing "$d/list.json" "$(entry 1 $main "$(pk 9)" 100)" "$(entry 2 $main "$(pk 10)" 200)" "$(entry 3 $main "$(pk 8)" 50)"
run_prune "$d"
expect_deletes "g9 and g8 are older than g10" "$d" "1 3" 0
expect_summary "the kept entry is named" "$d" "2 (g10, 200)"
expect_summary "the deleted count and bytes are reported" "$d" "deleted 2 cache(s), 150 bytes; 0 deletion(s) failed."
d=$(case_dir hundred)
listing "$d/list.json" "$(entry 1 $main "$(pk 99)" 1)" "$(entry 2 $main "$(pk 100)" 1)" "$(entry 3 $main "$(pk 1000)" 1)"
run_prune "$d"
expect_deletes "numeric order past a digit boundary" "$d" "1 2" 0

# One generation, and an empty namespace: nothing is deleted, and the summary still says so.
d=$(case_dir single)
listing "$d/list.json" "$(entry 7 $main "$(pk 5)" 123)"
run_prune "$d"
expect_deletes "a single generation is kept" "$d" "" 0
expect_summary "zero deletions are reported" "$d" "deleted 0 cache(s), 0 bytes; 0 deletion(s) failed."
expect_summary "the kept generation is reported" "$d" "7 (g5, 123)"
d=$(case_dir empty)
printf '[{"total_count":0,"actions_caches":[]}]\n' > "$d/list.json"
run_prune "$d"
expect_deletes "an empty namespace" "$d" "" 0
expect_summary "an empty namespace is reported" "$d" "deleted 0 cache(s), 0 bytes; 0 deletion(s) failed."

# Another ref is neither counted nor deleted, whatever its number.
d=$(case_dir other-ref)
listing "$d/list.json" "$(entry 1 $main "$(pk 4)" 10)" "$(entry 2 $main "$(pk 5)" 10)" \
  "$(entry 3 refs/heads/feature "$(pk 1)" 10)" "$(entry 4 refs/pull/9/merge "$(pk 2)" 10)" "$(entry 5 refs/heads/mainx "$(pk 3)" 10)"
run_prune "$d"
expect_deletes "only the main entry older than the newest main one" "$d" "1" 0
d=$(case_dir other-ref-newest)
listing "$d/list.json" "$(entry 1 $main "$(pk 4)" 10)" "$(entry 2 refs/pull/9/merge "$(pk 400)" 10)"
run_prune "$d"
expect_deletes "a newer generation on another ref does not retire main's" "$d" "" 0

# Similar keys are not generations: they are not deleted and do not make
# a real generation look old.
d=$(case_dir similar)
# Every invalid key carries a higher number than the valid ones, so that a key
# accepted by mistake would retire them.
listing "$d/list.json" "$(entry 1 $main "$(pk 3)" 10)" \
  "$(entry 2 $main "evorch-ci-sccache-v2-product-release-Linux-X64-$tool_a-sc0.18.0-g60" 10)" \
  "$(entry 3 $main "$(pk 50)-extra" 10)" \
  "$(entry 4 $main "x$(pk 50)" 10)" \
  "$(entry 5 $main "evorch-ci-sccache-v1-product-release-Linux-X64-${tool_a:1}-sc0.18.0-g60" 10)" \
  "$(entry 6 $main "$(key product-release Linux X64 "$tool_a" 0.18.0 0050)" 10)" \
  "$(entry 7 $main "$(key product-release Linux X64 "$tool_a" 0.18 70)" 10)" \
  "$(entry 8 $main "$(key product-release Linux X64 "${tool_a^^}" 0.18.0 70)" 10)" \
  "$(entry 9 $main "$(key expiry Linux X64 "$tool_a" 0.18.0 60)" 10)" \
  "$(entry 10 $main "$(key product-release-x Linux X64 "$tool_a" 0.18.0 60)" 10)" \
  "$(entry 11 $main "Linux-ci-workspace-v2-0123456789abcdef" 10)" \
  "$(entry 12 $main "$(pk 1)9999999999999999" 10)" \
  "$(entry 15 $main "$(pk 50)"$'\n' 10)" \
  "$(entry 16 $main "$(pk 50)"$'\n'"junk" 10)" \
  "$(entry 17 $main "junk"$'\n'"$(pk 50)" 10)" \
  "$(entry 18 $main "$(pk 50)"$'\r' 10)" \
  "$(entry 13 $main "$(pk 1)" 10)" "$(entry 14 $main "$(pk 3)" 10)"
run_prune "$d"
expect_deletes "only the valid older generation is deleted" "$d" "13" 0
d=$(case_dir similar-only)
listing "$d/list.json" "$(entry 2 $main "evorch-ci-sccache-v2-product-release-Linux-X64-$tool_a-sc0.18.0-g1" 10)" \
  "$(entry 9 $main "$(key expiry Linux X64 "$tool_a" 0.18.0 1)" 10)" "$(entry 11 $main "Linux-ci-workspace-v2-0123456789abcdef" 10)"
run_prune "$d"
expect_deletes "similar keys alone are untouched" "$d" "" 0

# A listing that is not whole and consistent deletes nothing, whatever the entries look like.
bad_listing() { # <case name> <what> <slurped pages JSON>
  local d
  d=$(case_dir "$1")
  echo "$3" > "$d/list.json"
  run_prune "$d"
  expect_deletes "$2" "$d" "" 1
  expect_summary "$2: the summary says nothing is confirmed" "$d" "deleted 0 cache(s), 0 bytes; 0 deletion(s) failed. Kept: unconfirmed."
}
e1=$(entry 1 $main "$(pk 1)" 10)
e2=$(entry 2 $main "$(pk 2)" 10)
e3=$(entry 3 $main "$(pk 3)" 10)
e4=$(entry 4 $main "$(pk 4)" 10)
pages() { # <total of page 1> <entries of page 1 (JSON array)> <total of page 2> <entries of page 2>
  jq -cn --argjson t1 "$1" --argjson a "$2" --argjson t2 "$3" --argjson b "$4" '[{total_count: $t1, actions_caches: $a}, {total_count: $t2, actions_caches: $b}]'
}
bad_listing dup-id-missing-id "two pages with a duplicate id and another id missing" "$(pages 3 "[$e1,$e2]" 3 "[$e2]")"
bad_listing pages-disagree "pages that disagree on the total" "$(pages 3 "[$e1,$e2]" 4 "[$e3]")"
bad_listing extra-entry "more entries than the total" "$(pages 2 "[$e1,$e2]" 2 "[$e3]")"
bad_listing no-size "an entry without size_in_bytes" "$(pages 2 "[$e1]" 2 "[$(jq -c 'del(.size_in_bytes)' <<< "$e2")]")"
bad_listing no-ref "an entry without ref" "$(pages 2 "[$e1]" 2 "[$(jq -c 'del(.ref)' <<< "$e2")]")"
bad_listing no-key "an entry without key" "$(pages 2 "[$e1]" 2 "[$(jq -c 'del(.key)' <<< "$e2")]")"
bad_listing string-id "an entry whose id is a string" "$(pages 2 "[$e1]" 2 "[$(jq -c '.id = "2"' <<< "$e2")]")"
bad_listing not-an-object "an entry that is not an object" "$(pages 2 "[$e1]" 2 '["x"]')"
bad_listing page-not-object "a page that is not an object" '[1]'
bad_listing no-total "a page without a total" '[{"actions_caches":[]}]'
d=$(case_dir whole-two-pages)
pages 4 "[$e1,$e2]" 4 "[$e3,$e4]" > "$d/list.json"
run_prune "$d"
expect_deletes "a whole two-page listing is used" "$d" "1 2 3" 0

# A tie on the highest number keeps every tied entry.
d=$(case_dir tie)
listing "$d/list.json" "$(entry 1 $main "$(pk 6)" 10)" "$(entry 2 $main "$(key product-release Linux X64 "$tool_b" 0.18.0 6)" 10)" "$(entry 3 $main "$(pk 5)" 10)"
run_prune "$d"
expect_deletes "both newest entries are kept" "$d" "3" 0

# An older toolchain or sccache version is retired like any older generation, and
# a purpose, OS or architecture keeps its own newest.
d=$(case_dir toolchain)
listing "$d/list.json" "$(entry 1 $main "$(key product-release Linux X64 "$tool_b" 0.17.0 5)" 10)" "$(entry 2 $main "$(pk 8)" 10)" \
  "$(entry 3 $main "$(pk 3)" 10)" "$(entry 4 $main "$(key product-release macOS ARM64 "$tool_a" 0.18.0 1)" 10)" \
  "$(entry 5 $main "$(key product-release Linux ARM64 "$tool_a" 0.18.0 2)" 10)"
run_prune "$d"
expect_deletes "older toolchains go, other OS and architecture keep their newest" "$d" "1 3" 0

# The listing cannot be trusted: nothing is deleted and the job fails.
d=$(case_dir list-fails)
listing "$d/list.json" "$(entry 1 $main "$(pk 1)" 10)" "$(entry 2 $main "$(pk 2)" 10)"
PATH="$work/bin:$PATH" GITHUB_REPOSITORY=turtton/evorch GITHUB_STEP_SUMMARY="$d/summary" MOCK_GH_LIST="$d/list.json" \
  MOCK_GH_DELETES="$d/deletes" MOCK_GH_LIST_FAILS=1 "$script" prune > "$d/out" 2>&1 && echo 0 > "$d/status" || echo $? > "$d/status"
expect_deletes "a listing that fails" "$d" "" 1
expect_summary "a failed listing reports zero deletions and unconfirmed kept ids" "$d" "deleted 0 cache(s), 0 bytes; 0 deletion(s) failed. Kept: unconfirmed."
d=$(case_dir short-listing)
jq '.[0].total_count = 5' <<< "$(jq -s '[{total_count: length, actions_caches: .}]' <<< "$(entry 1 $main "$(pk 1)" 10)
$(entry 2 $main "$(pk 2)" 10)")" > "$d/list.json"
run_prune "$d"
expect_deletes "a listing with fewer entries than its total" "$d" "" 1
d=$(case_dir malformed)
echo '{"message":"Bad credentials"}' > "$d/list.json"
run_prune "$d"
expect_deletes "an error body instead of the listing" "$d" "" 1
d=$(case_dir empty-output)
: > "$d/list.json"
run_prune "$d"
expect_deletes "an empty listing output" "$d" "" 1

# Several pages are gathered into one listing.
d=$(case_dir pages)
{
  jq -cn --argjson a "$(entry 1 $main "$(pk 1)" 10)" '{total_count: 3, actions_caches: [$a]}'
  jq -cn --argjson a "$(entry 2 $main "$(pk 2)" 10)" --argjson b "$(entry 3 $main "$(pk 3)" 10)" '{total_count: 3, actions_caches: [$a, $b]}'
} | jq -s . > "$d/list.json"
run_prune "$d"
expect_deletes "a listing over two pages" "$d" "1 2" 0

# A deletion that fails does not stop the others and fails the job, and the
# failure is reported.
d=$(case_dir delete-fails)
listing "$d/list.json" "$(entry 1 $main "$(pk 1)" 10)" "$(entry 2 $main "$(pk 2)" 20)" "$(entry 3 $main "$(pk 3)" 30)"
PATH="$work/bin:$PATH" GITHUB_REPOSITORY=turtton/evorch GITHUB_STEP_SUMMARY="$d/summary" MOCK_GH_LIST="$d/list.json" \
  MOCK_GH_DELETES="$d/deletes" MOCK_GH_DELETE_FAILS=1 "$script" prune > "$d/out" 2>&1 && echo 0 > "$d/status" || echo $? > "$d/status"
expect_deletes "a deletion that fails" "$d" "1 2" 1
expect_summary "the successful deletion is counted" "$d" "deleted 1 cache(s), 20 bytes; 1 deletion(s) failed."

# count: what the save decision reads.
d=$(case_dir count)
listing "$d/list.json" "$(entry 1 $main "$(pk 9)" 10)" "$(entry 2 $main "$(key product-release Linux X64 "$tool_b" 0.17.0 12)" 10)" \
  "$(entry 3 refs/heads/feature "$(pk 99)" 10)" "$(entry 4 $main "$(key product-release macOS ARM64 "$tool_a" 0.18.0 77)" 10)"
jq '[.[0].actions_caches[]]' "$d/list.json" > "$d/entries.json"
[[ "$("$script" count "$d/entries.json" product-release)" == "3 77" ]] || { echo "FAIL: the purpose counts every OS, architecture and toolchain" >&2; fails=$((fails + 1)); }
[[ "$("$script" count "$d/entries.json" expiry)" == "0 0" ]] || { echo "FAIL: count of a purpose with no entry" >&2; fails=$((fails + 1)); }
[[ "$("$script" count "$d/entries.json" runtime-debug)" == "0 0" ]] || { echo "FAIL: count of a purpose with no entry" >&2; fails=$((fails + 1)); }
[[ "$("$script" count "$d/entries.json" nix-check)" == "0 0" ]] || { echo "FAIL: count of a purpose that is not introduced" >&2; fails=$((fails + 1)); }
# The retention unit stays the purpose, OS and architecture: the macOS entry is its own newest.
d=$(case_dir platform-units)
listing "$d/list.json" "$(entry 1 $main "$(pk 9)" 10)" "$(entry 2 $main "$(key product-release macOS ARM64 "$tool_a" 0.18.0 3)" 10)" "$(entry 3 $main "$(pk 12)" 10)"
run_prune "$d"
expect_deletes "each OS and architecture keeps its own newest" "$d" "1" 0
# The expiry and runtime-debug purposes are retired like product-release, each keeping
# its own newest; a purpose that is not introduced is never touched.
ek() { key expiry Linux X64 "$tool_a" 0.18.0 "$1"; }
d=$(case_dir expiry)
listing "$d/list.json" "$(entry 1 $main "$(ek 20)" 100)" "$(entry 2 $main "$(ek 31)" 200)" "$(entry 3 $main "$(ek 9)" 50)" \
  "$(entry 4 $main "$(pk 40)" 10)" "$(entry 5 $main "$(pk 41)" 10)" \
  "$(entry 6 $main "$(key runtime-debug Linux X64 "$tool_a" 0.18.0 1)" 10)" "$(entry 7 $main "$(key runtime-debug Linux X64 "$tool_a" 0.18.0 2)" 10)" \
  "$(entry 8 refs/heads/feature "$(ek 99)" 10)" \
  "$(entry 9 $main "$(key nix-check Linux X64 "$tool_a" 0.18.0 1)" 10)" "$(entry 10 $main "$(key nix-check Linux X64 "$tool_a" 0.18.0 2)" 10)"
run_prune "$d"
expect_deletes "expiry, product-release and runtime-debug each keep their newest, a purpose not introduced is not touched" "$d" "1 3 4 6" 0
expect_summary "the expiry generation kept is named" "$d" "2 (g31, 200)"
expect_summary "the runtime-debug generation kept is named" "$d" "7 (g2, 10)"
expect_summary "the deleted bytes are reported" "$d" "deleted 4 cache(s), 170 bytes; 0 deletion(s) failed."
d=$(case_dir expiry-count)
listing "$d/list.json" "$(entry 1 $main "$(ek 20)" 100)" "$(entry 2 $main "$(ek 31)" 200)" "$(entry 3 $main "$(pk 40)" 10)"
jq '[.[0].actions_caches[]]' "$d/list.json" > "$d/entries.json"
[[ "$("$script" count "$d/entries.json" expiry)" == "2 31" ]] || { echo "FAIL: expiry counts its own generations only" >&2; fails=$((fails + 1)); }
[[ "$("$script" count "$d/entries.json" product-release)" == "1 40" ]] || { echo "FAIL: product-release does not count expiry generations" >&2; fails=$((fails + 1)); }

if ((fails > 0)); then
  echo "$fails failure(s)" >&2
  exit 1
fi
echo "sccache generations: passed"
