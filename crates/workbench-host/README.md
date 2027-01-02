# workbench-host read side (ADR 0045 P3)

CommandHost::handle_query serves every protocol Query. Registered ProjectDirectory
entries define the visible project set (StaticProjects supports enumeration).
GetCoreStatus is deliberately minimal; activity is derived from visible runs.
Saved context metadata and deferred event readers are used, not eager context/body
hydration. GUI and HTTP/SSE transport integration are separate work.

## Snapshot and stream

CommandHost::projection() exposes subscribe_with_snapshot, snapshot_page and
unsubscribe. The projection mutex covers the models refresh, high-water selection, frozen
snapshot creation, replay selection and subscriber registration. Updates arriving
during that boundary are projected once after it, with a greater cursor. Replay
uses the same cursor/envelope payload as original delivery, with a new subscription
ID. IDs increase throughout the host lifetime, never reused across connections.
A resumed stream advertises its accepted after cursor as high_water. An expired,
future or foreign-epoch cursor yields a new snapshot and terminal ResyncRequired;
control events also advance sequence so clients cannot discard them as duplicates.

The core bus and the singleton sandbox approval registry wake the models refresh,
which runs on a blocking thread. StorageHandle's weak commit observer wakes only the
committed-message reader after append_event / fenced append success, independently
of bus-vs-writer scheduling: an event append writes no row the models read. Every
models refresh also wakes that reader. It publishes MessageCommitted asynchronously,
reading on a read-only connection of its own and taking the projection mutex only
to publish, so the hello, queries and lane reads never wait behind it.
Projection::refresh reads both before it returns. MessageCommitted is read only
from committed event rows and Delivered human receipts (assistant completions/finish,
user task prompts/followups and tool output; message parts assemble in order).
Raw deltas are not published. The projection separately publishes coalesced
`ComposingChanged` previews of the response being written, unmodified: they are
held only in memory (the replay buffer), never enter committed history, a
snapshot, storage or a checkpoint. One preview per run replaces everything shown
at once: the reply text and the reasoning (each the most recent part, up to the
inline message limit; the reasoning says when its beginning is gone) and up to 4
tool calls still receiving arguments (name, bytes received, the last 2 KiB).
Each part is taken over by its own successor: the committed reply or reasoning,
the executing card or the committed row of the call with the same call id. The
rule is on `ConversationEvent::ComposingChanged`, and the host applies it to what
it believes is shown under the lock that publishes the event.
Other read models are compared with their last published DTOs. Host bus **and**
approval notification lag invalidate the epoch and terminate all old streams;
there is no silent lag recovery. Deletion (a thread, run, question, approval or
receipt that vanishes, or a thread that moves project) also invalidates old
snapshots/replay/queued DTOs. Query reads refresh the models first, so a
persisted tombstone is honored even before its bus notification is processed.

