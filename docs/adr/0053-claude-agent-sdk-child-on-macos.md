# ADR 0053: Run the Claude Agent SDK child on macOS (Apple Silicon) under Seatbelt

## Status

**Proposed** (2026-12-22). Docs only; nothing is implemented. It extends
[ADR 0048](0048-claude-subscription-agent-sdk.md), which lists platforms other than x86_64 Linux
as out of scope, and it is step 11 of [ADR 0052](0052-macos-seatbelt-tool-sandbox.md), split out
into its own design. The owner's open questions are listed in
[Open questions for the owner](#open-questions-for-the-owner). Until they are answered and the
gate in D2 passes, a Claude subscription provider on macOS keeps refusing runs before anything
starts (ADR 0048, "Managed sign-in", item 6).

## Context

- **Packaging.** The SDK bridge is packaged for x86_64-linux only: `pin.json` has one platform,
  `claudeAgentSdkBridge` in `flake.nix` has `meta.platforms = [ "x86_64-linux" ]`, and only that
  system embeds the bundle in `evorch` and `evorch-core` (`bundledSdkEnv`). Other systems print
  `none` from `--print-claude-agent-sdk-bundle`. `package-lock.json` already holds the
  `@anthropic-ai/claude-agent-sdk-darwin-arm64` 0.3.329 tarball with its integrity, which matches
  the registry (checked 2026-12-22).
- **The Linux boundary** (`crates/sandbox/src/inference.rs`) is bwrap with user, PID, IPC, UTS and
  network namespaces: a read-only runtime closure, an empty `/work`, private tmpfs `/tmp` and
  `/home`, the run's transcript directory, the profile's credential store on live launches
  (`/session/auth`) and the relay socket. Inside, the bridge listens on its private loopback
  (`egress-forwarder.mjs`) and hands each connection to the host relay socket; the CLI reaches it
  through `HTTPS_PROXY=http://127.0.0.1:<port>`. `isolation.mjs` proves at start that the namespace
  has no route (`ENETUNREACH` for direct IPv4 and IPv6).
- **Sign-in on Linux** (ADR 0048, "Managed sign-in"): the pinned CLI keeps its OAuth credential in
  `<store>/.credentials.json`, where `<store>` is `CLAUDE_SECURESTORAGE_CONFIG_DIR`. The host
  commits a proven sign-in with one `renameat` into the profile's `store/`, binds the profile to one
  account by its `account` file, allowlists the store's entries and gates every hand-over on the
  credential file's generation (`sidecars/claude-agent-sdk/GATE.md`, "PR 1C").
- **The macOS CLI uses the login Keychain.** Its credential storage goes through the `security`
  command, not only the store directory. So the Linux model (one `renameat` into `store/`, account
  bound by file, generation gate on a file) does not carry over unless the CLI can be made to use
  its file store.
- **The Seatbelt backend** (ADR 0052) is implemented through step 10: the launcher and its
  ownership states, descriptor closing, Mach port reset, the profile compiler, Mach-O library
  visibility (step 10), the network variant (step 9) and the macOS CI job (`macos-seatbelt`).

### What the pinned macOS CLI does with credentials (checked 2026-12-22)

Method: the `claude` binary of `@anthropic-ai/claude-agent-sdk-darwin-arm64` 0.3.329 (Claude Code
2.1.329, Mach-O arm64, signed by Anthropic with the hardened runtime, SHA-256
`8c1729568b19cdadedd0a978bf692f9f279ef554c8a333c4e132b94fd8725550`, tarball integrity equal to the
lock), read statically from its embedded JavaScript, plus two offline runs on the developer's Mac.
No account, token or network was used.

1. **The file-store fallback exists.** The darwin build composes its secure storage as the
   Keychain first and the plaintext file second (`keychain-with-plaintext-fallback`, built with
   write proving). The plaintext file is `<store>/.credentials.json`, mode `0600`, `<store>` chosen
   as on Linux (`CLAUDE_SECURESTORAGE_CONFIG_DIR`, else `CLAUDE_CONFIG_DIR`). The Keychain leg runs
   `security` found **through `PATH`** (`find-generic-password`, `add-generic-password` through
   `security -i`, `delete-generic-password`, `show-keychain-info`); no credential code calls
   `/usr/bin/security` by its absolute path. There is no environment variable that turns the
   Keychain leg off.
2. **Reads fall back.** A plain read that gets no item from the Keychain reads the file. Offline
   run: a synthetic `.credentials.json` in a temporary store, `CLAUDE_CONFIG_DIR` and `HOME` in
   temporary directories, and `claude auth status` reports `loggedIn: true` both with no `security`
   on `PATH` and with a stand-in `security` that exits 44 ("item not found").
3. **Writes do not fall back when the Keychain leg cannot be read.** Token refresh, clearing a dead
   refresh token and saving account ids go through a read-modify-write (`mutate`) that first reads
   the Keychain strictly. Static reading: a `security` that cannot be started returns exit code 1
   from the CLI's process helper, which the strict read classifies as "read failed" (only 0, 44
   and 36 are known codes), and the write is skipped (`read_failed_skip_write`). So denying the
   execution of `security` alone would let a session start from the file but lose every rotated
   refresh token, and the profile would die at the next refresh. This is static reading only and is
   what D2's gate must confirm or refute.
