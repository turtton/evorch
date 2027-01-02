# ADR 0028: General thread goals and completion checks

## Status

Accepted (2026-10-04).

## Context

The existing goal supervisor assumed a PR, CI, reviewer approval, merge, and closeout. The dynamic workflow of
The no-fixed-workflow policy (formerly ADR 0001; see [design-rationale](../dev/design-rationale.md)) also needs goals for research, design, documentation, and local fixes
that produce no PR. A normal conversational run waits for input after each turn, so the end of a run cannot be
the only trigger for continuation.

## Decision

### Creating and scoping a goal

- The root agent of a conversation may set a goal when it judges that the request needs one. A user's explicit
  `/goal` uses the same general goal.
- A goal records the work the thread should complete. PR, commit, CI, and merge are not required completion
  conditions by default. The original request decides what is needed.
- The original request and the completion criteria are recorded. Creating a goal does not widen the request or
  the operation permissions. A child agent cannot set or complete a goal on another thread.
- A thread has at most one unfinished goal. A finished goal remains visible until the next goal. Setting a goal in
  the middle of a conversation does not restart the run, so history and spent budget are kept.

### Completion checks

- When a turn ends naturally or with `finish`, the runtime asks the agent to verify the unfinished goal against the
  original request, each criterion, and the evidence. This is a self-check.
- If the check fails, the same worker continues. The goal is complete only when the check succeeds. Waiting for an
  answer to a question, or for an external fault, is not resolved by repeated attempts.
- An independent review is optional per goal, and it is off by default. When the user enables it, a separate
  read-only reviewer in a different context checks the request and the actual result after the self-check.
- If a review finds gaps, faults, or missing evidence, the same worker fixes them, self-checks, and is reviewed
  again. Improvement suggestions that the request does not need do not block completion.
- Self-checks and reviews run within the cumulative budget and the iteration limit. An exceeded limit or an
  unverifiable check is shown as an unfinished reason. It is never shown as success.
- A goal that became blocked by the limit can be replaced only by an explicit user `/goal <objective>`, which
  starts a new goal and budget. The agent's own goal creation, normal continuation, and resume do not reset the
  limit. An unsanctioned replacement of an active or paused goal is not allowed.
- A verdict made stale by a stop, a pause, a new request, or a changed result is never used as the basis for
  completion or automatic restart.

### Stop and checks pause

- The chat Stop control stops the work and also suppresses automatic continuation. Stopping child agents keeps its
  existing behaviour.
- Pausing the goal disables checks, iteration, and review at turn ends. A running worker is not stopped. A running
  reviewer is cancelled, and late results are discarded.
- A checks pause stays until an explicit resume. A new message, resumed work, or an app restart does not clear it.
- A checks resume uses the latest request and results. If work is running, the check runs at the next turn end. If
  the run is waiting for input, the check starts without a duplicate launch. After a work stop, resuming the work is
  a separate action.

### Conversation UI

- A goal bar sits directly above the chat box, attached to it. It is one line with the goal text, the review toggle,
  the checks pause or resume control, and a detail expansion. Buttons have icons, tooltips, and accessible names.
- No permanent "working" label and no second Stop button. The detail shows the original request, the criteria,
  evidence, review findings, and unfinished reasons, without mixing in goals from other threads.
- The review toggle shows whether review is enabled. It is distinct from a passed review.

### Persistence and existing mechanisms

- Semantic state (goal state, explicit pause, review setting, criteria, evidence, findings, iteration and budget
  limits) is kept in goal snapshots. Cumulative usage is kept as absolute per-goal values, merged at restore by taking
  the maximum of each field. Restore does not write usage back.
- On a process crash, the loss is bounded: no loss of tokens already acknowledged by commit, and at most 15 requests
  per goal. Responses still awaiting acknowledgement are outside that guarantee. On a save or read failure the goal
  is latched and the run ends with an error until a later save or read succeeds. OS crashes and power loss are out of
  scope.
- When a Worker hands over to an Orchestrator, the goal, pause, cumulative budget, current ownership, and conversation
  continuity are kept. Child agents that remained under the old root stay counted in usage and in completion waits.
- The general goal is separate from the old PR delivery supervisor. The old merge approvals and closeout remain as
  history.
- The goal tool schema is stable from run start. Self-checks and correction instructions are appended to the end of
  the history. The sent prefix, system prompt, and tools are not rewritten by goal state, which keeps the cache valid.

## Rejected alternatives

- Using the run end as the only trigger for continuation. Conversational runs stay alive waiting for input.
- Making PR, CI, and merge universal completion conditions.
- Making independent review mandatory. It adds cost and waiting time, so the user chooses it.

## Consequences

- Goals are not tied to a fixed kind of work. Continuation until the criteria are met is supported.
- Reviews cost time and money, so they are opt-in.
- The stop state of the work and the stop state of the completion checks are managed separately.
