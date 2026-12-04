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
  if env -i PATH="$work/bin:$PATH" CALLS="$CALLS" GITHUB_ENV="$env_file" "$@" bash "$setup" > "$work/$name.out" 2>&1; then
    echo 0 > "$work/$name.rc"
  else
    echo 1 > "$work/$name.rc"
  fi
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
pr=(EVENT_NAME=pull_request SAME_REPO=true)

# --- push to main: ATTIC_TOKEN, pushes to home only, reads the PR cache best effort
run_case main-push home \
  "login --set-default home $url main-token|use home|use home-pr" \
  EVENT_NAME=push ATTIC_TOKEN=main-token
run_case main-pr-cache-unreadable home \
  "login --set-default home $url main-token|use home|use home-pr" \
  EVENT_NAME=push ATTIC_TOKEN=main-token FAIL_USE="use home-pr"
run_case main-pr-cache-is-main home \
  "login --set-default home $url main-token|use home" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=home
run_case main-custom-cache-name home \
  "login --set-default home $url main-token|use home|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=evorch
run_case main-qualified-cache-name home \
  "login --set-default home $url main-token|use home" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=other:evorch

# --- pull requests: ATTIC_PR_TOKEN only, never ATTIC_TOKEN
run_case pr-with-pr-token home-pr \
  "login --set-default home $url pr-token|use home|use home-pr" \
  "${pr[@]}" ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-custom-cache-name evorch \
  "login --set-default home $url pr-token|use home|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=evorch
run_case pr-empty-cache-name home-pr \
  "login --set-default home $url pr-token|use home|use home-pr" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=
run_case pr-without-pr-token "" \
  "login --set-default home $url |use home" \
  "${pr[@]}" ATTIC_TOKEN=main-token
run_case pr-fork "" \
  "login --set-default home $url |use home" \
  EVENT_NAME=pull_request SAME_REPO=false
run_case pr-fork-with-tokens "" \
  "login --set-default home $url |use home" \
  EVENT_NAME=pull_request SAME_REPO=false ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-cache-missing "" \
  "login --set-default home $url pr-token|use home|use home-pr" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token FAIL_USE="use home-pr"
run_case pr-cache-name-is-main "" \
  "login --set-default home $url pr-token|use home" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=home
run_case pr-qualified-cache-name "" \
  "login --set-default home $url pr-token|use home" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=home:home
run_case pr-invalid-cache-name "" \
  "login --set-default home $url pr-token|use home" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token "ATTIC_PR_CACHE=a b"

# --- the main cache itself must be usable: its failure fails the job and
# nothing is exported
run_case main-home-unusable "" \
  "login --set-default home $url main-token|use home" \
  EVENT_NAME=push ATTIC_TOKEN=main-token FAIL_USE="use home"
run_case pr-home-unusable "" \
  "login --set-default home $url pr-token|use home" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token FAIL_USE="use home"

# A pull request must never end up pushing to the main cache, nor see ATTIC_TOKEN.
for name in pr-with-pr-token pr-custom-cache-name pr-empty-cache-name pr-without-pr-token \
  pr-fork pr-fork-with-tokens pr-cache-missing pr-cache-name-is-main pr-qualified-cache-name \
  pr-invalid-cache-name pr-home-unusable; do
  if grep -qx 'ATTIC_PUSH_CACHE=home' "$work/$name.env"; then
    echo "FAIL $name: a pull request would push to home"
    failures=$((failures + 1))
  fi
  if grep -q 'main-token' "$work/$name.calls"; then
    echo "FAIL $name: a pull request used ATTIC_TOKEN"
    failures=$((failures + 1))
  fi
done

# A failing PR cache read is a warning, never a failed job.
for name in main-pr-cache-unreadable pr-cache-missing main-qualified-cache-name \
  pr-qualified-cache-name pr-invalid-cache-name; do
  if ! grep -q '^::warning::' "$work/$name.out"; then
    echo "FAIL $name: no ::warning:: for the unusable PR cache"
    failures=$((failures + 1))
  fi
done
for f in "$work"/*.rc; do
  name=$(basename "$f" .rc)
  case $name in
    main-home-unusable | pr-home-unusable) want=1 ;;
    *) want=0 ;;
  esac
  if [ "$(cat "$f")" != "$want" ]; then
    echo "FAIL $name: setup-attic.sh exited $(cat "$f") (want $want)"
    failures=$((failures + 1))
  fi
done

[ "$failures" -eq 0 ] || exit 1
echo "all setup-attic cases passed"