A question whose target changes (Lead -> User, User -> Lead, Lead A -> B) still
exists, so it does not change the epoch: the new value goes out as an ordinary
`QuestionChanged` to every scope that sees it (`All`, the requester's thread,
the new lead's thread, and the projects of those threads). Only the thread and
project scopes that saw the old value and no longer see the new one lose it,
decided by the difference of the two audiences, not by the kind of target. In
the same locked boundary as the refresh and the publish, those scopes (and only
they) have their subscriptions ended with `ResyncRequired(CursorTooOld)` (the
cursor keeps the epoch and advances the sequence), their frozen cuts expired,
and the replay entry of the change records them so that a cursor from before it,
the terminal's included, falls back to a snapshot instead of resuming. The record
is evicted with its entry. Every other cut is read to the end and catches up with
the events after its high-water. A true removal in the same refresh takes
precedence and invalidates everything.

Every epoch change is logged once by `workbench_host::projection` (INFO, `event="epoch_changed"`) with a
fixed reason (`BusLagged`, `ApprovalLagged`, `RefreshFailed`, `BodiesRewritten`,
`BodiesFailed`, `Removed`, `Explicit`) and counts only; a scoped revocation is
`event="scope_revoked"` and no epoch change. See docs/dev/single-core-integration.md.

Default bounds: replay 4096 events / 8 MiB, each subscriber 256 / 1 MiB, at most
1024 registered subscribers. A reserved terminal slot replaces an overflowing
queue with ResyncRequired(SlowSubscriber), then the stream ends. Shutdown and
unsubscribe similarly deliver a final SubscriptionClosed. Snapshot storage holds
four snapshots of at most 8 MiB each for five minutes; continuation uses
ReadSnapshot (or snapshot_page), not a fresh live query. Larger snapshots fail
Busy. Pages contain at most 200 items and
768 KiB of encoded item data (headroom below the protocol's 1 MiB frame).
Opaque server-side page cursors bind query + revision; live collection changes
require restarting pagination. History cursors instead freeze their durable event
high-water, allowing later appended event messages without invalidating that history.
Receipt or retention changes to the frozen prefix revoke the cursor with Conflict.

## Bodies, approvals and questions

Small committed content is inline; large inline bodies and stored blob tokens are
represented by host-local opaque BodyIds. Body references are bounded to 4096
entries and 8 MiB retained inline text. ReadBody loads only the requested source,
checks tombstones, masks secrets before slicing and returns UTF-8-safe chunks of
4..65536 bytes. Expired handles return NotFound; restart the history query. No
storage path or content hash becomes a public body identifier.

ListApprovals enumerates registry pending pages and retains observed terminal
decisions. It never substitutes summary text for an authorization decision.
CommandHost::full_approval_input requires the original ID, registry epoch and
revision, human provenance and the same thread ownership gate as the decision.
DecideToolApproval uses that registry's resolve CAS; first decision wins. Ingress
supplies actor and surface, not the browser payload. Projection epoch invalidation
does not rewrite registry approval IDs or their authoritative epoch.

Questions use ADR 0044's hydrated requester/routing/management records and surface
User or Lead targets. Lead scopes receive routed question events too. Same-host
answers retain ingress provenance. A legacy/externally saved host answer whose
surface is unknown has answered_by omitted, not a fabricated Desktop actor; known
agent origins retain their run identity. Answer-request receipts and provenance
are hidden after the immutable requester run/thread is tombstoned. No migration
or runtime execution/prompt changes are introduced.

## Committed transcript sources

ReadCommittedHistory and MessageCommitted share one canonical per-run fold.
A run's transcript is built from that run's committed rows alone (completed
messages, finish results, message parts, task prompts and tool completions, in
event ID order) and its own Delivered receipts. It emits completed/assembled assistant messages, nonempty finish results (unless
identical to that run's last assistant message), task prompts, delivered human
input receipts and tool outputs. Initial instructions are linked to the earliest
accepted human receipt ID in each run by acceptance_seq (all statuses): only a
Delivered initial receipt preceding that run's first task prompt suppresses the
prompt. Repeated descriptors of that initial task are deduplicated; changed
later instructions and distinct submissions of identical text remain visible.
Human inputs merge per run: a Delivered input of run R goes ahead of R's first
committed row whose wall clock is at or after its acceptance timestamp, inputs
with equal timestamps in prompt ID order; inputs no committed row has reached yet
follow R's last message. Rows of other runs and non-committed rows of R (deltas,
progress, diagnostics) never move an input, so ReadCommittedHistory of one thread
or run and the stream over every run assign the same indices by construction.

An input accepted while tool calls of R were running goes behind them instead.
Tool rows are written at completion, so the rule above would put the message
ahead of the call it was sent during. The calls running just ahead of the input's
row are the ToolStarted rows not yet completed; the input follows the last of them
to complete. A call started later neither delays nor moves it. A call still
running when R's model answers (a message, reasoning or finish row) never
completes and is ignored. While one of those calls has not completed, the input
stays where the rule above puts it, but never ahead of an input accepted before
it. An input with no running call, a missing or unreadable ToolStarted, or a
completion at the last representable event ID keeps the position above. The
stream, ReadCommittedHistory's indexed route and its legacy route apply the same
rule, so one cut gives one numbering.

When wall clocks do not decrease in event ID order this equals the earlier global
merge and GUI history replay; under cross-run clock skew indices can differ from
what an older core published, which is harmless across a restart because the
epoch changes and clients resync. A page spanning several runs orders messages by
the committed row that emitted them, or that their input was merged ahead of;
trailing inputs come last by acceptance timestamp and prompt ID. Only an
unreadable committed row of a listed run fails the fold, not an unreadable delta
or other non-committed row.
Accepted, withdrawn, dropped and unknown receipts are not themselves committed
messages; a Delivered receipt is sufficient without persisting its notification.
The storage descriptor API leaves texts over 16 KiB in SQLite for ReadBody,
using SQLite's metadata-only octet_length for the byte count. Query paging and
projection refresh never resolve deferred bodies, including initial inputs.
Finish deduplication compares available segment digests/ref descriptors only.
Like GUI BodyText segment equality, multipart refs and a single whole-body ref
are incomparable and remain separate messages, without loading either body.
Missing/corrupt page-external blobs therefore cannot prevent reading an earlier
page. The feature-gated storage read meter tests zero full-body calls/bytes on
both history pages and subscription refresh, with an explicit ReadBody positive
control.

A late delivery or retention can change an already published message prefix.
The host verifies each run's previous prefix digest (a SHA-256 chain over the
published messages) and never silently renumbers indices. A run that was folded
again only because a delivery receipt changed, and whose published count did not
shrink, is renumbered in its own thread: the host publishes
HistoryInvalidated{thread} ahead of the pass's new rows (those committed after the
run's previous fold), keeping the epoch and every subscription, and clients read
that thread's history again. Every other change (retention, a lost anchor, a
shrunk count, a digest mismatch without a receipt change, an unreadable row, an
unknown thread) advances the stream epoch and requests resync.
Normal append-only messages retain their indices.

