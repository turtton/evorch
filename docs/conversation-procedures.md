# Conversation plans and goals

`plan_read` and `plan_update` optionally manage the hierarchical plan and
progress for a user-facing conversation. They are published only to the
conversation's trusted root `Worker` or `Orchestrator` (no parent run,
`conversation: true`, `RunPurpose::General`), including when the conversation
has no goal. Delegated agents report their results to that root. The catalog
change from the retired todo tool is only the addition of `plan_read` /
`plan_update` and the removal of `todo_write`; the effective tool catalog does
not change after a run starts or across a same-build restart.

## Retired `todo_write` and legacy Todo data

`todo_write` is retired and absent from every tool catalog. Legacy Todo data
(`ThreadTodoUpdated` events and `lane_handoffs.todo_json`, dropped in migration
v67) is never converted into a conversation plan and is excluded from state
restoration, GUI projection, and handoff input. Remaining `ThreadTodoUpdated`
rows are neither decoded nor deleted in bulk at startup; bounded thread
retention reclaims them physically over time.

Historical `todo_write` calls in saved transcripts are never re-executed or
regenerated. Any new invocation of `todo_write` leaves state unchanged and
returns the fixed error:
`` `todo_write` has been retired. Use `plan_read` and `plan_update` for the current plan. Old Todo data is not carried over, and this call makes no change. ``

## Reading and updating a plan (`plan_read` / `plan_update`)

A plan is a bounded tree of tasks (up to `PLAN_MAX_NODES = 128` nodes, maximum
depth `PLAN_MAX_DEPTH = 8` with top-level tasks at depth 1, and
`PLAN_MAX_BYTES = 128 KiB` of total serialized task details). Each task's
serialized detail is capped at `14 KiB` (`PLAN_NODE_DETAIL_MAX_BYTES`) so a
single-task read always fits within the `16 KiB` tool result cap
(`PLAN_TOOL_RESULT_MAX_BYTES`). Field byte caps are `title <= 256`,
`description <= 4096`, `result <= 4096`, `blocker <= 2048`, and
`client_ref <= 64`. Task text is data, not instructions, acceptance criteria,
or execution permission.

Only leaf tasks hold a status (`pending`, `in_progress`, `completed`,
`blocked`, or runtime-only `interrupted`). Parent tasks hold no status of their
own; their progress is derived from their children using relative sibling
weights (`weight` integer in `1..=100`, progress in parts per million). A leaf
that gains its first child loses its status; a parent that loses its last child
must be given an explicit leaf status in the same batch.

`plan_read` selects one view:

- `view: "tree"` (`cursor`, `limit` default 50, `1..=100`, page capped at
  `12 KiB`) returns `plan_id`, `revision`, `progress`, a lightweight page of
  `nodes`, and `next_cursor`. If the plan changes while paging, the old cursor
  is rejected with `stale_cursor`.
- `view: "task"` (`task_id`) returns `plan_id`, `revision`, and the full `node`
  detail (`title`, `description`, `result`, `blocker`, `weight`, `status`,
  `progress_ppm`).

`plan_update` takes `expected_revision` (`0` before a plan exists, otherwise
the latest `revision` from `plan_read` or `plan_update`) and `operations` (`1`
to `32` operations, `PLAN_MAX_OPERATIONS`), applying the batch atomically:

- `add`: `{op: "add", client_ref, title, parent?, position?, description?, weight?, status?}`.
  Runtime assigns a monotonic `<plan_id>:<number>` ID that is never reused even
  after `clear`. Subsequent operations in the same batch reference the new task
  with `{"ref": client_ref}`; existing tasks use `{"id": task_id}`.
- `update`: `{op: "update", task, title?, description?, result?, blocker?, weight?, status?}`
  updates at least one field on an existing task (and can move an `interrupted`
  leaf back to any model-writable status).
- `move`: `{op: "move", task, parent?, position?}` repositions a task without
  creating a cycle or exceeding depth 8.
- `remove`: `{op: "remove", task}` removes the task and its subtree.
- `clear`: `{op: "clear"}` removes all tasks; it must be the only operation in
  the batch. Change history and the monotonic task counter are retained.

A stale `expected_revision`, unknown field, invalid reference, or limit
violation rejects the entire batch without changing state; the model must
re-read before retrying. A batch whose resulting tree is identical to the
starting tree is a no-op (`changed: false`) that neither increments `revision`
nor emits an event. Every effective change increments `revision` by 1 and
records a history entry.

## `interrupted` reconciliation and ownership

`interrupted` is runtime-only: model batches that name it are refused. It means
work was in progress when the root's work period ended before completion was
recorded, not task failure or a stopped child lane. Reconciliation
(`reconcile_root_plan` / `reconcile_finished_turn`) transitions all current
`in_progress` leaves to `interrupted` (exempt from the 32-operation model batch
cap), except the leaves the runtime keeps in step with a live source (see
"Leaves that follow a delegated run"), and leaves other statuses intact.

