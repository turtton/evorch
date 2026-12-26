# ADR 0053: Run the Claude Agent SDK child on macOS (Apple Silicon) under Seatbelt

## Status

**Accepted and implemented** (2026-12-24). Proposed on 2026-12-22; it extends
[ADR 0048](0048-claude-subscription-agent-sdk.md), which lists platforms other than x86_64 Linux
as out of scope, and it is step 11 of [ADR 0052](0052-macos-seatbelt-tool-sandbox.md), split out
into its own design. The owner decided five of its six questions on 2026-12-22 (see
[Owner decisions](#owner-decisions)) and approved the real-account check on 2026-12-24
([Open question for the owner](#open-question-for-the-owner)). Steps 1 to 6 of the
implementation plan are done: the check passed, the aarch64-darwin pin is `verified` and the
platform switch is on for aarch64-darwin, so a Claude subscription provider runs there through
the Nix build at the macOS guarantee level. Intel Macs and non-Nix installs keep refusing runs
before anything starts (ADR 0048, "Managed sign-in", item 6).

## Threat model

This section comes first so that the means below serve it.

**What the child is.** The bridge (Node) and the pinned Claude Code CLI, in every launch mode of
ADR 0048: a run's resident session, the disposable auxiliary sessions (title, routing, escalation
review with the CLI's structured output), the disposable search session (the CLI's built-in
`WebSearch`, which the service executes), the `/btw` fork, the sign-in (`claude auth login`), the
account check after it and the re-proof launch after a credential rotation. None of them runs a
tool on the user's machine: the run session's built-in tool set is empty, its only MCP server is
the host's, and every tool call is executed by the host outside the child with the run's own role,
approval and tool sandbox (ADR 0048 §2, §4). Model output therefore reaches the host's tool path,
not code in the child.

**The adversary** of the OS boundary is the child and everything it starts, behaving in any way its
code allows: a bug or an unexpected feature of the pinned CLI, SDK or Node (hooks, plugins,
background helpers, updaters, telemetry, macOS integrations), a hostile network response that
exploits the CLI, or a compromised upstream artifact. As in ADR 0052, the user and other processes
of the same user are not the adversary: they already hold the access the child would gain.

**Protected by the OS boundary** (Seatbelt and the host relay; these hold whatever the child does):

1. **The user's login Keychain**, every item in it: the user's own Claude Code login (often a
   different account), evorch's keyring entries for other providers (service `evorch`), and
   whatever else `security` could read without a prompt. On macOS this is the most valuable target
   and the one a CLI that already shells out to `security` would reach first.
2. **Host files** outside the closure and the launch's own areas: the workspace, the real home
   (`~/.claude`, SSH and cloud credentials, `~/Library`), other runs' transcripts and other
   profiles' stores.
3. **The network**: no connection except through the host relay, which allows only the official
   destinations of ADR 0048 (`api.anthropic.com:443`, plus `platform.claude.com:443` and the
   sign-in hosts on live and sign-in launches). This stops exfiltration elsewhere and requests to
   LAN and host loopback services (the Web adapter, which has no authentication, and the agent
   Chromium's DevTools port).
4. **Host services and processes**: Unix sockets (the core's control socket, the Nix daemon), Mach
   and XPC services beyond a reviewed list, Apple Events, Launch Services, the pasteboard, and
   signals to or inspection of processes outside the sandbox.

**Kept by the pinned software, as on Linux** (application-level; ADR 0048 already relies on these
and this ADR does not change them): the account proof (the CLI's own profile request, recorded in
its config file), the TLS and hostname checks (in the CLI), that the credential is sent only as
the CLI's bearer, and the credential generation gate, which is not atomic with the CLI's reads
(`GATE.md`, PR 1C). The OS boundary only ensures that the child can reach no credential but its
own profile's, so a misbehaving child cannot use the user's Keychain login or another profile's
store; it does not prove which account a misbehaving child talks to.

**Not protected** (accepted; stated so that it is not mistaken for a guarantee):

- **The profile's own credential.** The child must read and refresh it. A compromised CLI can send
  it to the official hosts; it cannot send it anywhere else.
- **The launch's own areas**: its transcript copy, config directory, private HOME and TMPDIR are
  writable by the child (the shared working directory is readable, not writable; D3). A tampered transcript copy is caught only as far as the
  existing resume checks reach (binding, confirmed position, versions).
- **Descendants that leave the process group** (ADR 0052 gap 2) survive the stop and keep the
  child's access, including write access to the profile store, until they exit. See D4.
- **Timing and resource use**: no CPU budget (ADR 0052 gap 10), no limit on traffic to the official
  hosts beyond the relay's.
- **The guarantee level** is lower than Linux: path rules instead of bound directories, ancestor
  names visible to `stat`, no network or PID namespace (ADR 0052, "Gaps against bwrap").

Only issues that can happen in a default or common configuration block this design. Unusual,
non-default situations are noted where they arise and not defended.

## Context

- **Packaging.** The SDK bridge is packaged for x86_64-linux only: `pin.json` has one platform,
  `claudeAgentSdkBridge` in `flake.nix` has `meta.platforms = [ "x86_64-linux" ]`, its flake outputs
  (with the MCP-observation variant) are in an x86_64-linux-only block, and only that system embeds
  the bundle in `evorch` and `evorch-core` (`bundledSdkEnv`). Other systems print `none` from
  `--print-claude-agent-sdk-bundle`. `package-lock.json` already holds the
  `@anthropic-ai/claude-agent-sdk-darwin-arm64` 0.3.329 tarball, whose integrity matches the
  registry (checked 2026-12-22). `rejection.rs` recognized only the Linux CLI hash as a verified
  build.
- **The Linux boundary** (`crates/sandbox/src/inference.rs`) is bwrap with user, PID, IPC, UTS and
  network namespaces: a read-only runtime closure, an empty `/work`, private tmpfs `/tmp` and
  `/home`, the run's transcript directory, the profile's credential store on live launches
  (`/session/auth`) and the relay socket. Inside, the bridge listens on its private loopback
  (`egress-forwarder.mjs`) and hands each connection to the host relay socket; the CLI reaches it
  through `HTTPS_PROXY=http://127.0.0.1:<port>`. Before it receives `start` or `login` and before it
  imports the SDK, `bridge.mjs` runs `isolation.mjs`, which proves from `/proc` that the namespace
  has no route (`ENETUNREACH` for direct IPv4 and IPv6).
- **Linux-only host integration** that this design must replace, not only the sandbox:
  - process-tree confirmation (`TreeWatch` over `/proc` and the PID-namespace init in
    `session.rs` and `session/tree.rs`), which retirement, sign-in (`sign_in.rs` refuses when
    retirement is unconfirmed), credential re-proof, summary boundaries and restart (`intent.rs`
    records the namespace init) all depend on;
  - the auxiliary launch (`session.rs` refuses it outside Linux), which the account check after a
    sign-in, the auxiliary sessions and the search session use, and its cancellable spawn
    (`sandbox::owned`, Linux only);
  - the relay area (`RelayArea`), which falls back to `/tmp` through a no-symlink walk when
    `XDG_RUNTIME_DIR` is missing; on macOS `/tmp` is a symlink;
  - the production wiring: the core's bootstrap installs the SDK host services (spawn ledger and
    session directories) only on Linux (`workbench-host/src/bootstrap/mod.rs`), the routing factory
    builds the managed SDK client only on Linux (`routing/src/factory.rs`), and the managed auth
    area reports x86_64 Linux as the only supported platform (`areas/auth/claude_sdk.rs`);
  - the checks whether another core is alive (`client.rs`, `hub.rs`), which read `/proc`.
- **Sign-in on Linux** (ADR 0048, "Managed sign-in"): the pinned CLI keeps its OAuth credential in
  `<store>/.credentials.json`, where `<store>` is `CLAUDE_SECURESTORAGE_CONFIG_DIR`. The host
  commits a proven sign-in with one `renameat` into the profile's `store/`, binds the profile to one
  account by its `account` file, allowlists the store's entries and gates every hand-over on the
  credential file's generation (`GATE.md`, PR 1C).
- **The macOS CLI uses the login Keychain.** Its credential storage goes through the `security`
  command. So the Linux model (one `renameat` into `store/`, account bound by file, generation gate
  on a file) carries over only if the CLI can be made to use its file store.
- **The Seatbelt backend** (ADR 0052) is implemented through step 10: the launcher and its
  ownership states, descriptor closing, Mach port reset, the profile compiler, Mach-O library
  visibility (step 10), the network variant (step 9) and the macOS CI job (`macos-seatbelt`), which
  is not part of the aggregate `ci` check today.

## Decision

### D1. Packaging: aarch64-darwin, in the Nix products only

- `pin.json` gains `aarch64-darwin`: package `@anthropic-ai/claude-agent-sdk-darwin-arm64`, its CLI
  SHA-256 (`8c1729568b19cdadedd0a978bf692f9f279ef554c8a333c4e132b94fd8725550` for 0.3.329) and no
  loader. The SDK entry point hash (`sdkMjsSha256`) is shared.
- `claudeAgentSdkBridge` builds on aarch64-darwin with `nodejs-slim_24` from the same nixpkgs and
  keeps the CLI byte-identical (`dontFixup`; the upstream code signature, with the hardened runtime,
  stays valid, which Apple Silicon requires; the CLI links only system libraries of the dyld
  shared cache). `bundle.json` gets a schema version that makes the loader optional; the core
  refuses a Linux bundle without one and a darwin bundle with one. The bundle also carries the
  `security` stand-in of D2.
- The bridge and its MCP-observation variant become flake outputs on aarch64-darwin too, without
  the Linux-only OCI outputs. `evorch` and `evorch-core` embed the bundle there (`bundledSdkEnv`,
  `bundledSdkCheck`) and the install checks compare it as on Linux.
- The darwin CLI hash joins `rejection.rs`'s verified builds only after the rejected-batch
  verification of ADR 0048 ("Calls outside the catalog") is repeated on darwin. Until then darwin
  takes the existing unverified-build refusal for such batches. Done in step 6: the bridge's
  rejected-batch cases and the runtime's hold, save and release of a rejected batch
  (`crates/runtime/tests/claude_agent_sdk_rejection.rs`) pass on darwin in the macOS job, and
  `rejection.rs` takes the darwin CLI hash on macOS and the Linux one elsewhere (each target only
  its own; every other value must still match).
- **x86_64-darwin stays unsupported**: it prints `none` and a managed Claude profile there is
  refused before a run starts, as on any unsupported platform. There is no CI runner for it, and
  the repository's other darwin-only input (`turtton/cargo`) targets aarch64-darwin only.
- **Non-Nix distributions stay unsupported**, as ADR 0048 (Managed sign-in, item 1) says for Linux.
- **Only a verified pin is embedded.** The `aarch64-darwin` entry of `pin.json` has a status. While
  it is `candidate`, the bridge is a flake output that development and the macOS job build and
  test, but `evorch` and `evorch-core` embed nothing on darwin and the core refuses managed
  profiles as today. The entry becomes `verified`, and the products embed the bundle, only in a
  pull request on which the macOS job (D5) ran every gate against that pin and passed; the first
  darwin pin is promoted that way at the end of the plan, and every later pin update follows the
  same rule (it returns to `candidate` if its gates have not passed). A gate that fails therefore
  blocks the promotion; it does not switch anything off in an installed core. This makes the
  macOS job a required check for those paths (owner decision 5).

*Alternatives.* Universal (both darwin architectures): doubles the pinned artifacts for a platform
without CI. Fetching the CLI at run time or using a `claude` on `PATH`: rejected by ADR 0048 §4.

### D2. Credentials: Keychain closed, the CLI's file store in the profile's `store/`

**What the pinned macOS CLI does with credentials** (checked 2026-12-22). Method: the `claude`
binary of the darwin-arm64 0.3.329 package (Claude Code 2.1.329, Mach-O arm64, signed by Anthropic)
read statically from its embedded JavaScript, plus two offline runs on a Mac. No account, token or
network was used.

1. **The file-store fallback exists.** The darwin build composes its secure storage as the
   Keychain first and the plaintext file second (`keychain-with-plaintext-fallback`), with write
   proving enabled. The file is `<store>/.credentials.json`, mode `0600`, `<store>` chosen as on
   Linux. The Keychain leg runs `security` found **through `PATH`** (`find-generic-password`,
   `add-generic-password` through `security -i`, or through argv when the command would exceed
   4,032 bytes, `delete-generic-password`, `show-keychain-info`); no credential code calls
   `/usr/bin/security` by path, and no environment variable turns the Keychain leg off.
2. **Reads fall back** (observed). A plain read that gets no item from the Keychain reads the
   file: with a synthetic `.credentials.json` in a temporary store, `claude auth status` reports
   `loggedIn: true` both with no `security` on `PATH` and with a stand-in `security` that exits 44
   ("item not found").
3. **Refresh does not work when the Keychain leg cannot run** (static reading). Refresh, clearing
   a dead refresh token and saving account ids are read-modify-writes that first read the Keychain
   strictly, and refresh first proves that the store can be written. A `security` that cannot be
   started returns exit code 1 from the CLI's process helper, which the strict read classifies as
   "read failed" (only 0, 44 and 36 are known codes). Depending on the path, the CLI then refuses
   the refresh before sending it (`store_write_refused`) or skips the write after it
   (`read_failed_skip_write`). Either way a profile stops working when its access token expires.
4. **A Keychain that answers "item not found" sends writes to the file** (static reading). With
   exit 44 the strict read and the write proof see no item and move to the file; a failed
   `add-generic-password` that is not a timeout, a signal or a locked Keychain (exit 36 with a known
   item) is not transient, so the write goes to the file; a delete with exit 44 counts as done.

**Decision.**

- The child never reaches a Keychain. The profile does not allow executing `/usr/bin/security`
  (it is outside the exec allowlist of D4, so `(deny default)` refuses it), allows no Mach service
  of the Security subsystem (`com.apple.SecurityServer`, `com.apple.securityd*`,
  `com.apple.security.*`) and no read of `~/Library/Keychains`.
- Because of point 3, the bundle carries a small **`security` stand-in**: an evorch-owned program
  in the closure, alone in the only directory on the CLI's `PATH`. It answers the keychain queries
  (`find-generic-password`, `delete-generic-password`) with exit 44 and refuses everything else
  (`add-generic-password`, `-i`, `show-keychain-info`, anything unknown) with exit 1. It reads no
  file, opens no socket, talks to no service and logs no argument or input. It does not make the
  boundary; the profile does. If a later CLI calls `/usr/bin/security` by path or reads the
  stand-in's answers differently, the profile still keeps the Keychain closed and the gate fails,
  so that pin gets no darwin entry (D1).
- With the Keychain empty, the sign-in model of ADR 0048 carries over unchanged: the CLI writes
  `<staging store>/.credentials.json`, the host proves it and commits it with one `renameat` into
  `store/`, the account file binds the profile, and the entry allowlist and the generation gate
  apply. The gate re-observes the store's entries on darwin; a name that appears only on darwin
  needs its own decision, not a wider pattern.
- **Limitation, noted.** The CLI builds its `security -i` command with the credential JSON
  hex-encoded, so a credential JSON above roughly 2 KB would exceed the 4,032-byte limit and the
  CLI would pass it in the stand-in's argv, visible to processes of the same user while the
  stand-in runs. The only sizes recorded are 176 to 265 bytes from synthetic offline credentials
  (`GATE.md`); the gate records the size of the credential it writes (not its content), and this is
  not defended unless real credentials approach the limit.

**Storage gate (per pin, before anything else is built; see the plan).** Offline, on macOS, with
the pinned CLI and the loopback TLS stand-ins of the Linux sign-in tests, under a test profile
that already keeps the Keychain closed:

- (a) a sign-in writes only `store/.credentials.json` (plus the known lock and temporary entries);
- (b) an expired access token is refreshed: the stand-in token endpoint receives one refresh, the
  rotated token is in the file, and a second session then refreshes with the rotated refresh token,
  not the old one;
- (c) an `invalid_grant` clears the token in that file;
- (d) the Seatbelt restrictions keep the Keychain closed on their own: a sandboxed command that
  tries `/usr/bin/security` and the SecurityServer is refused, next to the same call outside the
  sandbox as a positive control (independent of the stand-in);
- (e) a negative control without the stand-in (a test-only launch option that skips the stand-in
  check of D3; it does not exist in product builds, like the `live-test-endpoints` feature)
  records whether a refresh request is sent, whether the file changes and whether a second session
  can refresh. Point 3 predicts that refresh fails; if instead it works, the stand-in is not needed
  and is dropped.

If (a) to (c) cannot be shown, stop and return to the owner: the platform stays unsupported.

**Rejected.**

- **The user's login Keychain.** The child would need to execute `security` and reach
  `com.apple.SecurityServer`, and `security` can then read, without a prompt, every item whose
  access list trusts it, including the user's own Claude Code login, which the user's Claude Code
  created through the same tool. That breaks protected item 1, and the profile's item would live
  outside `store/`, where the host's commit, allowlist and generation gate cannot see it and other
  tools of the user can change it.
- **A per-profile Keychain file.** `security` acts on the user's default keychain and search list,
  which are per-user settings shared by every process of the session; switching them for the child
  would switch them for the user. The child would still need SecurityServer.
- **`CLAUDE_CODE_OAUTH_TOKEN`.** A different sign-in (a long-lived token from `setup-token`) that
  bypasses the stored login, puts the credential in the child's environment (ADR 0048's live launch
  keeps credentials out of the environment, argv and frames), has no refresh the host can gate,
  and may not allow the profile request that ADR 0048 uses as the account proof. It would make
  macOS a different auth model from Linux.
- **Denying `security` without a stand-in.** By point 3 refresh would fail. Kept as negative
  control (e).

### D3. Boundary: real paths, no remapping, host-owned relay port

Every launch mode runs through the ADR 0052 launcher (ownership, ledger, descriptor closing, Mach
port reset, kqueue watch of the target) with a dedicated profile compiled by the same compiler
from a dedicated boundary (like `MinimalSandbox` in step 10, not the shell's mount plan).

**Filesystem** (real paths; the bridge already receives every path in its `start` and `login`
frames, so no remapping is needed):

| Region | Access | Notes |
|---|---|---|
| Runtime closure (`ro_paths` of `bundle.json`) | read, map-executable | Libraries outside it come from the dyld shared cache, as in step 10. |
| System reads | read | The step 10 set: the dyld cache directory, a data read of `/`, the reviewed `sysctl` names, `/dev/null` and similar; time zone data; the system ICU data (`/usr/share/icu`), which the pinned CLI cannot answer without (measured in step 5). Not `/usr/bin`, not the user's home. |
| Work directory | read, not write | `/private/tmp/evorch-cw-<uid>/work`: one empty directory for every launch of this user, checked at each launch to be an empty private directory and made empty again if it is not. See the child area below. |
| Private HOME and TMPDIR | read-write | `/private/tmp/evorch-cw-<uid>/<key>/{h,t}`: made empty again at every launch and emptied once the launch is confirmed stopped, at the same path for every launch of one session and role (`<key>` hashes the run, the session and the role). See the child area below. The rest of `/tmp`, `/private/tmp` and the user's `/private/var/folders` stay closed. |
| Transcript directory (`CLAUDE_CONFIG_DIR`) | read-write | The run's own, as on Linux; for sign-in and the account check, their staging directories. |
| Profile store (live launches) or staging store (sign-in, account check) | read-write on the directory's contents | Not its parent, so the child cannot rename or replace it. The bridge checks the store's device and inode against what the host checked before it starts the CLI, as on Linux (`StoreChanged`). The legacy `<store>.lock` sibling stays closed; the CLI continues without it. |
| Ancestors of the above | metadata only, as literals | As ADR 0052 profile item 4. |

**The child area** is a second owner-only area under `/private/tmp`, beside the sign-in's
`RelayArea`, with the same checks: `/private/tmp` is entered without following a link and must
belong to this user or root and be sticky; `evorch-cw-<uid>`, entered without following a link,
must be a directory of this user that nobody else can enter, or the launch is refused. Its reason
is parity with Linux's `/work` and `/tmp` (measured in step 5): the pinned CLI states its
working directory in every request and shows the model paths under its temporary directory, so
a path below the core's data directory would put the account name in the prompt; and when a
relaunch of a session has another working directory, the CLI adds a "working directory changed"
reminder to the conversation, which changes what the model sees and breaks the cache prefix. A
session's stable HOME and TMPDIR avoid both. The working directory is one for all launches (measured
in step 5): the CLI writes it into the first block of every session's first message, so a working
directory of each session would make two sessions differ from their first message on, and a new
session that replays a run's history (a staged candidate, a restaged boundary, a restart) would
lose the old session's prompt cache from there, which Linux's `/work` keeps. The child only reads
it; it is empty and holds nothing of any session. The transcript directory stays below the core's data
directory; the CLI names it only in the source line of an image a tool returned.

Everything else, including `~/Library/Keychains`, falls to `(deny default)`. The ADR 0052 check that
no writable region holds the launcher or its ancestors applies.

**Network.** The CLI reaches the relay through an HTTP proxy URL on loopback, and on Linux that
loopback is private to the namespace; Seatbelt cannot give a private loopback (ADR 0052 gap 1). So
an outbound rule for the relay socket alone cannot work. Decision:

- The **host** binds a per-launch TCP listener on `127.0.0.1:0` that applies the launch's relay
  policy (offline: `api.anthropic.com:443`; live: the two official hosts; sign-in: the sign-in
  hosts of ADR 0048) and only then compiles the profile with that port. The profile allows
  outbound connections to exactly that loopback port (`(remote ip "localhost:PORT")`), to no
  other address and to no Unix socket. On macOS this listener replaces the relay socket; the
  `RelayArea` of a sign-in's login and check (below `/private/tmp`, owner-only, as on Linux)
  holds only the boundary's Unix probe, which the profile does not open. The bridge does not
  start its forwarder on macOS and sets the proxy to that port.
- Because the host holds the port for the launch's lifetime before the profile names it, nothing
  else can take it. Other loopback services stay unreachable, as in ADR 0052 loopback decision A.
  A connection to the listener from another local process reaches only the relay's destinations,
  with no credential added; such processes are the same user. Tool commands in the isolated
  sandbox cannot reach loopback, and a tool command with the network escalation already reaches
  the internet.
- **Sign-in needs a loopback listener of its own.** The pinned CLI's `auth login` starts its OAuth
  callback listener on `127.0.0.1:0` before it prints the authorization URL, and with pipes (not a
  TTY) a listener that cannot start ends the sign-in. The user pastes the code (ADR 0048,
  Managed sign-in, item 3), so nothing ever connects to it, but it must be able to bind. The
  sign-in launch's profile therefore also allows binding and accepting on loopback (local
  addresses only). Outbound stays limited to the relay port, so no host service becomes
  reachable; other local processes could connect to that listener, and they are the same user.
  Whether a run's session or the other launches bind anything is measured; if one does, the same
  rule is added for that launch mode only. This listener is an explicit exception to the network
  item of the threat model for the sign-in launch.
- **Loopback peers are any local user.** A TCP listener on `127.0.0.1` cannot tell which user
  connects. On a Mac shared with untrusted local users, another user could use the relay listener
  to reach the official hosts (with no credential added) or connect to the sign-in callback
  listener (which accepts only a code that carries the sign-in's random `state`, shown only to the
  signing-in user). Shared Macs with untrusted users are not a default configuration; noted, not
  defended. Giving the CLI a pseudo-terminal instead (its manual
  flow) changes how the CLI behaves and needs a credential-safe input path; not chosen.
- Name resolution is the relay's (the CLI sends `CONNECT host:443`), so the child gets no
  `mDNSResponder` rule. TLS and hostname checks stay in the CLI with its bundled roots, as on Linux;
  if the measurement shows it needs the trust agent, `com.apple.trustd.agent` (not a Keychain
  service) is the one addition, reviewed like any Mach name.

**Start-up order and self-check.** On macOS the self-check needs launch-specific values, so the
host sends them in a first `boundary` frame, before `hello`; the bridge reads it, then checks, then
imports the SDK and sends `hello`:

- the `boundary` frame carries the proxy port, a canary port and a Unix socket outside the
  boundary on which the host listens for this check alone, and the stand-in's path; a connection
  that reaches either probe refuses the launch on the host side too;
- direct connections to `192.0.2.1:443`, `[2001:db8::1]:443` and the canary port fail with `EPERM`,
  the Unix socket outside the boundary is refused with `EPERM`, and the proxy port answers;
- `security` on the CLI's `PATH` resolves to the stand-in from the bundle;
- both CLI environment builders (`login` and `start`) set `PATH` to the stand-in's directory, and
  both spawns check the effective environment before the CLI is executed;
- anything else refuses the start, as `isolation.mjs` does now. The bridge frame protocol version
  moves with this change (15), with no compatibility layer, as for earlier bridge changes. On
  macOS `start` and `login` carry no `relay_socket`; on Linux nothing else changes.

The values travel in their own frame rather than in `start` or `login` (as an earlier draft of
this ADR had it) so that the existing order holds: the host judges `hello` (it checks the
protocol and the pinned versions and records the SDK's hash; Nix verifies that hash when it
builds the bundle) before it sends `start` or `login`, and the bridge can start
the CLI only after that. Putting them in `start` or `login` would make the bridge check, import
the SDK and start the CLI from one frame, before the host had judged what it imported.

**Environment.** An allowlist: `HOME`, `TMPDIR`, `CLAUDE_CONFIG_DIR`,
`CLAUDE_SECURESTORAGE_CONFIG_DIR` (live and sign-in), `PATH` (the stand-in's directory),
`CLAUDE_CODE_TMPDIR` (the launch's `TMPDIR`: the pinned CLI ignores `TMPDIR` and otherwise makes
the shared `/tmp/claude-<uid>`, which the profile keeps closed, and exits; measured in step 5),
the proxy variables and the fixed variables the bridge already sets. Nothing else from the host.
The bridge sets `PATH` and `CLAUDE_CODE_TMPDIR` only for a launch that had a `boundary` frame,
and both spawns check them.

**Requests the darwin CLI may add (measured in step 5).** With the same bridge environment as on
Linux (`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` included), the pinned darwin CLI may ask the API
host for `GET /api/claude_code/policy_limits` and `GET /api/claude_code/settings`, at most once
each at the start of a CLI process, before its first turn; the Linux CLI of the same pin makes
neither. Whether it does depends on the host: seen on a developer Mac and in the CI bridge suite,
not in the CI stage-2 suite. Both go through the relay to `api.anthropic.com`, which the egress
policy already allows, carry the session's credential like the profile lookup, and come before any
Messages request, so they cause no resend. Recorded as a macOS CLI difference, not blocked: each
stage-2 fixture asserts the exact sequence of requests in arrival order (method, host and path, the
query split off), and the two requests are accepted only on macOS, only at the known places of
that sequence (after a CLI process's credential lookups, before its first Messages request), and
each at most once there. The expired-credential start has two such places: its first CLI
refreshes first and then looks up twice (the first place, before the one restart), and the
restarted CLI looks up once more (the second, before the Messages requests); a single send has one
and nothing after its Messages request. Resembling requests, late or repeated ones, extra ones spread over the
two places of a restart and requests after a failed send are refused by fixtures of their own.

**Mach services and the rest.** Start from none, as for the `run_js` worker. Any service the
measurement shows Node or the CLI cannot run without is added by exact name with a reason and a
test; the Security subsystem, Launch Services, the pasteboard and Apple Events are never added.
System V IPC falls to the default deny; `process-info*` and `signal` only for `same-sandbox`.
`kern.hostname` is readable, unlike step 10: Node's `os` module, which the bridge and the SDK
import, aborts when `uname` fails, and Seatbelt fails `uname` as a whole when that name is denied
(measured in step 5). On Linux the UTS namespace hides the host name; on macOS the child can read
it. Noted as a gap.

*Measured in step 5b* (the macOS CI job's "Seatbelt denials of the SDK child" step, which groups
what Seatbelt denied to the bundle's `node` and CLI during the SDK suites, with every session,
turn and sign-in of those suites succeeding). No Mach service is added. Denied, and not needed:
for the CLI `com.apple.FSEvents` (its file watcher), `com.apple.SecurityServer` and
`com.apple.securityd.xpc` (the Security subsystem, never added), `com.apple.logd` and
`com.apple.system.notification_center`; for both `com.apple.system.opendirectoryd.libinfo` (the
user lookup, which falls back after the denied read of `/private/etc/passwd`). `trustd` is never
asked for, so it is not added either. The other denials are reads outside the closure
(`/Library`, the cryptex roots, logging and security preference files, `/dev/dtracehelper`), a
few `sysctl` names outside the reviewed set, and the self-check's own probes (port 443 on the
documentation addresses, the canary ports and the Unix probe socket). The step is a measurement,
not a gate; a later pin's run shows any change.

*Alternatives.* (a) A forwarder in the child on a port the host chose: needs bind and inbound rules
for every launch and leaves a window in which another process can take the port. (b) All loopback
for the child: the Web adapter and DevTools become reachable (rejected for the same reason as
ADR 0052 decision 5). (c) A proxy over a Unix socket: the pinned CLI's proxy setting takes a URL;
not relied on.

### D4. Processes: fork, exec of the closure binaries, and what "the tree is gone" means

- `process-fork` is allowed: the bridge starts the CLI and the CLI starts the stand-in.
- `process-exec` is allowed only for three literal paths: the bundle's `node`, the pinned CLI and
  the stand-in. Everything else the CLI tries on macOS (`defaults`, `open`, `osascript`,
  `launchctl`, `git`, `ps`, `/usr/bin/security` and so on) fails, and the product gate shows that
  each launch mode still works. Measured in step 5b (D3, Mach services): the only other exec the
  pinned CLI tried during the SDK suites is `/bin/sh`, denied, with no launch mode affected.
- **Retirement evidence on macOS.** ADR 0048 makes several steps wait until a launch's process tree
  is confirmed gone: releasing a resident place, keeping a transcript copy, the sign-in and its
  account check, the re-proof launch, the summary boundaries (including the observed-429 case,
  whose contract requires the old tree to be gone) and the restart checks. On Linux the evidence is
  the PID-namespace init and `/proc`. On macOS the ADR 0052 launcher today kills the group, waits
  for its target (the bridge's Node) and reaps the launcher; that does not show that the CLI, a
  child of Node in the same group, has exited. The evidence for this child is therefore stronger:
  - **In the core's lifetime.** After the group is killed and the target's exit is observed, and
    before the launcher is reaped (its unreaped pid keeps the group id from being reused), the
    owner lists the group's members from the kernel (`proc_listpids` with the process-group
    filter) and waits for each one's exit on a kqueue, until only the launcher is left. Only then
    is the tree confirmed gone.
  - **Across a core restart.** When the core's end of the control channel closes, the launcher
    kills every other member of its group, reaps its own child (the kernel lists a zombie as a
    member until it is reaped), waits until the group holds only itself in the same way, and only
    then exits. The restarted core does not rely on that: the record keeps the group
    id (the launcher's pid) and the launcher's start time, and the restarted core checks the group
    itself. A process id is not reused while a process group with that id exists, so: if the
    launcher (pid and start time) still runs, its stop is awaited as above; if no process is in the
    group, the tree is gone; if a different process now has the group id as its pid (another start
    time), the old group must have ended before the id could be reused, so the tree is gone. If the
    group still has members but no leader, the core cannot tell the old group's survivors from a
    later, unrelated group whose leader has exited, so it signals nothing and leaves the run
    unconfirmed; the existing refusal applies and the lead or user is told. For survivors of the
    old group this happens only when the launcher was killed early, because the launcher itself
    waits for its group before it exits. Anything else the core cannot list or judge is handled the
    same way.
  - Every consumer of tree confirmation takes this evidence on macOS through one platform
    function; where it cannot be obtained, the existing refusal stays. Tests cover cancellation,
    a CLI that ignores `SIGTERM`, owner death and a restart, each with the CLI still alive when the
    stop begins, a restart after the launcher was killed before its group wait finished (refused,
    nothing signalled), and a restart that finds the group id reused by an unrelated group whose
    leader has exited (refused, nothing signalled).
- **What it does not prove: escaped descendants** (ADR 0052 gap 2). A descendant that left the
  group is not in the listing, so confirmation on macOS proves that every process that stayed in
  the group is gone, not that no descendant remains. This is accepted for this child by owner
  decision 2, which accepts it for every operation above. Two things narrow it: the exec
  allowlist means a descendant can only be one of the three binaries, and a regression test for
  the pin (`claude_agent_sdk_survivor`, run alone in the macOS job) checks, against a process
  baseline taken before the launch, that no process started by the launch remains after its stop.
  It covers the resident session (shut down after a turn, retired while its CLI waits for a held
  answer, its start cancelled while the CLI's held profile lookup waits, its start dropped as soon
  as the bridge's Node runs, and its owner killed with `SIGKILL` after a turn), a structured
  auxiliary request, the `WebSearch` session, the `/btw` fork (each answered, then cancelled while
  its held Messages request waits), the sign-in's login (released at its page), the account check
  after it and the re-proof after a rotated credential (each answered, then cancelled at its held
  profile lookup). The evidence before a stop differs by kind: an in-flight cancellation or
  retirement waits until the held request has arrived and the CLI's process is listed while the
  operation is still alive; an answered call has the CLI's answer; the login has its page and a
  listed CLI; the owner is killed after a completed turn and a listed CLI. The early Node case only
  shows that Node ran; it does not show that the CLI is absent or that `start` was not yet sent,
  so cancellation with a running CLI rests on the held-lookup case. A CLI version that leaves its
  group fails that test and needs a new decision.
- A survivor also keeps its profile's permission to connect to the launch's relay port after the
  host closed that listener; if an unrelated local service later takes the same port, the survivor
  could reach it. This needs both an escape and a port reuse; noted under the same owner decision,
  not defended.
- Private HOME and TMPDIR keep one path for every launch of a session and role (D3, the child
  area), so a survivor of one launch keeps the profile's permission on the
  directories that the session's next launch uses and can see that launch's files there. This
  needs an escape and is noted under the same owner decision, not defended; the paths are stable
  because a new path per launch changes what the model sees (D3). The directories are emptied once
  the launch is confirmed stopped and made again, empty, at the next launch, so what one launch
  wrote (an input image the CLI keeps below TMPDIR, say) does not stay on disk after it or reach
  the next launch. The transcript directory and the profile store stay at their paths (they must
  persist); a survivor keeps access to them, which the threat model lists as not protected. The
  working directory is one for every launch, but no launch can write to it, so it carries nothing
  from one launch to another.

### D5. CI: Nix in the macOS job

- The `macos-seatbelt` job installs Nix (the same pinned `cachix/install-nix-action` as the Linux
  jobs) and builds `.#claude-agent-sdk-bridge` (its check phase runs the bridge's `node --test`
  suite).
- The provider integration suites are compiled for Linux only today (`claude_agent_sdk_sign_in.rs`,
  `claude_agent_sdk_profile.rs`, `claude_agent_sdk_bridge.rs` and the others). They are ported to
  run on macOS against the darwin bundle under Seatbelt, covering every launch mode: run sessions,
  auxiliary and search sessions, the fork, sign-in, the account check, rotation and re-proof,
  resume and restart. The job also runs the storage gate (D2), the boundary and self-check tests
  (D3) and the retirement and survivor tests (D4). An empty test selection fails the job.
- The real-core scenarios in `workbench-host/tests/claude_sdk_setup.rs` and
  `claude_sdk_sign_in.rs` are ported too, so that the production bootstrap, routing and managed
  auth are exercised from managed sign-in through the first inference; the provider suites alone
  install the host services through their fixtures and would pass with the production wiring
  missing.
- The job's path filter adds `sidecars/claude-agent-sdk/`, `crates/providers/src/provider/claude_agent_sdk/`,
  `crates/providers/tests/claude_agent_sdk*`, the SDK parts of `crates/workbench-host/` (code and
  tests) and `crates/routing/`, `flake.nix` and `flake.lock`.
- **Wall-time condition (owner decision 5).** The macOS job runs in parallel with the Linux jobs,
  so it adds no wall time as long as it finishes before the longest Linux job, which is the
  critical path of a CI run. Condition: **the macOS job, including Nix, the bridge build and the
  SDK tests, stays at or under the current Linux critical path.**
- **Amended by the owner (2026-12-27, B2): the macOS jobs start after the cheap Linux gates.** The
  macOS concurrency limit, not the wall time, became the bottleneck, and 8% of the macOS runner
  time of 2026-12-24 to 12-26 went to runs whose lint, quick-checks, scope-gate,
  docs-schema or dylint failed (the first three end early enough for the macOS jobs to wait for
  them; docs-schema and dylint do not). Every macOS job (this one and the two of ADR 0054) now needs
  `lint`, `quick-checks` and `scope-gate`; on a pull request it runs only when all three succeeded,
  and a `main` push runs it whatever they report (a job's needs cannot differ by event, so the push
  waits for them too). The macOS work of a run therefore starts when those gates end, about 7 to
  12 minutes into an uncontended run, instead of at its start. The owner accepted that delay: the
  condition above is now counted from the end of those gates, so a run that does not wait for a
  macOS slot may finish that much later than its Linux critical path.
- **Measured** (`gh`, the seven most recent successful `ci.yml` push runs on `main`,
  2026-12-21 15:02Z to 2026-12-22 09:18Z):

  | Run | `macos-seatbelt` | Longest Linux job |
  |---|---|---|
  | 50829009624 | 1m02s | 30m55s, `tests (runtime 5/5)` |
  | 50869861786 | 1m12s | 37m09s, `tests (runtime 2/5)` |
  | 50911773682 | 0m48s | 36m20s, `tests (runtime 3/5)` |
  | 50963571837 | 6m29s | 39m27s, `tests (runtime 1/5)` |
  | 50977236085 | 6m34s | 28m19s, `tests (storage-tools 1/2)` |
  | 51002337937 | 7m41s | 38m39s, `tests (runtime 1/5)` |
  | 51020417710 | 8m09s | 36m10s, `tests (runtime 3/5)` |

  The Linux critical path was 28m19s to 39m27s (median 36m20s), always a `tests` shard. The
  macOS job took 6m29s to 8m09s in the four latest runs, which ran its full suites; the three
  earlier runs of about one minute ran a smaller job and are not used. The budget is therefore
  about 28 minutes, the shortest critical path measured, leaving about 20 minutes for the
  additions.
- **Estimate against the budget.** Nix on the macOS runner (about 1 to 2 minutes), the bundle
  (about 1 to 3 minutes; the Linux build takes 18 s, but the darwin CLI tarball is 163 MB and
  `nodejs-slim_24` comes from the binary cache) and compiling and running the provider and
  real-core suites (about 3 to 5 minutes with the shared Rust cache) give about +5 to +10 minutes,
  a job of about 12 to 18 minutes: inside the budget. The repository is public, so standard macOS
  runners are not billed; the remaining cost is the macOS concurrency limit.
- **If the job would exceed the critical path**, in this order: (1) cache the bundle and its
  closure between runs (a Nix store cache keyed by `flake.lock` and `pin.json`, so an unchanged
  pin is not fetched or built again); (2) narrow the path filters per step, so that the SDK steps
  run only when SDK paths change and the Seatbelt steps only when theirs do; (3) split the job
  into two parallel macOS jobs (Seatbelt suites and SDK suites), within the macOS concurrency
  limit. The longest job's duration is a proxy for the critical path (queueing and job
  dependencies also count), so step 3 of the plan records the macOS job's completion time against
  the completion of the last Linux job of the same run, and every later step that changes the job
  records it again.
- **Required check.** With that condition met, the macOS job is a required check for the SDK paths
  above, which D1 needs so that only a verified darwin pin is embedded.

## Implementation plan

Each step is one PR; Linux behaviour does not change. Step 1 decides whether to continue; step 6
decides whether to offer the platform.

1. **Storage feasibility.** The `security` stand-in and the storage gate of D2 with its negative
   control, under a test profile (not yet the product launch). If (a) to (c) fail, stop and return
   to the owner; nothing else is built.
2. **Packaging (D1)**: darwin flake outputs with the pin as `candidate`, the `bundle.json` schema,
   and the embedding and install checks, which embed nothing until the pin is `verified`.
3. **CI (D5)**: Nix and the bundle in the macOS job, so that every later step runs on it, with the
   job's measured time recorded against the Linux critical path of the same run (owner
   decision 5).
4. **Host integration**: the darwin retirement evidence, the launcher's group wait and the restart
   record (D4), the cancellable auxiliary launch through the ADR 0052 launcher, the host loopback
   relay listener replacing the relay socket on macOS, the bridge's frame-first start-up and
   self-check (D3), the core-alive checks without `/proc`, and the production wiring (bootstrap
   host services, routing factory, managed auth area) on aarch64-darwin, still behind the
   `candidate` pin and one platform switch (`claude_agent_sdk::PLATFORM_ENABLED`), off on macOS
   until step 6. A sign-in's login and check keep their short socket area on macOS, where it
   holds the boundary's Unix probe instead of relay sockets.
5. **Product boundary and suites**: the dedicated profile, the sign-in listener rule, the Mach
   measurement, the exec allowlist, the survivor test, the ported provider and real-core suites for
   every launch mode, and the darwin rejected-batch verification for `rejection.rs`. The probe
   window closes when the bridge's first frame arrives: what reached a probe by then refuses the
   launch, and nothing listens after it.
6. **Real-account check, then enablement.** With the pin still `candidate`, a user-approved check
   on macOS with a locally built core (the open question), recorded without identifiers. Only after
   it, a PR promotes the pin to `verified` (the macOS job passing every gate on it), turns the
   platform switch on for aarch64-darwin and adds the user documentation of the level and gaps. Any cache measurement for a default switch stays as ADR 0048 Appendix A requires; this
   check does not replace it.

## Owner decisions

Decided by the owner on 2026-12-22, from the recommendations in this ADR:

1. **Guarantee wording.** ADR 0052 owner decision 1 extends to this child: on macOS, the Claude
   provider's settings and the core status say that the inference child runs under the weaker
   macOS sandbox.
2. **Escaped descendants and retirement evidence.** ADR 0052 gap 2 is accepted for the inference
   child, with the exec allowlist and the survivor test (D4): on macOS "the tree is gone" means that
   every process that stayed in the launch's group is gone, not that no descendant left the group,
   for every ADR 0048 operation that waits for it, including the observed-429 summary case.
   Process tracking is not required first.
3. **The `security` stand-in** is accepted, with the per-pin storage gate (D2). A pin whose gate
   fails gets no darwin entry (D1).
4. **Loopback exceptions.** Both are accepted (D3): every launch may connect to the one loopback
   port the host bound for the relay, and the sign-in launch may bind and accept on loopback for
   the CLI's callback listener.
5. **CI**, accepted on a condition: the added macOS work must not lengthen the overall CI wall time
   much compared with the current Linux CI. The macOS job, including the bridge build and the SDK
   tests, stays at or under the current Linux critical path; the measured numbers, the budget and
   the steps taken if it would exceed it are in D5. Under that condition the macOS job is a
   required check for the SDK paths. Amended on 2026-12-27: the macOS jobs start after the cheap
   Linux gates, and the condition is counted from the end of those gates (D5).

## Open question for the owner

- **Real-account check on macOS** before managed profiles are offered there: one user-approved
  sign-in, two turns and one observed refresh, recorded without identifiers (plan step 6).
  *Recommended: yes.* Answered: the owner approved it on 2026-12-24, narrowed to one short turn to
  spend as little usage as possible; it passed the same day (below).

### Real-account check (step 6)

*What runs.* `crates/providers/tests/claude_agent_sdk_real_account.rs`, an ignored test run by hand
on an Apple Silicon Mac outside any other sandbox, with the locally built aarch64-darwin bundle of
the pin (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and an exchange directory
(`EVORCH_REAL_ACCOUNT_DIR`). In a fresh configuration directory below `/private/tmp` it signs in
through the product path (the pinned CLI's `auth login` in the product profile behind the relay):
it writes the authorize URL to the exchange directory and waits up to 30 minutes for the owner to
put the code there, reads and deletes it, exchanges it, checks the account and saves the managed
profile. It then marks the stored access token expired, sends one short turn (`max_tokens` 16)
through the live client, so that the start refreshes first, and checks that the token changed and
expires in the future. Last, it releases the run and checks that no process of any launch is left
and that the run left nothing in the child area, then removes the configuration directory (a
checked removal that fails the test if it cannot finish) and the authorize URL from the exchange
directory. It prints only step names, the number of offered models, booleans and token counts; no
token, account identifier or code is printed or committed.

*What it covers, and what it does not.* The check drives the provider's own sign-in
(`SignInAttempt`, `ManagedProfile`) and live client (`ClaudeAgentSdkClient`) directly, with the
host services the core installs: the real account, the pinned darwin CLI in the product profile,
the relay, the refresh, and the process and child-area cleanup. It does not start a core: the
bootstrap, the managed routing of a configured provider, the Settings sign-in and the runtime
paths above the client are covered offline, against the stand-in hosts, by the host and runtime
suites of the macOS job (`claude_sdk_setup`, `claude_sdk_sign_in`, and the runtime summary,
rejection and unsent suites).

*Temporary storage.* While it runs, the real credential and the account binding exist only in the
temporary configuration directory, and the authorize URL in the exchange directory (it is not a
token). Both are removed when the check ends; the recorded evidence is this section and the
console lines above, which hold none of them.

*Result.* Passed on 2026-12-24 on an Apple Silicon Mac with the 0.3.355 / 2.1.355 darwin bundle
(the CLI hash of `pin.json`): the sign-in proved an account and was saved with no process left;
the turn was answered (958 input and 4 output tokens); the start refreshed the expired credential
(a new access token with an expiry in the future); after the release no process of any launch was
left and the run left no entry in the child area; the temporary profile was then removed (that run
used an unchecked removal; it was confirmed afterwards that no temporary directory was
left, and the check now verifies its removal itself). Earlier
attempts the same day are not counted: three waits ended without a code, and one signed in and was
then refused by the bridge before any request because the check sent an empty tool catalog (fixed
in the check). This is the check that the plan required before the switch was turned on.

## Consequences

- Apple Silicon Macs that install evorch through Nix can use a Claude subscription on the SDK
  backend at the macOS guarantee level; Intel Macs and non-Nix installs cannot.
- The macOS credential path is the same file store and host checks as Linux. evorch's child never
  uses a Keychain, and evorch never reads or writes the user's Claude Code login.
- Each pin update needs the macOS gates to pass before its darwin entry changes, and carries a
  second CLI hash.
- The macOS CI job becomes longer, needs Nix and becomes a required check for SDK changes.
- The ADR 0048 host code gains a second platform for process-tree evidence, auxiliary launches and
  the relay.

**Related:** ADR 0008, 0021, 0045 §5, 0048, 0052.
