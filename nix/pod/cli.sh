# The command line client of the core of this pod. It is a copy of `evorch`
# whose neighbouring evorch-core is a stub, and it runs in connect-only mode
# (EVORCH_CLI_NO_START): when no core answers it fails, and it takes no launch
# lock, reads or writes no crash ledger and removes no socket, so it can never
# start a core or get in the way of the StatefulSet starting one. The health
# probe below only gives a clearer message before the client looks at anything.
pod_gate

# The local tools run in evorch-offline and never talk to the core (the same split as
# `route()` in crates/evorch/src/cli/mod.rs). Some of them need the core to be stopped
# (`maintenance` on the database), so they must not wait for it to be ready.
local_tool=false
case "${1:-}" in
  inspect | benchmark) local_tool=true ;;
  maintenance) if [[ "${2:-}" != backfill-events ]]; then local_tool=true; fi ;;
  eval) if [[ "${2:-}" == clean ]]; then local_tool=true; fi ;;
  *) ;;
esac

if [[ "$local_tool" == false ]] && ! curl -fsS --max-time 3 "${EVORCH_POD_WEB:-http://127.0.0.1:7878}/api/v1/health" > /dev/null 2>&1; then
  echo "evorch-pod-cli: the core of this pod is not ready; it is started by the StatefulSet, not by this command" >&2
  exit 1
fi
export EVORCH_CLI_NO_START=1
exec "${EVORCH_POD_CLIENT:?}" "$@"
