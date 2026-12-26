#!/usr/bin/env bash
# Regression tests of scripts/sccache-ci.sh against a mock sccache, rustc and gh
# (no network, no compiler): the key, the server settings, the statistics and
# the decision whether a main push saves its archive.
set -euo pipefail
cd "$(dirname "$0")/../.."
work=$(mktemp -d "${TMPDIR:-/tmp}/test-sccache-ci.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
script=$PWD/scripts/sccache-ci.sh
mib=1048576

mkdir -p "$work/bin"
cat > "$work/bin/rustc" <<'EOF'
#!/usr/bin/env bash
[[ "$*" == "-vV" ]] || exit 2
printf 'rustc 1.99.0 (mock)\nhost: x86_64-unknown-linux-gnu\n'
EOF
cat > "$work/bin/sccache" <<'EOF'
#!/usr/bin/env bash
# Mock sccache: --start-server remembers the directory and limit it was given
# in its environment; --show-stats prints $MOCK_STATS merged with them (it fails
# when $MOCK_STATS is absent); every call is logged in order.
set -euo pipefail
echo "sccache $*" >> "$MOCK_LOG"
case "$1" in
  --start-server)
    echo "start dir=${SCCACHE_DIR:-} size=${SCCACHE_CACHE_SIZE:-}" >> "$MOCK_LOG"
    jq -n --arg dir "${SCCACHE_DIR:-/default}" --arg size "${SCCACHE_CACHE_SIZE:-10G}" \
      '{cache_location: "Local disk: \"\($dir)\"", max_cache_size: (if $size | endswith("M") then (($size | rtrimstr("M") | tonumber) * 1048576) else 10737418240 end)}' > "$MOCK_STATE" ;;
  --show-stats)
    [[ -f "${MOCK_STATS:-}" ]] || exit 1
    jq -s '.[0] * .[1]' "$MOCK_STATE" "$MOCK_STATS" 2> /dev/null || cat "$MOCK_STATS" ;;
  --stop-server)
    if [[ -n "${MOCK_STOP_FAILS:-}" ]]; then
      printf 'sccache: error: stop failed\nsecond line\n' >&2
      exit 1
    fi ;;
  *) exit 2 ;;
esac
EOF
cat > "$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
echo "gh $*" >> "$MOCK_LOG"
if [[ -n "${MOCK_GH_FAILS:-}" ]]; then
  printf 'gh: HTTP 502\nsecond line of the error\n' >&2
  exit 1
fi
cat "$MOCK_GH_LIST"
EOF
chmod +x "$work/bin/"*

fails=0
fail() { echo "FAIL: $*" >&2; fails=$((fails + 1)); }

env_base() { # <case dir>
  local d=$1
  mkdir -p "$d/tmp"
  echo "RUNNER_TEMP=$d/tmp RUNNER_OS=Linux RUNNER_ARCH=X64 GITHUB_RUN_NUMBER=500 GITHUB_REPOSITORY=turtton/evorch"
  echo "GITHUB_STEP_SUMMARY=$d/summary PATH=$work/bin:$PATH MOCK_LOG=$d/log MOCK_STATE=$d/state.json MOCK_STATS=$d/stats.json MOCK_GH_LIST=$d/list.json"
}
sc() { # <case dir> <args...>: runs the script with the case environment
  local d=$1
  shift
  # shellcheck disable=SC2046
  env $(env_base "$d") "$@"
}

stats_json() { # <hits> <misses> <writes> <not cacheable>
  jq -cn --argjson h "$1" --argjson m "$2" --argjson w "$3" --argjson n "$4" '{stats: {
    compile_requests: ($h + $m + $n), requests_not_compile: 2, requests_not_cacheable: $n, non_cacheable_compilations: 0,
    cache_hits: {counts: {Rust: $h}}, cache_misses: {counts: {Rust: $m}}, cache_writes: $w,
    cache_write_errors: 0, cache_read_errors: 0}}'
}
tool=$(printf 'rustc 1.99.0 (mock)\nhost: x86_64-unknown-linux-gnu\n' | sha256sum | cut -d' ' -f1)

