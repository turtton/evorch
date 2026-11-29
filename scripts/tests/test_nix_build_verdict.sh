#!/usr/bin/env bash
# Truth table of scripts/nix-build-verdict.sh, the verdict of the `nix-build`
# aggregate job, and the wiring of that job in the workflow. No network.
# shellcheck disable=SC2016 # the workflow expressions are matched literally
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
verdict=$root/scripts/nix-build-verdict.sh
workflow=$root/.github/workflows/ci.yml
failures=0

# expect <name> <pass|fail> <scope result> <full> <default result> <core result>
expect() {
  local name=$1 want=$2 status=0
  SCOPE_RESULT=$3 SCOPE_FULL=$4 DEFAULT_RESULT=$5 CORE_RESULT=$6 "$verdict" > /dev/null 2>&1 || status=$?
  local got=pass
  [ "$status" -eq 0 ] || got=fail
  if [ "$got" = "$want" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: want $want, got $got (exit $status)"
    failures=$((failures + 1))
  fi
}

# The two proven cases.
expect "no Nix change: both skipped" pass success false skipped skipped
expect "full: both success" pass success true success success

# The scope job itself is not trusted unless it succeeded.
for r in failure cancelled skipped ''; do
  expect "scope ${r:-unset} with full=false" fail "$r" false skipped skipped
  expect "scope ${r:-unset} with full=true" fail "$r" true success success
done

# A `full` output that is missing or corrupt is never the cargo-check-only case.
for f in '' True FALSE 1 yes 'true '; do
  expect "full='$f'" fail success "$f" skipped skipped
  expect "full='$f' with both success" fail success "$f" success success
done

# Once the full build is required, every non-success of either side fails.
for r in failure cancelled skipped ''; do
  expect "full: default $r" fail success true "$r" success
  expect "full: core $r" fail success true success "$r"
  expect "full: both $r" fail success true "$r" "$r"
done

# A full job that ran although the scope says full=false is inconsistent.
for r in success failure cancelled ''; do
  expect "no Nix change: default $r" fail success false "$r" skipped
  expect "no Nix change: core $r" fail success false skipped "$r"
done

# Unset variables fail closed.
status=0
env -u SCOPE_RESULT -u SCOPE_FULL -u DEFAULT_RESULT -u CORE_RESULT "$verdict" > /dev/null 2>&1 || status=$?
if [ "$status" -ne 0 ]; then echo "ok   nothing set"; else echo "FAIL nothing set passed"; failures=$((failures + 1)); fi

# The workflow: the aggregate keeps the check name and runs the script on the
# needs of the three jobs, and the full jobs start on the scope job's output alone.
job_block() { # <job>
  awk -v job="  $1:" '
    /^[^[:space:]]/ { in_jobs = ($0 == "jobs:"); next }
    !in_jobs { next }
    /^  [A-Za-z0-9_-]+:[[:space:]]*$/ { current = ($0 == job); next }
    current && $0 !~ /^[[:space:]]*#/ { print }
  ' "$workflow"
}
require() { # <name> <job> <fixed string>
  if job_block "$2" | grep -F -- "$3" > /dev/null; then
    echo "ok   $1"
  else
    echo "FAIL $1: '$3' not found in job $2"
    failures=$((failures + 1))
  fi
}
forbid() { # <name> <job> <fixed string>
  if job_block "$2" | grep -F -- "$3" > /dev/null; then
    echo "FAIL $1: '$3' found in job $2"
    failures=$((failures + 1))
  else
    echo "ok   $1"
  fi
}
require "aggregate always runs" nix-build "if: always()"
require "aggregate needs the three jobs" nix-build "needs: [nix-scope-check, nix-full-default, nix-full-core]"
require "aggregate runs the verdict script" nix-build "run: scripts/nix-build-verdict.sh"
for env_line in 'SCOPE_RESULT: ${{ needs.nix-scope-check.result }}' \
  'SCOPE_FULL: ${{ needs.nix-scope-check.outputs.full }}' \
  'DEFAULT_RESULT: ${{ needs.nix-full-default.result }}' \
  'CORE_RESULT: ${{ needs.nix-full-core.result }}'; do
  require "aggregate passes ${env_line%%:*}" nix-build "$env_line"
done
for job in nix-full-default nix-full-core; do
  require "$job needs only the scope job" "$job" "needs: nix-scope-check"
  require "$job starts on the scope output and survives a failed need" "$job" "if: \${{ !cancelled() && needs.nix-scope-check.result == 'success' && needs.nix-scope-check.outputs.full == 'true' }}"
  forbid "$job is not tied to quick-checks" "$job" quick-checks
  forbid "$job is not tied to otel" "$job" otel
done

# What each job does and when: the release check of the scope job, the early PR
# pushes, and the main uploads. A step is found by a fragment of its first line
# (`- name:` or `- uses:`).
# grep (no -q) and the awk below read their whole input: an early exit would
# fail the producer with SIGPIPE under pipefail once a job block is long.
step_block() { # <job> <first-line fragment>
  job_block "$1" | awk -v key="$2" '
    /^      - / { if (printing) done = 1; printing = (!done && index($0, key) > 0) }
    printing { print }
  '
}
step_require() { # <name> <job> <first-line fragment> <fixed string>
  if step_block "$2" "$3" | grep -F -- "$4" > /dev/null; then
    echo "ok   $1"
  else
    echo "FAIL $1: '$4' not found in step '$3' of job $2"
    failures=$((failures + 1))
  fi
}
step_forbid() { # <name> <job> <first-line fragment> <fixed string>
  if [ -z "$(step_block "$2" "$3")" ]; then
    echo "FAIL $1: step '$3' not found in job $2"
    failures=$((failures + 1))
  elif step_block "$2" "$3" | grep -F -- "$4" > /dev/null; then
    echo "FAIL $1: '$4' found in step '$3' of job $2"
    failures=$((failures + 1))
  else
    echo "ok   $1"
  fi
}
check_step="Check the shipped binaries without test configuration"
step_require "release check runs for non-full PRs and main" nix-scope-check "$check_step" "if: steps.scope.outputs.full == 'false' || github.ref == 'refs/heads/main'"
step_require "release check selects the shipped binaries" nix-scope-check "$check_step" "cargo check --locked --release -p evorch -p evorch-core -p process-guard --bin evorch --bin evorch-core --bin evorch-process-guard"
step_require "nix-check cache is saved on main only" nix-scope-check "Swatinem/rust-cache" "save-if: \${{ github.ref == 'refs/heads/main' }}"
step_require "nix-check cache is restored where the check runs" nix-scope-check "Swatinem/rust-cache" "if: steps.scope.outputs.full == 'false' || github.ref == 'refs/heads/main'"

same_repo_pr="if: github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == github.repository"
for what in "CLI:result-deps" "CEF:result-cef-deps"; do
  step="Cache PR ${what%%:*} dependencies in attic"
  link=${what##*:}
  step_require "early PR push of $link only for same-repo PRs" nix-full-default "$step" "$same_repo_pr"
  step_require "early PR push of $link keeps one short attempt" nix-full-default "$step" "ATTIC_PUSH_ATTEMPTS=1 ATTIC_PUSH_TIMEOUT=290s scripts/push-attic.sh ./$link"
  step_require "early PR push of $link continues on failure" nix-full-default "$step" "::warning::"
done
main_upload="if: success() && github.ref == 'refs/heads/main'"
step_require "default uploads on success on main only" nix-full-default "Push to attic" "$main_upload"
step_require "default uploads its four results" nix-full-default "Push to attic" "scripts/push-attic.sh ./result-attic ./result-default ./result-deps ./result-cef-deps"
step_require "core uploads on success on main only" nix-full-core "Push to attic" "$main_upload"
step_require "core uploads its result" nix-full-core "Push to attic" "scripts/push-attic.sh ./result-core"
step_require "core builds the attic client on main only" nix-full-core "Build patched attic client" "if: github.ref == 'refs/heads/main'"
step_require "default builds the attic client on every full run" nix-full-default "Build patched attic client" "nix build -L .#attic-client --out-link ./result-attic"
# The prefetch realises the output paths of the four dependency closures in one
# bounded call, only in the default job, and never fails the job.
prefetch="Prefetch dependency closures"
step_require "prefetch realises output paths in one call" nix-full-default "$prefetch" "nix-store --realise --keep-going"
step_require "prefetch is time-bounded" nix-full-default "$prefetch" "timeout --kill-after=10s 420s"
step_require "prefetch targets the four closures" nix-full-default "$prefetch" "evorch-deps evorch-gui-cef-deps cefDist ci-rust-toolchain"
step_forbid "prefetch never copies from the cache" nix-full-default "$prefetch" "nix copy"
step_forbid "prefetch never builds a derivation" nix-full-default "$prefetch" "nix build"
step_forbid "prefetch does not use continue-on-error" nix-full-default "$prefetch" "continue-on-error"
forbid "core job has no prefetch" nix-full-core "nix-store --realise"
step_forbid "default attic client build is unconditional" nix-full-default "Build patched attic client" "if:"
forbid "core pushes nothing on pull requests" nix-full-core "github.event_name == 'pull_request'"
forbid "core does not upload the default results" nix-full-core "result-default"
forbid "default does not upload the core result" nix-full-default "result-core"
require "default builds the default package" nix-full-default "nix build -L .#default --out-link ./result-default"
require "core builds the core package" nix-full-core "nix build -L .#evorch-core --out-link ./result-core"

# Run the prefetch step itself against stub nix commands. The real timeout is
# kept in the step; a stub `timeout` only shortens its 420 seconds for the test.
prefetch_tmp=$(mktemp -d)
trap 'rm -rf "$prefetch_tmp"' EXIT
real_timeout=$(command -v timeout)
mkdir -p "$prefetch_tmp/bin" "$prefetch_tmp/runner"
step_block nix-full-default "$prefetch" | sed -e '1,/^        run: |/d' -e 's/^          //' > "$prefetch_tmp/step.sh"
cat > "$prefetch_tmp/bin/timeout" <<STUB
#!/usr/bin/env bash
args=()
for a in "\$@"; do args+=("\${a/420s/2s}"); done
exec "$real_timeout" "\${args[@]}"
STUB
cat > "$prefetch_tmp/bin/nix" <<'STUB'
#!/usr/bin/env bash
case "$1 $2" in
  "config show") echo 24 ;;
  "eval --raw")
    attr=${3#.#}; attr=${attr%.outPath}
    n=$(($(cat "$STUB_DIR/evals" 2>/dev/null || echo 0) + 1)); echo "$n" > "$STUB_DIR/evals"
    [ "$n" -eq "${STUB_HANG_AT:-0}" ] && sleep 30
    [ "$n" -eq "${STUB_FAIL_AT:-0}" ] && exit 1
    echo "/nix/store/stub-$attr" ;;
  *) exit 2 ;;
