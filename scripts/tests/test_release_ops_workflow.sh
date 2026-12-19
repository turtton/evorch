#!/usr/bin/env bash
# Static tests of .github/workflows/release.yml (W1-W9) and of scripts/release/ci/*.sh (X),
# and the dry-run test Z (the three CI scripts write nothing). No network.
# shellcheck disable=SC2154,SC2016,SC2034 # rc, out and err are set by fx_in_work; the eval-ed commands are single-quoted on purpose
set -uo pipefail
# shellcheck source=scripts/tests/release_ops_ci_fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/release_ops_ci_fixture.sh"

wf=$FX_ROOT/.github/workflows/release.yml
SHA_CHECKOUT=11d5960a326750d5838078e36cf38b85af677262
SHA_TOKEN=acaece7d8da19e4b5d04e168913c70a76932682e
# The condition of the three jobs that write; the preview job has its negation.
W="github.ref == 'refs/heads/main' && (github.event_name == 'schedule' || (github.event_name == 'workflow_dispatch' && inputs.dry_run == false))"
G='[ "$GITHUB_REF" = refs/heads/main ] || { echo "::error::writes need refs/heads/main, got $GITHUB_REF"; exit 1; }'
WORK=$(mktemp -d "${TMPDIR:-/tmp}/test-release-workflow.XXXXXXXX") || exit 1
[[ -n $WORK && -d $WORK ]] || exit 1
trap 'rm -rf -- "$WORK"; fx_cleanup' EXIT

job_block() { # FILE JOB: the lines of the job
  awk -v j="$2" '$0 == "  " j ":" { on = 1; next } on && /^  [A-Za-z_-]+:$/ { exit } on && /^[^ ]/ { exit } on { print }' "$1"
}
perms_of() { # FILE JOB: the permission lines of the job, normalized
  job_block "$1" "$2" | awk '/^    permissions:$/ { on = 1; next } on && /^      [a-z-]+: / { sub(/^ +/, ""); print; next } on { exit }' | tr '\n' ';'
}
steps_of() { # FILE JOB: name/uses/run/id/if of every step (and the line after `run: |`), normalized
  job_block "$1" "$2" | awk '
    /^      - / || /^        [a-z-]+:/ {
      line = $0
      sub(/^ +(- )?/, "", line)
      if (line ~ /^(name|uses|run|id|if): /) print line
      if (line == "run: |") { getline nxt; sub(/^ +/, "", nxt); print nxt }
    }'
}
expect_steps() { # the expected steps_of text of the jobs
  case $1 in
    preview)
      printf '%s\n' "uses: actions/checkout@$SHA_CHECKOUT # v4.4.0" 'name: Preview the release' 'run: scripts/release/ci/release.sh --dry-run' \
        'name: Preview the bump PR' 'if: ${{ !cancelled() }}' 'run: scripts/release/ci/bump-pr.sh --dry-run' \
        'name: Preview the run tag prune' 'if: ${{ !cancelled() }}' 'run: scripts/release/ci/prune-runs.sh --dry-run'
      ;;
    release)
      printf '%s\n' 'name: Require refs/heads/main' 'run: |' "$G" "uses: actions/checkout@$SHA_CHECKOUT # v4.4.0" \
        'name: Publish the release' 'run: scripts/release/ci/release.sh'
      ;;
    bump)
      printf '%s\n' 'name: Require refs/heads/main' 'run: |' "$G" "uses: actions/checkout@$SHA_CHECKOUT # v4.4.0" \
        'id: app-token' "uses: actions/create-github-app-token@$SHA_TOKEN # v3.5.0" \
        'name: Open the bump PR' 'run: scripts/release/ci/bump-pr.sh'
      ;;
    prune)
      printf '%s\n' 'name: Require refs/heads/main' 'run: |' "$G" "uses: actions/checkout@$SHA_CHECKOUT # v4.4.0" \
        'name: Prune old run tags' 'run: scripts/release/ci/prune-runs.sh'
      ;;
  esac
}

