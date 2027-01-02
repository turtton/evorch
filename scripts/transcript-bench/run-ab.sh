#!/usr/bin/env bash
# The comparison runs of docs/dev/transcript-bench.md: base and head by turns, three times each
# (A1 B1 A2 B2 A3 B3), natively and in Chromium. Pass the same build twice to measure the noise.
#
# Usage: scripts/transcript-bench/run-ab.sh BASE_BIN HEAD_BIN BASE_WEB_DIR HEAD_WEB_DIR OUT_DIR
#
# EVORCH_BENCH_WEB_ARGS are added to every run-web.mjs call (for example --no-sandbox).
set -euo pipefail
if (( $# != 5 )); then
  echo "usage: run-ab.sh BASE_BIN HEAD_BIN BASE_WEB_DIR HEAD_WEB_DIR OUT_DIR" >&2
  exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
base_bin=$1 head_bin=$2 base_web=$3 head_web=$4 out=$5
mkdir -p "$out"
{
  date -u +%FT%TZ
  uname -srm
  grep -m1 '^model name' /proc/cpuinfo || true
  echo "cpus $(nproc)"
  echo "load $(cat /proc/loadavg 2>/dev/null || true)"
  sha256sum "$base_bin" "$head_bin" "$base_web/transcript-bench_bg.wasm" "$head_web/transcript-bench_bg.wasm"
} > "$out/environment.txt"

read -r -a web_args <<< "${EVORCH_BENCH_WEB_ARGS:-}"
for run in 1 2 3; do
  for arm in base head; do
    bin=$base_bin web=$base_web
    if [[ $arm == head ]]; then bin=$head_bin web=$head_web; fi
    echo "run-ab: native $arm $run" >&2
    "$bin" > "$out/native-$arm-$run.jsonl"
    echo "run-ab: web $arm $run" >&2
    node "$here/run-web.mjs" --dist "$web" "${web_args[@]}" > "$out/web-$arm-$run.jsonl"
  done
done
echo "load $(cat /proc/loadavg 2>/dev/null || true)" >> "$out/environment.txt"
