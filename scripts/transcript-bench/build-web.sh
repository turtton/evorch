#!/usr/bin/env bash
# Build the browser half of the transcript bench (docs/dev/transcript-bench.md) the way the web UI
# is built (scripts/build-web-ui.sh): profile web-release, wasm-bindgen, wasm-opt -Oz.
#
# Usage: scripts/transcript-bench/build-web.sh <outdir>
#
# Tools (found on PATH unless the variable names them): CARGO, WASM_BINDGEN (the version of the
# wasm-bindgen crate in Cargo.lock), WASM_OPT. EVORCH_WEB_RUSTFLAGS are the only RUSTFLAGS of the
# wasm build, for example --sysroot=<toolchain with the wasm32-unknown-unknown std>.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
die() { echo "transcript-bench/build-web: $*" >&2; exit 1; }

out=${1:?usage: build-web.sh <outdir>}
cargo=${CARGO:-cargo}
wasm_bindgen=${WASM_BINDGEN:-wasm-bindgen}
wasm_opt=${WASM_OPT:-wasm-opt}
for tool in jq "$cargo" "$wasm_bindgen" "$wasm_opt"; do
  command -v "$tool" > /dev/null || die "$tool is required"
done
mkdir -p "$out"
out=$(cd "$out" && pwd -P)

(
  cd "$repo"
  unset CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS
  RUSTFLAGS="${EVORCH_WEB_RUSTFLAGS:-}" "$cargo" build --locked --profile web-release \
    -p gui --features transcript-bench --bin transcript-bench --target wasm32-unknown-unknown >&2
)
target_dir=$(cd "$repo" && "$cargo" metadata --format-version 1 --no-deps --locked | jq -r '.target_directory')
"$wasm_bindgen" --target web --no-typescript --out-dir "$out" --out-name transcript-bench \
  "$target_dir/wasm32-unknown-unknown/web-release/transcript-bench.wasm" >&2
"$wasm_opt" -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
  --enable-reference-types --enable-mutable-globals --enable-multivalue \
  "$out/transcript-bench_bg.wasm" -o "$out/transcript-bench_bg.wasm" >&2