esac
STUB
cat > "$prefetch_tmp/bin/nix-store" <<'STUB'
#!/usr/bin/env bash
case "$1" in
  --realise) echo "$*" >> "$STUB_DIR/realise" ;;
  --check-validity) [ "$2" != /nix/store/stub-cefDist ] ;;
esac
STUB
chmod +x "$prefetch_tmp/bin/"*
run_prefetch() { # <hang at eval n> <fail at eval n>; the output goes to prefetch.out
  rm -f "$prefetch_tmp/evals" "$prefetch_tmp/realise" "$prefetch_tmp/runner/prefetch-targets.txt"
  STUB_DIR=$prefetch_tmp STUB_HANG_AT=$1 STUB_FAIL_AT=$2 RUNNER_TEMP=$prefetch_tmp/runner \
    PATH="$prefetch_tmp/bin:$PATH" bash -e "$prefetch_tmp/step.sh" > "$prefetch_tmp/prefetch.out" 2>&1
}
prefetch_expect() { # <name> <fixed line fragment>
  if grep -qF -- "$2" "$prefetch_tmp/prefetch.out"; then
    echo "ok   $1"
  else
    echo "FAIL $1: '$2' not in the step output"
    failures=$((failures + 1))
  fi
}
status=0
run_prefetch 0 0 || status=$?
if [ "$status" -eq 0 ]; then echo "ok   prefetch succeeds when all is present"; else echo "FAIL prefetch exited $status"; failures=$((failures + 1)); fi
prefetch_expect "prefetch logs max-jobs" "nix max-jobs: 24"
prefetch_expect "prefetch reports a present target" "prefetch evorch-deps: present /nix/store/stub-evorch-deps"
prefetch_expect "prefetch reports a missing target" "prefetch cefDist: missing /nix/store/stub-cefDist"
if [ "$(wc -l < "$prefetch_tmp/realise")" -eq 1 ] && grep -qF "stub-ci-rust-toolchain" "$prefetch_tmp/realise"; then
  echo "ok   prefetch realises the four paths in a single call"
