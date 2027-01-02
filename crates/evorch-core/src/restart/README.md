# PR 20: current restart/recovery authority

Amended 2026-12-31 (todo 43, PR #2335): the Linux product no longer offers or accepts a planned restart: its restart leaf answers status only, as on aarch64-darwin; a planned-handoff entry is refused before any I/O without a cold fallback; the Linux `--describe-handoff` reports handoff format 3, so an older core's preflight refuses this build before capture or exec; and a planned adoption grants no tool-schema cache boundary (the AGENTS.md rule was removed). Clean stop, Update and cold recovery, the seal (2), the snapshot (5), the restart format, the schema and the protocol are unchanged; the remaining planned code is removed by later units. Sections and test names below that describe the product planned restart and its real-exec tests are historical.

Amended 2027-01-01 (todo 43 B-expiry): the planned finalization is removed (stages 9–12, the successor bootstrap and the capture-armed 10 s watchdog deadline). The OS watchdog has only the 85 s ordinary deadline. The preparation side (`request_planned`, restart targets, adoption and the exec primitives) remains until a later unit. The storage-drain and reap contracts shared with the clean stop are now checked by `restart::tests::clean_stop_drain` (T1–T7, T4b). Sections and test names below that describe finalization, M2, D-3b or a planned deadline are historical.

Amended 2027-01-01 (todo 43 BI-3): the exec primitives, the inherited-descriptor inspection, the physical adoption and the boot and physical-adopt deadlines are removed on Linux and aarch64-darwin. `preflight_exec` (used by the Update probe), the entry classification (handoff arguments are still refused), the restart receipt format and `BootFailure` stay. The preparation side, the restart targets and the logical adoption remain until later units. Sections and test names below that describe the exec or the physical adoption are historical.

Amended 2027-01-01 (todo 43 BI-4): the logical adoption (`adopt_restart_handoff`), the planned storage stage, the adopted host bootstrap and its post-Ready activation are compiled only for tests. `take_planned_exit`, `first_five`, the planned cleanup, the restart transaction guard, the bounded drain limits and `planned_probe_stats` are removed. Clean stop, Update, cold recovery and the readers of old records are unchanged. Sections below that describe these items, including the storage drain budget and the explicit shutdown ordering, are historical.

Amended 2027-01-02 (todo 43 BI-6): the in-process planned-restart coordinator is removed (request, preparation, forced interruption, resolver reservation, planned diagnostics, the Linux public adapter and its target, ledger and shell parts). The coordinator keeps the runtime and host Stop boundary, the shutdown transition, clean stop and the management status. Update, cold recovery and the readers of old records are unchanged. The core-launcher target types remain until a later unit. Sections and test names below that describe these items are historical.

ADR 0045 removed the process-owner registry, permits, handoff holds, worker and
owner-blocked retry loop. Historical measurement notes below record the earlier
implementation; their owner-specific assertions are not current contracts or
retained coverage.

## Current state (read first)

The PR3a/PR3b sections below are a chronological log. Where one says that
cold startup still quarantines every capture, that no signal emits a clean
seal, or that only tests obtain cold adoption, it describes that intermediate
change and is superseded by this summary (#883, #899, #1060, #1143, #1163,
#1174, #1184, #1194).

- **Planned restart target.** A `[core.restart.targets.<id>]` is either a fixed
  `path` or a command resolver (`argv`); never both. A sandbox agent must not
  be able to write the target or the resolver output. Refusals and the wait
  stage are reported through `RestartDiagnostic`; the operator ends a wait by
  stopping the shell through its normal controls and requesting again.
  `--interrupt-on-timeout` adds 30 s and only settles calls proved not
  dispatched (see below); it never stops a running shell or MCP call.
- **Clean stop (Linux).** `evorch core stop [--yes] [--user-config DIR]`, the
  GUI's "Stop core" and a real SIGTERM/SIGINT enter the same `CleanStop` owner.
  Natural wait is 45 s, the seal budget 75 s from acceptance; neither is an exit
  SLA. The whole shutdown is separately bounded by the OS watchdog's fixed
  85 s (D-3a2-A): past it the core `_exit(74)`s and an unreturned writer
  acknowledgement is **unknown**, never read as "not committed". A second
  request ends the natural wait only when it comes over the same
  existing connection (or is a real signal), never from another process or a
  new connection. A GUI that asked for the stop does not reconnect or spawn a
  core until the user chooses Reconnect. An individual Stop only stops its own
  run subtree and the core keeps running.
- **Cold adoption.** A cold start resumes a transaction automatically only with
  one unique, verified, complete clean seal and current authority. Anything else
  (unsealed exit, duplicate or damaged seal, changed durable state, authority or
  tool mismatch) is "needs attention". It comes in two kinds. A quarantined
  graph shows an ID in `core quarantine list` / `core graphs list` and is
  disposed of explicitly with those commands. A run without a recovery manifest
  (`NoCommittedManifest`, e.g. a component left out of the seal because a shell
  was still running at the end of the natural wait) has no graph ID, is not
  listed, and cannot be handled by the management CLI: check the restart
  diagnostic and the conversation state instead. A CLI invocation and its approval
  authority do not continue across processes (5b is not implemented). Archived
  roots defer delivery until unarchive.
- **DB and WAL.** Since #1174 a clean stop tries to truncate the WAL when the
  writer closes, but this is not guaranteed (an external reader leaves it
  non-empty). Treat `evorch-events.db`, `-wal` and `-shm` as one unit when copying
  or backing up. Before maintenance, confirm the PID has exited and the WAL is
  empty or absent; `docs/storage-maintenance.md` is the reference
  (auto_vacuum switch, `PRAGMA incremental_vacuum`, manual full VACUUM are three
  different operations).
- **First v3/v4 to v5 switch.** The old core has no clean stop: stop automatic
  restarts, `kill -TERM <PID>`, `tail --pid=<PID> -f /dev/null`, explicitly start
  the new build, confirm `status=ready`, then use the v5 CLI/GUI. See
  `docs/dev/single-core-integration.md`.

The planned exec path that ran after a capture (finalization) is removed.
Normal Stop/shutdown does not delete thread scratch.

Only owner-free handoff format 2 is supported. Old handoffs are rejected before
adoption; an old-to-new update requires stopping the old core and cold starting.
Startup and management first read relational format/phase/revision headers.
Old completed rows are not decoded by startup; old/unknown/mixed-format or
corrupt rows cannot be prepared automatically. Explicit legacy graph disposal
uses the existing writer's relational CAS and keeps snapshots, Stop, external
resources and scratch intact. No compatibility decoder or replacement registry
is involved. Current execution authority comes from trusted current thread/root,
project/trust, tombstone, incarnation and recovery-claim checks.

Owner-only heartbeat/socket/hold failure cells were removed. The retained core
matrices cover capture, transaction/nonce readback, invalidation retry, Stop and
shutdown races, real FD rollback, signals, control/web drain, durability and
scratch retention. The header-scan fault tests supplement (do not replace) the
real old-build cutover fixture required before merge. No owner removal is a
provider-input cache boundary.

## PR3a: persisted evidence is not permission to resume

Restart format 4 separates `PlannedExec` (reserved target and successor,
inherited lifetime lock and single-use ticket) from `CleanStop` (no target,
ticket or reserved successor). Snapshot format 5 binds typed shutdown
evidence to the completed tool wave and a separately recorded dispatch/join
observation; it does not persist approval tokens or
approval authority. Planned handoff probes require both exact format versions
before capture. Old records can be diagnosed and quarantined by their
relational headers without interpreting an old execution recipe.
The relational clean-stop fields are installed by storage migration v86.

Planned successors stage the captured pending follow-ups in the new inbox and
channel before making the whole graph active. The cut records only ordered IDs;
the intent contains the payload and the original receipt remains authoritative.
It is not a replay of the submission ledger.

The storage writer can persist and consume a clean seal in fixtures. A capture
commit is not a seal: the same writer must acknowledge its Barrier before
committing the seal, and consuming it is a separate CAS against a unique
candidate and the boot identity. Partial captures and planned Armed rows
cannot use this path. A corrupt seal cannot count as an ambiguous candidate.
The capture digest binds the exact ordered predecessor tools evidence; a seal
requires this evidence for members that have provider input.
**No signal, shutdown or startup path emits or consumes
a clean seal in this change.** Cold startup still quarantines captured
work, including a complete clean seal, and does not invoke the provider.
(Historical: superseded by PR3b ③b, see "Current state".)

PR3a fixes the evidence format and checks that would require another format or
schema change if added later. The remaining checks belong to the PR3b issuers
and adoption paths. The core and same-UID processes are inside the trust
boundary; sandboxed tools are assumed unable to write to the state DB. These
digests detect corrupt or inconsistent evidence, not coordinated forgery by
someone able to rewrite the state DB.

| Evidence | Source of truth | Validation point and owner |
|---|---|---|
| Seal, revision and DB identity | Same DB's relational header and immutable capture: metadata, expected members, manifests, edges, inventory and tools rows | PR3a `verify_seal` recomputes the digest in the writer transaction. `examine` excludes identified candidates with missing or malformed values or mismatches, without mutating them. An unreadable candidate ID, SQLite execution failure or unclassified error aborts the scan. |
| Seal consumption | Verified candidate ID, revision and digest, plus current DB/config and boot identity | PR3a writer checks uniqueness before the adoption CAS; multiple genuine candidates are quarantined together. PR3b ③a binds the actual Linux cold instance lock/build/epoch and current writer startup leases, then consumes and reads back this same seal. Only tests call this API until ③b. |
| Pre-dispatch interruption | Lifecycle receipt for the original call and a complete message wave, not the tool's output text alone | PR3a runtime validator checks the receipt and matching result. PR3b (1/3) issues the receipt for a typed shutdown at a pre-dispatch approval gate. The clean coordinator will also fence dispatch and settle other not-yet-dispatched calls. |
| Joined interruption or interrupted retry | Separate dispatch/join record for call/run, incarnation, attempt, wave, task and typed outcome; original `ToolUse` and normalized `ToolResult` from the message wave | PR3a runtime reconstructs the expected evidence from the join and compares the whole record. The join's call digest covers the full `ToolUse` block from the messages before executor argument rewriting, not the executor's internal arguments. The wave must contain one use and result per call. |
| Dispatch/join provenance | Trusted gate's typed outcome and the original task, joined with its real normalized result | PR3b (1/3) records the call digest at dispatch and binds it to that task's join. It checks the registry epoch, run, execution owner and original call ID in process and binds the current incarnation and provider wave. It does not infer provenance from tool text, a name fallback, or an approval registration. |
| Pending follow-up cut | Captured pending IDs in order, matching the snapshot, intent revision and original `Accepted` receipts | PR3a checks the cut during capture and stages matching inputs before planned activation; PR3b uses the same contract for clean capture and cold activation. |
| Predecessor tools | Ordered `restart_run_tools` rows | PR3a requires the rows for captured provider input and binds them into the seal; this is not a comparison of their contents with the provider request. |
| Predecessor tools match the provider request | Persisted intent/provider input and runtime authority/catalog | PR3b (2/3) derives the capture with `tool_snapshot` from the persisted intent and compares the saved provider input with `old.effective` during cold validation. The stable context and builtins are checked against current runtime authority and catalog. |
| Lane witness | Current durable lane root, thread, scope, generation and management revision | Clean captures bind the witness to the member JSON and seal digest. A missing or changed witness rejects only the affected lane component. Planned member JSON omits this field. |
| Current intent, terminal/Stop and snapshot state | Same DB's current rows and revisions, not the captured recipe. For a clean snapshot, capture binds the header revision read with the snapshot bundle, in addition to the messages receipt. | A header-only invalidation can leave the messages receipt unchanged. Restart format 6 requires the header revision witness when a clean member has a snapshot. Read-only validation and the adoption CAS both revalidate the whole cut; either refuses the entire transaction if any sealed member changed. A current capability, config or tool mismatch, by contrast, excludes only the affected weak component. |

### PR3b (1/3): Approval settlement and join evidence

The approval registry's shutdown fence orders with registration, decision, and
wait completion. A late caller receives typed shutdown without a pending row,
token or notification. An already-pending waiter is settled once; the legacy
boolean `ApprovalResolved` notification is not sent for a shutdown. The
existing approval view can project a terminal row without a human decision.
In-flight automatic reviews keep their real outcomes. A human fallback still
goes through the fenced registry.

Approval waits declare the protected operation at registration. The runtime
issues post-dispatch evidence only after joining the original task and
appending its result through normal history ingress. An unbound or mismatched
result stays in history but does not authorize a checkpoint. An interrupted
retry keeps the first attempt's result; an inner shutdown is not a failure to
send for retry approval. Approval tokens and the fence itself are core-local.

This intermediate change does not call the fence from production shutdown.
The stop owner, dispatch fence, clean capture and cold validation follow in
PR3b (2/3). Signal/internal stop activation, cold adoption, real restart
scenarios and product timing measurements follow in PR3b (3/3).

### PR3b (2/3): Stop ownership and cold validation

An internal operation owns shutdown independent of the requesting task.
It closes new admission before waiting for already accepted manual writes.
Status and progress remain readable while those writes finish.
It waits for real safe points (up to 45 seconds),
then fences dispatch and approval registration. An actual signal receipt
can end the natural wait early; an internal replay cannot. Unjoined waves or
unconfirmed process teardown are not interruption evidence. An unprovable
tool wait retires without recording a result or creating an ACK. Archive
authority retains only the Waiting root; terminal children remain in the
same component as non-executing evidence. Runtime retirement does not
synthesize an operator Stop or terminal intent. The same writer
supplies the Barrier and the final FULL seal. The 75-second seal budget does
not bound process reaping or require abandoning a commit that already won.

| Condition | Outcome |
|---|---|
| No durable capture, unassigned edges, unknown shared tail, unhealthy writer or expired budget | Retire/reap without a seal; never reopen or retry under another ID. |
| A captured cohort lacks current authority, lacks an acknowledged safe point, or owns a shell still running at the natural cut | Exclude the cohort from the seal. Reaping does not turn an excluded shell into a completed call. |
| Missing, damaged, already-consumed or planned-only capture on cold boot | Not a clean adoption candidate. Two genuine seals are ambiguous, not a newest-wins election. |
| Sealed persistent state differs at cold validation | The whole transaction needs attention. |
| Current execution authority or current tools differ without a proven build boundary | Only the affected component needs attention; no provider request for it. |

This intermediate change validates seals through a read-only API. Product
startup continues to quarantine all cold captures, and the existing product
signal path is unchanged (historical: superseded by PR3b ③b). Live instance proof, CAS consumption, publication,
notifications and the product exit path are connected in PR3b (3/3).
Cold validation needs the configured runtime's catalog, not the health-only
executor. The tests hold model admission until the thread binding is in place,
exercise the production registry with a fixed provider model, and refuse a
component whose actual request omitted plan tools. PR3b (3/3) must measure
whether a catalog mismatch affects ordinary chats and verify that they resume
without loosening the comparison.

### PR3b ③a: Transaction-scoped cold authority (not product startup)

`ColdBootProof` retains the actual cold instance lifetime lock and records the
running ELF identity, never a stored build string or a serialized boot-mode
flag. It is issued once per instance, and an inherited planned instance cannot
issue it. `ColdRestartBoot` combines
that proof with the current writer's startup leases and binds it to one runtime.
Seal consumption rechecks current durable state, performs the existing writer
CAS, and reads back the same ID/revision/digest and actual adoption epoch/build.
An uncertain ACK retains those same capabilities, pinned to the attempted
seal. A fresh boot cannot recover the ACK merely by matching epoch/build.

The resulting authority covers only pending manifests in that transaction.
Claim preparation/reconstruction, FULL activation, restored follow-ups, tools
evidence and archived-Waiting retention use this scoped gate. Activation and
claim reconstruction repeat current capability/catalog checks. Before a claim,
FULL activation or passive retention, the writer also checks the live intents,
snapshot headers and inputs of every pending component in the same transaction.
This is a defensive recheck: storage v89 invalidates an adopted cold TX and
quarantines its remaining pending components in the **same write** as a
persistent change to its predecessor evidence. A later release cannot erase
the verdict. Already activated or passively retained components have consumed
that evidence; permission and tool mismatches still affect only one component.

| Writer entrance | Table and observed transition (migration `v89.sql`) | Exception or earlier fence |
|---|---|---|
| Save/Retire/Stop unregistered, Recovery Stop, snapshot-bundled intent, startup intent cleanup | `resume_intents`: insertion, deletion or revision advance (payload/incarnation writes automatically advance it) | Exact Prepared reservation; successful activation marks the component consumed before writing its successor intent. |
| Online retention confirmation; offline retention finalization | Shared `write_tombstones` → `run_tombstones`: insertion | Both admission checks hold uncompleted restart evidence before the shared write. The trigger still fences a tombstone at that write boundary. |
| Recovery claim release | `recovery_claims`: Prepared → Released with a changed or absent reserved intent | A healthy release is allowed; a preceding Stop has already invalidated the TX, and no later disposition clears that verdict. |
| Manifest replacement, legacy discard, retention graph erasure | `recovery_manifests`: superseded or deleted | FULL activation and passive retention mark their component consumed before superseding; non-cold transactions keep their prior triggers. |
| Snapshot save, restore-state CAS/invalidation, maintenance/reclaim | `run_contexts`: header inserted/deleted or header revision changed | Only unconsumed predecessor evidence is fenced. |
| Receipt settlement (transition, reconcile or mark unknown), retention reclaim | `host_input_receipts`: captured `Accepted` follow-up leaves Accepted or is deleted | New and unrelated receipt IDs do not change the cut. |

The writer permits executable recovery of an archived-at-capture Waiting root
only with a newer, currently unarchived thread in the same authority scope.
Passive archive publication follows durable CAS/readback, with no executable
claim or provider request. The existing graph-owned lane exclusion scan remains
in place.
Cold never sets `has_planned_restart_handoff()`; physical handoff, planned boot
progress and learning restoration keep their planned-only gates.

The proof/lease types and readback are memory-only additions. Storage schema
v89 adds the triggers without changing stored restart/snapshot payloads or the
protocol. Planned exec's peer must support the running storage schema.
Product blanket cold quarantine and
signal handling remain unchanged, and only tests obtain cold adoption authority
(historical: product cold adoption is connected in PR3b ③b).
Product startup ordering, notifications, ordinary-chat tools alignment, signal/
internal-stop/exit wiring, T-2/cache scenarios and timing measurements belong to
PR3b ③b.

Public planned restart waits for safe points and normally cancels and reopens
admission on timeout. `evorch core restart request --interrupt-on-timeout` opts
into up to 30 extra seconds from the original deadline at the safe-point stage.
Only calls proved not dispatched may be settled this way, once with their
original call ID. Dispatched tools are not stopped by this policy. Expiry before
capture reopens admission; expiry after capture failed closed (the capture was
part of the removed finalization, todo 43 B-expiry).

### PR3b ③b: Linux product stop and cold startup

The first operator signal or stop request hands off to the same clean-stop
owner. A later actual signal ends natural wait. A confirmed request with a new
ID and an observation from the same existing connection can also end it;
replays and requests from new connections cannot. The connection drain and final
reap complete even if no seal can be confirmed. The legacy shutdown path must
not synthesize Stops after the clean owner has taken the exit resources.

Cold startup retains the real instance proof and writer startup leases
through the adoption decision. It checks the live thread/authority map
before looking at the effective tools for a saved request. The map selects
the comparison context; it does not license execution. Claim and FULL
activation use the actual binding. Only the adopted transaction is allowed
to recover; ambiguous, damaged and otherwise unconfirmed captures do not run
automatically. The existing restart diagnostic reports quarantined graphs
and runs without committed evidence. Planned exec is still a separate path,
and cold boot never sets its handoff flag.

The tool wave recorded before shutdown is not rewritten when it resumes.
For a same-build cold restart of an ordinary chat, plan tools are compared
in the same context as the predecessor's actual provider request; cache
affinity, sent prefix and tool results survive the first and next follow-up.

---

# D-3a2 B1/B2a: distribution and additive ownership API

**D-7 未完了。** B1 delivers `evorch-process-guard` and immutable Linux
bundles; B2 adds typed owners and migrates non-PTY callers. B3-03 migrates shell
PTY, B3-04 migrates agent Chromium, and B3-05 removes Linux raw process/ledger
ownership APIs. The non-Linux backend stays private; no public synthetic receipt
API replaces it. See [owned API and remaining-spawn audit](../../../sandbox/src/owned/README.md).

- The approved product-core caller inventory remains **14**; LSP/quota test
  callers and the 13 synthetic API paths are not counted as product evidence.
- The real typed GuardLost fixture in `tests/clean_stop_drain/guard_lost.rs`
  verifies that an unconfirmed reap leaves a clean stop unsealed. Its isolated
  controller holds living pidfds and reaps the family;
  it does not mix real process I/O with a virtual clock.
- FD hygiene for the product-exec test reaper now lives in
  `shared-test-support/product_exec/process.rs`; the existing inherited-FD
  leak regression remains. It is not a public product ownership seam.
- GUI embedded-terminal PTY and short git/`fc-match` commands are **unmigrated
  separate follow-ups** (parent C). Launcher core startup and the private
  preflight supervisor are **intentional exclusions**, not unclassified gaps.

B3-06–08 still own real-caller SIGKILL, release test-binary expiry, real Chromium/
CEF and combined evidence; B3-09 owns performance/final audit. Product ELF expiry
belongs to the 5a-V T3 gate (not the B3-07 test binary). Private preflight and bwrap
`--die-with-parent` remain unchanged. A's watchdog and exit 74 tail do not call
a ledger or guard and are not extended.

## Standalone contract

The direct guard is outside the target's session/group. Only the guard signals
the numeric PGID while the leader is reserved. RootExited preserves a WNOWAIT
anchor/raw status; it neither kills nor reaps. WaitRequested is sticky:
**cancelling a wait does not undo its reservation to kill the group when the
root exits**. TryReap does not wait for a live root. ForceKill/half-close/core
pidfd death kill, observe WNOWAIT, kill the reserved group, retire its lease and
reap only the root. FinalStatus never waits for descendant drain. The helper is
not a subreaper. Its OS exit 0 is not a target status: missing FinalStatus is
GuardLost, with no bare-PGID fallback. B2 must preserve these distinctions and
audit cancelled waits.

Authentication uses peer PID/UID, not secret addresses/nonces. Ready has one
absolute 5s handshake deadline; only Commit permits a target fork. Exec gets no
new startup/grace timer: its errno pipe is polled with control and core death.
Helper env is cleared; target argv/env/cwd bytes apply only to target exec.
Manifest 0444/helper 0555 forbid **all** write bits, including owner-write:
ordinary 0755 is deliberately rejected. Linux <5.11 or denied
close_range(CLOSE_RANGE_CLOEXEC) fails closed, without fallback. The oldest
5.11 kernel is not available in CI. Non-Linux keeps existing backends, without
a new Linux D-7 claim.

Intentional guard attacks (including same-UID SIGSTOP/SIGKILL), guard bugs/crash,
group escape, D-state/scheduling delays and unreaping PID 1 are outside the
guarantee. Guard loss is an error, not confirmed cleanup. Only outer fixture
controllers become subreapers and reclaim all fixture processes.

## B1 の closed stdio 境界（B2 follow-up）

helper の Rust startup は、閉じている fd 0/1/2 を `/dev/null` で埋める。
意図して閉じた stdio を target にそのまま渡すこと（EBADF の保持）は B1 の保証外で、
EOF や書き込み成功へ変わり得る。B2 の stdio API 移行時に経路ごとに扱いを決める。
B1 は既存 caller を変えない。内部 image/control/monitor fd は atomic な
`F_DUPFD_CLOEXEC >= 3` で退避し、core の閉じた stdio を clobber しない。
`closed_stdio_is_sanitized_to_dev_null_by_helper_startup` が現在の期待値を固定する。

## Sticky wait / force and nonblocking status

After cancelling an external waiter or half-closing control, `try_wait` never
writes another request. It drains an immediately available FinalStatus, or
returns None while it is pending. FinalStatus is drained before diagnosing
helper death or a raced write error; EOF without FinalStatus remains GuardLost.
The owner retains decoder/status state, and repeated waits return the same
root status after reaping the helper. Event-gated cancellation, force and
unread-Final/helper-exit tests fail when unconditional TryReap writes return.

## Delivery and development

Installed policy uses only the bundle beside the canonical running ELF and
hashes `/proc/self/exe`, not a reopened application pathname. Environment
overrides are ignored. Libraries use explicit GuardRuntime, then an installed
runtime, otherwise inherited EVORCH_PROCESS_GUARD_BUNDLE once. There is no
PATH/cwd/project/target-env lookup or direct-spawn fallback. Hash/fstat and
component-wise openat(O_NOFOLLOW|O_CLOEXEC) pin one helper inode across atomic
pathname replacement. Updates must be atomic version switches, never in-place
truncation.

Library-only development:

```sh
export "$(scripts/guard-artifact.sh prepare --profile release --out /absolute/outside-target/guard)"
CARGO_BUILD_GC_ENABLED=false cargo test --locked -p tools -j 1
```

Tests executing application binaries use `scripts/guard-cargo.sh run --locked
-p PACKAGE [nextest arguments]`: build/list metadata, bind actual reported
non-test executable paths, then run the **same metadata without rebuilding**.
`bind-callers --bundle MANIFEST --build-metadata FILE` also takes Cargo
compiler-artifact JSON-lines. It never guesses target/debug, overwrites a
Cargo-owned helper or rebuilds a missing app. Binding turns the bundle into a
`development` one, so its recipe is rewritten to the process-guard-only recipe
of the helper's profile (also when the source is a sealed distribution bundle,
whose recipe names the application packages). Doctests remain separate
`cargo test --doc` runs with the inherited bundle. Raw cargo test/run rebuilds
invalidate application bindings; rebind before execution. B2 makes Installed
binding mandatory for real entrypoints; B1 provides/checks distribution only.

## DB-23: fresh-worktree observation

With fork Cargo `0.102.0-9-turtton.4` (GC disabled), a fresh worktree at the
same commit rebuilt the helper build-script, library and binary (three units,
1.02s in the focused dev build). The compat ID stayed exactly equal. Recreating
the same worktree path also reported `build.rs` mtime as the dirty reason.
Inputs remain only the seven package-local files and TARGET: no workspace
lockfile or other crate is read. Build-script fingerprint/target-root handling
or rerun-if-changed mtime handling are hypotheses, **not verified causes**.
Cargo-side investigation/workarounds and downstream rebuild-cost measurement
are follow-ups, not a B1 change or a claim of cross-worktree artifact reuse.

## DB-26 addendum: approved PTY-only locator

The initial actual portable-pty 0.9.0 probe pinned CLOEXEC fd 100 and atomically
replaced its pathname with another inode. `/proc/self/fd/100` exec failed
(exit 1): portable-pty closes fd >2 **before** exec.
`/proc/<core-pid>/fd/100` executed the old pinned ELF, emitted PINNED_IMAGE_OK,
exited 23, and was waited; residual PIDs were 0. Probe source/log are retained as
`d3a2-b1-db26/{src/main.rs,probe.log}` in the B1 evidence. The image/PTY
regression repeats replacement with the real helper and rejects wrong identity.

Parent decisions question-eb7873a745f315c7bc11f0296bbb5f50 and
question-eecb6ad6b31784b88021f0637b2450c2 approve this locator **only for PTY**.
Core retains the CLOEXEC image fd through exec; both processes must share the
PID namespace and /proc visibility. Missing proc/ptrace-read access fails
closed, without pathname reopen or fallback. Guard entry first checks expected
`/proc/self/exe` dev/inode; authenticated Hello separately checks ABI/compat
before target fork. Direct launches keep inherited `/proc/self/fd/N`. Actual
PTY adaptation is B3; portable-pty is not patched.

This detects a **guard-compatible** ELF mix-up, not arbitrary non-guard ELF
execution if core dies and its PID is reused with a different fd N. Cross-UID
proc access normally fails ptrace read permission; deliberate same-UID PID
manipulation/guard attack is already out of scope. Accidental reuse needs core
death plus PID reuse in this short window; low probability is **not a proof of
exclusion**. If arbitrary-image prevention is required, revisit a different
PTY launch primitive in B3 or a follow-up. This is an explicitly accepted
residual boundary, not a safety claim for arbitrary ELF execution.

## B3 performance conditions scaffold (not B1 measurements)

> B3-09 did not implement this scaffold as written. A dry run showed the CPU-limited scope, stress-ng
> and 2/5 ms deltas could not run, and the user reduced the check to an order-of-magnitude one on
> a fixed host with no artificial load (`perf-gate/spec.json`, `perf-gate/README.md`): `p50(B*) <= 1.5 * p50(A)`,
> ForceKill p99 < 1 s and guard PSS. The JSON below stays a B1-era template and its limits and
> delta gates are **not** claims.

Freeze filled conditions and SHA-256 **before** collecting samples; retain raw
data including slow samples. This template makes no B1 performance verdict:

```json
{
  "baseline": {"source": null, "tree": null, "core_sha256": null},
  "candidate": {"source": null, "tree": null, "core_sha256": null, "helper_sha256": null},
  "host": {"kernel": null, "cpu": null, "governor": null, "memory": null, "load": null},
  "build": {"rustc": null, "cargo": null, "rustflags": null, "profile": "release", "features": []},
  "limits": {"cpus": 2, "memory": "2G", "tasks": 512, "timeout_seconds": 600, "stress_cpus": 1},
  "samples": {"rounds": 3, "warmup_per_arm": 20, "paired_per_workload": 200, "order": "ABBA", "seed": null},
  "workloads": ["grep -F -- D-7 fixture.txt", "git diff --quiet -- tracked.txt", ":"],
  "gates": {"delta_p50_ms_max": 2, "delta_p95_ms_max": 5, "force_kill_p99_ms_exclusive_max": 1000, "guard_pss_median_mib_max": 4, "guard_pss_p95_mib_max": 8},
  "raw_data": null
}
```

Approved v3 load (20 threads × 50 messages × 8KiB, repository 1000 files ×
16KiB, two active mock-backed agents), actual loaded release cores, per-round
nearest-rank quantiles, ≥200 kill samples, and 100 guards held 180s remain B3
requirements. Build before the limited measurement scope, require stress-ng
instead of an unbounded fallback, and never make speed a CI correctness
assertion. Bind/hash startup cost and CI dependency-wait increments are reported
separately, not implied by this scaffold.

# M2 production composition evidence (4b-D-2c-3)

Historical: the finalization this evidence describes was removed on 2027-01-01
(todo 43 B-expiry). The contracts it shared with the clean stop (queue capacity
and backpressure, the final snapshot after the flush ACK, the bridge-worker and
subscriber joins before the seal decision, independent SQL readback, an unknown
ACK, a join failure, a failed final write, oversize and secret rejections, the
final service event with its usage and metrics, and reap, ledger-worker and
service failures) are checked on the real clean stop by
`restart::tests::clean_stop_drain` (T1–T7, T4b). The D-3a2-A watchdog
subsection below is current.

Restart is still an internal coordinator, not a public capability. M2 stage 12
(raw exec) and internal product successor dispatch are now connected (D-3b); public restart commands and CLI continuity remain deferred to 5a/5b.

## Ownership and completion

The cold-core fixture calls `BootstrappedHost::open_for_core_with_test_seams`
with the production `CoreGraphRecovery` hook. Only the model and sandbox factory
are substituted: recorder, queue budgets, SQLite writer, journal/capture,
background services, owner worker, Unix control connections, HTTP/SSE and
backend delivery use their real implementations.

M2 stage 5 is **not a SQLite writer join**:

1. `flush()` obtains a FIFO ACK for the accepted queue and a finite bus snapshot.
2. `try_shutdown()` stops the subscriber, drains its final snapshot, closes the
   recorder queue, waits for the bridge persistence worker's final usage flush,
   and joins the subscriber OS thread.
3. A separate SQLite writer barrier completes.
4. The bridge still owns `Storage`. The SQLite writer stays alive for owner-hold
   recording, Arm, readback and FailedClosed invalidation.
5. Only stages 9–11 prepare FDs, transfer the signal reader, then stop/join the
   owner. Fail-closed diagnostic restoration is not business resumption.

The final usage flush is measured separately from pushing the last queue items.
The core bootstrap's ordinary usage tick is 5 seconds; neither that interval nor
a flush ACK is a drain/join receipt. The existing whole-cohort 10s, reap 1s and
worker-join 1s limits are unchanged.

## Storage drain budget (4b-D-3a)

Stage 5 has one **10s budget**, shared by the FIFO flush ACK, subscriber stop /
final snapshot / final usage flush / bridge-worker and subscriber joins, and the
separate SQLite writer barrier. It is not renewed between those operations. It
is separate from Preparing's cohort budget and from the fixed 120s successor
boot deadline, which has not started at stage 5.

D-2c-3 measured a maximum healthy local flush ACK of 3805.400ms (about 3.8s)
across 80 cells; the other drain intervals were much smaller. A 1s or 5s budget
would respectively exclude this observed workload or leave little headroom.
10s provides about 2.6x that maximum without extending any existing budget.
This is a conservative fail-closed policy choice, **not** a fleet-tail or slow
disk guarantee. Larger databases / slower disks may exceed it and must not exec.

On expiry, only the borrowed wait is cancelled. The shared `PlannedExit` keeps
the exact join handle, whose task still owns the bridge and storage. Neither
abort, detach, owner stop/release nor business resumption is allowed. The
coordinator invalidates the same captured transaction and publishes FailedClosed;
its independent cleanup and operator shutdown await the retained task to actual
completion, without minting a new M2 budget. A late success cannot complete stage
5 or retry M2. An unknown/failed flush ACK still leads to subscriber/bridge-worker
reclamation within that same task; its failure remains sticky. This deadline
bounds restart progress, **not** total process exit or uninterruptible storage
I/O. The SQLite writer stays alive for diagnostic/invalidation readback.

The production composition deadline matrix uses channels to hold real flush,
final-usage-flush and writer-barrier workers plus explicit virtual-clock advances.
Its eight cells cover expiry at each point, late unknown ACK cleanup, a shared
4s + 4s + 2s budget, completion released at 9.999s, and operator shutdown while
the task is held both before and after expiry. Expiry advances across Tokio's next millisecond timer tick;
no wall-clock wait or yield loop drives the test. It independently reads three
same-owner parked checkpoints in the populated-core cells. An explicit tracing
checkpoint after runtime drain proves that shutdown is waiting for planned
cleanup while the owner row, generation and scratch marker are still retained.
The pre-expiry cell has no live run (one completed turn creates real identified
scratch) and reaches the releasable idle-owner path: channel release permits
cleanup to finish before ownership/scratch release. The
post-expiry populated-core cell keeps the existing failed durable-dispatch fence,
so ownership/scratch remain retained even after cleanup. Neither path changes the
captured manifest or reopens M2/business.
Existing composition workload and failure tests remain: they protect different
contracts (actual durability, load/backpressure, panics and invalidation retry).

### Explicit shutdown ordering and remaining exit bound

`take_planned_exit` moves the bridge out of `BootstrappedHost`, so the ordinary
`self.bridge.flush()` branch is skipped. Shutdown must therefore await planned
cleanup **before** `owner.release_ready()` (which can also delete scratch), not
only after releasing ownership. The narrowly scoped central bootstrap change
reorders that operation and calls a private planned-exit helper; its tracing
events observe progress only and grant no production authority.

### D-3a2-A: Linux core watchdog (not the complete D-3a2 guarantee)

Stage deadlines do not bound shutdown or runtime destruction. The independent
OS watchdog adds one absolute deadline per process, held in one atomic word:

| Condition | Deadline | Diagnostic |
|---|---|---|
| Shutdown: the first observed real SIGINT/SIGTERM, or the product starting to tear down, whichever is first | **85 s** from that moment; a repeated signal, accept, join or runtime drop never renews or extends it | `shutdown exceeded 85s; writer acknowledgements and cleanup cannot be confirmed` |

The 85 s is the existing 75 s seal budget (which contains the 45 s natural
wait) plus 10 s for the exit work after it. That 10 s is an allowance, not a
measurement; a manager with a shorter stop limit still ends the process first.
The 45/75 s budgets themselves are unchanged. The clock starts at the first
observed signal, so a signal that arrives during a long cold boot or while a
stop waits for an owned cancellation (below) has already used part of the 85 s
when the stop is accepted: the budget left after acceptance is shorter, not
renewed.

Teardown starts (and so the 85 s runs without any signal) at: an accepted
clean stop (the exit owner is settled, outside the coordinator mutex; a refused
stop starts nothing); the exit of the lifecycle loop for any reason (signal,
idle, accept error, stop) before approvals or joins; a cold start failure that
goes to web/host shutdown without a loop; and, as the last line of defence for
every return, error or unwind, immediately before Tokio runtime destruction.
A stop that is itself still waiting for an owned cancellation to settle
(`clean_stop_waits_for_owner`) has not yet been accepted; with no signal that
wait has no bound, with one the 85 s applies. Reader failure stops the core as a
teardown without forging a signal. The watchdog never consumes the signal, so
it does not change the clean stop's signal receipt count.

Why a deadline for the whole process and not a timeout per acknowledgement: the
writer ACK waits (`SaveResumeIntent`, Barrier and seal ACKs in `storage`) block
a thread and, once the command is sent, an ACK that does not arrive does not
mean the commit did not happen. Turning it into `WriterClosed` or `Unsealed`
and continuing would report an unknown outcome as a known one, and a
`spawn_blocking` join still keeps Tokio's runtime destruction waiting. So the
ACK contract is unchanged and the process ends at the deadline; the next cold
boot validates the durable evidence.

Non-Linux retains its previous behavior and has **no watchdog guarantee**.

Both product entries use the same outer runtime lifetime. The watchdog is
prepared after single-threaded entry/adoption, before Tokio, and is completed
only after runtime destruction. It observes a CLOEXEC duplicate of the existing
signal inbox without consuming it; once the product's signal source is live
(cold: entry; planned successor: after Ready, with the inbox handover; never
before, so the boot guard keeps its own exit codes) the watcher itself sees a
pending signal even while the lifecycle task is stuck. Until a signal is seen it
waits on the control fd, the inbox and the remaining time; after that it parks
with the remaining time as its timeout (an unconsumed signalfd stays readable,
so it is not polled again) and a `notify` from a reader hook or the clock wakes
it. Both ordinary and stopped-reader consuming paths observe pending signals
before reading; a stopped executor/reader or host lock cannot stop the OS
watcher.

Expiry atomically wins against normal completion and calls **_exit(74)** without
Drop. It performs no DB/owner/generation/scratch/TX mutation, logger, formatting,
allocation, lock, join or child-ledger kill. Leases are left to expire; the next
cold boot keeps the existing recovery/quarantine rules. **74 does not certify
cleanup completion, owner release, or restart success.** A fixed diagnostic is
best effort: one nonblocking write to an independently opened pipe, or one
nonblocking SIGPIPE-safe socket send. No expiry write is attempted for regular
files, terminals or closed stderr; the original stderr flags are never changed.

**A does not satisfy D-7 and does not complete D-3a2.** Direct renderer/MCP/LSP/
shell children cannot all be assumed to have a generic lifeline. In particular,
bubblewrap's --die-with-parent is not a blanket guarantee for direct spawns or
PTY paths. Owned-child/group termination is a separately reviewed B follow-up;
the complete D-3a2 guarantee requires both A and B. The expiry tail deliberately
does not call lock-taking ProcessGroup/ledger cleanup.

## Linux: resolving a configured restart target

`current` is the ELF recorded at startup, not a resolver. A locally configured
target uses either a fixed absolute `path` or all three command fields:

```toml
[core.restart.targets.next]
argv = ["/run/current-system/sw/bin/nix", "build", "--no-link", "--print-out-paths", "path:/absolute/trusted/source#evorch-core"]
result_suffix = "bin/evorch-core"
resolve_timeout_secs = 300
```

Use a dedicated source tree that contains no credentials or untracked private
files: `path:` can copy it into the Nix store. Settings-save requests cannot
modify the catalog. The client supplies only the opaque target ID and the
existing confirmation. The absolute executable receives literal arguments,
with cwd `/`, stdin `/dev/null`, `LANG=C`, and only `HOME`, `TMPDIR` and
`NIX_SSL_CERT_FILE` copied if present in the **core's** environment. There is
no shell interpretation, PATH lookup, or forwarding of `NIX_CONFIG`, `NIX_REMOTE`,
loader variables, agent sockets or credentials.

The command runs once after durable accept/start and before preparation closes
business admission. Discovery and inspection do not run it. A matching request
already resolving the same catalog revision joins; retries of the same
operation read the audit row. The reservation retains the core when idle.
Run Stop and core shutdown (including `evorch core stop`) cancel the resolver.
The owner waits for its process group to be reaped. That does not roll back external work (for example,
work already delegated to a Nix daemon). The existing public Cancel is only
available after preparation starts. Restart status shows the registered target ID
while resolving, without exposing its command or inventing a restart ID.

The resolver budget is `1..=3600` seconds, including guard startup, and does
not run the safe-point clock. Cancel or expiry before guard Commit prevents
the target from starting; after Commit it interrupts the guard and waits for
reap. `argv` has at most 64 elements and 16 KiB of UTF-8 text in total.
Exit 0 and a single absolute UTF-8 directory on stdout (at most 4096
bytes plus an optional final LF) are required. Stderr over 256 KiB fails the
resolver; none of its bytes are retained. The appended relative suffix must
stay below the output directory, as must the ELF reported by the target.
Admission checks run again after resolution and the target is revalidated
before capture and exec. An invalid, changed or unavailable target is not
resolved again and cannot fall back to `current`.

Resolver output is trusted at the core's same-UID boundary, just like a fixed
target. The capture re-probe launches the entrypoint in the core's environment,
not the resolver's reduced environment. If the entrypoint or previously
described ELF has changed before revalidation, the probe is not launched;
these checks cannot prevent replacement racing with launch. Do not use
locations writable by sandboxed agents for restart targets or resolver output;
prefer immutable paths such as `/nix/store`.

Smoke (NixOS x86_64, Nix 2.35.6, local daemon selected by system configuration):
`git archive 6210b2f4` into a fresh tracked-files-only source, then
`cd /; env -i LANG=C HOME="$HOME" TMPDIR="$TMPDIR" /run/current-system/sw/bin/nix build --no-link --print-out-paths "path:$source#evorch-core"`.
The derivation was built, emitted one `/nix/store/...-evorch-core-0.1.0` line,
and its `bin/evorch-core --describe-handoff` reported a Linux ELF below that
same output. The optional CA override was absent; system CA configuration and
the default daemon/store were sufficient. This does not test custom stores or
remotes requiring credentials.

## Tests and observation

When a restart preparation is cancelled, look up its operation ID in
`<state dir>/evorch/logs/core-<pid>.log`. The `evorch_core::restart_diagnostic`
record is emitted once after reopen or failed-closed is decided. It lists the
attempt, stage, reason, bounded run/thread causes and their remedies when known.
The admin operation outcome still uses the existing Cancelled/Failed values.

The rest of this section and D-3b below are historical (removed by todo 43
B-expiry).

`tests/finalization/later/last/composition.rs` reuses the real stages 9–11
subprocess/lifecycle fixture. Its tracing observer holds independently owned
blocking workers with channels, never with sleeps. Web completion milestones use
an injected per-instance observer behind `workbench-web/test-support`, enabled
by `evorch-core/bootstrap-test-support` (the existing runtime CI feature).
The default production observer is a no-op; no dependencies or boundary
allowlists change. The fixture observes the empty queue
through a completed sentinel write, then exercises 0/100/16383/16385 workload
events against the production 16384-event budget and 4096-slot event bus.
The bus is paced independently so backpressure is recorder backpressure, not
accidental bus lag. Each cell also has 0 or 10000 seeded SQLite events.

At the real flush ACK, the test holds the caller and proves that stage 5 has not
completed and the writer can still accept a barrier. An additional internal
audit event then proves the final snapshot is distinct from that ACK. Independent
SQL readback checks every workload event exactly once. All three runs belonging
to one owner/generation retain their captured snapshot receipts and parked-run
inventory. Drain-only cells deliberately remove their fixture entry after owner stop and
exercise real execve failure/FD rollback. Product-success cells are separate.

Failure cells drop the real ACK sender by panicking its worker, panic the real
subscriber OS thread after its persistence worker has joined, fail a real
background join, or reject invalidation using a SQLite trigger. Cleanup remains
owned, errors stay sticky, uncertain invalidation is retried, owner holds remain
until invalidation is confirmed, and no business gate is reopened.

Existing capture/Arm/owner/held-Web race matrices use the same production
cold-core startup. They inject Stop and shutdown on both sides of capture,
after Arm, and around owner stop. The existing injected-clock deadline tests
remain the timing-boundary evidence; real `Instant` values in the composition
observer are only performance reports, never pass/fail thresholds.

See `../../measurements/4b-d-2c-3/README.md` for the reproducible measurement
command, environment, raw results, failure results and D-3 handoff.

The existing final-business/usage durability test also uses production cold-core
bootstrap: independent DB reads verify the final event, per-request usage and
aggregated usage bucket, in addition to the repeated queue-order measurements.

## D-3b: internal product exec/bootstrap connection

After stage 11, the successful tail holds synchronous lifecycle/runtime
execution-prohibition latches, checks the stopped signalfd without consuming it,
and calls the prepared raw syscall boundary. It does not await, access SQLite,
allocate/format strings, notify or log. Only a failed return releases the
latches, restores FD flags/diagnostic ownership and invalidates the same TX;
old business never resumes. A successful exec replaces the process image while
retaining the lifetime-lock OFD and one-use ticket. Product entry classifies
planned mode and inspects inherited descriptors before creating an inbox,
runtime or database; failed validation never falls back to Cold.

The hidden read-only `--describe-handoff` preflight is not a protocol capability
or a user restart operation. It opens no DB/owner/lease/lock and starts no
resident service. Its storage range comes from the migration registry and
all canonical current-format gates; protocol comes from ProtocolVersion::CURRENT. Its
standard-tools-v1 identity covers only the eight compiled standard tools:
read, edit, write, apply_patch, grep, shell, git_diff and run_js, in the same
name-sorted metadata order as actual standard registration. A parity test
compares names, descriptions, schemas and order without changing registration.
Optional network/web/browser tools, host and runtime meta tools, configuration,
MCP and skills are **not** included in this preflight catalog identity. It is
neither an effective per-run catalog nor permission to change the prompt.

Per-incarnation ToolSnapshot is the boundary authority, separate from the
standard-eight preflight identity. M2 snapshots the actual sent ProviderInput
before Commit against the full build-owned base-executor registry plus runtime
META_OPS and host builtins. The role-independent name set comes from
AgentRuntime::restart_builtin_tool_names(); callers constructing RestartMetadata
must use that accessor. Metadata never filters the actual build registry, and
storage requires exact name-set equality. Visible entries overlay the exact
effective specs (including run_js hints and provider edit narrowing); hidden
entries keep their raw registry specs, with registry order preserved. Planned
recovery compares the current full builtin
preview with this evidence after Ready but before FULL activation ACK. The
pure composition helper is shared with the live loop. Saved FrozenMcpSnapshot
metadata is restored through the same inert registration API and name-permission
helper as the real loop, using a disposable bus/executor: no discovery, credentials,
server process or connection. An absent snapshot never invents external tools.
External tool definitions remain unchanged and do not acquire a build-change grant. Non-tool context,
execution authority, history, ToolResults and affinity must remain identical.
Only a verified different build with changed builtin schema/description/order
may consume one tools-only boundary; same build and unchanged catalogs grant
none. Missing or unexplainable builtin evidence fails closed, never grants an
unverified boundary or rewrites sent history.

Normal model construction and recovery share ModelCatalogResolver: the startup
project uses the XDG models.dev cache, other registered projects use
config_dir/catalog (including after reload). Preload deduplicates only the
current projects' effective directories, and publication/refresh stays with each
canonical project's catalog. A missing default-project cache cannot borrow
another project's metadata to admit a graph. UsagePricing remains unchanged.

Public restart/quarantine operations and capability publication, client
reconnection and CLI continuity remain 5a/5b work. D-3a2-A adds only the core
watchdog described above; owned-child coverage remains the separate B follow-up.

### Product and full-core contract matrix

| Contract | Executable coverage |
| --- | --- |
| Startup default project recovers with an XDG-only catalog, preserving provider wire/cache prefix | `startup_recovery::startup_default_project_recovers_from_xdg_cache_only` |
| Non-startup project retains config_dir/catalog and its canonical pins; no cross-project catalog grant | Host `bootstrap::recovery::catalog::tests::nonstartup_project_keeps_its_config_catalog_and_canonical_pins_without_admission` |
| Different-build raw exec with unchanged catalogs preserves input-derived cache prefix | `planned_exec_cache::raw_exec_different_build_unchanged_catalog_preserves_cache_prefix` |
| Changed builtin catalog grants exactly one tools-only boundary, then reuses the new prefix | `planned_exec_cache::raw_exec_different_build_changed_catalog_has_one_tools_only_boundary` |
| The successor's endpoint record, hello and launcher-expected epoch are the transaction's `successor_epoch` (strictly above the predecessor's); the projection starts at it, so the predecessor's subscription cursor gets `ResyncRequired(EpochChanged)` | `planned_exec::prepared_raw_exec_reaches_product_bootstrap_with_multiple_checkpoints` (`assert_successor_epochs`), host `projection::tests::a_fixed_epoch_is_the_hello_epoch_and_the_cursor_epoch_and_rejects_the_previous_one` |
| The endpoint record follows every hello epoch change, and stops being rewritten at the control drain, so a predecessor never overwrites its successor's record | `endpoint_republish::a_launcher_attaches_after_the_projection_invalidates`, `lifecycle::finalization::tests::control_drain_stops_endpoint_republishing_before_the_handoff` |
| Changed builtin catalog preserves disconnected MCP specs and prefix across raw exec | `planned_exec_cache::raw_exec_changed_builtin_catalog_preserves_disconnected_mcp_prefix` |
| Actual prepared raw exec, same PID/image, uninterrupted lifetime exclusion | `planned_exec::prepared_raw_exec_reaches_product_bootstrap_with_multiple_checkpoints` |
| Inherited FD validation before new inbox/DB; no invalid-entry Cold fallback | `planned_exec::product_rejects_unexpected_inherited_fd_without_cold_fallback` |
| One physical adoption, Ready, rejected second entry without row mutation | Positive product process scenario (independent DB and /proc readback) |
| Three same-owner parked checkpoints and capture digest survive exec | Positive product process scenario (member/snapshot/owner inventory readback) |
| Planned owner proof claims parked-only/non-resumed graph owners; ordinary shutdown releases them without activation or binding | Positive product process scenario (owner generation/readback, no Activated claim, command-wire missing-root rejection, shutdown Released state) |
| Mismatched owner proof never falls back to normal claim or clears a hold | `planned_exec::product_owner_proof_mismatch_leaves_the_hold_and_checkpoint_intact`: mutation only between raw exec and product entry, physical adoption then fail-closed boot diagnostic, original owner/generation retained |
| Successful product preflight but mismatched durable successor identity | `planned_exec::product_preflight_metadata_mismatch_invalidates_the_same_transaction`; same TX/capture invalidation, closed producer gate, rejected cancellation |
| Final signal restore, control/web request and delivery drain | `final_signal_restore_and_web_drain_matrix`: all 10 cells / 6 real signal deliveries; drain-only Release cells force real execve ENOENT after owner stop |
| Stages 9–11 failure/Stop/shutdown and raw synchronous latch ordering | Three stage matrices plus `later::latch` tests |
| Current command bindings reflect successful resumed roots, including owner retry | `startup_recovery` ordinary CommandHost follow-ups; `startup_owner_blocked_retry_binds_the_captured_root_before_ordinary_send` |
| Activation/publication gap cannot create a new conversation | `workbench-host::conversation_suite::recovery_bindings`: protocol Busy/SameRequest, unchanged submission retry, no new run; error/unwind/cancel unfence; newer-root non-overwrite |
| Pre-ACK tools match provider-visible edit selection | `runtime::compose::tests::edit_tools::planned_preview_matches_provider_wire_for_edit_patch_switchable_readonly_and_child`: 10 HTTP cells, ordered names/descriptions/schemas; unresolved selection negative |
| Same-build tools drift never grants a schema boundary | `startup_same_build_tools_difference_is_needs_attention_without_provider_admission` |
| Missing predecessor tool evidence does not grant activation/binding | `startup_missing_predecessor_tool_evidence_never_activates_or_publishes_bindings` |
| Cold retains quarantine, never promotes Captured into runnable binding | `startup_cold_captured_graph_never_adopts_or_calls_the_provider` and cold/ACK-loss subprocess checks |

Recovery assembles current-directory bindings outside CommandHost's mutex.
Only roots admitted by CurrentRecoveryAuthority and selected for resume are
candidates. A per-thread RAII admission fence spans activation outside the host
lock and the short successful publication; a command arriving in that gap gets
Busy with SameRequest advice (the existing wire vocabulary), never a new run.
Error, unwind and task cancellation remove the fence without publishing a
binding. Initial startup does not serve Ready before this work; the same fence
also protects retries while an already-ready core serves commands. Neither the
host mutex nor its fence mutex is held through await, runtime activation or DB
work. This is routing synchronization, not a grant of execution authority.
Cold still quarantines Captured graphs; this change does not widen cold recovery
(historical: a complete clean seal is adopted since PR3b ③b; see "Current state").

Planned bootstrap claims every same-TX owner hold with the inherited physical
proof, including parked-only threads and graphs rejected by current authority.
Ownership exclusion is not execution authority: those checkpoints and quarantine/
NeedsAttention remain intact, with no implicit activation or command binding.
Mismatched proof leaves the hold untouched and records a diagnostic; ordinary
claim is never a fallback. Claimed owners enter the successor inventory and its
normal shutdown quiesce/release path. 5a must provide user-facing release/resume
operations for the successor-owned graphs which cannot resume automatically.

Logical graph-recovery fixtures now retain CaptureTools from the saved
ResumeIntent ProviderInput before Commit, using the production pure snapshot and
permission-fingerprint functions. They are not physical-exec evidence and never
substitute for the product process tests. The pre-artifact fixture explicitly
declares different old/new build IDs and its old compiled builtin names; the
default same-build identity remains unchanged and rejects unexplained tool drift.
This post-Ready seam records Ready before planned graph startup, just as product
boot does. An instance-scoped, once-only raw catalog override exists only under
cfg(any(test, feature="recovery-test-support")) to model a predecessor build;
normal M2 capture and visible overlay still run, and an effective compiled tool
missing from the override fails closed. No-feature product builds contain no
override field, API, or branch.

The pre-ACK preview uses the provider boundary's pure edit selection/narrowing,
not the wider authorized catalog. Routed Edit/ApplyPatch selections and a
Switchable fixed-model fallback therefore agree with the tools actually sent.
An unresolved narrowing model fails closed before FULL activation (NeedsAttention;
internal reason: `planned tool preview: current edit-tool selection unavailable`).
Production routed profiles select an interface and Switchable legacy models
explicitly select Edit; no selection is guessed from captured input.

### Remaining follow-ups

- **5a:** done (#1184, #1194): restart/capability/quarantine operations, clean
  stop for local clients and client reconnect. Keep these internal entry,
  lifetime, activation and fail-closed invariants.
- **5b:** still open: CLI invocation/token continuity and its distinct reconnect
  deadlines; ordinary conversation follow-up routing here is not CLI invocation
  resumption. Until then a CLI invocation and its approval authority do not
  survive a restart or stop.
- **D-3a2-B:** owned-child/group termination. A alone does not meet D-7 or
  complete D-3a2; completion requires both separately reviewed changes. B3-02–08 are merged
  (index in `crates/sandbox/src/owned/README.md`); the B3-09 order-of-magnitude performance check
  is recorded in its PR, and product-ELF expiry remains the 5a-V T3 requirement.
- **F4:** same-build product-to-product real exec remains separate. The raw
  cache fixtures use different predecessor/successor images.
- **MCP evidence:** no-I/O is structural with no server configured; the MCP
  seam is used only by the predecessor.
- **Affinity evidence:** ChatCompletions checks the DB and ProviderInput;
  Responses E2E separately checks wire affinity.
- **Performance:** preflight/description/rechecks hash the whole ELF roughly a
  dozen times. Private stripped process fixtures preserve executable/data
  section bytes and hash/describe/exec the same copy. Release ELF size, hash
  timing and fleet-tail costs remain **unmeasured**; no probe/boot deadline was
  extended. Safe hash reuse is a separate optimization, not assumed evidence.
