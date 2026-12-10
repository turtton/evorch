#!/usr/bin/env bash
# Tests for what scripts/check-dylint.sh shares between runs and what it does not
# (docs/dev/dylint.md, "Why it is isolated"): two runs with one pin, from two
# worktrees, must not read or truncate each other's JSON, and only the shared
# bootstrap assets are built under a lock.
#
# No compiler is involved: the toolchain is a stub that only names its host, and
# the commands used are the script's test hooks (`run-dir`, `lock-probe`).
set -euo pipefail
cd "$(dirname "$0")/../.."
script="$PWD/scripts/check-dylint.sh"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/toolchain/bin"
printf '#!/usr/bin/env bash\necho "host: x86_64-unknown-linux-gnu"\n' > "$work/toolchain/bin/rustc"
chmod +x "$work/toolchain/bin/rustc"

export EVORCH_DYLINT_TOOLCHAIN_DIR="$work/toolchain" EVORCH_DYLINT_HOME="$work/home"
unset EVORCH_DYLINT_KEEP_OUT
fails=0
check() { # <name> <command...>
  local name=$1
  shift
  if "$@"; then echo "ok: $name"; else echo "FAIL: $name" >&2; fails=$((fails + 1)); fi
}

# --- a run writes to a directory of its own ----------------------------------
dir_a=$(EVORCH_DYLINT_KEEP_OUT=1 "$script" run-dir)
echo "result of run A" > "$dir_a/dylint.json"
dir_b=$(EVORCH_DYLINT_KEEP_OUT=1 "$script" run-dir)
echo "result of run B" > "$dir_b/dylint.json"
check "two runs of one pin get different directories" test "$dir_a" != "$dir_b"
check "the second run did not truncate the first run's JSON" test "$(cat "$dir_a/dylint.json")" = "result of run A"
check "both are below the pin's runs directory" test "$(dirname "$dir_a")" = "$(dirname "$dir_b")"
check "a run directory is not the pin's shared output" test "$(basename "$dir_a")" != out

dir_c=$("$script" run-dir)
check "a run removes its directory when it ends" test ! -e "$dir_c"
check "a run keeps another run's directory" test -e "$dir_a/dylint.json"

# --- only the shared assets are locked ---------------------------------------
check "an unheld lock is acquired" "$script" lock-probe try

mkfifo "$work/ready" "$work/release"
"$script" lock-probe hold "$work/ready" "$work/release" &
holder=$!
read -r _ < "$work/ready"   # the holder says it has the lock
busy=0
"$script" lock-probe try > "$work/probe.out" 2>&1 || busy=$?
check "a held lock is not taken by another run" test "$busy" -eq 1
check "the other run is told it is busy" grep -qx busy "$work/probe.out"
check "a run directory does not need the lock" test -n "$("$script" run-dir)"
echo go > "$work/release"
wait "$holder"
check "the lock is released when its holder ends" "$script" lock-probe try

# A holder that died without releasing leaves a lock that names a dead process.
pin_home=$(dirname "$dir_a")/..
true &
dead=$!
wait "$dead"
mkdir "$pin_home/bootstrap.lock"
echo "$dead" > "$pin_home/bootstrap.lock/pid"
check "a lock whose owner is gone is taken over" "$script" lock-probe try

if [[ "$fails" -ne 0 ]]; then
  echo "$fails check-dylint run test(s) failed" >&2
  exit 1
fi
echo "all check-dylint run tests passed"
