# The `core` container: the one evorch core of this pod, started directly (never
# by a client), with its Web UI on loopback only.
pod_gate

# The IPC socket's parent must be a private directory of this user.
install -d -m 0700 "$XDG_RUNTIME_DIR"
if [[ "$(stat -c '%a %u' "$XDG_RUNTIME_DIR")" != "700 $(id -u)" ]]; then
  echo "evorch-pod-core: $XDG_RUNTIME_DIR must be mode 700 and owned by uid $(id -u)" >&2
  exit 1
fi

cd "$HOME/src/evorch"
# The core runs under an init. In a container the core would be PID 1, and nothing
# else reaps the orphans that a session of the Agent SDK backend leaves (bwrap
# outlives its parent): they stay zombies, and a clean stop did not finish while
# such a zombie existed (docs/dev/cluster-pod.md).
exec "${EVORCH_POD_INIT:?}" -g -- "${EVORCH_POD_CORE:?}" --config-dir "$HOME/.config/evorch" --web --foreground