Placing inputs behind running calls can change a published prefix. Usually the
message is only appended, or, when it was published while the call ran, moves once
with HistoryInvalidated: a run whose published input may still move is folded
again when rows of it arrive. Rows are saved through a queue, and receipts are
read after the pass's high water, so a delivery can be seen before the rows that
preceded it. A pass can then invalidate the thread or request resync, at most once
and only when it sees new committed rows of the run or a change of its delivered
inputs; a pass that sees neither publishes nothing, and the numbering converges on
what ReadCommittedHistory returns. Parallel calls whose completions are seen in
separate passes move a waiting input once per pass.
The first read, which runs right after the first models refresh and before its
caller continues, reads no event rows: it takes the newest committed row of a
live run as the cut and records every listed run's receipt headers as of the
cut. Everything up to the cut is history and never published. A run stays
unfolded (Cold) until a committed row of it arrives after the cut, or its
receipt headers differ from that baseline. It is then folded from its own rows up
to the cut with the baseline inputs, which gives the count and prefix digest it
had there without emitting anything, and continues from that fold, so its first
message after boot has the index ReadCommittedHistory gave it. Folding it again
with a late delivery placed in its history publishes HistoryInvalidated for its
thread, as above. From then on
the projection keeps the run's fold state, published count and prefix digest,
not historical full bodies.
A later refresh reads only the committed rows after the newest of a few recent
committed rows (anchors, the cut first) that is still stored unchanged: while it
is, every row written since has a larger ID, even when SQLite reuses the ID of a
deleted tail row, and rows a run has already folded are skipped. If every anchor
is gone, the projection cuts again, leaving every run Cold, and requests resync.
Receipt headers (never their texts) are compared on every refresh: a folded run
whose merged inputs changed (a late delivery, a status change or a different
initial receipt) is folded again from its own rows, and only inputs no committed
row has reached yet have their texts read. A run that joins after the cut is
folded from its first row and all of its messages are published. A raw deletion or payload rewrite of a committed row
older than the anchors is not detected by the stream; no online path does this,
and ReadCommittedHistory cursors still fail with Conflict.

The protocol currently lacks structured transcript variants for compaction
cards, tool call/status cards, artifact cards, reasoning and peer-addressed agent
messages. These are not disguised as human/assistant dialogue. Compaction and
agent-message transcript projection, including sender/recipient and checkpoint
metadata, remains a follow-up; run/delegation phase metadata still uses RunChanged.

## HTTP-friendly query additions

