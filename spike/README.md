# Windows CI feasibility spike

Never merged. The workflow is `.github/workflows/spike-windows.yml`; the evidence is its runs.

## Rounds

1. Every crate as it is on main (a88a618c). The only change is the rename of `nix/pod/aux.sh`,
   whose name Windows cannot check out.
2. The lower layers ported from `windows-support` (#1954), and what that opens above them.
3. A launch test with real processes, the CEF crate with its feature on, and the run-time
   failures of round 1 again from an LF checkout.

The ported dependencies are not on the allowlist of `scripts/check-workbench-boundaries.sh`, so
`quick-checks` of the Linux `ci` workflow is red here.

## Ported from `windows-support` (real code, not stubs)

| crate | what |
| --- | --- |
| windows-security (new) | owner-only security descriptors and token SIDs, private files, startup helpers. Trimmed to what the crates below use. |
| core-instance | named-pipe listener and client, launch and lifetime locks, instance record. No planned handoff. |
| workbench-authority | peer authentication: the SID of the pipe client's token. |
| workbench-client, test-socket-dir | the pipe instead of the socket. |
| core-launcher | launch of the core, crash budget, harness. No successor, no update. |
| renderer-ipc | `Channel`: a socket pair on Unix, a pair of pipes on Windows. |
| browser-cef | the cursor handle and the sign of a C enum. |

`workbench-authority` also gets tokio's `macros` feature: its lib does not build alone on Linux either.

## Stubs

| where | what | why |
| --- | --- | --- |
| `facade/{std,rustix,libc,tokio}` with `scripts/spike-facade.sh` | Unix names as types and signatures; every call panics. Applied in CI only, to one crate at a time, after its raw errors were recorded; `cfg(unix)` then includes Windows. | See the errors behind the missing Unix API. A pass means that it type-checks, nothing more. |
| `patches/evorch-core-1.patch` | no `process_group` for the federation relay; no peer check on the facade stream. | An inherent Unix method; the real verifier takes a pipe. |
| `patches/gui-1-ashpd.patch` | `ashpd` only on Unix. | It does not compile on Windows. |
| `patches/gui-2-stubs.patch` | replacing the core or the window, and Nix lookup, are refused. | Reach the link of `evorch-gui.exe`. |
| `patches/sdk-absent.patch` | leaves out providers' module `claude_agent_sdk`. | Count what depends on it. |