# plan: the key is the purpose, platform, toolchain, sccache version and the run number.
d="$work/plan"
mkdir -p "$d"
out=$(sc "$d" "$script" plan product-release)
prefix="evorch-ci-sccache-v1-product-release-Linux-X64-$tool-sc0.18.0-g"
[[ "$(sed -n 's/^prefix=//p' <<< "$out")" == "$prefix" ]] || fail "plan: prefix: $out"
[[ "$(sed -n 's/^key=//p' <<< "$out")" == "${prefix}500" ]] || fail "plan: key: $out"
[[ "$(sed -n 's/^dir=//p' <<< "$out")" == "$d/tmp/evorch-sccache/product-release" ]] || fail "plan: dir: $out"
[[ "$(sed -n 's/^size=//p' <<< "$out")" == "320M" ]] || fail "plan: size: $out"
[[ "$(sed -n 's/^version=//p' <<< "$out")" == "0.18.0" ]] || fail "plan: version: $out"
sc "$d" "$script" plan nonsense > /dev/null 2>&1 && fail "plan: an unknown purpose was accepted"
# The expiry purpose has its own key, directory and limit.
out=$(sc "$d" "$script" plan expiry)
prefix="evorch-ci-sccache-v1-expiry-Linux-X64-$tool-sc0.18.0-g"
[[ "$(sed -n 's/^prefix=//p' <<< "$out")" == "$prefix" ]] || fail "plan expiry: prefix: $out"
[[ "$(sed -n 's/^key=//p' <<< "$out")" == "${prefix}500" ]] || fail "plan expiry: key: $out"
[[ "$(sed -n 's/^dir=//p' <<< "$out")" == "$d/tmp/evorch-sccache/expiry" ]] || fail "plan expiry: dir: $out"
[[ "$(sed -n 's/^size=//p' <<< "$out")" == "184M" ]] || fail "plan expiry: size: $out"
# The runtime-debug purpose likewise.
out=$(sc "$d" "$script" plan runtime-debug)
prefix="evorch-ci-sccache-v1-runtime-debug-Linux-X64-$tool-sc0.18.0-g"
[[ "$(sed -n 's/^prefix=//p' <<< "$out")" == "$prefix" ]] || fail "plan runtime-debug: prefix: $out"
[[ "$(sed -n 's/^key=//p' <<< "$out")" == "${prefix}500" ]] || fail "plan runtime-debug: key: $out"
[[ "$(sed -n 's/^dir=//p' <<< "$out")" == "$d/tmp/evorch-sccache/runtime-debug" ]] || fail "plan runtime-debug: dir: $out"
[[ "$(sed -n 's/^size=//p' <<< "$out")" == "344M" ]] || fail "plan runtime-debug: size: $out"
# The darwin-release purpose (macos-core-product) likewise, apart from the Linux product's.
out=$(sc "$d" "$script" plan darwin-release)
prefix="evorch-ci-sccache-v1-darwin-release-Linux-X64-$tool-sc0.18.0-g"
[[ "$(sed -n 's/^prefix=//p' <<< "$out")" == "$prefix" ]] || fail "plan darwin-release: prefix: $out"
[[ "$(sed -n 's/^dir=//p' <<< "$out")" == "$d/tmp/evorch-sccache/darwin-release" ]] || fail "plan darwin-release: dir: $out"
[[ "$(sed -n 's/^size=//p' <<< "$out")" == "320M" ]] || fail "plan darwin-release: size: $out"

# start: the server gets the directory and the limit, and a server with others is refused.
d="$work/start"
mkdir -p "$d"
echo '{"stats":{}}' > "$d/stats.json"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/product-release" SCCACHE_CACHE_SIZE=320M "$script" start product-release > /dev/null 2>&1 \
  || fail "start: the server was not accepted"
grep -qF "start dir=$d/tmp/evorch-sccache/product-release size=320M" "$d/log" || fail "start: the server did not receive its directory and limit: $(cat "$d/log")"
[[ -d "$d/tmp/evorch-sccache/product-release" ]] || fail "start: the directory was not created"
sc "$d" SCCACHE_DIR="$d/tmp/elsewhere" SCCACHE_CACHE_SIZE=320M "$script" start product-release > /dev/null 2>&1 \
  && fail "start: another directory was accepted"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/product-release" SCCACHE_CACHE_SIZE=10G "$script" start product-release > /dev/null 2>&1 \
  && fail "start: a server with the default limit was accepted"

mkdir -p "$d/tmp"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/expiry" SCCACHE_CACHE_SIZE=184M "$script" start expiry > /dev/null 2>&1 \
  || fail "start expiry: the server was not accepted"
