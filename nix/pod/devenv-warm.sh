# Init container: publish the dev shell environment of the checked-out flake to
# the shared cache, so lane shells (isolated: read-only /nix, no network) can
# use it. A failure only costs the first build of a lane; it never blocks the pod.
pod_gate
cd "$HOME/src/evorch"
if ! timeout 3600 .agents/skills/sandbox-build/scripts/with-dev-env.sh --publish; then
  echo "devenv-warm: could not publish the dev shell environment; run 'with-dev-env.sh --publish' in an unsandboxed lane shell" >&2
fi
exit 0