- `GetApprovalInput` / `QueryReply::ApprovalInput`: read complete canonical JSON
  (or the empty string for no input), secret-masked **before** UTF-8 slicing.
  Every request binds `approval_id + core_epoch + approval_revision` and checks
  the singleton registry again, using the same tombstone/ownership gate as the
  desktop helper. Inputs are at most 1 MiB and chunks 4..=65,536 bytes; offset 0
  starts a read, `next_offset` continues, EOF returns empty text/no next offset.
  A wrong epoch/revision returns `StaleEpoch` / `StaleRevision`; approved,
  denied, expired or cancelled entries return `AlreadyResolved`. No input-body
  capability survives resolution. As with other host queries, the transport is
  responsible for authenticating its human reader before calling handle_query.
  `ApprovalView.summary_truncated` describes registry/projection bounding;
  `input_bytes` counts original serialized input bytes before redaction,
  whereas the chunk's `total_bytes` describes the secret-masked representation.
  If masking expands that representation past 1 MiB, return LimitExceeded
  rather than silently truncating the complete input.
- `ReadSnapshot` / `QueryReply::Snapshot`: `snapshot_id + page` addresses
  the frozen cut after a subscription/connection closes. Every reply returns the
  same ID and original `high_water`, not the current live cursor. Continue with
  `page.next_cursor`, buffering later SSE events until all pages are applied.
  Retention is at most four snapshots (8 MiB each), with a five-minute absolute
  TTL, lazily pruned on snapshot creation/read. Reading does not renew the TTL.
  Count eviction, age expiry, epoch invalidation and revoked/mismatched cursors
  return `ResyncRequired`; acquire a new snapshot rather than mixing cuts.
- `ReadCommittedHistory.direction` defaults to `forward` when omitted.
  `backward` without a cursor reads the latest page; its next cursor reads the
  preceding page. Each page remains chronological (oldest first), ready to
  prepend unchanged. Cursors bind the direction, thread/run membership, frozen
  committed event cut and retained deferred descriptors. Neither direction
  resolves deferred bodies before returning pages; only explicit ReadBody does.
- Entity `Revision` values are **equality tokens**, not counters. Project,
  thread, run and receipt revisions may be content hashes: a smaller value is
  not an older state. Order updates using `EventCursor.core_epoch + sequence`.

Payload examples (wire u64 values are decimal strings):

```json
{"type":"get_approval_input","payload":{"approval_id":"approval-1","core_epoch":"7","approval_revision":"1","offset":"0","max_bytes":65536}}
{"type":"approval_input","payload":{"approval_id":"approval-1","core_epoch":"7","approval_revision":"1","offset":"0","text":"null","total_bytes":"4"}}
{"type":"read_snapshot","payload":{"snapshot_id":"snapshot-1","page":{"cursor":"opaque-next","limit":50}}}
{"type":"snapshot","payload":{"snapshot_id":"snapshot-1","high_water":{"core_epoch":"7","sequence":"40"},"page":{"items":[],"snapshot_revision":"40"}}}
{"type":"read_committed_history","payload":{"thread":"thread-1","direction":"backward","page":{"limit":25}}}
{"id":"approval-1","core_epoch":"7","revision":"1","thread":"thread-1","run":"run-1","tool_name":"shell","summary":"null","summary_truncated":false,"input_bytes":"4","state":"pending"}
```

## PR08-1: conversation bootstrap

- Negotiate `conversation.v1`. The single new top-level command is
  `Conversation`; its operations resolve an already registered absolute project
  root, create an execution with client-generated thread/submission IDs, prepare
  a legacy thread, upload an image, and discard an unused image. Project lookup
  never adds settings or asserts trust. Existing `SendChat` / `ContinueChat`
  remain the common continuation/queue path.
- The former `PrepareExistingThread` flow was deliberately narrower than general
  recovery: the persisted project root had to match a currently approved host
  sidebar declaration, and the old owner had to be Released with its IPC endpoint
  demonstrably offline before the ADR 0024 claim. ADR 0045 removed that
  cross-process owner/claim mechanism. Live/uncertain/stale owners were not
  forcibly acquired. Tombstones were checked before and after preparation.
  Preparation bound the saved root; actual resume used the runtime's canonical
  restore through SendChat/ContinueChat. This was not PR05 checkpoint recovery.
