#!/usr/bin/env bash
# Static regression tests of .github/workflows/ci.yml against
# scripts/ci-test-groups.json. No cargo, no network.
#
# Two contracts are checked, neither as a hard-coded count:
#  1. The `tests` matrix repeats the groups and shard counts of
#     scripts/ci-test-groups.json: the same groups, every shard 1..N exactly once,
#     the shard count of each cell equal to the JSON, and the CEF attribute set
#     exactly for the groups that build `evorch-renderer` (it links the CEF distribution). (run-test-group.sh and the merge
#     gate of `ci` only catch a drift once a run has started.)
#  2. A job that installs the sealed product artifact reaches it in one of two
#     ways: it `needs: product-artifact` (the cache-save job), or it is a
#     consumer that starts next to the producer, waits for the producer's
#     success with scripts/wait-product-artifact.sh, and holds exactly the
#     read-only permissions that wait needs. docs-schema is the one consumer
#     that does both: it needs the producer (so its runner does not idle waiting
#     for it) and keeps the wait, the source check and the install.
#  3. The producer's upload of `product-core` replaces an older same-name artifact
#     (`overwrite: true`), so a re-run after a failed attempt cannot leave two.
#  4. The shared dependency cache has one writer. Every job that restores the
#     `ci-workspace-v2` key only restores it (`save-if: false`), only cache-save
#     saves it, readers carry the job-level env that is part of the key, and the
#     browser and CEF jobs build into the shared target. Every `prepare` and
#     `cargo build` line of those jobs is also in cache-save, and each cef-e2e step
#     that builds or runs belongs to a cell.
#  5. Scheduling: docs-schema starts after the producer, browser-e2e after
#     quick-checks, every other job keeps its needs; a PR supersedes older
#     runs, a main run does not.
#  6. cef-e2e is one job with the six real-CEF invocations, each with its
#     prerequisite builds and --no-tests fail.
#  7. cache-save restores the shared cache with an id and runs every step
#     after the restore (except the disk report) only when the restore was not an
#     exact hit; the condition behaves as a truth table over the output.
#  8. Nothing is left to a main push: the former embedded-GUI jobs (offscreen-gate,
#     gui-evidence), the main-only-gui suite, the PR screenshot producer and its
#     publisher workflow are gone; every event runs cache, io and remaining; no
#     step may continue on error.
#  9. The release expiry cells (core_expiry and core_browser_expiry) run in one
#     job, release-expiry, that the `ci` gate needs: both release test binaries
#     are prepared once and their listing is checked against the three groups
#     before the product is installed, nothing compiles after the install, the
#     six cells run once each from that one prepared metadata, and the CEF
#     distribution reaches only the CEF helper build and the CEF cells' step (never
#     GITHUB_ENV; core and Chromium cells run without it). The shards, browser-e2e
#     and cef-e2e no longer run them, and their SIGKILL cells stay.
# 10. sccache (.github/actions/sccache, scripts/sccache-ci.sh): the wrapper is set
#     only in the env of the build steps meant to use it, never on a job, in
#     GITHUB_ENV or through CARGO_BUILD_RUSTC_WRAPPER; the shared composite
#     restores and starts the server but neither saves nor writes GITHUB_ENV and
#     calls only pinned actions; it comes after the rust-cache restore; the
#     statistics step directly follows the build; only a main push, on its first
#     attempt, decides and saves, after the guard tests and the upload; the one
#     job that retires generations (sccache-prune) is the only one with
#     actions: write and is not part of the `ci` gate.
# 11. One RUSTFLAGS value: every workflow entry is the same, and the dev shell of
#     flake.nix appends its mold flag only when no linker is named yet, so it
#     leaves CI's value alone and applying it twice changes nothing. A different
#     string makes cargo check or build the same source again.
# Each check also fails on a mutated copy of the real files.
# shellcheck disable=SC2016 # the workflow expression is matched literally
set -euo pipefail
cd "$(dirname "$0")/../.."
work=$(mktemp -d "${TMPDIR:-/tmp}/test-ci-workflow-config.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

# Writes one file per job (comment lines dropped) into the output directory.
split_jobs() { # <ci.yml> <outdir>
  mkdir -p "$2"
  awk -v dir="$2" '
    /^jobs:/ { in_jobs = 1; next }
    /^[^[:space:]]/ { in_jobs = 0 }
    in_jobs && /^  [a-z0-9-]+:[[:space:]]*$/ { name = $1; sub(/:$/, "", name); out = dir "/" name; printf "" > out; next }
    in_jobs && out && $0 !~ /^[[:space:]]*#/ { print > out }
  ' "$1"
}

check_matrix() { # <ci.yml> <groups.json>
  local ci=$1 groups=$2 cells group n want_cef bad=0
  cells=$(sed -n 's/^ *- { group: \([a-z-]*\), shard: \([0-9]*\), shards: \([0-9]*\), cef: \(true\|false\) }$/\1 \2 \3 \4/p' "$ci")
  [[ -n "$cells" ]] || { echo "no tests matrix cells found" >&2; return 1; }
  if [[ "$(awk '{ print $1 }' <<< "$cells" | sort -u)" != "$(jq -r '.groups | keys[]' "$groups" | sort)" ]]; then
    echo "matrix groups differ from $groups" >&2
    bad=1
  fi
  while read -r group; do
    n=$(jq -r --arg g "$group" '.groups[$g].shards' "$groups")
    if [[ "$(awk -v g="$group" '$1 == g { print $2 }' <<< "$cells" | sort -n | tr '\n' ' ')" != "$(seq -s ' ' 1 "$n") " ]]; then
      echo "group $group: shards are not exactly 1..$n" >&2
      bad=1
    fi
    if [[ "$(awk -v g="$group" '$1 == g { print $3 }' <<< "$cells" | sort -u | tr '\n' ' ')" != "$n " ]]; then
      echo "group $group: a cell's shard count is not $n" >&2
      bad=1
    fi
    want_cef=false
    if jq -e --arg g "$group" '.groups[$g].packages | index("evorch-renderer")' "$groups" > /dev/null; then want_cef=true; fi
    if [[ "$(awk -v g="$group" '$1 == g { print $4 }' <<< "$cells" | sort -u | tr '\n' ' ')" != "$want_cef " ]]; then
      echo "group $group: cef must be $want_cef" >&2
      bad=1
    fi
  done < <(jq -r '.groups | keys[]' "$groups")
  return "$bad"
}

line_of() { grep -n -m1 -- "$1" "$2" | cut -d: -f1; }

check_consumers() { # <ci.yml>
  local ci=$1 dir bad=0 job f needs_producer waits wait_line source_line install_line
  dir=$(mktemp -d "$work/jobs.XXXXXX")
  split_jobs "$ci" "$dir"
  for f in "$dir"/*; do
    job=${f##*/}
    [[ "$job" != product-artifact ]] || continue
    grep -q 'scripts/product-artifact.sh install' "$f" || continue
    needs_producer=false
    waits=false
    if grep -E '^    needs:' "$f" | grep -q 'product-artifact'; then needs_producer=true; fi
    if grep -q 'scripts/wait-product-artifact.sh' "$f"; then waits=true; fi
    if [[ "$job" == docs-schema ]]; then
      if [[ "$needs_producer" != true || "$waits" != true ]]; then
        echo "docs-schema must need product-artifact and keep the wait (needs=$needs_producer, waits=$waits)" >&2
        bad=1
        continue
      fi
    elif [[ "$needs_producer" == "$waits" ]]; then
      echo "$job: must either need product-artifact or wait for it with scripts/wait-product-artifact.sh (needs=$needs_producer, waits=$waits)" >&2
      bad=1
      continue
    fi
    [[ "$waits" == true ]] || continue
    if [[ "$(awk '/^    permissions:/ { on = 1; next } on && /^      [a-z-]+: / { print $1 $2; next } on { exit }' "$f" | sort | tr '\n' ' ')" != "actions:read contents:read " ]]; then
      echo "$job: permissions must be exactly contents: read and actions: read" >&2
      bad=1
    fi
    if ! grep -q '^          GITHUB_TOKEN: \${{ github.token }}$' "$f"; then
      echo "$job: the wait step must receive the workflow token" >&2
      bad=1
    fi
    wait_line=$(line_of 'scripts/wait-product-artifact.sh$' "$f")
    source_line=$(line_of 'wait-product-artifact.sh check-source' "$f")
    install_line=$(line_of 'scripts/product-artifact.sh install' "$f")
    if ! [[ -n "$wait_line" && -n "$source_line" && -n "$install_line" ]] \
      || ! ((wait_line < source_line && source_line < install_line)); then
      echo "$job: wait, source check and install must come in that order" >&2
      bad=1
    fi
  done
  return "$bad"
}

check_producer_overwrite() { # <ci.yml>
  local dir
  dir=$(mktemp -d "$work/producer.XXXXXX")
  split_jobs "$1" "$dir"
  [[ -f "$dir/product-artifact" ]] || { echo "no product-artifact job" >&2; return 1; }
  # The upload step is the one that names product-core.
  awk '
    /^      - / { if (step ~ /actions\/upload-artifact/ && step ~ /name: product-core/) { found = 1; if (step ~ /\n *overwrite: true\n/) good = 1 } step = "" }
    { step = step "\n" $0 }
    END { if (step ~ /actions\/upload-artifact/ && step ~ /name: product-core/) { found = 1; if (step ~ /\n *overwrite: true(\n|$)/) good = 1 } exit !(found && good) }
  ' "$dir/product-artifact" || { echo "the product-core upload must set overwrite: true" >&2; return 1; }
}

cache_key='${{ runner.os }}-ci-workspace-v2'
cargo_step_re='(guard-cargo\.sh |release-expiry\.sh |cargo (build|test|run|nextest|clippy|check) )'
readers=(lint docs-schema otel tests browser-e2e cef-e2e release-expiry)

# Prints "<job> <shared-key> <save-if>" (tab separated) for each rust-cache step.
cache_steps() { # <ci.yml>
  local dir f
  dir=$(mktemp -d "$work/cache.XXXXXX")
  split_jobs "$1" "$dir"
  for f in "$dir"/*; do
    awk -v job="${f##*/}" '
      /uses: Swatinem\/rust-cache@/ { on = 1; key = ""; save = ""; next }
      on && /^          shared-key: / { key = $0; sub(/^          shared-key: /, "", key) }
      on && /^          save-if: / { save = $0; sub(/^          save-if: /, "", save) }
      on && key != "" && save != "" { print job "\t" key "\t" save; on = 0 }
    ' "$f"
  done
}

job_env() { # <job file> <KEY>: value of a job-level env entry
  awk -v key="$2" '
    /^    env:/ { on = 1; next }
    on && /^      [A-Za-z_]+: / { k = $1; sub(/:$/, "", k); if (k == key) { sub(/^      [A-Za-z_]+: /, ""); print; exit } next }
    on { exit }
  ' "$1"
}

check_cache_wiring() { # <ci.yml>
  local ci=$1 bad=0 dir job key save writer_env reader_env k steps writers=0
  dir=$(mktemp -d "$work/wiring.XXXXXX")
  split_jobs "$ci" "$dir"
  steps=$(cache_steps "$ci")
  while IFS=$'\t' read -r job key save; do
    [[ "$key" == "$cache_key" ]] || continue
    if [[ "$job" == cache-save ]]; then
      [[ "$save" == true ]] || { echo "cache-save must save the shared key (save-if: true)" >&2; bad=1; }
      writers=$((writers + 1))
    elif [[ "$save" != false ]]; then
      echo "$job restores the shared key and must not save it (save-if: $save)" >&2
      bad=1
    fi
  done <<< "$steps"
  [[ "$writers" == 1 ]] || { echo "the shared key must have exactly one writer, found $writers" >&2; bad=1; }
  for job in "${readers[@]}"; do
    grep -q -F "$job	$cache_key	false" <<< "$steps" || { echo "$job must restore the shared key without saving it" >&2; bad=1; }
  done
  # The key hashes the job-level CARGO_* and RUSTFLAGS: a reader that differs from
  # the writer restores nothing.
  for k in CARGO_PROFILE_DEV_DEBUG CARGO_PROFILE_TEST_DEBUG RUSTFLAGS; do
    writer_env=$(job_env "$dir/cache-save" "$k")
    [[ -n "$writer_env" ]] || { echo "cache-save has no job-level $k" >&2; bad=1; continue; }
    for job in "${readers[@]}"; do
      reader_env=$(job_env "$dir/$job" "$k")
      [[ "$reader_env" == "$writer_env" ]] || { echo "$job: job-level $k differs from cache-save" >&2; bad=1; }
    done
  done
  for job in "${readers[@]}" cache-save; do
    [[ -z "$(job_env "$dir/$job" CARGO_TARGET_DIR)" ]] || { echo "$job: CARGO_TARGET_DIR belongs on cargo steps, not the job" >&2; bad=1; }
  done
  return "$bad"
}

# The cargo steps of browser-e2e and cef-e2e build into the shared target, and no
# line names the default target directory.
check_e2e_target() { # <ci.yml>
  local ci=$1 dir job bad=0
  dir=$(mktemp -d "$work/target.XXXXXX")
  split_jobs "$ci" "$dir"
  for job in browser-e2e cef-e2e release-expiry; do
    awk -v job="$job" -v re="$cargo_step_re" '
      function flush() { if (step ~ re && step !~ /CARGO_TARGET_DIR: target\/ci-shared\n/) { print job ": a cargo step without CARGO_TARGET_DIR: target/ci-shared:" step; bad = 1 } }
      /^      - / { flush(); step = "" }
      { step = step "\n" $0 }
      END { flush(); exit bad }
    ' "$dir/$job" >&2 || bad=1
    if grep -q 'target/debug' "$dir/$job"; then
      echo "$job: a line names target/debug instead of the shared target" >&2
      bad=1
    fi
  done
  return "$bad"
}

recipe_lines() { # <job file>: the prepare selections, cargo build and check lines, target installs
  sed -n -e 's/^ *scripts\/guard-cargo\.sh prepare "[^"]*" /prepare /p' -e 's/^ *\(cargo build .*\)$/\1/p' -e 's/^ *\(cargo check .*\)$/\1/p' -e 's/^ *\(rustup target add .*\)$/\1/p' "$1" | sort -u
}

# Every prepare selection, cargo build and cargo check of the readers is also built by cache-save.
check_recipe_covers_readers() { # <ci.yml>
  local ci=$1 dir job bad=0 missing
  dir=$(mktemp -d "$work/recipe.XXXXXX")
  split_jobs "$ci" "$dir"
  for job in lint browser-e2e cef-e2e release-expiry; do
    [[ -n "$(recipe_lines "$dir/$job")" ]] || { echo "$job: no prepare, cargo build or check lines found" >&2; bad=1; continue; }
    missing=$(comm -23 <(recipe_lines "$dir/$job") <(recipe_lines "$dir/cache-save"))
    if [[ -n "$missing" ]]; then
      echo "cache-save does not build what $job builds:" >&2
      sed 's/^/  /' <<< "$missing" >&2
      bad=1
    fi
  done
  return "$bad"
}

