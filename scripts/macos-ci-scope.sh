#!/usr/bin/env bash
# Decide which macOS CI jobs have to run, on Linux and before any macOS runner is
# requested.
#
# Usage: scripts/macos-ci-scope.sh
# Environment: EVENT_NAME (github.event_name), BASE_REF (github.base_ref), FORCE
# (`true` while the pull request carries the `ci:macos` label).
#
# Prints `run_lifecycle=`, `run_product=` and `run_seatbelt=` (GITHUB_OUTPUT
# format) to stdout and the reason to stderr. Only a pull request whose diff could
# be read is narrowed: any other event, the label and anything this script cannot
# decide answer `true`, so a skip is only ever the proven case.
set -euo pipefail

self='scripts/macos-ci-scope\.sh$'
# macos-core-lifecycle (ADR 0054), and macos-core-product on the web UI scripts and the
# sccache scripts and composite of its darwin-release build too.
core='crates/(core-instance|core-launcher|evorch-core|storage|workbench-host)/|crates/gui/src/core_client/|crates/core-client-e2e/|crates/evorch/src/cli/|crates/evorch/tests/restart_admin|crates/sandbox/|crates/runtime/src/(quiesce|runtime|learning_jobs)|crates/runtime/tests/|crates/test-support/|Cargo\.(toml|lock)$|rust-toolchain\.toml$|\.github/workflows/ci\.yml$'
lifecycle="^($core|scripts/product-artifact\.sh$|$self)"
product="^($core|scripts/(product-artifact|build-web-ui|web-ui-check|sccache-ci|sccache-generations)\.sh$|\.github/actions/sccache/|$self)"
# macos-seatbelt (ADR 0053 D5): the sandbox, the tools, the runtime launch paths,
# the crates the Claude Agent SDK path runs through, the bridge and the build,
# and the cloud sync walk (ADR 0056).
seatbelt="^(crates/(cloud|sandbox|tools|runtime|process-guard|evorch-js-worker|js-engine)/|crates/(providers|routing|workbench-host|config)/|crates/evorch-core/src/(restart|lifecycle)|sidecars/claude-agent-sdk/|flake\.(nix|lock)$|Cargo\.(toml|lock)$|rust-toolchain\.toml$|\.github/workflows/ci\.yml$|$self)"

emit() { # <lifecycle> <product> <seatbelt>
  echo "run_lifecycle=$1"
  echo "run_product=$2"
  echo "run_seatbelt=$3"
}

all() {
  echo "macos-ci-scope: $1 -> every macOS job runs" >&2
  emit true true true
  exit 0
}

[ "${EVENT_NAME:-}" = pull_request ] || all "event '${EVENT_NAME:-}' is not a pull request"
[ "${FORCE:-}" != true ] || all "the pull request has the ci:macos label"

# --no-renames lists both sides of a rename, so a file moved out of a listed
# path still matches.
changed=$(git diff --name-only --no-renames "origin/${BASE_REF:-}...HEAD") || all "git diff failed"

# Only grep's "no line matched" (1) skips a job. A here-string, not a pipe: with
# pipefail, grep -q leaving early could fail the writer and look like no match.
decide() { # <job> <pattern>
  local status=0
  grep -qE -- "$2" <<< "$changed" || status=$?
  if [ "$status" = 1 ]; then
    echo "macos-ci-scope: no $1 path changed" >&2
    echo false
  else
    echo true
  fi
}

run_lifecycle=$(decide lifecycle "$lifecycle")
run_product=$(decide product "$product")
run_seatbelt=$(decide seatbelt "$seatbelt")
emit "$run_lifecycle" "$run_product" "$run_seatbelt"
