#!/usr/bin/env bash
# The runner side of the sccache cache of CI: the key and local limits of a
# purpose, the server, the statistics and the decision whether the archive of
# a main push is saved. The generations (the listing of saved archives and
# their retirement) are scripts/sccache-generations.sh.
#
# Usage (purpose: product-release, expiry, runtime-debug or darwin-release):
#   sccache-ci.sh plan <purpose>      print the action outputs: version, dir, size, prefix, key
#   sccache-ci.sh start <purpose>     start the sccache server with the purpose's directory and limit
#   sccache-ci.sh checkpoint <purpose> <label>
#                                     add the running totals after one build to the summary
#                                     (an intermediate reading; it never fails the step)
#   sccache-ci.sh finish <purpose>    record the statistics, stop the server, measure the directory
#   sccache-ci.sh gate <purpose>      decide whether the archive is saved (main push only);
#                                     stdout is only `save=true|false` (it is appended to
#                                     GITHUB_OUTPUT), the reason goes to the log and the summary
#
# The server is started with SCCACHE_DIR and SCCACHE_CACHE_SIZE; the build and
# the finish step receive the same two values in their own env. Nothing here
# writes GITHUB_ENV: the wrapper (`RUSTC_WRAPPER=sccache`) is set only in the env
# of the build step.
#
# Save decision (gate), the only two capacity conditions: the stopped directory,
# measured before packing (a failed measurement is not a size), fits the
# reservation of one generation, and the purpose has at most one generation on
# main already, of any OS and architecture (so two coexist while one is replaced
# and the retirement job removes the older one). It also requires that the build
# wrote new cacheable entries, that the server stop was confirmed (a directory
# whose server may still write is not final), and that this key and a newer
# generation do not exist yet. The repository's total usage is not consulted.
set -euo pipefail

version=0.18.0
namespace=evorch-ci-sccache-v1
mib=1048576
here=$(cd "$(dirname "$0")" && pwd)

# purpose: local limit (MiB) and the reservation of one generation (MiB).
limit_mib() {
  case "$1" in
    product-release) echo 320 ;;
    expiry) echo 184 ;;
    runtime-debug) echo 344 ;;
    darwin-release) echo 320 ;;
    *) return 1 ;;
  esac
}
reserve_mib() {
  case "$1" in
    product-release) echo 328 ;;
    expiry) echo 192 ;;
    runtime-debug) echo 352 ;;
    darwin-release) echo 328 ;;
    *) return 1 ;;
  esac
}

die() { echo "sccache-ci: $*" >&2; exit 1; }

purpose=${2:-}
[[ -n "$purpose" ]] || die "usage: $0 plan|start|checkpoint|finish|gate <purpose>"
limit=$(limit_mib "$purpose") || die "unknown purpose: $purpose"
reserve=$(reserve_mib "$purpose")
: "${RUNNER_TEMP:?RUNNER_TEMP is required}"
dir="$RUNNER_TEMP/evorch-sccache/$purpose"
result="$RUNNER_TEMP/sccache-$purpose-result.json"
summary=${GITHUB_STEP_SUMMARY:-/dev/null}

plan() {
  local tool prefix
  : "${RUNNER_OS:?}" "${RUNNER_ARCH:?}" "${GITHUB_RUN_NUMBER:?}"
  tool=$(rustc -vV | sha256sum | cut -d' ' -f1)
  prefix="$namespace-$purpose-$RUNNER_OS-$RUNNER_ARCH-$tool-sc$version-g"
  echo "version=$version"
  echo "dir=$dir"
  echo "size=${limit}M"
  echo "prefix=$prefix"
  echo "key=$prefix$GITHUB_RUN_NUMBER"
}

# The server must run with this purpose's directory and limit, not with the
# defaults of a server that started first.
start() {
  : "${SCCACHE_DIR:?SCCACHE_DIR is required}" "${SCCACHE_CACHE_SIZE:?SCCACHE_CACHE_SIZE is required}"
  [[ "$SCCACHE_DIR" == "$dir" ]] || die "SCCACHE_DIR is $SCCACHE_DIR, expected $dir"
  mkdir -p "$SCCACHE_DIR"
  sccache --start-server
  sccache --show-stats --stats-format=json | jq -e --arg dir "$dir" --argjson max "$((limit * mib))" \
    '(.cache_location | contains($dir)) and .max_cache_size == $max' > /dev/null \
    || die "the sccache server does not use $dir with a $limit MiB limit"
}