Reconciliation runs at a completed turn with no unanswered blocking question
(including restoration of a saved completed turn), and on natural termination,
accepted finish, Stop, Cancel, error, or panic. It does not run for a
blocking-question wait, refused finish, tool or child wait, compaction, model
switch, lane notification receipt or ACK, or successful escalation (ownership
handoff). If reconciliation fails, the plan is left unchanged and a
`CONVERSATION_PLAN_RECONCILE_FAILED` warning diagnostic is emitted without
altering how the run ends.

Each thread's current trusted root owns and reconciles only its own plan. Plans,
their trees, notes and progress are never copied between threads, and a child's
or a lane's plan is not merged into its parent's. The one thing that crosses a
thread is the observable state of a source the parent keeps a leaf for, below.

## Leaves that follow a delegated run

`delegate` takes an optional top-level `plan_task_id`. When supplied, it must
name an open leaf of the caller's own plan that no run already follows; when
omitted, the plan is unchanged: no leaf or link is created. A named ID that is
not a task of the caller's plan, has subtasks, is completed, or is taken is
refused before any child starts, with one message for all of those reasons that
names no plan text. Only a conversation's root has a plan to follow; any other
caller delegates as before and is refused a named leaf.

The link (`conversation_plan_links`) holds identities only: no plan text, brief
or report. The child never receives the leaf ID, the plan or the fact of the
link in its prompt, its config or its result, and nothing a child writes selects
a leaf or a state. The runtime sets the leaf's state from what the parent can
observe of the child (the phase and status `run_output` shows), in one
revision per change (cause `runtime_link`), once a change is committed and
before any notification:

| Parent observes | Leaf |
| --- | --- |
| admission pending | `pending` |
| child running, or waiting on a tool or input | `in_progress` |
| the child's blocking question is unanswered (the parent's `wait` shows `needs_user_input`) | `blocked`, back to `in_progress` once answered |
| child completed, or an interactive child finished a turn (`turn_completed`) | `completed` |
| child failed, or its admission was refused | `blocked` |
| child stopped, cancelled, or its admission cancelled | `interrupted` |

`completed` means the delegated work turn returned, not that a Reviewer accepted
it or a pull request succeeded; a message that restarts an interactive child
moves the leaf back to `in_progress`. The error text of a failed child is never
copied, so `blocked` here is "needs the parent's attention", not a diagnosis.
On the plan row the `blocked` count therefore includes failed delegations, and
it counts leaves needing attention rather than failures alone. Notifying the
parent, ACKs, spawn credit, goals, wakes and finish decisions are not affected.

The model keeps the plan: titles, notes, weights and moves never change the
link, and setting the status to the value it already has keeps it. Changing a
leaf's status to a different value with `plan_update`, turning it into a parent,
removing it or clearing the plan ends the tracking in the same transaction; an
ended link is kept so a late notice or a retried delegation cannot bring it
back. A plan that moves to another thread (a handoff) takes no link along. A
notice that sets the state a leaf already has adds no revision and no event.
If the process restarts while a child was running and the child is not
restored, the leaf is interrupted at the end of the root's next turn. A saved
child that a message brings back to run is followed again from its state then,
without a new delegation. A leaf that already shows the child's last state
(`completed`) is kept until then.

## Leaves that follow a lane

`lane_open` takes an optional top-level `plan_task_id`. When supplied, it
follows the same named-ID rules as `delegate`: an open, unfollowed leaf of the
caller's own plan. When omitted, it creates a top-level leaf titled with the
brief's `objective` collapsed to one line (at most 256 bytes; `lane <id>` when
that is empty or cannot be stored). A named ID that cannot be taken is refused before anything exists: no lane intent, no root run
and no plan change. An omitted ID never stops a lane: when the leaf cannot be
added the lane still starts and a `CONVERSATION_PLAN_LINK_FAILED` warning says
it is untracked. The ID is never part of the brief, the lane's prompt, its
config or `lane_open`'s result, and a lane's root never sees its lead's plan. A
detached lane has no lead to follow it: it gets no leaf and no link, and a
named ID with a detached brief is refused before anything is created.

The leaf follows the lane as its lead sees it in the ledger. The state is
computed by storage in the transaction that writes the leaf, from the current
facts only, so a late, repeated or reordered notice cannot leave an older
state behind. A report counts only while it belongs to the lane's current
brief and management revision.

