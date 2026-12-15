# ADR 0045: One core process, with GUI, Web, and CLI as clients of a common protocol

## Status

Proposed in the source text. Parts of the plan were implemented and recorded in the revision history below.

## Context

[ADR 0005](0005-headless-kernel-and-gui-separation.md) and mission principle 6 require a headless agent kernel with the GUI only subscribing to the event stream.
In practice the GUI crate depended directly on about sixteen internal crates (runtime, storage, sandbox, and others), and each GUI process ran its own runtime.

This had concrete costs when several GUIs ran together:

- **Ownership and arbitration.** Ownership of threads was negotiated among processes with a lock database, Unix socket messages, heartbeats, claim and handover, generation fences, and read-only thread lists
  (ADR 0024, since removed).
- **Display sync and conflicts.** Shared-database polling for display, and a three-way merge of the sidebar file.
- **Field failure.** Under heavy load, lock contention in the ownership database ended runs with an error, and a lost terminal event left the GUI showing a run as still running.
- **The benefit of separate processes had faded.** Restarting one GUI to update it no longer helped, because frequent database schema changes required every process to stop.

Users also want to operate evorch from a phone over a private network when away from the desk: chat replies, answers to questions, and approval of tool calls.

Reference designs: OpenCode separates serving from attaching and binds locally, and Codex's app server separates read, resume, subscribe, and unsubscribe, unloading threads that have no subscribers.

The decision is to consolidate runtime, storage, and sandbox into one core process, and make the GUI, the Web UI, and the CLI clients of one common protocol.

## Decision

### 1. One core process per user configuration directory

The core is one process per configuration directory. Its single-instance guarantee uses lock files, and a second start is treated as a connection to the existing core.

### 2. Lifecycle: start on demand, exit when idle

- The first local client (a desktop GUI, for example) starts the core if it is not running. The Web UI connects to a running core and does not start one from the browser.
- Starts race is handled as a reconnection, not as a failure, and it does not consume the restart budget.
- The GUI and the CLI both use connect-or-start.
- The core stays alive while work is running. It exits when there are no clients and no work for a period. While the Web service is enabled, the core is kept alive, because the Web service counts as a reason to stay.
- A resident thread-index owner is a prerequisite for a later step.

### 3. The desktop GUI as a client

The GUI is a client. Closing the GUI does not stop runs. The renderer helper for the browser pane is a separate process (`evorch-renderer`), with
its ownership split by use. The helper's containment is the same as in [ADR 0034](0034-browser-engine-split.md). The desktop preview is intended to be owned by the GUI, and the agent's
artifact inspection and agent pages stay with a core-owned helper (2026-12-01 decision; the core owns the helper until the change is implemented).

### 4. Common protocol

- Messages are commands, queries, snapshots, UI events, and structured errors.
- Connections start with a handshake of protocol version and capabilities.
- Desktop and Web operations pass through the same host handler and validation.
- Internal types, including raw events and runtime or storage types, are not exposed. Clients receive stable data-transfer types.
- Transport and server-sent event ordering are specified in the full text.

### 5. Web UI and remote operation: security

- The Web UI is for the owner of the machine only. Remote access is through a private network tunnel, and the server binds to the loopback address only.
- Early on there is no separate authentication; the network layer restricts access. Origin and host headers are checked strictly against cross-site and DNS rebinding attacks. Token authentication is a later question.
- Operator actions (chat input, answers, approvals) are enabled by default. The Web service can be switched on and off by configuration.
- Output protection: output to the owner's own clients is not masked for display. Masking applies only to adapters that connect to third-party spaces such as chat services. Leak-prevention contracts of
  [ADR 0008](0008-threat-model-phased-adoption.md), ADR 0018 (since removed), and [ADR 0041](0041-thread-context-reference.md) remain.

### 6. Provenance and multi-client coordination

Answers and approvals record the kind of actor (human or agent) and the interface (desktop, Web, or CLI). Device identifiers and IP addresses are not recorded.
A GUI keeps its runs when it disconnects. A CLI invocation stops only the run incarnation it started, and its subtree, when it is interrupted or disconnects.

### 7. Replacement of the earlier ownership model

The ownership model of ADR 0024 (since removed) is replaced by this single-core model. The earlier lock database and socket coordination are removed in the migration described in section 12.

### 8. Updates and restarts: restart at a safe point, then resume automatically