# Prints one line per violated rule of W1-W7 for the workflow file $1 (nothing when it is right).
check_wf() {
  local f=$1 j t
  [[ $(awk '/^on:$/ { on = 1; next } on && /^[^ ]/ { exit } on && /^  [a-z_]+:$/ { print $1 }' "$f" | tr '\n' ' ') == 'schedule: workflow_dispatch: ' ]] || echo 'W1 the triggers are not exactly schedule and workflow_dispatch'
  grep -qxF "    - cron: '0 0 * * 1'" "$f" || echo 'W1 the cron is not Monday 00:00 UTC'
  [[ $(awk '/^      dry_run:$/ { on = 1; next } on && /^      [a-z_]+:/ { exit } on { sub(/^ +/, ""); print }' "$f" | grep -E '^(type|default):' | tr '\n' ' ') == 'type: boolean default: true ' ]] || echo 'W1 dry_run is not a boolean that defaults to true'
  [[ $(grep -c '^permissions: {}$' "$f") == 1 ]] || echo 'W2 the top-level permissions are not {}'
  grep -qxF '  group: release' "$f" && grep -qxF '  cancel-in-progress: false' "$f" || echo 'W2 concurrency'
  for j in preview release bump prune; do
    [[ $(job_block "$f" "$j" | grep -cE '^    (runs-on: ubuntu-latest|timeout-minutes: 10)$') == 2 ]] || echo "W2 $j: runner or timeout"
    [[ $(perms_of "$f" "$j") != '' ]] || echo "W2 $j: no permissions of its own"
    [[ $(steps_of "$f" "$j") == "$(expect_steps "$j")" ]] || echo "W3 $j: the steps differ from the design"
  done
  [[ $(perms_of "$f" preview) == 'contents: read;checks: read;pull-requests: read;' ]] || echo 'W3 preview permissions'
  [[ $(perms_of "$f" release) == 'contents: write;checks: read;' ]] || echo 'W3 release permissions'
  [[ $(perms_of "$f" bump) == 'contents: read;' ]] || echo 'W3 bump permissions'
  [[ $(perms_of "$f" prune) == 'contents: write;' ]] || echo 'W3 prune permissions'
  t="if: \${{ !($W) }}"
  [[ $(job_block "$f" preview | grep -E '^    if: ') == "    $t" ]] || echo 'W3 preview condition'
  for j in release bump prune; do
    [[ $(job_block "$f" "$j" | grep -E '^    if: ') == "    if: \${{ $W }}" ]] || echo "W3 $j condition"
  done
  [[ $(job_block "$f" release | grep -c '^    needs:') == 0 && $(job_block "$f" prune | grep -c '^    needs:') == 0 && $(job_block "$f" preview | grep -c '^    needs:') == 0 ]] || echo 'W3 only bump needs a job'
  [[ $(job_block "$f" bump | grep '^    needs:') == '    needs: release' ]] || echo 'W3 bump needs release'
  # W4: the App credentials exist only in the token step; its output only in the env of the bump step.
  [[ $(grep -c 'secrets\.' "$f") == 1 && $(grep -c 'vars\.RELEASE_APP_' "$f") == 1 ]] || echo 'W4 secrets or vars used more than once'
  [[ $(job_block "$f" bump | awk '/^      - id: app-token$/ { on = 1; next } on && /^      - / { exit } on' | grep -cE 'secrets\.|vars\.RELEASE_APP_') == 2 ]] || echo 'W4 secrets and vars are not in the token step'
  [[ $(grep -c 'steps\.app-token\.outputs\.token' "$f") == 1 ]] || echo 'W4 the token output is used more than once'
  [[ $(job_block "$f" bump | grep -B1 -A1 'steps\.app-token\.outputs\.token' | tr '\n' '|') == '        env:|          GH_TOKEN: ${{ steps.app-token.outputs.token }}|        run: scripts/release/ci/bump-pr.sh|' ]] || echo 'W4 the token is not only the env of the bump step'
  [[ $(job_block "$f" bump | grep -c '^    env:') == 0 ]] || echo 'W4 the bump job has a job-level env'
  # W5: every action is pinned by its commit.
  [[ $(grep -c 'uses: ' "$f") == $(grep -cE 'uses: [A-Za-z0-9_./-]+@[0-9a-f]{40} # v[0-9.]+$' "$f") ]] || echo 'W5 an action is not pinned by SHA'
  # W6: the preview job can only read.
  job_block "$f" preview | grep -qE 'write|secrets|app-token' && echo 'W6 the preview job can write or uses the App'
  [[ $(job_block "$f" preview | grep -c 'run: scripts/release/ci/.*--dry-run$') == 3 ]] || echo 'W6 the preview does not run the three scripts with --dry-run'
  # W7
  grep -qE 'continue-on-error|FAKE_NOW' "$f" && echo 'W7 continue-on-error or FAKE_NOW'
  awk '/^on:$/ { on = 1; next } on && /^[^ ]/ { exit } on' "$f" | grep -qE '^  (push|pull_request|release|pull_request_target):|^      tags:' && echo 'W7 a forbidden trigger'
  return 0
}