4. **A Keychain that answers "item not found" sends writes to the file.** With exit 44 the strict
   read returns no item and the read moves to the file; a failed `add-generic-password` that is not
   a timeout, a signal or a locked Keychain (exit 36 with a known item) is not transient, so the
   write goes to the file; a delete with exit 44 counts as done. Static reading only.

The whole design below depends on points 3 and 4, so the first implementation step is the gate
that observes them on the pinned CLI (D2).

## Threat model

This section comes first so that the means below serve it.

**What the child is.** The bridge (Node) and the pinned Claude Code CLI. They run no tool: the
built-in tool set is empty, the only MCP server is the host's, and every tool call is executed by
the host outside the child with the run's own role, approval and tool sandbox (ADR 0048 §2, §4).
Model output therefore reaches the host's tool path, not code in the child.

**The adversary** is the child and everything it starts, behaving in any way its code allows: a bug
or an unexpected feature of the pinned CLI, SDK or Node (hooks, plugins, background helpers,
updaters, telemetry, macOS integrations), a hostile response from the network that exploits the
CLI, or a compromised upstream artifact that still matches the pinned hashes' provenance. As in
ADR 0052, other processes of the same user and the user are not the adversary: they already hold
the access the child would gain.

**Protected** (each item is a property the boundary must keep):

1. **The user's login Keychain**, every item in it: the user's own Claude Code login (a different
   account is common), evorch's keyring entries for other providers (service `evorch`), and
   whatever else `security` may read without a prompt. On macOS this is the most valuable target
   and the one a CLI that already shells out to `security` would reach first.
2. **Host files** outside the closure and the run's own areas: the workspace, the real home
   (`~/.claude`, SSH and cloud credentials, `~/Library`), other runs' transcripts and other
   profiles' stores.