grep -qF "start dir=$d/tmp/evorch-sccache/expiry size=184M" "$d/log" || fail "start expiry: the server did not receive its directory and limit"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/expiry" SCCACHE_CACHE_SIZE=152M "$script" start expiry > /dev/null 2>&1 \
  && fail "start expiry: the limit of the other purpose was accepted"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/runtime-debug" SCCACHE_CACHE_SIZE=344M "$script" start runtime-debug > /dev/null 2>&1 \
  || fail "start runtime-debug: the server was not accepted"
grep -qF "start dir=$d/tmp/evorch-sccache/runtime-debug size=344M" "$d/log" || fail "start runtime-debug: the server did not receive its directory and limit"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/runtime-debug" SCCACHE_CACHE_SIZE=184M "$script" start runtime-debug > /dev/null 2>&1 \
  && fail "start runtime-debug: the limit of the other purpose was accepted"

# finish: statistics first, then the stop, then the size of the stopped directory.
d="$work/finish"
mkdir -p "$d/tmp/evorch-sccache/product-release"
head -c 12345 /dev/zero > "$d/tmp/evorch-sccache/product-release/blob"
stats_json 40 7 7 3 > "$d/stats.json"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/product-release" "$script" finish product-release > /dev/null 2>&1 || fail "finish: failed"
r="$d/tmp/sccache-product-release-result.json"
jq -e '.known == true and .hits == 40 and .misses == 7 and .writes == 7 and .not_cacheable == 3 and .not_compile == 2
  and .stopped == true and .stop_error == "" and .size_bytes >= 12345 and .limit_bytes == 335544320 and .reserve_bytes == 343932928' "$r" > /dev/null || fail "finish: result: $(cat "$r")"
[[ "$(grep -c '' "$d/log")" == 2 && "$(sed -n 1p "$d/log")" == "sccache --show-stats --stats-format=json" && "$(sed -n 2p "$d/log")" == "sccache --stop-server" ]] \
  || fail "finish: the statistics must be read, then the server stopped: $(cat "$d/log")"
grep -q 'new entries written: 7' "$d/summary" || fail "finish: the summary lacks the writes"
rm -f "$d/stats.json" "$d/log"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/product-release" "$script" finish product-release > /dev/null 2>&1 || fail "finish: failed without statistics"
jq -e '.known == false' "$r" > /dev/null || fail "finish: unreadable statistics must be recorded as unknown"
grep -q 'statistics: unavailable' "$d/summary" || fail "finish: the summary lacks the unknown statistics"

d="$work/finish-expiry"
mkdir -p "$d/tmp/evorch-sccache/expiry"
head -c 4321 /dev/zero > "$d/tmp/evorch-sccache/expiry/blob"
stats_json 12 3 3 0 > "$d/stats.json"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/expiry" "$script" finish expiry > /dev/null 2>&1 || fail "finish expiry: failed"
jq -e '.known == true and .writes == 3 and .size_bytes >= 4321 and .limit_bytes == 192937984 and .reserve_bytes == 201326592' \
  "$d/tmp/sccache-expiry-result.json" > /dev/null || fail "finish expiry: result: $(cat "$d/tmp/sccache-expiry-result.json")"

d="$work/finish-runtime"
mkdir -p "$d/tmp/evorch-sccache/runtime-debug"
head -c 4321 /dev/zero > "$d/tmp/evorch-sccache/runtime-debug/blob"
stats_json 40 5 5 3 > "$d/stats.json"
sc "$d" SCCACHE_DIR="$d/tmp/evorch-sccache/runtime-debug" "$script" finish runtime-debug > /dev/null 2>&1 || fail "finish runtime-debug: failed"
jq -e '.known == true and .hits == 40 and .writes == 5 and .size_bytes >= 4321 and .limit_bytes == 360710144 and .reserve_bytes == 369098752' \
  "$d/tmp/sccache-runtime-debug-result.json" > /dev/null || fail "finish runtime-debug: result: $(cat "$d/tmp/sccache-runtime-debug-result.json")"

