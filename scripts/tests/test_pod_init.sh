#!/usr/bin/env bash
# Tests that nix/pod/core.sh runs the core under an init, in a PID namespace of
# its own (the pod's container: the first process is PID 1 there):
#
#   - an orphan left by the core is reaped (no zombie), where the same core as
#     PID 1 without an init leaves one (so the test sees the problem it guards);
#   - the core's exit status is the container's;
#   - a SIGTERM sent to PID 1 reaches the core (the kubelet's stop signal).
#
# The core is a stand-in script. Needs unshare with user and PID namespaces and
# a tini (EVORCH_POD_TEST_INIT, or tini on PATH).
set -euo pipefail

init=${EVORCH_POD_TEST_INIT:-$(command -v tini || true)}
if [[ -z "$init" ]]; then
  echo "SKIP: no tini (set EVORCH_POD_TEST_INIT)"
  exit 0
fi
if ! unshare --user --map-root-user --pid --fork --mount-proc true 2> /dev/null; then
  echo "SKIP: no user and PID namespaces here"
  exit 0
fi
here=$(cd "$(dirname "$0")/../.." && pwd)
pod="$here/nix/pod"
work=$(mktemp -d)
cleanup() { rm -rf "$work"; }
trap cleanup EXIT
failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

home="$work/home"
xdg="$work/xdg"
mkdir -p "$home/src/evorch" "$work/etc" "$work/verified" "$work/out"
echo gen1 > "$work/etc/generation"
touch "$work/verified/gen1"

# The stand-in core. It leaves an orphan (the parent of `sleep 0.3` exits at
# once, as bwrap's does), starts an observer that counts the zombies of the
# namespace one second later, and then becomes `sleep` (a program that reaps
# nothing, which is what PID 1 is when the core is not under an init).
cat > "$work/core-orphan" << 'EOF'
#!/usr/bin/env bash
count_zombies() {
  local n=0 line stat
  for stat in /proc/[0-9]*/stat; do
    line=$(cat "$stat" 2> /dev/null) || continue
    [[ "${line##*) }" == Z* ]] && n=$((n + 1))
  done
  echo "$n"
}
( sleep 0.3 & )
( sleep 1; count_zombies > "$OUT/zombies" ) &
exec sleep 2
EOF
cat > "$work/core-exit" << 'EOF'
#!/usr/bin/env bash
exit 7
EOF
cat > "$work/core-term" << 'EOF'
#!/usr/bin/env bash
trap 'echo term > "$OUT/term"; exit 0' TERM
( sleep 0.3; kill -TERM 1 ) &
sleep 5 &
wait
EOF
chmod +x "$work"/core-*

in_ns() { unshare --user --map-root-user --pid --fork --mount-proc --kill-child -- "$@"; }
pod_env=(HOME="$home" XDG_RUNTIME_DIR="$xdg" EVORCH_POD_ETC="$work/etc" EVORCH_POD_VERIFIED_DIR="$work/verified"
  EVORCH_POD_INIT="$init" OUT="$work/out")
pod_core() {
  # pod_core <core stand-in>: the pod's core script, as the container runs it
  in_ns env "${pod_env[@]}" EVORCH_POD_CORE="$1" \
    bash -c "set -o errexit -o nounset -o pipefail; $(cat "$pod/lib.sh" "$pod/core.sh")" evorch-pod-core
}

# 1. Under the pod's script the orphan is reaped; as PID 1 itself it stays a zombie.
rm -f "$work/out/zombies"
pod_core "$work/core-orphan" || fail "1: the core under the init failed"
[[ "$(cat "$work/out/zombies" 2> /dev/null)" == 0 ]] || fail "1: zombies under the init: '$(cat "$work/out/zombies" 2> /dev/null)'"

rm -f "$work/out/zombies"
in_ns env "${pod_env[@]}" "$work/core-orphan" || fail "1 (control): the core as PID 1 failed"
[[ "$(cat "$work/out/zombies" 2> /dev/null || echo 0)" -ge 1 ]] || fail "1 (control): the stand-in left no zombie as PID 1, so the test proves nothing"

# 2. The core's exit status is the container's.
rc=0
pod_core "$work/core-exit" || rc=$?
[[ $rc -eq 7 ]] || fail "2: exit status $rc, not 7"

# 3. A SIGTERM to PID 1 reaches the core.
rm -f "$work/out/term"
rc=0
pod_core "$work/core-term" || rc=$?
[[ -e "$work/out/term" ]] || fail "3: the core did not get SIGTERM"
[[ $rc -eq 0 ]] || fail "3: exit status $rc after SIGTERM"

# 4. The script refuses to start without an init instead of running the core as PID 1.
rc=0
in_ns env "${pod_env[@]}" EVORCH_POD_INIT= EVORCH_POD_CORE="$work/core-exit" \
  bash -c "set -o errexit -o nounset -o pipefail; $(cat "$pod/lib.sh" "$pod/core.sh")" evorch-pod-core 2> /dev/null || rc=$?
[[ $rc -ne 0 && $rc -ne 7 ]] || fail "4: the core ran without an init (status $rc)"

if [[ $failures -ne 0 ]]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "ok"
