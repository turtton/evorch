# ADR 0044: Manage lanes as independent Orchestrator threads

## Status

Proposed in the source text. The phased implementation recorded in the source reached Phase 4E. The text below keeps
the rules that the code does not state by itself.

## Context

When one Orchestrator manages many Workers and child Orchestrators, progress, questions, work history, and completion reports
pile up in the parent's conversation. The parent's context grows, and a person must visit five to ten threads to see what is
happening.

The existing mechanisms: `delegate` makes child runs in one thread. `escalate` ends a root Worker and hands its work to a new
Orchestrator thread ([ADR 0033](0033-file-tool-path-boundary.md)). A thread has its own conversation, goal
([ADR 0028](0028-thread-goals-and-completion-checks.md)), ownership, and resume history. Other threads can be read on demand.
The Advisor and Reviewer roles are separated ([ADR 0035](0035-advisor-consultation-boundary.md),
[ADR 0040](0040-advisor-stuck-point-triggers.md)). The cache contract forbids changing the sent prefix on normal turns.

The unit introduced is the **lane**: details live in an independent thread, and management receives only a short structured report and the
items that need attention. The design draws on structured reports, brief documents, separation of completion claims from verification, and
detection of missing reports. It adds no dedicated resident lead role and no fixed workflow.

## Decision

### 1. Lane and lead

A lane is **an independent thread opened by a root Orchestrator outside the lane**. The lane's root is an ordinary Orchestrator. The creating Orchestrator is
called the **lead**, which is not a new role. A lane has its own conversation and goal, and the user can open and talk to it directly. Lanes do not replace
ordinary work or delegation. Management policies:

| policy | management |
|---|---|
| attached | the lead manages the lane |
| summary | the lead manages the lane, and its ordinary reports are condensed at the end |
| detached | independent thread, disconnected from the lead; not managed for closing |

A detached lane keeps its creation history and immutable execution scope, but these are not current management rights.

### 2. Orchestrator delegation is removed

`delegate` never targets an Orchestrator, from either a root or a lane Orchestrator. The rule holds in the schema, the parser, and the child-start check. The
`Orchestrator` role remains. Starting a root Orchestrator with no parent stays allowed. A lane Orchestrator is the lowest coordinator, which directs Planners, Workers,
and Reviewers. The uses of nested Orchestrators are replaced by lanes.

### 3. No nested lanes

Only a root Orchestrator outside a lane can open a lane. The lane root's schema excludes the opening tool. The runtime enforces the same rule. The lane scope is set and
stored by the runtime, and model arguments cannot change it. Detaching does not add lane-opening ability. Restore, fork, rewind, and model switches do not drop the
constraint. A run's tool set is fixed at start, and changing the policy or detaching never adds or removes schema.

### 4. Independent lifecycle for lead and lane

The lane root has no parent. The management relation is kept in a separate persistent record, not mixed into the subagent execution tree. Invariants:

- The lead's resume, stop, or end is not blocked by the lane's execution, questions, or unfinished ready reports.
- A lead Stop does not stop the lane implicitly. A batch stop, if offered, is a separate explicit operation.
- Live runs and pending admissions of a lane are not part of the lead's restore conflicts.
- A lane's unanswered questions are not part of the lead's direct-child finish gate.
- The lane keeps working after the lead ends.

The lead's own double-execution prevention, ownership, and unconfirmed side-effect checks are kept. The existence of a lane is never a reason to reject an operation.

### 5. Pass the brief as the first input

The brief is the lane's work specification. It is passed as the first user-role input, not as a system prompt. Its origin is stated as the agent's brief, and it is never promoted to the real user's request or execution
permission.