# ---- W1-W7: the workflow
res=$(check_wf "$wf")
eq 'W1-W7 the workflow is as designed' "$res" ''

# ---- W8: a workflow that is changed in a way that matters fails the check
mutant() { # <description> <sed/awk program applied by the function named $2>; the check must find a problem
  local desc=$1 how=$2 f=$WORK/mutant.yml
  cp "$wf" "$f"
  "$how" "$f"
  cmp -s "$wf" "$f" && fail "W8 [$desc]: the mutation changed nothing"
  [[ -n $(check_wf "$f") ]] || fail "W8 [$desc]: the check did not notice"
}
m_perms() { sed -i '/^permissions: {}$/d' "$1"; }
m_cancel() { sed -i 's/cancel-in-progress: false/cancel-in-progress: true/' "$1"; }
m_condition() { sed -i 's/inputs.dry_run == false/inputs.dry_run == true/' "$1"; }
m_unpin() { sed -i "s/@$SHA_TOKEN # v3.5.0/@v3/" "$1"; }
m_needs() { sed -i '/^    needs: release$/d' "$1"; }
m_preview_write() { sed -i '0,/      pull-requests: read/s//      pull-requests: write/' "$1"; }
m_continue() { sed -i '0,/runs-on: ubuntu-latest/s//runs-on: ubuntu-latest\n    continue-on-error: true/' "$1"; }
m_g_gone() { awk '/^      - name: Require refs\/heads\/main$/ && !done { skip = 3; done = 1 } skip > 0 { skip--; next } { print }' "$1" >"$1.new" && mv "$1.new" "$1"; }
m_g_late() { # the guard of the bump job moves behind the token step
  awk '
    /^      - name: Require refs\/heads\/main$/ { n++ }
    n == 2 && /^      - name: Require refs\/heads\/main$/ { skip = 3 }
    skip > 0 { skip--; next }
    /^      - name: Open the bump PR$/ { print "      - name: Require refs/heads/main\n        run: |\n          " g }
    { print }' g="$G" "$1" >"$1.new" && mv "$1.new" "$1"
}
m_job_env() { sed -i 's/^    needs: release$/    needs: release\n    env:\n      GH_TOKEN: ${{ steps.app-token.outputs.token }}/' "$1"; }
m_token_leak() { printf '      - name: leak\n        run: echo "${{ steps.app-token.outputs.token }}"\n' >>"$1"; }
m_g_glob() { sed -i '0,/= refs\/heads\/main \]/s//= refs\/heads\/[Mm]ain ]/' "$1"; }
mutant 'no top-level permissions' m_perms
mutant 'cancel-in-progress' m_cancel
mutant 'the write condition' m_condition
mutant 'an unpinned action' m_unpin
mutant 'bump without needs' m_needs
mutant 'preview can write' m_preview_write
mutant 'continue-on-error' m_continue
mutant 'the guard G is gone' m_g_gone
mutant 'the guard G is behind the token' m_g_late
mutant 'the token as a job env' m_job_env
mutant 'the token output in another step' m_token_leak
mutant 'a case-insensitive guard' m_g_glob

# ---- W9: the guard G, as the shell runs it
for j in release bump prune; do
  g=$(job_block "$wf" "$j" | awk '/^      - name: Require refs\/heads\/main$/ { on = 1; next } on && /^        run: \|$/ { getline; sub(/^ +/, ""); print; exit }')
  eq "W9 $j: the first step is the guard" "$g" "$G"
  GITHUB_REF=refs/heads/main bash -c "$g" >/dev/null 2>&1
  eq "W9 $j: refs/heads/main passes" "$?" 0
  for ref in refs/heads/Main refs/heads/MAIN refs/heads/main-x refs/tags/main refs/heads/main/x ''; do
    if GITHUB_REF=$ref bash -c "$g" >/dev/null 2>&1; then fail "W9 $j: [$ref] passes"; fi
  done
done