# cef-e2e is one job: no matrix, the six real-CEF invocations in order, each in a
# step that also holds what the invocation needs (the helper and renderer builds,
# the binaries it is pointed at) and fails when it selects no test.
check_cef_single() { # <ci.yml>
  local dir f bad=0 i prev=0 line steps invocation want
  dir=$(mktemp -d "$work/cef.XXXXXX")
  split_jobs "$1" "$dir"
  f="$dir/cef-e2e"
  [[ -s "$f" ]] || { echo "no cef-e2e job" >&2; return 1; }
  if grep -Eq '^    strategy:|matrix' "$f"; then
    echo "cef-e2e must be a single job without a matrix" >&2
    bad=1
  fi
  if grep -q 'name: cef-e2e (' "$f"; then
    echo "cef-e2e must not carry a cell name" >&2
    bad=1
  fi
  local -a invocations=(
    'scripts/guard-cargo.sh run -p browser-cef --features cef --run-ignored all'
    'scripts/guard-cargo.sh run -p evorch-renderer --run-ignored all'
    'scripts/guard-cargo.sh run -p evorch-core --features renderer-test-helper --test renderer_owner_cef --run-ignored only'
    'scripts/guard-cargo.sh run -p core-client-e2e --test preview_cef --run-ignored only'
    'scripts/guard-cargo.sh run -p evorch-core --test f4_product_cef --test agent_observation_restart --test public_restart_product --run-ignored only'
    'scripts/guard-cargo.sh run -p core-client-e2e --test agent_observation_gui --run-ignored only'
  )
  local helper='cargo build -p browser-cef --features cef --bin evorch-cef-helper' renderer='cargo build -p evorch-renderer'
  # needs[i]: what the step of invocation i must contain besides the invocation
  # itself, separated by |.
  local -a needs=(
    ''
    "$helper"
    "$renderer|EVORCH_RENDERER_EXE=|renderer_owner_cef"
    "$renderer|$helper|EVORCH_RENDERER_EXE="
    ''
    ''
  )
  for i in "${!invocations[@]}"; do
    invocation=${invocations[$i]}
    if [[ "$(grep -cF -- "$invocation" "$f")" != 1 ]]; then
      echo "cef-e2e must run invocation $((i + 1)) exactly once: $invocation" >&2
      bad=1
      continue
    fi
    line=$(grep -nF -- "$invocation" "$f" | cut -d: -f1)
    if ((line <= prev)); then
      echo "cef-e2e invocation $((i + 1)) is out of order" >&2
      bad=1
    fi
    prev=$line
    steps=$(awk -v needle="$invocation" '
      function flush() { if (index(step, needle)) { print step; found = 1 } }
      /^      - / { flush(); step = "" }
      { step = step "\n" $0 }
      END { flush(); exit !found }
    ' "$f") || { echo "cef-e2e: no step holds invocation $((i + 1))" >&2; bad=1; continue; }
    if ! grep -qF -- "$invocation --success-output immediate --no-tests fail" <<< "$steps"; then
      echo "cef-e2e invocation $((i + 1)) must keep --success-output immediate --no-tests fail" >&2
      bad=1
    fi
    if [[ -n "${needs[$i]}" ]]; then
      while IFS= read -r want; do
        grep -qF -- "$want" <<< "$steps" || { echo "cef-e2e invocation $((i + 1)): its step lacks $want" >&2; bad=1; }
      done < <(tr '|' '\n' <<< "${needs[$i]}")
    fi
  done
  return "$bad"
}

job_needs() { # <job file>: the job-level needs, normalised to a sorted word list
  grep -E '^    needs:' "$1" | sed -E 's/^    needs: *//; s/[][,]/ /g' | tr -s ' ' '\n' | grep -v '^$' | sort | tr '\n' ' '
}

check_scheduling() { # <ci.yml>
  local ci=$1 dir bad=0 job want
  dir=$(mktemp -d "$work/sched.XXXXXX")
  split_jobs "$ci" "$dir"
  # docs-schema starts after the producer, browser-e2e after quick-checks; every
  # other job keeps the needs it had.
  declare -A expected=(
    [ci]='docs-schema dylint lint macos-core-lifecycle macos-core-product macos-scope macos-seatbelt otel product-artifact quick-checks release-expiry scope-gate tests windows-lower-layers '
    [dylint]=''
    [release-expiry]='scope-gate '
    [docs-schema]='product-artifact '
    [browser-e2e]='quick-checks scope-gate '
    [tests]='scope-gate '
    [cef-e2e]='scope-gate '
    [cache-save]='product-artifact '
    [macos-core-lifecycle]='lint macos-scope quick-checks scope-gate '
    [macos-core-product]='lint macos-scope product-artifact quick-checks scope-gate '
    [macos-seatbelt]='lint macos-scope quick-checks scope-gate '
  )
  for job in "${!expected[@]}"; do
    want=${expected[$job]}
    if [[ "$(job_needs "$dir/$job")" != "$want" ]]; then
      echo "$job: needs are '$(job_needs "$dir/$job")', expected '$want'" >&2
      bad=1
    fi
  done
  grep -q -F "cancel-in-progress: \${{ github.event_name == 'pull_request' }}" "$ci" \
    || { echo "only pull request runs may be cancelled by a newer run" >&2; bad=1; }
  return "$bad"
}

# The macOS jobs (ADR 0053 D5, B2): each runs when macos-scope succeeded and asked
# for it (macos-core-product also needs the product-artifact upload) and, on a
# pull request, only after lint, quick-checks and scope-gate succeeded; a main
# push runs whatever those gates report. !cancelled() keeps a failed gate from
# skipping the job on a push.
job_if() { # <job file>: the job-level if, folded to one line
  awk '/^    if: >-$/ { on = 1; next } on && /^      / { sub(/^ +/, ""); printf "%s ", $0; next } on { exit } /^    if: / { sub(/^    if: /, ""); print; exit }' "$1" | sed 's/ *$//'
}
check_macos_gates() { # <ci.yml>
  local dir bad=0 job out extra want
  dir=$(mktemp -d "$work/macgate.XXXXXX")
  split_jobs "$1" "$dir"
  for job in macos-core-lifecycle:run_lifecycle macos-core-product:run_product macos-seatbelt:run_seatbelt; do
    out=${job#*:}; job=${job%%:*}
    extra=''
    [[ $job == macos-core-product ]] && extra=" && needs.product-artifact.result == 'success'"
    want="!cancelled() && needs.macos-scope.result == 'success' && needs.macos-scope.outputs.$out == 'true'$extra && (github.event_name != 'pull_request' || (needs.lint.result == 'success' && needs.quick-checks.result == 'success' && needs.scope-gate.result == 'success'))"
    if [[ "$(job_if "$dir/$job")" != "$want" ]]; then
      echo "$job: if is '$(job_if "$dir/$job")', expected '$want'" >&2
      bad=1
    fi
  done
  return "$bad"
}

# cache-save: the restore step has an id; the steps before it never read its
# output; every step after it except the disk report runs only without an exact hit.
cache_hit_condition="if: steps.workspace-cache.outputs.cache-hit != 'true'"
check_cache_hit() { # <ci.yml>
  local dir f bad=0
  dir=$(mktemp -d "$work/hit.XXXXXX")
  split_jobs "$1" "$dir"
  f="$dir/cache-save"
  awk -v cond="$cache_hit_condition" '
    function flush() {
      if (step == "") return
      is_restore = (step ~ /Swatinem\/rust-cache@/)
      has_cond = (index(step, "\n        " cond "\n") > 0)
      mentions = (step ~ /workspace-cache/)
      if (is_restore) {
        restored = 1
        if (step !~ /\n        id: workspace-cache\n/) { print "the restore step has no id: workspace-cache"; bad = 1 }
        if (step ~ /\n        if:/) { print "the restore step must always run"; bad = 1 }
        if (step !~ /\n          save-if: true(\n|$)/) { print "the restore step must keep save-if: true"; bad = 1 }
        if (step ~ /lookup-only/) { print "the restore step must not be lookup-only"; bad = 1 }
      } else if (!restored) {
        if (mentions) { print "a step before the restore reads its output:" step; bad = 1 }
      } else if (step ~ /name: Report disk usage/) {
        if (mentions) { print "the disk report must not depend on the restore"; bad = 1 }
      } else if (!has_cond) {
        print "a step after the restore lacks the cache-hit condition:" step; bad = 1
      }
    }
    /^      - / { flush(); step = "" }
    { step = step "\n" $0 }
    END { flush(); if (!restored) { print "no restore step"; bad = 1 } exit bad }
  ' "$f" >&2 || bad=1
  [[ "$(grep -c 'rust-cache@' "$f")" == 1 ]] || { echo "cache-save restores the cache more than once" >&2; bad=1; }
  return "$bad"
}

# The condition as a truth table over the action's output: only the exact string
# true skips the steps; false, empty and anything unknown run them.
# Models the condition the way Actions evaluates it: string `==` and `!=` compare
# ignoring case, and a missing output is the empty string. The producer's range
# is "true" or "false" (Swatinem/rust-cache sets cache-hit from a boolean); the
# other values only pin that anything but an exact hit runs the recipe.
check_cache_hit_truth() { # <ci.yml>
  local dir f cond op lit value want got bad=0 lower
  dir=$(mktemp -d "$work/truth.XXXXXX")
  split_jobs "$1" "$dir"
  f="$dir/cache-save"
  cond=$(sed -n "s/^        if: steps\.workspace-cache\.outputs\.cache-hit \(!=\|==\) '\([a-z]*\)'\$/\1 \2/p" "$f" | sort -u)
  [[ "$(wc -l <<< "$cond" | tr -d ' ')" == 1 && -n "$cond" ]] || { echo "cache-save does not use one cache-hit comparison" >&2; return 1; }
  op=${cond%% *}
  lit=${cond#* }
  for value in true false '' unknown TRUE 1; do
    lower=${value,,}
    if [[ "$op" == '!=' ]]; then
      if [[ "$lower" != "$lit" ]]; then got=run; else got=skip; fi
    else
      if [[ "$lower" == "$lit" ]]; then got=run; else got=skip; fi
    fi
    want=run
    [[ "${value,,}" != true ]] || want=skip
    if [[ "$got" != "$want" ]]; then
      echo "cache-hit '$value': the recipe steps would $got, expected $want" >&2
      bad=1
    fi
  done
  return "$bad"
}

# --- release-expiry ---------------------------------------------------------
expiry_prepare='scripts/guard-cargo.sh prepare "$RUNNER_TEMP/release-expiry" -p evorch-core --release --features bootstrap-test-support --test core_expiry --test core_browser_expiry --locked'
expiry_run() { # <group>
  printf 'scripts/release-expiry.sh run "$RUNNER_TEMP/release-expiry" %s "$RUNNER_TEMP/release-expiry-evidence"' "$1"
}

# The first step of a job file that contains the needle (comments already dropped).
step_with() { # <job file> <needle>
  awk -v needle="$2" '
    function flush() { if (!found && index(step, needle)) { print step; found = 1 } }
    /^      - / { flush(); step = "" }
    { step = step "\n" $0 }
    END { flush(); exit !found }
  ' "$1"
}

check_release_expiry() { # <ci.yml>
  local dir f bad=0 line prev=0 group step label
  dir=$(mktemp -d "$work/expiry.XXXXXX")
  split_jobs "$1" "$dir"
  f="$dir/release-expiry"
  [[ -s "$f" ]] || { echo "no release-expiry job" >&2; return 1; }
  if ! grep -E '^    needs:' "$dir/ci" | grep -q 'release-expiry'; then
    echo "the ci job must need release-expiry" >&2
    bad=1
  fi
  # One prepare of both release test binaries, then the inventory check, the
  # helper builds, the product and the three groups, in that order; nothing
  # compiles after the install.
  if [[ "$(grep -cF -- "$expiry_prepare" "$f")" != 1 ]]; then
    echo "release-expiry must prepare both release test binaries exactly as: $expiry_prepare" >&2
    bad=1
  fi
  local -a order=(
    "$expiry_prepare"
    'scripts/release-expiry.sh check-inventory "$RUNNER_TEMP/release-expiry"'
    'cargo build -p browser-cef --features cef --bin evorch-cef-helper'
    'cargo build -p evorch-renderer'
    'run: scripts/wait-product-artifact.sh'
    'wait-product-artifact.sh check-source'
    'scripts/product-artifact.sh install'
    "$(expiry_run core)"
    "$(expiry_run chromium)"
    "$(expiry_run cef)"
  )
  for label in "${order[@]}"; do
    line=$(grep -nF -m1 -- "$label" "$f" | cut -d: -f1 || true)
    if [[ -z "$line" ]]; then
      echo "release-expiry lacks: $label" >&2
      bad=1
      continue
    fi
    if ((line <= prev)); then
      echo "release-expiry: out of order: $label" >&2
      bad=1
    fi
    prev=$line
  done
  for group in core chromium cef; do
    if [[ "$(grep -cF -- "$(expiry_run "$group")" "$f")" != 1 ]]; then
      echo "release-expiry must run group $group exactly once" >&2
      bad=1
    fi
  done
  line=$(line_of 'scripts/product-artifact.sh install' "$f")
  if [[ -n "$line" ]] && tail -n +"$((line + 1))" "$f" | grep -Eq '(^|[^-A-Za-z_])cargo |guard-cargo\.sh|nextest|scripts/release-expiry\.sh (prepare|check-inventory)'; then
    echo "release-expiry: a cargo invocation follows the product install" >&2
    bad=1
  fi
  # The environment: GITHUB_ENV is written once, by the product install. The CEF
  # paths reach only the CEF helper build and the CEF cells' step, the browser only
  # the Chromium cells' step.
  if [[ "$(grep -c 'GITHUB_ENV' "$f")" != 1 ]] || ! grep -q 'product-artifact.sh install .* >> "\$GITHUB_ENV"' "$f"; then
    echo "release-expiry may write GITHUB_ENV only through the product install" >&2
    bad=1
  fi
  step=$(step_with "$f" 'uses: ./.github/actions/setup-cef') || step=''
  if ! grep -q '^        id: cef$' <<< "$step" || ! grep -q '^          runtime-path: full$' <<< "$step" \
    || ! grep -q '^          export-env: "false"$' <<< "$step"; then
    echo "release-expiry must call setup-cef with id: cef, runtime-path: full and export-env: \"false\"" >&2
    bad=1
  fi
  if [[ -n "$(job_env "$f" LD_LIBRARY_PATH)$(job_env "$f" CEF_PATH)$(job_env "$f" CHROME)" ]]; then
    echo "release-expiry: the CEF paths and the browser do not belong on the job" >&2
    bad=1
  fi
  for label in 'Build the CEF helper and renderer' 'Real CEF navigation then ten-second expiry'; do
    step=$(step_with "$f" "name: $label") || step=''
    [[ -n "$step" ]] || { echo "release-expiry lacks the step: $label" >&2; bad=1; continue; }
    grep -qF 'CEF_PATH: ${{ steps.cef.outputs.cef-path }}' <<< "$step" \
      || { echo "release-expiry: '$label' lacks CEF_PATH from the setup-cef output" >&2; bad=1; }
  done
  step=$(step_with "$f" "$(expiry_run cef)") || step=''
  grep -qF 'LD_LIBRARY_PATH: ${{ steps.cef.outputs.loader-path }}' <<< "$step" \
    || { echo "release-expiry: the CEF cells' step lacks the CEF loader path" >&2; bad=1; }
  grep -q 'export EVORCH_RENDERER_EXE="\$PWD/target/ci-shared/debug/evorch-renderer"' <<< "$step" \
    || { echo "release-expiry: the CEF cells' step lacks EVORCH_RENDERER_EXE" >&2; bad=1; }
  step=$(step_with "$f" "$(expiry_run chromium)") || step=''
  grep -qF 'CHROME: ${{ steps.chrome.outputs.path }}' <<< "$step" \
    || { echo "release-expiry: the Chromium cells' step lacks CHROME" >&2; bad=1; }
  awk '
    function flush() {
      if (step ~ /(LD_LIBRARY_PATH|CEF_PATH|steps\.cef\.outputs)/ \
          && step !~ /name: Build the CEF helper and renderer/ \
          && step !~ /name: Real CEF navigation then ten-second expiry/ \
          && step !~ /actions\/setup-cef/) { print "a step other than the CEF ones names the CEF environment:" step; bad = 1 }
      if (step ~ /(CHROME:|steps\.chrome\.outputs)/ && step !~ /name: Real Chromium navigation then ten-second expiry/) {
        print "a step other than the Chromium cells names CHROME:" step; bad = 1
      }
    }
    /^      - / { flush(); step = "" }
    { step = step "\n" $0 }
    END { flush(); exit bad }
  ' "$f" >&2 || bad=1
  step=$(step_with "$f" 'name: release-expiry-evidence') || step=''
  if ! grep -q 'if: always()' <<< "$step" || ! grep -q 'if-no-files-found: error' <<< "$step" \
    || ! grep -qF 'path: ${{ runner.temp }}/release-expiry-evidence' <<< "$step"; then
    echo "release-expiry must always upload release-expiry-evidence and fail when it is empty" >&2
    bad=1
  fi
  # The cells moved: no other job runs or builds them, the SIGKILL cells stay.
  for label in tests browser-e2e cef-e2e; do
    if grep -Eq 'core_expiry|core_browser_expiry|--release' "$dir/$label"; then
      echo "$label still names the expiry cells or a release build" >&2
      bad=1
    fi
  done
  [[ "$(grep -c -- '--test core_browser_sigkill' "$dir/browser-e2e")" == 1 ]] || { echo "browser-e2e lost the Chromium SIGKILL cell" >&2; bad=1; }
  [[ "$(grep -c -- '--test core_browser_sigkill' "$dir/cef-e2e")" == 1 ]] || { echo "cef-e2e lost the CEF SIGKILL cell" >&2; bad=1; }
  grep -q 'name: core-sigkill-evidence-' "$dir/tests" || { echo "tests lost the SIGKILL evidence upload" >&2; bad=1; }
  grep -q 'Prepare real caller SIGKILL matrix dependencies' "$dir/tests" || { echo "tests lost the SIGKILL matrix preparation" >&2; bad=1; }
  for label in core_expiry core_browser_expiry; do
    grep -q "^filter = 'binary(=$label)'\$" .config/nextest.toml || { echo ".config/nextest.toml lost the override of $label" >&2; bad=1; }
  done
  return "$bad"
}

# The script keeps every flag of the cells and the one definition of the groups.
check_release_expiry_script() { # <release-expiry.sh>
  local s=$1 bad=0 want
  local -a wants=(
    '-E "$filter" --run-ignored only --test-threads 1 --success-output immediate --no-tests fail'
    "core) echo 'binary(=core_expiry)' ;;"
    "chromium) echo 'binary(=core_browser_expiry) & (test(=expiry_chromium_t) | test(=expiry_chromium_stopped_t))' ;;"
    "cef) echo 'binary(=core_browser_expiry) & (test(=expiry_cef_t) | test(=expiry_cef_stopped_t))' ;;"
    '--cargo-metadata "$dir/cargo.json" --binaries-metadata "$dir/default-binaries.json"'
    '--run-ignored only "${extra[@]}" --message-format json'
    '*-$cell-*-death.json'
    'evorch-core::core_expiry expiry_capture_first \'
    'evorch-core::core_expiry expiry_signal_first \'
    'evorch-core::core_browser_expiry expiry_chromium_t \'
    'evorch-core::core_browser_expiry expiry_chromium_stopped_t \'
    'evorch-core::core_browser_expiry expiry_cef_t \'
    'evorch-core::core_browser_expiry expiry_cef_stopped_t \'
    '[[ "$all" != "$(expected_cells)" ]]'
  )
  for want in "${wants[@]}"; do
    grep -qF -- "$want" "$s" || { echo "release-expiry.sh lacks: $want" >&2; bad=1; }
  done
  if grep -Eq -- '--release|cargo (build|test|run)' "$s"; then
    echo "release-expiry.sh must not compile or select a profile" >&2
    bad=1
  fi
  return "$bad"
}

# setup-cef puts CEF_PATH and LD_LIBRARY_PATH on GITHUB_ENV (the whole job) only
# for export-env true, which stays the default; the outputs carry them either way.
# Only release-expiry turns the export off.
check_setup_cef_action() { # <action.yml> <ci.yml>
  local a=$1 workflow=$2 bad=0 n_case n_true n_env n_false
  awk '/^  export-env:/ { on = 1; next } on && /^    default: / { print $2; exit } on && /^[a-z]/ { exit }' "$a" | grep -qx '"true"' \
    || { echo "export-env must default to \"true\"" >&2; bad=1; }
  { grep -q '^  cef-path:$' "$a" && grep -q '^  loader-path:$' "$a"; } || { echo "setup-cef must output cef-path and loader-path" >&2; bad=1; }
  [[ "$(grep -c '>> "\$GITHUB_ENV"' "$a")" == 1 ]] || { echo "setup-cef must write GITHUB_ENV exactly once" >&2; bad=1; }
  n_case=$(line_of 'case "$EXPORT_ENV" in' "$a")
  n_true=$(line_of '^          true)$' "$a")
  n_env=$(line_of '>> "\$GITHUB_ENV"' "$a")
  n_false=$(line_of '^          false) ;;$' "$a")
  if ! [[ -n "$n_case" && -n "$n_true" && -n "$n_env" && -n "$n_false" ]] \
    || ! ((n_case < n_true && n_true < n_env && n_env < n_false)); then
    echo "the GITHUB_ENV write must sit in the export-env true arm only" >&2
    bad=1
  fi
  grep -qF 'EXPORT_ENV: ${{ inputs.export-env }}' "$a" || { echo "the export-env input must reach the script" >&2; bad=1; }
  [[ "$(grep -c 'export-env:' "$workflow")" == 1 ]] || { echo "only release-expiry may turn the environment export off" >&2; bad=1; }
  return "$bad"
}

# Every event runs the same suites, and the jobs and files of the former embedded GUI
# verification are gone, not paused.
check_every_event() { # <ci.yml>
  local ci=$1 dir bad=0 job gone
  dir=$(mktemp -d "$work/main.XXXXXX")
  split_jobs "$ci" "$dir"
  for job in offscreen-gate gui-evidence; do
    if [[ -e "$dir/$job" ]]; then
      echo "$job belonged to the embedded GUI and must be gone" >&2
      bad=1
    fi
  done
  if grep -qE '^    if:' "$dir/tests"; then
    echo "the tests job must run on every event (no job-level if)" >&2
    bad=1
  fi
  awk '
    function flush() {
      if (step ~ /name: Remaining tests/) {
        rfound = 1
        if (step !~ / remaining "\$EVORCH_TEST_INVENTORY_DIR"(\n|$)/) { print "Remaining tests must run the remaining suite"; bad = 1 }
        if (step ~ /\n *if:/) { print "Remaining tests must run on every event"; bad = 1 }
      }
      if (step ~ /run-test-group\.sh run .* (ci-remaining|main-only-gui) "/) { print "a step runs a removed suite"; bad = 1 }
      if (step ~ /event_name == .push./ && step ~ /run-test-group\.sh/) { print "a test step is left to a main push"; bad = 1 }
    }
    /^      - / { flush(); step = "" }
    { step = step "\n" $0 }
    END { flush(); if (!rfound) { print "the tests job lacks the Remaining tests step"; bad = 1 } exit bad }
  ' "$dir/tests" >&2 || bad=1
  for gone in main-only-gui ci-remaining gui-evidence-matrix check-gui-native check-gui-wayland-idle headless_capture native_qa_window gui-pr-preview html_preview; do
    if grep -q -- "$gone" "$ci"; then
      echo "ci must not name the removed $gone any more" >&2
      bad=1
    fi
  done
  if grep -q 'continue-on-error' "$ci"; then
    echo "no step may continue on error" >&2
    bad=1
  fi
  grep -q '^    if: always()$' "$dir/ci" || { echo "ci must keep if: always()" >&2; bad=1; }
  for gone in .github/workflows/gui-pr-evidence.yml scripts/ci-main-only-gui.sh scripts/ci-main-only-gui-tests.json \
    scripts/gui-evidence-matrix.sh scripts/gui-plan-evidence.sh scripts/check-gui-native.sh scripts/check-gui-wayland-idle.sh \
    scripts/post-gui-pr-evidence.sh; do
    if [[ -e "$gone" ]]; then
      echo "$gone belonged to the embedded GUI verification and must be gone" >&2
      bad=1
    fi
  done
  return "$bad"
}

# --- sccache ----------------------------------------------------------------
sccache_action=.github/actions/sccache/action.yml
sccache_script=scripts/sccache-ci.sh
# The steps that may set the compiler wrapper: "<job>|<step name>". A later
# purpose adds its build steps here.
sccache_wrapper_steps='macos-core-product|Seal the darwin product
product-artifact|Build and seal the product artifact
release-expiry|Build the release expiry test binaries and check their cells (no product needed)
tests|Prepare real caller SIGKILL matrix dependencies
tests|Build and list the runtime test inventory'

strip_comments() { grep -v '^[[:space:]]*#' "$1" || true; }

# Index (1-based) of the first step of a job file that contains the needle.
step_index() { # <job file> <needle>
  awk -v needle="$2" '
    function flush() { n++; if (!found && index(step, needle)) { print n; found = 1 } }
    /^      - / { if (step != "") flush(); step = "" }
    { step = step "\n" $0 }
    END { if (step != "") flush(); exit !found }
  ' "$1"
}

job_permissions() { # <job file>: the job's permissions as sorted "scope:level" words
  awk '/^    permissions:/ { on = 1; next } on && /^      [a-z-]+: / { print $1 $2; next } on { exit }' "$1" | sort | tr '\n' ' '
}

check_sccache_action() { # <action.yml> <sccache-ci.sh>
  local a=$1 script=$2 bad=0 body uses prev=0 line label
  body=$(strip_comments "$a")
  if grep -Eq 'GITHUB_ENV|cache/save|RUSTC_WRAPPER' <<< "$body"; then
    echo "the sccache composite must not write GITHUB_ENV, save a cache or name a compiler wrapper" >&2
    bad=1
  fi
  while read -r uses; do
    [[ "$uses" == ./* || "$uses" =~ ^[^[:space:]]+@[0-9a-f]{40}$ ]] || { echo "the sccache composite calls an action that is not pinned by SHA: $uses" >&2; bad=1; }
  done < <(grep -oE 'uses: [^ ]+' <<< "$body" | cut -d' ' -f2)
  grep -qF 'tool: sccache@${{ steps.plan.outputs.version }}' <<< "$body" || { echo "the composite must install the version that the key names" >&2; bad=1; }
  grep -qx '        fallback: none' <<< "$body" || { echo "the sccache install must not fall back to building from source" >&2; bad=1; }
  grep -qx 'version=0.18.0' "$script" || { echo "$script must pin sccache 0.18.0" >&2; bad=1; }
  grep -qF '        path: ${{ steps.plan.outputs.dir }}' <<< "$body" || { echo "the restore path must be the plan's directory" >&2; bad=1; }
  grep -qF '        key: ${{ steps.plan.outputs.key }}' <<< "$body" || { echo "the restore key must be the plan's key" >&2; bad=1; }
  if [[ "$(grep -c 'restore-keys:' <<< "$body")" != 1 ]] || ! grep -qxF '        restore-keys: ${{ steps.plan.outputs.prefix }}' <<< "$body"; then
    echo "restore-keys must be the one line of the plan's prefix" >&2
    bad=1
  fi
  if ! grep -qF '        SCCACHE_DIR: ${{ steps.plan.outputs.dir }}' <<< "$body" || ! grep -qF '        SCCACHE_CACHE_SIZE: ${{ steps.plan.outputs.size }}' <<< "$body"; then
    echo "the server must be started with the plan's directory and limit" >&2
    bad=1
  fi
  for label in 'scripts/sccache-ci.sh plan' 'taiki-e/install-action@' 'actions/cache/restore@' 'scripts/sccache-ci.sh start'; do
    line=$(grep -nF -m1 -- "$label" <<< "$body" | cut -d: -f1 || true)
    if [[ -z "$line" ]] || ((line <= prev)); then
      echo "the sccache composite lacks or misorders: $label" >&2
      bad=1
    fi
    prev=${line:-$prev}
  done
  return "$bad"
}

# The decision condition of a writer that runs for any job of its group: a main push, first attempt.
push_first="github.event_name == 'push' && github.ref == 'refs/heads/main' && github.run_attempt == 1"

check_sccache_writer() { # <job file> <purpose> <build step needle> <build command needle> <GITHUB_ENV writes> <composite if or -> <statistics if> <decision condition> <labels in order after the statistics step...>
  local f=$1 purpose=$2 build_name=$3 build_cmd=$4 env_writes=$5 composite_if=$6 stats_if=$7 gate_if=$8 bad=0 step build fin line prev=0 label name=${1##*/}
  shift 8
  [[ -s "$f" ]] || { echo "no $name job" >&2; return 1; }
  [[ "$(job_permissions "$f")" == 'actions:read contents:read ' ]] || { echo "$name permissions must be exactly contents: read and actions: read" >&2; bad=1; }
  if [[ "$(grep -c 'GITHUB_ENV' "$f")" != "$env_writes" ]]; then echo "$name must write GITHUB_ENV in $env_writes place(s) only" >&2; bad=1; fi
  local -a order=(
    'uses: Swatinem/rust-cache@'
    'uses: ./.github/actions/sccache'
    "$build_name"
    "scripts/sccache-ci.sh finish $purpose"
    "$@"
    "scripts/sccache-ci.sh gate $purpose"
    'uses: actions/cache/save@'
  )
  for label in "${order[@]}"; do
    line=$(grep -nF -m1 -- "$label" "$f" | cut -d: -f1 || true)
    if [[ -z "$line" ]]; then echo "$name lacks: $label" >&2; bad=1; continue; fi
    if ((line <= prev)); then echo "$name: out of order: $label" >&2; bad=1; fi
    prev=$line
  done
  step=$(step_with "$f" "$build_name") || step=''
  for label in '          RUSTC_WRAPPER: sccache' '          SCCACHE_DIR: ${{ steps.sccache.outputs.dir }}' \
    '          SCCACHE_CACHE_SIZE: ${{ steps.sccache.outputs.size }}' "$build_cmd"; do
    grep -qF -- "$label" <<< "$step" || { echo "the $name build step lacks: $label" >&2; bad=1; }
  done
  step=$(step_with "$f" 'uses: ./.github/actions/sccache') || step=''
  grep -qE '^      - id: sccache$' <<< "$step" || { echo "the sccache composite step needs id: sccache" >&2; bad=1; }
  grep -qF "          purpose: $purpose" <<< "$step" || { echo "$name must use the $purpose purpose" >&2; bad=1; }
  if [[ "$composite_if" == - ]]; then
    if grep -qE '^        if:' <<< "$step"; then echo "the $name sccache composite step must always run" >&2; bad=1; fi
  else
    grep -qxF "        if: $composite_if" <<< "$step" || { echo "the $name sccache composite step must run exactly when: $composite_if" >&2; bad=1; }
  fi
  build=$(step_index "$f" "$build_name") || build=0
  fin=$(step_index "$f" "scripts/sccache-ci.sh finish $purpose") || fin=0
  if ((fin != build + 1)); then echo "the $name statistics step must directly follow the build step" >&2; bad=1; fi
  step=$(step_with "$f" "scripts/sccache-ci.sh finish $purpose") || step=''
  for label in "        if: $stats_if" '          SCCACHE_DIR: ${{ steps.sccache.outputs.dir }}' '          SCCACHE_CACHE_SIZE: ${{ steps.sccache.outputs.size }}'; do
    grep -qxF -- "$label" <<< "$step" || { echo "the $name statistics step lacks: $label" >&2; bad=1; }
  done
  step=$(step_with "$f" "scripts/sccache-ci.sh gate $purpose") || step=''
  grep -qxF "        if: \${{ $gate_if }}" <<< "$step" \
    || { echo "the $name sccache decision step must run exactly when: $gate_if" >&2; bad=1; }
  for label in '        id: sccache-gate' '          GH_TOKEN: ${{ github.token }}' '>> "$GITHUB_OUTPUT"'; do
    grep -qF -- "$label" <<< "$step" || { echo "the $name sccache decision step lacks: $label" >&2; bad=1; }
  done
  step=$(step_with "$f" 'uses: actions/cache/save@') || step=''
  grep -qxF "        if: \${{ steps.sccache-gate.outputs.save == 'true' }}" <<< "$step" \
    || { echo "the $name sccache save step must run exactly when the decision says so" >&2; bad=1; }
  for label in '          path: ${{ steps.sccache.outputs.dir }}' '          key: ${{ steps.sccache.outputs.key }}'; do
    grep -qF -- "$label" <<< "$step" || { echo "the $name sccache save step lacks: $label" >&2; bad=1; }
  done
  if grep -qE 'always\(\)|failure\(\)|cancelled\(\)' <<< "$step"; then echo "the $name sccache save must run only after success" >&2; bad=1; fi
  if [[ "$(grep -c 'actions/cache/save@' "$f")" != 1 ]]; then echo "$name must have exactly one cache save" >&2; bad=1; fi
  return "$bad"
}

# The tests job (purpose runtime-debug), beyond what every writer has: the wrapper
# only in the CLI build and the runtime group's inventory build, the inventory
# split into two steps with one command, and no other step touching sccache.
check_sccache_tests() { # <tests job file>
  local f=$1 bad=0 step label mentions expected n_composite n_cli n_check n_other n_runtime lines
  [[ -s "$f" ]] || { echo "no tests job" >&2; return 1; }
  step=$(step_with "$f" 'name: Prepare real caller SIGKILL matrix dependencies') || step=''
  for label in "        if: matrix.group == 'runtime'" '          RUSTC_WRAPPER: sccache' '          SCCACHE_DIR: ${{ steps.sccache.outputs.dir }}' \
    '          SCCACHE_CACHE_SIZE: ${{ steps.sccache.outputs.size }}'; do
    grep -qxF -- "$label" <<< "$step" || { echo "the CLI build step lacks: $label" >&2; bad=1; }
  done
  grep -qF 'cargo build --locked -p evorch --bin evorch -p evorch-js-worker --bin evorch-js-worker' <<< "$step" || { echo "the CLI build step lacks its cargo build (the CLI and the JS worker)" >&2; bad=1; }
  grep -qF 'EVORCH_B3_JS_WORKER_EXE=$PWD/target/ci-shared/debug/evorch-js-worker' <<< "$step" || { echo "the CLI build step lacks the worker executable the B3 matrix runs" >&2; bad=1; }
  step=$(step_with "$f" 'scripts/sccache-ci.sh checkpoint runtime-debug') || step=''
  for label in "        if: matrix.group == 'runtime'" '          SCCACHE_DIR: ${{ steps.sccache.outputs.dir }}' '          SCCACHE_CACHE_SIZE: ${{ steps.sccache.outputs.size }}'; do
    grep -qxF -- "$label" <<< "$step" || { echo "the sccache checkpoint step lacks: $label" >&2; bad=1; }
  done
  if grep -q 'RUSTC_WRAPPER' <<< "$step"; then echo "the sccache checkpoint step must not set the wrapper" >&2; bad=1; fi
  # The inventory: the same script and arguments for both, exclusive conditions, the wrapper only in the runtime one.
  step=$(step_with "$f" 'name: Build and list the test inventory') || step=''
  grep -qxF "        if: matrix.group != 'runtime'" <<< "$step" || { echo "the inventory step of the other groups must run exactly when the group is not runtime" >&2; bad=1; }
  if grep -qE 'RUSTC_WRAPPER|SCCACHE_|sccache' <<< "$step"; then echo "the inventory step of the other groups must not use sccache" >&2; bad=1; fi
  step=$(step_with "$f" 'name: Build and list the runtime test inventory') || step=''
  grep -qxF "        if: matrix.group == 'runtime'" <<< "$step" || { echo "the runtime inventory step must run exactly when the group is runtime" >&2; bad=1; }
  if [[ "$(grep -c 'scripts/run-test-group.sh inventory' "$f")" != 2 ]]; then
    echo "the inventory is built by exactly two steps (runtime and the other groups)" >&2
    bad=1
  fi
  lines=$(grep -h 'scripts/run-test-group.sh inventory' "$f" | sed 's/^ *\(run: \)\{0,1\}//' | sort -u | wc -l | tr -d ' ')
  [[ "$lines" == 1 ]] || { echo "both inventory steps must run the same script with the same arguments" >&2; bad=1; }
  # Order: rust-cache restore, composite, CLI build, checkpoint, the two inventory steps.
  n_composite=$(step_index "$f" 'uses: ./.github/actions/sccache') || n_composite=0
  n_cli=$(step_index "$f" 'name: Prepare real caller SIGKILL matrix dependencies') || n_cli=0
  n_check=$(step_index "$f" 'scripts/sccache-ci.sh checkpoint runtime-debug') || n_check=0
  n_other=$(step_index "$f" 'name: Build and list the test inventory') || n_other=0
  n_runtime=$(step_index "$f" 'name: Build and list the runtime test inventory') || n_runtime=0
  if ! ((n_composite > 0 && n_composite < n_cli && n_cli < n_check && n_check < n_other && n_other < n_runtime)); then
    echo "tests: the sccache composite, the CLI build, the checkpoint and the inventory steps are out of order" >&2
    bad=1
  fi
  # Only the intended steps touch sccache at all.
  mentions=$(awk '
    function flush() {
      if (tolower(step) ~ /sccache|rustc_wrapper/) {
        id = ""
        if (match(step, /name: [^\n]*/)) id = substr(step, RSTART + 6, RLENGTH - 6)
        else if (match(step, /uses: [^\n]*/)) id = substr(step, RSTART, RLENGTH)
        print id
      }
    }
    /^      - / { flush(); step = "" }
    { step = step "\n" $0 }
    END { flush() }
  ' "$f" | sort)
  expected=$(printf '%s\n' 'uses: ./.github/actions/sccache' 'Prepare real caller SIGKILL matrix dependencies' \
    'Record the sccache totals after the CLI build' 'Build and list the runtime test inventory' \
    'Record the sccache statistics and stop the server' 'Decide whether to save the sccache archive' 'Save the sccache archive' | sort)
  if [[ "$mentions" != "$expected" ]]; then
    echo "tests: the steps that mention sccache are [$(tr '\n' ',' <<< "$mentions")], expected [$(tr '\n' ',' <<< "$expected")]" >&2
    bad=1
  fi
  return "$bad"
}

check_sccache_workflow() { # <ci.yml>
  local ci=$1 dir f job bad=0 found expected step build fin line prev=0 label
  dir=$(mktemp -d "$work/sccache-wf.XXXXXX")
  split_jobs "$ci" "$dir"
  # No job-level setting, no CARGO_BUILD_RUSTC_WRAPPER, nothing through GITHUB_ENV.
  for f in "$dir"/*; do
    if grep -Eq '^      (RUSTC_WRAPPER|CARGO_BUILD_RUSTC_WRAPPER|SCCACHE_[A-Z_]+):' "$f"; then
      echo "${f##*/}: the wrapper or an sccache setting is on the job" >&2
      bad=1
    fi
  done
  if grep -q 'CARGO_BUILD_RUSTC_WRAPPER' "$ci" .github/actions/*/action.yml .github/workflows/*.yml scripts/*.sh; then
    echo "CARGO_BUILD_RUSTC_WRAPPER must not be used" >&2
    bad=1
  fi
  if grep -Eq '(RUSTC_WRAPPER|SCCACHE_[A-Z_]+).*GITHUB_ENV|GITHUB_ENV.*(RUSTC_WRAPPER|SCCACHE_)' "$ci"; then
    echo "the wrapper must not reach GITHUB_ENV" >&2
    bad=1
  fi
  # RUSTC_WRAPPER only in the env of the intended steps.
  found=$(for f in "$dir"/*; do
    awk -v job="${f##*/}" '
      function flush() { if (step ~ /RUSTC_WRAPPER/) { name = ""; if (match(step, /name: [^\n]*/)) name = substr(step, RSTART + 6, RLENGTH - 6); print job "|" name } }
      /^      - / { flush(); step = "" }
      { step = step "\n" $0 }
      END { flush() }
    ' "$f"
  done | sort)
  expected=$(sort <<< "$sccache_wrapper_steps")
  if [[ "$found" != "$expected" ]]; then
    echo "RUSTC_WRAPPER is set in: [$found], expected exactly [$expected]" >&2
    bad=1
  fi
  if [[ "$(grep -h 'RUSTC_WRAPPER' "$dir"/* | sort -u)" != '          RUSTC_WRAPPER: sccache' ]]; then
    echo "every RUSTC_WRAPPER must be a step env entry with the value sccache" >&2
    bad=1
  fi
  # Only the intended jobs mention sccache at all (the other jobs and groups stay as they were).
  if [[ "$(grep -lE 'actions/sccache|scripts/sccache-(ci|generations)\.sh|SCCACHE_|RUSTC_WRAPPER' "$dir"/* | sed 's|.*/||' | sort | tr '\n' ' ')" != 'macos-core-product product-artifact release-expiry sccache-prune tests ' ]]; then
    echo "sccache appears in jobs other than macos-core-product, product-artifact, release-expiry, sccache-prune and tests" >&2
    bad=1
  fi
  if grep -q 'sccache' .github/workflows/core-gui-visual.yml; then
    echo "core-gui-visual.yml must not use sccache" >&2
    bad=1
  fi
  # The writers: the order of their steps, the env of the build, the statistics
  # step right after it, the decision and the save.
  check_sccache_writer "$dir/product-artifact" product-release 'name: Build and seal the product artifact' 'scripts/product-artifact.sh build' 0 - 'always()' "$push_first" \
    'scripts/tests/test_guard_artifact.sh' 'uses: actions/upload-artifact@' || bad=1
  check_sccache_writer "$dir/release-expiry" expiry 'name: Build the release expiry test binaries and check their cells (no product needed)' \
    'scripts/guard-cargo.sh prepare' 1 - 'always()' "$push_first" \
    'name: Build the CEF helper and renderer' 'scripts/product-artifact.sh install' 'scripts/release-expiry.sh run' 'name: release-expiry-evidence' || bad=1
  # The runtime group: any shard restores, only shard 1 of a main push's first attempt saves.
  check_sccache_writer "$dir/tests" runtime-debug 'name: Build and list the runtime test inventory' 'scripts/run-test-group.sh inventory' 5 \
    "matrix.group == 'runtime'" "always() && matrix.group == 'runtime'" "$push_first && matrix.group == 'runtime' && matrix.shard == 1" \
    'scripts/wait-product-artifact.sh' 'name: Remaining tests' 'name: test-inventory-${{ matrix.group }}' || bad=1
  check_sccache_tests "$dir/tests" || bad=1
  # The darwin product: the core build only (the CLI and the test binaries do not use sccache),
  # saved after the product's tests.
  check_sccache_writer "$dir/macos-core-product" darwin-release 'name: Seal the darwin product' 'scripts/product-artifact.sh build' 2 - 'always()' "$push_first" \
    'name: Build the evorch CLI' 'name: Cold cache scenarios on macOS' || bad=1
  # The one cache save of each writer; nothing else saves a cache.
  if [[ "$(grep -c 'actions/cache/save@' "$ci")" != 4 ]]; then
    echo "the cache saves of the workflow are the four sccache saves of product-artifact, release-expiry, the tests job and macos-core-product" >&2
    bad=1
  fi
  # The debug CEF helper and renderer never see the wrapper or the server settings.
  step=$(step_with "$dir/release-expiry" 'name: Build the CEF helper and renderer') || step=''
  if [[ -z "$step" ]] || grep -qE 'RUSTC_WRAPPER|SCCACHE_' <<< "$step"; then
    echo "the release-expiry debug helper and renderer build must not use sccache" >&2
    bad=1
  fi
  # The retirement job: the only one that may delete caches.
  f="$dir/sccache-prune"
  [[ -s "$f" ]] || { echo "no sccache-prune job" >&2; return 1; }
  [[ "$(job_permissions "$f")" == 'actions:write contents:read ' ]] || { echo "sccache-prune permissions must be exactly contents: read and actions: write" >&2; bad=1; }
  for job in "$dir"/*; do
    [[ "${job##*/}" == sccache-prune ]] && continue
    if grep -q 'actions: write' "$job"; then echo "${job##*/}: only sccache-prune may have actions: write" >&2; bad=1; fi
  done
  if sed -n '1,/^jobs:/p' "$ci" | grep -q '^permissions:'; then
    echo "the workflow must have no top-level permissions" >&2
    bad=1
  fi
  if grep -q 'pull_request_target' "$ci"; then echo "the workflow must not run on pull_request_target" >&2; bad=1; fi
  [[ "$(grep -E '^    if:' "$f")" == "    if: \${{ !cancelled() && github.event_name == 'push' && github.ref == 'refs/heads/main' }}" ]] \
    || { echo "sccache-prune must run exactly for a main push that was not cancelled" >&2; bad=1; }
  [[ "$(job_needs "$f")" == 'macos-core-product product-artifact release-expiry tests ' ]] || { echo "sccache-prune must need the writer jobs (macos-core-product, product-artifact, release-expiry, tests)" >&2; bad=1; }
  if grep -E '^    needs:' "$dir/ci" | grep -q 'sccache-prune'; then echo "the ci gate must not need sccache-prune" >&2; bad=1; fi
  [[ "$(grep -c '^      - ' "$f")" == 2 ]] || { echo "sccache-prune must be a checkout and the prune step only" >&2; bad=1; }
  if grep -qE '^ *ref:' "$f"; then echo "sccache-prune must check out the main commit it runs for, not another ref" >&2; bad=1; fi
  grep -qF '        run: scripts/sccache-generations.sh prune' "$f" || { echo "sccache-prune must run scripts/sccache-generations.sh prune" >&2; bad=1; }
  grep -qF '          GH_TOKEN: ${{ github.token }}' "$f" || { echo "sccache-prune needs the workflow token" >&2; bad=1; }
  return "$bad"
}

# The purposes CI uses are the purposes the scripts know: the key and limit table
# of sccache-ci.sh and the generations the retirement looks at.
check_sccache_purposes() { # <ci.yml> <sccache-ci.sh> <sccache-generations.sh>
  local used table installed
  used=$(sed -n 's/^          purpose: //p' "$1" | sort -u | tr '\n' ' ')
  table=$(sed -n '/^limit_mib()/,/^}/s/^    \([a-z-]*\)) echo [0-9]* ;;$/\1/p' "$2" | sort -u | tr '\n' ' ')
  installed=$(sed -n 's/^installed_purposes=(\(.*\))$/\1/p' "$3" | tr ' ' '\n' | sort -u | tr '\n' ' ')
  if [[ "$used" != "$table" || "$used" != "$installed" ]]; then
    echo "purposes differ: ci.yml [$used], sccache-ci.sh [$table], sccache-generations.sh [$installed]" >&2
    return 1
  fi
}

check_one_sccache_composite() {
  [[ "$(find .github/actions -mindepth 1 -maxdepth 1 -name '*sccache*' | wc -l | tr -d ' ')" == 1 ]]
}

check_rustflags_agree() { # <workflow>...
  local file values bad=0
  for file in "$@"; do
    # One grep on the file: piped into `grep -q`, pipefail would turn the early
    # exit into a miss. Comment lines do not count.
    if grep -Eq '^[[:space:]]*(RUSTFLAGS=|[^#[:space:]].*RUSTFLAGS=)' "$file"; then
      echo "$file: RUSTFLAGS is assigned in a command; set the common value in env" >&2
      bad=1
    fi
  done
  values=$(sed -n 's/^ *RUSTFLAGS: *//p' "$@" | sort -u)
  if [[ -z "$values" || "$(wc -l <<< "$values")" -ne 1 ]]; then
    echo "the workflows do not use one RUSTFLAGS value:" >&2
    sed 's/^/  /' <<< "$values" >&2
    bad=1
  fi
  return "$bad"
}

# The shell lines of the dev shell's mold addition, with Nix's ''${ unescaped.
mold_snippet() { # <flake.nix>
  sed -n '/# evorch:mold-rustflags:begin/,/# evorch:mold-rustflags:end/p' "$1" | sed "s/''\\\${/\\\${/g"
}

check_mold_rustflags() { # <flake.nix> <ci.yml>
  local flake=$1 ci=$2 snippet ci_flags dev=' -C link-args=-fuse-ld=mold' case_ input want got bad=0
  local assignment='(^|[^_A-Z])RUSTFLAGS='
  snippet=$(mold_snippet "$flake")
  [[ -n "$snippet" ]] || { echo "no mold snippet between the markers in $flake" >&2; return 1; }
  grep -q 'optionalString pkgs.stdenv.hostPlatform.isLinux' <<< "$(grep -B1 'evorch:mold-rustflags:begin' "$flake")" \
    || { echo "the mold snippet must stay Linux only" >&2; bad=1; }
  [[ "$(grep -cE "$assignment" "$flake")" == "$(grep -cE "$assignment" <<< "$snippet")" ]] \
    || { echo "$flake assigns RUSTFLAGS outside the mold snippet" >&2; bad=1; }
  ci_flags=$(sed -n 's/^ *RUSTFLAGS: *"\(.*\)"$/\1/p' "$ci" | sed -n 1p)
  [[ -n "$ci_flags" ]] || { echo "no RUSTFLAGS in $ci" >&2; return 1; }
  # "<value on entry>|<value in the dev shell>"
  for case_ in \
    "$ci_flags|$ci_flags" \
    "|${dev# }" \
    "-Zsanitizer=address|-Zsanitizer=address$dev" \
    "-C link-arg=-fuse-ld=lld|-C link-arg=-fuse-ld=lld" \
    "-C linker=clang -C link-arg=--ld-path=/opt/ld|-C linker=clang -C link-arg=--ld-path=/opt/ld"; do
    input=${case_%%|*}
    want=${case_#*|}
    # A shell entered from inside the dev shell runs the lines again.
    got=$(env -i RUSTFLAGS="$input" "$BASH" -euc "$snippet"$'\n'"$snippet"$'\n''printf %s "${RUSTFLAGS-}"')
    if [[ "$got" != "$want" ]]; then
      echo "dev shell RUSTFLAGS for '$input': '$got', expected '$want'" >&2
      bad=1
    fi
  done
  return "$bad"
}

ci=.github/workflows/ci.yml
visual=.github/workflows/core-gui-visual.yml
groups=scripts/ci-test-groups.json
fails=0
ok() { # <description> <command...>
  local what=$1
  shift
  if ! "$@" > "$work/out" 2>&1; then
    echo "FAIL: $what" >&2
    sed 's/^/  | /' "$work/out" >&2
    fails=$((fails + 1))
  fi
}
rejects() { # <description> <command...>
  local what=$1
  shift
  if "$@" > "$work/out" 2>&1; then
    echo "FAIL: $what was accepted" >&2
    fails=$((fails + 1))
  fi
}

ok "the tests matrix repeats ci-test-groups.json" check_matrix "$ci" "$groups"
ok "every product artifact consumer waits for the producer or needs it" check_consumers "$ci"
ok "the producer's product-core upload overwrites an older artifact" check_producer_overwrite "$ci"
ok "the shared dependency cache has one writer and matching readers" check_cache_wiring "$ci"
ok "browser-e2e and cef-e2e build into the shared target" check_e2e_target "$ci"
ok "cache-save builds what browser-e2e and cef-e2e build" check_recipe_covers_readers "$ci"
ok "cef-e2e is one job with the six invocations" check_cef_single "$ci"
ok "docs-schema, browser-e2e and the other jobs have the intended needs" check_scheduling "$ci"
ok "the macOS jobs start on a pull request only after the cheap Linux gates" check_macos_gates "$ci"
ok "the release expiry cells run in one job, the ci gate needs it, CEF stays off the other cells" check_release_expiry "$ci"
ok "release-expiry.sh keeps the expiry selection and evidence" check_release_expiry_script scripts/release-expiry.sh
ok "setup-cef exports its environment only when asked to" check_setup_cef_action .github/actions/setup-cef/action.yml "$ci"
ok "cache-save skips its recipe steps only on an exact hit" check_cache_hit "$ci"
ok "the cache-hit condition runs the recipe unless the output is exactly true" check_cache_hit_truth "$ci"
ok "every event runs the same suites and the embedded GUI verification is gone" check_every_event "$ci"
ok "there is one sccache composite" check_one_sccache_composite
ok "the sccache composite restores and starts, pinned, without saving or writing GITHUB_ENV" check_sccache_action "$sccache_action" "$sccache_script"
ok "sccache: wrapper, order, statistics, save decision and retirement are wired as intended" check_sccache_workflow "$ci"
ok "ci.yml and the scripts agree on the sccache purposes" check_sccache_purposes "$ci" "$sccache_script" scripts/sccache-generations.sh
ok "the workflows use one RUSTFLAGS value" check_rustflags_agree .github/workflows/*.yml
ok "the dev shell keeps CI's RUSTFLAGS and adds mold only once" check_mold_rustflags flake.nix "$ci"

# The same checks reject drift.
mutate() { # <name> <sed-script> <file>
  sed "$2" "$3" > "$work/$1"
}
mutate ci-fewer-shards.yml '/group: runtime, shard: 5, shards: 5/d' "$ci"
rejects "a missing shard cell" check_matrix "$work/ci-fewer-shards.yml" "$groups"
mutate ci-shard-count.yml 's/group: support, shard: 1, shards: 1/group: support, shard: 1, shards: 2/' "$ci"
rejects "a cell with another shard count" check_matrix "$work/ci-shard-count.yml" "$groups"
mutate ci-dup-shard.yml 's/group: runtime, shard: 4, shards: 5/group: runtime, shard: 2, shards: 5/' "$ci"
rejects "a duplicated shard" check_matrix "$work/ci-dup-shard.yml" "$groups"
mutate ci-cef.yml 's/group: gui, shard: 1, shards: 1, cef: true/group: gui, shard: 1, shards: 1, cef: false/' "$ci"
rejects "a gui cell without CEF" check_matrix "$work/ci-cef.yml" "$groups"
jq '.groups.runtime.shards = 8' "$groups" > "$work/groups-more.json"
rejects "a JSON shard count the matrix does not repeat" check_matrix "$ci" "$work/groups-more.json"
jq '.groups.extra = .groups.support' "$groups" > "$work/groups-extra.json"
rejects "a JSON group the matrix lacks" check_matrix "$ci" "$work/groups-extra.json"

# tests is a consumer that waits for the producer without needing it.
consumer=tests
ok "the workflow has a consumer to mutate" grep -q '^  tests:' "$ci"
awk -v job="$consumer" '
  $0 ~ "^  " job ":[[:space:]]*$" { on = 1 } on && /^    needs: / && !done { print "    needs: product-artifact"; done = 1; next } { print }
' "$ci" > "$work/ci-needs.yml"
rejects "a consumer that both needs the producer and waits for it" check_consumers "$work/ci-needs.yml"
awk -v job="$consumer" '
  $0 ~ "^  " job ":[[:space:]]*$" { on = 1 } on && /^      actions: read$/ && !done { done = 1; next } { print }
' "$ci" > "$work/ci-perm.yml"
rejects "a consumer without actions: read" check_consumers "$work/ci-perm.yml"
awk -v job="$consumer" '
  $0 ~ "^  " job ":[[:space:]]*$" { on = 1 } on && /^      contents: read$/ && !done { print; print "      packages: write"; done = 1; next } { print }
' "$ci" > "$work/ci-wide.yml"
rejects "a consumer with an extra permission" check_consumers "$work/ci-wide.yml"
awk -v job="$consumer" '
  $0 ~ "^  " job ":[[:space:]]*$" { on = 1 } on && /scripts\/wait-product-artifact.sh$/ && !done { done = 1; print "        run: true"; next } { print }
' "$ci" > "$work/ci-nowait.yml"
rejects "a consumer that does not wait" check_consumers "$work/ci-nowait.yml"
awk -v job="$consumer" '
  $0 ~ "^  " job ":[[:space:]]*$" { on = 1 } on && /check-source/ && !done { done = 1; print "        run: true"; next } { print }
' "$ci" > "$work/ci-nosource.yml"
rejects "a consumer that skips the source check" check_consumers "$work/ci-nosource.yml"

mutate ci-no-overwrite.yml '/^          overwrite: true$/d' "$ci"
rejects "a product-core upload without overwrite" check_producer_overwrite "$work/ci-no-overwrite.yml"

mutate ci-reader-key.yml '0,/shared-key: ${{ runner.os }}-ci-workspace-v2/s//shared-key: ${{ runner.os }}-ci-workspace/' "$ci"
rejects "a reader on another cache key" check_cache_wiring "$work/ci-reader-key.yml"
awk '/^  browser-e2e:/ { on = 1 } on && /save-if: false/ && !done { sub(/false/, "true"); done = 1 } { print }' "$ci" > "$work/ci-reader-saves.yml"
rejects "a reader that saves the shared cache" check_cache_wiring "$work/ci-reader-saves.yml"
awk '/^  browser-e2e:/ { on = 1 } on && /CARGO_PROFILE_TEST_DEBUG/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-reader-env.yml"
rejects "a reader without the writer's job-level env" check_cache_wiring "$work/ci-reader-env.yml"
awk '/^  cef-e2e:/ { on = 1 } on && /CARGO_TARGET_DIR: target\/ci-shared/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-cef-target.yml"
rejects "a cef-e2e cargo step outside the shared target" check_e2e_target "$work/ci-cef-target.yml"
mutate ci-recipe-gap.yml '/prepare "\$warm\/browser-4".* --test web_wasm_chromium/d' "$ci"
rejects "a browser selection cache-save does not build" check_recipe_covers_readers "$work/ci-recipe-gap.yml"
awk '/^  cache-save:/ { on = 1 } on && /cargo check --target aarch64-apple-darwin/ { next } { print }' "$ci" > "$work/ci-lint-gap.yml"
rejects "a lint check cache-save does not build" check_recipe_covers_readers "$work/ci-lint-gap.yml"
# docs-schema needs the producer and keeps the wait; no other consumer may need it.
mutate ci-docs-no-needs.yml 's/^    needs: product-artifact$/    needs: scope-gate/' "$ci"
rejects "docs-schema without needs: product-artifact" check_consumers "$work/ci-docs-no-needs.yml"
rejects "docs-schema with other needs" check_scheduling "$work/ci-docs-no-needs.yml"
awk '/^  docs-schema:/ { on = 1 } on && /scripts\/wait-product-artifact.sh$/ && !done { done = 1; print "        run: true"; next } { print }' "$ci" > "$work/ci-docs-nowait.yml"
rejects "docs-schema that does not wait" check_consumers "$work/ci-docs-nowait.yml"
awk '/^  browser-e2e:/ { on = 1 } on && /^    needs: / && !done { print "    needs: [scope-gate, product-artifact]"; done = 1; next } { print }' "$ci" > "$work/ci-browser-needs.yml"
rejects "browser-e2e that needs the producer and waits" check_consumers "$work/ci-browser-needs.yml"
mutate ci-browser-quick.yml 's/needs: \[scope-gate, quick-checks\]/needs: scope-gate/' "$ci"
rejects "browser-e2e without quick-checks" check_scheduling "$work/ci-browser-quick.yml"
awk '/^  tests:/ { on = 1 } on && /^    needs: scope-gate$/ && !done { print "    needs: [scope-gate, quick-checks]"; done = 1; next } { print }' "$ci" > "$work/ci-tests-needs.yml"
rejects "another job gaining a needs" check_scheduling "$work/ci-tests-needs.yml"
mutate ci-agg-needs.yml 's/needs: \[quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers\]/needs: [quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, release-expiry, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers]/' "$ci"
rejects "an aggregate that stops needing tests" check_scheduling "$work/ci-agg-needs.yml"
mutate ci-agg-expiry.yml 's/needs: \[quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers\]/needs: [quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers]/' "$ci"
rejects "an aggregate that stops needing release-expiry" check_scheduling "$work/ci-agg-expiry.yml"
mutate ci-agg-macos.yml 's/needs: \[quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers\]/needs: [quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-core-lifecycle, macos-core-product, windows-lower-layers]/' "$ci"
rejects "an aggregate that stops needing macos-seatbelt" check_scheduling "$work/ci-agg-macos.yml"
mutate ci-agg-lifecycle.yml 's/needs: \[quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers\]/needs: [quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-seatbelt, macos-core-product, windows-lower-layers]/' "$ci"
rejects "an aggregate that stops needing macos-core-lifecycle" check_scheduling "$work/ci-agg-lifecycle.yml"
mutate ci-agg-product.yml 's/macos-core-lifecycle, macos-core-product, windows-lower-layers\]/macos-core-lifecycle, windows-lower-layers]/' "$ci"
rejects "an aggregate that stops needing macos-core-product" check_scheduling "$work/ci-agg-product.yml"
mutate ci-agg-macos-scope.yml 's/release-expiry, macos-scope, macos-seatbelt/release-expiry, macos-seatbelt/' "$ci"
rejects "an aggregate that stops needing macos-scope" check_scheduling "$work/ci-agg-macos-scope.yml"
mutate ci-agg-dylint.yml 's/needs: \[quick-checks, scope-gate, lint, dylint, docs-schema/needs: [quick-checks, scope-gate, lint, docs-schema/' "$ci"
rejects "an aggregate that stops needing dylint" check_scheduling "$work/ci-agg-dylint.yml"
awk '/^  dylint:/ { on = 1 } on && /^    runs-on: / && !done { print "    needs: scope-gate"; done = 1 } { print }' "$ci" > "$work/ci-dylint-needs.yml"
rejects "a dylint job that waits for another job" check_scheduling "$work/ci-dylint-needs.yml"
rejects "an aggregate that stops needing release-expiry (job check)" check_release_expiry "$work/ci-agg-expiry.yml"

# release-expiry: one job, one prepare, the groups, the CEF environment, the gate.
mutate ci-expiry-release.yml 's/ --release --features bootstrap-test-support --test core_expiry --test core_browser_expiry/ --features bootstrap-test-support --test core_expiry --test core_browser_expiry/' "$ci"
rejects "a debug (not --release) expiry prepare" check_release_expiry "$work/ci-expiry-release.yml"
mutate ci-expiry-feature.yml 's/ --release --features bootstrap-test-support --test core_expiry --test core_browser_expiry/ --release --test core_expiry --test core_browser_expiry/' "$ci"
rejects "an expiry prepare without bootstrap-test-support" check_release_expiry "$work/ci-expiry-feature.yml"
mutate ci-expiry-one-binary.yml 's/ --test core_expiry --test core_browser_expiry --locked$/ --test core_expiry --locked/' "$ci"
rejects "an expiry prepare of one binary only" check_release_expiry "$work/ci-expiry-one-binary.yml"
awk '/^  release-expiry:/ { on = 1 } on && /scripts\/release-expiry.sh check-inventory/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-noinv.yml"
rejects "an expiry job without the inventory check" check_release_expiry "$work/ci-expiry-noinv.yml"
awk '/^  release-expiry:/ { on = 1 } on && /scripts\/release-expiry.sh run .* chromium / && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-nochromium.yml"
rejects "an expiry job without the Chromium cells" check_release_expiry "$work/ci-expiry-nochromium.yml"
awk '/^  release-expiry:/ { on = 1 } on && /scripts\/release-expiry.sh run .* core "/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-nocore.yml"
rejects "an expiry job without the core cells" check_release_expiry "$work/ci-expiry-nocore.yml"
awk '/^  release-expiry:/ { on = 1 } on && /scripts\/release-expiry.sh run .* cef / && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-nocef.yml"
rejects "an expiry job without the CEF cells" check_release_expiry "$work/ci-expiry-nocef.yml"
awk '/^  release-expiry:/ { on = 1 } on && /scripts\/release-expiry.sh run .* chromium / && !done { done = 1; print; print; next } { print }' "$ci" > "$work/ci-expiry-twice.yml"
rejects "an expiry group that runs twice" check_release_expiry "$work/ci-expiry-twice.yml"
awk '/^  release-expiry:/ { on = 1 } on && /scripts\/product-artifact.sh install/ && !done { done = 1; print; print "      - run: cargo build -p evorch-core"; next } { print }' "$ci" > "$work/ci-expiry-late-cargo.yml"
rejects "a cargo build after the product install" check_release_expiry "$work/ci-expiry-late-cargo.yml"
awk '/^  release-expiry:/ { on = 1 } on && /export-env: "false"/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-export.yml"
rejects "setup-cef exporting CEF to the whole expiry job" check_release_expiry "$work/ci-expiry-export.yml"
awk '/^  release-expiry:/ { on = 1 } on && /^      RUSTFLAGS:/ && !done { done = 1; print; print "      LD_LIBRARY_PATH: /opt/cef"; next } { print }' "$ci" > "$work/ci-expiry-ld-job.yml"
rejects "the CEF loader path on the expiry job" check_release_expiry "$work/ci-expiry-ld-job.yml"
awk '/^  release-expiry:/ { on = 1 } on && /scripts\/release-expiry.sh run .* core "/ && !done { done = 1; print "        env:"; print "          LD_LIBRARY_PATH: ${{ steps.cef.outputs.loader-path }}" } { print }' "$ci" > "$work/ci-expiry-ld-core.yml"
rejects "the CEF loader path on a non-CEF cell" check_release_expiry "$work/ci-expiry-ld-core.yml"
awk '/^  release-expiry:/ { on = 1 } on && /LD_LIBRARY_PATH: \$\{\{ steps.cef.outputs.loader-path \}\}/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-no-ld-cef.yml"
rejects "CEF cells without the CEF loader path" check_release_expiry "$work/ci-expiry-no-ld-cef.yml"
awk '/^  release-expiry:/ { on = 1 } on && /export EVORCH_RENDERER_EXE=/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-no-renderer.yml"
rejects "CEF cells without their renderer binary" check_release_expiry "$work/ci-expiry-no-renderer.yml"
awk '/^  release-expiry:/ { on = 1 } on && /CHROME: \$\{\{ steps.chrome.outputs.path \}\}/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-no-chrome.yml"
rejects "Chromium cells without CHROME" check_release_expiry "$work/ci-expiry-no-chrome.yml"
awk '/^  release-expiry:/ { on = 1 } on && /echo "path=\$CHROME_PATH" >> "\$GITHUB_OUTPUT"/ && !done { done = 1; print "          echo \"CHROME=$CHROME_PATH\" >> \"$GITHUB_ENV\""; next } { print }' "$ci" > "$work/ci-expiry-chrome-env.yml"
rejects "CHROME exported to the whole expiry job" check_release_expiry "$work/ci-expiry-chrome-env.yml"
awk '/^  release-expiry:/ { on = 1 } on && /if-no-files-found: error/ && !done { done = 1; print "          if-no-files-found: warn"; next } { print }' "$ci" > "$work/ci-expiry-evidence.yml"
rejects "an optional expiry evidence upload" check_release_expiry "$work/ci-expiry-evidence.yml"
awk '/^  tests:/ { on = 1 } on && /name: Remaining tests/ && !done { done = 1; print "      - run: scripts/guard-cargo.sh run -p evorch-core --release --features bootstrap-test-support --locked --test core_expiry --run-ignored only" } { print }' "$ci" > "$work/ci-expiry-in-tests.yml"
rejects "the expiry cells back in a runtime shard" check_release_expiry "$work/ci-expiry-in-tests.yml"
awk '/^  [a-z0-9-]+:[[:space:]]*$/ { on = ($1 == "browser-e2e:") } on && /scripts\/guard-cargo.sh run .*--test web_wasm_chromium / && !done { done = 1; print; print "      - run: scripts/guard-cargo.sh run -p evorch-core --release --test core_browser_expiry -E test(=expiry_chromium_t)"; next } { print }' "$ci" > "$work/ci-expiry-in-browser.yml"
rejects "the Chromium expiry cells back in browser-e2e" check_release_expiry "$work/ci-expiry-in-browser.yml"
mutate ci-expiry-no-sigkill.yml 's/--test core_browser_sigkill/--test core_browser_x/' "$ci"
rejects "a dropped SIGKILL cell" check_release_expiry "$work/ci-expiry-no-sigkill.yml"
mutate ci-expiry-recipe.yml '/prepare "\$warm\/expiry"/d' "$ci"
rejects "an expiry selection cache-save does not build" check_recipe_covers_readers "$work/ci-expiry-recipe.yml"
mutate ci-expiry-recipe-sel.yml '/prepare "\$warm\/expiry"/s/ --test core_browser_expiry//' "$ci"
rejects "an expiry selection cache-save builds differently" check_recipe_covers_readers "$work/ci-expiry-recipe-sel.yml"
awk '/^  [a-z0-9-]+:[[:space:]]*$/ { on = ($1 == "cache-save:") } on && /^          cargo build -p evorch-renderer$/ { next } { print }' "$ci" > "$work/ci-expiry-helper-recipe.yml"
rejects "a renderer build cache-save does not make" check_recipe_covers_readers "$work/ci-expiry-helper-recipe.yml"
awk '/^  release-expiry:/ { on = 1 } on && /shared-key: / && !done { done = 1; sub(/-v2$/, ""); } { print }' "$ci" > "$work/ci-expiry-reader-key.yml"
rejects "release-expiry on another cache key" check_cache_wiring "$work/ci-expiry-reader-key.yml"
awk '/^  release-expiry:/ { on = 1 } on && /save-if: false/ && !done { sub(/false/, "true"); done = 1 } { print }' "$ci" > "$work/ci-expiry-saves.yml"
rejects "release-expiry saving the shared cache" check_cache_wiring "$work/ci-expiry-saves.yml"
awk '/^  release-expiry:/ { on = 1 } on && /CARGO_PROFILE_TEST_DEBUG/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-env.yml"
rejects "release-expiry without the writer's job-level env" check_cache_wiring "$work/ci-expiry-env.yml"
awk '/^  release-expiry:/ { on = 1 } on && /CARGO_TARGET_DIR: target\/ci-shared/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-target.yml"
rejects "a release-expiry cargo step outside the shared target" check_e2e_target "$work/ci-expiry-target.yml"
awk '/^  release-expiry:/ { on = 1 } on && /^    needs: scope-gate$/ && !done { done = 1; print "    needs: [scope-gate, product-artifact]"; next } { print }' "$ci" > "$work/ci-expiry-needs.yml"
rejects "release-expiry that needs the producer and waits" check_consumers "$work/ci-expiry-needs.yml"
rejects "release-expiry with other needs" check_scheduling "$work/ci-expiry-needs.yml"
awk '/^  release-expiry:/ { on = 1 } on && /wait-product-artifact.sh check-source/ && !done { done = 1; print "        run: true"; next } { print }' "$ci" > "$work/ci-expiry-nosource.yml"
rejects "release-expiry that skips the source check" check_consumers "$work/ci-expiry-nosource.yml"
awk '/^  release-expiry:/ { on = 1 } on && /^      actions: read$/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-expiry-perm.yml"
rejects "release-expiry without actions: read" check_consumers "$work/ci-expiry-perm.yml"

# release-expiry.sh: the flags and the group definitions.
script=scripts/release-expiry.sh
mutate expiry-no-threads.sh 's/ --test-threads 1//' "$script"
rejects "an expiry run that may use several threads" check_release_expiry_script "$work/expiry-no-threads.sh"
mutate expiry-no-notests.sh 's/ --no-tests fail//' "$script"
rejects "an expiry run that may select no test" check_release_expiry_script "$work/expiry-no-notests.sh"
mutate expiry-no-ignored.sh 's/ --run-ignored only --test-threads/ --test-threads/' "$script"
rejects "an expiry run that skips the ignored cells" check_release_expiry_script "$work/expiry-no-ignored.sh"
mutate expiry-filter.sh 's/ | test(=expiry_cef_stopped_t)//' "$script"
rejects "a CEF group that lost a cell" check_release_expiry_script "$work/expiry-filter.sh"
mutate expiry-compile.sh 's/^  cargo nextest list /  cargo build --release\n  cargo nextest list /' "$script"
rejects "an expiry script that compiles" check_release_expiry_script "$work/expiry-compile.sh"
for cell in expiry_capture_first expiry_signal_first expiry_chromium_t expiry_chromium_stopped_t expiry_cef_t expiry_cef_stopped_t; do
  mutate "expiry-expected-$cell.sh" "/^    evorch-core::core_[a-z_]* $cell \\\\$/d" "$script"
  rejects "an expected-cell list without $cell" check_release_expiry_script "$work/expiry-expected-$cell.sh"
done
mutate expiry-no-expected.sh 's/\[\[ "\$all" != "\$(expected_cells)" \]\]/false/' "$script"
rejects "an inventory check that does not compare the expected cells" check_release_expiry_script "$work/expiry-no-expected.sh"
mutate expiry-evidence.sh 's/-death.json/-x.json/' "$script"
rejects "an expiry script that does not need the death evidence" check_release_expiry_script "$work/expiry-evidence.sh"

# setup-cef: the environment export is opt-out per call and on by default.
action=.github/actions/setup-cef/action.yml
mutate action-default.yml '/^  export-env:/,/^outputs:/ s/default: "true"/default: "false"/' "$action"
rejects "setup-cef not exporting by default" check_setup_cef_action "$work/action-default.yml" "$ci"
mutate action-always.yml 's/^          true)$/          true | false)/' "$action"
rejects "setup-cef exporting for every value" check_setup_cef_action "$work/action-always.yml" "$ci"
mutate action-noout.yml '/^  loader-path:$/d' "$action"
rejects "setup-cef without the loader-path output" check_setup_cef_action "$work/action-noout.yml" "$ci"
mutate action-input.yml 's/^        EXPORT_ENV: .*$/        EXPORT_ENV: true/' "$action"
rejects "setup-cef ignoring its export-env input" check_setup_cef_action "$work/action-input.yml" "$ci"
{ cat "$ci"; printf '#   - uses: ./.github/actions/setup-cef\n#     with:\n#       export-env: "false"\n'; } > "$work/ci-export-twice.yml"
rejects "another job turning the export off" check_setup_cef_action "$action" "$work/ci-export-twice.yml"

# cef-e2e: one job, six invocations, their prerequisites.
awk '/^  cef-e2e:/ { print; print "    strategy:"; print "      matrix:"; print "        cell: [engine, client]"; next } { print }' "$ci" > "$work/ci-cef-matrix.yml"
rejects "a matrix on cef-e2e" check_cef_single "$work/ci-cef-matrix.yml"
mutate ci-cef-restart.yml 's/ --test public_restart_product//' "$ci"
rejects "the public_restart_product test dropped from cef-e2e" check_cef_single "$work/ci-cef-restart.yml"
mutate ci-cef-gui.yml '/--test agent_observation_gui --run-ignored only/d' "$ci"
rejects "an invocation dropped from cef-e2e" check_cef_single "$work/ci-cef-gui.yml"
mutate ci-cef-notests.yml '/--test preview_cef --run-ignored only/s/ --no-tests fail//' "$ci"
rejects "an invocation that may select no test" check_cef_single "$work/ci-cef-notests.yml"
mutate ci-cef-feature.yml 's/-p core-client-e2e --test agent_observation_gui/-p core-client-e2e --features extra --test agent_observation_gui/' "$ci"
rejects "an invocation with changed features" check_cef_single "$work/ci-cef-feature.yml"
awk '/^  cef-e2e:/ { on = 1 } on && /export EVORCH_RENDERER_EXE=/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-cef-env.yml"
rejects "a CEF step without its renderer binary" check_cef_single "$work/ci-cef-env.yml"
awk '/^  cef-e2e:/ { on = 1 } on && /cargo build -p browser-cef --features cef --bin evorch-cef-helper/ { n++; if (n == 3) next } { print }' "$ci" > "$work/ci-cef-helper.yml"
rejects "a CEF step without its helper build" check_cef_single "$work/ci-cef-helper.yml"
awk '/^  cef-e2e:/ { on = 1 } on && /scripts\/guard-cargo.sh run -p browser-cef --features cef --run-ignored all/ { hold = $0; next } on && /scripts\/guard-cargo.sh run -p core-client-e2e --test preview_cef/ && hold != "" { print; print hold; hold = ""; next } { print }' "$ci" > "$work/ci-cef-order.yml"
rejects "invocations out of order" check_cef_single "$work/ci-cef-order.yml"

# cache-save: the cache-hit condition on every recipe step, and nothing else.
drop_condition() { # <out> <step-start regexp>: remove the line after the matching step's first line, inside cache-save
  awk -v re="$2" '/^  cache-save:/ { on = 1 } on && $0 ~ re { print; getline; next } { print }' "$ci" > "$work/$1"
}
drop_condition ci-hit-warm.yml 'name: Build the dependencies of the fixture, browser and CEF test selections'
rejects "a warm-up step that always runs" check_cache_hit "$work/ci-hit-warm.yml"
drop_condition ci-hit-build.yml 'name: Build the dependencies of every other job'
rejects "the main recipe step that always runs" check_cache_hit "$work/ci-hit-build.yml"
drop_condition ci-hit-nextest.yml 'uses: taiki-e/install-action'
rejects "cargo-nextest installed on every run" check_cache_hit "$work/ci-hit-nextest.yml"
drop_condition ci-hit-download.yml 'uses: actions/download-artifact'
rejects "the product download on every run" check_cache_hit "$work/ci-hit-download.yml"
drop_condition ci-hit-install.yml 'name: Install the sealed product artifact'
rejects "the product install on every run" check_cache_hit "$work/ci-hit-install.yml"
awk '/^  cache-save:/ { on = 1 } on && /^        id: workspace-cache$/ { next } { print }' "$ci" > "$work/ci-hit-id.yml"
rejects "a restore step without an id" check_cache_hit "$work/ci-hit-id.yml"
awk '/^  cache-save:/ { on = 1 } on && /^          save-if: true$/ { print; print "          lookup-only: true"; next } { print }' "$ci" > "$work/ci-hit-lookup.yml"
rejects "a lookup-only restore" check_cache_hit "$work/ci-hit-lookup.yml"
mutate ci-hit-eq.yml "s/cache-hit != 'true'/cache-hit == 'true'/" "$ci"
rejects "an inverted cache-hit condition" check_cache_hit_truth "$work/ci-hit-eq.yml"
mutate ci-hit-false.yml "s/cache-hit != 'true'/cache-hit != 'false'/" "$ci"
rejects "a condition that skips on a partial restore" check_cache_hit_truth "$work/ci-hit-false.yml"

# Nothing is left to a main push; the removed jobs, suites and scripts stay removed.
awk '/^  cache-save:/ { print "  offscreen-gate:"; print "    runs-on: ubuntu-latest"; print "    steps: []" } { print }' "$ci" > "$work/ci-main-offscreen.yml"
rejects "an offscreen-gate job back" check_every_event "$work/ci-main-offscreen.yml"
awk '/^  tests:/ { on = 1 } on && /^    needs: scope-gate$/ && !done { print; print "    if: github.event_name == '"'"'push'"'"'"; done = 1; next } { print }' "$ci" > "$work/ci-main-tests.yml"
rejects "the tests job left to a push" check_every_event "$work/ci-main-tests.yml"
mutate ci-main-remaining.yml 's/ remaining "\$EVORCH_TEST_INVENTORY_DIR"/ ci-remaining "$EVORCH_TEST_INVENTORY_DIR"/' "$ci"
rejects "the shards running a removed suite" check_every_event "$work/ci-main-remaining.yml"
{ cat "$ci"; printf '# main-only-gui\n'; } > "$work/ci-main-name.yml"
rejects "the main-only-gui suite named again" check_every_event "$work/ci-main-name.yml"
mutate ci-main-coe.yml 's/^\(  *\)- name: Remaining tests$/\1- name: Remaining tests\n\1  continue-on-error: true/' "$ci"
rejects "a test step that continues on error" check_every_event "$work/ci-main-coe.yml"
{ cat "$ci"; printf '# gui-pr-preview\n'; } > "$work/ci-preview.yml"
rejects "the pull request screenshots producer" check_every_event "$work/ci-preview.yml"

mutate ci-cancel.yml 's/cancel-in-progress: .*/cancel-in-progress: true/' "$ci"
rejects "cancelling main runs" check_scheduling "$work/ci-cancel.yml"

# sccache: each mutation of the wiring is rejected.
awk '/^  product-artifact:/ { on = 1 } on && /^      RUSTFLAGS:/ && !done { print; print "      RUSTC_WRAPPER: sccache"; done = 1; next } { print }' "$ci" > "$work/ci-sc-jobenv.yml"
rejects "the wrapper on the job env" check_sccache_workflow "$work/ci-sc-jobenv.yml"
awk '/^  product-artifact:/ { on = 1 } on && /^          RUSTC_WRAPPER: sccache$/ && !done { print; print "          CARGO_BUILD_RUSTC_WRAPPER: sccache"; done = 1; next } { print }' "$ci" > "$work/ci-sc-cbrw.yml"
rejects "CARGO_BUILD_RUSTC_WRAPPER" check_sccache_workflow "$work/ci-sc-cbrw.yml"
awk '/^  tests:/ { on = 1 } on && /^      - name: Remaining tests$/ && !done { print; print "        env:"; print "          RUSTC_WRAPPER: sccache"; done = 1; next } { print }' "$ci" > "$work/ci-sc-tests.yml"
rejects "the wrapper on a test step" check_sccache_workflow "$work/ci-sc-tests.yml"
awk '/^  docs-schema:/ { on = 1 } on && /^      - uses: actions\/checkout@/ && !done { print; print "      - uses: ./.github/actions/sccache"; print "        with:"; print "          purpose: product-release"; done = 1; next } { print }' "$ci" > "$work/ci-sc-expiry.yml"
rejects "sccache in another job" check_sccache_workflow "$work/ci-sc-expiry.yml"
mutate ci-sc-nowrapper.yml '/^          RUSTC_WRAPPER: sccache$/d' "$ci"
rejects "a build step without the wrapper" check_sccache_workflow "$work/ci-sc-nowrapper.yml"
mutate ci-sc-nodir.yml '0,/^          SCCACHE_DIR: \${{ steps.sccache.outputs.dir }}$/{//d}' "$ci"
rejects "a build step without the cache directory" check_sccache_workflow "$work/ci-sc-nodir.yml"
mutate ci-sc-envfile.yml 's|^        run: scripts/sccache-ci.sh finish product-release$|        run: scripts/sccache-ci.sh finish product-release \&\& echo RUSTC_WRAPPER=sccache >> "$GITHUB_ENV"|' "$ci"
rejects "the wrapper written to GITHUB_ENV" check_sccache_workflow "$work/ci-sc-envfile.yml"
# The composite comes after the rust-cache restore, never before it.
awk '
  { lines[++n] = $0 }
  END {
    in_job = 0
    for (i = 1; i <= n; i++) {
      if (lines[i] ~ /^  product-artifact:/) in_job = 1
      if (in_job && lines[i] ~ /^      - uses: Swatinem\/rust-cache@/ && !moved) {
        # print the composite (the four lines after the rust-cache step) first
        for (j = i; j <= n; j++) if (lines[j] ~ /^      - id: sccache$/) break
        for (k = j; k <= j + 3; k++) print lines[k]
        moved = 1
        mark_from = j; mark_to = j + 3
      }
      if (moved && i >= mark_from && i <= mark_to) continue
      print lines[i]
    }
  }
' "$ci" > "$work/ci-sc-order.yml"
rejects "sccache prepared before the rust-cache restore" check_sccache_workflow "$work/ci-sc-order.yml"
# The statistics step directly after the build, and its conditions.
awk '/^      - name: Record the sccache statistics and stop the server$/ { skip = 1 } skip && /^      - name: Guard artifact regression/ { skip = 0 } !skip { print }' "$ci" > "$work/ci-sc-nostats.yml"
rejects "no statistics step" check_sccache_workflow "$work/ci-sc-nostats.yml"
mutate ci-sc-stats-if.yml '/^        if: always()$/d' "$ci"
rejects "a statistics step that does not always run" check_sccache_workflow "$work/ci-sc-stats-if.yml"
# Only a main push, first attempt, decides and saves; the save needs the decision.
mutate ci-sc-pr-save.yml "s/if: \${{ github.event_name == 'push' \&\& github.ref == 'refs\/heads\/main' \&\& github.run_attempt == 1 }}/if: \${{ github.run_attempt == 1 }}/" "$ci"
rejects "a pull request that decides and saves" check_sccache_workflow "$work/ci-sc-pr-save.yml"
mutate ci-sc-attempt.yml "s/ \&\& github.run_attempt == 1 }}/ }}/" "$ci"
rejects "a re-run that saves" check_sccache_workflow "$work/ci-sc-attempt.yml"
mutate ci-sc-always-save.yml "s/if: \${{ steps.sccache-gate.outputs.save == 'true' }}/if: always()/" "$ci"
rejects "a save that ignores the decision" check_sccache_workflow "$work/ci-sc-always-save.yml"
mutate ci-sc-second-save.yml 's|^      - name: Save the sccache archive$|      - uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830\n        with:\n          path: x\n          key: y\n      - name: Save the sccache archive|' "$ci"
rejects "a second cache save" check_sccache_workflow "$work/ci-sc-second-save.yml"
awk '/^  sccache-prune:/ { on = 1 } on && /^          GH_TOKEN:/ && !done { done = 1; next } { print }' "$ci" > "$work/ci-sc-nogh.yml"
rejects "a retirement step without the token" check_sccache_workflow "$work/ci-sc-nogh.yml"
# Permissions: product-artifact reads, only sccache-prune deletes.
awk '/^  product-artifact:/ { on = 1 } on && /^      actions: read$/ && !done { print "      actions: write"; done = 1; next } { print }' "$ci" > "$work/ci-sc-perm-producer.yml"
rejects "a producer with actions: write" check_sccache_workflow "$work/ci-sc-perm-producer.yml"
awk '/^  tests:/ { on = 1 } on && /^      actions: read$/ && !done { print "      actions: write"; done = 1; next } { print }' "$ci" > "$work/ci-sc-perm-tests.yml"
rejects "the tests job with actions: write" check_sccache_workflow "$work/ci-sc-perm-tests.yml"
awk '/^  sccache-prune:/ { on = 1 } on && /^      contents: read$/ && !done { print; print "      packages: write"; done = 1; next } { print }' "$ci" > "$work/ci-sc-perm-prune.yml"
rejects "the retirement job with another permission" check_sccache_workflow "$work/ci-sc-perm-prune.yml"
{ printf 'permissions:\n  actions: write\n'; cat "$ci"; } > "$work/ci-sc-perm-top.yml"
rejects "workflow-level permissions" check_sccache_workflow "$work/ci-sc-perm-top.yml"
mutate ci-sc-prune-pr.yml "s/    if: \${{ !cancelled() \&\& github.event_name == 'push' \&\& github.ref == 'refs\/heads\/main' }}/    if: \${{ !cancelled() }}/" "$ci"
rejects "a retirement job that runs for pull requests" check_sccache_workflow "$work/ci-sc-prune-pr.yml"
mutate ci-sc-prune-or.yml "s/    if: \${{ !cancelled() \&\& github.event_name == 'push' \&\& github.ref/    if: \${{ !cancelled() || github.event_name == 'push' \&\& github.ref/" "$ci"
rejects "a retirement condition that joins with || instead of &&" check_sccache_workflow "$work/ci-sc-prune-or.yml"
mutate ci-sc-gate-or.yml "s/if: \${{ github.event_name == 'push' \&\& github.ref == 'refs\/heads\/main' \&\& github.run_attempt == 1 }}/if: \${{ github.event_name == 'push' || github.ref == 'refs\/heads\/main' \&\& github.run_attempt == 1 }}/" "$ci"
rejects "a decision condition that joins with || instead of &&" check_sccache_workflow "$work/ci-sc-gate-or.yml"
mutate ci-sc-save-extra.yml "s/if: \${{ steps.sccache-gate.outputs.save == 'true' }}/if: \${{ steps.sccache-gate.outputs.save == 'true' || always() }}/" "$ci"
rejects "a save condition widened with ||" check_sccache_workflow "$work/ci-sc-save-extra.yml"
mutate ci-sc-prune-ref.yml 's|^          persist-credentials: false$|          persist-credentials: false\n          ref: ${{ github.event.pull_request.head.sha }}|' "$ci"
rejects "a retirement job that checks out another ref" check_sccache_workflow "$work/ci-sc-prune-ref.yml"
mutate ci-sc-prune-needs.yml 's/needs: \[quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers\]/needs: [quick-checks, scope-gate, lint, dylint, docs-schema, otel, product-artifact, tests, release-expiry, macos-scope, macos-seatbelt, macos-core-lifecycle, macos-core-product, windows-lower-layers, sccache-prune]/' "$ci"
rejects "the ci gate needing the retirement job" check_sccache_workflow "$work/ci-sc-prune-needs.yml"
rejects "the ci gate needing the retirement job (scheduling)" check_scheduling "$work/ci-sc-prune-needs.yml"
mutate ci-sc-prune-run.yml 's|run: scripts/sccache-generations.sh prune|run: gh cache delete --all|' "$ci"
rejects "a retirement job that deletes by other means" check_sccache_workflow "$work/ci-sc-prune-run.yml"
# release-expiry: each mutation of its sccache wiring is rejected, scoped to that
# job so the product-artifact wiring cannot stand in for it.
mutate_job() { # <name> <job> <sed commands> <file>: the commands apply to the lines of one job
  sed "/^  $2:[[:space:]]*\$/,/^  [a-z0-9-]*:[[:space:]]*\$/ { $3
}" "$4" > "$work/$1"
  if cmp -s "$4" "$work/$1"; then
    echo "the mutation $1 changed nothing" >&2
    exit 1
  fi
}
# The macOS jobs wait for the cheap Linux gates on a pull request (B2).
mutate_job ci-mg-needs.yml macos-seatbelt 's/needs: \[macos-scope, lint, quick-checks, scope-gate\]/needs: [macos-scope, lint, scope-gate]/' "$ci"
rejects "a macOS job that does not wait for quick-checks" check_scheduling "$work/ci-mg-needs.yml"
mutate_job ci-mg-product-needs.yml macos-core-product 's/needs: \[macos-scope, product-artifact, lint, quick-checks, scope-gate\]/needs: [macos-scope, product-artifact]/' "$ci"
rejects "macos-core-product without the gates" check_scheduling "$work/ci-mg-product-needs.yml"
mutate_job ci-mg-lint.yml macos-core-lifecycle "s/(needs.lint.result == 'success' \&\& /(/" "$ci"
rejects "a macOS job that runs on a pull request whose lint failed" check_macos_gates "$work/ci-mg-lint.yml"
mutate_job ci-mg-push.yml macos-seatbelt "s/(github.event_name != 'pull_request'/(github.event_name == 'pull_request'/" "$ci"
rejects "a macOS job whose gate exemption is not the push" check_macos_gates "$work/ci-mg-push.yml"
mutate_job ci-mg-always.yml macos-core-product 's/!cancelled()/always()/' "$ci"
rejects "a macOS job that runs in a cancelled run" check_macos_gates "$work/ci-mg-always.yml"
mutate_job ci-mg-artifact.yml macos-core-product "/needs.product-artifact.result == 'success'/d" "$ci"
rejects "macos-core-product without a product-artifact upload" check_macos_gates "$work/ci-mg-artifact.yml"
mutate_job ci-mg-scope.yml macos-core-lifecycle "/needs.macos-scope.result == 'success'/d" "$ci"
rejects "a macOS job that runs when macos-scope failed" check_macos_gates "$work/ci-mg-scope.yml"
mutate_job ci-sx-jobenv.yml release-expiry '/^      RUSTFLAGS:/a\      RUSTC_WRAPPER: sccache' "$ci"
rejects "expiry: the wrapper on the job env" check_sccache_workflow "$work/ci-sx-jobenv.yml"
mutate_job ci-sx-helper.yml release-expiry '/^      - name: Build the CEF helper and renderer/,/^        run:/ { /^          CARGO_TARGET_DIR/a\          RUSTC_WRAPPER: sccache
}' "$ci"
rejects "expiry: the wrapper on the debug CEF helper build" check_sccache_workflow "$work/ci-sx-helper.yml"
mutate_job ci-sx-helper-dir.yml release-expiry '/^      - name: Build the CEF helper and renderer/,/^        run:/ { /^          CARGO_TARGET_DIR/a\          SCCACHE_DIR: /tmp/x
}' "$ci"
rejects "expiry: an sccache setting on the debug CEF helper build" check_sccache_workflow "$work/ci-sx-helper-dir.yml"
mutate_job ci-sx-cell.yml release-expiry '/^      - name: Real planned-shutdown expiry/,/^        run:/ { /^          CARGO_TARGET_DIR/a\          RUSTC_WRAPPER: sccache
}' "$ci"
rejects "expiry: the wrapper on a cell step" check_sccache_workflow "$work/ci-sx-cell.yml"
mutate_job ci-sx-nowrapper.yml release-expiry '/^          RUSTC_WRAPPER: sccache$/d' "$ci"
rejects "expiry: a release build without the wrapper" check_sccache_workflow "$work/ci-sx-nowrapper.yml"
mutate_job ci-sx-nostats.yml release-expiry '/^      - name: Record the sccache statistics and stop the server$/,/^        run: scripts\/sccache-ci.sh finish expiry$/d' "$ci"
rejects "expiry: no statistics step" check_sccache_workflow "$work/ci-sx-nostats.yml"
mutate_job ci-sx-stats-if.yml release-expiry '/^      - name: Record the sccache statistics and stop the server$/,/^        run: scripts\/sccache-ci.sh finish expiry$/ { /^        if: always()$/d
}' "$ci"
rejects "expiry: a statistics step that does not always run" check_sccache_workflow "$work/ci-sx-stats-if.yml"
mutate_job ci-sx-attempt.yml release-expiry "s/ \\&\\& github.run_attempt == 1 }}/ }}/" "$ci"
rejects "expiry: a re-run that saves" check_sccache_workflow "$work/ci-sx-attempt.yml"
mutate_job ci-sx-pr.yml release-expiry "s/github.event_name == 'push' \\&\\& github.ref == 'refs\\/heads\\/main' \\&\\& //" "$ci"
rejects "expiry: a pull request that decides and saves" check_sccache_workflow "$work/ci-sx-pr.yml"
mutate_job ci-sx-always.yml release-expiry "s/if: \\\${{ steps.sccache-gate.outputs.save == 'true' }}/if: always()/" "$ci"
rejects "expiry: a save that ignores the decision" check_sccache_workflow "$work/ci-sx-always.yml"
mutate_job ci-sx-perm.yml release-expiry 's/^      actions: read$/      actions: write/' "$ci"
rejects "expiry: actions: write" check_sccache_workflow "$work/ci-sx-perm.yml"
mutate_job ci-sx-purpose.yml release-expiry 's/purpose: expiry/purpose: product-release/' "$ci"
rejects "expiry: the purpose of the other writer" check_sccache_workflow "$work/ci-sx-purpose.yml"
mutate_job ci-sx-env.yml release-expiry 's|run: scripts/sccache-ci.sh finish expiry|run: scripts/sccache-ci.sh finish expiry \&\& echo X=1 >> "$GITHUB_ENV"|' "$ci"
rejects "expiry: one more GITHUB_ENV write" check_sccache_workflow "$work/ci-sx-env.yml"
mutate_job ci-sx-prune-needs.yml sccache-prune 's/needs: \[macos-core-product, product-artifact, release-expiry, tests\]/needs: [macos-core-product, product-artifact, tests]/' "$ci"
rejects "a retirement job that does not follow release-expiry" check_sccache_workflow "$work/ci-sx-prune-needs.yml"
mutate_job ci-sd-prune-needs.yml sccache-prune 's/needs: \[macos-core-product, product-artifact, release-expiry, tests\]/needs: [product-artifact, release-expiry, tests]/' "$ci"
rejects "a retirement job that does not follow macos-core-product" check_sccache_workflow "$work/ci-sd-prune-needs.yml"
mutate_job ci-sx-prune-tests.yml sccache-prune 's/needs: \[macos-core-product, product-artifact, release-expiry, tests\]/needs: [macos-core-product, product-artifact, release-expiry]/' "$ci"
rejects "a retirement job that does not follow the tests job (the runtime-debug writer)" check_sccache_workflow "$work/ci-sx-prune-tests.yml"


