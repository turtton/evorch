#!/usr/bin/env bash
# Negative tests of scripts/web-ui-check.sh on real, sealed cores (ADR 0045 plan v3 §2.6, F1).
#
# The check must not be satisfiable by a constant or by "some dist is there". Two cores are built
# with a changed dist and sealed like a product (scripts/product-artifact.sh seal):
#
#   A  files removed, `dist-manifest.json` (the original manifest and digest) kept
#      -> `digest` of A's core against the original dist fails ("other web UI files"), and against
#         A's own directory too (its manifest no longer describes its files).
#   B  files removed and a manifest that describes what is left (a self-consistent other dist)
#      -> `digest` of B's core against B passes (the control: the check accepts what is true),
#         and against the original dist fails.
#
# Usage: scripts/tests/test_web_ui_check_mutants.sh <dist>
#   <dist> is a dist written by scripts/build-web-ui.sh. Two release builds of the core run (the
#   arguments of the sealed product); the first builds in this checkout's target directory. Linux and
#   other systems are both handled (the helper and its bundle exist on Linux only).
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
dist=$(cd "${1:?usage: test_web_ui_check_mutants.sh <dist>}" && pwd -P)
check="$repo/scripts/web-ui-check.sh"
fail() { echo "FAIL: $*" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

listing_digest() { # <dir>: the digest of a dist directory, as build-web-ui.sh writes it
  (cd "$1" && find . -type f ! -name dist-manifest.json | sed 's|^\./||' | LC_ALL=C sort \
    | while read -r path; do printf '%s  %s\n' "$(sha256sum "$path" | cut -d' ' -f1)" "$path"; done) \
    | sha256sum | cut -d' ' -f1
}

if [[ "$(uname -s)" == Linux ]]; then
  cargo_args=(-p evorch-core -p process-guard --bin evorch-core --bin evorch-process-guard)
else
  cargo_args=(-p evorch-core --bin evorch-core)
fi
target_dir=$(cd "$repo" && cargo metadata --format-version 1 --no-deps --locked | jq -r .target_directory)

# <name> <dist for the build>: builds the core with that dist and seals it into $work/<name>.
seal_core() {
  local name=$1 embedded=$2 out="$work/$1"
  (cd "$repo" && EVORCH_WEB_DIST="$embedded" CARGO_BUILD_GC_ENABLED=false \
    cargo build --locked --release "${cargo_args[@]}" >&2)
  if [[ "$(uname -s)" == Linux ]]; then
    "$repo/scripts/product-artifact.sh" seal "$target_dir/release/evorch-core" \
      "$target_dir/release/evorch-process-guard" "$out" > /dev/null
  else
    "$repo/scripts/product-artifact.sh" seal "$target_dir/release/evorch-core" "$out" > /dev/null
  fi
}

# `web-ui-check.sh digest <sealed core> <dist>` with the sealed copy's own bundle on Linux.
run_check() { # <name> <dist> -> stderr of the check in $work/check.err, its status returned
  local name=$1 dir=$2
  if [[ "$(uname -s)" == Linux ]]; then
    EVORCH_PROCESS_GUARD_BUNDLE="$work/$name/guard-bundle.json" "$check" digest "$work/$name/evorch-core" "$dir" 2> "$work/check.err"
  else
    "$check" digest "$work/$name/evorch-core" "$dir" 2> "$work/check.err"
  fi
}

expect_fail() { # <name> <dist> <text of the refusal>
  if run_check "$1" "$2"; then
    cat "$work/check.err" >&2
    fail "the check accepted core $1 against $2"
  fi
  grep -qF -- "$3" "$work/check.err" || { cat "$work/check.err" >&2; fail "core $1 against $2 was refused for another reason than: $3"; }
  echo "ok: core $1 against $(basename "$2") refused ($3)"
}

# A: assets removed, the original manifest kept.
a="$work/dist-a"
cp -r "$dist" "$a"
wasm=$(cd "$a" && ls evorch-web_bg.*.wasm.br evorch-web_bg.*.wasm.gz)
(cd "$a" && rm -f $wasm)
[[ "$(jq -r .digest "$a/dist-manifest.json")" == "$(jq -r .digest "$dist/dist-manifest.json")" ]] || fail "A lost its manifest"
seal_core a "$a"
expect_fail a "$dist" "carries other web UI files"
expect_fail a "$a" "does not describe its files"

# B: a self-consistent other dist.
b="$work/dist-b"
cp -r "$dist" "$b"
(cd "$b" && rm -f ./*.gz)
jq -n --arg digest "sha256:$(listing_digest "$b")" '{schema: 1, digest: $digest, files: []}' > "$b/dist-manifest.json"
seal_core b "$b"
if ! run_check b "$b"; then
  cat "$work/check.err" >&2
  fail "the check refused core b against the dist it was built from"
fi
echo "ok: core b against its own dist accepted (control)"
expect_fail b "$dist" "carries other web UI files"

echo "web-ui-check mutants: passed"