# checkpoint: an intermediate reading reaches the summary and the log, leaves the
# server running and never fails the step, whether or not the statistics can be read.
d="$work/checkpoint"
mkdir -p "$d"
stats_json 7 2 2 1 > "$d/stats.json"
sc "$d" "$script" checkpoint runtime-debug cli > /dev/null 2> "$d/err" || fail "checkpoint: failed with statistics"
grep -qF 'after cli: hits 7, misses 2, not cacheable 1, new entries written 2' "$d/summary" || fail "checkpoint: the summary lacks the totals: $(cat "$d/summary")"
grep -qF 'runtime-debug' "$d/err" || fail "checkpoint: the log lacks the totals"
grep -q 'stop-server' "$d/log" && fail "checkpoint: it must not stop the server"
rm -f "$d/stats.json" "$d/summary"
sc "$d" "$script" checkpoint runtime-debug cli > /dev/null 2>&1 || fail "checkpoint: it must not fail when the statistics cannot be read"
grep -qF 'after cli: statistics unavailable' "$d/summary" || fail "checkpoint: an unreadable reading must be said so: $(cat "$d/summary")"

# A summary that cannot be written is a warning, not a failure of the step.
d="$work/checkpoint-summary"
mkdir -p "$d"
stats_json 7 2 2 1 > "$d/stats.json"
sc "$d" GITHUB_STEP_SUMMARY="$d" "$script" checkpoint runtime-debug cli > /dev/null 2> "$d/err" || fail "checkpoint: an unwritable summary must not fail the step"
grep -qF 'after cli: hits 7' "$d/err" || fail "checkpoint: the totals must still reach the log: $(cat "$d/err")"
grep -qF 'the summary could not be written' "$d/err" || fail "checkpoint: the unwritable summary must be a warning"

# A stop that failed is not a stopped directory: the statistics are known, the size was
# measured, and the gate still must not save (end to end, finish then gate).
d="$work/finish-stop-fails"
mkdir -p "$d/tmp/evorch-sccache/product-release" "$d/tmp"
head -c 2000 /dev/zero > "$d/tmp/evorch-sccache/product-release/blob"
stats_json 5 4 4 0 > "$d/stats.json"
jq -cn '{total_count: 0, actions_caches: []}' | jq -s . > "$d/list.json"
sc "$d" MOCK_STOP_FAILS=1 SCCACHE_DIR="$d/tmp/evorch-sccache/product-release" "$script" finish product-release > /dev/null 2> "$d/err" \
  || fail "finish: failed when the stop failed (it records, the gate decides)"
jq -e '.known == true and .writes == 4 and .size_bytes >= 2000 and .stopped == false and (.stop_error | contains("stop failed"))' \
  "$d/tmp/sccache-product-release-result.json" > /dev/null || fail "finish: a failed stop must be recorded: $(cat "$d/tmp/sccache-product-release-result.json")"
grep -q 'server stop: not confirmed' "$d/summary" || fail "finish: the summary lacks the unconfirmed stop"
: > "$d/log"
out=$(sc "$d" "$script" gate product-release 2> "$d/gate-err")
[[ "$out" == "save=false" ]] || fail "gate: statistics known and size fine but the stop failed must not save: [$out]"
grep -q 'not confirmed stopped.*stop failed second line' "$d/gate-err" || fail "gate: the failed stop must be the reason in one line: $(cat "$d/gate-err")"
grep -q 'not confirmed stopped' "$d/summary" || fail "gate: the failed stop must be in the summary"
! grep -q '^gh ' "$d/log" || fail "gate: the listing was read although the stop was not confirmed"

# A directory that cannot be measured is not an empty one: no size, with the reason.
d="$work/finish-du"
mkdir -p "$d"
stats_json 5 0 3 0 > "$d/stats.json"
sc "$d" SCCACHE_DIR="$d/tmp/does-not-exist" "$script" finish product-release > /dev/null 2>&1 || fail "finish: failed when the directory could not be measured"
r="$d/tmp/sccache-product-release-result.json"
jq -e '.known == true and .writes == 3 and .size_bytes == null and (.size_error | contains("does-not-exist"))' "$r" > /dev/null || fail "finish: an unmeasurable directory must have no size: $(cat "$r")"
grep -q 'size could not be measured' "$d/summary" || fail "finish: the summary lacks the failed measurement"