- Supplements (`lane_send`, up to 4 KiB) do not raise the brief revision and do not invalidate existing readiness or closing evidence. One body can go to up to 32 lanes. Each lane accepts or rejects independently, and a failure in one does not cancel the others.
- Full revision (`lane_revise_brief`) sends every field, not a patch. A change raises the brief revision by one. An identical revision is a no-op. A higher revision invalidates existing verification and close evidence.
- Supplements and revisions are appended at the end of the lane's conversation, for the cache contract. They state that the lead agent issued them.
- Only the current lead root may call these operations. A detached lane, the lane itself, a child run, or a former lead is rejected as `not_current_lead`.
- Acceptance is one immediate transaction: authorisation, compare-and-swap on the management and brief revisions, the brief update, storage of the full instruction text, a delivery reservation in the outbox, and the operation receipt. The full text is stored before the receipt. A retried operation ID returns the original result. A reused ID for a different request is rejected. Accepted text stays while the lane exists, even if the sending thread is deleted.
- Delivery follows the lane's sequence numbers and revisions. Instructions accepted before a detach or re-attach still reach the same lane. Instructions from a former lead after a detach are rejected by the authorisation and revision fences.
- A `Done` or `Error` lane is woken through the existing persistent wake guard, which can suppress repeated wakes. A lane that the user stopped holds its deliveries.
- A Ready report records the brief revision the lane has actually observed (its delivered revision), not the newest one. A Ready given before a revision was received counts as stale and cannot justify closing.

### 6. Structured report and ledger outside the conversation

Reports are structured, not free-form text. The authoritative state of each lane (existence, management relation, policy, and execution control) is kept in a ledger outside the conversation. The sidebar holds a projection of it. The `lane_list` tool returns the ledger's view. Title and similar GUI attributes stay with the host.

### 7. Reporting policy and question destination

Reports follow a policy (attached, summary, or detached). Questions from a lane carry: the responder (user or lead), the management revision and routing revision, the original requester
(run, thread, and root run), and the kind of answerer (human or agent). The answerer type is an extensible enumeration, because desktop and web answerers are to be distinguished later. A lane's
questions are not inherited by the lead's finish gate. The per-thread limit of 32 pending questions applies, and it is not used as a substitute for lane routing.

### 8. Delivery to a finished lead, wake, and runaway prevention