- Uploads accept base64 bytes, never paths. PNG/JPEG/GIF/WebP must decode, match
  their MIME, fit 4096x4096 / 64 MiB decode limits and 512 KiB base64 per upload.
  Opaque IDs are scoped to project/thread and the core epoch. The bounded pending
  table holds at most 32 images / 8 MiB base64; explicitly discard unused IDs.
  Sent images enter the existing durable runtime input path; clients retain
  unsent bytes and re-upload after an epoch change. No streaming body is added.
- `Delegation::Direct` uses the thread’s own Orchestrator. `Reference` is unsupported.
- Keep one ClientConfig across reconnects: it preserves both request numbering
  and the logical receipt session. OutcomeUnknown requires GetCommandReceipt;
  Unknown is not proof that a command never ran (bounded receipts/core restart),
  so do not automatically resend. No disconnect means StopRun.
- PR08-2 wires the GUI adapter/cache; PR08s may namespace the existing top-level
  protocol. PR09–16 still own settings and other management surfaces; PR17 should
  reuse these bootstrap/attachment operations rather than reading client files.

## Read areas: diagnostics, memory, improvement, evaluation (PR 13)

`diagnostics`, `memory`, `improvement` and `evaluation` are served by the core
as **read-only** namespaces. Their update side (memory and improvement actions,
evaluation jobs) belongs to PR 14 and PR 17c and is not part of PR 13: the
namespaces name no command, so each advertises only `Capability::Queries` and no
new capability exists.

### Read operations

A read opens a database or a file, and a query handler runs under the host's
mutex and must not wait. So every read is an *operation* (ADR 0045):

1. The client names it with an `OperationId` and asks. The handler registers the
   operation and answers at once with its `OperationView` (`Pending`); the
   read runs on a blocking worker of an `AreaTasks` task. It opens the event
   database read-only (`Database::open_read_only`) and never holds the mutex. The one
   exception is a run's saved context (`get_run_context`, `get_context_message`): the runtime keeps no
   other reader of a run's messages, so it is read with `AgentRuntime::run_context_view`,
   which takes the runtime store's shared connection for the length of that read. It
   only reads, but it is not a separate read-only connection.
   The Context Preview (`get_context_preview`, `get_context_section`) is the other:
   it composes the base context in memory from the settings and files the runtime already
   holds, and opens the ledger read-only only to check that a named thread belongs to the
   previewed project.
2. When the operation settles, the area publishes `<area>_operation_changed`.
   The client asks the same request again under the same id; the core answers
   from the operation it kept, now `Ready` with the data (`ReadOutcome<T>`), or
   `Failed { code }` / `Cancelled { reason }`.
3. The same id with the same request joins; the same id with another request is a
   `Conflict`. `page` is not part of a request's identity: the next page of the
   same operation names the same id with the cursor the previous page returned.
4. The table keeps 64 operations per area. A full table of running operations
   refuses (`LimitExceeded`) before accepting; otherwise the oldest settled one is
   dropped. Nothing is persisted: after a restart the table is empty and the
   client asks again.
5. The task is a counted one entered through the host's producer gate. A planned
   restart waits for a running read and a paused gate holds a read back. A read that
   never started, or whose task ended without a result, settles as
   `Cancelled(Shutdown)` (a guard created when the task is spawned), so an
   accepted operation is never lost. A read holds no restart permit while it
   waits for anything a person does, because it never waits for a person.

Operation and event names are per area (`get_<area>_operation`,
`<area>_operation_changed`): the protocol requires every name to belong to one
namespace.

### What each namespace shows