# The tests job (purpose runtime-debug): each mutation of its wiring is rejected,
# scoped to that job.
mutate_job ci-sr-jobenv.yml tests '/^      RUSTFLAGS:/a\      RUSTC_WRAPPER: sccache' "$ci"
rejects "tests: the wrapper on the job env" check_sccache_workflow "$work/ci-sr-jobenv.yml"
mutate_job ci-sr-jobsize.yml tests '/^      RUSTFLAGS:/a\      SCCACHE_CACHE_SIZE: 344M' "$ci"
rejects "tests: an sccache setting on the job env" check_sccache_workflow "$work/ci-sr-jobsize.yml"
mutate_job ci-sr-other-inv.yml tests '/^      - name: Build and list the test inventory$/,/^        run:/ { /^          CARGO_TARGET_DIR/a\          RUSTC_WRAPPER: sccache
}' "$ci"
rejects "tests: the wrapper on the inventory build of the other groups" check_sccache_workflow "$work/ci-sr-other-inv.yml"
mutate_job ci-sr-remaining.yml tests '/^      - name: Remaining tests$/,/^        run:/ { /^          CARGO_TARGET_DIR/a\          SCCACHE_DIR: /tmp/x
}' "$ci"
rejects "tests: an sccache setting on a test step" check_sccache_workflow "$work/ci-sr-remaining.yml"
mutate_job ci-sr-nocli.yml tests '/^      - name: Prepare real caller SIGKILL matrix dependencies$/,/^        run:/ { /^          RUSTC_WRAPPER: sccache$/d
}' "$ci"
rejects "tests: a CLI build without the wrapper" check_sccache_workflow "$work/ci-sr-nocli.yml"
mutate_job ci-sr-noinv.yml tests '/^      - name: Build and list the runtime test inventory$/,/^        run:/ { /^          RUSTC_WRAPPER: sccache$/d
}' "$ci"
rejects "tests: a runtime inventory build without the wrapper" check_sccache_workflow "$work/ci-sr-noinv.yml"
mutate_job ci-sr-composite-if.yml tests "/^      - id: sccache\$/,/^          purpose:/ { /^        if: matrix.group == 'runtime'\$/d
}" "$ci"
rejects "tests: the sccache composite for every group" check_sccache_workflow "$work/ci-sr-composite-if.yml"
mutate_job ci-sr-other-if.yml tests "/^      - name: Build and list the test inventory\$/,/^        run:/ { /^        if: /d
}" "$ci"
rejects "tests: an inventory step of the other groups without its condition" check_sccache_workflow "$work/ci-sr-other-if.yml"
mutate_job ci-sr-runtime-if.yml tests "/^      - name: Build and list the runtime test inventory\$/,/^        run:/ { /^        if: /d
}" "$ci"
rejects "tests: a runtime inventory step without its condition" check_sccache_workflow "$work/ci-sr-runtime-if.yml"
mutate_job ci-sr-args.yml tests '/^      - name: Build and list the test inventory$/,/^        run:/ s|^\(        run: scripts/run-test-group.sh inventory .*\)"$|\1" --extra|' "$ci"
rejects "tests: inventory steps with different arguments" check_sccache_workflow "$work/ci-sr-args.yml"
mutate_job ci-sr-shard.yml tests "s/ \\&\\& matrix.shard == 1 }}/ }}/" "$ci"
rejects "tests: every runtime shard saves" check_sccache_workflow "$work/ci-sr-shard.yml"
mutate_job ci-sr-group.yml tests "s/ \\&\\& matrix.group == 'runtime' \\&\\& matrix.shard == 1 }}/ }}/" "$ci"
rejects "tests: every group decides and saves" check_sccache_workflow "$work/ci-sr-group.yml"
mutate_job ci-sr-pr.yml tests "s/github.event_name == 'push' \\&\\& github.ref == 'refs\\/heads\\/main' \\&\\& //" "$ci"
rejects "tests: a pull request that decides and saves" check_sccache_workflow "$work/ci-sr-pr.yml"
mutate_job ci-sr-attempt.yml tests "s/ \\&\\& github.run_attempt == 1 \\&\\& matrix.group/ \\&\\& matrix.group/" "$ci"
rejects "tests: a re-run that saves" check_sccache_workflow "$work/ci-sr-attempt.yml"
mutate_job ci-sr-always.yml tests "s/if: \\\${{ steps.sccache-gate.outputs.save == 'true' }}/if: always()/" "$ci"
rejects "tests: a save that ignores the decision" check_sccache_workflow "$work/ci-sr-always.yml"
mutate_job ci-sr-perm.yml tests 's/^      actions: read$/      actions: write/' "$ci"
rejects "tests: actions: write" check_sccache_workflow "$work/ci-sr-perm.yml"
mutate_job ci-sr-purpose.yml tests 's/purpose: runtime-debug/purpose: expiry/' "$ci"
rejects "tests: the purpose of another writer" check_sccache_workflow "$work/ci-sr-purpose.yml"
mutate_job ci-sr-stats-if.yml tests "s/if: always() \\&\\& matrix.group == 'runtime'/if: matrix.group == 'runtime'/" "$ci"
rejects "tests: a statistics step that does not always run" check_sccache_workflow "$work/ci-sr-stats-if.yml"
mutate_job ci-sr-nostats.yml tests '/^      - name: Record the sccache statistics and stop the server$/,/^        run: scripts\/sccache-ci.sh finish runtime-debug$/d' "$ci"
rejects "tests: no statistics step" check_sccache_workflow "$work/ci-sr-nostats.yml"
mutate_job ci-sr-nocheck.yml tests '/^      - name: Record the sccache totals after the CLI build$/,/^        run: scripts\/sccache-ci.sh checkpoint runtime-debug cli$/d' "$ci"
rejects "tests: no checkpoint step" check_sccache_workflow "$work/ci-sr-nocheck.yml"
mutate_job ci-sr-env.yml tests 's|run: scripts/sccache-ci.sh finish runtime-debug|run: scripts/sccache-ci.sh finish runtime-debug \&\& echo X=1 >> "$GITHUB_ENV"|' "$ci"
rejects "tests: one more GITHUB_ENV write" check_sccache_workflow "$work/ci-sr-env.yml"
# The composite after the rust-cache restore: moving it in front is rejected.
awk '
  { lines[++n] = $0 }
  END {
    in_job = 0
    for (i = 1; i <= n; i++) {
      if (lines[i] ~ /^  tests:/) in_job = 1
      if (in_job && lines[i] ~ /^      - id: sccache$/ && !cut) { from = i; cut = 1 }
    }
    in_job = 0
    for (i = 1; i <= n; i++) {
      if (lines[i] ~ /^  tests:/) in_job = 1
      if (in_job && lines[i] ~ /^      - uses: Swatinem\/rust-cache@/ && !moved) {
        for (k = from; k <= from + 4; k++) print lines[k]
        moved = 1
      }
      if (cut && i >= from && i <= from + 4) continue
      print lines[i]
    }
  }