- A report or question that reaches a finished lead is held and delivered on wake. The persistent wake guard limits automatic wakes. Unlimited re-waking is not allowed.
- If the host cannot process a delivery (the run's thread is unknown, or another GUI owns the read-only thread), the host sends an explicit negative acknowledgement and releases the lease.
- The lane root to lead path uses a dedicated durable delivery ([ADR 0027](0027-restore-contract.md), section 5 and its addenda).

### 9. Completion claims, optional review, and closing

- A lane's Ready report records the referenced ready sequence, the artifact references and revision reported at Ready (not re-checked at close), the brief revision reported, and the management, request, and brief revisions at close.
- Closing is explicit. Ready and closing are different steps. Ready alone is not closure, and the lead decides whether to close, optionally after an independent review.
- Readiness of an unclosed Ready is shown as one of these states, for information only and never a barrier to closing: `no_evidence` (no fixed artifact revision and no independent review), `unreviewed`
  (fixed artifact revision, no review), `review_in_progress`, `review_rejected`, `review_incomplete` (the reviewer ended without a submission; this is not a rejection and verification can be
  chosen again), and `awaiting_close` (approved, not yet closed).
- Close is always offered. Verification is offered in states other than `review_in_progress` and `awaiting_close`.
- [ADR 0043](0043-pull-request-integration.md) defines fresh PR facts. In a lane, PR evidence is information with a status and caveats, not a mandatory gate.
- Human close and discard are explicit operations. Running stops, thread or worktree deletion, and detach are separate operations.

### 10. Sidebar and family

- Attached and summary lanes are nested under the lead, ordered by most recent update. A lane has no individual pin or archive. Its effective archive state comes from the family's archive or its own explicit close, and closing never spreads to the lead or to sibling lanes.
- Detached lanes are top-level independent threads with their own pin and archive. A detached thread can be pinned or archived freely. A detach starts it unpinned and unarchived, without the lead's family state.
- A detach keeps the thread ID, conversation, and goal, and changes only display position and family membership. The immutable creator is kept separate from the current display and management parent. Thread search and child listings use the effective archive state.
- Re-attachment is a user action only: dragging the detached lane onto a root Orchestrator outside the lane in the sidebar. A lead cannot re-attach a lane on its own. A lane that is pinned or archived cannot be re-attached until the user unpins or unarchives it.
- Old sidebar saves do not revive management relations.

### 11. Monitoring and the attention list

Monitoring is done by the runtime from events and persistent state, not by a resident LLM. It distinguishes: no report, real work stalled, waiting for a question or external fault, and failed resume after restart. Long tool
runs, waits for an answer, user Stop, and checks paused under the goal ([ADR 0028](0028-thread-goals-and-completion-checks.md)) are not treated as faults. A summary lane is monitored from its internal state,
and report frequency alone is not a stall. Nudges are de-duplicated per stall episode. A nudge grants no permission and is appended at the end. The cross-lane list shows unresolved questions, blocked and failed lanes, resume failures, and unclosed Ready
items. Ordinary working updates are not warnings. Detached questions and faults are handled like ordinary thread events, and do not return to the lead's notices or to the lane close queue.

### 12. Choosing delegate, lane, or handoff

| means | when |
|---|---|
| delegate | one role completes the work, the lead receives the result directly, and the lead can decide acceptance |
| lane_open | cross-role coordination (planning, implementation, review), independent artifacts such as PRs, long work, or expected direct user dialogue |
| escalate, now handoff | a root Worker has finished its own run and passes the work to an Orchestrator |

Rule of thumb: whatever would have gone to a nested Orchestrator by delegate becomes a lane. A nested Orchestrator delegate is not an option.

### 13. Resource limits and NoProgress

- Lane roots have no time, turn, token, or tool-call limit. Usage is measured. Unlimited is an explicit value in the runtime type, so an unset limit cannot be mistaken for unlimited. Runaway diagnostics (NoProgress and identical-call detection) still apply.
- The lead (a normal root Orchestrator) keeps its default budget. Normal children are not made unlimited.
- A lane is not a child run, so opening one must still record a spawn credit. Credit is given once per successful new start. A failed creation, an idempotent retry, or a reload gives none. Child and lane starts under the same management subject share one credit sequence, so alternating them does not evade the limit.
- Credit is restored only when the model first observes a terminal result. A repeated fetch, a heartbeat, or a new sequence alone does not restore it. Detach is not treated as observation.
- The initial credit is 20. Beyond that the rule is a diagnosis: further starts do not reset NoProgress. It is not a limit on the number of lanes, and no fixed cap on concurrent lanes is set.
- Uncollected lane progress (completed work left unread while new lanes keep being opened) is diagnosed separately. A lane is uncollected when it is under the current lead, its latest report is a Ready or Failed under the current revisions, and the model has not yet seen it. Once the threshold of 100 is reached, only further lane opening is paused temporarily. Retries of existing intents and the running, collection, and answering of existing lanes continue. Detached, closed, and discarded lanes are excluded. A new input or a change in revisions can return a closed lane to the candidate set. A generation number keeps re-entries distinct.
  - The threshold of 100 was chosen by measurement. In a runaway case both 100 and 20 pause correctly. In a wide fan-out of thirty lanes, a threshold of 20 wrongly paused once, while 100 did not. The user chose to keep 100.
  - A known limit: a crash between saving an intent and saving its count leaves the count unrepaired, which delays the pause.
  - Pauses and restore stops are diagnosed and reported once per episode, not repeated.
  - A diagnostic command shows stored and current values, related diagnostics, wake guards, stalls, and recovery.

### 14. Workspace

The system does not force workspace separation between lanes ([ADR 0031](0031-remove-isolated-workspaces.md)). Branch and worktree declarations can be compared in a list, and actual separation is left to the agent's worktree practice. A declaration is not a reservation, an exclusion, or a grant of permission.

### 15. Persistence, restore, and detach

- A normal `lane_open` does not transfer the lead's goal or ownership. The lane gets its own ownership. Order: validate the brief, persist the creation intent with the lane ID and start seed, acquire ownership and admission, start the lane root, project to the GUI. Retried creation is idempotent, and a crash before the GUI save does not lose the lane. A failed save never reports success.
- Recovery of unstarted lanes and binding of the lane root's command channel are part of the GUI start path. They move to the core when the core becomes single-process ([ADR 0045](0045-single-core-and-client-protocol.md)).
- The existing thread data is not moved wholesale to SQL. The lane's existence, management relations, policy, and execution control are authoritative in the ledger. The sidebar holds a projection.
- Switching attached and summary does not recreate the run.
- Detach changes the management revision and performs one management transition: ends the lead's management rights, invalidates unsent reports and wakes, moves unanswered questions to the user, invalidates in-progress verification and the close state, moves the lane to the top level or an independent family, and removes it from the lane watchers and the close queue. Late answers or closes from a former lead are rejected. Sent conversation is not altered.
- Re-attachment is by user action only, the same as above. Re-attach also updates the management revision. Conflicting stale saves and simultaneous detach and attach are resolved by revision.

### 16. Integration with escalation

Recommended public names: `lane_open` (the Orchestrator opens a lane and continues itself) and `handoff_to_lane` (a root Worker moves its work to a detached Orchestrator thread and ends). Both use the same start and save foundation, but only the handoff
carries the goal, the unanswered questions, and the continuation data. The recipient is a top-level detached thread from the start, so the original Worker keeps no closing duty. If preparation fails, the original Worker is not ended. The work
transfer is called handoff, which is distinct from a sandbox escalation. The escalation review is not reused or renamed for lane verification.

### 17. Cache and old runs

- System prompt, tool schemas and their order, model and settings, and the cache affinity key stay stable within a run ([ADR 0003](0003-cache-first-context-engine.md)).
- Reports, answers, nudges, and policy changes are appended at the end. Detach does not change the schema; an operation that becomes unusable returns a state error.
- A report already sent is never summarised or replaced later. Only unsent items can be aggregated.
- No implicit history replacement is introduced outside compaction and role-chain switching.
- Old runs: a saved nested child Orchestrator run (with a role of Orchestrator and a parent) is rejected explicitly on restore, with a reason. A root Orchestrator restores as before under the new schema. A one-time prefix change at a version boundary is allowed. Old nested runs are not converted into lanes automatically. No compatibility layer or migration framework is added ([AGENTS.md](../../AGENTS.md) on pre-v1 compatibility).

## Alternatives

- Keep nested Orchestrator delegation: rejected, because it duplicates the coordination paths.
- Make a lane a child run: rejected, because it couples the lane to the parent's stop, restore, and completion gates.
- A dedicated resident lead role: rejected, because it conflicts with the requirement that the normal Orchestrator stays the coordinator.
- Sending a continuing summary of every conversation to the lead: rejected, because the context size would grow with execution.
- Treating Ready as completion: rejected, because completion claims cannot be separated from the lead's closing decision and the optional independent review.
- Closing detached lanes under lead management: rejected, because it contradicts the meaning of an independent thread.
- Simply raising the automatic-wake limit: rejected, because it does not separate normal long operation from runaway loops.
- Inheriting every lane question into the lead: rejected, because it misuses the question limit, the finish gate, and provenance.
- Introducing a fixed lane cap or a workspace lock first: rejected, because there was no measured need.

## Consequences

- The lead's context is separated from the detail of lane execution.
- The lead's end and resume are independent of its lanes.
- Monitoring shifts toward an attention-centred view.
- Three or more levels of run tree through Orchestrator delegation no longer arise. The root start, the ordinary two-level delegation, and the general save and restore structures are kept.
- Prompts, tests, and operating practice that assume nested Orchestrators must change.
- A durable outbox and the host's root restore round trip are required.
- A detached lane is not managed for closing by a lead; the user runs it like a normal thread.
- Family moves and conflicts between multiple GUIs must be handled.
- Workspace collisions and information loss from short reports are not fully prevented.

## Open questions and decisions

Decisions made by the user for Phase 3 (resolved):

| item | decision |
|---|---|
| re-attachment of a detached lane | user drags it onto a root Orchestrator outside the lane; a lead cannot re-attach it or drop it elsewhere; a pinned or archived lane is refused with a reason until unpinned or unarchived; the default policy after re-attachment is summary, changeable later |
| pin and archive while detached | free, as for normal threads; a fresh detach starts unpinned and unarchived |

Technical items to settle during implementation (recommended bounds):

| item | recommendation |
|---|---|
| management after fork or rewind | keep the scope in which lanes cannot be created; the ledger tracks one current root version; unsupported operations are rejected explicitly |
| stall and nudge thresholds | configurable, per episode, not a time limit on work |
| PR and CI evidence | keep the fresh definition of [ADR 0043](0043-pull-request-integration.md), used as information in lanes |
| scope of human close and discard | explicit close; stopping, deletion, and detach are separate |
| uncollected threshold | initial 100, measured against 20 (see section 13) |
| cursor retention | bounded snapshot retention with an explicit stale-cursor error; current permission checks are never skipped |
| move to a single-core setup | the core-side handling of unstarted-lane recovery, binding, and the wake and NACK processing, when the core is consolidated |
| timing of introduction | decided by the operator, after checking the state of the old runs |

## Validation and limits

- The phase plan was removed from the repository after implementation. Its history is in the git log.
