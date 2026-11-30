#!/usr/bin/env bash
# Build -> bind -> execute the same nextest metadata. No cargo invocation occurs
# after binding, so a caller hash cannot silently become stale before a test.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_BUILD_GC_ENABLED=false
die() { echo "guard-cargo: $*" >&2; exit 1; }
prepare() {
  local dir=$1; shift
  mkdir -p "$dir"
  cargo metadata --locked --format-version 1 >"$dir/cargo.json"
  cargo nextest list "$@" --list-type binaries-only --message-format json >"$dir/default-binaries.json"
}
case "${1:-}" in
  prepare) shift; prepare "$@"; exit 0;;
  run) shift;;
  *) die 'prepare DIR [Cargo selection...] | run [nextest arguments...]';;
esac
selection=() execution=() metadata='' binaries=''
while [[ $# -gt 0 ]]; do
  case "$1" in
    --cargo-metadata) metadata=$2;shift 2;;
    --binaries-metadata) binaries=$2;shift 2;;
    --package|-p|--features|-F|--test|--bin|--example|--bench|--exclude|--target|--cargo-profile|--manifest-path)
      selection+=("$1" "$2");shift 2;;
    --workspace|--locked|--offline|--frozen|--release|--all-features|--no-default-features|--lib|--bins|--tests|--all-targets)
      selection+=("$1");shift;;
    --) execution+=("$@");break;;
    --partition|--no-tests|--run-ignored|--success-output|--failure-output|--status-level|--final-status-level|--message-format|--test-threads|-j|--retries|--profile|-E|--filterset)
      execution+=("$1" "$2");shift 2;;
    *) execution+=("$1");shift;;
  esac
done
if [[ "$(uname -s)" == Linux ]]; then
  bundle=${EVORCH_PROCESS_GUARD_BUNDLE:?prepare with scripts/guard-artifact.sh prepare --profile release --out DIR}
  scripts/guard-artifact.sh verify "$bundle"
fi
if [[ -z "$metadata" && -z "$binaries" ]]; then
  work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
  prepare "$work" "${selection[@]}"
  metadata="$work/cargo.json"; binaries="$work/default-binaries.json"
elif [[ -z "$metadata" || -z "$binaries" ]]; then
  die 'both cargo and binaries metadata are required'
fi
if [[ "$(uname -s)" == Linux ]]; then
  scripts/guard-artifact.sh bind-callers --bundle "$bundle" --build-metadata "$binaries"
  scripts/guard-artifact.sh smoke "$bundle"
fi
# The entrance tests (crates/evorch-offline/tests/entrance_e2e.rs) need the real executables of
# packages they cannot depend on: the executables of THIS build, from the same metadata the
# test binaries come from, never whatever an earlier build left in target/. A package that is not
# part of the selection leaves its variable unset, and the test that needs it then fails.
bin_exe() { # bin_exe <bin name>
  jq -rs --arg name "$1" '[.[] | if has("rust-build-meta") then
      .["rust-build-meta"] as $meta | $meta["non-test-binaries"] | to_entries[] | .value[] | select(.kind == "bin-exe" and .name == $name) | (if (.path|startswith("/")) then .path else $meta["target-directory"] + "/" + .path end)
    else select(.reason == "compiler-artifact" and .executable != null and (.target.kind | index("bin")) and .profile.test == false and .target.name == $name) | .executable end] | unique | .[0] // empty' "$binaries"
}
if [[ -n "$binaries" ]]; then
  cli_exe=$(bin_exe evorch)
  core_exe=$(bin_exe evorch-core)
  worker_exe=$(bin_exe evorch-js-worker)
  [[ -z "$cli_exe" ]] || export EVORCH_ENTRANCE_CLI_EXE=$cli_exe
  [[ -z "$core_exe" ]] || export EVORCH_ENTRANCE_CORE_EXE=$core_exe
  [[ -z "$worker_exe" ]] || export EVORCH_B3_JS_WORKER_EXE=$worker_exe
  [[ -z "$cli_exe" ]] || export EVORCH_B3_CLI_EXE=$cli_exe
fi
# Do not exec: the EXIT trap owns the temporary metadata, not the test runner.
cargo nextest run --cargo-metadata "$metadata" --binaries-metadata "$binaries" "${execution[@]}"