Restarts are done at safe points, with a restart transaction recorded before the core stops. The restart and resumption rules of [ADR 0027](0027-restore-contract.md) apply.
A planned restart may be followed by a CLI reconnection within a time window, but only when the same CLI invocation reconnects with its token. The token-based reconnection is a design intention and is not implemented in the CLI at the time of the revision.

### 9. Fault isolation and reconnection

Automatic restarts happen only locally, within a persistent budget. CLI runs are not resurrected after a restart.

### 10. CLI behaviour: fully revised, connect-or-start

The CLI is a thin client. It parses the command line, connects to the core (starting it if needed), and sends commands. Its only workspace dependencies are the core-facing client crates.
Interrupting or disconnecting a CLI stops only what that invocation started. Citations in the code refer to this rule as "section 20" of this ADR. The ADR has no section 20. The rule is stated here, in section 10, and the citations are dangling since before this text was revised.

### 11. Architecture boundaries verified in CI

Boundaries between crates are checked in CI with a dependency allowlist. The GUI may depend on the renderer IPC crate and, on Linux, on the process guard crate, and nothing else. The allowlist is kept empty for the other frontends.

### 12. Staged migration order

The migration runs in an agreed order: first the removal of the ownership mechanism, which is the source of the real faults, then the separation of GUI dependencies. The GUI-wide protocol change waits until parallel work does not conflict with it.
During the transition the following constraints are known: a Stop may not be recorded durably while the ownership lock is held (it is applied in memory first and written after the lock is released, and a crash in that gap can revive a lane); a MCP session may briefly exist twice during a handover, with per-call fences preventing double execution. Old cores are upgraded by an explicit procedure, and only one core per configuration is supported.

### 13. Web UI client: egui in WebAssembly (2026-12-11)

The hand-written JavaScript Web UI is rebuilt with eframe (egui) compiled to WebAssembly. The desktop layout uses the dock layout, and the phone layout uses one column. Text input uses DOM text areas so that IME works.
Publication is staged: the new client is shipped but not published, then published under a separate path for real-device acceptance, and then becomes the default. The shipped client is checked on every distribution path, and its content-security policy adds only the WebAssembly evaluation allowance.
Some accessibility features were reduced with the user's approval: the screen reader uses the browser speech API only, there is no light colour scheme, and on touch devices a copy button replaces long-press selection. Approve and stop are one-shot actions.
Input drafts follow fixed rules for existing and new threads. Bundled evidence is computed at run time and not stored as constants.

## Consequences

Removed complexity: no per-process ownership arbitration, no shared database polling, no sidebar merge, and no GUI-only runtime copies. Each client is simpler.

New requirements: the core must be reliable as a long-running service, and it needs a protocol with versioning, handshakes, and sequence guarantees. A
single-core setup means one failure affects all clients, which is why fault isolation and restart budgets are defined.

## Alternatives

Alternatives were recorded in the full text and include keeping separate processes with better coordination, and a Web-only client. Both were rejected for the reasons in the Context.

## Open questions

- The transport format for the desktop client over the Unix socket: a JSON-RPC style format, length-prefixed serialised messages, or a WebSocket over the socket. Not yet decided.
- The idle grace period before the core exits when the Web service is off (for example 5 to 15 minutes). Not yet decided.
- Handling of tools that cannot be interrupted at a tool-call boundary, such as a long streamed response or a pending external API call.
- Exhaustive verification of restart and resume for complex states: unanswered questions, running delegated children, and waits ([ADR 0042](0042-event-driven-waits.md)).
- Cross-platform IPC (for example named pipes) for future Windows and macOS support. Linux comes first ([ADR 0009](0009-platform-linux-first-gui-only.md)).
- Authentication for access from outside the private network, if that is allowed later.
- Whether the rebuild without the Web build script leaves the Web UI out (a decision to be approved by the user before publication).

## Related

- [ADR 0003](0003-cache-first-context-engine.md), [ADR 0005](0005-headless-kernel-and-gui-separation.md), [ADR 0008](0008-threat-model-phased-adoption.md),
  [ADR 0009](0009-platform-linux-first-gui-only.md), [ADR 0017](0017-event-bus-transport.md), [ADR 0027](0027-restore-contract.md),
  [ADR 0034](0034-browser-engine-split.md), [ADR 0041](0041-thread-context-reference.md), [ADR 0042](0042-event-driven-waits.md), [ADR 0044](0044-lane-threads.md)
