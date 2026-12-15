# ADR 0026: Durable execution substrate for interruptible, resumable, verifiable long-running agent work

## Status

Accepted (2026-09-18). Amended on 2026-10-14 (the PR delivery supervisor was removed; see the
addendum) and on 2026-10-20 (write volume of progress events reduced).

## Context

Agent execution was held in memory and depended on the life of the evorch process or the pane. This caused
four problems:

- A process restart, a worker crash, or a hang lost all work since the last checkpoint.
- Budget overruns and non-converging runs of expensive models were found late.
- Completion reports were unverified self-reports.
- The GUI had no way to watch or intervene in a running task.

The field experience recorded in [ADR 0025](0025-agent-experience-evaluation.md) had already shown that
session resumption, an append-only ledger, and stopping after repeated provider failures were the working
survival strategies. This ADR made them official features of the orchestration kernel.

## Decision

Do not create a separate isolation substrate. Extend the existing orchestration events, event replay, and GUI
event pump. (The goal supervisor these were first built on was removed later; see the 2026-10-14 addendum.)

1. **Durable task and run state** is stored in the database with progress, artifact, and failure records, and
   with generation and terminal fences that reject late updates. Resumption uses run checkpoints. (Retry, cancel,
   heartbeat-based stale detection, and parent-child links were removed with the supervisor; see the addendum.)
2. **Budget and circuit breaker.** Tool, token, and checkpoint accounting. A durable checkpoint is written every
   50 tool calls, and budget diagnostics are emitted at budget checks. A remaining-budget warning fires once when
   the remaining budget crosses 20% of the hard limit.
   The order checkpoint, warning, exhaustion is fixed by tests. Diagnostics cover budget exhaustion, no
   progress, and provider unavailability. A hard breach stops the run cooperatively.
3. **Durable task state vocabulary** (pending, queued, blocked, retrying, running, completed, failed,
   cancelled) is shared by storage, supervisor, replay, and GUI. It is not the same as the goal vocabulary,
   because the scopes differ.
4. **A separate GUI pane for durable tasks**, not mixed into session rows. It stays useful after the original
   worker has died.

Restore semantics: a resumed durable run is created from the saved state. The side effects of tools in the old
run are not replayed ([ADR 0027](0027-restore-contract.md)).

Removed later: the evidence-first review gate (decision 3 of the original text) and the generation management of
admission (decision 5) were removed with the PR delivery supervisor ([ADR 0031](0031-remove-isolated-workspaces.md)).

## Addendum (2026-10-14): supervisor removed

The orchestration code was deleted under ADR 0031. The supervisor held the durable task processing: durable ledger handling, task resume, retry and cancel, heartbeat-based stale detection, task admission, and goal-level budget
aggregation. Only the supervisor created the goal ledger, so these were removed with it and not moved elsewhere.
Decision 3 (the evidence-first review gate and `submit_review`) and decision 5 (retry scheduling and generation
admission) were removed as well.

The durable paths that remain do not depend on the supervisor: the run emits progress and checkpoint events and
budget diagnostics; storage projects them with the fences; the GUI shows them. A run's parent link is always empty,
because the supervisor's attachment event no longer exists. Old databases open without a migration layer, because
the storage reader skips rows it cannot restore and logs a warning.

## Addendum (2026-10-20): progress write volume

The full conversation had been serialized into every progress event at each budget check. That grew with the
conversation and exceeded the daily write limit. Therefore:

- Continuation cursors are no longer stored. Resumption uses run checkpoints only.
- Progress events are emitted only at state changes and at completion. Checkpoints (every 50 tool calls) and
  budget diagnostics are still emitted; the progress event is not emitted at budget checks. In-memory updates that
  keep the last valid artifact on failure are kept.
- The prompt input is recorded only in the first progress event of each run.

Conversation history is not duplicated in progress events. Progress payloads hold display data only.

## Consequences

- Agent execution does not depend on the process or pane staying alive. Interruption and resumption are
  designed not to break.
- Overruns and non-convergence are reported explicitly. Completion claims are not accepted without checks.
- The GUI shows lifecycle and artifacts in a separate pane.
- Out of scope: strict jurisdictional guarantees for out-of-process providers.
