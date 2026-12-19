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
# The file is compared byte for byte (cmp), so a missing newline cannot hide.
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
  local want_env="$work/$name.want-env" got_calls
  if [ "$want_push" = - ]; then
    : > "$want_env"
  else
    printf 'ATTIC_PUSH_CACHE=%s\n' "$want_push" > "$want_env"
  fi
  got_calls=$(paste -sd'|' "$CALLS")
  if cmp -s "$env_file" "$want_env" && [ "$got_calls" = "$want_calls" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: env '$(cat "$env_file")' (want '$(cat "$want_env")'), calls '$got_calls' (want '$want_calls')"
    failures=$((failures + 1))
  fi
}

url=https://attic.taile2777.ts.net
login="login --set-default home $url"
pr=(EVENT_NAME=pull_request SAME_REPO=true)

# --- push to main: ATTIC_TOKEN, reads and pushes `evorch`. ATTIC_PR_CACHE (a
# variable the script no longer reads) changes nothing.
run_case main-push evorch \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token
run_case main-ignores-pr-cache-variable evorch \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token ATTIC_PR_CACHE=evorch-pr

# --- same-repository pull request with ATTIC_PR_TOKEN: pushes `evorch`, never
# uses ATTIC_TOKEN
run_case pr-with-pr-token evorch \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-ignores-pr-cache-variable evorch \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=evorch-pr
run_case pr-pr-cache-variable-is-evorch evorch \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token ATTIC_PR_CACHE=evorch

# --- no PR token (a same-repository PR without the secret) or a fork: no token,
# reads `evorch`, pushes nothing
run_case pr-without-pr-token "" \
  "$login |use evorch" \
  "${pr[@]}" ATTIC_TOKEN=main-token
run_case pr-fork "" \
  "$login |use evorch" \
  EVENT_NAME=pull_request SAME_REPO=false
run_case pr-fork-with-tokens "" \
  "$login |use evorch" \
  EVENT_NAME=pull_request SAME_REPO=false ATTIC_TOKEN=main-token ATTIC_PR_TOKEN=pr-token
run_case pr-same-repo-unset "" \
  "$login |use evorch" \
  EVENT_NAME=pull_request ATTIC_PR_TOKEN=pr-token

# --- the cache itself must be usable: its failure fails the job and nothing is
# exported
run_case main-evorch-unusable - \
  "$login main-token|use evorch" \
  EVENT_NAME=push ATTIC_TOKEN=main-token FAIL_USE="use evorch"
run_case pr-evorch-unusable - \
  "$login pr-token|use evorch" \
  "${pr[@]}" ATTIC_PR_TOKEN=pr-token FAIL_USE="use evorch"

# A pull request must never see ATTIC_TOKEN, and without a PR token (or from a
# fork) it must not push.
for f in "$work"/pr-*.calls; do
  name=$(basename "$f" .calls)
  if grep -q 'main-token' "$f"; then
    echo "FAIL $name: a pull request used ATTIC_TOKEN"
    failures=$((failures + 1))
  fi
  case $name in
    pr-with-pr-token | pr-ignores-pr-cache-variable | pr-pr-cache-variable-is-evorch | pr-evorch-unusable) ;;
    *)
      if grep -qx 'ATTIC_PUSH_CACHE=evorch' "$work/$name.env"; then
        echo "FAIL $name: a pull request without a PR token would push"
        failures=$((failures + 1))
      fi
      ;;
  esac
done

# No run touches anything but login and `use evorch`, and none warns.
for f in "$work"/*.calls; do
  name=$(basename "$f" .calls)
  if grep -v '^login ' "$f" | grep -qvx 'use evorch'; then
    echo "FAIL $name: touched something other than the cache evorch"
    failures=$((failures + 1))
  fi
  if grep -q '^::warning::' "$work/$name.out"; then
    echo "FAIL $name: unexpected ::warning::"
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
