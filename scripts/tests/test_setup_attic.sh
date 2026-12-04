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

# run_case <name> <expected push cache> <expected calls, | separated> [VAR=value...]
run_case() {
  local name=$1 want_push=$2 want_calls=$3
  shift 3
  export CALLS="$work/$name.calls"
  : > "$CALLS"
  local env_file="$work/$name.env"
  : > "$env_file"
  env -i PATH="$work/bin:$PATH" CALLS="$CALLS" GITHUB_ENV="$env_file" "$@" bash "$setup" > "$work/$name.out" 2>&1 && echo 0 > "$work/$name.rc" || echo 1 > "$work/$name.rc"
  local got_push got_calls
  got_push=$(sed -n 's/^ATTIC_PUSH_CACHE=//p' "$env_file")
  got_calls=$(paste -sd'|' "$CALLS")
  if [ "$got_push" = "$want_push" ] && [ "$got_calls" = "$want_calls" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: push '$got_push' (want '$want_push'), calls '$got_calls' (want '$want_calls')"
    failures=$((failures + 1))
  fi
}

url=https://attic.taile2777.ts.net

run_case main-push home \
  "login --set-default home $url main-token|use home|use home-pr" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-with-pr-token home-pr \
  "login --set-default home $url pr-token|use home|use home-pr" \
  EVENT_NAME=pull_request SAME_REPO=true ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-without-pr-token "" \
  "login --set-default home $url main-token|use home|use home-pr" \
  EVENT_NAME=pull_request SAME_REPO=true ATTIC_TOKEN=main-token
run_case pr-fork "" \
  "login --set-default home $url |use home" \
  EVENT_NAME=pull_request SAME_REPO=false
run_case pr-fork-with-token "" \
  "login --set-default home $url main-token|use home|use home-pr" \
  EVENT_NAME=pull_request SAME_REPO=false ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-cache-missing "" \
  "login --set-default home $url pr-token|use home|use home-pr" \
  EVENT_NAME=pull_request SAME_REPO=true ATTIC_PR_TOKEN=pr-token FAIL_USE="use home-pr"

run_case pr-custom-cache-name evorch-pr \
  "login --set-default home $url pr-token|use home|use evorch-pr" \
  EVENT_NAME=pull_request SAME_REPO=true ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=evorch-pr
run_case pr-cache-name-is-main "" \
  "login --set-default home $url pr-token|use home" \
  EVENT_NAME=pull_request SAME_REPO=true ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=home
run_case pr-empty-cache-name home-pr \
  "login --set-default home $url pr-token|use home|use home-pr" \
  EVENT_NAME=pull_request SAME_REPO=true ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=

run_case main-pr-cache-unreadable home \
  "login --set-default home $url main-token|use home|use home-pr" \
  EVENT_NAME=push ATTIC_TOKEN=main-token FAIL_USE="use home-pr"
run_case main-pr-cache-is-main home \
  "login --set-default home $url main-token|use home" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=home
run_case main-custom-cache-name home \
  "login --set-default home $url main-token|use home|use evorch-pr" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=evorch-pr
run_case pr-fallback-pr-cache-unreadable "" \
  "login --set-default home $url main-token|use home|use home-pr" \
  EVENT_NAME=pull_request SAME_REPO=true ATTIC_TOKEN=main-token FAIL_USE="use home-pr"

# A pull request must never end up pushing to the main cache.
for name in pr-with-pr-token pr-without-pr-token pr-fork pr-fork-with-token pr-cache-missing pr-fallback-pr-cache-unreadable \
  pr-custom-cache-name pr-cache-name-is-main pr-empty-cache-name; do
  if grep -qx 'ATTIC_PUSH_CACHE=home' "$work/$name.env"; then
    echo "FAIL $name: a pull request would push to home"
    failures=$((failures + 1))
  fi
done

# A failing PR cache read is a warning, never a failed job; only the main cache
# (`attic use home`) may fail the run.
for name in main-pr-cache-unreadable pr-cache-missing pr-fallback-pr-cache-unreadable; do
  if ! grep -q '^::warning::' "$work/$name.out"; then
    echo "FAIL $name: no ::warning:: for the unreadable PR cache"
    failures=$((failures + 1))
  fi
done
for f in "$work"/*.rc; do
  if [ "$(cat "$f")" != 0 ]; then
    echo "FAIL $(basename "$f" .rc): setup-attic.sh exited non-zero"
    failures=$((failures + 1))
  fi
done

[ "$failures" -eq 0 ] || exit 1
echo "all setup-attic cases passed"
