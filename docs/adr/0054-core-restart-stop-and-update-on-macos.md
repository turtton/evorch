# ADR 0054: Planned restart, clean stop, Update and management for the core on macOS (Apple Silicon)

## Status

**Accepted** (2026-12-25). Proposed the same day; nothing is implemented yet. It extends
[ADR 0045](0045-single-core-and-client-protocol.md) §1, §8 and §9, which were built for Linux
only, to aarch64-darwin. It builds on [ADR 0052](0052-macos-seatbelt-tool-sandbox.md) (the
Seatbelt launcher and its process groups) and [ADR 0053](0053-claude-agent-sdk-child-on-macos.md)
(retirement evidence of the SDK child). The owner accepted all eight
recommendations on 2026-12-25; see [Owner decisions](#owner-decisions).

Amended 2026-12-27: Update and the clean-stop ingress are registered independently of the
planned-restart composition (plan step 4a), so step 6 (Update) builds on steps 3, 4 and 4a and does
not need step 5.

Done so far: plan steps 1 to 4, 4a and 6. The ADR is marked implemented once step 5 is done too.

Amended 2026-12-31 (todo 43, PR #2335): the Linux product no longer offers or accepts a planned restart: its restart leaf answers status only, as on aarch64-darwin; a planned-handoff entry is refused before any I/O without a cold fallback; the Linux `--describe-handoff` reports handoff format 3, so an older core's preflight refuses this build before capture or exec; and a planned adoption grants no tool-schema cache boundary (the AGENTS.md rule was removed). Clean stop, Update and cold recovery, the seal (2), the snapshot (5), the restart format, the schema and the protocol are unchanged; the remaining planned code is removed by later units. Plan step 5 (the macOS planned restart) will not be implemented.

Amended 2027-01-01 (todo 43 B-expiry): the Linux planned finalization (capture, stages 9–12 and the successor bootstrap) and the watchdog's 10 s capture-armed deadline are removed. The shutdown watchdog has one deadline on both platforms: 85 s from the first real signal or the start of teardown, then `_exit(74)`. The release expiry cells now check that deadline. The storage drain and reap contracts the removed finalization shared with the clean stop are checked on the clean stop itself. Records an older build left behind (committed, with a manifest, never adopted) are still not adopted and not changed by a cold start.

## Threat model and guarantees

This section comes first; the means below serve it and add nothing beyond it.

**Trust boundary (unchanged, ADR 0045 and `crates/evorch-core/src/restart/README.md`, PR3a).** The
core and every process of the same OS user are inside the trust boundary. Sandboxed tool children
cannot write the configuration directory, the state database, a restart target or a resolver output
(ADR 0021, ADR 0052). The checks below detect crashes, races between clients and signals, partial
failures and stale or mismatched records. They do not defend against a same-user process that
forges records, signals the core on purpose or rewrites the database. This ADR keeps that boundary
on macOS; it adds no defence against same-user attackers.

**What the Linux path guarantees today.**

| | Guarantee | How Linux provides it |
|---|---|---|
| G1 | **At most one core serves a configuration directory**, including across a planned restart | The launch lock and the lifetime lock (`flock`); on a planned restart the lifetime lock's open file description is inherited through `execve` in the same process, so it is never released |
| G2 | **No run is lost across a planned restart**: every run that was active is either resumed by the successor or left as *needs attention* with its capture; none is silently dropped or run twice | Safe-point capture, the restart transaction and its compare-and-swap, the storage drain, and the successor's adoption of exactly that transaction. A refused or failed exec never reopens business admission (FailedClosed) |
| G3 | **Fail-closed handoff**: the successor serves only with the exact inherited state, and never falls back to a cold start | A sealed `memfd` ticket bound to the pid, the lifetime file's device and inode, the configuration identity and the successor's build identity; only standard streams, the lifetime descriptor and the ticket are inherited (`/proc/self/fd`, `close_range(CLOSE_RANGE_CLOEXEC)`); `/proc/self/fdinfo` proves the lock; `/proc/self/exe` gives the build identity; a single thread at entry (`/proc/self/task`) |
| G4 | **No owned child outlives the predecessor's claims**: every owned child is stopped and reaped before exec (`ChildReapUnconfirmed` otherwise) | The Linux process guard (`sandbox::owned`), bwrap `--die-with-parent` |
| G5 | **A shutdown signal is neither lost nor taken twice**, also while the image is replaced | `SIGINT`/`SIGTERM` blocked before the first thread, read with `signalfd`; a pending signal survives `execve`; per-thread masks checked through `/proc/self/task/*/status` |
| G6 | **Clean stop is bounded and resumes only verified work**: 45 s natural wait, 75 s seal budget, an 85 s watchdog that `_exit(74)`s, and cold adoption only of exactly one verified clean seal with current authority | `CleanStop`, finalization, `shutdown_watchdog` (raw `poll`, `signalfd`), `clean_cold::classify` with `ColdBootProof` |
| G7 | **Update never leaves a window for a second core; it starts only the probed core entry and identity-checked entries** | The GUI keeps the launch guard from the stop to the start (`core_launcher::successor`) and rechecks each prepared entry's file identity (device, inode, size, change time) before it starts it; the candidate is probed with `--describe-handoff` in a private fork-only subreaper (`PR_SET_CHILD_SUBREAPER`, `PR_SET_PDEATHSIG`) |

**What macOS will keep.** G1, G2, G3, G5, G6 and G7 are kept with the equivalents in
[Linux primitives and their macOS equivalents](#linux-primitives-and-their-macos-equivalents). G4 is
kept in the sense ADR 0052 and ADR 0053 already give "the tree is gone" on macOS: every process that
stayed in the child's process group is gone.

**What macOS will not keep** (each is a [gap](#gaps-against-linux), with an owner decision where it
is a new acceptance):

- a descendant that left its process group (ADR 0052 gap 2) can survive a planned restart or a clean
  stop;
- the per-thread signal mask is held by construction and set explicitly at exec, not inspected
  thread by thread;
- the lifetime lock is proved held by taking it again through the same description, not by
  reading the kernel's lock table (this proves what G1 needs; see G1 below).

Only issues that can happen in a default or common configuration block this design. Unusual,
non-default situations are noted where they arise and not defended.

## Context

### What is Linux-only today (origin/main a9fa5afe7)

- **Planned restart** refuses on non-Linux: `restart/finalization/unsupported.rs` ("planned restart
  is supported only on Linux") and `restart/public/unsupported.rs` (`UnsupportedCapability`,
  "restart requires Linux"). The exec boundary is in `crates/core-instance/src/handoff.rs`
  (`BlockedShutdownSignals`, `HandoffEntry::inspect`, `Instance::adopt_handoff`,
  `prepare_exec_handoff`, `raw_exec`, `restore_failed_exec`), its deadlines in `handoff_boot.rs`
  and `handoff_physical_deadline.rs`, its diagnostics in `handoff_receipt.rs`; the entry is
  `planned_entry.rs` and the Linux branch of `main.rs` (`BootMode::PlannedHandoff`).
- **Clean stop**, finalization, `product_exit`, `shutdown_watchdog` and `signals` are compiled on
  Linux only (`crates/evorch-core/src/lifecycle.rs` lines 48 to 82, `restart.rs`, `restart/stop.rs`).
  macOS has a plain `OperatorSignals` that waits for `SIGTERM` or `SIGINT` through Tokio handlers and
  ends the core without a seal.
- **Cold adoption of a clean seal** is Linux-only: `ColdBootProof` (`core-instance/src/cold_boot_proof.rs`)
  and `clean_cold::classify` (`evorch-core/src/recovery_service.rs`). On macOS a cold start scans
  the graphs and leaves captured work as needs attention, as after a crash.
- **Management** is published only on Linux: `admin_composition/capability.rs` passes
  `cfg!(target_os = "linux")` to `publish_with`, so the restart, recovery (quarantine and graphs),
  stop and Update leaves are refused and unadvertised on macOS even where they are installed.
- **The GUI**: the Update panel says "Update is available on Linux only."
  (`gui/src/core_client/update/panel.rs`, `disabled_reason`), the planned-restart evidence and
  `wait_for_successor` are Linux-only (`core_client/connection.rs`), and the clean-stop update test
  is ignored off Linux (`core_client/clean_stop.rs`).
- **The candidate probe and target checks** (`core_launcher::handoff`) are compiled on Linux only;
  `HandoffDescription` reports `linux-<arch>`; `elf_identity` accepts only ELF.

### What ADR 0052 and ADR 0053 say about it

ADR 0052 ("Related Linux-only gaps") lists management, planned restart, clean stop, updates, the
owned-repo probe and `/proc` liveness as needing the Linux process guard and `/proc`, and says that
until a planned restart exists on macOS, a restart stops running tool children instead of handing
them over. ADR 0053 keeps that platform split: its D4 evidence "across a core restart" (the launcher
kills its group when the core's end of the control channel closes, and the restarted core checks the
group by its id and the launcher's start time) only ever meets a **cold** start on macOS, because
planned restart and the cold adoption of a clean seal stay Linux-only there. This ADR changes that
split: on aarch64-darwin a planned restart and a cold boot that adopts a clean seal become
available. ADR 0053's D4 record needs no change for them: a planned restart already requires every
owned child to be stopped and reaped before exec (G4), and the record's group id and launcher start
time are checked the same way after a cold boot.

### Linux primitives and their macOS equivalents

Each macOS equivalent marked *measured* was checked on this Mac (macOS 26.7.3, arm64) on
2026-12-25 with a small C program outside the repository; the implementation repeats each check as
a real macOS test (see [Tests](#tests)).

| Feature | Linux primitive | macOS equivalent | Notes |
|---|---|---|---|
| Exec in place, same pid (G1, G2) | `execve` | `execve`, or `posix_spawn` with `POSIX_SPAWN_SETEXEC` | *Measured*: same pid, same process start time (`proc_pidinfo(PROC_PIDTBSDINFO)`), the other threads end (3 threads before, 1 after) |
| Exact inherited descriptor set (G3) | `/proc/self/fd` enumeration plus `close_range(CLOSE_RANGE_CLOEXEC)`, fallback per descriptor; concurrent descriptor creation must use atomic `O_CLOEXEC` | `POSIX_SPAWN_SETEXEC \| POSIX_SPAWN_CLOEXEC_DEFAULT` with `posix_spawn_file_actions_addinherit_np` for the allowlist | *Measured*: a stray descriptor without `FD_CLOEXEC` and a `pipe()` made without atomic `CLOEXEC` were not inherited; only 1, 2, the lock and the ticket were. Stronger than the Linux fallback: macOS has no `pipe2`, `accept4` or `SOCK_CLOEXEC`, so a race-free marking pass is not possible there, but this attribute closes everything else in the kernel. An allowlisted descriptor must have `FD_CLOEXEC` cleared first (*measured*: `EBADF` otherwise); the failure path restores it, as `restore_failed_exec` does today |
| Ticket (G3) | `memfd_create` with `F_SEAL_SEAL \| SHRINK \| GROW \| WRITE`, 8192 B limit | A pipe: the predecessor writes the whole ticket (non-blocking; a short write refuses), closes the write end, and passes only the read end; the successor requires a FIFO, puts it in non-blocking mode and reads it at once: `EAGAIN` before end of file, no end of file within 8192 B, or more than 8192 B refuses the handoff, so a descriptor whose writer is still open elsewhere cannot hold the successor (and the lifetime lock) before the physical-adopt deadline starts | *Measured*: ticket read once, then EOF. No other process holds the write end (CLOEXEC_DEFAULT), so the content cannot change after exec; the pid, device and inode, configuration and build bindings stay as they are. The default pipe buffer (16 KiB) holds the 8 KiB limit without a reader |
| Lifetime lock survives exec (G1) | `flock` on the open file description | The same: `flock` locks belong to the description | *Measured*: after exec, a second description of the same file gets `EWOULDBLOCK` |
| The inherited descriptor holds the lock (G1, G3) | `/proc/self/fdinfo/<fd>` shows `FLOCK WRITE` (`lib.rs:365`, `handoff.rs:359`) | `flock(LOCK_EX \| LOCK_NB)` again through the inherited description, as the macOS cold path already does (`LaunchGuard::adopt`) | *Measured*: the same description succeeds, another description fails. If the lock had been free, this takes it, so either way the successor holds the exclusive lock when the check passes, which is what G1 needs |
| An inherited descriptor exists (cold launch) | `/proc/self/fd/<fd>` (`lib.rs:352`) | `fcntl(F_GETFD)`; already implemented | |
| Single thread at entry (G3, G5) | `/proc/self/task` count | `proc_pidinfo(PROC_PIDTASKINFO).pti_threadnum` | *Measured* |
| Per-thread signal mask (G5) | `/proc/self/task/*/status` `SigBlk` | No external per-thread read. The mask is set before the first thread (every thread inherits it), and the exec sets the successor's mask explicitly (`POSIX_SPAWN_SETSIGMASK`) | Gap 2 below |
| Signal inbox (G5, G6) | `signalfd` | One dedicated reader thread blocked in `sigwait` on `SIGINT`, `SIGTERM` and a private stop signal, forwarding each signal it takes to a pipe that Tokio reads. To stop the reader under the final fence, the owner sends the stop signal to that thread only (`pthread_kill`) and joins it; signals that arrive afterwards stay pending (and survive the exec) | *Measured*: `sigwait` on the reader thread takes a signal that is pending on another thread, also one that was pending before the reader existed, exactly once. A blocked `SIGTERM` sent before exec is still pending and blocked after it. `sigpending` is **not** usable across threads on Darwin: a process-directed signal is marked pending on one thread, and `sigpending` on another thread does not show it (*measured*) |
| Watchdog observes a signal without taking it (G6) | `signalfd` readable without read | A `kqueue` with `EVFILT_SIGNAL` for `SIGINT` and `SIGTERM`, registered at process entry while the process is still single-threaded, followed at once by `sigpending` (complete while single-threaded) so that a signal pending before registration is recorded too. After that the kqueue reports every delivery attempt, whichever thread the signal is pending on, and never consumes it | *Measured*: the kqueue fires for a blocked signal sent while another thread waits; it does **not** fire for a signal already pending when the filter is registered, hence the `sigpending` check at registration. A successor registers again at its own single-threaded entry, where the signals pending across the exec are visible to `sigpending` |
| Bounded watchdog (G6) | raw `poll` on a socket and `signalfd`, Linux libc ABI constants | The same `poll` on a pipe with a timeout; the constants come from `libc` for the target, not the Linux table in `shutdown_watchdog/sys.rs` | |
| Physical-adopt deadline | `timer_create` with `SIGEV_THREAD_ID` to the entry thread, `sigtimedwait` | `setitimer(ITIMER_REAL)` (process-directed `SIGALRM`, the process is single-threaded in this interval); the watchdog thread that takes over is created with `SIGALRM` blocked so delivery stays on the entry thread; after the disarm the handler stays installed and ignores a late `SIGALRM` of the cancelled timer, and the transfer checks the sealed deadline once more. The ticket deadline uses `CLOCK_UPTIME_RAW`, the clock `ITIMER_REAL` runs on, which pauses during sleep as Linux `CLOCK_MONOTONIC` excludes suspend | macOS has no POSIX timers or `sigtimedwait` |
| Build identity (G3, G7) | SHA-256 of `/proc/self/exe` (an ELF), `CurrentElf::record` compares its device and inode | At entry, open `proc_pidpath` (or `_NSGetExecutablePath`), require its device and inode to equal the vnode of the main image's mapping (`proc_pidinfo(PROC_PIDREGIONPATHINFO)` at the Mach header), keep that descriptor for the process lifetime and hash through it. The running image's identity is the SHA-256 of whatever Mach-O file is mapped (thin or universal), so an ordinary cold start (`cold_boot_proof`) works for any binary that runs; only a restart or Update **target** must be a thin arm64 Mach-O (`MH_MAGIC_64`, `CPU_TYPE_ARM64`) | A path replaced after start is detected, as on Linux. `HandoffDescription.platform` becomes `darwin-aarch64` |
| Candidate probe (G7) | Fork-only subreaper, `PR_SET_CHILD_SUBREAPER`, `PR_SET_PDEATHSIG`, `waitid` | The supervisor puts the candidate in a new process group, watches the core with `kqueue` `EVFILT_PROC NOTE_EXIT` (re-checking `getppid` after registering), kills the group on deadline, control end of file or core death, and waits until the group is empty with `proc_listpids(PROC_PGRP_ONLY)` and `kqueue`, as ADR 0053 D4 does | A descendant that leaves the group is not tracked (gap 1). The probed binary is the evorch core in describe mode, which starts nothing |
| Owned children stopped before exec or stop (G4) | Process guard, `pidfd`, bwrap `--die-with-parent` | Group kill, then **group-empty confirmation** (`proc_listpids(PROC_PGRP_ONLY)` and `kqueue`, before the leader is reaped) for every owned child, as ADR 0053 D4 does for the SDK child (`process.rs::kill_and_confirm_group`) | Today the ordinary macOS path (`sandbox/src/process.rs` `GroupChild::wait`, `ledger/children.rs` `reap_in_background`) confirms only the launcher's reap, and `planned_exit.rs` relies on those ledger receipts, so a descendant still in the group could remain. D2 closes this before clean stop or restart ship. Escaped descendants stay gap 1 |
| Same-user peer (management, Update) | `SO_PEERCRED` | `getpeereid`/`LOCAL_PEERCRED` through `UnixStream::peer_cred`; already works on macOS | |
| Diagnostic receipt | `/proc/self/stat` start time, `/proc/sys/kernel/random/boot_id`, `/proc/self/fd/<fd>` | `PROC_PIDTBSDINFO` start time, `sysctl kern.bootsessionuuid`, `fcntl(F_GETPATH)` | *Measured* (the `sysctl` read is denied inside a Seatbelt profile, not in the core, which runs unsandboxed) |

### `/proc` checks: which matter here

| Check | Used by | Matters for this design | macOS replacement |
|---|---|---|---|
| `core-instance/src/lib.rs:352` (`/proc/self/fd/<fd>` exists) | Cold launch with an inherited launch descriptor (Update's successor start) | Yes | Already `fcntl(F_GETFD)` |
| `core-instance/src/lib.rs:365` and `handoff.rs:359` (`/proc/self/fdinfo` lock line) | Cold launch, planned adoption | Yes | Re-lock through the same description (above) |
| `handoff.rs` `/proc/self/task`, `/proc/self/fd`, `/proc/self/exe` | Planned exec and entry | Yes | Above |
| `handoff_receipt.rs` (`/proc/self/stat`, `boot_id`, `/proc/self/fd`) | Diagnostics only | Yes, diagnostics | Above |
| `core-launcher/src/handoff.rs:244` and the supervisor's `/proc` reads | `CurrentElf::record`, the probe | Yes | Above |
| `runtime/src/learning_jobs.rs` (start ticks, `boot_id`, `/proc/self/ns/pid`) | Whether a learning job's origin core is dead; an exec successor must see its predecessor's instance as dead | Yes: without it every origin is `Unknown` on macOS and a job of an exec'd or stopped core is not taken over | Start time from `PROC_PIDTBSDINFO` (*measured* unchanged across exec, as on Linux), `kern.bootsessionuuid`, and a constant namespace (macOS has no PID namespaces) |
| `providers/.../claude_agent_sdk/alive.rs` | Whether another core owns a session | Already replaced (ADR 0053, null signal) | None needed |
| `gui/src/core_client/update/flow.rs` (`/proc/self/exe`, `/proc/<pid>/exe`) | The Update record's old and new GUI identities | Yes: without them the record names no old GUI and the launch entry as the new one, so a reopened old build is not offered the newer one | `proc_pidpath` for the own and the child's pid |
| `runtime/src/lane_verification.rs:485` (`/proc/self/fd` link) | A lane artifact's opened path | No: not on the restart, stop or Update path. macOS already skips it and keeps the path and file-state checks | `fcntl(F_GETPATH)` (*measured*), as a separate change if wanted |
| `runtime/src/escalation_review/gate/owned_repo.rs` | The owned-repo probe | **Out of scope**: it fails safe to ordinary review on macOS. Known gap, not changed here | None |
| Test support (`shared-test-support/product_exec/*`, `kill_observer/tree.rs`) | The product exec and kill fixtures; `product_exec/process.rs` reopens the supervised process's standard-stream pipes through `/proc/<reaper>/fd/<n>` and relies on a subreaper and `pidfd` | Yes, for the macOS product tests | Observation by `proc_listpids`, `proc_pidinfo` and `kqueue` `EVFILT_PROC`. The darwin reaper passes the three pipes to the test over a Unix socket (`SCM_RIGHTS`) instead of reopening them, and cleans up by putting the fixture's whole family in one process group that it kills and confirms empty (the ADR 0053 D4 wait), since macOS has no subreaper; a fixture descendant that leaves the group is out of scope as in gap 1 |

## Decision

### D1. The same in-place exec handoff on aarch64-darwin

Planned restart on macOS keeps the Linux design: the same process execs the verified successor and
passes the lifetime lock's description and a single-use ticket. Every platform-neutral part is
shared unchanged: capture, the restart transaction and its compare-and-swap, the storage drain,
`HostRestartGate`, the refusals (`InvocationsRunning`, `ApprovalsPending`, `ChildReapUnconfirmed`
and the others), the restart diagnostics, the format versions and the cache rule for a verified
planned handoff (AGENTS.md, "Verified planned core handoff"). Only the primitives in the table above
change, behind one platform module per crate (`core_instance::handoff::sys`,
`evorch_core::lifecycle::{signals,shutdown_watchdog}::sys`, `core_launcher::handoff::supervisor`),
with the Linux code moved, not rewritten. Specifically on macOS:

1. The exec is `posix_spawn` with `POSIX_SPAWN_SETEXEC | POSIX_SPAWN_CLOEXEC_DEFAULT |
   POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF`, inheriting exactly the standard streams, the
   lifetime descriptor and the ticket's read end. A returned error takes the existing failure path
   (restore flags and the signal reader, FailedClosed, no business admission).
2. The ticket is a pipe (D1 table). Its format and its bindings do not change;
   `HANDOFF_FORMAT_VERSION` stays as it is, because a darwin ticket is never read by a Linux core.
3. The successor's entry checks are the same list: one thread, exactly the two inherited
   descriptors above the standard streams, the ticket a FIFO read without blocking within
   8192 B, the lifetime file regular and opened read-write, the lock held, the signal mask blocking
   `SIGINT` and `SIGTERM`, the configuration identity and the running build identity equal to the
   record. Any failure terminates; it never falls back to a cold acquire.
4. The signal inbox is a dedicated `sigwait` reader thread; the watchdog observes through a kqueue
   registered at single-threaded entry plus one `sigpending` check at that moment; the
   physical-adopt deadline uses `setitimer`. **The final pending check** (`StoppedSignals::check_pending`
   and `exec_pending` in `restart/finalization/later.rs`, which forbid the exec when a shutdown
   signal arrived after the reader stopped) has **its own** kqueue, registered at the same
   single-threaded entry as the watchdog's. Darwin's `EVFILT_SIGNAL` behaves as `EV_CLEAR`: reading
   an event resets that registration's count, so one kqueue shared by two readers would let the
   watchdog's read hide a delivery from the final check. With one registration per observer, each
   keeps its own count; the final check adds every count it reads to a persistent per-signal
   total in memory, so reading it again never loses what it saw. Neither consumes the signal: the lifecycle counts, per signal, the forwarded signals it has **consumed**
   (read from the reader's pipe and latched as a shutdown request), and the kqueue (with the entry
   `sigpending` check) counts delivery attempts. When the reader is stopped and joined, its pipe is
   drained into the lifecycle's latch before the final check, so a signal the reader took but Tokio
   had not read yet is latched, not dropped. A delivered count above the consumed count means a
   signal is pending, forwarded but unread, or arrived after the reader stopped, and the exec is
   refused as on Linux. Two deliveries that the kernel merged into one
   pending signal can make this report a signal that the reader already took; that errs towards
   refusing the exec (a shutdown really was requested), never towards losing one. No component relies on `sigpending` from a thread
   other than the only one, because Darwin keeps a process-directed signal pending on one thread.
5. Only aarch64-darwin is enabled. Other non-Linux targets keep the current refusals.

### D2. Clean stop and cold adoption on aarch64-darwin

`CleanStop`, finalization, `product_exit`, `shutdown_watchdog` and the signal reader are compiled and
used on aarch64-darwin, replacing the plain `OperatorSignals` there. `ColdBootProof` and
`clean_cold::classify` are enabled, so a cold start adopts exactly one verified clean seal with
current authority, as on Linux. The runtime's own gates are opened too:
`runtime/src/quiesce/clean_stop.rs::begin_clean_stop` (which returns `RestartBusy` off Linux, so a
stop exits unconfirmed without a seal) and `runtime/src/runtime/cold_restart.rs::prepare_clean_cold_boot`
(compiled on Linux only). The budgets (45 s, 75 s, 85 s, exit code 74) are unchanged.

Owned children must be confirmed gone before the seal or the exec. On macOS a ledger entry of an
ordinary owned child (shell, git, MCP server and the others started through `sandbox::owned`) is
retired only after the group is killed and confirmed empty before its leader is reaped, using the
same `kill_and_confirm_group` as the SDK child (ADR 0053 D4); a group that cannot be confirmed keeps
the entry, so the restart's `ChildReapUnconfirmed` refusal and the stop's existing handling apply.
Today `GroupChild::wait` and `reap_in_background` confirm only the leader's reap on macOS, and the
synchronous paths `StdioSession::reap_launcher` and `StdioSession::drop` (`sandbox/src/session.rs`,
used by PTY jobs, LSP servers and the JS worker) retire ledger entries the same way; all of them get
the group-empty confirmation (a blocking variant for the synchronous paths), each with its own
retirement test. This change is part of D2.

**Every Linux gate on the path is opened or justified.** Besides those named in this ADR, each
step's PR lists the `cfg(target_os = "linux")` and `cfg!(target_os = "linux")` sites on its path
(found by searching, not from memory) and says for each whether it is opened for aarch64-darwin or
why it stays.

### D3. Update on aarch64-darwin

The core's Update leaf, the resolver and the candidate probe run on aarch64-darwin; the probe uses
the process-group supervisor (D1 table) and accepts a thin arm64 Mach-O. The GUI's Update panel is
enabled on aarch64-darwin. Update stops the old core with a clean stop and cold-starts the new one,
so it does not use the planned-restart evidence of `core_client/connection.rs` or
`wait_for_successor`. The GUI keeps the launch guard from the stop to the start, as on Linux.

The Update leaf is registered without the planned-restart composition: it needs no finalization
owner, environment builder, `CurrentElf` record or restart targets. It reads its targets from an
`UpdateCatalog` (the Update entries of the local restart config, and the running core's schema and
platform) and takes the runtime's spawn ledger. The Update and planned-restart readers share one
settings snapshot and revision (`RestartSettings`), so a settings change that either reader sees
moves the revision a planned-restart binding is checked against. The probe of the built core is
the common one: it validates the whole `--describe-handoff` description (its format, the build
identity and the final image), after which Update compares only the platform and the schema range
with the running core. The flag and the description format stay as they are, because a running
core of an older release probes a newer build through them. As on Linux, the GUI rechecks the
prepared entries' file identity (`update_paths::recheck`: device, inode, size and change time,
carried in `UpdatePrepared` as `FileIdentity`) immediately before each start; it does not recompute a
digest, and the probe describes the final image reached from the entry, which may be a wrapper.
This ADR keeps that guarantee as it is and does not widen it. Because the probe executes the same
entry file whose identity is rechecked, a **core** binary that macOS refuses to run (an invalid
code signature, a quarantined download) fails in the probe, before anything is captured or stopped.
The GUI entry is only identity-checked, not executed before the stop (as on Linux,
`restart/public/update.rs::build` probes only `core.path`); a new GUI that macOS refuses to run
fails after the new core is up, and the old window, which reads end of file from the new window's
report pipe, stays open with the failure shown (`update/handoff.rs`). This ADR does not add a GUI
preflight.
The GUI's own executable identities that the Update record keeps (`update/flow.rs`, the old window's
`/proc/self/exe` and the new window's `/proc/<pid>/exe`) use `proc_pidpath` on macOS, so that the
record names the replaced and the new GUI and a reopened old build is offered the newer one.

### D4. Management on aarch64-darwin

`publish_with` receives "this platform can run the effects" instead of `cfg!(target_os = "linux")`:
Linux, or aarch64-darwin once D2 is in. The all-or-nothing publication stays: every leaf is
installed or nothing is advertised. Where the planned restart leaf is not installed on macOS, the
restart leaf installed there answers the management status (the epoch that a clean stop reads) and
refuses planned-restart operations with `UnsupportedCapability` and a reason; see
[owner decision 5](#owner-decisions).
Publication is not the only gate: the workbench host's admin service refuses every management
submission off Linux on its own (`workbench-host/src/admin/service.rs`, "management effects require
Linux"), and the management CLI client is compiled for Linux only and exits with an error elsewhere
(`evorch/src/cli/core_admin.rs`). Both are opened for aarch64-darwin in the same step as
publication, so that `evorch core graphs` and `evorch core quarantine` can list and dispose of
captured work on a macOS core.

### D5. Guarantee wording

The core status and the documentation state, as ADR 0052 owner decision 1 does for the sandbox,
that on macOS a restart or a stop confirms that every process that stayed in a child's process
group is gone, not that no descendant left it.

## Alternatives considered

- **Planned restart as a clean stop followed by a cold start** (what Update already does). Simpler:
  no exec boundary on macOS. Rejected as the default because it weakens G2: a clean stop seals after
  a bounded natural wait and leaves work that did not reach a safe point as needs attention, while a
  planned restart waits for shells (300 s by default), can be cancelled before capture with the core
  still serving, and adopts its own capture. It also needs a client to
  start the successor; a restart requested with `--no-wait` or from a client that disconnects would
  leave no core. It stays available in practice: an operator can stop and start by hand.
- **Spawn the successor as a new process and exit** (inheriting the lock into a child). Rejected: a
  new pid breaks the ticket's pid binding and the learning-job and SDK records that use the core's
  pid and start time, two processes hold the lock for a moment, and the successor must wait for its
  parent's exit. `POSIX_SPAWN_SETEXEC` gives the same process and an exact descriptor set, which is
  better than the Linux fallback.
- **Plain `execve` with a marking pass over `PROC_PIDLISTFDS`.** Rejected: without `pipe2`,
  `accept4` or `SOCK_CLOEXEC` on macOS, a descriptor created by another thread between the pass and
  the exec could leak; the successor would then refuse (fail-closed) and the restart would end as
  needs attention for no reason. `POSIX_SPAWN_CLOEXEC_DEFAULT` removes the race.
- **A sealed temporary file instead of a pipe.** macOS has no file seals. An unlinked file opened
  read-only gives the same result as a pipe with more checks (link count, mode, offset); the pipe is
  simpler and consumed by reading.
- **launchd (a LaunchAgent with `KeepAlive`) to restart the core.** Rejected by ADR 0045 §2: the core
  is not a resident service.
- **Keep macOS Linux-only for these features** (status quo). Rejected: Update and restart are the
  normal way to move to a new build, and without clean stop every exit on macOS leaves captured work
  as needs attention.

## Gaps against Linux

1. **Escaped descendants** (ADR 0052 gap 2). A descendant of a tool child or of the probe that left
   its process group is not stopped by a planned restart or a clean stop. A tool child's descendant
   keeps its Seatbelt profile; nothing of it is part of the run's state, because the run's calls are
   settled from the join records before capture. **The probe is different**: it runs the restart
   or Update entry, possibly a wrapper, in the core's environment without a Seatbelt profile (as on
   Linux, where the private supervisor is not a sandbox either), so a detached helper started by a
   wrapper would be left running **unsandboxed**. On Linux the subreaper and `PR_SET_PDEATHSIG`
   reclaim it; on macOS nothing does. The same holds for the **command resolver** of a restart or
   Update target (`restart/public/resolver.rs`, started unsandboxed through `OwnedChild`): a
   detached build helper it starts can stay running after its group is confirmed empty. The entry
   and the resolver are trusted (only a verified local connection of the same user or a direct file
   edit can set a target, and a sandboxed agent must not be able to write it), so this is a
   leftover process of a trusted program, not an escape from the sandbox. Accepted for the ordinary shell by ADR 0052 owner decision 2 and for
   the SDK child by ADR 0053 owner decision 2; owner decision 2 of this ADR extends it
   to restart and stop.
2. **Per-thread signal mask by construction.** Linux reads every thread's mask before exec. macOS
   cannot read another thread's mask, so the guarantee rests on the mask being set before the first
   thread, on no code unblocking `SIGINT`/`SIGTERM` (a new check in `scripts/` forbids it
   outside the signal module, as the cache and publish boundaries are checked today), and on the exec setting
   the successor's mask itself. A thread that unblocks one anyway would let a signal end the core
   with the default action; the next cold start treats that as an unsealed exit (needs attention,
   nothing silently resumed). Owner decision 3.
3. **Lock proof by re-locking.** Proves that this process holds the exclusive lock after the check,
   not that it held it before; sufficient for G1 (above). No question.
4. **The owned-repo probe** stays unavailable on macOS and fails safe to ordinary review. Not
   changed here.
5. **Intel Macs** (x86_64-darwin) and other non-Linux targets keep the refusals. Owner decision 1.

## Tests

Following the `test-policy` skill: no sleeps, fixed timeouts or wall-clock assertions; completion is
observed through events the target emits (the successor's ready hello on the socket, end of file on a
pipe, `kqueue` `NOTE_EXIT`, a process's exit status); hangs are the runner's job
(`.config/nextest.toml`). Each new time-dependent test is repeated before merge and the count is
written in its PR. Platform-neutral logic (capture, the transaction, the seal, the compare-and-swap,
the refusals, the GUI state machines) stays covered by the existing Linux suites and is **not**
duplicated on macOS. Real macOS tests cover only what is platform-specific:

- **Exec boundary** (`core-instance`, a fixture binary, macOS only): exactly the allowlisted
  descriptors are inherited, with a stray descriptor without `FD_CLOEXEC` and a pipe made without
  atomic `CLOEXEC` present before the exec; the lifetime lock is still held (a second description
  gets `EWOULDBLOCK`); a `SIGTERM` sent while blocked before the exec is taken exactly once by the
  successor's inbox; an 8192 B ticket is accepted and a longer one refused before exec; the successor
  refuses an extra descriptor, a regular file as ticket, a FIFO whose writer stays open (refused at once, without waiting), a different pid, device or inode, and
  another build; a failed `SETEXEC` (missing target) restores the descriptor flags and the signal
  reader.
- **Build identity**: the path of the running binary is replaced after start; `CurrentElf::record`
  and the running identity still name the running image, `revalidate` refuses the replaced path, and
  a fat or x86_64 Mach-O is refused.
- **Signals and watchdog**: a signal that the watchdog's kqueue reports first (read before the
  final check runs) is still counted by the final check's own kqueue, and the exec is refused; the
  reader thread takes a signal sent before it started (pending since
  single-threaded entry) and one sent while it waits, each exactly once; after the reader is stopped,
  a new signal stays pending. The watchdog records a signal sent before its kqueue was registered
  (through the entry `sigpending` check) and one sent later while the lifecycle thread is
  deliberately held blocked (a barrier the test owns), and neither observation consumes the signal. The physical-adopt deadline is tested in a
  child process that never completes adoption; the test waits for its exit status and asserts the
  exit code, not the time it took (a kernel timer cannot run on virtual time; the reason is written
  in the test).
- **Probe supervisor**: a candidate that never answers is killed with its group when the probe is
  cancelled; a candidate that starts a grandchild in its group leaves an empty group; the core
  killed with `SIGKILL` makes the supervisor kill the group (observed through `NOTE_EXIT` and the
  empty group).
- **Learning-job origins**: an exec successor sees its predecessor's instance as dead; a different
  boot session is dead; a live other core is alive.
- **Product paths on macOS**, reusing the existing scenarios rather than new copies:
  `evorch-core/tests/planned_exec.rs` (product exec reaches bootstrap; an unexpected inherited
  descriptor is refused without cold fallback); for the cache contract (AGENTS.md, "Cache
  correctness gate"), with their independent wire-prefix assertions, from `public_restart_cache.rs`
  `a_same_build_public_restart_preserves_the_sent_prefix_and_settings` (planned restart),
  `cold_responses_keep_affinity_full_prefix_and_tool_result_through_the_next_turn` (clean stop, then
  a cold start that adopts the seal and continues the run) and
  `cold_adoption_after_build_update_has_one_tools_only_wire_boundary`, and from
  `planned_exec_cache.rs` `raw_exec_different_build_changed_catalog_has_one_tools_only_boundary`
  (a planned handoff with a changed catalog: unchanged history and affinity, one tools-only
  boundary, prefix reuse on the next turn); the existing final-signal race tests of
  `restart/finalization` (a signal after the reader stopped forbids the exec), ported to the kqueue
  check, plus a new race test that holds the Tokio consumer (a barrier the test owns) while the
  reader forwards a signal and then stops the reader: the exec must be refused; a public restart
  with `--interrupt-on-timeout` that interrupts a call proved not dispatched; an ordinary owned
  shell child whose descendant stays in its group, stopped by a clean stop and by a restart, with
  the group confirmed empty before the ledger entry is retired; the planned-shutdown watchdog
  worker cell, the GUI's
  `core_client::clean_stop` update test (no longer ignored on aarch64-darwin) and the management
  publication test (`admin_composition/capability/tests.rs`), plus one successful management
  mutation on a running macOS core through the real CLI (`evorch core graphs` or `evorch core
  quarantine` disposing of a captured graph), since publication alone does not prove the effects
  are enabled. The Update record test reopens the old GUI build after an Update and checks that the
  newer build is offered.
- **Claude Agent SDK runs across a core restart** (AGENTS.md, "SDK verification"): the pinned-SDK
  restart suite `runtime/tests/claude_agent_sdk_restart.rs` (cold boot and planned handoff, each
  with and without a changed catalog, checking host input, the MCP catalog, call/result pairing and follow-up prefix
  reuse on the bytes the mock received) runs on macOS against the darwin bundle. It needs the bundle,
  so it runs in the bundle-enabled `macos-seatbelt` job next to the other runtime SDK suites, not in
  the new job (see [CI](#ci) for its time).
- **Kept Linux-only**: the `/proc` and `signalfd` unit tests of the Linux module, the CEF expiry
  cells and the release-build expiry job.

## CI

**Measured** (`gh`, the five most recent successful `ci.yml` push runs on `main`, 2026-12-24 19:23Z
to 2026-12-25 02:04Z):

| Run | `macos-seatbelt` | Longest Linux job |
|---|---|---|
| 51706510782 | 22m07s | 31m14s, `tests (runtime 4/5)` |
| 51689468342 | 27m00s | 35m35s, `tests (runtime 2/5)` |
| 51683800564 | 29m41s | 37m40s, `tests (runtime 1/5)` |
| 51681382632 | 23m09s | 33m24s, `tests (runtime 2/5)` |
| 51652285800 | 29m56s | 35m50s, `tests (runtime 1/5)` |

The macOS job already takes 22 to 30 minutes against a Linux critical path of 31 to 38 minutes, so
it has only about 2 to 9 minutes left, and its path filter does not cover `crates/core-instance`,
`crates/core-launcher`, `crates/evorch-core` or `crates/gui`. Adding the tests above to it would
make it the critical path.

**Decision:** a second macOS job, `macos-core-lifecycle`, runs in parallel with the Linux jobs and
with `macos-seatbelt`. It has its own path filter (`crates/(core-instance|core-launcher|evorch-core|storage|workbench-host)/`,
`crates/gui/src/core_client/`, `crates/core-client-e2e/`, `crates/evorch/src/cli/`, `crates/sandbox/` (the group confirmation of D2), `crates/runtime/src/(quiesce|runtime|learning_jobs)` (clean stop, cold restart, restart handoff and transaction, the tools-only boundary) and their tests, `crates/test-support/`, `scripts/product-artifact.sh`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` and the workflow)
and its own Rust cache key, builds no Nix bundle, and joins the aggregate `ci` check with the same
skip rule as `macos-seatbelt`. Condition, as ADR 0053 owner decision 5: **the job stays at or under
the current Linux critical path**, so the wall time of a CI run does not grow. The product scenarios
(`planned_exec.rs`, `public_restart_cache.rs`, `planned_exec_cache.rs`, `update_restart.rs`) need a
sealed product executable and manifest (`ProductArtifact::require` / `require_from_env`), which today
only the Ubuntu `product-artifact` job builds. The job therefore also builds a sealed darwin product
with `scripts/product-artifact.sh build` (ported to aarch64-darwin in step 3, where these scenarios
first run) and exports its variables to the test steps. Estimate, with a warm cache: about 6 to 10
minutes for the debug test binaries of `core-instance`, `core-launcher`, `evorch-core`,
`core-client-e2e` and the GUI library, about 6 to 10 minutes for the release product, and 2 to 4
minutes of tests, about 15 to 24 minutes in all, against a budget of about 31 minutes (the shortest
critical path measured). If the measured time leaves too little margin, the release product moves
into its own parallel macOS job whose artifact the test job downloads, as the Linux
`product-artifact` job does. Step 2
records the job's completion against the last Linux job of the same run, and every later step that
changes the job records it again. If it would exceed the critical path: narrow the filter per step
(the GUI tests only for `crates/gui/` changes), then move the product scenarios behind the
`release-expiry`-style single-build pattern. The repository is public, so macOS minutes are not
billed; the cost is the macOS concurrency limit, which two macOS jobs per run stay within.

**Step 3d: a third macOS job, `macos-core-product`** (approved by the owner with PR #2069). The
measured release product did not fit: in `macos-core-lifecycle` the web UI and the release build
alone took about 25 minutes without a cache, and the job hit its 45-minute timeout. The sealed
darwin product, the real `evorch` CLI and the tests that need them (the CLI against the product
core, and from step 3d-2 the cold cache scenarios of `public_restart_cache.rs`) therefore run in
`macos-core-product`, in parallel with `macos-core-lifecycle`. It builds the web UI and the product
on the runner (`scripts/build-web-ui.sh`, then `scripts/product-artifact.sh build`) and checks
that the product is a thin arm64 Mach-O (`lipo`). Its path filter is `macos-core-lifecycle`'s plus
the web UI scripts; it has its own Rust cache key (saved on `main` pushes only) and joins the
aggregate `ci` check with the same skip rule. Measured in run 51830260183 (PR #2069, no cache):
`macos-core-product` 34m20s (web UI and release build and seal 26m40s, CLI 45s, test build and run
6m24s), `macos-core-lifecycle` 27m, `macos-seatbelt` 36m28s, against a Linux critical path of
31m27s (`tests (runtime 3/5)`). So without a cache the product job is about 3 minutes over the
critical path, which a pull request that changes `Cargo.lock` meets; with the cache that `main`
saves it is expected to fit, and the later steps record the warm time. Its timeout is 60 minutes, as
for the Linux `product-artifact` job. With three macOS jobs per run, two overlapping runs need six
macOS runners, one more than the concurrency limit, so one of them can queue.

**Lighter macOS jobs (2026-12-26, PRs #2115 and #2116).** The concurrency limit became the
bottleneck: from 2026-12-24 to 12-26 a waiting macOS job found five already running in 77% of
samples, and the jobs spent their time compiling workspace crates (median job time of the
successful runs: `macos-core-lifecycle` 18.4 minutes, `macos-core-product` 35.0, `macos-seatbelt`
29.4, about 83 runner minutes for a run that needs all three; compiling against testing in one
measured log of each: 22.8 against 1.5, 34.6 against 0.3, 19.5 against 16.7 minutes). The jobs
keep every suite and every test of this ADR and of ADR 0053 D5. What changed:

- Every test step of a job selects the same packages and features, so each crate is compiled once
  per job instead of once per step. A step's filter now also names its package, since the
  selection holds the libraries of several packages; the test names and modules it selects are
  unchanged. The libraries are therefore compiled with the features of the whole selection (for
  example `evorch-core/bootstrap-test-support` in `macos-core-lifecycle`), as the Linux `runtime`
  group already compiles them, so a filter may also select a test that only such a feature
  compiles.
- `macos-core-product` needs `product-artifact` and takes its `web-ui-dist` instead of building the
  wasm web UI on the runner; the darwin core still embeds the dist and is still checked to be a
  thin arm64 Mach-O. Its release build uses sccache (purpose `darwin-release`, saved by `main`
  pushes only) next to its Rust cache.
- `macos-core-lifecycle` and `macos-seatbelt` have no Rust cache: it held only dependencies, and
  the one cold `macos-core-lifecycle` run of that period (51897798179) compiled as long as the warm
  ones.
- The macOS debug builds have no debuginfo.
- #2115 fixes the two SDK cases that failed `macos-seatbelt` (a lifecycle event missed by a late
  subscription, and the 201-turn effort measurement cut by the 180-second runner timeout).

Measured after both PRs, on `main` push runs (job times in minutes, every job passed):

| Job | Before (median) | Cold, run 51951509787 | Warm, run 51971857788 |
|---|---|---|---|
| `macos-core-lifecycle` | 18.4 | 15.9 | 17.0 |
| `macos-core-product` | 35.0 | 33.3 | 17.9 |
| `macos-seatbelt` | 29.4 | 24.8 | 17.7 |
| Runner minutes for a run that needs all three | about 83 | 74.0 | 52.6 |

The cold run was the first writer of the `darwin-release` sccache archive (2 hits, 811 misses).
Its product Rust cache also started empty, because the debuginfo variables changed the cache key;
its seal step still took 20.1 minutes against 24.1. In the warm run both caches were restored, and
the seal step took 9.8 minutes. Between the two runs `main` added suites to `macos-core-lifecycle`
and `macos-seatbelt`; the compile step of `macos-core-lifecycle` took about 12 to 13 minutes in
both. The jobs of the warm run still waited 69 to 78 minutes for a macOS slot. The
`darwin-release` directory is near its limit (298 to 301 MiB against 320 MiB).
sccache keeps it under that limit by evicting the least recently used entries, so a larger build
loses hits instead of failing; if the hit rate of the seal step drops, raise the limit and the
reservation of `darwin-release` in `scripts/sccache-ci.sh`.

**The macOS jobs start after the cheap Linux gates (2026-12-27, owner decision B2).** All three
macOS jobs need `lint`, `quick-checks` and `scope-gate`. On a pull request they run only when all
three succeeded; a `main` push runs them whatever those gates report. This is the ADR 0053 D5
amendment: the wall-time condition of owner decision 7 is counted from the end of those gates.
The owner also considered collapsing the macOS jobs of `main` pushes with job-level concurrency
(B4) and dropped it. The workflow-level concurrency group already lets only one `main` run execute
and replaces a waiting `main` run with the newest one, so job-level concurrency would never see two
`main` runs at once. A `main` push keeps running all three macOS jobs, apart from a run that a newer
push replaces while it waits.

The one addition to `macos-seatbelt` is the SDK restart suite above, which needs the darwin bundle
that only that job builds. It is one more test binary of `runtime` with the `recovery-test-support`
feature that the job already compiles for its runtime SDK suites, so the expected addition is about
1 to 2 minutes, inside the 2 to 9 minutes left. Steps 3 and 5 record that job's time as well; if it
would cross the critical path, the SDK steps move to their own parallel job as ADR 0053 D5 step 3
already allows.

## Implementation plan

Each step is one PR; Linux behaviour does not change, and every step keeps the macOS refusals until
the step that enables its feature.

1. **Platform primitives** (`core-instance`, `runtime` learning-job origins, and the darwin
   product-exec test fixture: the `SCM_RIGHTS` stream transport and the process-group reaper): the platform modules
   with the Linux code moved unchanged, and the macOS equivalents of thread count, descriptor list,
   pinned image identity (Mach-O), lock proof, pipe ticket, the `sigwait` signal reader and the entry-registered kqueue observer, `setitimer`
   deadline, start time and boot session; the exec-boundary, build-identity, signal and origin tests
   on macOS. Nothing calls them on macOS yet.
2. **CI job** `macos-core-lifecycle` with step 1's tests, its time recorded against the Linux
   critical path of the same run.
3. **Clean stop and cold adoption** (D2): group-empty confirmation for every ordinary owned child
   on macOS and its test; lifecycle, finalization, watchdog and signal reader on aarch64-darwin,
   `ColdBootProof`, `clean_cold::classify`, `begin_clean_stop` and `prepare_clean_cold_boot`, the
   watchdog cell, the clean-stop cold-adoption cache scenarios and the cold-boot cases of the
   pinned-SDK restart suite on macOS; management published on aarch64-darwin with the restart leaf
   still refusing, the admin service's effects gate and the management CLI opened there, and the
   CLI disposal test on macOS (D4, owner decision 5). The clean-stop ingress is registered on
   its own: today its only production registration is inside `admin_composition/restart.rs::install_linux`,
   after the restart targets and the finalization owner, so this step splits the stop registration
   out of it and installs it on aarch64-darwin next to the unsupported planned-restart facade
   (otherwise `AdminService::submit_clean_stop` stays unavailable and the public-stop scenarios
   cannot run). The restart facade installed in this step answers `status()` (the management epoch
   that the CLI's stop, graph release and resume, the GUI's clean stop and the public-stop fixture
   read first) and refuses only planned-restart inspection, commit and cancellation while no planned
   restart leaf is installed; a
   test runs stop, graph release and resume against this intermediate facade. The internal pieces
   that a clean seal needs from the planned-restart code (`handoff_description::describe` with
   `HandoffDescription` for `ProductExitContext::clean_metadata`, and the recipe types that clean-stop
   recipe collection imports) are split out and compiled on aarch64-darwin here, without the public
   `--describe-handoff` probe (steps 5 and 6). The management CLI's connect-only diagnostics
   (`core_launcher::handoff::diagnostics`: `ConnectTarget`, `ReconnectPolicy` and the receipts they
   read, used by `core_admin/flow.rs` and `core_admin/interrupt.rs`) move here as well, since the CLI
   needs them even for a graph disposal.
4. **Probe and targets** (`core_launcher::handoff` on aarch64-darwin): the process-group supervisor
   and Mach-O identity in `CurrentElf`, with the supervisor tests run against a test-only
   description. The product's `--describe-handoff` stays unavailable on macOS in this step (it
   answers no compatible description), so that no core can choose a build of this step as a
   planned-restart target before that build can adopt a handoff; a test checks that such a target
   is refused before capture.

   Step 6 makes the product answer `--describe-handoff` on aarch64-darwin so that the Update probe
   can read it. Answering the probe is not advertising a handoff the build can adopt: a darwin core
   installs no planned restart leaf, so nothing takes a planned target from the description. Step 5
   therefore has to make a build that can adopt distinguishable in its description (for example by
   a handoff format that only an adopting darwin build reports) and refuse any other darwin build
   before capture, including one of step 6.
4a. **Update and clean stop independent of the planned restart** (both platforms, no behaviour
   change): `admin_composition/restart.rs` registers the clean-stop ingress, the Update leaf and the
   planned-restart leaf separately. The Update leaf takes an `UpdateCatalog` split out of
   `LocalTargets` and the runtime's spawn ledger instead of the planned-restart coordinator and
   targets; the two catalogs share one `RestartSettings` (settings snapshot and revision), and the
   composition describes the running core once for both. On Linux the result stays all or nothing: Update and the clean-stop ingress are installed
   only together with the planned-restart leaf, as before.
5. **Planned restart** (D1): the exec handoff, `planned_entry` and the `main.rs` entry on
   aarch64-darwin, together with a handoff format in the `darwin-aarch64` description that only a
   build that can adopt advertises (the description itself is answered from step 6 on; if this step
   lands first, it enables the darwin `--describe-handoff` itself), the restart
   leaf installed, and the restart's own gates opened
   (`restart/public/implementation.rs::supported`, `restart/force.rs::ForcePhase::new`,
   `runtime/src/quiesce/force.rs::begin_lifecycle_interrupt`); the GUI's planned-restart evidence and
   connect-only successor wait (`core_client/connection.rs`), so that a GUI does not take a planned
   restart for a crash; `planned_exec.rs`, the planned-restart cache scenarios, the final-signal race
   tests, the interruption test and the planned-handoff cases of the SDK restart suite on macOS.
   `planned_exec_cache.rs` builds its own predecessor and successor (it copies
   `CARGO_BIN_EXE_evorch-core`, strips it with GNU `strip` options, binds the copy with the Linux-only
   `test_support::guard_bundle::bind_copy`, and its predecessor uses the ELF `.init_array`
   constructor of `shared-test-support/signal_entry.rs`); this step gives it a Mach-O path (a
   `__mod_init_func` constructor, Apple `strip`, and the darwin binding or none where the darwin
   guard has no bundle) so that its tools-only boundary assertions run on macOS.
6. **Update** (D3, after steps 3, 4 and 4a): the Update leaf, the resolver, the product's darwin
   `--describe-handoff` for the Update probe and the GUI panel on aarch64-darwin, the Update record's GUI identities through `proc_pidpath`; the GUI clean-stop
   update test and the reopened-old-build test on macOS, and the GUI Update path's cache scenarios
   from `core-client-e2e/tests/update_restart.rs`
   (`an_update_hands_the_conversation_to_the_product_without_disturbing_what_was_sent` and
   `an_update_from_an_older_catalog_has_one_tools_only_wire_boundary`), which drive the resolver,
   the launch guard and the successor start of a real Update with independent wire-prefix
   assertions; the built-in `#evorch-gui-cef` preset hidden on macOS (owner decision 8); the user documentation of the macOS level
   and gaps (D5, `docs/update.md`, `docs/config/evorch-core.md`). This ADR is marked implemented
   only once both step 5 and step 6 are done.

## Owner decisions

Decided by the owner on 2026-12-25, accepting each recommendation of the proposal as written:

1. **Platform scope.** Enable these features on aarch64-darwin only, and keep the refusals on Intel
   Macs and other non-Linux targets: **yes**, matching ADR 0053.
2. **Escaped descendants at restart and stop.** Extend ADR 0052 owner decision 2 (and ADR 0053's) to
   planned restart, clean stop and the Update probe: on macOS "every owned child is stopped" means
   every process that stayed in its group is gone: **yes**. For the probe this includes that a
   detached helper of a trusted restart or Update entry, or of its command resolver, is left running
   without a sandbox (gap 1). Process tracking is not required first.
3. **Signal mask by construction.** Accept that macOS cannot inspect other threads' masks, with the
   mask set before the first thread, the boundary script forbidding an unblock elsewhere and the exec
   setting the successor's mask: **yes**.
4. **In-place exec (D1) rather than stop-and-cold-start** for planned restart on macOS: **in-place exec**,
   because the alternative weakens G2 and needs a client to start the successor.
5. **Management publication before planned restart.** Publish management on aarch64-darwin at step
   3, with the restart leaf answering `UnsupportedCapability` until step 5, so that quarantined
   graphs from a clean stop can be listed and disposed of: **yes**. The alternative would keep
   needs-attention graphs without a management path on macOS until step 5.
6. **Build format.** Accept only a thin arm64 Mach-O as a restart or Update target on macOS, refusing
   universal binaries as targets (a running universal binary still cold-starts and is identified by
   its file hash): **yes**. The Nix outputs are thin, and one format keeps target
   admission simple.
7. **CI.** A second parallel macOS job under the ADR 0053 wall-time condition, required through the
   aggregate `ci` check for its paths, rather than more steps in `macos-seatbelt`: **yes**,
   because `macos-seatbelt` has only about 2 to 9 minutes left before it becomes the critical path.
   Amended at step 3d: the sealed darwin product and its tests run in a third parallel job,
   `macos-core-product` (see [CI](#ci)), approved by the owner.
8. **The Update preset on macOS.** The GUI's only built-in Update preset builds `#evorch-gui-cef`
   (`update/preset.rs`), which `flake.nix` exports on x86_64-linux only (`isCefSystem`); on
   aarch64-darwin the flake has no GUI package at all. Hide that preset on macOS in step 6 and let
   the panel point to a configured Update target (the `argv` resolver kind with `gui_suffix` and
   `core_suffix`, the only kind the Update list accepts; a fixed-path restart target does not
   appear there), and leave a darwin GUI flake output
   with its own preset to a separate packaging change: **yes**. A darwin GUI package is
   its own packaging decision, and Update works with a configured target meanwhile.

## Consequences

- Apple Silicon Macs get planned restart, clean stop with automatic resume, Update and the management
  commands, at the macOS guarantee level of ADR 0052 and ADR 0053.
- The exec boundary, signals and watchdog gain a second platform implementation; their contracts and
  formats stay single.
- CI gains two macOS jobs, `macos-core-lifecycle` and `macos-core-product`.
- ADR 0052's "Related Linux-only gaps" entry for management, planned restart, clean stop and updates
  is resolved on aarch64-darwin once step 6 is done; the owned-repo probe stays listed.

**Related:** ADR 0008, 0021, 0027, 0045 §1 §8 §9, 0052, 0053.
