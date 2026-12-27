#!/usr/bin/env bash
# Cases for scripts/macos-ci-scope.sh, and the truth table of the ci job's verdict
# over the macOS jobs it skips. Run from anywhere; needs git and jq.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
scope=$root/scripts/macos-ci-scope.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

check() { # <name> <want> <got>
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: want '$2', got '$3'"
    failures=$((failures + 1))
  fi
}

# A repository with origin/main and a topic branch with one commit on top.
new_repo() { # <name> [path on main]
  repo=$work/$1
  git init -q -b main "$repo"
  git -C "$repo" config user.email test@example.invalid
  git -C "$repo" config user.name test
  git -C "$repo" config commit.gpgsign false
  mkdir -p "$(dirname "$repo/${2:-README.md}")"
  echo base > "$repo/${2:-README.md}"
  git -C "$repo" add -A
  git -C "$repo" commit -q -m base
  git -C "$repo" update-ref refs/remotes/origin/main HEAD
  git -C "$repo" checkout -q -b topic
}

commit() {
  git -C "$repo" add -A
  git -C "$repo" commit -q -m change
}

# The three outputs as "lifecycle product seatbelt".
decide() { # [env...]
  (cd "$repo" && env EVENT_NAME=pull_request BASE_REF=main FORCE=false "$@" "$scope" 2> /dev/null) \
    | sed -n 's/^run_[a-z]*=//p' | tr '\n' ' ' | sed 's/ $//'
}

case_path() { # <want> <path>
  new_repo "path-$((++n))"
  mkdir -p "$(dirname "$repo/$2")"
  echo changed > "$repo/$2"
  commit
  check "$2" "$1" "$(decide)"
}
n=0

case_path "false false false" docs/readme.md
case_path "false false false" crates/gui/src/lib.rs
case_path "false false false" scripts/check-harness.sh
case_path "false false false" .github/workflows/release.yml
case_path "false false false" examples/benchmark/clamp/Cargo.lock
# Each job's own paths.
case_path "true true false" crates/core-instance/src/lib.rs
case_path "true true false" crates/gui/src/core_client/mod.rs
case_path "true true false" crates/gui/tests/restart_actor.rs
case_path "true true false" crates/evorch/src/cli/mod.rs
case_path "true true false" scripts/product-artifact.sh
case_path "false true false" scripts/build-web-ui.sh
case_path "false true false" scripts/web-ui-check.sh
case_path "false true false" scripts/sccache-ci.sh
case_path "false true false" scripts/sccache-generations.sh
case_path "false true false" .github/actions/sccache/action.yml
case_path "false false true" crates/tools/src/lib.rs
case_path "false false true" crates/providers/src/lib.rs
case_path "false false true" sidecars/claude-agent-sdk/bridge.mjs
case_path "false false true" flake.lock
# Shared paths.
case_path "true true true" crates/sandbox/src/lib.rs
case_path "true true true" crates/evorch-core/src/restart.rs
case_path "true true true" Cargo.lock
case_path "true true true" rust-toolchain.toml
case_path "true true true" .github/workflows/ci.yml
case_path "true true true" scripts/macos-ci-scope.sh
case_path "false false false" scripts/tests/test_macos_ci_scope.sh

# A rename out of a listed path still counts.
new_repo rename crates/sandbox/src/lib.rs
git -C "$repo" mv crates/sandbox/src/lib.rs moved.rs
commit
check "rename out of a listed path" "true true true" "$(decide)"

# A change only on the base side is not the pull request's.
new_repo base-side
echo changed > "$repo/docs.md"
commit
git -C "$repo" checkout -q main
echo n > "$repo/Cargo.lock"
commit
git -C "$repo" update-ref refs/remotes/origin/main HEAD
git -C "$repo" checkout -q topic
check "base-side change ignored" "false false false" "$(decide)"

# A long diff whose first line matches.
new_repo long
echo changed > "$repo/Cargo.lock"
mkdir "$repo/docs"
for i in $(seq 1 3000); do : > "$repo/docs/a-file-with-a-long-name-to-fill-the-pipe-buffer-$i.md"; done
commit
check "long diff" "true true true" "$(decide)"

# Fail-safe and forced cases, on a change that would otherwise skip every job.
new_repo docs-only
echo changed > "$repo/docs.md"
commit
check "docs only" "false false false" "$(decide)"
check "ci:macos label" "true true true" "$(decide FORCE=true)"
check "push event" "true true true" "$(decide EVENT_NAME=push)"
check "missing event" "true true true" "$(decide EVENT_NAME=)"
check "unresolvable base" "true true true" "$(decide BASE_REF=no-such-branch)"

# The verdict step of the ci job, run as the workflow has it: a skipped macOS job
# passes only when macos-scope succeeded and said false for that job.
verdict=$work/verdict.sh
awk '
  /^  [a-z0-9-]+:$/ { job = $1 }
  job == "ci:" && /name: Require every job to succeed/ { step = 1 }
  step && /^        run: \|$/ { body = 1; next }
  body && !/^          / && !/^$/ { exit }
  body { print substr($0, 11) }
' "$root/.github/workflows/ci.yml" > "$verdict"
[ -s "$verdict" ] || { echo "FAIL cannot extract the verdict step"; exit 1; }

# needs <scope result> <run_lifecycle> <run_product> <run_seatbelt> <lifecycle> <product> <seatbelt> [tests]
needs() {
  jq -n --arg scope "$1" --arg rl "$2" --arg rp "$3" --arg rs "$4" \
    --arg l "$5" --arg p "$6" --arg s "$7" --arg tests "${8:-success}" '{
    "macos-scope": {result: $scope, outputs: {run_lifecycle: $rl, run_product: $rp, run_seatbelt: $rs}},
    "macos-core-lifecycle": {result: $l, outputs: {}},
    "macos-core-product": {result: $p, outputs: {}},
    "macos-seatbelt": {result: $s, outputs: {}},
    "tests": {result: $tests, outputs: {}}
  }'
}

verdict_case() { # <name> <pass|fail> <needs args...>
  local name=$1 want=$2 got=pass
  shift 2
  NEEDS=$(needs "$@") bash -e "$verdict" > /dev/null 2>&1 || got=fail
  check "verdict: $name" "$want" "$got"
}

verdict_case "every job ran" pass success true true true success success success
verdict_case "every macOS job skipped as decided" pass success false false false skipped skipped skipped
verdict_case "only the decided job skipped" pass success true false true success skipped success
verdict_case "lifecycle skipped though wanted" fail success true false false skipped skipped skipped
verdict_case "product skipped though wanted" fail success false true false skipped skipped skipped
verdict_case "seatbelt skipped though wanted" fail success false false true skipped skipped skipped
verdict_case "skipped without a decision" fail success "" "" "" skipped skipped skipped
verdict_case "scope failed" fail failure "" "" "" skipped skipped skipped
verdict_case "scope failed with outputs" fail failure false false false skipped skipped skipped
verdict_case "scope skipped" fail skipped false false false skipped skipped skipped
verdict_case "macOS job failed" fail success false false false failure skipped skipped
verdict_case "macOS job cancelled" fail success false false false skipped cancelled skipped
verdict_case "another job skipped" fail success false false false skipped skipped skipped skipped

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)"
  exit 1
fi
echo "all macos-ci-scope cases passed"
