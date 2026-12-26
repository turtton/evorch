# ADR 0052: Add a Seatbelt (sandbox-exec) tool sandbox backend for macOS

## Status

Accepted (2026-12-20). Steps 1 to 10 are implemented; production on macOS is on since step 8b-2,
the network escalation since step 9 and `run_js` since step 10. No step is open: step 11 (Claude
Agent SDK child) moved to a separate ADR that extends ADR 0048 (owner decision). It follows up
[ADR 0021](0021-bwrap-linux-sandbox.md), which left macOS and Windows implementations for later, and
[ADR 0009](0009-platform-linux-first-gui-only.md), which planned macOS (Seatbelt) for after Linux.
The owner has decided the guarantee level (macOS is an explicitly weaker level than Linux), loopback,
escaped descendants, Homebrew prefixes and the validation gate; see [Owner decisions](#owner-decisions).

Amended on 2026-12-26: in `yolo`, every agent `shell` command runs on the host, without Seatbelt ([ADR 0055](0055-yolo-without-sandbox-and-destination-checks.md)).

## Context

A configured core cannot run tools on macOS. `ExecutionComponents::production_owned`
(`crates/workbench-host/src/bootstrap/components.rs`) always calls `BwrapSandbox::detect_owned`, the
planned bootstrap builds a `PlannedBwrap` (`crates/workbench-host/src/bootstrap/mod.rs`), and per-run
sandboxes come from `OwnedBwrapFactory` and `BwrapFactory` (`crates/runtime/src/network.rs`). All of
them fail closed when bubblewrap is missing, as ADR 0021 requires. PR #1951 made the unconfigured
core, the CLI and the GUI start on macOS and gated the bwrap tests to Linux. It did not add a backend.

### The sandbox abstraction today

- `Sandbox` (`crates/sandbox/src/exec.rs`) turns a `CommandSpec` into a `WrappedCommand` (program,
  arguments, environment, `inherit_env`). `with_network_access()` returns the same filesystem sandbox
  with the network, and fails closed by default. Tool children start through the typed owners in
  `sandbox::owned` with the wrapped command.
- `SandboxBoundary` (`crates/sandbox/src/boundary.rs`) is the one description of what a run may see.
  The bwrap mount plan (`boundary/mounts.rs`) and the direct file-tool path check are both derived from
  it ([ADR 0033](0033-file-tool-path-boundary.md)). It holds the project root, the system paths (today
  always the Linux `DEFAULT_RO_BINDS`: `/usr`, `/bin`, `/lib`, `/lib64`, `/etc`, `/nix`), read-only and
  read-write regions, the project allowed directories ([ADR 0032](0032-project-allowed-directories.md)),
  the thread read-only directories with their pinned device and inode
  ([ADR 0051](0051-thread-read-only-directories.md)), the scratch, the Cargo and rustup caches, the host
  HOME for mirrors, and `scratch_only_writes` for the Planner.
- The mount plan is ordered, and a later mount wins where two overlap: system paths, the scratch at
  `/tmp`, early cache projections, allowed directories, cache overlays, HOME mirrors, the scratch at its
  host path, read-only regions, thread read-only directories, late cache projections, read-write
  regions, and the project root last.
- Unisolated paths are explicit: the reviewed escalation (`composition::unsandboxed`, and the pinned
  host launch built in `tools/src/tools/shell.rs`) and `DirectSandbox::new_unchecked()`, a public but
  explicitly named opt-out used by tests and by evaluation's `DirectUnchecked` mode.

### Every production constructor of a bwrap sandbox

| Constructor | Use | Plan on macOS |
|---|---|---|
| `ExecutionComponents::production_owned`, `PlannedBwrap` (bootstrap), `OwnedBwrapFactory`, `BwrapFactory`, `network::build_sandbox` | The shell, git diff and the other tool children of agent runs | Seatbelt (this ADR) |
| `composition::production_sandbox` (`ToolExecutor::with_production_sandbox`) | Executor built from a configuration, tests | Seatbelt, through the same platform function |
| `MinimalSandbox` (`run_js`, [ADR 0039](0039-js-code-mode-tool.md)) | One prebuilt worker with nothing from the host | Its own Seatbelt profile since step 10; see [The `run_js` worker](#the-run_js-worker) |
| `InferenceSandbox` ([ADR 0048](0048-claude-subscription-agent-sdk.md)) | The Claude Agent SDK child behind the egress relay | Stays unavailable; a separate ADR extending ADR 0048 (step 11) |
| `eval/src/runner.rs` measurement, `runtime/src/runtime/benchmark.rs`, `evorch-offline` benchmark verifier | Evaluation and benchmarks, all with `isolate_processes` | Stay Linux-only: they rely on the PID namespace, which Seatbelt cannot give (gap 2) |

### What bwrap guarantees for the ordinary shell, and the tests

This table covers isolated shell and git execution. `/dev` and `/proc` are mounted in addition to the
boundary, and the PID namespace is opt-in.

| Guarantee | How bwrap provides it | Tests |
|---|---|---|
| Fail-closed detection | `probe` runs `bwrap --ro-bind / / --unshare-net --die-with-parent true`; any failure is `BwrapUnavailable`, no fallback | `bwrap.rs` unit `missing_program_fails_closed`, `composition.rs` `*_propagates_fail_closed`, `session.rs` `fails_closed_when_wrapping_is_denied`, `owned.rs` `spawn_sandboxed_starts_nothing_when_wrapping_is_denied_or_the_fence_is_closed`, `startup.rs` `before_initialization_even_execution_attempts_cannot_probe` |
| Only the boundary is visible | A new mount namespace with the boundary's mounts (plus the directory skeleton bwrap creates for mount points) | unit `bwrap_mounts_exactly_the_boundary_regions`, `tests/bwrap.rs` `credentials_are_isolated` |
| Writes only where the boundary allows, in mount order | `--bind` and `--ro-bind`, later mounts win; separate mounts also make `link` and `rename` across regions fail with `EXDEV` | `writes_are_scoped_to_workspace`, `rw_binds_ordered_after_ro_binds`, `two_layer.rs` `approved_bwrap_write_is_confined_to_workspace`, `home_mirrors.rs` `scratch_only_writes_confines_every_write_to_the_scratch` |
| Private HOME and `/tmp` | The scratch at its host path and at `/tmp`; HOME is `/tmp/home`; caches and HOME mirrors of allowed directories are aliased into it, an explicit mirror winning over a cache alias of the same subtree | `scratch_survives_calls_and_relative_cwd_is_workspace_based`, `configured_scratch_is_shared_at_its_host_path_and_tmp`, `nested_evorch_outputs_go_to_the_writable_scratch`, `home_mirrors.rs` (all four) |
| Automatic caches readable, not writable, without credentials | Only `registry/index`, `registry/cache`, `registry/src`, `git/db`, `git/checkouts` and `bin` of `CARGO_HOME`, and `toolchains` and `settings.toml` of `RUSTUP_HOME`. An explicitly allowed directory may still expose more | `cargo_cache_is_readable_without_credentials_and_cannot_be_modified`, `cargo_builds_cached_dependency_offline_inside_sandbox` |
| Allowed and thread read directories follow access and the current declaration | `LivePaths` read once per wrap; thread directories re-checked against their pinned identity | `allowed_directories_follow_access_and_the_current_declaration`, `runtime/tests/allowed_directories.rs`, `runtime/tests/thread_read_dirs.rs` (the bwrap cases) |
| Network denied by default, all or nothing | `--unshare-net`: a new network namespace whose only interface is a private `lo`, which bwrap brings up with 127.0.0.1 (see [Loopback on Linux](#loopback-on-linux)) | `network_is_denied`, `allow_network_omits_unshare`, `network_only_variant_preserves_every_other_boundary` |
| Environment is an allowlist | `inherit_env: false`; `PATH`, `TERM`, `LANG`, `LC_ALL` and the caller's explicit `extra_env`; HOME, TMPDIR, `CARGO_HOME` and `RUSTUP_HOME` forced; `EVORCH_OUTPUT_DIR` defaulted to the scratch | `credentials_are_isolated`, `host_environment.rs` |
| Approval and isolation are separate layers | An approved call still runs inside the sandbox; only a reviewed escalation runs on the host | `two_layer.rs`, `runtime/tests/shell_escalation_bwrap.rs` |
| Host processes hidden (opt-in; with `scratch_only_writes` and in evaluation) | `--unshare-pid`: no `/proc/<pid>/root` or `/cwd` path leads around the mounts, and descendants die with the namespace | `private_process_namespace_hides_host_root_and_cwd` |
| Children die with the core | `--die-with-parent`; the Linux process guard kills every owned group when the core dies | `owner_death.rs` (Linux) |
| Only standard streams are inherited | The Linux guard's launch policy | `launch_policy.rs` `bwrap_commands_do_not_inherit_descriptors` (Linux module) |
| Browser upload staging is not visible | Not in the boundary | `runtime/tests/browser_upload_bwrap.rs` (Linux, not ignored) |

### Loopback on Linux

Checked in the code and in the bubblewrap 0.11.2 source (the version evorch pins as its fallback):

| Mode | Linux behaviour |
|---|---|
| Isolated shell (default) | `--unshare-net`. bwrap's `loopback_setup` (`network.c`, called from `bubblewrap.c` whenever the network is unshared) gives the new namespace's `lo` the address 127.0.0.1/8 and sets it up. A command can start a server on loopback and connect to it, but it cannot reach anything listening on the host's loopback: `network_is_denied` connects to a host listener on 127.0.0.1 and expects failure. |
| Network escalation (`with_network_access()`) | No `--unshare-net`: the host network namespace, so the host loopback and every service on it are reachable. It is a reviewed escalation. |
| `run_js` (`MinimalSandbox`) | `--unshare-net`, so also a private, working loopback. The comment in `tests/minimal_sandbox.rs` says that `lo` "is down"; that disagrees with the bwrap source, and the test only checks the interface names. |
| Claude Agent SDK child (`InferenceSandbox`) | `--unshare-net`, private loopback; the only way out is the relay's Unix socket. |
| Evaluation and benchmarks | The isolated shell configuration with `isolate_processes`; private loopback. |

So Linux allows loopback in every mode, but in the isolated modes it is a private loopback that cannot
reach host services. Seatbelt has no private loopback; see the loopback section of the decision.

On macOS the typed owners use the non-Linux adapter (`crates/sandbox/src/process.rs`): a new session
and process group, and nothing else. It does not close inherited descriptors and nothing kills the
children when the core is killed. Both must be fixed before any sandboxed tool runs there.

## Options considered

### A. Seatbelt through `/usr/bin/sandbox-exec` with a generated SBPL profile (recommended)

Seatbelt is the macOS kernel sandbox. `sandbox-exec` applies a profile written in SBPL to itself and
executes the command; the profile is inherited by every descendant and cannot be removed. The man page
has called it deprecated since macOS 10.12, but it is still shipped and SIP-protected, and current
tools use it: the Codex CLI and Claude Code's sandbox runtime for commands, Nix for Darwin builds and
Bazel for local sandboxing. Chromium and the App Sandbox use the same kernel policy through
`sandbox_init` APIs.

Checked on this machine (macOS 26.7.3) with a `(deny default)` profile that allows reads of system paths
and reads and writes of a workspace and a scratch. These are observations that guide the design; each
one becomes a test, and none is treated as proof by itself:

- reading a 0600 file outside the profile, and writing outside it, fail with `EPERM`;
- a symlink in the workspace to an outside file cannot be read through: rules apply to the resolved
  path;
- `ln` into the workspace is refused when the source is outside the profile, when it is in a read-only
  region, and when it is in a read-only directory nested in the workspace; renaming that nested
  directory out is refused; an explicit `(deny file-write* ...)` after a broader allow wins;
- a TCP connection to a listener on the host's `127.0.0.1` fails with `EPERM`;
- `security find-generic-password` cannot reach the keychain;
- `ps -ax` lists no other process, and `kill -0` on the parent fails;
- a grandchild inherits the profile;
- `sandbox-exec` inside a sandboxed process fails with `sandbox_apply: Operation not permitted`
  (exit 71);
- launching through `sandbox-exec` costs about 25 ms more than a direct exec (50 runs of
  `/usr/bin/true`: 2.07 s against 0.86 s, with Defender active).

What it can and cannot match:

| Area | Seatbelt |
|---|---|
| Filesystem | Path rules evaluated at each access, not a namespace. Paths outside are refused, not absent. |
| Overlap | The last matching rule wins for each operation. An `allow file-read*` does not take away an earlier write grant; a read-only region needs an explicit `deny file-write*`. |
| Remapping | None. A path can only be allowed or denied where it is. |
| Network | `network-outbound`, `network-inbound` and `network-bind`, with filters for remote IP, local IP and Unix socket paths. Loopback can be denied but not made private. |
| Processes | `process-info*` and `signal` can be limited to `(target same-sandbox)`. No PID namespace. |
| Per-user services | `mach-lookup` and Apple Events are separate operations and are denied by `(deny default)`. |

### B. App Sandbox

Entitlement-based, needs a signed app bundle and a per-app container, and grants paths outside the
container only through user-chosen security-scoped bookmarks. It applies to the app as a whole, not to
one command with one run's boundary, and is not meant for compilers, Nix and arbitrary developer tools.
Rejected.

### C. Endpoint Security

A client can authorize `exec`, `open` and similar events and sees every `fork` and `exit`. It needs a
system extension, an Apple-granted entitlement, notarization, root and user approval, and adds latency
to the whole system. Rejected as the backend; kept as a possible later answer to process tracking.

### D. A Linux VM or container (Virtualization.framework, Apple `container`, Lima, OrbStack, Docker Desktop)

Reusing bwrap in a Linux guest matches every guarantee. But the agent then builds and tests Linux
binaries, not the macOS program the user develops; the workspace crosses a virtiofs share; the guest
needs its own Nix store, caches and memory; and evorch would depend on a VM manager it does not control.
It is a valid way to run evorch on a Mac today in another shape: the whole core in a Linux VM with the
GUI as a client ([ADR 0045](0045-single-core-and-client-protocol.md)), or federated
([ADR 0050](0050-core-federation-for-cluster-lanes.md)). Rejected as the macOS tool sandbox; it is the
recommended setup for users who need the full Linux guarantees.

### E. Others

- **`sandbox_init_with_parameters` called directly** instead of `sandbox-exec`: the same policy and
  SBPL, a private API, one exec fewer. Kept as a fallback if `sandbox-exec` is removed while the kernel
  policy stays.
- **`pf` or a Network Extension content filter**: global or needing a system extension. Rejected;
  per-host allowlists use the proxy approach of ADR 0048.
- **No sandbox on macOS, approval only**: contradicts ADR 0021. Rejected.

## Decision

### Guarantee level

macOS is offered as an explicitly weaker guarantee level than Linux. The Seatbelt backend keeps the
fail-closed rule, the two layers, the environment allowlist and the filesystem boundary, but it cannot
give the namespaces bwrap gives, and the gaps listed below are part of the product, not defects to be
hidden. User-facing wording must say so wherever the sandbox is named:

- **Configuration documentation** (`docs/config/evorch-core.md`): a section on the tool sandbox per
  platform says that Linux uses bubblewrap and macOS uses Seatbelt, that the macOS sandbox is weaker,
  and lists the gaps. Until step 8 it says that a configured core has no tool sandbox on macOS.
- **The GUI**: on macOS the sandbox is labelled "macOS sandbox (Seatbelt), weaker than the Linux
  sandbox" where the sandbox or the escalation modes are shown, with a link to that section.
- **The core**: its status and its startup log name the backend and the level (for example
  `sandbox: seatbelt (reduced guarantees)`), so the CLI and support reports show it.
- No configuration key makes macOS claim the Linux level.

Add `SeatbeltSandbox`, a macOS implementation of `Sandbox` for the ordinary shell and git children,
launched through `/usr/bin/sandbox-exec` with a profile compiled from the same mount plan that bwrap
uses. Linux keeps bwrap unchanged. Every other constructor in the table above stays unavailable on
macOS until its own design lands. The production path on macOS stays disabled until the process,
descriptor and PTY requirements below are met (implementation step 8).

### Composition

- One platform function returns `Arc<dyn Sandbox>`: bwrap on Linux, Seatbelt on macOS, unavailable
  elsewhere. It has an owned form that takes the spawn ledger and a standalone form for the callers
  that have none today (`BwrapFactory`, `network::build_sandbox`, `composition::production_sandbox`).
- `PlannedBwrap` becomes a backend-neutral planned sandbox that keeps its invariants: no probe before
  the durable Ready gate, and no probe after the ledger fence is closed.
- The configuration type (today `BwrapConfig`) becomes backend-neutral. `SandboxError` gets a
  backend-neutral unavailable variant so that macOS messages do not name bwrap.
- `SandboxBoundary::new` selects the platform's system regions, so that the file-tool check and the
  shell use the same regions (ADR 0033). Operation-specific exceptions (device nodes, metadata reads of
  ancestors) are listed in the compiler and do not widen the file-tool check.

### Fail-closed detection

- Only `/usr/bin/sandbox-exec` is used, never a `PATH` lookup.
- Detection runs a probe through the typed owners: the profile compiled for a fixed minimal boundary,
  running `/usr/bin/true`. Compilation errors, application errors and target failures are reported
  separately. When application fails with `EPERM`, the message names nesting inside another sandbox
  (Claude Code, Codex, a Nix Darwin build) as a likely cause and shows the actual error. Every failure
  leaves tools disabled.

### Boundary snapshot and compilation

- Each wrap first builds an immutable snapshot of the boundary, the same one the mount plan reads
  today: `LivePaths` is read once, declarations are used as the host canonicalized them, and thread
  read-only directories pass the existing `ThreadReadDirectory::is_current` check (device and inode,
  and for a private attachment directory also owner and mode `0700`). A changed or missing thread root
  is left out; it is never resolved again into a different grant. Missing optional regions and missing
  automatic caches are skipped as in bwrap (the cache check is separate from `optional`, as in
  `argv_for_mounts`); a missing required root is an error.
- The file-tool check and the compiler both use the snapshot's validated canonical roots and do not
  resolve them again (today `region_access` canonicalizes each root on its own; that changes to read
  the snapshot). Tests cover a permission change, a replaced root and a symlink substitution of a
  thread directory, both between two wraps and after a snapshot was taken.
- Tests cover empty and partly populated automatic caches: the launch succeeds and no rule is emitted
  for a missing cache.
- The macOS system regions are resolved once at startup to their real paths (`/tmp` is
  `/private/tmp`, `/var` is `/private/var`, and TMPDIR lives under `/private/var/folders`).
- A pure compiler turns the snapshot into SBPL text and parameters. It takes the host-path mounts of
  the mount plan in their order and emits, for each, `allow file-read*` and either
  `allow file-write*` (read-write) or `deny file-write*` (read-only). Because the last matching rule
  wins for each operation, this gives the same effective access as "a later mount wins", including the
  project root last and thread directories after allowed directories.
- Paths reach the profile only as `-D NAME=value` parameters referenced with `(param "NAME")`, never
  spliced into SBPL source. The profile is passed with `-p`, so there is no profile file to replace.
- Regions are deduplicated deterministically. The total size of the profile, parameters, the user's
  command and the environment is checked against `ARG_MAX` before launch; a boundary that does not fit
  is an error that names the cause, and nothing is truncated.

#### Who the boundary defends against

The adversary is the sandboxed process and everything it starts. Nothing it does under its profile
may widen what the declaration grants. That covers renaming, linking or re-spelling a region root
(case or Unicode normalization on APFS), whether to affect its own accesses, a later command's
snapshot, or a host file-tool call it races. Identity checks (device and inode) may only take access
away; they never grant a path more than its declared region does. Changes made outside the sandbox by
the user or other host processes are followed as path changes, including between a call's snapshot
and its open: permissions are declared by path, and such actors already hold the access they would
gain.

Seatbelt allows a process that may write the parent to rename a read-only root when only the case or
the Unicode normalization of its name changes, because the volume treats both names as the same path.
The renamed directory stays read-only under every spelling: the running profile still matches it, and
a later snapshot keeps a pinned thread directory at its new spelling (`ThreadReadDirectory::current`).
A file-tool call whose regions were resolved before such a rename gives a location that reaches a
region's directory under another name no access at all, and its walk refuses such a directory; it
never lends that region's access to the new name.

### The profile

`(deny default)`, then:

1. **Execution.** `process-fork`, `process-exec`, the reads needed to map executables and libraries,
   a reviewed set of `sysctl-read` names, and writes to `/dev/null`, `/dev/zero` and similar nodes. The
   minimum is established by running representative workloads (shell, git, Cargo build and test, a Nix
   devShell tool, the Xcode or Command Line Tools compilers), and each exception is listed with its
   reason.
2. **Processes.** `process-info*` and `signal` only for `(target same-sandbox)`.
3. **System reads.** Narrow subtrees, for example `/usr/bin`, `/usr/lib`, `/usr/libexec`, `/usr/share`,
   `/bin`, `/sbin`, `/System/Library`, the Cryptex paths, `/private/etc`, the dyld and timezone
   databases, the selected developer directory, `/nix/store`, and the Homebrew prefix (below). Not
   `/System/Volumes/Data` or other volume paths under `/System/Volumes`. Each exclusion has a test.
   - **Homebrew** (owner decision): the Homebrew prefix is readable and executable by default, and
     never writable, so tools installed with Homebrew work without configuration. The prefix is
     `/opt/homebrew` on Apple Silicon and `/usr/local` on Intel. Inside it, `var/` is excluded: it holds
     the data of Homebrew services (PostgreSQL, MySQL, Redis databases, logs), which no tool needs to
     run. `brew install` inside the sandbox fails because nothing there is writable.
   - What this exposes: every installed formula and cask, and `etc/` under the prefix, which can hold
     service configuration with passwords. On Intel, `/usr/local` also holds whatever other installers
     put there, and all of it becomes readable.
   - Opt-out: one setting (for example `sandbox.macos.homebrew = false` in the user configuration)
     removes the prefix from the system regions; a user can then declare the parts they need as allowed
     directories (ADR 0032). The setting only narrows the boundary.
   - These regions are part of the platform system regions, so file tools see the same boundary.
     Enforcing them needs one addition to the boundary: an excluded region, a third kind next to
     read-only and read-write, which removes access below a path. The prefix is a read-only system
     region and `<prefix>/var` an excluded region placed right after it; Seatbelt gets
     `deny file-read* file-write*` for the exclusion, and the file-tool check (`region_access`) refuses
     paths below it. Both follow the mount order, so a region the user declares later (an allowed
     directory, or a project root inside the prefix) still wins, as any later mount does on Linux. The
     owner decision covers what evorch grants by default; an explicit declaration is the user's own
     grant, and the GUI's allowed-directory dialog warns when a declaration overlaps the prefix.
     Tests cover an allowed directory and a project root that overlap the prefix and `var/`, and the
     opt-out, for both the shell and the file tools.
4. **Metadata of ancestors.** `file-read-metadata` on the ancestors of each allowed region, as literal
   paths, so that `getcwd`, `realpath` and module resolution work without listing or reading those
   directories. No global metadata read.
5. **Boundary regions**, compiled as above.
6. **Mach services and Apple Events.** An allowlist of exact service names, per variant, needed by
   ordinary command-line tools (for example user and group lookup through `opendirectoryd`, and
   logging), each with a reason and a test. The keychain (`com.apple.SecurityServer`), Launch Services,
   the pasteboard and Apple Events stay denied. The exact list is a gate for enabling production
   (step 8), not an example. Mach port rights are separate from file descriptors, so descriptor closing
   does not limit them. Before executing the target, the launcher resets the task's exception ports and
   registered ports to null, so the target keeps only the bootstrap port, and every service reached
   through it goes through the `mach-lookup` rule. A test installs an exception port and a registered
   port in the launcher's parent and checks that the target cannot use them. Access that remains through
   an allowed service is listed in the documentation.
7. **Network.** Nothing in the isolated sandbox, Unix sockets and loopback included (owner decision;
   see below).
8. **Terminal.** A PTY job receives its terminal as standard streams that are already open. Two base
   rules, with no parameter, cover it:
   - `file-read* file-write-data file-ioctl` on `/dev/tty`, so the job can open its controlling
     terminal;
   - `file-ioctl` alone on `^/dev/ttys[0-9]+$`, for the ioctls on the terminal it inherited.
     Reading, writing and resizing that terminal need no rule. Setting its modes and the job-control
     ioctls (`TIOCSPGRP` and the like) do: without the rule, an interactive shell starts with "no job
     control" and `stty` cannot set modes.

   No rule opens a numbered terminal, for reading or for writing, and an ioctl needs a descriptor, so
   another terminal stays closed to the job. The terminal test opens a terminal that the owner can open
   read-write, read-only and write-only, and each open fails inside the sandbox. A job that is handed a
   descriptor of another terminal could use ioctls on it; nothing in evorch hands one out. Job control
   lets a shell job move to its own process group, which is the escaped-descendant case below and is
   handled there. The plan's fallback (allocate the PTY before the profile is compiled and pass its
   device as a parameter, changing the order in `shell.rs`) was not needed (step 6).

As built (step 8a):

- **Mach allowlist.** Measured with the shell, git, Cargo, the compilers, Python, Perl, `make`,
  `sqlite3`, `ssh`, `tar`, `zip` and Node under the profile, the only failures were user and group
  names (`whoami` printed the uid, Python's `pwd` raised). The allowlist is exactly
  `com.apple.system.opendirectoryd.libinfo` and `com.apple.system.opendirectoryd.membership`, in
  the base rules; the reviewed-rules test refuses any other name or filter. Logging, notifications
  and preferences (`cfprefsd`) are not needed by those tools and stay denied: `defaults` and other
  CoreFoundation tools fall back to reading their files, and log messages are dropped. `ps` and `top`
  (setuid) do not run under the profile, which matches the hidden process table. Tests: user and
  group names resolve as on the host; a password item of a keychain file in the workspace (so the
  file itself is readable) is read by the host and not by the sandboxed command, because both need
  `com.apple.SecurityServer`; `lsappinfo` reaches Launch Services from the host and not from the
  sandbox. Apple Events and the pasteboard have no rule and no separate test.
- **Inherited ports.** The launcher sets every task exception port to null and registers no ports
  (`task_set_exception_ports`, `mach_ports_register`) before it reports ready, and refuses to
  continue if either call fails; the target inherits that state. The test installs an exception port
  and a registered port in the owner and has a probe report what it holds: a child started directly
  (the positive control) holds both, the target started through the launcher neither.
- **`xcrun` cache.** The `xcrun` shims (`make`, `python3`, `cc`) cache into the host's per-user
  temporary directory, which the profile does not let them write, and printed an error on every run.
  The wrap sets `xcrun_db` to a file in the scratch unless the command sets it.
- **Homebrew regions.** The prefix is the architecture's prefix when it is a real directory holding
  `bin/brew`, so an Intel `/usr/local` without Homebrew grants nothing. The excluded region is a
  region whose access is `None`: `BoundaryRegion`, `SnapshotRegion` and the file tools' resolved
  regions carry `Option<PathAccess>`, so every consumer treats it as outside the boundary, the
  compiler emits `deny file-read*` and `deny file-write*` for it, and it takes part in the last-wins
  order like any region. bubblewrap covers an excluded region with an empty tmpfs (Linux builds
  none; its unit tests run on macOS too).
  `sandbox.macos.homebrew` is applied once per process, before the first boundary, through
  `sandbox::set_homebrew_regions`, because the system regions are resolved once per process; a
  changed value applies after the core restarts, and the core logs that. Tests: the compiler's
  effective access and the file-tool selection for a later region inside the excluded one, prefix
  detection, and real profiles on the host's Homebrew (a Homebrew tool runs, nothing under the
  prefix can be written, `var/` cannot be listed, and with the opt-out the prefix cannot be listed).
- **Wording.** `sandbox::platform::description()` names the backend and its level, and the core
  logs it at startup (`tool sandbox backend`); until step 8b it says that the `seatbelt (reduced
  guarantees)` backend is not enabled. The status field of the protocol comes with the GUI label in
  step 8b. `docs/config/evorch-core.md` has the macOS section with the gaps and the root listing.
- **Folded in from the step 7 review.** The scratch layout no longer precreates `.cargo` in the
  private HOME on macOS, so an explicit `~/.cargo` allowed directory is linked in its place (tested
  across two wraps); Cargo creates its home itself when nothing is declared. Noted, not changed: two
  processes that reserve a generation of one scratch name in the same minute before either creates
  it get the same path. A preview reservation runs no command, and two owners of one scratch at once
  are excluded by the parent's lease, so this needs two concurrent owners. A project root or allowed
  directory inside the excluded `var/` keeps its own access, but `getcwd` through `var/` itself fails,
  because the exclusion also takes the metadata of `var/` away.

As built (step 8b-1):

- **Harness.** `crates/sandbox/shared-test-support/platform.rs`, included by the sandbox, tools and
  runtime suites, builds the sandbox (bubblewrap through the platform function on Linux; on macOS
  `SeatbeltSandbox` directly until step 8b-2 switches it to the platform function) and fails the test
  when the backend is unavailable. Its contract table holds what differs on purpose: the sandboxed
  `HOME` (`/tmp/home`, or below the scratch), the scratch at `/tmp`, the network variant, process
  isolation, HOME mirrors as links, and subtree overlays. A shared case reads the table and never
  asks the backend. The shared cases are ignored by default (`sandbox-exec` cannot nest) and the
  macOS job runs them with `--run-ignored only`.
- **Kept Linux-only:** `private_process_namespace_hides_host_root_and_cwd` (`/proc`), the Planner's
  `scratch_only_writes_confines_every_write_to_the_scratch` (it needs process isolation; the role is
  unavailable on macOS), `owned.rs` and `owned_pty.rs` (the Linux process guard and pidfds; neither
  has a sandboxed case left, and the Seatbelt PTY cases are in `seatbelt.rs`), and the bwrap case of
  `launch_policy.rs`, which checks that bubblewrap itself hands descriptors on and reads the session
  from `/proc`. The descriptor assertion both backends share is
  `inheritable_descriptors_do_not_reach_a_sandboxed_command`, moved from `seatbelt.rs`.
- **Per backend in the shared cases:** a write to `/tmp` lands privately with bubblewrap and is
  denied by Seatbelt, and neither reaches the host; the network variant runs where it exists and
  fails closed elsewhere; Seatbelt refuses every overlay of `explicit_mirrors_win_over_custom_cache_aliases`.
  The Cargo fork pool case needs Nix store binaries and is left out of the macOS job.
- **Found while moving.** The two escalation cases no longer passed on either platform: the gate now
  needs a run that holds the user's request, so they run one first. The browser upload case runs by
  default on Linux, as before (the runtime CI group has bubblewrap), and in the macOS job on macOS;
  it no longer skips when the backend is missing.
- **Folded in from the step 8a review.** An exclusion that does not exist when the snapshot is taken
  (the Homebrew `var/` before a formula creates it) stays in the snapshot at its path, so a `var/`
  created while a command runs is not readable through the prefix (unit test with a mutation check).
  An explicit `~/.cargo` declared after earlier wraps created the private one fails closed and is
  documented: the private directory holds the earlier wraps' links and may hold what commands wrote,
  and the host does not replace a directory a sandboxed command can write. A new scratch takes the
  link; the shared HOME case checks both. Noted, not changed: a cache directory that is itself a link
  is reached only through its target with Seatbelt (corrected in step 8b-2: bubblewrap does the same).

As built (step 8b-2):

- **Production on.** `sandbox::platform::detect` and `detect_owned` return `SeatbeltSandbox` on
  macOS; `sandbox::platform::backend()` names the backend and `description()` says `seatbelt
  (reduced guarantees)`. Other platforms still fail closed. A closed fence still starts nothing.
- **Core status.** `CoreStatus` has `tool_sandbox` (`bubblewrap`, `seatbelt` or `unavailable`,
  protocol version 64), filled from `sandbox::platform::backend()` in the hello status and the
  status queries. The GUI keeps it in the cache and, for Seatbelt, shows "macOS sandbox (Seatbelt),
  weaker than the Linux sandbox." with a link to the user documentation in the sandbox review card,
  its modal and the escalation dialog.
- **Production-path suites** on the harness: `composition_root.rs` (the wrapped program is
  bubblewrap or `sandbox-exec`), `production_sandbox.rs`, and the sandboxed cases of
  `allowed_directories.rs` and `thread_read_dirs.rs` (read-only errors come from the contract table).
  The macOS job runs them; `withdrawing_a_system_directory_changes_nothing_workers_are_told_or_read`
  stays ignored on Apple systems (`/etc` is a link). The listing cases of `production_sandbox.rs`
  had never run in CI and used the process directory instead of the workspace; they now give the
  executor the workspace, as production does.
- **Linux CI runs the shared suites.** They were ignored and no job ran them. The support group runs
  the sandbox crate's shared suites (flake bubblewrap) and the first runtime shard runs the runtime
  and tools suites (apt bubblewrap), one step each; no job was added.
- **Folded in from the step 8b-1 review.** A tool cache that is itself a link is skipped by
  bubblewrap too, so the shared HOME case now expects the same on both backends: the cache is reached
  through the allowed directory it points to, with its access and thread restriction, and the
  alias reaches nothing. The scratch case checks that a second sandbox sees neither `$TMPDIR` nor
  `/tmp` of the first. The cases that re-run themselves in a child (`credentials_are_isolated`, the
  HOME fixtures, the escalation and runtime cases) fail unless exactly one child test ran.
- **Found while moving.** A HOME mirror whose place an earlier wrap of the same sandbox filled with a
  directory fails closed on Seatbelt, as the explicit `~/.cargo` case does: declaring `~/a` after
  `~/a/b` (whose parent `~/a` the first wrap created in the private HOME) makes later wraps fail
  until a new scratch. Documented, not changed: it fails closed, and a new thread works.

As built (step 9):

- **The network variant.** `SeatbeltSandbox::with_network_access()` keeps the boundary and scratch
  and compiles the launch profile with the network section (`seatbelt/base.rs`, `NETWORK`) last.
  Measured on macOS 26: `network-outbound (remote ip)`, `network-inbound (local ip)` and
  `network-bind (local ip)` for TCP and UDP, loopback included; `network-outbound` to the literal
  `/private/var/run/mDNSResponder` for name resolution; and `mach-lookup` of
  `com.apple.trustd.agent`, the user's trust agent (not the system daemon `com.apple.trustd`, which
  certificate evaluation did not need). `curl` completes a TLS handshake without the agent, but the
  system's URL loading (`nscurl`, and so the Security framework that Go and Rust native TLS use)
  fails trust evaluation without it. The isolated profile has none of these rules.
- **Tests.** `shared_sandbox/network.rs` runs on both backends. Host listeners for TCP and UDP on
  loopback and for Unix sockets inside and outside the boundary are reached only as the variant
  allows, judged on the host side (a held connection or datagram after the command exits). A Unix
  socket inside the boundary is a bound file with bubblewrap and denied by Seatbelt in both
  variants (contract `boundary_unix_sockets`). A command's own loopback server works in the network
  variant, and in the isolated sandbox only with bubblewrap (contract `private_loopback`). On macOS
  only: name resolution, a direct connection to the resolver's socket, and a TLS handshake with `curl`
  and with `nscurl` work in the network variant and fail in the isolated one (needs the internet;
  removing the trust agent rule makes it fail), and host System V shared memory and semaphores stay
  closed in both variants. The contract no longer has `network_variant`; `credentials_are_isolated`
  and the HOME case use the variant on both backends. Profile unit tests check that the variant only
  appends the network section.
- **Linux-only cases left out.** Name resolution and TLS are not asserted on Linux: bubblewrap binds
  `/etc` but not `/run`, where `resolv.conf` points on systemd hosts, which is Linux behaviour this
  step does not change. bubblewrap's shell shares the host's IPC namespace.
- **Folded in from the step 8b-2 review.**
  - The Web page reads the protocol version of a health answer whose hello it cannot decode, so an
    older core shows the reload notice instead of an unreadable answer.
  - The shared HOME case fails explicitly when the cache alias can be read (a negated command does
    not stop `set -e`).
  - `composition_root.rs` checks the wrapped program again.
  - The project settings' add-directory form warns, for a core with the macOS sandbox, when the
    typed directory is at, inside or around `/opt/homebrew` or `/usr/local`.

### Loopback (owner decision)

Linux allows loopback in every mode, but in the isolated sandbox it is private (see
[Loopback on Linux](#loopback-on-linux)). Seatbelt can only allow or deny loopback traffic by address
and port; it cannot give a sandbox a loopback of its own. Allowing loopback in the isolated sandbox
would therefore reach every service on the host's loopback, including evorch's own Web adapter on
127.0.0.1 (port 7878 by default) when the Web adapter is enabled, which has no authentication
(ADR 0045 §5), and the agent Chromium's DevTools port, allocated on loopback while agent Chromium
runs. An unreviewed command could then drive the core and the browser, which is an escalation
without review.

- **Decision (A):** the isolated sandbox denies all loopback. Host services stay unreachable,
  as on Linux; tests that start a local server and connect to it need the network escalation, which on
  Linux they do not. Until step 9 the network escalation was refused on macOS, so between steps 8 and
  9 such tests could not run in the sandbox at all.
- Rejected: (B) allowing loopback while denying the evorch Web port and the DevTools port known
  when the command is wrapped (other host loopback services stay reachable, and a port opened later is
  not covered), and (C) allowing all loopback.
- The network variant matches Linux: the host loopback is reachable after a reviewed escalation.

### The network variant

`with_network_access()` changes only the network section:

- Internet sockets: outbound and inbound TCP and UDP, and binding, loopback included, as on Linux.
- DNS: outbound connection to the one Unix socket `/private/var/run/mDNSResponder`, and no other Unix
  socket. Certificate evaluation: the `trustd` Mach service (as built, `com.apple.trustd.agent`).
  These are the only additions outside the network section.
- Every other Unix socket stays denied, whether or not its path is inside the boundary. On Linux the
  mount namespace hides host Unix sockets that are not in the boundary; on macOS this rule does that
  job, so the core's control socket, the Nix daemon and other host services stay unreachable even with
  network access.
- Tests check both variants against local TCP, UDP and Unix-socket listeners, with a Unix socket both
  inside and outside the boundary, and check that name resolution and a TLS handshake work in the
  network variant and fail in the isolated one. A direct connection to `/private/var/run/mDNSResponder`
  is also tested in both variants, because a resolution can succeed through a cache or another path.

### The `run_js` worker

Step 10 gives `MinimalSandbox` its own profile (`SeatbeltProfile::compile_minimal`), not the shell's
boundary: the worker needs nothing from the host, so nothing of the boundary is granted.

- **Executable identity.** The worker path is resolved once; `process-exec` and `file-read*` allow
  only that file. No other program can be executed, so `exec` of anything else fails.
- **Library visibility.** The libraries come from the worker's Mach-O load commands
  (`LC_LOAD_DYLIB`, `LC_LAZY_LOAD_DYLIB`, `LC_LOAD_WEAK_DYLIB`, `LC_REEXPORT_DYLIB`,
  `LC_LOAD_UPWARD_DYLIB`, the slice of the running architecture in a universal file), followed
  transitively through the ones that exist on disk (a Nix `libiconv` needs `libcharset`). Each is one
  `literal` read. Libraries only in the dyld shared cache are read from the cache, whose directory
  (`/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld`) is readable. A load command naming
  `@rpath`, `@loader_path` or `@executable_path` is refused, so such a worker fails closed. dyld also
  needs `file-map-executable` and a data read of `/` itself (names of the top-level directories, not
  their contents).
- **Environment.** Only `TMPDIR`. `run_js` forwards `LD_LIBRARY_PATH` on Linux only; dyld ignores
  it, so the macOS worker does not get it.
- **Fresh temporary storage.** Each sandbox makes its own directory under the host's temporary
  directory, the only writable path and the working directory, removed when the last clone of the
  sandbox is dropped (after the worker exits). The launcher refuses it if it would contain the
  launcher.
- **No workspace and no network.** Neither is in the profile, so both fall to `(deny default)`.
- **Cancellation** goes through the launcher like every other owned launch.
- **What replaces bubblewrap's namespaces** (owner decision 6): no PID namespace, so `process-fork`
  is denied, execution is the worker file alone, and `process-info*` and `signal` target only the
  same sandbox; no UTS namespace, so `kern.hostname` is left out of the readable sysctls; no
  capabilities to drop, so no Mach service is allowed at all (the worker needs none); System V IPC
  falls to the default deny. The sysctl list is otherwise the shell's: the JavaScript engine fails to
  allocate its guard page with a shorter one.
- **Tests.** `tests/minimal_sandbox.rs` runs on both backends: no host secret, workspace or
  environment, and the resolved symlinked program. The macOS cases each pair a denial with a control:
  the temporary directory starts empty, is writable and is removed; a subshell (fork) fails, and so
  does an `exec` of a script the shell can read in its temporary directory, which runs outside; signal
  0 reaches the shell itself and not the test process; `ps` sees the test process outside and not
  inside; the same shell reads the host name in `HOSTNAME` outside and not inside; `id -un` names the user outside and falls back to the numeric id
  inside (the opendirectoryd Mach lookup fails); Perl finds a host System V segment and semaphore set
  outside and neither inside; the same shell connects to a host loopback listener outside and not
  inside. The worker runs through
  the production launcher in `evorch-js-worker`'s `production_worker_runs_without_workspace_or_environment`.
  The macOS CI job runs both.

### HOME, TMPDIR and caches without remapping

- HOME is `<scratch>/home` and TMPDIR is the scratch, at their real paths. `EVORCH_OUTPUT_DIR`
  defaults to the scratch and keeps an explicit override, as in `bwrap.rs`.
  `/tmp` and `/private/tmp` are not writable; a program that writes to a fixed `/tmp` path fails instead
  of landing in the scratch. `CARGO_HOME` and `RUSTUP_HOME` point into the private HOME, the PATH
  fallbacks follow the same rules as in `bwrap.rs`, and a devShell's Nix profile links are checked by
  the workload tests.
- HOME mirrors of allowed directories and the automatic cache aliases become symbolic links under the
  private HOME that point at the host paths. A link grants nothing, because the target's own rule
  decides.
- Links are put in place at every wrap, also while earlier commands of the scratch run (the plan
  first waited for a wrap with no running command; see "As built (step 7)" below):
  - The host opens each parent from the scratch root one component at a time with
    `O_NOFOLLOW | O_DIRECTORY`. `symlinkat` and `unlinkat` act on the last component without following
    it. An existing entry that is not the expected link is an error, and nothing is changed through it.
  - Every profile denies writes to each link path and to its ancestors below HOME as literal paths (the
    entries themselves, not what is inside them), so a command cannot move, delete or replace a link
    or its parents, nor leave one replaced for the next change, and can still create files next to them.
  - When a declaration changes while commands run, the next wrap puts the new links in place. A
    link left for a withdrawn directory grants nothing, because the target's rule is gone.
  - A running command, tracked or an escaped descendant (gap 2), may run during a change, and its
    older profile may not protect the parents of a new link. The design does not rely on its absence. A link
    grants nothing by construction, every host operation goes through descriptors opened without
    following links, and such a process can only move directories within the writable regions of its
    own run. So the worst case is a link created, or an entry the host checked as its own link and that
    was replaced just before removal, in a writable region the process could already change itself.
    Nothing outside those regions is touched, and no access is granted.
  - Tests build the interference with a hook after each directory the walk opens: a parent renamed
    during the walk, a parent replaced by a link, and a file in a parent's or a link's place.
- Layouts that need an overlay, where a subtree of one alias has a different source (an explicit mirror
  inside a cache alias, overlapping mirrors), cannot be expressed with one link. They are rejected
  before launch with an error naming the conflict, and listed as a compatibility gap.
  `explicit_mirrors_win_over_custom_cache_aliases` keeps asserting the Linux behaviour and checks the
  rejection on macOS.
- Model-visible text that names `/tmp`, `/tmp/home` or Linux path behaviour (the scratch note and the
  Planner's dedicated scratch note in `runtime/src/scratch.rs`) takes the wording from the backend. It
  is fixed per platform and per run start, so the prompt-cache contract is unchanged.

As built (step 7):

- Every wrap sets `HOME` to `<scratch>/home`, `TMPDIR` to the scratch, `CARGO_HOME` and
  `RUSTUP_HOME` to `.cargo` and `.rustup` in that HOME, and `EVORCH_OUTPUT_DIR` to the scratch unless
  the command sets it. The forwarded `PATH` keeps its order and gets `<scratch>/home/.cargo/bin`
  appended, as with bwrap. A write to a fixed `/tmp` or `/private/tmp` path fails.
- Each alias that bwrap mounts below its `/tmp/home` (a HOME mirror, a cache alias, a projection)
  becomes a link at the same relative place below `<scratch>/home`. An alias below a link that already
  reaches the same host path gets no link of its own, so an allowed HOME directory is one link however
  many regions lie inside it. An absent cache or optional mirror gets no link, as bwrap leaves its mount
  out.
- An alias below a link that would reach another host path is an overlay, and the wrap fails before
  launch with an error naming both aliases.
- The host walks from `<scratch>/home` by descriptors, without following a link, and creates the
  missing parents (`0700`). An existing link in a link's place is replaced. Any other entry there, or
  anything but a directory on the way, fails the wrap. The profile denies `file-write*` on each link
  and on each directory between HOME and a link, as literal paths placed after every region, so a
  command cannot move, delete or replace them and can still create entries next to them. A link left
  by a withdrawn declaration stays until the scratch goes and grants nothing.
- Plan change: links are put in place at every wrap, also while earlier commands of the scratch still
  run, instead of waiting for a wrap with no running command. The analysis above for an untracked
  process holds for a tracked one as well: the host follows no link, a link grants nothing, and a
  running command can at most make the wrap fail or move a link within a writable region of its own
  run. This avoids tracking running commands per scratch. The tests build the interference with a hook
  after each opened directory: a parent renamed during the walk takes the new link with it inside the
  scratch, and a parent replaced by a link, a file in a parent's place and a file in a link's place
  each fail the wrap with nothing created through them.
- The scratch notes take a fixed wording per platform. On macOS they say that the shell's `~` is
  `$TMPDIR/home`, that `/tmp` cannot be written, and that a new owner moves the directory to a new path
  (see Escaped descendants). The note of a restored run whose path changed is appended again with the
  new path, through the existing stale-note path, so the system message is not rewritten.
- Workloads, run with the host's forwarded `PATH` and its own caches: git creates a repository and
  commits; Cargo builds and tests a crate, whether it is a rustup proxy (settings and toolchains through
  the private HOME's links) or a devShell's Cargo in `/nix/store`; the Command Line Tools driver
  `/usr/bin/cc` (an `xcrun` shim) compiles, links and runs a program. On the hosted runner Cargo is a
  Homebrew rustup, reached through the Homebrew region of step 8a (until then the workload boundary
  declared `/opt/homebrew` as a read-only allowed directory). Two findings from the runner, where Xcode is selected with
  `xcode-select -s`: `xcrun` reads the link `/private/var/select/developer_dir`, and the bundle's
  tools read the accepted license version from `/Library/Preferences/com.apple.dt.Xcode.plist`; the
  base rules now allow both literal paths. Also, an Xcode bundle's tools read `Contents/Info.plist` and the frameworks next to
  `Contents/Developer`, so the system region of a bundle is its whole `Contents`, not only
  `Contents/Developer`. The Command Line Tools stay one region as before. A devShell puts `/nix/store` paths
  on `PATH`, which work. Profile links whose chain leaves `/nix/store` do not resolve inside the
  sandbox: `/run/current-system/sw/bin` (nix-darwin) goes through `/private/var/run`, and
  `/nix/var/nix/profiles/default/bin` through `/nix/var`. Neither is mounted by bwrap either, so a tool
  reached only through them is missing on both backends; `/etc/profiles/per-user/<user>/bin` (Home
  Manager under nix-darwin) resolves, through `/private/etc`. This was checked on a nix-darwin host and
  is not a CI test, since the hosted runner has no Nix.

### Descriptors and process lifetime

- **Descriptors.** The macOS launch path closes every descriptor except the standard streams (and the
  launcher's own control descriptor, which the target never receives) before exec, for pipe sessions,
  PTY jobs and the probe.
- **Launcher.** A small launcher, part of the reviewed launch path, stands between the owner and
  `sandbox-exec`. Ownership does not move: the launcher is the owner's child and the leader of the new
  session and group that the adapter creates, the target runs in that same group, and the owner keeps
  killing the group before it reaps the launcher, as `ProcessGroup` does now. The launcher reaps the
  target. States:
  1. started, holding one end of a socket pair whose other end the core keeps. It is the control
     channel in both directions; end-of-file on it means the core is gone, so no pid is watched and none
     can be reused;
  2. reports its pid to the owner and waits; the owner registers the group in the ledger and then
     acknowledges. Without the acknowledgement (registration failed, fence closed, core gone) the
     launcher exits and nothing is executed;
  3. forks the target, which executes `sandbox-exec`;
  4. running: on end-of-file from the core it kills its group;
  5. target exited: the launcher reaps it, sends the status to the owner over the control channel and
     keeps running, so the group id stays reserved and supervised; on end-of-file from the core, or a
     failed send, it kills the group. The launcher ignores `SIGPIPE`, so a core that died during the
     send is handled as owner loss and not as a launcher crash;
  6. the owner kills what is left of the group and reaps the launcher, as `ProcessGroup` does now. The
     status received in step 5 is the run's result; the launcher's own exit status is not used.
  A lost launcher after step 2 is treated like a lost guard on Linux (unconfirmed stop). Tests cover
  each transition with pipe and PTY launches, including core death during step 2 and between steps 5
  and 6.

  As built (step 5): the launcher is a small C program that the `sandbox` build compiles and the
  library embeds. A sandboxed command runs as the same user, so the launcher, which runs outside
  the sandbox, is protected by its location, not by its owner. It is written under the digest of the
  image into `evorch-sandbox-launcher` in the user's cache directory
  (`confstr(_CS_DARWIN_USER_CACHE_DIR)`), apart from the temporary directory that holds the scratch.
  Every Seatbelt wrap refuses a boundary whose writable regions hold the launcher or one of its
  ancestors, comparing paths both as they are and ignoring case. Every launch verifies the copy before
  executing it:
  - no link on its path;
  - every ancestor is a directory owned by the user or root that no one else can write;
  - the file is a regular file of the user that no one else can write;
  - its bytes are this build's image, read from the same open file.

  A copy that fails is replaced by a rename; a directory that fails fails the launch. A link that
  already exists at the installation directory, or at one of its ancestors, is followed once:
  installing resolves the directory to its canonical path, runs the ancestor checks on that path,
  and from then on launches and verifies the launcher only by its canonical path, so the no-link
  check holds for every launch. The wrap's region check compares that canonical path, so a link
  into a writable region is refused like a launcher inside one. Only the user can place such a
  link, as a sandboxed command cannot write the cache directory. Nothing is installed beside the core, and the core, the CLI and the test harnesses all
  carry the same reviewed program. A re-exec of the current executable was tried first and dropped:
  the kernel validates the whole image on every exec, at about a millisecond per megabyte, which
  added up to half a second to every launch from a debug test binary and timed out the runtime
  suites. The owner prepares the whole `execve` before it forks: the launcher's path, a fault
  argument (a test seam) and the number of the launcher's end of the control channel, then the
  target's program and arguments, with the target's environment as the launcher's own. In the forked
  child only the standard library's spawn runs, plus a pre-exec hook that clears close-on-exec on
  that one descriptor. The launcher starts the target with `posix_spawnp` (no `fork`, so no atfork
  handler runs), with its signal mask cleared and default dispositions, close-on-exec for every
  descriptor but the standard streams, and the environment it was executed with, so nothing reads or
  changes an environment after the owner's fork. It lists its descriptors
  from the kernel (`PROC_PIDLISTFDS`) and closes all but its standard streams and the control channel,
  then reports either that the target was executed or the error of executing it, which the owner
  returns as the launch error, as a direct spawn would. After starting the target it keeps no standard
  stream, so a reader of the target's output sees end-of-file when the target's side is gone. Besides
  `SIGPIPE` it ignores the stop signals, so that a group terminate reaches the target and the launcher
  stays to report how it ended. Every non-PTY launch of the macOS owner adapter goes through it, the
  probe included, and the size check against `ARG_MAX` counts the launcher's own arguments.

  The owner keeps the ledger entry of a launch until it reaped the launcher. An exec error that the
  launcher reports itself is confirmed by that reap, so an ordinary missing program ends confirmed. An
  execution report that is missing or cut short after the acknowledgement stays unconfirmed after the
  reap, because the target may have been started. A loss of the launcher is latched the first time it
  is observed, as lost with or without a stop request, so a later stop does not turn it into a
  confirmed one; a loss without a stop request fails the wait and leaves the entry unconfirmed. A
  status message cut short by end-of-file is a loss. The forwarded result is kept, so a repeated wait
  returns it.

  The target is the launcher's child, so a group kill can take the launcher first and leave the
  target dying a moment longer, and a target that left the group would not be killed at all. The
  launcher therefore reports the target's pid with the execution report, and the owner watches its
  exit on a kqueue. Every stop of the group then kills the target directly unless its exit was already
  reported, and waits until it has exited. Until the exit is reported the pid cannot belong to another
  process. After the stop the target may still be a zombie until launchd reaps it, because its parent
  (the launcher) died with the group.

  As built (step 6): PTY launches go through the same launcher and the same owner, the pipe session
  of the synchronous adapter. The owner opens the pair, reopens the terminal by name without making it
  its own controlling terminal, and hands it to the launcher as its three standard streams. After the
  adapter's `setsid`, a pre-exec hook makes the terminal the launcher's controlling terminal
  (`TIOCSCTTY`). The target inherits it in the launcher's session and group. The owner then closes its
  copies of the terminal. XNU keeps the controlling terminal referenced by the session, so a reader
  of the master gets end-of-file (`EIO`) only once the launcher, the session leader, is reaped. A
  reader therefore runs alongside the wait, as the shell tool's PTY path already did. The PTY lifetime
  tests cover the same transitions as the pipe launches: a failed launch before the acknowledgement,
  an exec error, owner loss before and after the status, a lost launcher, a forwarded signal, and
  cancellation or drop, each with the ledger counts.
- **Escaped descendants.** A descendant that changes its process group (job control in a shell, or
  `setsid`) leaves the group the owner kills, and keeps the sandbox's permissions after the run ends.
  Confirming that the group stopped does not prove it is gone. ADR 0033 restores a scratch at the same
  path after an ownership change, so such a process would see what the next owner writes there. On
  macOS a scratch therefore gets a new path for each ownership generation, and the profiles of later
  commands name only the new path. The host copies the contents into new files there (fresh inodes, no
  hard link to the old ones) and deletes the old tree, because a moved file would keep its inode, and
  an escaped process could still hold a descriptor to it or a hard link in the workspace. The copy costs
  time and space on large scratches. This departs from ADR 0033's same-path
  restore on macOS and is an owner decision (see [Owner decisions](#owner-decisions), item 2). A test starts an escaped descendant and checks
  that it cannot read what is written after an owner death and reclaim, neither through a descriptor
  it kept open nor through a hard link it made in the workspace.

  As built (step 7): on macOS a scratch directory is `<name>.<generation>`. The generation is the
  minute it was taken since 2026, written as five lowercase base-36 digits, and at least one more than
  any generation on disk, so a later owner never uses a path again. The suffix adds six bytes, which
  keeps the runtime's socket-path test within `sun_path` (104 bytes on macOS). A process keeps one
  generation per name for its life, shared by every `ScratchRoot` of the process, so runs, resets and
  resumes of one owner see one path, and a path asked for before the first prepare (`thread_dir`, the
  context preview) reserves the generation that the prepare then uses. When a prepare finds the
  directory of its generation missing and an earlier generation present, it clones the newest earlier
  one into a hidden staging name and renames it into place. It then detaches every earlier generation
  for the background collector.
  - The copy is an APFS clone (`clonefileat` without following links): every file of the new tree is
    a new inode, so a kept descriptor or a hard link reaches only the earlier contents, while the data
    blocks are shared until written. This replaces the full copy the plan expected, and its time and
    space cost.
  - A plain directory from before generations counts as generation zero and is carried over once.
  - Removal, discarding, listing and the existence check act on every generation of a name.
  - The test runs a sandboxed command whose descendant leaves its session, keeps a descriptor to a
    scratch file and hard-links the file into the workspace. After the command ends, a new owner takes
    over and writes to the file at the new path. The descendant, still running, reads the earlier
    contents through both and cannot open the new path.
  - Noted, not defended (unusual and not default): a crash during the clone leaves its hidden staging
    directory in the parent until the parent is removed; and if a new owner crashes after renaming its
    clone into place but before detaching the earlier generation while the earlier owner still runs,
    a later owner may carry over the older of the two.
- `isolate_processes` is not offered on macOS. The roles and modes that need it (the Planner's
  `scratch_only_writes`, evaluation and benchmarks) stay unavailable on macOS (owner decision) until
  the owner accepts the `same-sandbox` rules as enough for them or process tracking exists.

## Gaps against bwrap

Each of these must appear in the user documentation for macOS.

1. **No private loopback.** On Linux the isolated sandbox has a private, working loopback. Seatbelt
   can only allow or deny loopback, and allowing it reaches every service on the host's loopback. The
   isolated sandbox denies it (owner decision), so tests that start local servers need the
   network escalation.
2. **No PID namespace.** The `same-sandbox` rules hide and protect host processes, and there is no
   `/proc`. But descendants that leave their process group survive the group kill, and nothing kills
   every descendant when the sandbox ends.
3. **No remapping.** HOME and TMPDIR are real scratch paths; a fixed `/tmp` path is refused; overlay
   layouts of mirrors and caches are rejected; the scratch moves to a new path for each owner; tools
   reached only through a Nix profile link outside `/nix/store` are missing, as with bwrap.
4. **Path rules, not bound directories.** A running command follows a replacement of a host path, where
   bwrap keeps the directory it bound at start. ADR 0051 already excludes a shell that is running when
   access changes; this widens that documented limit.
5. **Ancestor names are visible** to `stat` (not listed or read).
6. **A new surface: Mach and XPC services.** Closed by `(deny default)` and a reviewed allowlist.
7. **Inode aliases.** A hard link that the host already created inside a region gives that region's
   access to the file, on both backends. From a read-only or outside source into a writable region,
   creating a link or renaming is refused on both (`EXDEV` on Linux; Seatbelt refused it in the checks
   above). Between two writable regions on the same filesystem (the workspace and the scratch, say),
   bwrap still refuses with `EXDEV` but Seatbelt allows it (checked: `ln` and `mv` from the scratch into
   the workspace succeed). Within one ownership generation both names are writable anyway, but files
   can move between regions that bwrap keeps apart. Across generations this is why a scratch is
   restored into fresh inodes (see escaped descendants). Tests cover existing links, writes through them, and
   both directions of each case.
8. **No nesting.** Inside another Seatbelt sandbox a configured core fails closed. bwrap fails the same
   way in containers without user namespaces.
9. **Deprecated, undocumented interface.** Each supported macOS release needs the probe and the
   contract suite to pass first.
10. **No CPU budget** (`cpu_budget` uses systemd and cgroups).
11. **Fewer backends.** Evaluation and benchmarks are unavailable on macOS (gap 2). The Claude Agent
    SDK child is unavailable until the separate ADR that extends ADR 0048. `run_js` is available
    since step 10.
12. **`run_js` without namespaces.** The worker runs without PID, UTS and IPC namespaces and keeps its
    capabilities; the profile denies fork, other executables, signals and inspection outside the
    sandbox, the host name, Mach services and IPC instead (owner decision 6).

## Nix and devenv

- `/nix/store` is readable; the rest of `/nix` is not (on Linux all of `/nix` is read-only). The Nix
  daemon socket is unreachable in both variants, so building or fetching through Nix fails inside the
  sandbox.
- A devenv or `nix develop` shell works through the forwarded `PATH` into `/nix/store`; the workload
  tests check this instead of assuming it.
- A Nix check derivation on Darwin with the Nix sandbox enabled cannot run the real Seatbelt tests (no
  nesting). They run outside such a sandbox.

## Tests

The test policy applies: completion is awaited through events (process exit, readiness pipes, kqueue),
not sleeps, fixed timeouts or wall-clock checks; hangs are left to nextest; temporary fixtures live in
the test's own `$TMPDIR`; adjacent tests are reviewed and replaced tests are reported with the
contract they kept.

- **Shared behavioural assertions, platform assertions kept apart.** The real-process tests are moved
  onto a platform harness that builds the sandbox through the platform function. Assertions that are
  the same on both backends (an outside read fails, a workspace write lands, a host listener is
  unreachable, credentials do not appear) become shared. Assertions that are deliberately Linux-specific
  stay Linux-only: a private `/tmp` write in `writes_are_scoped_to_workspace`, the two aliases of the
  configured scratch, `/proc` in `private_process_namespace_hides_host_root_and_cwd`, `/tmp/run-artifact`
  in `production_sandbox.rs`. The macOS expectations come from a contract table written in the tests,
  not from asking the backend under test. No test is duplicated per platform.
- **The suite to migrate:** `tests/bwrap.rs` and `home_mirrors.rs`, `session.rs`
  `echoes_when_cat_runs_inside_bwrap`, `composition_root.rs`, `tools/tests/exec_suite/two_layer.rs` and
  `production_sandbox.rs`, `runtime/tests/shell_escalation_bwrap.rs`, `browser_upload_bwrap.rs`, the
  bwrap cases of `allowed_directories.rs` and `thread_read_dirs.rs`, and the relevant `owned.rs`,
  `owned_pty.rs` and descriptor tests of `launch_policy.rs`.
- **No silent passes.** Fixtures that check `bwrap --version` or return early when detection fails are
  replaced with the harness. In the validation job, an unavailable backend fails the test instead of
  skipping it.
- **Loopback.** The shared suite asserts the loopback contract of each mode from the table: a host
  listener on 127.0.0.1 is unreachable in the isolated sandbox on both backends; a server started inside
  the isolated sandbox is reachable from inside on Linux and refused on macOS; the network variant reaches a host listener on both.
- **Homebrew.** A tool under the Homebrew prefix runs; writing under the prefix fails; `var/` under the
  prefix cannot be read; with the opt-out set, the prefix cannot be read.
- **Validation job** (owner decision): a hosted macOS CI runner runs the real-process suite
  (`--run-ignored only` for the Seatbelt cases) on every pull request that touches the sandbox, the
  tools or the runtime launch paths, and on the release branch. A new macOS release is supported only
  after this job passes on it.
- **The compiler.** The snapshot (filesystem I/O) and the compiler (pure) are tested separately. The
  compiler's tests check effective access for each operation against fixtures written independently of
  the compiler: overlaps in both directions (a read-write region inside a read-only one and the
  reverse), thread directories over allowed directories, the project root last, `scratch_only_writes`,
  parameter quoting, deduplication and the size limit. On macOS the same fixtures run as real compiled
  profiles and check create, modify, delete, rename, link and metadata changes.
- **macOS-specific negative tests, each with a positive control** (the same operation succeeds outside
  the sandbox or on an allowed target, so a failure cannot come from a missing tool or item): the
  keychain item created by the test cannot be read; Apple Events and Launch Services requests fail;
  a host Unix-socket listener cannot be reached in either variant; the excluded system paths and
  Data-volume aliases cannot be read; a host process cannot be signalled or inspected; nested detection
  fails closed. TCP loopback is covered once by the shared suite.
- **Inheritance.** A real sandboxed grandchild, started after a readiness signal, tries a forbidden
  read, a forbidden write and a forbidden connection, next to the same operations on allowed targets as
  positive controls. This is shared by both backends.
- **Process lifetime.** Real Seatbelt cases for the launcher: normal exit and status forwarding,
  cancellation, owner `SIGKILL`, a launcher failure before ready, a registration failure, and an
  unrelated process surviving. Races are built with barriers and readiness pipes. Any time-dependent
  test is repeated before merge and the count and result are written in the PR.
- **Descriptors.** A deliberately inheritable file and a connected socket do not reach the target.
- **Terminal.** A real interactive session runs, resizes, and cannot open another terminal.

## Implementation plan

Each step is one PR and leaves Linux behaviour unchanged. The production path on macOS stays
unavailable until step 8.

1. **Neutral composition.** Platform function (owned and standalone), neutral configuration and error,
   neutral planned sandbox with the Ready and fence invariants, and the constructor table above encoded
   as code. macOS still returns unavailable.
2. **Platform system regions** in `SandboxBoundary::new`, shared with file tools, and the validated
   per-wrap snapshot.
3. **Pure SBPL compiler** with precedence, quoting, size limits and its tests on every platform.
4. **Darwin probe and non-PTY launch** behind the disabled production path, with the filesystem
   contract tests on macOS.
5. **Descriptor policy and the launcher** with its state machine, ledger integration and the lifetime
   tests, for every non-PTY launch of the macOS owner adapter (the probe included). PTY launches get
   the launcher, and the PTY transitions of the lifetime tests, in step 6.
6. **PTY** confinement and the terminal tests.
7. **HOME, TMPDIR and caches**: link projections, the overlay rejection, platform-aware model text,
   PATH and workload tests, and the fresh scratch path and inodes for each ownership generation
   (see Escaped descendants) with its escaped-descendant test. This must exist before step 8.
4a. **macOS CI job** (owner decision): the hosted macOS runner job, added together with step 4 so that
   every later step runs on it.
8. **Enable production on macOS**, in two PRs (owner decision when step 8 started):
   - **8a**, with production still disabled: the exact Mach allowlist with the launcher's reset of
     exception and registered ports and its test, the Homebrew regions and their opt-out, the user
     documentation, and the backend's wording in the core's startup log.
   - **8b**: the shared suite's isolated assertions, browser upload staging, the GUI label and the
     core status (a protocol field), and the platform function returning Seatbelt on macOS, so that
     production turns on together with the shared suites that guard it. Split in two PRs when 8b
     started (owner decision: the suite migration first, the production flip last):
     - **8b-1**, production still disabled: the platform harness and its contract table, the suites
       that build their sandbox directly moved onto it (`tests/bwrap.rs` as `shared_sandbox.rs` with
       `home_mirrors.rs`, `session.rs`, the sandboxed cases of `owned.rs` and the descriptor case,
       `two_layer.rs`, `shell_escalation_bwrap.rs` and `browser_upload_bwrap.rs`), browser upload
       staging, and the macOS CI job running them.
     - **8b-2**: the platform function returning Seatbelt on macOS, the GUI label and the core
       status, and the suites that reach the sandbox through the production path
       (`composition_root.rs`, `production_sandbox.rs`, and the sandboxed cases of
       `allowed_directories.rs` and `thread_read_dirs.rs`), which can run on macOS only once that
       path returns Seatbelt.

   Until step 9, `with_network_access()` failed closed on macOS, so a network escalation was refused.
9. **Network variant**: the network-variant assertions of the shared suite (for example the second
   half of `credentials_are_isolated`, split from the isolated half), and the Unix-socket, DNS and IPC
   tests, after the filesystem boundary is proven.
10. **`run_js`** with its own threat model: executable identity, library visibility, environment,
    cancellation, no workspace, fresh temporary storage, no network, and a policy for child processes.
    `MinimalSandbox` also has PID, IPC and UTS namespaces and drops capabilities; for each of these that
    Seatbelt cannot give, the owner decides whether it is acceptable, and a negative test covers what is
    enforced instead. The `minimal_sandbox.rs` scenarios run on macOS. As built, see
    [The `run_js` worker](#the-run_js-worker) and owner decision 6.
11. **Later:** the Claude Agent SDK child, as a separate design under ADR 0048 once the bridge is
    packaged for Darwin; proposed in [ADR 0053](0053-claude-agent-sdk-child-on-macos.md). It needs more than a relay socket rule: the runtime closure, isolated
    transcript and authentication storage, and the ADR 0048 proof that direct connections fail.
    **Moved out of this ADR (owner decision, 2026-12-22).** The Claude Agent SDK child on macOS is a
    separate ADR that extends ADR 0048, not a step of this one. What was found when step 11 came up,
    for that ADR: the bridge is packaged for x86_64-linux only, and ADR 0048 leaves other platforms
    out of scope; the macOS Claude Code CLI keeps its OAuth credential in the login Keychain
    (through `/usr/bin/security`), not in the profile's `store/` directory, so the ADR 0048 sign-in
    model (one `renameat` into `store/`, the account bound by file) does not carry over as it is.
    The inference sandbox stays unavailable on macOS until that ADR is implemented.

## Related Linux-only gaps

Only where they affect this design:

- **Claude Agent SDK bridge** (packaged for x86_64-linux only): keeps the inference sandbox unavailable
  on macOS (step 11, now a separate ADR extending ADR 0048). Runs with other providers can use tools after step 8.
- **Management, planned restart, clean stop, updates, the owned-repo probe and `/proc` liveness** need
  the Linux process guard and `/proc`. The Seatbelt backend does not use `/proc`; its liveness comes from
  the launcher's core pipe. Until a planned restart exists on macOS, a restart stops running tool
  children instead of handing them over.
- The GUI's CJK font through fontconfig does not affect the sandbox.

## Owner decisions

Decided by the owner:

1. **Guarantee level.** macOS is an explicitly weaker level than Linux, stated in the documentation, the
   GUI and the core status (see [Guarantee level](#guarantee-level)).
2. **Escaped descendants.** Gap 2 is accepted for the ordinary shell. The Planner, evaluation and
   benchmarks are unavailable on macOS, and a scratch gets a new path for each ownership generation
   (departing from ADR 0033's same-path restore on macOS). Process tracking is not required for the
   first release.
3. **Homebrew.** The Homebrew prefix is readable and executable by default, never writable, with
   `var/` excluded and an opt-out setting (see the system reads of the profile). This describes what
   evorch grants on its own. A path the user declares explicitly (a writable allowed directory, or a
   project root inside the prefix) keeps the access the user gave it, as on Linux; evorch never adds
   write access or `var/` by itself.
4. **Validation gate.** A hosted macOS CI runner runs the real-process suite; a macOS release is
   supported only after it passes there.

5. **Loopback.** The isolated sandbox denies all loopback (A); local test servers need the network
   escalation, which reaches the host loopback as on Linux. See [Loopback](#loopback-owner-decision).
6. **`run_js` (step 10).** The missing PID and UTS namespaces and the capabilities that cannot be
   dropped are accepted, with replacement restrictions: fork denied and execution only of the worker
   file, signals and inspection only within the same sandbox, the host name unreadable, and no Mach
   service. IPC is enforced by the default deny. Each has a negative test. See
   [The `run_js` worker](#the-run_js-worker).

## Consequences

- A configured core and agent runs work on macOS after step 8, with the guarantees and gaps above, and
  fail closed whenever Seatbelt cannot be applied.
- The mount plan stays the single source: a region added to the boundary changes the bwrap mounts, the
  Seatbelt rules and the file-tool check together.
- The contract suite becomes backend-neutral, which a later Windows backend can reuse.
- Each macOS release needs the hosted macOS CI job to pass before it is supported, and CI gains a
  macOS runner and its cost.
- Users see that macOS has a weaker sandbox than Linux.
