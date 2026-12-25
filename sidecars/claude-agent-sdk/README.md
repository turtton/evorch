# Claude Agent SDK bridge (ADR 0048)

Resident Node bridge that keeps one `query()` per evorch run. It is started only by
`crates/providers/src/provider/claude_agent_sdk/` inside the product bwrap boundary
(`crates/sandbox/src/inference.rs`); nothing selects it by default (native stays the
default until ADR 0048 stage 3).

- `bridge.mjs` — entry point: hello/start/ready handshake, turns, held MCP calls, forced CLI kill.
- `frames.mjs` / `mcp.mjs` — length-prefixed JSON frames; the single `evorch` MCP server.
- `isolation.mjs` / `egress-forwarder.mjs` — startup self-check (no IPv4 route, direct IPv4/IPv6 connects fail with ENETUNREACH) and the loopback forwarder to the host's restricted relay.
- `pin.json`, `package.json`, `package-lock.json` — Node, SDK and Claude Code as one unit. The Nix package `claude-agent-sdk-bridge` (`flake.nix`) unpacks the locked tarballs, verifies the SDK and CLI hashes, and writes `bundle.json` (schema 2: a glibc loader and library path on Linux, the `security` stand-in and no loader on aarch64-darwin). Each platform entry of `pin.json` has a `status`: the bridge builds for `candidate` and `verified` entries, but `evorch` and `evorch-core` embed it only for a `verified` one (ADR 0053 D1; both entries are `verified`, aarch64-darwin since ADR 0053 step 6). No `npx`, run-time download, auto-update or `PATH` lookup.
- `security-standin/` — the `security` stand-in of ADR 0053 (macOS only; built into the aarch64-darwin bundle as `standin/security`): answers "item not found" to keychain reads and refuses everything else, so the pinned CLI keeps its credentials in the store's file. Its storage gate is in `GATE.md`.
- `GATE.md` — evidence (1A-i, 1A-ii/iii, and 1C: the authentication surface of the pinned CLI and the live launch) of the PR 1A-i gate and the product re-verification. `offline-gate.*` are the 1A-i tests.

Update procedure: change the version in `package.json`, regenerate the lock (`npm install --package-lock-only`), update `pin.json` hashes (each platform), rebuild, rerun the tests in `GATE.md`; a darwin entry goes back to `candidate` until its gates pass again.
