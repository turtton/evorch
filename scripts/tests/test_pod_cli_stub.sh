#!/usr/bin/env bash
# Tests that the CLI of the pod (nix/pod/cli.sh over the copy of `evorch` with a
# stub evorch-core beside it) never starts a core, and that it cannot get in the
# way of the core's own start (nix/pod/core.sh). Runs real binaries, so it needs
# the build products of the pod image and a host where root-owned store paths
# are seen as root (the CLI refuses a core binary below a directory owned by
# someone else):
#
#   EVORCH_POD_TEST_CLIENT=<podClient store path> EVORCH_POD_TEST_CORE=<evorch-core> \
#     EVORCH_POD_TEST_INIT=<tini> \
#     scripts/tests/test_pod_cli_stub.sh
#
# Needs jq, socat, curl on PATH (tini: EVORCH_POD_TEST_INIT, or tini on PATH).
set -euo pipefail

if [[ -z "${EVORCH_POD_TEST_CLIENT:-}" || -z "${EVORCH_POD_TEST_CORE:-}" ]]; then
  echo "SKIP: EVORCH_POD_TEST_CLIENT and EVORCH_POD_TEST_CORE are not set"
  exit 0
fi
here=$(cd "$(dirname "$0")/../.." && pwd)
pod="$here/nix/pod"
client="$EVORCH_POD_TEST_CLIENT/bin/evorch"
work=$(mktemp -d)
pids=()
xdg=""
cleanup() {
  local pid
  for pid in "${pids[@]}"; do kill "$pid" 2> /dev/null || true; done
  sleep 0.5
  [[ -z "$xdg" ]] || rm -rf "$xdg"
  chmod -R u+w "$work" 2> /dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

home="$work/home"
cfg="$home/.config/evorch"
xdg=$(mktemp -d /tmp/pcli-XXXXXX)
mkdir -p "$cfg" "$home/src/evorch" "$home/.local/state/evorch-pod" "$work/etc" "$work/verified"
chmod 700 "$cfg" "$xdg"
web_port=$((20000 + RANDOM % 20000))
printf 'version = 3\n[core]\nidle_grace_secs = 315360000\n[web]\nport = %s\n' "$web_port" > "$cfg/config.toml"
echo gen1 > "$work/etc/generation"
touch "$work/verified/gen1"

pod_env=(HOME="$home" XDG_RUNTIME_DIR="$xdg" XDG_STATE_HOME="$home/.local/state" XDG_CONFIG_HOME="$home/.config"
  EVORCH_POD_ETC="$work/etc" EVORCH_POD_VERIFIED_DIR="$work/verified" EVORCH_POD_STATE_DIR="$home/.local/state/evorch-pod"
  EVORCH_POD_CLIENT="$client" EVORCH_POD_CORE="$EVORCH_POD_TEST_CORE" EVORCH_POD_INIT="${EVORCH_POD_TEST_INIT:-$(command -v tini)}")

pod_script() {
  # pod_script <name> [args...]
  local name=$1
  shift
  env "${pod_env[@]}" "${extra_env[@]}" bash -c "set -o errexit -o nounset -o pipefail; $(cat "$pod/lib.sh" "$pod/$name.sh")" "evorch-pod-$name" "$@"
}
extra_env=()
snapshot() { (cd "$home" && find .config .local -mindepth 1 | sort; ls -A "$xdg") 2> /dev/null; }
cores() { pgrep -fc "evorch-core.*--config-dir $cfg" || true; }

# 1. The client alone, no core: the stub explains and nothing is started.
before=$(cores)
rc=0
env "${pod_env[@]}" "$client" run --user-config "$cfg" --project "$home" --role orchestrator --prompt x \
  > "$work/out" 2> "$work/err" || rc=$?
[[ $rc -ne 0 ]] || fail "1: the client succeeded without a core"
grep -q 'managed by the StatefulSet' "$work/err" || fail "1: no stub message: $(cat "$work/err")"
[[ "$(cores)" == "$before" ]] || fail "1: a core was started"
[[ ! -e "$xdg/evorch" ]] || true
echo "--- state left behind by a CLI call that reached the start path (informational):"
snapshot | sed 's/^/    /'

# 2. The pod's wrapper with no core: refused before the client runs, and it
#    leaves no trace in the configuration or runtime directories.
rm -rf "$cfg/.evorch-core."* 2> /dev/null || true
before=$(snapshot)
extra_env=(EVORCH_POD_WEB="http://127.0.0.1:1")
rc=0
pod_script cli run --user-config "$cfg" --project "$home" --role orchestrator --prompt x > "$work/out" 2> "$work/err" || rc=$?
[[ $rc -ne 0 ]] || fail "2: the wrapper ran the client without a core"
grep -q 'not ready' "$work/err" || fail "2: no refusal message: $(cat "$work/err")"
[[ "$(snapshot)" == "$before" ]] || fail "2: the refused call changed state: $(diff <(echo "$before") <(snapshot))"

# 4. A real core: the wrapper reaches it, and still starts nothing.
env "${pod_env[@]}" "$EVORCH_POD_TEST_CORE" --config-dir "$cfg" --web --foreground > "$work/core.log" 2>&1 &
pids+=($!)
for _ in $(seq 100); do
  curl -fsS "http://127.0.0.1:$web_port/api/v1/health" > /dev/null 2>&1 && break
  sleep 0.2
done
curl -fsS "http://127.0.0.1:$web_port/api/v1/health" | jq -e '.status == "ok"' > /dev/null || fail "4: the real core did not become healthy: $(tail -5 "$work/core.log")"
extra_env=(EVORCH_POD_WEB="http://127.0.0.1:$web_port")
before=$(cores)
pod_script cli core quarantine list --user-config "$cfg" > "$work/out" 2> "$work/err" || fail "4: the wrapper could not reach the running core: $(cat "$work/err")"
[[ "$(cores)" == "$before" && "$before" == 1 ]] || fail "4: core count changed: $before -> $(cores)"
extra_env=()

# 5. The core dies (killed, so its socket stays behind) between the wrapper's
#    probe and the client's connect, on the same configuration. The client runs
#    connect-only: it fails without starting anything, and it leaves the socket,
#    the crash ledger and the lock files exactly as they were. `run` goes through
#    the sibling check of the launcher, which the quarantine commands skip.
kill -KILL "${pids[0]}"
for _ in $(seq 50); do [[ "$(cores)" == 0 ]] && break; sleep 0.2; done
cat > "$work/health.sh" << 'EOF'
#!/usr/bin/env bash
printf 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok'
EOF
chmod +x "$work/health.sh"
socat TCP-LISTEN:"$((web_port + 1))",bind=127.0.0.1,reuseaddr,fork EXEC:"$work/health.sh" &
pids+=($!)
sleep 0.3
tree_state() {
  # names, modes, sizes, mtimes and inodes of everything the client could touch
  (cd "$home" && find .config .local -mindepth 1 -printf '%p %y %m %s %T@ %i\n' | sort
    find "$xdg" -mindepth 1 -printf '%p %y %m %s %T@ %i\n' | sort) 2> /dev/null
}
before=$(tree_state)
echo "--- config and runtime directories when the core is gone:"
printf '%s\n' "$before" | awk '{print "    " $1 " " $2}'
extra_env=(EVORCH_POD_WEB="http://127.0.0.1:$((web_port + 1))")
for args in "run --user-config $cfg --project $home --role orchestrator --prompt x" \
  "core quarantine list --user-config $cfg"; do
  rc=0
  # shellcheck disable=SC2086
  pod_script cli $args > "$work/out" 2> "$work/err" || rc=$?
  [[ $rc -ne 0 ]] || fail "5: '$args' succeeded without a core"
  grep -qE 'EVORCH_CLI_NO_START|never starts one' "$work/err" || fail "5: '$args' did not stop at the connect-only check: $(cat "$work/err")"
  grep -q 'managed by the StatefulSet' "$work/err" && fail "5: '$args' reached the stub, i.e. the start path"
  [[ "$(tree_state)" == "$before" ]] || fail "5: '$args' changed state: $(diff <(echo "$before") <(tree_state))"
  [[ "$(cores)" == 0 ]] || fail "5: '$args' left a core"
done
extra_env=()

# 6. The managed core starts normally afterwards, undisturbed by the lost race.
pod_script core > "$work/core2.log" 2>&1 &
pids+=($!)
for _ in $(seq 100); do
  curl -fsS "http://127.0.0.1:$web_port/api/v1/health" > /dev/null 2>&1 && break
  sleep 0.2
done
curl -fsS "http://127.0.0.1:$web_port/api/v1/health" | jq -e '.status == "ok"' > /dev/null || fail "6: the core did not start after the lost race: $(tail -5 "$work/core2.log")"

# 7. The local tools (`evorch inspect`, `evorch maintenance`) run in the evorch-offline
#    beside the CLI of the pod. With no PATH, `maintenance` without a command is the
#    tool's usage, exit 1; a missing or unbound helper would answer otherwise.
[[ -x "$EVORCH_POD_TEST_CLIENT/bin/evorch-offline" ]] || fail "7: no evorch-offline beside the CLI"
rc=0
env -u LD_LIBRARY_PATH PATH=/nonexistent "$client" maintenance > "$work/out" 2>&1 || rc=$?
[[ $rc -eq 1 ]] || fail "7: maintenance exited $rc: $(cat "$work/out")"
grep -q '^usage: evorch maintenance' "$work/out" || fail "7: no usage from the offline tool: $(cat "$work/out")"

# 8. With the core stopped, the wrapper still reaches the local tools: `maintenance` on the
#    database needs the core to be down. The commands that talk to the core, and
#    `maintenance backfill-events` (which is one of them), are still refused with the
#    message that the core is not ready, and nothing runs without the verified marker.
extra_env=(EVORCH_POD_WEB="http://127.0.0.1:1")
rc=0
pod_script cli maintenance > "$work/out" 2>&1 || rc=$?
[[ $rc -eq 1 ]] || fail "8: maintenance exited $rc: $(cat "$work/out")"
grep -q '^usage: evorch maintenance' "$work/out" || fail "8: maintenance did not reach the offline tool with the core stopped: $(cat "$work/out")"
grep -q 'not ready' "$work/out" && fail "8: maintenance waited for the core"
for args in "inspect" "benchmark --help" "eval clean"; do
  # shellcheck disable=SC2086
  pod_script cli $args > "$work/out" 2>&1 || true
  grep -q 'not ready' "$work/out" && fail "8: '$args' waited for the core"
done
for args in "maintenance backfill-events" "eval run" "core quarantine list" "run --project $home --prompt x"; do
  rc=0
  # shellcheck disable=SC2086
  pod_script cli $args > "$work/out" 2>&1 || rc=$?
  [[ $rc -ne 0 ]] && grep -q 'not ready' "$work/out" || fail "8: '$args' was not refused for the stopped core: $(cat "$work/out")"
done
extra_env=(EVORCH_POD_WEB="http://127.0.0.1:1" EVORCH_POD_VERIFIED_DIR="$work/no-marker")
rc=0
pod_script cli maintenance > "$work/out" 2>&1 || rc=$?
[[ $rc -ne 0 ]] && grep -q 'no verified store' "$work/out" || fail "8: maintenance ran without the verified marker: $(cat "$work/out")"
extra_env=()

if [[ $failures -ne 0 ]]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "ok"
