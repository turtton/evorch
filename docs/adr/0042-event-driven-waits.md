# ADR 0042: Make shell poll and Orchestrator wait return only when an event occurs

## Status

Accepted (2026-10-27). The limit on waiting time of poll and wait is removed, and a call returns only when an event occurs. The `return_on: "output"`
option of poll is kept, and waiting time does not count against the execution-time budget.

Addendum (2026-12-04, #1396): the time a `shell start` spends waiting for its result is also excluded from the execution-time budget.

## Context

Measurements on 2026-10-27 (read-only, from the GUI store) showed the following:

- For Orchestrators, `wait` was the most frequent tool. Most `wait` calls returned because a new message arrived in the inbox, which forced a `wait` followed
  by an `inbox` call each time. Calls that returned on timeout were frequent too.
- Repeating a long `wait` with identical arguments triggered the identical-tool-call stop. The `wait` and `inbox` calls did not count as progress, so a stream of child
  messages could hit the no-progress limit of the Orchestrator.
- A pending question that the child had asked, even one that did not need an answer, made `wait` return immediately every time (level-triggered). A reproduction called the
  model eleven times in a fraction of a second before the identical-call stop.
- For Workers, most shell `poll` calls used a one-second yield. A build that was still running after one second was polled again many times. A minute-long default still
  meant one turn per minute for long builds. Waiting time also counted against the two-hour execution limit, and some Workers stopped at that limit.
- No long wait had ended in a provider timeout. The first request after a long wait may find the prompt cache expired. Some providers keep the cache for 30 to 60 minutes,
  and others lose it after five minutes. The current ten-minute cycle loses it the same way, so removing the limit adds no cost to the cache.

## Decision

### Shell poll

- `poll` ignores `yield_ms` and has no waiting limit. It returns when the job ends, when the host receives input, or when the parent sends a message. New output alone does
  not return it.
- When it returns because of input or a message, the job keeps running. The reply includes the latest output (tail first) and the reason for the return.
- With `return_on: "output"`, `poll` also returns on output, for interactive prompts.
- The time a poll waits is excluded from `max_elapsed`. The time `start` waits for a child result (with `yield_ms` or the automatic ten-second wait) is excluded too. A `yield_ms: 0`
  start returns at once, so it excludes nothing.
- To avoid leaving a command that never finishes, a shell started by the model has a default `timeout_ms` of one hour. Direct calls have no default limit. Since waiting time is
  excluded from `max_elapsed`, a hung command is stopped by this `timeout_ms`. A single `start` may wait at most thirty minutes, and each `poll` is bounded by `max_wait_ms`.

### Orchestrator wait

- `wait` has no waiting limit. It returns when the target ends (following its mode), when a child asks a question the caller has not been told about, when an agent sends a message,
  on user input, or on the caller's cancel.
- The caller's question state records which questions it has been told about. A question already reported by `wait` or `subagent_questions` does not trigger the next `wait`
  (edge-triggered).
- Messages that end a `wait` are returned in the result, so no `inbox` round trip is needed. Automatic completion notices stay in the inbox. A synchronous `delegate` still returns
  the child's result, with `inbox_ready` as the only signal.
- Old `timeout_ms` values in past conversations are removed by the agent loop before validation. To look at state without waiting, `run_output` is used.

### Loop detection

- Like poll, `wait` is judged by its result, not by its input. A newly observed child completion, a new question, a message, or user input counts as progress. An immediate return with
  nothing new (for example, repeated waits on a finished child) counts as a stall, and `max_identical_tool_call_repeats` stops it.
- New messages and questions also count as progress for `max_no_progress_rounds`, and so does a non-empty `inbox` result.

## Alternatives

- Raising the wait limit (for example, to thirty minutes). It would reduce timeout round trips but leave identical-call stops and question loops.
- Exempting `wait` from identical-call detection. This prevents false stops but stops detecting repeated waits on a finished child.
- Sending periodic keep-alive requests to hold the cache. The read cost is about the same as one rewrite after expiry, and it adds turns.

## Validation and limits

- Regression tests cover that a multi-hour wait finishes in one call, that answered questions do not cause a loop, and that repeated waits on a finished child stop. Shell job tests
  cover that long polls and starts are excluded from the budget, that time a start spends on the way is counted, and that a parent message returns a child's poll.
- The change in tool descriptions and schemas has not been evaluated for how real models use it. A comparison across models (tool choice errors, turns, tokens, cache use) is not done.
- A first request after a long wait rewrites the cache if it lies beyond the provider's cache retention.
- The earlier statement in ADR 0022 that the wait timeout was a second safety net no longer holds. The main reason that mutual awaits cannot occur, the parent-child tree rule, is unchanged.

## Supplement: question notices from ordinary delegation and waking the parent

After a child's question is saved, a short runtime notice is queued to its direct Orchestrator parent. It is delivered through the same mailbox and held-message
path as an ordinary child message. The question store is the source of truth for the text and the answer. The notice refers only to the question ID, the child run, and
whether the question is blocking. A notice is not user input or execution permission, and it is not a valid target for a reply. The parent reads questions with
`subagent_questions` and answers with `answer_subagent_question`.

- A parent in a wait is woken by the question attention signal. The synchronous `delegate` wait, the question listing, the trailing notice, and answer saving share an
  in-memory receipt per question ID, which prevents double reports and double wakes. A wait consumes only the question IDs it returned. Later questions are not consumed.
- A running tool is never cancelled for a question. The notice is appended after the tool batch, before the next provider request, and never between a tool use and its result.
  An idle run is woken in its own next turn. Sent history, settings, and tools are unchanged.
- A terminal parent is restored after its cleanup and save are complete. A blocking question alone wakes it by itself. A non-blocking one rides on the next wake. The root uses
  the existing root-wake request and the host's current permission, and it cannot bypass Stop, ownership, or restore rejection. The receipt is checked again before delivery,
  which avoids an empty wake for a question already answered.
- A subagent parent with no live ancestor holding permission is held. Ancestors are not woken recursively. Held deliveries are re-evaluated when an ancestor is registered or
  returns to running.
- During an explicit Stop, the notice is only saved. When capacity or restore fails, or the chat is closed, or there is no ownership, the held item remains. The GUI shows it
  through the existing notice and diagnostic, and an explicit Continue resumes it.
- Wake quota for question-only batches: at most 20 per direct child, for both idle and terminal wakes. Adding a question ID, answering, observing, phase changes, and same-ID restore
  do not reset the count. Real user input or an explicit resume resets it, the same triggers as the auto-wake reset. The twenty-first child's wake is held without blocking other children.
- When the held queue also holds non-question items, the existing auto-wake quota applies. A question wake may still run when the auto-wake quota is exhausted but the question
  quota has room, and a send riding on that wake uses no auto-wake quota. The auto-wake limit and the lane guard are neither changed nor shared.
- No new table, migration, or durable outbox is added. Delivery is complete when the live mailbox accepts the item. Model observation is recorded in a separate typed receipt. The
  receipt is consumed after the answer commit, so a child that fails to resume is not a reason to notify the parent again. The runs, held-queue, and receipt locks are never held while
  reading storage.
- Automatic recovery covers only items held in the same process. After a restart, notices are re-derived from the question store when the parent is explicitly resumed. Receipts and
  guards live in memory, so right after a process restart one unanswered question may be re-notified once. Automatic root discovery after a restart, and exactly-once delivery across
  restarts, are out of scope.
- The lane root-to-lead delivery keeps its dedicated durable path ([ADR 0044](0044-lane-threads.md), section 8). Only ordinary child-to-direct-parent delivery inside a lane uses this path,
  so the lead is not delivered twice. The parent's answer is not evidence of user permission.
