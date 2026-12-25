#!/usr/bin/env bash
# SPIKE ONLY (never merged): build every given crate on Windows, one cargo
# invocation per crate and target, and keep going after each failure.
#
# Usage: scripts/spike-windows-probe.sh <out-dir> <stages> <crate>...
#   <stages>  comma separated, run in this order for each crate:
#     lib    cargo check --lib
#     tests  cargo check --tests   (unit, integration and binary test targets)
#     bins   cargo build --bins    (links)
#     run    cargo test            (builds, links and runs every test target)
#
# Results per crate and stage:
#   pass         cargo succeeded
#   FAIL         the crate itself did not compile (or its tests failed)
#   not reached  only a dependency failed; the crate itself was never compiled
set -uo pipefail

out=$1
stages=$2
shift 2
mkdir -p "$out/logs"
results=$out/results.tsv
errors=$out/errors.tsv
: >"$results"
: >"$errors"

# shellcheck disable=SC2086 # flags is a list
flags=${SPIKE_CARGO_FLAGS:---locked}

metadata=$(cargo metadata --no-deps $flags --format-version 1) || exit 2

has_target() { # <crate> <kind>
  jq -e --arg c "$1" --arg k "$2" \
    '.packages[] | select(.name == $c) | .targets[] | select(.kind | index($k))' \
    <<<"$metadata" >/dev/null
}

# One line per compiler error: file:line:col and its message.
list_errors() { # <log>
  awk '
    { sub(/\r$/, "") }
    /^(warning|error: could not compile)/ { message = ""; next }
    /^error(\[E[0-9]+\])?: / { message = $0; next }
    /^ *--> / && message != "" { sub(/^ *--> /, ""); gsub(/\\/, "/"); print $0 "\t" message; message = "" }
  ' "$1"
}

probe() { # <crate> <stage> <cargo args>...
  local crate=$1 stage=$2 log start rc status detail failed own others scripts
  shift 2
  log=$out/logs/$crate.$stage.log
  start=$SECONDS
  echo "::group::$crate $stage: cargo $*"
  cargo "$@" >"$log" 2>&1
  rc=$?
  failed=$(grep -oE 'could not compile `[^`]+` \([^)]*\) due to [0-9]+' "$log" | sed 's/could not compile //; s/ due to / /' | sort -u)
  scripts=$(grep -oE 'failed to run custom build command for `[^` ]+' "$log" | sed 's/.*`/build script of /' | sort -u)
  own=$(grep -E "^\`$crate\` " <<<"$failed")
  others=$(grep -vE "^\`$crate\` " <<<"$failed")
  if ((rc == 0)); then
    status=pass
    detail=$(grep -E '^test result: ' "$log" | awk '{p += $4; f += $6; i += $8} END {if (NR) print p " passed, " f " failed, " i " ignored"}')
  elif [[ -n $own ]]; then
    status=FAIL
    detail=$own
  elif [[ -n $others || -n $scripts ]]; then
    status='not reached'
    detail="blocked by $others $scripts"
  else
    status=FAIL
    detail=$(grep -E '^test result: ' "$log" | awk '{p += $4; f += $6; i += $8} END {if (NR) print p " passed, " f " failed, " i " ignored"}')
    detail="$detail; $(grep -E '^error' "$log" | tail -3 | tr '\n' ' ')"
  fi
  detail=$(tr '\n\t|' ' ,/' <<<"$detail" | tr -s ' ')
  printf '%s\t%s\t%s\t%s\t%s\n' "$crate" "$stage" "$status" "$((SECONDS - start))s" "$detail" >>"$results"
  list_errors "$log" | sort -u | sed "s/^/$crate\t$stage\t/" >>"$errors"
  # The full log is in the artifact; the job log keeps the errors.
  if ((rc != 0)); then
    list_errors "$log" | sort -u | head -150
    grep -E '^(error: |test .* FAILED|test result: |---- |thread .* panicked)' "$log" | sort -u | head -80
    echo '--- end of the cargo output ---'
    tail -40 "$log"
  fi
  echo '::endgroup::'
  echo "RESULT $crate $stage: $status ($((SECONDS - start))s) $detail"
}

for crate in "$@"; do
  for stage in ${stages//,/ }; do
    case $stage in
      lib) has_target "$crate" lib && probe "$crate" lib check $flags --keep-going -p "$crate" --lib ;;
      tests) probe "$crate" tests check $flags --keep-going -p "$crate" --tests ;;
      bins) has_target "$crate" bin && probe "$crate" bins build $flags --keep-going -p "$crate" --bins ;;
      run) probe "$crate" run test $flags --no-fail-fast -p "$crate" ;;
      *) echo "unknown stage $stage" >&2; exit 2 ;;
    esac
  done
done

{
  echo '| crate | target | result | time | detail |'
  echo '| --- | --- | --- | --- | --- |'
  awk -F'\t' '{print "| " $1 " | " $2 " | " $3 " | " $4 " | " $5 " |"}' "$results"
} | tee "$out/table.md"
[[ -z ${GITHUB_STEP_SUMMARY:-} ]] || cat "$out/table.md" >>"$GITHUB_STEP_SUMMARY"

# The job is red when anything failed: a green job must mean that everything passed.
! awk -F'\t' '$3 != "pass"' "$results" | grep -q .
