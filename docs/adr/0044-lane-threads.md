# ADR 0044: Manage lanes as independent Orchestrator threads

## Status

Accepted (status confirmed 2027-01-02). The phased implementation recorded in the source reached Phase 4E. The text below keeps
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
- Delivery follows the lane's sequence numbers and revisions. A management change withdraws the lane's undelivered instructions (below). Instructions from a former lead after a detach are rejected by the authorisation and revision fences.
- A `Done` or `Error` lane is woken through the existing persistent wake guard, which can suppress repeated wakes. A lane that the user stopped holds its deliveries.
- A close withdraws the lane's undelivered instructions (user decision `qgroup-693f98e64ed6c48ed6e4ea13e8c4e95b` (b); lead decision Q3). In the transaction that records an explicit close, every instruction whose delivery is pending and not received becomes withdrawn: the lane never receives it, and it no longer holds back later instructions. A received instruction stays delivered. A supplement accepted while a close stands is stored and withdrawn in the same transaction; its result carries `withdrawn_by_close`, and a retry replays it. A changed brief revision lifts the close first and is delivered as usual; an unchanged one stores nothing and lifts no close. Where an instruction result carries a non-null `delivery`, it is observed when the result is made (queued, delivered or withdrawn), and a withdrawal says whether it came at acceptance or after it; a lane on a cluster core reports its operation's `status` instead. A report records the newest brief revision the lane received: a withdrawn revision is never counted as received, so after a withdrawal a Ready stays bound to the revision before it until a later revision is received. The lead learns the count from its own `lane_close` result, from the line under the Closed notice (a close record that cannot be read is flagged there as unreadable), or, for a lead on another core, from the cluster's closed notice and, for its own close, from the retried `lane_close` once the cluster answered. A delivery already claimed fails its check and is released by its NACK; leases are not touched. An archive-blocker maintenance close itself withdraws nothing.
- A management change withdraws the lane's undelivered instructions (user decisions Q-1 to Q-3 of PR2c-2; lead decisions I-1 to I-4). An unreceived instruction belongs to the lane of its instruction ledger entry, whatever lane, kind or destination its stored notice names. In the transaction of every change of the management revision (policy change, detach, reattach, move), each such instruction of the lane whose delivery is pending and not received is withdrawn; a change of another lane never touches it. A received one stays, and one whose notice the thread-deletion fence does not let this core update is left as it is and shown in the problem list; as before, such a notice still counts when a finished SDK lane root is judged for a wake. The change's result counts them (`withdrawn_instructions`): a person reads it in the management result, a lead in its tool result. The lane's lead after the change is told by an `instructions_withdrawn` notice in the same transaction, unless it made the change itself; a lead on another core is told through the cluster journal while its link is active. The former lead is not told. When there is no lead, or it cannot be told (its thread was deleted, its link ended, or the notice could not be written), the core keeps a withdrawal record that the lane's problem list shows while the record exists. A maintenance close itself still withdraws nothing: while it stands a finished SDK lane root is not woken, but an ordinary delivery or an explicit resume may still receive the lane's instructions; the next management change withdraws only what is still unreceived then.
- The first start of the build that introduced this withdrawal (storage migration v137) collected, once, the instructions left unreceived from before it: every queued instruction of a lane whose close stood, explicit or maintenance (`update_closed_lane`), and on other lanes each one accepted under an earlier management revision (`update_earlier_management`). Each collection is a withdrawal record; its lead is told once delivery starts, or the record says why it could not be.
- An `instructions_withdrawn` notice tells a lane's lead that undelivered instructions were withdrawn: `withdrawn_instructions` (how many), `cause` (`management_change`, `update_closed_lane` or `update_earlier_management`) and `change_revision` (the management revision the withdrawal came with). Its reference line is the whole notice. It is keyed by cause and change revision (a withdrawal at delivery also by the sequence number of the first instruction it withdrew), so two withdrawals are reported apart even after a management change restamps the first, and a retry adds nothing; it stays with the same lead across a change and is retired when the lead changes. Like a hand-over, it never wakes a finished lead, does not advance the wake guard and leaves nothing that restores a lead, on this core or, as a cluster notice, on the lead's core. A core that sends it assumes the receiving cores were updated first; no capability is negotiated.
- A Ready report records the brief revision the lane has actually observed (its delivered revision), not the newest one. A Ready given before a revision was received counts as stale and cannot justify closing.

