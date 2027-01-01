# ADR 0045: One core process, with GUI, Web, and CLI as clients of a common protocol

## Status

Proposed in the source text. Parts of the plan have since been implemented: the single-core consolidation, the removal of the earlier ownership mechanism (PR 20, #866, main `4f02becf`), and stage P of the Web client (`/next/`, PR #1745). The remaining parts are listed in the sections below.

## Context

[ADR 0005](0005-headless-kernel-and-gui-separation.md) and mission principle 6 require a headless agent kernel, with the GUI only subscribing to its event stream. In practice the GUI crate depended directly on about sixteen internal crates (runtime, storage, sandbox, and others), and each GUI process ran its own runtime.

This had concrete costs when several GUIs ran together:
- **Ownership and arbitration.** Thread ownership was negotiated among processes with a lock database, Unix socket messages, heartbeats, claim and handover, generation fences, and read-only thread lists (ADR 0024, since removed).
- **Display sync and conflicts.** Shared-database polling for display, and a three-way merge of the sidebar file.
- **Field failure.** Under heavy load, lock contention in the ownership database ended runs with an error. A lost terminal event left the GUI showing a run as still running.
- **The benefit of separate processes had faded.** Restarting one GUI to update it no longer helped, because frequent database schema changes required every process to stop.

Users also want to operate evorch from a phone over a private network when away: chat replies, answers to questions, and approval of tool calls.

Reference designs: OpenCode separates serving from attaching and binds locally. Codex's app server separates read, resume, subscribe, and unsubscribe, and unloads threads that have no subscribers.

The decision is to consolidate runtime, storage, and sandbox into one core process, and to make the GUI, the Web UI, and the CLI clients of one common protocol.

## Decision

### 1. One core process per user configuration directory

The core (`evorch-core`) runs as one process per configuration directory. Separate configuration directories can run separate cores side by side, which lets development builds and other environments run without interfering with each other.

- The core owns runtime, storage, sandbox, credentials, and secret-guard for all projects, threads, and runs in its configuration directory.
- Single-instance is guaranteed by two lock files, with different roles:
  - a launch lock, for the exclusive period from choosing the launcher to readiness; a cold spawn passes its file descriptor to the child;
  - a lifetime lock, held for the core's whole life; a planned restart passes it to the successor on exec.
  - A lifetime probe is done only while the launch lock is held.
  - The mere existence of a Unix socket does not prove that a core is alive. Liveness is confirmed by connecting and receiving a readiness response.
  - Only local file systems are supported.

  Amended 2026-12-31 (todo 43, PR #2335): the Linux product no longer offers or accepts a planned restart: its restart leaf answers status only, as on aarch64-darwin; a planned-handoff entry is refused before any I/O without a cold fallback; the Linux `--describe-handoff` reports handoff format 3, so an older core's preflight refuses this build before capture or exec; and a planned adoption grants no tool-schema cache boundary (the AGENTS.md rule was removed). Clean stop, Update and cold recovery, the seal (2), the snapshot (5), the restart format, the schema and the protocol are unchanged; the remaining planned code is removed by later units. The product therefore no longer passes the lifetime lock to a successor on exec.
- A start that loses the race and finds `AlreadyRunning` is a reconnection, not a failure. It does not consume the restart budget (section 9).

### 2. Lifecycle: start on demand, exit when idle

The core is not started at OS boot and is not a resident service such as a systemd unit. The first local client that needs it starts it, and it exits when it is no longer needed.

- The desktop GUI and the CLI both use connect-or-start. The Web UI connects to a running core only; it never starts a stopped core from the browser.
- The core stays alive while any work is running: a turn, a tool, or a lane waiting on something. It exits when there are no clients and no work for a period. While the Web service is enabled, the core stays alive, because the Web service is a reason to remain.
- An explicitly started core holds one thread-index owner from activation to stop, so that published reindex requests run to completion even with no client attached. This is not a hidden daemon in the sense of ADR 0041 R5, which forbids starting a separate indexing process implicitly. A pending request with pending targets prevents idle exit; background discovery alone does not. The owner must hold a lease before each step, and renews it at each heartbeat. Planned exit returns the lease and stops the owner first, so no index commit happens after the storage barrier. After an abnormal exit, the lease must expire before another owner takes over.

### 3. The desktop GUI and the renderer helper

The desktop GUI (egui drawing, GPU work, and the CEF browser) is a client process outside the core. Closing the GUI does not stop runs, and restarting or updating the GUI does not stop running agent work. GPU or CEF crashes do not destroy an agent's context.

The renderer helper (`evorch-renderer`) is a separate process started on demand. Its containment is the same as in [ADR 0034](0034-browser-engine-split.md). The helper is not a supervisor: it does not monitor the core or the GUI. Its owner depends on the use:
- **Desktop preview** (an HTML artifact the user opened) is rendered by a helper that the GUI owns, in the existing Browser pane. The GUI fetches the artifact body from the core, and checks it before passing it to the helper: the reference, `text/html`, a size limit of 8 MiB, continuous offsets, EOF, total length, and SHA-256. A mismatch, disconnect, or cancellation means the body is not passed to the helper. Input, resize, frames, capture, and notices flow only between the GUI and its helper, so each draw does not round-trip through the core.
- **Agent artifact inspection and agent pages** (`inspect_artifact`) are run by a helper the core owns, so they depend on neither the GUI's presence nor its lifetime.
- On Linux with CEF bundled, the GUI starts its helper only through the existing `process-guard`. If the GUI is killed, the guard notices the owner has gone and ends that helper's process group. No separate monitoring daemon and no PID-based cleanup is used.
- If CEF, the helper, or the bundle is unavailable, the desktop preview shows the reason and a capped HTML source. It does not send the artifact to an external application or to the core's renderer. The GUI itself keeps running (ADR 0034).
- **Live cards in the conversation** (2026-12-12): pressing a card's still image runs that page live inside the card, using the GUI-owned helper, one per window within the helper's four slots. Ownership, blocking, and checks are unchanged, and the core's paths and resource budget are not increased. The decision is recorded in ADR 0034's 2026-12-12 revision.

### 4. Common protocol

Every client (desktop GUI, Web, CLI) talks to the core through one serde-serialisable protocol that depends on neither a UI framework nor the runtime.

- Messages are commands, queries, snapshots, UI events, and structured errors.
- A connection starts with a handshake of protocol version and capabilities.
- Desktop and Web operations pass through the same host handler and validation.
- Raw events and runtime or storage types are not exposed. Clients receive stable data-transfer types.
- Transport: the desktop GUI and the CLI use a Unix domain socket. The Web UI uses HTTP for commands and queries, and Server-Sent Events (SSE) for UI events.
- **SSE integrity and body delivery.**
  - Duplicate messages are allowed. After a gap, the client resumes from `Last-Event-ID` using the core's bounded replay buffer, or re-synchronises from a snapshot. There must be no gap between a subscription and its snapshot.
  - Message bodies are delivered only once committed. Token streaming to clients is a later stage.

### 5. Web UI and remote operation: security

The Web UI is another presentation of the desktop GUI, and it has no reduced functions.

- Chat input, answers to questions, and approval of tool calls are enabled by default. The Web service can be switched on and off in configuration.
- The Web UI is for the owner of the machine only. Remote access goes through a private-network tunnel (for example Tailscale Serve), and the HTTP and SSE server binds to `127.0.0.1` only.
- There is no separate authentication yet; access is limited at the network layer. Against browser-borne attacks (CSRF and DNS rebinding), the `Origin` and `Host` headers are checked strictly. Token authentication is a later question.
- **Output protection.** Output to the owner's own clients (the desktop GUI over the Unix socket, and the Web over loopback or Tailscale) is not masked for display. Display masking is applied only by adapters that connect to third-party spaces such as Discord. No detection of "private spaces" and no new setting are added.
  - Leak-prevention contracts stay in force and are not weakened. These cover [ADR 0008](0008-threat-model-phased-adoption.md) (credential isolation), ADR 0018 (DB storage, since removed), [ADR 0041](0041-thread-context-reference.md) (thread references and searchable text), all stored data, logs and diagnostics, and leaks to agents and providers.
  - Whether secret-shaped strings in tool results are masked before storage or sending, without stopping the run, is decided separately.

### 6. Provenance and multi-client coordination

- **Provenance.** Answers to questions and tool approvals record the kind of actor (Human or Agent) and the interface (Desktop, Web, or CLI; the CLI uses the existing `Surface::Cli`). Device identifiers and IP addresses are not recorded.
- **Disconnection.** The GUI keeps its runs when it disconnects (section 3). A CLI invocation stops only the run incarnation it started, and that run's subtree, on interruption or disconnection (section 10).
- **Questions to a lead** ([ADR 0044](0044-lane-threads.md)) are handled on the Web the same way as in the desktop GUI.
- **Simultaneous input** from several clients to one thread is serialised in the order the core's message queue receives it, as the current GUI does.

### 7. Replacement of the earlier ownership model

The ownership model of ADR 0024 (since removed) is replaced by this single-core model. The mechanisms to be removed are `owner`, `claim` and `handoff` across processes, `owners.db`, `readonly_threads`, shared-database sync (`shared_feed`), and the three-way merge of `sidebar.json`. They are removed once the core migration is complete.

- The Event Bus of [ADR 0017](0017-event-bus-transport.md) stays in-process, scoped to the core. Clients receive it as UI events over the common protocol.
- Lane wake, restore, and ACK round trips (ADR 0044 phase 1c) complete inside the core. NACKs or waits for another GUI's ownership are no longer needed.

### 8. Updates and restarts: restart at a safe point, then resume automatically

- **Restart transaction.** Each restart request gets a restart ID. Requests from several clients are merged into one transaction, so one restart happens.
- **Successor.** The successor execs a verified new binary (a new sibling or a Nix store path). The old core passes the lifetime lock's descriptor to the successor, so single-instance is never lost.
- **Budget.** A planned restart is not counted against the crash budget (section 9).

  Amended 2026-12-31 (todo 43, PR #2335): the Linux product no longer offers or accepts a planned restart: its restart leaf answers status only, as on aarch64-darwin; a planned-handoff entry is refused before any I/O without a cold fallback; the Linux `--describe-handoff` reports handoff format 3, so an older core's preflight refuses this build before capture or exec; and a planned adoption grants no tool-schema cache boundary (the AGENTS.md rule was removed). Clean stop, Update and cold recovery, the seal (2), the snapshot (5), the restart format, the schema and the protocol are unchanged; the remaining planned code is removed by later units.
- **CLI reconnection** (design intent; not implemented in the CLI at the time of the revision). The CLI would wait up to 120 seconds for the successor to be ready, and then resume a run only if the same CLI invocation reconnects with its token within 30 seconds. Today, CLI invocations do not survive process boundaries, so token reconnection is not usable.
- **Safe-point stop, in order:**
  1. the core stops starting new turns;
  2. active turns continue to a tool-call boundary (before a model request, or after a tool completes), and a checkpoint is saved;
  3. the core exits.
- **Resume intent and cold resume.** The resume intent of each run that was Active at stop is persisted. On a new core start, the intent is read and the run restored.
  - A clean stop (`evorch core stop`, the GUI's Stop-core action, `SIGTERM`, `SIGINT`) tries to capture a safe point and seal the run within a natural wait of 45 seconds and a total sealing budget of 75 seconds. **These times are not an exit deadline**: process reaping and unfinished I/O are not guaranteed to end by then.
  - Cold resume happens automatically **only when there is exactly one verified, complete clean seal, and the current permissions match** (thread, project, binding, and catalogue and tool consistency). A resume intent alone never resumes a run.
  - Anything that cannot be sealed (unsealed, duplicated or corrupt seals, inconsistent state, or permission or tool mismatch) becomes **needs confirmation**. Quarantined graphs, whose IDs appear in the quarantine list, await the management CLI's explicit action. Runs with no committed manifest (for example, a shell that was running and excluded from the seal) have no graph ID, so they are handled through diagnostics and the conversation state.
  - CLI invocations and their approval rights do not survive process boundaries. Approvals must be given again.
- **Long shell jobs.** A restart screen lists background shell jobs still running. The user chooses to wait for them (the default) or to interrupt them and let the model rerun after restart.
- **Schema changes.** Stop, migration, and restart concern only the single core, so there is no multi-process conflict.

### 9. Fault isolation and reconnection

- **Panic isolation** per run (the existing `AgentRunPanicked` event and `catch_unwind`) stays inside the core. A failing run does not take down the whole core.
- **Reconnection and automatic recovery.** When a local client loses its connection, it tries to restart the core and reconnect.
  - Automatic restarts happen only while a local client (desktop GUI or CLI) is present. No watchdog process is added.
  - The restart budget is shared per configuration directory and persisted: at most 3 restarts in 5 minutes. When it is exceeded, restarts stop, the user sees an error, and manual recovery is requested.
  - A run started from the CLI is not resurrected automatically after a core crash.
- **Residual risk.** A fatal process-level failure (out-of-memory kill, external `kill -9`, abort) affects all projects and all work that core handled at once. This is accepted as the residual risk of a single core. Recovery is made possible by the safe-point checkpoints and the storage restore contract ([ADR 0027](0027-restore-contract.md)).

### 10. CLI behaviour: fully revised, connect-or-start

The CLI (for example `evorch run`) is a thin client.

- **No standalone mode for ordinary runs.** `evorch run` never runs outside the core. It connects, starting the core if needed. `run --db` is removed; configuration is given with `--user-config`. Exceptions: `maintenance` commands other than `backfill-events` are offline administrative tools for use while the core is stopped; `inspect --db` is a read-only diagnostic that keeps `--db`; and `benchmark` is a development tool with its own storage that does not open the configuration database.
- **Threads.** Each run creates a new thread, shown in the GUI sidebar. `--thread <id>` continues an existing thread.
- **Stop scope.** On Ctrl-C, disconnection, or exit, the CLI stops only the run incarnation its invocation started, and that run's subtree. Input sent to another run is cancelled if it is still queued, or detached (with a notice) if already delivered, and that run is not stopped.
- **Questions and approvals** wait by default. Answers can come from the terminal, the GUI, or the Web. With `--no-wait`, a run that reaches input waiting exits with code 3.
- **Exit codes:** success 0, failure 1, input waiting with `--no-wait` 3, Ctrl-C 130.

The code cites this rule as "section 20" of this ADR. This ADR has no section 20. The rule is stated here, in section 10, and the citations are dangling since before this text was revised.

### 11. Architecture boundaries verified in CI

CI checks crate boundaries with a dependency allowlist. Other frontends must not depend directly on core-internal crates such as `runtime` and `storage`. During the migration the existing violations are fixed in the allowlist, and the allowlist shrinks as the steps complete. **The allowlist is now empty.**

The GUI has two workspace dependencies that are additional permissions for the GUI alone, not allowlist entries:
- `gui` → `renderer-ipc` (client of the renderer helper, for control and frames over a socket);
- on Linux, `gui` → `process-guard` (starting the helper and watching its owner).

Neither depends on any other workspace crate. The check (`scripts/check-workbench-boundaries.sh`) allows these two for `gui` only, and does not extend them to `evorch` or other frontends, or to any path into core internals through them. The GUI still does not link CEF: only `evorch-renderer` and `browser-cef` (behind the `cef` feature) do.

### 12. Staged migration order

The steps are ordered to avoid conflicts with parallel work and to remove the source of real faults early. Removing the ownership mechanism (step 9) comes before separating GUI dependencies. The GUI-wide step 10 changes the GUI and protocol broadly, so it waits for PR 20 and does not run in parallel with it. Steps B and C have no technical dependency on each other.

1. Protocol and client layer: `crates/protocol` (commands, queries, snapshots, UI events, DTOs) and the client transport.
2. Host logic: core-side command and query handlers, and approval-request validity (expiry and resolution).
3. Web adapter and phone front end: HTTP + SSE server and a phone front end (rebuilt later as egui wasm, section 13).
4. Core as its own binary: separation of `evorch-core`, single-instance management, and inter-process connection.
5. Safe-point restart and automatic resume: checkpoint saving, persisted resume intent, and the automatic restore pipeline.
6. Desktop GUI as a client, opt-in: the GUI connects to the core. It starts as an opt-in core-client mode with no fallback to the embedded runtime. The default switch is made in step 19a, not before the safe-point restart is stable.
7. Removal of the old embedded GUI and its dedicated test infrastructure (`--legacy-embedded`).
8. Separation of non-owner responsibilities (C0): a preparatory change that keeps behaviour.
9. Removal of ADR 0024 (C / PR 20): `owners.db`, heartbeat and claim, `readonly_threads`, `shared_feed`, and the `sidebar.json` merge are removed. **Completed** (#866, main `4f02becf`). Exclusion now relies on three single-core mechanisms: the core lifetime lock, the DB writer lock, and the root-wide scratch sweep under a `.ownership-lock` lease (only a core that obtains the DB and root exclusive leases at startup performs it, and does not while another configuration using the same root is running). Running several cores on one configuration is not supported. Updating from an older core uses an explicit procedure.
10. GUI free of internal-crate dependencies (B / 19b-G).
11. Zero dependency allowlist across the board, including the CLI (D / 19b-C), with direct dependencies on internal crates forbidden in CI.

**Known constraints during the transition, both resolved by PR 20:**
- **Delayed durable Stop.** When an operator issues Stop during lane start-up, and the owners registry's exclusive lock is held for a long time, Stop takes effect in memory first and is written after the lock is released. If the core is killed in that gap, a lane may come back after restart. The fix was PR 20, and no separate journal was added outside the ownership guard (user decision: question-5a4cb7e9cf8474970666fd7ee1b7667e).
- **Temporary double MCP connection.** While the GUI and the core coexist, an idle thread's handoff may briefly leave an old and a new MCP connection. Tool calls are prevented from running twice by a per-call fence, and an old owner that detects the fence drains its MCP session. The fix was PR 20 (a provisional decision).
- **MCP credential echo.** When an MCP server echoes a credential in a successful result or an error content, no redaction is done, and the existing behaviour is kept. Logs and diagnostics that the host generates never contain credentials.

**Condition for 19a:** the single writer becomes the default only after the migration of the administrative update operations is complete. Read-only display is an interim exception, allowed before that migration is complete.

**Avoiding conflicts with parallel work:** changes to the GUI entry point, history loading, the body-loading path, and the GUI wake path that conflict with PR #473 (deferred body loading), PR #477 (lane runtime), and ADR 0044 phase 1c wait until those PRs and phase 1c are complete.

### 13. Web UI client: egui in WebAssembly (2026-12-11)

The hand-written JavaScript Web UI is rebuilt as an egui (eframe, 0.38) application compiled to WebAssembly. The transport (section 4), the security model (section 5), and the protocol are unchanged; only the Web client implementation changes.

- Japanese text is rendered by the browser with the end device's fonts (`font=sys`); no CJK font is shipped.
- Text input on the Web uses a DOM `<textarea>` overlaid on the canvas. Send and Paste are DOM buttons that do not take focus away from the textarea, so the on-screen keyboard stays open.
- Layout: a PC-width viewport uses the same dock as the native GUI. A phone-width viewport uses a single column. The native GUI keeps its current dock.
- Targets: Android Chrome is primary. iOS (Safari and Chrome) is best-effort.
- Local-only features (terminal, diff, file pane, CEF preview, folder picker, `@` file mentions) are not available in the Web build.
- Reductions the user approved on the mock (M1): by user decision, the new Web UI does not include screen reading aloud (`SpeechSynthesis`); there is no light colour scheme (dark only); on finger-operated devices a Copy button replaces long-press text selection.
- Approve and Stop in the Inbox act on one press on the Web, as in the native GUI (user decision); there is no second confirmation step.
- Turning Web access on or off in Features applies at once on save, without restarting the core (W0, PR #1710; protocol version 49).
- **Drafts.** A thread's composer draft is kept in `localStorage` under the same key as the old page, so the old and new pages share it. Sending to an existing thread clears the key only if it still holds the words sent. The first message of a new conversation clears the key only once the core has accepted it. A refused message puts its words back in the composer. A lost answer leaves the key. Known limits, accepted by a lead decision and to be reconsidered at C6: another tab holding the same words loses them too, and a duplicated tab shares the new-conversation ID.

**Rollout stages**
1. Stages C3–C5: the wasm bundle is embedded in the shipped artifacts but **not published**. `/` keeps serving the current JS UI, and `/next/` returns 404.
2. Stage P: the wasm UI is published at `/next/`. Conditions: the approved mock, the merged screens and input, the allow-list test of Web features, and a CSP check against the real bundle.
3. Stage C6, after the user accepts the UI on real devices (Android Chrome, iOS Safari, iOS Chrome): `/` switches to the wasm UI, and the old JS UI and its tests are removed.

**Status (2026-12-12):** stage P is done (PR #1745, `e8a1bf0b`). The wasm UI is served at `/next/`, and `/` still serves the old JS UI. C3–C5 (bundle, Web shell, text input) are merged. C6 waits for acceptance on real devices and for the approval of U2 (below).

**Bundling and evidence.** One script builds the wasm bundle, which reaches three routes: the Cargo product artifact, the Nix `evorch` package, and the Nix `evorch-core` package. For each route, two facts are verified separately: (a) the old UI opens and the new UI is not published; (b) the correct bundle is present in the finished artifact. Evidence (b) inspects the assets the finished artifact actually retains. `evorch-core` has a read-only mode that prints a digest over the embedded asset table served by the router. No digest constant is stored in the binary. Each route compares that digest with the manifest the build script wrote, and a negative test confirms that a build with a missing asset fails.

**Security.** The Content-Security-Policy changes only by adding `'wasm-unsafe-eval'` to `script-src`. The served HTML has no inline code, and the existing Trusted Types policy is kept. Anything beyond this goes back to the user.

**Pending decision (U2).** After C6, a plain `cargo build` that does not run the web build script will not include the Web UI, and the Web endpoint will show a "Web UI not built" page with the build procedure. This needs the user's approval **before C6**. It is undecided and is recorded here until then.

## Consequences

Removed complexity:
- The `owners.db`, the claim and handover over Unix sockets, heartbeats, the `Suspect`/`Stale`/`Claimable` states, and generation fences from ADR 0024 are removed.
- Run errors from lock contention in the ownership database, and ghost "running" indicators from lost terminal events, are removed at the root.
- Each GUI's shared-database polling and the sidebar's three-way merge are no longer needed.
- Users can read conversations, reply, answer questions, and approve tool calls from another device, such as a phone.
- The GUI can be closed or restarted freely, and GPU or drawing faults no longer reach running agents.

New mechanisms required:
- **Single-instance management:** health checks of the lock files and socket, and process lifecycle management.
- **Version mismatch:** when core and client versions differ, the protocol negotiates a restart of the GUI or the core, and never kills running jobs on its own.
- **Disconnection and reconnection:** clients reconnect after network drops or core restarts, and re-synchronise undelivered events (Last-Event-ID or snapshot).
- **Approval validity:** the core alone tracks whether an approval request is still open, so that a replayed `ApprovalRequested` event does not revive an approval already resolved.
- **Wider fault scope:** a single core's crash affects all work. Run-level `catch_unwind` isolation, automatic restart, and safe-point checkpoint recovery are therefore required.

## Alternatives

- **Keep the current arrangement** (each GUI runs an embedded runtime, with the ADR 0024 ownership model): lock contention and display inconsistency remain. Each Web or phone addition would have to join ownership arbitration as another process, which is not maintainable.
- **A resident daemon** (for example a systemd service): it keeps consuming resources even when evorch is not in use, and adds OS-specific service registration and permission management. On-demand automatic start fits actual use better.
- **Put the core inside the first GUI process, and let other GUIs connect:** closing the first window would stop everything, and drawing faults or crashes in the GUI would take the core down too.
- **One core per project:** projects share one SQLite database and storage, so the problem of stopping everything for a schema change would remain, and ownership arbitration would remain too.
- **Screen streaming** (VNC, WebRTC, and similar) for Web operation: poor on phones for Japanese IME input, text selection, accessibility, and screen-size adaptation.
- **eframe wasm** (first rejected; adopted on 2026-12-11 after re-evaluation, section 13): the first rejection was for IME input, text selection, and accessibility difficulties, and because the existing GUI depended directly on sixteen crates, which made wasm very hard. For the re-evaluation, a feasibility prototype (P0) ran eframe 0.37 and 0.38 wasm on a real phone. Items 1 (Japanese input), 2 (paste), 3 (the input field not hidden when the keyboard shows), and 6 (Japanese display) passed, so it was adopted. The crate dependency problem is handled by section 11 and section 12's removal of internal-crate dependencies from the GUI, and by isolating native-only parts under `cfg(target_arch = "wasm32")`. Text selection is replaced by a Copy button, and screen-reader support is not provided (user decision).
- **Keep a hand-written JavaScript Web UI:** Web-only UI code and test infrastructure would have to be maintained separately from the desktop GUI. With egui wasm, screens and shared logic are shared with the native GUI, which avoids drift between two implementations.

## Open questions

- **Web UI without the web build script (U2, section 13):** after C6, a plain `cargo build` without the web build script will not include the Web UI. The user must approve this before C6. Undecided.
- **Transport format for the desktop client over the Unix socket:** JSON-RPC 2.0, length-prefixed serde_json messages, or WebSocket over the socket. Not yet decided.
- **Idle grace period before the core exits when the Web service is off** (for example 5 to 15 minutes). Not yet decided.
- **Tools and waits that cannot stop at a tool-call boundary,** such as a long streamed provider response or a pending external API call. How such a turn can be interrupted and resumed safely is not yet decided.
- **Exhaustive verification of restart and resume for complex states:** unanswered `ask_user`, running delegated children, and waits ([ADR 0042](0042-event-driven-waits.md)).
- **Cross-platform IPC** (named pipes and similar) for future Windows and macOS support. Linux comes first ([ADR 0009](0009-platform-linux-first-gui-only.md)).
- **Authentication** for access from outside the private network, if that is ever allowed (session tokens or password authentication).

## Related

- Mission principle 6 (the product mission document, since removed): the GUI sits on the headless agent kernel.
- [ADR 0003](0003-cache-first-context-engine.md): cache-first context engine (stability within a run).
- [ADR 0005](0005-headless-kernel-and-gui-separation.md): headless agent kernel and GUI separation.
- [ADR 0008](0008-threat-model-phased-adoption.md): threat model (credential isolation and leak prevention).
- [ADR 0009](0009-platform-linux-first-gui-only.md): platform policy (Linux first, GUI).
- [ADR 0017](0017-event-bus-transport.md): event bus transport (in-process, kept inside the core).
- ADR 0018: SQLite access layer and storage schema (since removed).
- ADR 0024: thread process owner and claim model (replaced and removed by this ADR).
- [ADR 0027](0027-restore-contract.md): restore contract.
- ADR 0037: owner checkpoint metadata.
- [ADR 0041](0041-thread-context-reference.md): cross-thread conversation references.
- [ADR 0042](0042-event-driven-waits.md): event-driven waits.
- [ADR 0044](0044-lane-threads.md): lanes as independent Orchestrator threads.

## Revision history

- 2026-12-12: section 13 updated with the completion of C3–C5 and stage P (published at `/next/` via PR #1745; `/` still serves the old JS UI; C6 waits for real-device acceptance and U2). The user-approved reductions on the mock are recorded. Live card rendering: see section 3 and ADR 0034's 2026-12-12 revision.
- 2026-12-11: Web UI rebuilt as egui wasm (section 13), with the rollout stages and the three bundling routes.
- 2026-12-01: renderer helper ownership split in section 3, and the GUI-only dependency exception in section 11.
- 2026-11-29: section 5 revised. Output to the owner's own clients is not masked for display, and only third-party adapters mask.
- 2026-11-28: PR 20 (removal of ADR 0024's mechanisms, #866, main `4f02becf`) completed. Single-core exclusion rules and the update procedure added to section 12.
- 2026-11-10: transitional constraints until PR 20 (delayed durable Stop, temporary double MCP connection, MCP credential handling) added to section 12.
- 2026-11-09: sections 2, 3, 6, 8, 9, 10, 11, and 12 revised (lock pair and connect-or-start, CEF helper separation, CLI provenance, restart transaction and CLI reconnection design, local-only automatic restart with a persisted budget, the CLI rewrite, the empty allowlist, and the opt-in migration order).
