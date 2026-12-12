#!/usr/bin/env bash
# Negative tests of scripts/web-ui-check.sh on real, sealed cores (ADR 0045 plan v3 §2.6, F1).
#
# The check must not be satisfiable by a constant or by "some dist is there". The product has no
# digest constant: `evorch-core --print-web-ui-digest` hashes the table of embedded files at run
# time, so a constant can exist in a core only because a mutation put it there. Three cores are
# built (release, the arguments of the sealed product) and sealed like a product
# (scripts/product-artifact.sh seal):
#
#   A  a different set of assets: files removed, `dist-manifest.json` (the original manifest and
#      digest) kept. `digest` of A's core against the original dist fails ("other web UI files"),
#      and against A's own directory too (its manifest no longer describes its files).
#   B  a different, self-consistent set of assets: files removed and a manifest that describes what
#      is left. `digest` of B's core against B passes (the control: the check accepts what is
#      true) and against the original dist fails.
#   C  the original digest as a constant and no assets (Linux only): a core built without a dist
#      (its table is empty), whose copy had the original digest string appended after linking.
#      Before the injection the string is absent from the core, after it present, the table is
#      empty (`none` passes) and `digest` against the original dist fails ("carries no web UI
#      files"). The injection appends bytes to the ELF; on other systems a signed binary would be
#      damaged, so C is not run there.
#
# `published` (served under /next/) is refused for A (a listed file is not the one served) and C (no file).
#
# Usage: scripts/tests/test_web_ui_check_mutants.sh <dist>
#   <dist> is a dist written by scripts/build-web-ui.sh. Three release builds of the core run, each
#   relinking evorch-core; they build in this checkout's target directory, which keeps the last one.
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

# <name> <dist for the build, or - for none> [<text appended to the core after linking>]: builds the
# core with that dist and seals it into $work/<name>.
seal_core() {
  local name=$1 embedded=$2 appended=${3:-} out="$work/$1" exe="$work/$1.exe"
  if [[ "$embedded" == - ]]; then
    (cd "$repo" && env -u EVORCH_WEB_DIST CARGO_BUILD_GC_ENABLED=false \
      cargo build --locked --release "${cargo_args[@]}" >&2)
  else
    (cd "$repo" && EVORCH_WEB_DIST="$embedded" CARGO_BUILD_GC_ENABLED=false \
      cargo build --locked --release "${cargo_args[@]}" >&2)
  fi
  cp "$target_dir/release/evorch-core" "$exe"
  if [[ -n "$appended" ]]; then
    # `grep -q` in an `if`: no match is a status, not a failure of the script (set -e).
    if grep -aqF -- "$appended" "$exe"; then fail "core $name carries the text before it was appended"; fi
    printf '%s' "$appended" >> "$exe"
    grep -aqF -- "$appended" "$exe" || fail "core $name does not carry the appended text"
  fi
  if [[ "$(uname -s)" == Linux ]]; then
    "$repo/scripts/product-artifact.sh" seal "$exe" "$target_dir/release/evorch-process-guard" "$out" > /dev/null
  else
    "$repo/scripts/product-artifact.sh" seal "$exe" "$out" > /dev/null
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

# `web-ui-check.sh published <sealed core> <dist>`: the core must not serve what the manifest lists.
expect_published_fail() { # <name> <dist> <text of the refusal>
  if [[ "$(uname -s)" == Linux ]]; then
    if EVORCH_PROCESS_GUARD_BUNDLE="$work/$1/guard-bundle.json" "$check" published "$work/$1/evorch-core" "$2" 2> "$work/check.err"; then
      fail "published accepted core $1 against $2"
    fi
  elif "$check" published "$work/$1/evorch-core" "$2" 2> "$work/check.err"; then
    fail "published accepted core $1 against $2"
  fi
  grep -qF -- "$3" "$work/check.err" || { cat "$work/check.err" >&2; fail "published refused core $1 for another reason than: $3"; }
  echo "ok: core $1 not served as published against $(basename "$2") ($3)"
}

# A: a different set of assets (the original manifest kept).
a="$work/dist-a"
cp -r "$dist" "$a"
(cd "$a" && rm -f -- evorch-web_bg.*.wasm.br evorch-web_bg.*.wasm.gz)
[[ "$(jq -r .digest "$a/dist-manifest.json")" == "$(jq -r .digest "$dist/dist-manifest.json")" ]] || fail "A lost its manifest"
seal_core a "$a"
expect_fail a "$dist" "carries other web UI files"
expect_fail a "$a" "does not describe its files"
expect_published_fail a "$dist" "is not the file evorch-web_bg."

# B: a different, self-consistent set of assets.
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

# C: the original digest as a constant, no assets.
if [[ "$(uname -s)" == Linux ]]; then
  original=$(jq -r .digest "$dist/dist-manifest.json")
  seal_core c - "$original"
  grep -aqF -- "$original" "$work/c/evorch-core" || fail "the sealed core c does not carry the constant"
  if ! EVORCH_PROCESS_GUARD_BUNDLE="$work/c/guard-bundle.json" "$check" none "$work/c/evorch-core"; then
    fail "the table of core c is not empty"
  fi
  echo "ok: core c carries the constant and an empty table"
  expect_fail c "$dist" "carries no web UI files"
  expect_published_fail c "$dist" "/next/ answered 404, not 200"
else
  echo "skip: core c (the constant is appended to an ELF)"
fi

echo "web-ui-check mutants: passed"