### 6. Structured report and ledger outside the conversation

Reports are structured, not free-form text. The authoritative state of each lane (existence, management relation, policy, and execution control) is kept in a ledger outside the conversation. The sidebar holds a projection of it. The `lane_list` tool returns the ledger's view. Title and similar GUI attributes stay with the host.

### 7. Reporting policy and question destination

Reports follow a policy: attached, summary, or detached.

**Question destination and answer authority.** Each question from a lane records the responder (user or lead), the management revision and routing revision, the original requester (run, thread, and root run), and the kind of answerer (human or agent). The answerer kind is an extensible enumeration, because desktop and web answerers are to be distinguished later.

- A question asked by the lane root of an attached or summary lane goes first to its lead. Only questions the lead cannot resolve go to the user. A question from a child run inside such a lane is handled first by the lane root, and only the questions the lane root cannot resolve are forwarded to the lead. A question from a detached lane goes to the user.
- A question routed to the lead is not shown in the Questions pane or the answer UI, and the user cannot answer it, until the lead forwards it with `route_to_user`. Host answers to it are rejected by storage. Agent-facing reads (tool cards, tool results, generated previews, `thread_read`) may still show its text.
- A lane with no valid lead relation (detached, Unbound, or no lead) sends its questions to the user.
- A lead's answer right is checked against the current management relation, revision, and ownership. An agent answer is not a real user's execution permission.
- The original requester keeps ownership of the question. The lead does not bind it to its own `user_question_links`, which are an inheritance record and not an inbox. A separate lane-question routing record stores the question ID, the managing lead, the management revision, and the delivery state. The lead reads these through a paginated list. A lead's own questions and lane-originated questions are not mixed in `user_answers` or the finish gate.
- A question is one `ask_user` group. Answer, `route_to_user`, and forward act on the whole group.
- The lead does not recreate a question when the user must decide. The answer destination of the original question switches to the user.

**Transitions of existing questions.** A question already routed to the lead stays with the lead through a change between attached and summary. When a lead's lane becomes detached, the question falls back to the user, the routing revision increases by one, and the lead's notice is obsolete. A question already routed to the user stays with the user in every transition. A change from detached to managed, or from Unbound to Bound, does not pull a question back to a lead; only newly created questions follow the new policy.

**Pending-question limit.** Storage limits **unanswered questions per requester** to 32 (counted by creating run and inheritance links); answering a question frees its slot. This is not a limit across a lead's subtree or a lane, and there is no global unanswered cap (the earlier cap of 1024 was removed). When a requester is at the limit, creating a question fails explicitly, and accepted questions are never deleted. The lane records a bounded `question_capacity_blocked` diagnostic that the GUI shows. No automatic retry loop is used.

**Intervention.** When the user talks directly to an attached or summary lane, the input is delivered to that lane, and a short intervention notice with a reference goes to the lead. The body is not copied to the lead as a real user request. Interventions in a detached lane are not reported to the lead.

The summary policy changes how often reports are sent, not how questions are handled: summary questions follow the attached delivery and wake rules. The summary policy reduces only routine report frequency; a Ready or Failed report is still sent at the end of the lane.

### 8. Delivery to a finished lead, wake, and runaway prevention

**Delivery and wake.**

| Notice to the lead | Lead running or waiting | Lead finished normally |
|---|---|---|
| Question from attached or summary lane | Delivered at the turn boundary | Woken and delivered |
| Failed | Delivered | Woken and delivered |
| Ready | Delivered | Woken and delivered |
| Milestones such as working | Delivered by policy | Held for the next turn; does not wake on its own |
| Intervention notice | Delivered within bounds | Mostly held |

- A lead that the user explicitly stopped is not woken automatically. Its notices are held in a durable outbox. Missing ownership, a restore failure, or runaway suppression is never a reason to lose a notice.
- A detached lane sends nothing to its former lead.
- The lane root to lead path uses a dedicated durable delivery ([ADR 0027](0027-restore-contract.md), section 5 and its addenda).