' "$ci" > "$work/ci-sr-order.yml"
rejects "tests: sccache prepared before the rust-cache restore" check_sccache_workflow "$work/ci-sr-order.yml"

# The composite: nothing to GITHUB_ENV, no save, no wrapper, pinned, in order.
mutate sc-action-env.yml 's|^        scripts/sccache-ci.sh start "\$PURPOSE"$|        scripts/sccache-ci.sh start "$PURPOSE"\n        echo SCCACHE_DIR=x >> "$GITHUB_ENV"|' "$sccache_action"
rejects "a composite that writes GITHUB_ENV" check_sccache_action "$work/sc-action-env.yml" "$sccache_script"
mutate sc-action-save.yml 's|^    - shell: bash$|    - uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830\n    - shell: bash|' "$sccache_action"
rejects "a composite that saves" check_sccache_action "$work/sc-action-save.yml" "$sccache_script"
mutate sc-action-wrapper.yml 's|^        MATCHED_KEY: |        RUSTC_WRAPPER: sccache\n        MATCHED_KEY: |' "$sccache_action"
rejects "a composite that sets the wrapper" check_sccache_action "$work/sc-action-wrapper.yml" "$sccache_script"
mutate sc-action-unpinned.yml 's|actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830|actions/cache/restore@v4|' "$sccache_action"
rejects "a composite calling an unpinned action" check_sccache_action "$work/sc-action-unpinned.yml" "$sccache_script"
mutate sc-action-fallback.yml '/^        fallback: none$/d' "$sccache_action"
rejects "an install that may fall back to a source build" check_sccache_action "$work/sc-action-fallback.yml" "$sccache_script"
mutate sc-action-keys.yml 's|^        restore-keys: \${{ steps.plan.outputs.prefix }}$|        restore-keys: \|\n          ${{ steps.plan.outputs.prefix }}\n          evorch-ci-sccache-v1-|' "$sccache_action"
rejects "a composite with a second restore prefix" check_sccache_action "$work/sc-action-keys.yml" "$sccache_script"
mutate sc-action-path.yml 's|^        path: \${{ steps.plan.outputs.dir }}$|        path: ${{ runner.temp }}/sccache|' "$sccache_action"
rejects "a restore path that differs from the plan" check_sccache_action "$work/sc-action-path.yml" "$sccache_script"
mutate sc-script-version.sh 's/^version=0.18.0$/version=0.19.0/' "$sccache_script"
rejects "an sccache version other than the pinned one" check_sccache_action "$sccache_action" "$work/sc-script-version.sh"
mutate sc-gen-purposes.sh 's/^installed_purposes=(product-release expiry runtime-debug darwin-release)$/installed_purposes=(product-release expiry runtime-debug darwin-release nix-check)/' scripts/sccache-generations.sh
rejects "a retirement that knows a purpose CI does not use" check_sccache_purposes "$ci" "$sccache_script" "$work/sc-gen-purposes.sh"