| The lane's lead sees | Leaf |
| --- | --- |
| created, root not started | `pending` |
| started, or the current report is `working` (or there is none yet) | `in_progress` |
| the current report is `waiting` or `blocked` | `blocked` |
| the current report is `ready`, not yet closed | `blocked`: the lead has to collect and close it |
| the current report is `failed` | `blocked` |
| closed by the lead or a human (`LeadClosed`, `HumanClosed`), also before the root started | `completed` |
| discarded, also before the root started | `interrupted` |
| the start was stopped or cancelled by the operator | `interrupted` |
| the current root was stopped (the durable Stop of the lane's thread names its current root and generation), until the user explicitly resumes it | `interrupted`, back to what the facts say after the resume |
| the execution of the current root ended by a confirmed cancel (its resume intent is retired as cancelled; a crash is a failure and shows as `failed`) | `interrupted` until the same run is resumed as a new execution, then what the lane's current report and close say (the failure report the cancel left is `blocked`) |
| detached, or handed to another lead | `interrupted`, a `completed` leaf included, and the tracking ends in the same revision |

`blocked` therefore covers a lane that waits on something and a lane whose
work is done but not yet collected; the lead's next step in both is its own.
A close that already stands is not news (`AlreadyClosed` changes nothing). A
later input or brief revision that clears the close, or a new report, moves
the leaf back to what the facts say then (a `ready` of an older brief no
longer counts). With the `summary` policy intermediate reports (`waiting`, `blocked`) are
neither notified automatically nor projected into the plan, so the leaf stays
`in_progress` until the closing report; `lane_list` still returns the latest
report on request, and the leaf adds no second channel for what the policy
keeps out. A Stop or cancel request alone changes nothing; the leaf follows the
Stop that was persisted and the cancel that was confirmed by the root's
execution ending. A cancel belongs to that execution: a resumed run is a new
execution, and a late final state of the old one never takes the leaf back.
The lead is told of a cancel as before (a harness failure report); the leaf is
not a second channel. The text of a report or an error is never copied into
`result` or `blocker`.

The same ownership rules as for delegations apply: titles and notes are the
parent's, a status change to a different value, a parent node, removal or
clear ends the tracking, and an ended link stays so that a late notice or a
retry of the same `lane_open` creation key cannot bring it back. A retry finds
the same lane and the same leaf: the lane, its leaf and the link are written in
one storage transaction, so a crash or fault leaves both or neither, and a
link that exists (ended or not) is never made again. A lane whose management
relation has changed since it was opened (a detach, a reattach) gets no leaf
from a retry. Detaching a lane ends the tracking, completed leaf included;
reattaching it is a new management relation and does not bring the old link
back, and no new leaf is made for it. The leaf ID is stored in the plan and the
link only: not in the lane record, its start seed, a management receipt or any
result a lead or a lane receives. Notifying
the lead, ACKs, spawn credit, goals, wakes and finish decisions are not
affected, and nothing changes the system prompt, tools or sent history.

## History tools do not replay plan input or output

A plan is read only with `plan_read`, by the root that owns it. The four tools
that replay saved conversation history (`history_read`, `thread_read`,
`thread_grep` and `thread_search`) never return the input or output of
`plan_read` or `plan_update`, whoever calls them. That covers every caller:
the owning root, its children, a lane root of the same project and that lane's
children, and every way of reaching a record: hits, hit counts, snippets,
`around` refs and their neighbours, continuation cursors and the existing
search index. A `ToolResult` whose tool name cannot be determined from its
call (no matching call, or one call ID used by two different tools) is treated
the same way, because it may be plan output. A `delegate` or `lane_open` call is not hidden: its
prompt, brief and every other field stay readable at their old refs. Only its top-level
`plan_task_id`, which is an ID of the caller's plan, is left out, and the refusal
result of a named ID that the plan could not take is treated as plan output. A
`plan_task_id` written inside the prompt or another object is the caller's own
text and stays. An `ask_user` call follows the same rule for its `refs`: a
`plan_task` element, any element with a `task_id` or without another known kind,
and a `refs` value that is not an array are left out; its questions and its other
refs stay readable, and the refusal result of a `plan_task` ref is treated as plan
output. The check is made when history is
read, not by who owns the plan, so an owning root also cannot get its plan back
through these tools; it calls `plan_read`.

- `history_read` keeps the record, so counts and offsets are unchanged, and
  replaces its `content` with `{"type":"omitted","reason":"conversation_plan_io"}`.
  A `content_offset` taken from the earlier, longer content of such a record is
  no longer valid; read the record again from offset `0`.
- `thread_read`, `thread_grep` and `thread_search` leave the block out. Message
  ordinals and block indexes of the other blocks do not change, so existing refs
  keep pointing at the same records. A search still reads the hidden blocks
  within its scan budget, so a continuation cursor makes progress through them.
- The field is dropped from a copy of the call, never from the stored one:
  `thread_read` and `history_read` do it when they read the saved message, and
  the search index does it before the call's text is cut to its size limit
  (4096 bytes), so no half-read JSON is ever searched for the key. A `delegate` or `lane_open`
  call is therefore one ordinary block, with its position, call ID and prompt,
  found by what it says and read in full through its ref. The index rows are a
  derived copy: raising the extractor version (now 4) makes every row of the
  earlier version count as not current, so it adds no hit, count or snippet,
  until the writer extracts the run again from the unchanged saved messages.
  Saved messages, their revisions and provenance, and existing guarded refs are
  not touched.
- Nothing stored changes: the saved messages, the history already sent to the
  provider (including earlier `plan_read` results), the user-facing transcript,
  working notes, ordinary conversation text, text a parent shared on purpose in
  a brief or delegation prompt, and the results of other tools stay as they
  were.

Known remainder: this does not remove plan content that was copied before this
rule into another record, such as a working note, a brief, an assistant
message or a tool result of another tool. Those records are ordinary
conversation and stay readable. Plan content a root itself writes into such
records later is not filtered either; only the plan tools' own input and output
are.

## Durability and one-time switch notice

The plan is durable conversation state. Restart, compaction, and escalation
preserve its latest contents (including an explicit `clear` and its history);
handoff preserves the thread's `plan_id`, while a fork derives a new `plan_id`.
Restoring a thread loads projection data without granting an old run write
authority. Reconciled changes reach the model through `plan_read` or the
one-time switch notice below, never by rewriting previously sent provider input,
interleaving with an unfinished tool-result sequence, or creating an extra
provider request or wake.

Only conversations saved before the switch (a saved `RunRestoreDescriptor`
without `plan_notice`) and fork/rewind seeds start with `PlanNotice::Pending`.
Conversations started after the switch start with `PlanNotice::Done` and keep
their first provider request unchanged. When `PlanNotice::Pending` is active on
a trusted conversation root, at a completed tool-round boundary right before the
next provider request that is needed anyway, the runtime appends a one-time
`[runtime conversation plan state]` user notice stating that the retired todo
tool and its lists were not carried over, followed by either `"No plan exists
yet for this conversation."` or the current `revision`, task count, and leaf
status counts, and marks `plan_notice` as `Done`.

If the restored run is crossing a verified planned tool-schema handoff boundary
whose boundary request has not yet received its first response
(`boundary_pending` or consumed restart-tools boundary evidence), `plan_notice`
is persisted as `PlanNotice::Deferred` so the schema-boundary request and any
interrupted retry of it stay notice-free. Once that boundary request receives a
response, `PlanNotice::Deferred` transitions to `PlanNotice::Pending` for the
next ordinary boundary.

## Independence from goals

A plan is working memory: it does not enforce continued work, restart stopped
agents, run a review, or complete a goal. Ordinary research, editing, or
verification does not require either mechanism. A goal is appropriate when the
user's request clearly calls for continued work until an outcome is reached and
checked against evidence. Goals retain their own acceptance criteria, checks,
and optional review.

## GUI progress band and `ConversationPlan` panel

The composer uses one shared inset band above the input (below any queued
follow-up rows). A goal occupies the band's summary row when present, and the
conversation plan occupies the progress row (`PlanBand`) directly below it;
either row can appear alone. Goal details expand inline within the band's
bounded scroll area, and goal review / check-pause controls stay on the goal
row; Stop in the composer controls agent execution.

The plan row in the composer band is read-only and displays the server's
`PlanProgress` without client-side recomputation: overall status icon, weighted
progress bar, completion percentage, completed leaf count
(`completed/leaf_count`), any nonzero `blocked` or `interrupted` leaf counts,
and an `Open plan` button on the right (`"Not planned"` with the button
disabled before any plan exists; `"Plan cleared"` with the button enabled when
all tasks were cleared so history remains reachable). Stored `in_progress` is
not an animation or proof that a stopped agent is still running.

Pressing `Open plan` focuses or opens the on-demand, read-only
`ConversationPlan` panel (`conversation-plan-main`). The panel shows:

- A top summary bar with weighted status shares, completion percentage and leaf
  count, a five-status weight legend (`Completed`, `In progress`,
  `Interrupted`, `Pending`, `Blocked`), and `r<revision> · HH:MM · <run_id>`
  metadata.
- The hierarchical task tree (indented by depth, status icon, parent mini
  progress bar and completion share, and sibling weight).
- The selected task's detail (`title`, highlighted `blocker`, `description`,
  and `result`) together with paged change history (`Added`, `Updated`,
  `Moved`, `Removed`, `Cleared`, local timestamp, and cause / source run). When
  a plan has been cleared, the panel shows the `"Plan cleared"` notice and its
  paged history.