# gate: one case per condition. $1 case, $2 result JSON fields, $3 listing entries (JSON lines),
# $4 expected save, $5 whether the listing may be read (the capacity checks come first).
gp=product-release # the purpose the gate cases run for
key_for() { echo "evorch-ci-sccache-v1-$gp-Linux-X64-$tool-sc0.18.0-g$1"; }
gate_case() { # <name> <result json> <list lines file> <want save> <want listing read> [gh fails]
  local d="$work/gate-$1" out
  mkdir -p "$d/tmp"
  : > "$d/log"
  echo "$2" > "$d/tmp/sccache-$gp-result.json"
  jq -s '[{total_count: length, actions_caches: .}]' "$3" > "$d/list.json"
  out=$(sc "$d" ${6:+MOCK_GH_FAILS=1} "$script" gate "$gp" 2> "$d/err") || fail "gate $1: failed: $(cat "$d/err")"
  # stdout is appended to GITHUB_OUTPUT: exactly the one line of the decision.
  [[ "$out" == "save=$4" ]] || fail "gate $1: stdout is [$out], expected only save=$4"
  grep -q 'not a save candidate' "$d/err" "$d/summary" || [[ "$4" == true ]] || fail "gate $1: the reason is in neither the log nor the summary"
  if [[ "$5" == yes ]]; then grep -q '^gh ' "$d/log" || fail "gate $1: the existing generations were not listed"
  else ! grep -q '^gh ' "$d/log" || fail "gate $1: the listing was read although a capacity check failed first"; fi
  cat "$d/err" "$d/summary" > "$d/diag"
  gate_diag="$d/diag"
}
good='{"known":true,"hits":1,"misses":2,"not_cacheable":0,"not_compile":0,"writes":2,"write_errors":0,"read_errors":0,"stopped":true,"stop_error":"","size_bytes":1000,"limit_bytes":335544320,"reserve_bytes":343932928}'
entries() { # <id:gen ...>: JSON lines of main entries of the current toolchain
  local e
  for e in "$@"; do
    jq -cn --argjson id "${e%%:*}" --arg key "$(key_for "${e##*:}")" '{id: $id, ref: "refs/heads/main", key: $key, size_in_bytes: 100}'
  done
}
entries > "$work/none.lines"
entries 1:300 > "$work/one.lines"
entries 1:300 2:400 > "$work/two.lines"
entries 1:600 > "$work/newer.lines"
entries 1:500 > "$work/same.lines"
{ entries 1:300; jq -cn --arg key "$(key_for 400)" '{id: 9, ref: "refs/heads/feature", key: $key, size_in_bytes: 1}'; } > "$work/other-ref.lines"
entries 1:300 > "$work/one.lines"
{ entries 1:300; jq -cn --arg key "evorch-ci-sccache-v1-product-release-macOS-ARM64-$tool-sc0.18.0-g400" '{id: 8, ref: "refs/heads/main", key: $key, size_in_bytes: 1}'; } > "$work/two-platforms.lines"
{ jq -cn --arg key "evorch-ci-sccache-v1-product-release-macOS-ARM64-$tool-sc0.18.0-g400" '{id: 8, ref: "refs/heads/main", key: $key, size_in_bytes: 1}'; } > "$work/other-platform.lines"
gate_case first "$good" "$work/none.lines" true yes > /dev/null
gate_case second "$good" "$work/one.lines" true yes > /dev/null
gate_case ignores-other-ref "$good" "$work/other-ref.lines" true yes > /dev/null
gate_case third "$good" "$work/two.lines" false yes > /dev/null
gate_case two-platforms "$good" "$work/two-platforms.lines" false yes > /dev/null
gate_case one-other-platform "$good" "$work/other-platform.lines" true yes > /dev/null
gate_case newer-exists "$good" "$work/newer.lines" false yes > /dev/null
gate_case same-key "$good" "$work/same.lines" false yes > /dev/null
gate_case stop-unconfirmed "$(jq -c '.stopped = false | .stop_error = "sccache --stop-server failed: x"' <<< "$good")" "$work/none.lines" false no
gate_case no-writes "$(jq -c '.writes = 0' <<< "$good")" "$work/none.lines" false no > /dev/null
gate_case unknown-stats '{"known":false,"stopped":true,"stop_error":"","size_bytes":1000,"limit_bytes":335544320,"reserve_bytes":343932928}' "$work/none.lines" false no > /dev/null
gate_case unmeasured "$(jq -c '.size_bytes = null | .size_error = "du of x failed: boom"' <<< "$good")" "$work/none.lines" false no
out=$(cat "$gate_diag")
grep -q 'could not be measured.*boom' <<< "$out" || fail "gate: an unmeasured directory must say why it is not saved: $out"
# A reason of several lines (the error of du) reaches neither GITHUB_OUTPUT nor a broken log line.
multi=$(jq -c '.size_bytes = null | .size_error = "du of x failed: first\nsecond\r\nthird"' <<< "$good")
gate_case unmeasured-multiline "$multi" "$work/none.lines" false no
out=$(cat "$gate_diag")
grep -qxF 'sccache-ci: not a save candidate: the size of the directory could not be measured: du of x failed: first second third' <<< "$out" \
  || fail "gate: a multi-line reason must be one line in the log: $out"
gate_case too-big "$(jq -c ".size_bytes = $((328 * mib + 1))" <<< "$good")" "$work/none.lines" false no > /dev/null
gate_case exactly-reserved "$(jq -c ".size_bytes = $((328 * mib))" <<< "$good")" "$work/none.lines" true yes > /dev/null
gate_case list-fails "$good" "$work/none.lines" false yes gh-fails
out=$(cat "$gate_diag")
grep -q 'could not be listed' <<< "$out" || fail "gate: a failed listing must be the reason: $out"
gate_case list-fails-multiline "$good" "$work/none.lines" false yes gh-fails-multiline
out=$(cat "$gate_diag")
grep -q 'could not be listed' <<< "$out" || fail "gate: a failed multi-line listing must be the reason: $out"

# The expiry purpose: its own reservation (192 MiB), and only its own generations count.
gp=expiry
good_x='{"known":true,"hits":1,"misses":2,"not_cacheable":0,"not_compile":0,"writes":2,"write_errors":0,"read_errors":0,"stopped":true,"stop_error":"","size_bytes":1000,"limit_bytes":192937984,"reserve_bytes":201326592}'
entries > "$work/x-none.lines"
entries 1:300 > "$work/x-one.lines"
entries 1:300 2:400 > "$work/x-two.lines"
gate_case x-first "$good_x" "$work/x-none.lines" true yes > /dev/null
gate_case x-second "$good_x" "$work/x-one.lines" true yes > /dev/null
gate_case x-third "$good_x" "$work/x-two.lines" false yes > /dev/null
gate_case x-exactly-reserved "$(jq -c ".size_bytes = $((192 * mib))" <<< "$good_x")" "$work/x-none.lines" true yes > /dev/null
gate_case x-too-big "$(jq -c ".size_bytes = $((192 * mib + 1))" <<< "$good_x")" "$work/x-none.lines" false no > /dev/null
# Two generations of the other purpose do not count against expiry.
( gp=product-release; entries 1:300 2:400 ) > "$work/other-purpose.lines"
gate_case x-other-purpose "$good_x" "$work/other-purpose.lines" true yes > /dev/null
# The runtime-debug purpose: its own reservation (352 MiB), and only its own generations count.
gp=runtime-debug
good_r='{"known":true,"hits":1,"misses":2,"not_cacheable":0,"not_compile":0,"writes":2,"write_errors":0,"read_errors":0,"stopped":true,"stop_error":"","size_bytes":1000,"limit_bytes":360710144,"reserve_bytes":369098752}'
entries > "$work/r-none.lines"
entries 1:300 > "$work/r-one.lines"
entries 1:300 2:400 > "$work/r-two.lines"
gate_case r-first "$good_r" "$work/r-none.lines" true yes > /dev/null
gate_case r-second "$good_r" "$work/r-one.lines" true yes > /dev/null
gate_case r-third "$good_r" "$work/r-two.lines" false yes > /dev/null
gate_case r-exactly-reserved "$(jq -c ".size_bytes = $((352 * mib))" <<< "$good_r")" "$work/r-none.lines" true yes > /dev/null
gate_case r-too-big "$(jq -c ".size_bytes = $((352 * mib + 1))" <<< "$good_r")" "$work/r-none.lines" false no > /dev/null
gate_case r-other-purpose "$good_r" "$work/other-purpose.lines" true yes > /dev/null
# The repository's total usage is never consulted: the only call is the cache listing.
grep -h '^gh ' "$work"/gate-*/log | grep -v 'actions/caches' && fail "gate: a call other than the cache listing"

if ((fails > 0)); then
  echo "$fails failure(s)" >&2
  exit 1
fi
echo "sccache ci: passed"