# ---- X: what the CI scripts never do (static)
ci=$FX_ROOT/scripts/release/ci
for s in ci-lib release bump-pr prune-runs; do [[ -f $ci/$s.sh ]] || fail "X $s.sh is missing"; done
eq 'X only the three U2 scripts sit directly in scripts/release/' "$(cd "$FX_ROOT/scripts/release" && printf '%s ' *.sh)" 'build-and-tag.sh lib.sh mark-candidate.sh '
eq 'X the CI directory holds exactly the four scripts' "$(cd "$ci" && printf '%s ' *)" 'bump-pr.sh ci-lib.sh prune-runs.sh release.sh '
code=$(cat "$ci"/*.sh | grep -v '^[[:space:]]*#')
for pat in '-X DELETE' '-X PATCH' '-X PUT' '--method' 'gh release edit' 'gh release delete' 'gh release upload' 'gh pr merge' 'gh pr close' 'gh pr edit' \
  'gh pr comment' '+refs' '--target' '--draft' 'git tag' '--no-verify' 'update-ref' 'push --delete' 'push -d' 'git branch -' 'git checkout' 'git switch' 'git reset' 'git clean'; do
  lacks "X [$pat]" "$code" "$pat"
done
eq 'X git push appears once, in prune-runs.sh' "$(grep -v '^[[:space:]]*#' "$ci/prune-runs.sh" | grep -c 'git push')" 1
eq 'X git push appears nowhere else' "$(grep -v '^[[:space:]]*#' "$ci/release.sh" "$ci/bump-pr.sh" "$ci/ci-lib.sh" | grep -c 'git push')" 0
eq 'X the push has the one allowed form' "$(grep 'git push' <<<"$code")" 'git push --no-follow-tags "${lease[@]}" origin "${del[@]}" >&2'
eq 'X the leases name a run tag and its verified object' "$(grep -c 'lease+=("--force-with-lease=refs/tags/run/${sha\[i\]}:${oid\[i\]}")' "$ci/prune-runs.sh")" 1
eq 'X the refspecs delete a run tag' "$(grep -c 'del+=(":refs/tags/run/${sha\[i\]}")' "$ci/prune-runs.sh")" 1
rest=${code//--force-with-lease=refs\/tags\/run\//}
lacks 'X --force only as the lease' "$rest" '--force'
eq 'X a gh release is only created' "$(grep -c 'gh release' <<<"$code")" 1
eq 'X the only POSTs: the tag, the branch' "$(grep -c 'gh api -X POST' <<<"$code")" 2
# ci-lib.sh uses the functions of lib.sh and defines none of them again.
bad=''
for fn in $(grep -oE '^[a-z_]+\(\)' "$FX_ROOT/scripts/release/lib.sh" | tr -d '()'); do
  grep -qE "^$fn\(\)" "$ci/ci-lib.sh" && bad+=" $fn"
done
eq 'X ci-lib.sh does not define a function of lib.sh' "$bad" ''
eq 'X ci-lib.sh sources lib.sh instead of copying it' "$(grep -c 'source "\$_ci_dir/../lib.sh"' "$ci/ci-lib.sh")" 1
for s in release bump-pr prune-runs; do
  eq "X $s.sh sources ci-lib.sh" "$(grep -c 'source "\$here/ci-lib.sh"' "$ci/$s.sh")" 1
done

# ---- Z: a dry run of the three scripts writes nothing to the remote
fxc_init
trap 'rm -rf -- "$WORK"; fx_cleanup' EXIT
fxc_reset
fxc_pub 2026.12.1 "$FX_FIRST"
fxc_candidate
fx_plant "run/$FX_S" "$FX_S" "$(fx_run_msg "$FX_S" "$(fx_ts $((FX_NOW - 60 * 86400)))")" "$((FX_NOW - 60 * 86400))"
: >"$FX_CALLS"
before=$(fxc_snapshot)
main_before=$(fxc_remote_main)
fx_script ci/release.sh --dry-run
eq 'Z release rc' "$rc" 0
has 'Z release' "$out" 'result would-publish'
fx_script ci/bump-pr.sh --dry-run
eq 'Z bump rc' "$rc" 0
has 'Z bump' "$out" 'result would-open release/bump-2026.12.1'
fx_script ci/prune-runs.sh --dry-run
eq 'Z prune rc' "$rc" 0
eq 'Z prune' "$out" 'result would-delete 1'
eq 'Z no write was made' "$(fxc_writes)" 0
eq 'Z the remote (refs, Releases, PRs) is unchanged' "$(fxc_snapshot)" "$before"
eq 'Z main of the remote is unchanged' "$(fxc_remote_main)" "$main_before"

finish