| namespace | queries | notes |
| --- | --- | --- |
| diagnostics | `get_usage_summary`, `get_run_context`, `get_context_message`, `get_diagnostics_operation`, `get_thread_usage`, `get_run_usage`, `get_live_usage`, `list_usage_requests`, `get_usage_analysis` | usage totals carry an optional `filter` on `get_usage_summary` and `get_live_usage` (project, thread, provider, model, agent role, purpose; every set field must match, ids by value): the summary and the live minutes/today/month count only the matching rows by one host predicate, a project/provider/model/role/purpose narrows retained requests and rolled-up days alike, a thread (its runs, as scoped usage resolves them) counts retained requests of the last 90 local days only (`THREAD_USAGE_DAYS`) and what it leaves out is reported apart: rolled-up requests as `rolled_up_requests_excluded`, older retained detail as `older_requests_excluded`; an All time period begins at the oldest day of the ledger whatever the filter counts, the summary lists `facets` (the values the period holds, whatever the filter is, for the filter menu), quota windows are never filtered; `list_usage_requests` lists the retained requests of the period newest first, under the same filter plus an optional run and an All/Failed status, one page per operation (`PageRequest`: 50 rows by default, at most 200): the order is `(at_ms, request_id)` descending read in SQL, the next page asks the opaque `next_cursor` of the previous one (the core issues it bound to the question's conditions and keeps the last 256 in memory; another question or an unknown or forgotten cursor is `Conflict` and the client reads the first page again), every row carries its own usage totals with `current` priced as the summary prices it, its first-token time, speed and the context it reported with where that came from, rolled-up days are not listed, and requests recorded after the first page never shift or repeat a later page; `get_usage_analysis` (same period and filter) reads the same rows once and returns the usage by day, provider, model, project, thread, role and purpose, the daily cost of the leading models and a Project x Model matrix, all bounded (a dimension lists at most 64 groups, the ones that lead by either cost, and folds the rest into `omitted` / `omitted_totals`; `Unknown` and `Rolled up` are groups of their own and never part of the folded rest; every dimension adds up to `totals`, which is what the summary counts; the daily cost of the leading models covers the newest 120 listed days only, ranked over those days, from `model_days_from`; the thread dimension attributes retained detail of the last 90 local days to named threads and puts older detail under `Rolled up`, with or without a thread filter); the same answer carries the latency (`latency`, and a `ttft` list parallel to each listed dimension): nearest-rank p50 / p95 of the first-token time for the period, for each day, for each listed group, ranked over every retained request that observed one (rolled-up days keep no individual request, so they are not ranked and no percentile is ever an average of smaller ones), and the p95 of each week (from Monday) and each month the listed days fall in, as `latency.weeks` / `latency.months` (one entry per such week or month in ascending order, `null` when no retained request of it observed a first-token time, ranked over the retained requests of the listed days of that span together, so it is never derived from the daily percentiles), and a scatter of at most 2,000 `[ttft_ms, duration_ms]` points chosen by the hash of the request id (the same ledger always draws the same points, whatever the read order) with the number of requests that qualified; usage totals in micro-USD with unpriced tokens and unreported requests kept apart (the cost is a lower bound); the summary's totals also carry the first-token time as a sum and an observation count and the request duration as a sum (every usage read does) and `current`, the same requests at the prices in force when the read began: raw rows are priced as the recorder prices a request (tier by the request's own input size, speed by its service tier), rolled-up days at the standard base prices per token kind (an approximation, counted in `approx_cost_micro_usd` / `approx_requests`), a request with no price adds `unpriced_tokens` and one with a price for only some token kinds is a `partial_requests` lower bound; scoped and live usage leave `current` out; the ledger rows and the daily totals are read as one moment (the daily totals are read before and after the rows and the read is repeated if a roll-up changed them in between); a run's saved context as an overview (named by a `snapshot_ref`, the digest of the checkpoint's time and messages), token budget by role and one summary line per message (no message body; `get_context_message` reads one message's body apart: the core reads the checkpoint again, answers `Conflict` unless it still has the `snapshot_ref` asked for, and returns that one message's text, masked and cut to 64 KiB on a character boundary with its full size and whether it was cut, never an image payload or state replayed to the provider); scoped usage (ADR 0045 E4) aggregates ledger rows for a thread's runs at their recorded prices (`total` includes all runs, `conversation` only runs without a parent), and also returns usage for one run; a thread or run older than usage retention returns `incomplete`; `get_live_usage` reads the current month once (minute-resolution 180 buckets, today and month) under the period of the tab (`range`: a request counts only if its local day lies in it, on top of the windows; quota windows are not narrowed) and prices every total at the prices in force when the read began (`current`, as the summary does); quota windows are empty until the quota service exists; ledger commits and committed run state changes notify through coalesced `usage_changed` events (at most one per interval, with a bounded list of run IDs and no usage values; the event is a reason to read again, so a read after a state change may find the ledger unchanged); scoped usage also carries the wall time: `wall_ms`, the union of the running intervals of the thread's runs (a run: its own interval alone), read from the stored `AgentRunStateChanged` rows on every question (a lower bound while an old database's rows are not converted; not bound by usage retention), and `running`, set only when the runtime still holds an interval without a recorded end as running |
| memory | `list_memory`, `get_memory`, `get_memory_operation` | lessons of the project (the repository slug is resolved on the worker); search words are quoted literals; a lesson whose row cannot be read or whose id cannot be sent is left out of the list and counted in `unreadable_lessons`; revision = status rows + favorite changes; actions listed as `Allowed`/`Denied` with a `DenialReason` |
| improvement | `list_improvement`, `get_improvement`, `get_improvement_operation` | candidates, the settings switch (`enabled`), the draft by **file name only**; the revision is a digest of the fields an update or a new occurrence changes |
| evaluation | `list_evaluations`, `get_evaluation`, `get_evaluation_report`, `list_evaluation_trials`, `get_evaluation_trial`, `get_evaluation_transcript`, `get_evaluation_operation` | `Present` / `Missing` / `Problem` are three states; the inspector confines paths, follows no symbolic link and bounds reads; no host path reaches a reply; the Evaluator's launch monitor is wired, so a member the core launched is `Running` while its process is, and a group's `notice` is structured (`Delivered` with the thread of the run found / not recorded / unavailable, `HostStopped`, `NotDelivered`, `Unrecognized`) and read with `phase` and `notice_pending` in one step; a trial's conversation is read page by page (a cursor that never passes unsent text) from the trial's database without changing any file: through its side files while a writer may be there, as an immutable snapshot only when the writer is known gone (its `outcome.json`, its `evorch.db.closed` marker or a process end that was seen), and not at all (`Missing`, read again later) when neither holds; a running trial's tokens are the ledger's agent requests (no user simulation), up to a minute behind |

Every body is bounded (`BoundedText`, 64 KiB) and masked for secrets. A body that is only the
head of a longer file (an evaluation report, a candidate overlay) is read a little
short of the limit, and the unfinished word at its end is dropped before the rest is
masked and a cut marker is added: the head is cut at its last whitespace (none at all
keeps nothing), with no search range, because a credential holds no whitespace, so a
cut there never falls inside one and no fragment of a credential the read limit cut
through is left, however long it is (`bounded_head`). A list is a
`Page` cut by the host's `Pager`; a cursor is bound to its operation and snapshot.

### Client

`crates/gui/src/core_client/features/{diagnostics,memory,improvement,evaluation}.rs`
are read-only features that need `Capability::Queries`. They share
`features/diagnostics/read.rs` (the client side of an operation): a generation
guard drops the answer to an earlier ask (another project, a replaced connection),
a settling event asks again once, and a `Pending` reply never undoes a settled one.
Every available feature is stacked in one column, so an input a feature draws all the
time is on screen with every other feature's: the memory search and the run id of the
diagnostics screen sit in sections that are closed until asked for. The client does not
judge a run id; the core's refusal is shown under the input.
The older panes (`panes/memory.rs`, `self_improvement.rs`, `model/evaluations.rs`)
are untouched.

### Not in PR 13

- Update commands and their DTOs (PR 14 memory / improvement, PR 17c evaluation).
- A run's message bodies and the Context Preview were not carried by PR 13; only
  summaries were. They are now `get_context_message` and `get_context_preview` /
  `get_context_section`. The preview is composed by
  `AgentRuntime::preview_base_context_read_only`, which starts no run, calls no model,
  loads no catalog or credential and creates no directory, and a section's text is read
  apart, masked and cut to the reply bound, bound to the preview it was chosen from.
- The replay body of an evaluation member (only whether it exists); a trial's conversation is read through `get_evaluation_transcript`.
- After a core restart the launch monitor is empty, so a member the earlier core launched
  reads from its files and stays `Unverified`.
- Learning candidates (07b-2b, #613) are not shown; PR 13 adds no storage API.
- `secret_guard::SecretRedactor::redact_streaming` misses the opening of a word that
  follows `.`, `-` or `_`, so it cannot be relied on for a cut fragment. PR 13 does
  not use it (see `bounded_head`); the redactor itself is outside its scope and is a
  follow-up.
- The cache end-to-end scenarios are not extended: these reads send nothing to a
  provider and change no prompt prefix.