3. **The network**: no connection except through the host relay, which allows only the official
   destinations of ADR 0048 (`api.anthropic.com:443`, plus `platform.claude.com:443` on live
   launches). This stops exfiltration elsewhere and requests to LAN and host loopback services
   (the Web adapter, which has no authentication, and the agent Chromium's DevTools port).
4. **Host services and processes**: Unix sockets (the core's control socket, the Nix daemon), Mach
   and XPC services beyond a reviewed list, Apple Events, Launch Services, the pasteboard, and
   signals or inspection of processes outside the sandbox.
5. **The profile's account binding**: a run never infers with another account's credential, and a
   credential the CLI writes lands where the host's store checks see it.

**Not protected** (accepted; stated so that it is not mistaken for a guarantee):

- **The profile's own credential.** The child must read and refresh it. A compromised CLI can send
  it to the official hosts, which is what it is for; it cannot send it anywhere else.
- **The run's own areas**: its transcript copy, config directory, private HOME, TMPDIR and work
  directory are writable by the child. A tampered transcript copy is caught only as far as the
  existing resume checks reach (binding, confirmed position, versions).
- **Descendants that leave the process group** (ADR 0052 gap 2) survive the stop and keep the
  child's access, including write access to the profile store, until they exit. See D4.
- **Timing and resource use**: no CPU budget (ADR 0052 gap 10), no limit on the official hosts'
  traffic beyond the relay's.
- **The guarantee level.** It is lower than Linux: path rules instead of bound directories,
  ancestor names visible to `stat`, no network or PID namespace (ADR 0052 "Gaps against bwrap").

Only issues that can happen in a default or common configuration block this design. Unusual,
non-default situations are noted where they arise and not defended.

## Decision

### D1. Packaging: aarch64-darwin, in the Nix products only

- `pin.json` gains `aarch64-darwin`: package `@anthropic-ai/claude-agent-sdk-darwin-arm64`, its CLI
  SHA-256 (`8c172956…5550` for 0.3.329) and no loader. The lock already holds the tarball and its
  integrity. The SDK entry point hash (`sdkMjsSha256`) is shared.
- `claudeAgentSdkBridge` builds on aarch64-darwin with `nodejs-slim_24` from the same nixpkgs,
  keeps the CLI byte-identical (`dontFixup`; the upstream code signature stays valid, which Apple
  Silicon requires) and writes `bundle.json` without a loader or library path. `bundle.json` gets
  a schema version that makes the loader optional and the core's reader refuses a Linux bundle
  without one and a darwin bundle with one. It also carries the `security` stand-in of D2.
- `evorch` and `evorch-core` embed the bundle on aarch64-darwin too (`bundledSdkEnv`,
  `bundledSdkCheck`); `--print-claude-agent-sdk-bundle` prints it and the install checks compare it
  as on Linux.
- **x86_64-darwin stays unsupported**: it prints `none` and a managed Claude profile there is
  refused before a run starts, as on any unsupported platform. There is no CI runner for it and
  the repository's other darwin-only inputs (`turtton/cargo`) already target aarch64-darwin only.
- **Non-Nix distributions stay unsupported**, as ADR 0048 (Managed sign-in, item 1) says for Linux.

*Alternatives.* Universal (both darwin architectures): doubles the pinned artifacts for a platform
without CI. Fetching the CLI at run time or using a `claude` on `PATH`: rejected by ADR 0048 §4.

### D2. Credentials: Keychain closed, the CLI's file store in the profile's `store/`

**Decision.**

- The child never reaches a Keychain. The profile denies executing `/usr/bin/security` (it is not
  in the exec allowlist of D4, so this follows from `(deny default)`) and every Mach service of the
  Security subsystem (`com.apple.SecurityServer`, `com.apple.securityd*`, `com.apple.security.*`),
  and reading `~/Library/Keychains`. The Mach allowlist is closed as in D3.
- Because point 3 above shows that a Keychain that cannot be started breaks refresh, the bundle
  carries a small **`security` stand-in**, an evorch-owned program in the closure and the only
  directory on the child's `PATH`. It answers every keychain query (`find-generic-password`,
  `delete-generic-password`) with exit 44 ("item not found") and refuses every other request
  (`add-generic-password`, `-i`, `show-keychain-info`, anything unknown) with exit 1. It reads no
  file, opens no socket and talks to no service; its source and its tests live with the bridge.
  It does not make the boundary: the profile does. If a later CLI calls `/usr/bin/security` by path
  or classifies the stand-in's answers differently, the profile still denies the Keychain and the
  gate below fails, so the platform refuses the launch instead of losing credentials.
- With the Keychain empty, the sign-in model of ADR 0048 carries over unchanged: the CLI writes
  `<staging store>/.credentials.json`, the host proves it and commits it with one `renameat`
  into `store/`, the account file binds the profile, the entry allowlist and the generation gate
  apply. The allowlist and the generation rules are re-observed on darwin by the gate; a name that
  appears only on darwin needs its own decision, not a wider pattern.
- **Gate, per pin (blocking).** An offline test on macOS, with the product launcher and profile,
  the pinned CLI and the loopback TLS stand-ins of the Linux sign-in tests, shows that: (a) a
  sign-in writes only `store/.credentials.json` (plus the known lock and temporary entries);
  (b) a refresh of an expired access token writes the rotated token there, and a second session
  then refreshes with the rotated refresh token, not the old one; (c) an `invalid_grant` clears the
  token in that file; (d) no Keychain item is created or read, judged by the stand-in's call log
  and by a negative control in which the stand-in is removed and the refresh is observed to be lost
  (this confirms point 3, so the stand-in is shown to be needed); (e) the bridge's start-up
  self-check finds `security` on `PATH` to be the stand-in. A pin update reruns the gate; if it
  fails, managed profiles on macOS refuse runs with a typed platform error until it passes.

**Rejected.**

- **The user's login Keychain.** The child would need to execute `security` and reach
  `com.apple.SecurityServer`, and `security` can then read, without a prompt, every item whose
  access list trusts it, including the user's own Claude Code login, which the user's Claude Code
  created through the same tool. That breaks protected items 1 and 5. The profile's item would
  also live outside `store/`, so the host's commit, allowlist and generation gate would not see it,
  and other tools of the user could change it.
- **A per-profile Keychain file.** `security` acts on the user's default keychain and search list,
  which are per-user settings shared by every process of the session; switching them for the child
  would change them for the user. The child would still need SecurityServer.
- **`CLAUDE_CODE_OAUTH_TOKEN`.** A different sign-in (a long-lived token from `setup-token`) that
  bypasses the stored login, puts the credential in the child's environment (ADR 0048's live launch
  keeps credentials out of the environment, argv and frames), has no refresh the host can gate,
  and may not allow the profile request that ADR 0048 uses as the account proof. It would also
  make macOS a different auth model from Linux.
