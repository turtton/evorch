# Shared by the evorch-pod-* scripts. nix/pod-image.nix concatenates this file
# in front of each script, so it has no shebang and is shellchecked with them.

# Where the image keeps what the seed needs, and where the verified marker of
# the current image generation lives on the /nix volume.
pod_etc="${EVORCH_POD_ETC:-/etc/evorch-pod}"
pod_verified_dir="${EVORCH_POD_VERIFIED_DIR:-/nix/var/evorch/verified}"
pod_state_dir="${EVORCH_POD_STATE_DIR:-$HOME/.local/state/evorch-pod}"
# Held shared by every evorch-pod-cli call and exclusively, briefly, before the
# core starts: a CLI call never runs alongside the core's start-up.
pod_cli_lock="$pod_state_dir/cli.lock"
export pod_cli_lock

# Nothing runs from a /nix volume whose store of this image generation was not
# verified by evorch-pod-seed. The marker is never created by hand.
pod_gate() {
  local generation
  generation="$(cat "$pod_etc/generation")"
  if [[ ! -f "$pod_verified_dir/$generation" ]]; then
    echo "$(basename "$0"): the /nix volume has no verified store for image generation $generation; run the nix-seed init container again" >&2
    exit 1
  fi
}
