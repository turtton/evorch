# The command line client of the core of this pod. It is a copy of `evorch`
# whose neighbouring evorch-core is a stub: when no core answers, the client
# fails instead of starting a second core. A CLI call never starts a core, so
# a call that runs while the core is not up is refused here, before the client
# looks at the configuration's launch lock or crash ledger.
pod_gate
if ! curl -fsS --max-time 3 "${EVORCH_POD_WEB:-http://127.0.0.1:7878}/api/v1/health" > /dev/null 2>&1; then
  echo "evorch-pod-cli: the core of this pod is not ready; it is started by the StatefulSet, not by this command" >&2
  exit 1
fi
mkdir -p "$pod_state_dir"
exec 8>> "$pod_cli_lock"
flock -s 8
# fd 8 stays open in the client, so the core's start waits for this call.
exec "${EVORCH_POD_CLIENT:?}" "$@"
