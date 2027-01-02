# ADR 0027: Restore contract and separation of execution state

## Status

Accepted (2026-09-21). Revised on 2026-09-23: explicit permission updates for the root history and the termination handling.
Revised on 2026-09-24 (section 5, continuation of a chat when a result could not be obtained) and on 2026-10-25 (a Done or
Error root may continue while its descendants keep running, and several live roots may exist in one thread). The revisions
were approved by the user.

Note (after PR #1346): restoring a Team root by renewing its permissions was removed. Old Team runs cannot be resumed. The memory
and finding stores of an ordinary root follow the current caller's permissions and settings, not the old destination.

## Context

A stored ownership permit blocked the continuation of a chat history, even though the GUI could issue a current permit. The first
version treated ownership as a renewable authority and separated the history from the execution permission. It also rejected
dynamic teams, memory, and findings at every entry point, so a root whose caller could supply current permissions and destinations
could not continue its history. The revision keeps the run and task execution state (see section 7)
and lets a stopped root reuse its conversation history with current settings. Resuming old workers, processes, leases, or workspace
branches is not part of the revision.

## Decision

Whether a restore is allowed is a contract between the configuration and the restore entry point. It is independent of the run phase
and of durable task state.

### 1. One place for the judgment

The write side and the restore entry points share one set of constants and helpers for each restore reason, and the reason strings are
not copied per entry point. Each class of renewable history is allowed only at an entry point where the caller supplies the current
settings and the conditions can be verified. Disk contents alone never allow a restore.

### 2. Classification of configuration fields

| class | fields and conditions | contract |
|---|---|---|
| renewable | ownership | The stored permit is not restored. The caller's current permission is verified and granted. |
| renewable, root only | memory, finding store | Only single or dynamic-team roots. Current settings are used. The old boundaries and destinations are not opened. Lessons in the history are kept as past reference. |
| renewable, team root only | topology, team, team store, delegation value | The root history continues against the same team ID, with the current store and topology and a non-empty delegation setting. Execution conflicts and claims must be checked (section 3). |
| blocking | team task, non-root team structure, child memory or findings, internal learning, workspace branch | Never resumed through these entry points. Always rejected. |
| security and privacy | settings such as skipping secret redaction, and combinations containing a hard blocker | Nothing stored widens a permission. A renewable setting does not relax a hard blocker. |

### 3. Conditions for continuing root history

- Continuing a chat checks the recorded root identifier, role, and parent. A Stopped, Done, or Error root history may be reused while
  its descendants are still running. A live incarnation of the same root ID, or a pending provider admission, is rejected. A checkpoint
  is rejected while the original root or any known descendant (including those awaiting admission) is running. The lock order of
  admissions and runs leaves no gap for registration. Ordinary messages to a running root take a separate path.
- Several roots with different IDs may run in one thread. The rule prevents only conflicts of the same root ID.
- A dynamic-team record stores only the team ID and the coordinator run ID. It does not store a database path, writer, permit, lease, or
  semaphore. The team store is never opened from the record alone.
- The current caller supplies the team store with the same team ID, the topology, and a non-empty delegation setting. The current board is
  checked, and any claimed task causes rejection. An expired claim is not treated as safe. Its former owner's side effects are reconciled
  first, through the existing management means.
- Board revision and generation are read through the existing team initialization path. A completed task is not run again, and a ready task
  is not run by the restore alone. The fence against stale writers is kept.
- Ownership, network access, workspace settings, model, skills, and worker limits come from the current caller. An old entry or descriptor
  does not carry execution permission forward.
- `continue_goal` continues a saved root after a process restart with the same goal run ID. `delegate_chat` uses a new run ID. Questions and
  answers that must carry over are persisted with an explicit consumer link before the new root starts, and the recipient is fixed before
  that start. The original question ID and requester provenance are kept. An answer to an existing ID checks the current recipient and
  ownership, and only a legitimate inheriting thread may receive it.

### 4. Source of permission for each entry point

| entry point | permission source | renewable history | blocking and security |
|---|---|---|---|
| `continue_goal` | the caller's current run configuration | allowed only when section 3 is satisfied | rejected |
| `delegate_chat` | same | same | rejected |
| `restore_and_deliver` | the disk descriptor only | not allowed | rejected |

`restore_and_deliver` cannot supply the current team or storage authority, so any record marked not restorable is rejected whatever the
reason. A plain message does not gain new permission from it. A rejection does not consume the last checkpoint. The synchronous
consumed-snapshot check is kept. That marker prevents reuse of consumed history. It is bookkeeping, not a field class.

### 5. Unconfirmed side effects and the termination boundary

- Before a tool batch is dispatched, the protocol-complete history prefix and the call IDs and names are saved. Arguments are not saved in
  this diagnostic metadata. If the run store is configured and saving the intent fails, the tool is not dispatched.
- A crash or cancel before results are complete, or a shell job whose end result is unconfirmed, is kept as an interrupted tool call.
  By the user's instruction of 2026-09-24, `continue_goal` and `delegate_chat` append a `ToolExecutionOutcomeUnknown` notice for each missing
  result to the end of the history, and continue the chat under the current permission. The success or the absence of side effects is not
  assumed, and old tools or jobs are not re-run. A batch whose call body was not saved gets no invented arguments or orphan results. The notice
  carries the call ID and name. Existing history, cancelled results, and the cache prefix are not rewritten.
- `restore_and_deliver` still rejects records with unknown side effects. The current permission, root identity, team and claim checks,
  the execution-conflict condition of section 3, consumed records, and unsupported settings are checked even when a chat continues. If cleanup
  fails while an old shell process runs, continuation is rejected. A new snapshot keeps the unconfirmed result and the settings rejection
  reasons separately. An existing root's unresolved-call record reuses only the history, under the current permission.
- A run publishes its terminal state and completion notice only after shell collection, the final save, handle release, and workspace cleanup
  or handover are done. A run resumed under the same ID must not be touched by the old run's drain, snapshot write, or workspace inspection.
- Escalation keeps the existing order: question inheritance and workspace handover preparation first, then the termination notice of the
  original run, then the start of the new root. If the preparation fails, the new root does not start. An unanswered inherited question is shown
  in the new thread, which tells the user how to answer the existing question. The original thread shows that the question has moved, and no new
  question is asked under a new ID. Tracking of questions and their current owner survives storage restarts and repeated continuation.
- A handle for an unconfirmed shell result is released only after collection and the side-effect marker are saved. If collection or a required
  save cannot be confirmed, the handle and workspace are kept and the failure is reported. A failed snapshot save for a run without unconfirmed
  side effects is logged and is non-fatal, as before.

No path automatically approves unconfirmed side effects. Passing an unknown result on as an error does not approve side effects, and it does
not block continuing the chat. Work that depends on a result should ask for a status check first. No new mechanism that limits every follow-up
operation by semantic analysis is added.

### 6. Diagnostics and future changes

`restore_diagnostics` returns, read-only, the last save time and phase, the amount of history, the number of compaction checkpoints, the
restorable range, rejection reasons, durable task and team identifiers, and unconfirmed calls. A "conditionally restorable" display does not
mean that the current permission or claim check has been done. Absent saves and corrupt saves are distinguished.

A new non-restorable field in the run configuration must have its class and its behaviour at each entry point defined before it is merged, and
tests must fix that behaviour. Adding a setting alone is not a reason to add automatic relaxation or a blanket prohibition.

### 7. Execution-state invariants (moved from the deleted ADR 0026)

- Progress events carry display data only. Conversation history is not copied into them, to limit write volume. The prompt input is recorded only in the first progress event of each run.
- Resumption uses run checkpoints only. Continuation cursors are not stored.

## Consequences

The continuation of a root history can cover more cases, because the current caller supplies the permission. No new execution engine and no
mechanism for resuming old workers are introduced. Blocking and security combinations remain rejected. No permission or unconfirmed side effect
is revived from history. The execution-state invariants are in section 7.

## Addenda

- **2026-10-14 ([ADR 0031](0031-remove-isolated-workspaces.md)).** Isolated workspaces were removed. The run configuration and the restore
  descriptor no longer carry the workspace mode or branch, so the workspace branch row of the table no longer applies.
- **2026-10-22, continuation by the parent and stopping by the user.** The ownership of a child inherited from its parent produced snapshots that
  were ownership-only, so the restore entry point always rejected a message from the parent to a finished child. Now: when the sender is the direct
  parent, the parent's current permit updates the ownership-only record and the child continues. Question answers use the same check. Senders other
  than the direct parent still rely on the disk descriptor alone. A continuation by the parent reports unknown results through the notice of
  section 5. Failed (Error) children also accept answers to questions. A run that the user stopped is not continued by a parent's message or answer,
  until the user resumes the thread's root, which may continue the whole stopped tree (`StoppedByOperator`). A cancelled run is never continued
  (`Cancelled`). Blocking and security reasons and the consumed-snapshot checks are unchanged.
- **2026-10-22, reports to a finished parent.** A child's completion notice was discarded when its parent had finished or stopped. Now such notices
  are held (`Held`). Only a notice for a cancelled parent is discarded. A held parent is woken: a root asks the host through a wake event, and the host
  resumes it with the current permission. A non-root parent continues under its own living parent's current permit, or waits until that parent resumes.
  Held items move to the inbox when the run is registered again. Messages that can be restored from disk alone are still delivered from disk. A user-stopped
  parent is not woken. Automatic wakes without user input are limited per conversation by `AUTO_WAKE_LIMIT` (200 as of 2027-01; `crates/runtime/src/runtime/held_messages.rs`). When the limit is reached, an
  `AutoContinuationPaused` event is emitted once, and later held items wait for the user's next input. Only user input and the
  Continue button (with an empty composer) reset the count.
  Automatic wakes do not count as user input.
- **2026-10-25, descendants and multiple live roots.** Per the user's explicit decision, a Done or Error root may continue while its children or
  grandchildren are running, and several live roots may exist in one conversation. The earlier exception covered only operator Stopped roots. Stopped,
  Done, and Error records may continue while their descendants are alive or awaiting admission. The same root ID still rejects an incarnation that is
  Pending, Running, or Waiting, and an unfinished admission. Re-registration keeps the children's parent link, so later reports go to the new parent's
  mailbox. Waiting, listing, and output retrieval use the existing parent-child identifiers, and no old delegate or tool is re-run. Held messages are
  moved to the mailbox under the registration lock. The relay of a child's terminal report, the suppression of automatic wakes during an operator stop,
  and the wake limit are unchanged. Stop and chat restoration are serialised by a per-run gate. A stop after an admission reservation prevents the
  registration. A rejected admission keeps the snapshot and the held reports, and only the user's explicit resume releases a stop. A new root ID is used
  for a `delegate_chat` restore, and other live roots in the same thread are not a rejection reason.
- **2026-11-11, core graph recovery (preparation contract).** For a planned restart of the single core, a recovery entry point restores the execution
  relations of a graph, separately from single-run history. Only components recorded as committed in the manifest, and whose snapshot and intent match,
  are eligible. Saved data gives the recipe and the observed position, never execution permission. The current host re-acquires ownership, settings,
  and the network and filesystem permissions. Old entries, permits, writers, leases, semaphores, and process handles are not revived. Resume policy is
  inherited from root to child. Only components with explicit core ownership are eligible for automatic recovery. A claim is a compare-and-swap on run ID,
  incarnation, and intent revision. A crash after a claim is recorded as pending, not as executed. Waits in progress are held with a structured reason,
  and an automatic recovery of a graph with waits is not claimed. Stopped runs are never re-executed automatically. Provider input, replay, and compaction
  boundaries are kept from the intent record, and sent provider prefixes are not rewritten. Dispatch tails are tracked so that a close or drain waits for
  them, and a sticky failure prevents a successful drain. Reports carry no secret values, message bodies, or raw provider requests. Unconfirmed tools are not
  re-run, and exactly-once external side effects are not claimed.

  Amended 2026-12-31 (todo 43, PR #2335): the Linux product no longer offers or accepts a planned restart: its restart leaf answers status only, as on aarch64-darwin; a planned-handoff entry is refused before any I/O without a cold fallback; the Linux `--describe-handoff` reports handoff format 3, so an older core's preflight refuses this build before capture or exec; and a planned adoption grants no tool-schema cache boundary (the AGENTS.md rule was removed). Clean stop, Update and cold recovery, the seal (2), the snapshot (5), the restart format, the schema and the protocol are unchanged; the remaining planned code is removed by later units.