- **Denying `security` without a stand-in.** Sessions would start, but by point 3 every rotated
  refresh token would be lost. Kept as the negative control of the gate.

### D3. Boundary: real paths, no remapping, one host-owned loopback port

The child runs through the ADR 0052 launcher (ownership, ledger, descriptor closing, Mach port
reset, kqueue watch of the target) with its own profile, compiled by the same compiler from a
dedicated boundary (like `MinimalSandbox` in step 10, not the shell's mount plan).

**Filesystem** (real paths; the bridge already receives every path in its `start` frame, so no
remapping is needed):

| Region | Access | Notes |
|---|---|---|
| Runtime closure (`ro_paths` of `bundle.json`) | read, map-executable | Libraries outside it come from the dyld shared cache, as in step 10. |
| System reads | read | The step 10 set: the dyld cache directory, a data read of `/`, the reviewed `sysctl` names, `/dev/null` and similar; time zone data if the measurement needs it. Not `/usr/bin`, not the user's home. |
| Work directory | read-write | A fresh empty directory per launch under the run's area. |
| Private HOME and TMPDIR | read-write | Fresh per launch under the run's area, at a new path for each launch (ADR 0052 scratch generations), removed after the stop is confirmed. `/tmp`, `/private/tmp` and the user's `/private/var/folders` stay closed. |
| Transcript directory (`CLAUDE_CONFIG_DIR`) | read-write | The run's own, as on Linux. |
| Profile store (live launches only) | read-write on `store/` and its contents | Not its parent, so the child cannot rename or replace `store/`. The bridge checks `store/`'s device and inode against what the host checked before it starts the CLI, as on Linux (`StoreChanged`). The legacy `<store>.lock` sibling stays closed; the CLI already continues when it cannot take it. |
| Ancestors of the above | metadata only, as literals | As ADR 0052 profile item 4. |

Every other path, including `~/Library/Keychains`, falls to `(deny default)`. The ADR 0052 launcher
check (no writable region may hold the launcher or its ancestors) applies.

**Environment.** An allowlist: `HOME`, `TMPDIR`, `CLAUDE_CONFIG_DIR`,
`CLAUDE_SECURESTORAGE_CONFIG_DIR` (live), `PATH` (the stand-in's directory only), the proxy
variables, and the fixed variables the bridge already sets. Nothing else from the host.

**Network.** The proposal to give the child only an outbound rule for the relay socket does not
work as is: the CLI reaches the relay through an HTTP proxy URL on loopback, and on Linux that
loopback is private to the namespace. Seatbelt cannot give a private loopback (ADR 0052 gap 1).
Decision:

- The **host** binds a per-launch TCP listener on `127.0.0.1:0` that serves the same relay policy as
  the launch's relay socket (offline: `api.anthropic.com:443`; live: the two official hosts), and
  only then compiles the profile with that port. The profile allows exactly
  `network-outbound` to that loopback port (the exact SBPL filter is fixed by measurement) and no
  bind, no inbound, no other address and no Unix socket. The bridge does not start its forwarder
  on macOS and sets the proxy to that port.
- Because the host holds the port for the launch's lifetime before the profile names it, nothing
  else can take it. Other loopback services stay unreachable, as in ADR 0052 loopback decision A.
- Name resolution is the relay's (the CLI only sends `CONNECT host:443`), so the child gets no
  `mDNSResponder` rule. TLS and hostname checks stay in the CLI with its bundled roots, as on Linux;
  if the measurement shows it needs the trust agent, `com.apple.trustd.agent` (not a Keychain
  service) is the one addition, reviewed like any Mach name.
- **Direct connections must fail before the SDK is imported.** On macOS the bridge's self-check
  replaces `/proc` and `ENETUNREACH` with Seatbelt's answers: direct connections to `192.0.2.1:443`
  and `[2001:db8::1]:443` and to a host loopback listener on another port fail with `EPERM`, a Unix
  socket outside the boundary is refused, and the proxy port answers. Anything else refuses the
  start, as `isolation.mjs` does now.
- A connection to the host listener from another local process reaches only the relay's official
  destinations, with no credential added by the relay; such processes are the same user and
  outside the adversary model. Tool commands in the isolated sandbox cannot reach loopback at all;
  a tool command with the network escalation can already reach the internet.

*Alternatives.* (a) A forwarder in the child on a port the host chose: needs bind and inbound rules
and has a window in which another process can take the port. (b) All loopback for the child: the
Web adapter and DevTools become reachable (rejected for the same reason as ADR 0052 decision 5).
(c) A proxy over a Unix socket: the pinned CLI's proxy setting takes a URL; not relied on.

**Mach services and the rest.** Start from none, as for the `run_js` worker. Any service the
measurement shows Node or the CLI cannot run without is added by exact name with a reason and a
test; the Security subsystem, Launch Services, the pasteboard and Apple Events are never added.
System V IPC falls to the default deny; `process-info*` and `signal` only for `same-sandbox`;
`kern.hostname` is left out as in step 10.

### D4. Processes: fork, and exec of the closure binaries only

- `process-fork` is allowed: the bridge starts the CLI, and the CLI starts the `security` stand-in.
- `process-exec` is allowed only for three literal paths: the bundle's `node`, the pinned CLI and
  the stand-in. Everything else the CLI may try on macOS (`defaults`, `open`, `osascript`,
  `launchctl`, `git`, `ps`, `/usr/bin/security` and so on) fails, and the gate shows that the
  session still starts, infers, refreshes and stops.
- **Escaped descendants (ADR 0052 gap 2) are accepted for this child as for the shell**, subject to
  the owner's answer (open question 2). A "confirmed stop" on macOS proves that the process group
  and the target are gone, not that no descendant remains. Two things narrow it: the exec allowlist
  means a descendant can only be one of the three binaries, and a per-pin test stops a session
  (normally, by cancellation and by owner death) and checks that no process of the user runs one of
  the bundle's binaries afterwards. That test is an observation for the pin, not a guarantee; a CLI
  version that leaves its group fails it and needs a new decision.
- Private HOME, TMPDIR and work directories get a new path per launch so that a survivor of an
  earlier launch does not see the next one's files. The transcript directory and the profile store
  stay at their paths (they must persist); a survivor keeps access to them, which the threat model
  lists as not protected.

### D5. CI: Nix in the macOS job

- The `macos-seatbelt` job installs Nix (the same pinned `cachix/install-nix-action` as the Linux
  jobs), builds `.#claude-agent-sdk-bridge` and runs, against that bundle under Seatbelt, the
  bridge's own `node --test` suite (in the build's check phase), the boundary and self-check tests
  of D3, the D2 gate and the D4 survivor test. The offline provider suites that already run with
  the bundle on Linux run there too where they do not depend on bwrap.
- The job's path filter adds `sidecars/claude-agent-sdk/`, `crates/providers/src/provider/claude_agent_sdk/`,
  `flake.nix` and `flake.lock`.
- **Time estimate** (from `main` runs on 2026-12-22): the job takes 6.5 to 7 minutes today. Adding
  Nix on the macOS runner (about 1 to 2 minutes), the bundle (about 1 to 3 minutes; the Linux build
  takes 18 s, but the darwin CLI tarball is 163 MB and `nodejs-slim_24` comes from the binary
  cache) and compiling and running the provider suites (about 3 to 5 minutes with the shared Rust
  cache) gives an estimated **+5 to +10 minutes**, a job of about 12 to 17 minutes, on the pull
  requests that touch the filtered paths and on `main`. The repository is public, so standard
  macOS runners are not billed; the cost is wall time and the macOS concurrency limit. To be
  replaced with the measured numbers in the implementation PR.

## Implementation plan

Each step is one PR; Linux behaviour does not change.

1. **D2 gate first.** The `security` stand-in, darwin packaging behind a flag that keeps managed
   profiles refused, and the gate test with its negative control. If the gate shows that the file
   store cannot carry sign-in and refresh, stop and return to the owner; the rest is not built.
2. **Packaging (D1)** and the `bundle.json` schema, the embedded bundle and the install checks.
3. **Profile and self-check (D3, D4)**: the dedicated boundary, the host loopback listener, the
   macOS self-check, the Mach measurement, the exec allowlist, the survivor test.
4. **CI (D5)**, together with step 2 so that every later step runs on it.
5. **Turn it on**: remove the platform refusal on aarch64-darwin, the user documentation of the
   level and gaps, then a user-approved real-account check on macOS as for Linux (open question 6).

## Open questions for the owner

1. **Guarantee wording.** Extend ADR 0052 owner decision 1 to this child: on macOS, the Claude
   provider's settings and the core status say that the inference child runs under the weaker
   macOS sandbox. *Recommended: yes.*
2. **Escaped descendants.** Accept ADR 0052 gap 2 for the inference child with the exec allowlist
   and the per-pin survivor test (D4), or require process tracking first. *Recommended: accept.*
3. **The `security` stand-in.** D2 relies on how the pinned CLI classifies the stand-in's answers,
   which is undocumented upstream behaviour re-checked per pin. The alternative is to leave the SDK
   unsupported on macOS until the CLI offers a supported file-store option. *Recommended: accept
   the stand-in with the per-pin gate.*
4. **One host-owned loopback port.** D3 lets the child connect to one loopback port the host bound
   for the relay. It does not reopen host loopback services, but it is a narrow exception to
   "no loopback" in the isolated profiles. *Recommended: accept.*
5. **CI time.** Accept about +5 to +10 minutes on the macOS job for the filtered paths, and decide
   whether the job is a required check for SDK changes. *Recommended: accept; required for the
   filtered paths.*
6. **Real-account check on macOS** before managed profiles are offered there: one user-approved
   sign-in, two turns and one observed refresh, recorded without identifiers as for Linux.
   *Recommended: yes.*

## Consequences

- Apple Silicon Macs that install evorch through Nix can use a Claude subscription on the SDK
  backend at the macOS guarantee level; Intel Macs and non-Nix installs cannot.
- The macOS credential path is the same file store and host checks as Linux; the Keychain is never
  used by evorch's child, and evorch never reads or writes the user's Claude Code login.
- Each pin update has two more checks on macOS (the D2 gate and the survivor test) and a second CLI
  hash; a failed gate disables only macOS managed profiles.
- The macOS CI job becomes longer and needs Nix.

**Related:** ADR 0008, 0021, 0045 §5, 0048, 0052.