else
  echo "FAIL prefetch did not call --realise once with every path"
  failures=$((failures + 1))
fi
# The second evaluation hangs until the timeout: the first target has a path,
# the three later ones must still be reported.
status=0
run_prefetch 2 0 || status=$?
if [ "$status" -eq 0 ]; then echo "ok   prefetch survives a timeout during the evaluation"; else echo "FAIL prefetch exited $status on a timeout"; failures=$((failures + 1))
fi
prefetch_expect "timeout warns" "dependency prefetch timed out"
prefetch_expect "timeout: evaluated target is reported" "prefetch evorch-deps: present /nix/store/stub-evorch-deps"
for name in evorch-gui-cef-deps cefDist ci-rust-toolchain; do
  prefetch_expect "timeout: $name is reported as not evaluated" "prefetch ${name}: not evaluated"
done
if [ ! -e "$prefetch_tmp/realise" ]; then echo "ok   timeout during the evaluation realises nothing"; else echo "FAIL realise ran after the timeout"; failures=$((failures + 1)); fi
# An evaluation that fails is told apart from one that never ran.
status=0
run_prefetch 0 3 || status=$?
if [ "$status" -eq 0 ]; then echo "ok   prefetch survives a failed evaluation"; else echo "FAIL prefetch exited $status on a failed evaluation"; failures=$((failures + 1)); fi
prefetch_expect "failed evaluation is reported" "prefetch cefDist: evaluation failed"
prefetch_expect "targets after a failed evaluation are still prefetched" "prefetch ci-rust-toolchain: present /nix/store/stub-ci-rust-toolchain"

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)"
  exit 1
fi
echo "all nix-build-verdict cases passed"