# The running totals of the server after one build of a job that has several
# (runtime-debug: the CLI, then the inventory), so that the difference between two
# readings is the share of the later build. A reading that cannot be taken is
# said so and never fails the job: the final statistics are the finish step's.
checkpoint() {
  local label=${3:-checkpoint} stats line
  if command -v sccache > /dev/null && stats=$(sccache --show-stats --stats-format=json 2> /dev/null) \
    && line=$(jq -r --arg label "$label" '
      "after \($label): hits \([.stats.cache_hits.counts[]?] | add // 0), misses \([.stats.cache_misses.counts[]?] | add // 0), not cacheable \((.stats.requests_not_cacheable // 0) + (.stats.non_cacheable_compilations // 0)), new entries written \(.stats.cache_writes // 0)"' <<< "$stats" 2> /dev/null) \
    && [[ -n "$line" ]]; then
    :
  else
    line="after $label: statistics unavailable"
  fi
  echo "sccache-ci: ($purpose) $line" >&2
  # A summary that cannot be appended to is a warning: the reading is in the log.
  echo "sccache running totals ($purpose) $line" >> "$summary" || echo "sccache-ci: the summary could not be written" >&2
}

du_bytes() { # <dir>: "<bytes>\t<dir>"
  if [[ "$(uname -s)" == Darwin ]]; then
    du -sk "$1" | awk -F '\t' '{ printf "%d\t%s\n", $1 * 1024, $2 }'
  else
    du -sb "$1"
  fi
}

finish() {
  local stats="$RUNNER_TEMP/sccache-$purpose-stats.json" known=false stopped=false stop_error='' size_bytes size_error du_out stop_out
  : "${SCCACHE_DIR:?SCCACHE_DIR is required}"
  if command -v sccache > /dev/null && sccache --show-stats --stats-format=json > "$stats" 2> /dev/null \
    && jq -e '.stats' "$stats" > /dev/null 2>&1; then
    known=true
  fi
  # The measured directory is the one of a stopped server only when the stop
  # succeeded; a stop that failed (or no sccache to stop) is recorded as such and
  # keeps the archive from being saved.
  if ! command -v sccache > /dev/null; then
    stop_error="sccache is not installed, so the server was not stopped"
  elif stop_out=$(sccache --stop-server 2>&1); then
    stopped=true
  else
    stop_error="sccache --stop-server failed: ${stop_out:-no output}"
  fi
  [[ -z "$stop_error" ]] || echo "sccache-ci: $stop_error" >&2
  # Only a measurement that succeeded is a size; a failed one is recorded as such
  # and keeps the archive from being saved, never counting as an empty directory.
  # The BSD du of macOS has no -b: there the size is the allocated KiB, an upper
  # bound of the apparent size, so the reservation check stays on the safe side.
  if du_out=$(du_bytes "$SCCACHE_DIR" 2>&1) && size_bytes=$(cut -f1 <<< "$du_out") && [[ "$size_bytes" =~ ^[0-9]+$ ]]; then
    size_error=''
  else
    size_bytes=null
    size_error="du of $SCCACHE_DIR failed: ${du_out:-no output}"
    echo "sccache-ci: $size_error" >&2
  fi
  if [[ "$known" == true ]]; then
    jq --argjson size "$size_bytes" --arg size_error "$size_error" --argjson stopped "$stopped" --arg stop_error "$stop_error" --argjson limit "$((limit * mib))" --argjson reserve "$((reserve * mib))" '
      { known: true,
        hits: ([.stats.cache_hits.counts[]?] | add // 0),
        misses: ([.stats.cache_misses.counts[]?] | add // 0),
        not_cacheable: ((.stats.requests_not_cacheable // 0) + (.stats.non_cacheable_compilations // 0)),
        not_compile: (.stats.requests_not_compile // 0),
        writes: (.stats.cache_writes // 0),
        write_errors: (.stats.cache_write_errors // 0),
        read_errors: (.stats.cache_read_errors // 0),
        size_bytes: $size, size_error: $size_error, stopped: $stopped, stop_error: $stop_error,
        limit_bytes: $limit, reserve_bytes: $reserve }' "$stats" > "$result"
  else
    jq -n --argjson size "$size_bytes" --arg size_error "$size_error" --argjson stopped "$stopped" --arg stop_error "$stop_error" --argjson limit "$((limit * mib))" --argjson reserve "$((reserve * mib))" \
      '{ known: false, size_bytes: $size, size_error: $size_error, stopped: $stopped, stop_error: $stop_error, limit_bytes: $limit, reserve_bytes: $reserve }' > "$result"
  fi
  {
    echo "### sccache ($purpose)"
    echo
    if [[ "$known" == true ]]; then
      jq -r '"hits: \(.hits), misses: \(.misses), not cacheable: \(.not_cacheable), not a compilation: \(.not_compile), new entries written: \(.writes), write errors: \(.write_errors), read errors: \(.read_errors)"' "$result"
    else
      echo "statistics: unavailable (the server could not be read)"
    fi
    echo
    if [[ -n "$stop_error" ]]; then
      echo "server stop: not confirmed ($stop_error)"
      echo
    fi
    if [[ -n "$size_error" ]]; then
      echo "local directory after the stop: size could not be measured ($size_error)"
    else
      jq -r '"local directory after the stop: \(.size_bytes) bytes of \(.limit_bytes) (reservation of one generation: \(.reserve_bytes))"' "$result"
    fi
  } >> "$summary"
  cat "$result"
}

gate() {
  local reason='' counts n max_gen
  : "${GITHUB_REPOSITORY:?}" "${RUNNER_OS:?}" "${RUNNER_ARCH:?}" "${GITHUB_RUN_NUMBER:?}"
  [[ -f "$result" ]] || die "no sccache result at $result"
  list=$(mktemp "$RUNNER_TEMP/sccache-list.XXXXXXXX")
  trap 'rm -f -- "$list" "$list.err"' EXIT
  if ! jq -e '.known == true' "$result" > /dev/null; then
    reason="the statistics are unknown, so new entries cannot be told from none"
  elif ! jq -e '.stopped == true' "$result" > /dev/null; then
    reason="the sccache server was not confirmed stopped, so the directory is not final: $(jq -r '.stop_error // "unknown"' "$result")"
  elif jq -e '.writes == 0' "$result" > /dev/null; then
    reason="no new cacheable entry was written (every request hit, or none was cacheable)"
  elif ! jq -e '.size_bytes | type == "number"' "$result" > /dev/null; then
    reason="the size of the directory could not be measured: $(jq -r '.size_error // "unknown"' "$result")"
  elif jq -e '.size_bytes > .reserve_bytes' "$result" > /dev/null; then
    reason="the directory ($(jq -r .size_bytes "$result") bytes) exceeds the reservation of one generation ($((reserve * mib)) bytes)"
  elif ! "$here/sccache-generations.sh" fetch "$list" 2> "$list.err"; then
    reason="the existing generations could not be listed completely: $(tr '\n' ' ' < "$list.err")"
  elif ! counts=$("$here/sccache-generations.sh" count "$list" "$purpose"); then
    reason="the existing generations could not be counted"
  else
    read -r n max_gen <<< "$counts"
    if ((n > 1)); then
      reason="$n generations of $purpose exist already (at most one is allowed before another is saved)"
    elif ((max_gen >= GITHUB_RUN_NUMBER)); then
      reason="generation g$max_gen is as new as this run (g$GITHUB_RUN_NUMBER)"
    fi
  fi
  # GITHUB_OUTPUT receives `save` and nothing else: a reason may span several
  # lines (the error of du or of gh), and a multi-line value written as
  # `name=value` makes the runner fail to parse the file. The reason is one line
  # in the log and in the summary.
  if [[ -n "$reason" ]]; then
    reason=$(tr -s '\r\n\t ' ' ' <<< "$reason")
    reason=${reason% }
    echo "save=false"
    echo "sccache-ci: not a save candidate: $reason" >&2
    echo "sccache archive ($purpose): not a save candidate: $reason" >> "$summary"
  else
    echo "save=true"
    echo "sccache archive ($purpose): save candidate (the save step records the outcome)" >> "$summary"
  fi
}

case "${1:-}" in
  plan) plan ;;
  start) start ;;
  checkpoint) checkpoint "$@" ;;
  finish) finish ;;
  gate) gate ;;
  *) die "usage: $0 plan|start|checkpoint|finish|gate <purpose>" ;;
esac
