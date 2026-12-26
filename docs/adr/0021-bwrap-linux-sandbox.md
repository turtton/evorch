# ADR 0021: Adopt bubblewrap (bwrap) as the first Linux v0.1 sandbox implementation

## Status

Accepted (2026-08-30).

Amended on 2026-12-26: in `yolo`, every agent `shell` command runs on the host, without the sandbox ([ADR 0055](0055-yolo-without-sandbox-and-destination-checks.md)).

## Context

[ADR 0008](0008-threat-model-phased-adoption.md) required a sandbox with a two-layer split
(sandbox and approval), credential isolation, and network egress denied by default for v0.1. The
choice between Landlock and bubblewrap for the first Linux implementation was still open. The choice
sets the isolation base that later slices depend on.

## Decision

Use bubblewrap (bwrap) as the first Linux sandbox. Landlock is rejected.

- **Network.** bwrap can deny egress with a network namespace, which Landlock cannot. Landlock
  protects the filesystem only.
- **Rootless.** It runs without root, given user namespaces.
- **Fail-closed.** If bwrap is missing or its check fails, dangerous tools do not run. There is no
  unisolated fallback path.

Two layers:

- The approval layer decides whether a tool call may run. A read-only call is allowed automatically;
  other calls ask. A timeout, a missing gate, or a "never" mode all deny.
- The isolation layer is the only way shell and git-diff processes start. There is no unwrapped
  spawn path. The direct sandbox exists only as an explicit opt-out.
- Tests show that a call that passes approval still cannot run without isolation.

Credentials:

- The keychain is preferred. It is behind a feature gate and off by default. Otherwise a 0600 file is
  used.
- Child processes receive an allowlist of environment variables, not the parent environment. Credentials
  are not injected into agents, child processes, or the environment, by construction.

Network egress is denied by default, because bwrap's network namespace is all-or-nothing. Per-endpoint
allowlists need a proxy and are outside v0.1. Applying an allowlist to provider endpoints is open work.

The sandbox is a platform trait. macOS and Windows implementations can be added later (ADR 0009).

## Rejected alternatives

- Landlock. It cannot deny network egress.

## Consequences

- The v0.1 security boundary (two-layer approval, credential isolation, egress denial) is enforced in
  code. Without bwrap, dangerous tools cannot run.
- Per-endpoint allowlisting of provider endpoints is not enforced in v0.1. It is open work for the
  routing and profile slice.
- Seatbelt and ConPTY differ in how egress denial works, so those platforms must be checked again
  when implemented.
