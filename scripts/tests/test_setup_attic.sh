#!/usr/bin/env bash
# Tests for scripts/setup-attic.sh with a stub `nix` that records the attic
# client calls instead of reaching the server.
set -euo pipefail

setup=$(cd "$(dirname "$0")/.." && pwd)/setup-attic.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

mkdir "$work/bin"
cat > "$work/bin/nix" <<'STUB'
#!/usr/bin/env bash
# nix run --inputs-from . nixpkgs#attic-client -- <attic args>
shift 5
echo "$*" >> "$CALLS"
if [ "${FAIL_USE:-}" = "$*" ]; then
  exit 1
fi
STUB
chmod +x "$work/bin/nix"

# run_case <name> <expected push cache, "-" = no ATTIC_PUSH_CACHE line at all>
#   <expected calls, | separated> [VAR=value...]
# The whole GITHUB_ENV file and the real exit code are recorded, so an empty
# `ATTIC_PUSH_CACHE=` (do not push) differs from a missing line (the job failed).
run_case() {
  local name=$1 want_push=$2 want_calls=$3
  shift 3
  export CALLS="$work/$name.calls"
  : > "$CALLS"
  local env_file="$work/$name.env"
  : > "$env_file"
  local rc=0
  env -i PATH="$work/bin:$PATH" CALLS="$CALLS" GITHUB_ENV="$env_file" "$@" bash "$setup" > "$work/$name.out" 2>&1 || rc=$?
  echo "$rc" > "$work/$name.rc"
  local want_env got_env got_calls
  if [ "$want_push" = - ]; then
    want_env=
  else
    want_env="ATTIC_PUSH_CACHE=$want_push"
  fi
  got_env=$(cat "$env_file")
  got_calls=$(paste -sd'|' "$CALLS")
  if [ "$got_env" = "$want_env" ] && [ "$got_calls" = "$want_calls" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: env '$got_env' (want '$want_env'), calls '$got_calls' (want '$want_calls')"
    failures=$((failures + 1))
  fi
}

url=https://attic.taile2777.ts.net
login="login --set-default home $url"
pr=(EVENT_NAME=pull_request SAME_REPO=true)

# --- push to main: ATTIC_TOKEN, reads and pushes `evorch` only. The PR cache is
# never read on main, whatever ATTIC_PR_CACHE says.
run_case main-push evorch \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token
run_case main-ignores-pr-cache evorch \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=evorch-pr FAIL_USE="use evorch-pr"
run_case main-pr-cache-is-main evorch \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=evorch
run_case main-qualified-cache-name evorch \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=other:evorch

# --- pull requests: ATTIC_PR_TOKEN only, never ATTIC_TOKEN
run_case pr-with-pr-token evorch-pr \
  "$login pr-token|use evorch|use evorch-pr" \
  "${pr[@]}" ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-custom-cache-name other-pr \
  "$login pr-token|use evorch|use other-pr" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=other-pr
run_case pr-empty-cache-name evorch-pr \
  "$login pr-token|use evorch|use evorch-pr" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=
run_case pr-without-pr-token "" \
  "$login |use evorch" \
  "${pr[@]}" ATTIC_TOKEN=main-token
run_case pr-fork "" \
  "$login |use evorch" \
  EVENT_NAME=pull_request SAME_REPO=false
run_case pr-fork-with-tokens "" \
  "$login |use evorch" \
  EVENT_NAME=pull_request SAME_REPO=false ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-cache-missing "" \
  "$login pr-token|use evorch|use evorch-pr" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token FAIL_USE="use evorch-pr"
# ATTIC_PR_CACHE=evorch is the variable's value before the switch.
run_case pr-cache-name-is-main "" \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=evorch
run_case pr-qualified-cache-name "" \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=home:evorch
run_case pr-invalid-cache-name "" \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token "ATTIC_PR_CACHE=a b"

# --- the main cache itself must be usable: its failure fails the job and
# nothing is exported
run_case main-evorch-unusable - \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token FAIL_USE="use evorch"
run_case pr-evorch-unusable - \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token FAIL_USE="use evorch"

# A pull request must never end up pushing to the main cache, nor see ATTIC_TOKEN.
for f in "$work"/pr-*.calls; do
  name=$(basename "$f" .calls)
  if grep -qx 'ATTIC_PUSH_CACHE=evorch' "$work/$name.env"; then
    echo "FAIL $name: a pull request would push to evorch"
    failures=$((failures + 1))
  fi
  if grep -q 'main-token' "$f"; then
    echo "FAIL $name: a pull request used ATTIC_TOKEN"
    failures=$((failures + 1))
  fi
done

# main reads the main cache only: no call other than login and `use evorch`, and
# no warning (the PR cache is not even looked at).
for f in "$work"/main-*.calls; do
  name=$(basename "$f" .calls)
  case $name in main-evorch-unusable) continue ;; esac
  if grep -v '^login ' "$f" | grep -qvx 'use evorch'; then
    echo "FAIL $name: main touched something other than the main cache"
    failures=$((failures + 1))
  fi
  if grep -q '^::warning::' "$work/$name.out"; then
    echo "FAIL $name: unexpected ::warning:: on main"
    failures=$((failures + 1))
  fi
done

# A pull request whose PR cache is unusable gets a warning, never a failed job.
for name in pr-cache-missing pr-cache-name-is-main pr-qualified-cache-name pr-invalid-cache-name; do
  if ! grep -q '^::warning::' "$work/$name.out"; then
    echo "FAIL $name: no ::warning:: for the unusable PR cache"
    failures=$((failures + 1))
  fi
done

for f in "$work"/*.rc; do
  name=$(basename "$f" .rc)
  case $name in
    main-evorch-unusable | pr-evorch-unusable) want=1 ;;
    *) want=0 ;;
  esac
  if [ "$(cat "$f")" != "$want" ]; then
    echo "FAIL $name: setup-attic.sh exited $(cat "$f") (want $want)"
    failures=$((failures + 1))
  fi
done

[ "$failures" -eq 0 ] || exit 1
echo "all setup-attic cases passed"