**Separate wake path.** Important notices from lanes do not consume the cumulative `AUTO_WAKE_LIMIT = 20` of `take_auto_wake`. That existing path and its limit are unchanged for ordinary subagents, and the existing per-child budget for ordinary delegation questions is described in [ADR 0042's supplement](0042-event-driven-waits.md#supplement-question-notices-from-ordinary-delegation-and-waking-the-parent). The reason is that many normal lane completions or questions in one session can exceed 20 wakes without user input, and that is not runaway behaviour. Raising the existing cap was rejected.

Mechanisms for this path (Phase 1c):
1. **Durable outbox.** An accepted important notice is stored before anything else happens.
2. **Semantic de-duplication.** The key is built from the lane, the management revision, the event kind, and the question ID, artifact revision, or failure episode. A higher report sequence or a re-send of the same state is not a new event.
3. **Single-flight wake per lead.** Undelivered notices are grouped per lane and event kind into one wake request, so the same lead is not restored twice. A large set of question bodies is not injected at once. The lead receives a short report and a reference and count to the durable inbox.
4. **No-progress guard, not a cumulative count.** Causal wake round trips that make no progress are tracked per source lane. The initial value is 20 consecutive no-progress wake batches. This is not a total cap on the conversation. The reset signals are limited to: (a) real user input to the lead or the target lane (equivalent to `reset_auto_wakes`); (b) an artifact revision change accompanying a Ready or Failed; (c) an explicit user resume. Creating a new question ID is not progress, which stops question-answer-question loops. Notice ACKs, heartbeats, report sequence increases, state ping-pong, and agent-to-agent replies do not reset the count.
5. **Suppression per source lane.** A loop in one lane does not stop new Ready or question notices from other lanes.
6. **Durable hold on suppression.** Suppressed notices remain in the outbox. The GUI shows the reason, the source lane, and a resume action. They are re-evaluated on a manual resume or real progress. An explicit user Stop is not released without a manual action.

**Claim, ACK, and crash recovery.** Issuing a wake request does not mean delivery.
- The runtime claims a batch and sets a claim lease.
- The host rechecks Stop, ownership, and generation, and restores the root.
- The receiving side accepts each notice with its stable ID as durable input.
- The result is ACKed.
- If the host cannot process the batch (for example the run's thread is unknown, or the thread is a read-only thread owned by another GUI), it sends an explicit NACK and releases the lease.
- Unacknowledged or released batches are re-driven when (a) thread ownership is acquired, (b) the runtime starts and scans for unacknowledged batches, or (c) the user sends input to that thread.

A crash before or after restore or ACK does not lose a notice, and the same notice ID is never added to the conversation twice. The provider prefix already sent does not change.

**Single-core consideration (Phase 1c constraint).** If the single-core model replacing ADR 0024's ownership is adopted, the wake, root restore, and ACK round trip, and the NACK for threads owned by another GUI, all complete inside the core. Until that is decided, GUI-side wake work (`frame.rs`, `actions.rs`, `restoration.rs`) stays minimal, at the level of an entry point callable from the core. The runtime and storage parts (durable outbox, de-duplication, receipt records, and the no-progress guard) are implemented and verified first.

### 9. Completion claims, optional review, and closing

- A lane's Ready report records the referenced ready sequence, the artifact references and revision reported at Ready (not re-checked at close), the brief revision reported, and the management, request, and brief revisions at close.
- Closing is explicit. Ready and closing are different steps. Ready alone is not closure, and the lead decides whether to close, optionally after an independent review. Close is a management decision by the lead (or a human) recorded in the ledger. It is not a system guarantee that artifacts are immutable or of good quality.
- Readiness of an unclosed Ready is shown as one of these states, for information only and never a barrier to closing: `no_evidence` (no fixed artifact revision and no independent review), `unreviewed` (fixed artifact revision, no review), `review_in_progress`, `review_rejected`, `review_incomplete` (the reviewer ended without a submission; this is not a rejection and verification can be chosen again), and `awaiting_close` (approved, not yet closed). Close is always offered. Verification is offered in states other than `review_in_progress` and `awaiting_close`.
- [ADR 0043](0043-pull-request-integration.md) defines fresh PR facts. In a lane, PR evidence is information with a status and caveats, not a mandatory gate.
- Human close and discard are explicit operations. Running stops, thread or worktree deletion, and detach are separate operations.

**Why close is a lead decision.** Enforcing that the commit hash, a clean checkout, fresh PR facts, and an independent Reviewer's approval all hold at close blocked real lanes from closing. The checks broke when `main` moved, the worktree was dirty or deleted, or many threads ran in parallel (`thread-mma4g2qa`, `thread-mbjqn30f`, `thread-x4awbhy9`). So the system does not guarantee immutability at close. Close is returned to the lead, and verification and observation results are attached as supporting information.

**Required conditions for `lane_close`** (management correctness only). A close is rejected unless all five hold:
1. The caller is the current lead root. The dispatcher-derived execution identity is checked against `threads.root_run_id` inside the close transaction.
2. The lane is attached or summary.
3. The management, request, and brief revisions match.
4. The Ready is the latest, and it is current for the current brief. A Ready made for an older brief is rejected as `stale_brief`, not as a warning.
5. The lane is not detached. Detach ends the management relation; it is not a close.

Artifact revision presence or match, a clean checkout, fresh PR facts, and the Reviewer's approval or normal exit do **not** block a close. `lane_close` does not call Git, GitHub, hash checks, or Reviewer runs, and does not re-observe anything.

**Information attached to a close record.** Each close record (`lane_closes`) has a kind (`lead_closed`, `human_closed`, or `discarded`; a `verified_closed` kind is not created) and, for reference only:
- **Ready reference and revisions:** the `ready_seq`, the `artifact_refs` and `artifact_revision` as reported at Ready (not re-checked at close), the `report_brief_revision`, and the `management_revision`, `request_revision` (as `closed_revision`), and `brief_revision` at close.
- **PR context (`pr_context`):** the PR state the ledger held at close (`not_linked`, `no_snapshot`, `last_fetch_failed`, or `available` with evidence). This is read from the ledger only, with no external fetch and no gate, and is attached even when review is omitted.
- **Review state (`review`, optional):** if the lane's `verification_ref` is given, its derived state (`pending`, `submitted`, `completed`, or `incomplete`), `verdict`, result reference and digest, `targets_this_ready`, `pr_evidence`, and the observation `caveats` at start. `artifact_rechecked_at_close` is always `false`. Any state from the same lane may be attached; a different lane or an unknown ID is rejected.
- **`closed_by` provenance (immutable):** for the lead, the authorising thread and root run; for a human, the surface and client that the host authenticated. These come from runtime or host provenance, never from tool arguments or message text.
- **Note (`note`):** the lead's or human's reason, required, up to 2 KiB.
- **Withdrawn instructions (`withdrawn_instructions`):** how many undelivered instructions this close withdrew (§5); absent on closes recorded before it was counted and on maintenance closes.

`close_id` is derived from `(lane, kind, management_revision, request_revision, ready_seq)`. Re-sending the same arguments returns the same `close_id` and `already_closed`, and adds no row and no notice; the first close record remains. A new input to the lane, a new Report, or a brief or management change lifts the current close and advances `request_revision`. An old-argument retry is rejected with `stale_request` and returns the current revision.

**What does not lift a close.** A standing close, a human close included, is never undone by a recovery or terminal path (#1842, #1919, #1920, #1921). There are two exceptions to the rule above:
- *Recovery and failure diagnostics.* A Failed Harness report with reason `restore_failed`, `chat_resume_required`, `activated_claim_requires_chat_resume`, `setup_required` or `runtime_failed` is still recorded and visible, without lifting the close or advancing `request_revision`. These reports are diagnostics, not new work. A recovery diagnostic is also not work progress; a `runtime_failed` report still counts as terminal progress, as before.
- *Input that predates the close.* When a delivery notice for the lane's own thread (an Answer or Intervention, for example) is accepted after a successful restore, it lifts the close only if the notice was created after the close was made. A notice that was already pending at the close time is replayed input, not new input, and leaves the close standing. This is a lead decision, open to the user's override.

New real user input to the lane, a new report from the lane, and a brief or management change keep lifting the close as before.

A newly effective explicit close takes effect in two steps. At once, it stops the lane's own PR monitoring and auto-fix (pending notices are cancelled) and holds the lane's user reminders; undelivered agent reminders are cancelled as before, and the lane's undelivered instructions are withdrawn (§5). After the grace period `closed_lane_archive_after_days` (default 1 day, `0` never archives because of a close; independent of `auto_archive_after_days`), the retention coordinator archives the lane and its sidebar descendants, and their PR monitoring stops at that point. The grace period starts at the close (`lanes.explicit_close_at_ns`) and is cleared by anything that lifts the close; the sweep decides at most one lane per tick, oldest first, and records the decision time (`lanes.close_archived_at_ns`), while `lane_closes` stays immutable. Closes recorded before this change and bulk maintenance closes keep their previous behavior. When a close is lifted during the grace period the lane's PR link returns to monitoring at the next replan (the scheduler rechecks while it sees a held link); auto-fix is not re-enabled automatically. Temporary scratch and attachments are collected only after confirming they are not in use. Collection that was scheduled by a close is not run after the close is lifted; the scratch grace period counts from the archive decision. The final decision to collect relies on the core's writer fence. Under the [storage maintenance contract](../storage-maintenance.md), a write that does not hold the writer lease is not covered by the guarantee.

**`lane_verify` (optional aid).**
- `lane_verify` is an optional decision aid. Recommending a fixed reference on Ready (a full commit SHA, a PR URL, or the SHA-256 of a single regular file of up to 64 MiB) is not mandatory.
- Independent judgement of the spec and quality is done by the Reviewer ([ADR 0035](0035-advisor-consultation-boundary.md), [ADR 0040](0040-advisor-stuck-point-triggers.md)). CI success or Advisor advice does not replace acceptance, and a review's execution or approval does not decide whether a close is allowed. Lanes without a PR (investigation, design, or documentation) are supported.
- If an artifact observation or PR facts fail or do not match, the Reviewer still starts, and the limits of the observation are recorded as `caveats` and given to the Reviewer.
- The Reviewer's submission (`submit_lane_verification`) is checked against the number of acceptance criteria in the brief at start. If the lane moves ahead while the review runs, the result is not discarded.
- If the Reviewer ends with anything other than `Done` (failed or cancelled), or with `Done` but no submission, the verification becomes `Incomplete`, distinct from a `Rejected` verdict. An operator Stop is not converted this way, because it can be resumed. If the run fails before the result is written back, the attention and close-attachment state is derived from the Reviewer's own run record (`run_contexts.terminal_phase`), so it does not stay "running".

### 10. Sidebar and family

- Attached and summary lanes are nested under the lead, ordered by most recent update. A lane has no individual pin or archive. Its effective archive state comes from the family's archive or its own explicit close once the grace period has ended, and closing never spreads to the lead or to sibling lanes.
- Detached lanes are top-level independent threads with their own pin and archive. A detached thread can be pinned or archived freely. A detach starts it unpinned and unarchived, without the lead's family state.
- Addendum (2026-12-29): a lane created by handoff (§16) that has no lead is listed under the thread it was handed off from. This is display only: it remains a detached lane with its own family, pin and archive, no stored record names that thread as its parent, and nothing is reported to it. It keeps its own Pin, Archive and Restore controls there. Archiving the source thread does not archive the lane, which is then listed at the top level while the two are in different sections, as it also is when the source is not listed. Once a lead manages it, it is listed under the lead; after a detach it returns under the source. A `lane_open` lane that is detached stays top-level.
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
- The lead (a normal root Orchestrator) keeps its default budget. Normal children are not made unlimited. Addendum (2026-12-22, #1995): the default budget no longer has an elapsed-time cap. When `[budget].max_elapsed_secs` is set, it still caps normal roots and their children, including evaluation replay runs. Lane roots stay uncapped. In graph recovery, the members of a lane root's graph receive the lane-scope budget (no quantity caps, built-in diagnostic thresholds), so children restored that way are not capped either; this is existing behavior. The tool-call cap, runaway diagnostics and `[eval.budget]` are unchanged.
- A lane is not a child run, so opening one must still record a spawn credit. Credit is given once per successful new start. A failed creation, an idempotent retry, or a reload gives none. Child and lane starts under the same management subject share one credit sequence, so alternating them does not evade the limit.
- Credit is restored only when the model first observes a terminal result. A repeated fetch, a heartbeat, or a new sequence alone does not restore it. Detach is not treated as observation.
- The initial credit is 20. Beyond that the rule is a diagnosis: further starts do not reset NoProgress. It is not a limit on the number of lanes, and no fixed cap on concurrent lanes is set.
- **Uncollected-lane diagnosis** (separate from spawn credit). Completed work left unread while new lanes keep being opened is diagnosed separately.
  - A lane is *uncollected* when it is under the current lead, its latest report is a Ready or Failed under the current brief and management revisions, and the model has not yet seen that result.
  - The count is taken from the lane-opening intents made while the uncollected set is non-empty. Each intent identity is counted once. When the count reaches the threshold of 100, further `lane_open` calls are paused temporarily. The threshold counts intents in one continuous creation period; it is neither a total lane count nor a cap on concurrent lanes. Retries of existing intents and the running, collection, and answering of existing lanes continue.
  - Once the model sees a lane's result, that lane alone leaves the uncollected set. The continuous creation period ends when the set is empty. A lead's `lane_close` counts as collection of the Ready `seq` it names. Detach, close, and discard remove a lane from the set. A new input, a new report, or a revision change can return a closed lane to the candidate set. A generation number (`uncollected_cohort_generation`) makes a re-entry a separate episode, and its diagnosis is recorded as a separate occurrence.
  - Running count and elapsed time alone do not pause creation. Activity in another lane (completion, report sequence, heartbeat, normal tools) does not reset the set or the count.
  - The threshold of 100 was chosen by measurement (PR #579). In a runaway case both 100 and 20 pause correctly. In a wide fan-out of thirty lanes, a threshold of 20 wrongly paused once, while 100 did not. The user chose to keep 100 (question-0b6fc2c6). Changing the default to 20 needs the user's further confirmation.
  - A known limit: a crash between saving an intent and saving its count leaves the count unrepaired, which delays the pause (one case in the test scenario, PR #564).
  - Pauses and restore stops are diagnosed and reported once per episode, not repeated.

### 14. Workspace

The system does not force workspace separation between lanes ([ADR 0031](0031-remove-isolated-workspaces.md)). Branch and worktree declarations can be compared in a list, and actual separation is left to the agent's worktree practice. A declaration is not a reservation, an exclusion, or a grant of permission.

### 15. Persistence, restore, and detach

- A normal `lane_open` does not transfer the lead's goal or ownership. The lane gets its own ownership. Order: validate the brief, persist the creation intent with the lane ID and start seed, acquire ownership and admission, start the lane root, project to the GUI. Retried creation is idempotent, and a crash before the GUI save does not lose the lane. A failed save never reports success.
- Recovery of unstarted lanes and binding of the lane root's command channel are part of the GUI start path. They move to the core when the core becomes single-process ([ADR 0045](0045-single-core-and-client-protocol.md)).
- The existing thread data is not moved wholesale to SQL. The lane's existence, management relations, policy, and execution control are authoritative in the ledger. The sidebar holds a projection.
- Switching attached and summary does not recreate the run.
- Detach changes the management revision and performs one management transition: ends the lead's management rights, invalidates unsent reports and wakes, moves unanswered questions to the user, invalidates in-progress verification and the close state, moves the lane to the top level or an independent family, and removes it from the lane watchers and the close queue. Late answers or closes from a former lead are rejected. Sent conversation is not altered.
- Re-attachment is by user action only, the same as above. Re-attach also updates the management revision. Conflicting stale saves and simultaneous detach and attach are resolved by revision.
- The Lanes tab of a thread lists the lane notices of the lanes it leads or is, and those addressed to it, while the current checks find one of these problems: in every state (waiting, acknowledged, retired, withdrawn), a notice this build cannot read, does not know the kind of, or cannot match to its row or instruction ledger entry; and, while waiting, a notice that belongs to an earlier management revision, whose receipt id is held by another notice, or whose receipt cannot be proven. Each shows its lane, kind and instruction number only when they are safe to show, never a notice or thread id or any content, and whether it is the oldest pending instruction of its lane with more pending after it. A notice of a deleted sender is listed only when it is an answer or an instruction, or is in a live lane's instruction ledger. Listing reads only: it changes no delivery, no wake and no receipt, and stores no marker (user decision qgroup-196c3055f68320bfa9bde55023dc04f8, S-3). It also lists the lane's withdrawal records (§5), whatever their notice state, while they exist.
- Delivery does not let a lane notice it cannot use hold back the others (user decisions `question-ab71c1d374ec9994b9406e75c13f6856-0` (Q-β1 (c)) and `qgroup-3a0c63d86d2287423a2cd1f7f7528d02` (Q-β2 (1), Q-β3 (1)); lead decision `question-a4e2ad30b3673ba04679a378c834fc70-0` (U-1 (b))). A notice is an instruction only when the instruction ledger holds it, never by its stored kind. A notice that carries a receipt marker is never claimed again (a proven receipt is acknowledged by the existing repair, an unproven one is kept as it is), and a notice whose receipt id another notice holds is not claimed, so neither can fail the batch of the others. Only a claim that has passed its destination's Stop, binding and lease checks changes anything, within its own transaction; no claim is started only to do so. Such a claim first settles the queue of the lane whose thread it serves: from the oldest queued instruction in ledger order, it withdraws each one this build cannot read, know or match, each readable one of an earlier management revision, and each one whose receipt id another notice holds (that notice keeps its marker), at most one page per claim. The first instruction that passes these checks, if reached within one more, is the only instruction the claim may deliver; otherwise the lane's instructions wait for the next claim. The claim then retires every other unreceived notice addressed to its thread that this build cannot read, does not know the kind of, or cannot match to its row, whatever its management revision or kind and whether or not it could be delivered, without changing its payload. Only then does it select what to deliver, under the existing revision and wake rules, so a withdrawn or retired notice never lets a claim wake a finished root. A correctly restamped instruction keeps the existing wake rules. An instruction that the tombstone fence forbids updating is left unchanged and is passed over by delivery, but it still counts as the lane's oldest queued instruction for the wake of a finished lane root, which it refuses unless it came from the current lead under the current management revision. The problem list shows an instruction under its ledger lane, to that lane's thread and its current lead while that thread exists, whatever its stored columns name; it shows it to no other thread and names no deleted thread or lane. The inbox returns only notices that match their stored row, and the scan for destinations with pending notices passes over a destination it cannot read without hiding the later ones. A management change is refused as `lane_records_unreadable`, and nothing is repaired, when a pending notice of the lane other than an unreceived instruction (§5) has stored columns it cannot decode or when it must carry a lane-addressed notice it cannot read or match to the new management revision. An instruction withdrawn because this build cannot read, know or match it stays listed as withdrawn; a readable one withdrawn for its revision or its held receipt id is not listed. A listed one stays listed while its row exists. An instruction a delivery withdraws because this build cannot read, know or match it, because it belongs to an earlier management revision, or because another notice holds its receipt ID is reported to the lead the same way, with cause update_earlier_management; each such withdrawal is reported apart. That cause is exact only for an earlier revision; for the other two it is an approximation: neither the notice nor the withdrawal record says which reason applied, and one notice may cover instructions withdrawn for different reasons. When the lane's management revision cannot be read, the delivery still withdraws, and neither a notice nor a withdrawal record is written; the lane is then listed as unreadable. When only the lane's lead cannot be read, a withdrawal record is kept.

### 16. Integration with escalation

Recommended public names: `lane_open` (the Orchestrator opens a lane and continues itself) and `handoff_to_lane` (a root Worker moves its work to a detached Orchestrator thread and ends). Both use the same start and save foundation, but only the handoff
carries the goal, the unanswered questions, and the continuation data. The recipient is an independent detached thread from the start, so the original Worker keeps no closing duty; the sidebar lists it under the source thread for display only (§10). If preparation fails, the original Worker is not ended. The work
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
