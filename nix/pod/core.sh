# The `core` container: the one evorch core of this pod, started directly (never
# by a client), with its Web UI on loopback only.
pod_gate

# A CLI call that began just before the core died may still be running; wait for
# it to finish rather than start next to it. The lock is not held across exec.
mkdir -p "$pod_state_dir"
exec 9>> "$pod_cli_lock"
flock -x -w 120 9 || echo "evorch-pod-core: a CLI call still holds $pod_cli_lock; starting anyway" >&2
exec 9>&-

# The IPC socket's parent must be a private directory of this user.
install -d -m 0700 "$XDG_RUNTIME_DIR"
if [[ "$(stat -c '%a %u' "$XDG_RUNTIME_DIR")" != "700 $(id -u)" ]]; then
  echo "evorch-pod-core: $XDG_RUNTIME_DIR must be mode 700 and owned by uid $(id -u)" >&2
  exit 1
fi

cd "$HOME/src/evorch"
exec "${EVORCH_POD_CORE:?}" --config-dir "$HOME/.config/evorch" --web --foreground