# A step-level value that the cache wiring check does not look at, and a second workflow.
mutate ci-flags-step.yml 's|^          RUSTFLAGS: "-C linker=clang -C link-arg=-fuse-ld=mold"$|          RUSTFLAGS: "-C link-args=-fuse-ld=mold"|' "$ci"
rejects "a step with other RUSTFLAGS" check_rustflags_agree "$work/ci-flags-step.yml"
mutate visual-flags.yml 's|^      RUSTFLAGS: .*$|      RUSTFLAGS: "-C link-arg=-fuse-ld=mold"|' "$visual"
rejects "a second workflow with other RUSTFLAGS" check_rustflags_agree "$ci" "$work/visual-flags.yml"
mutate ci-flags-run.yml 's|^        run: cargo clippy --workspace |        run: RUSTFLAGS=-Dwarnings cargo clippy --workspace |' "$ci"
rejects "RUSTFLAGS assigned in a command" check_rustflags_agree "$work/ci-flags-run.yml"
mutate flake-always.nix 's/\*-fuse-ld=\* | \*--ld-path=\*) ;;/never) ;;/' flake.nix
rejects "an unconditional mold append" check_mold_rustflags "$work/flake-always.nix" "$ci"
mutate flake-mold-only.nix 's/\*-fuse-ld=\* | \*--ld-path=\*) ;;/*-fuse-ld=mold*) ;;/' flake.nix
rejects "a mold append that overrides another linker" check_mold_rustflags "$work/flake-mold-only.nix" "$ci"
mutate flake-second.nix 's/^\( *\)# evorch:mold-rustflags:end$/&\n\1export RUSTFLAGS="$RUSTFLAGS -C link-args=-fuse-ld=mold"/' flake.nix
rejects "a second RUSTFLAGS assignment in the dev shell" check_mold_rustflags "$work/flake-second.nix" "$ci"


if ((fails > 0)); then
  echo "$fails failure(s)" >&2
  exit 1
fi
echo "ci workflow configuration: passed"
