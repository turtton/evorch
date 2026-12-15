# ADR 0025: Feature direction based on experience evaluation of the agent environment (2026-09-12)

## Status

Accepted.

## Context

On 2026-09-12 an agent orchestrated an 11-feature improvement wave (18 tasks in parallel, several
review rounds, session failures, and context compaction). The agent recorded its own experience, and
that record was used to evaluate which features evorch should adopt, strengthen, or avoid. Dashboard and
display concerns were left out, because they belong to the user's experience, not the agent's work.

## Evidence

- Resuming a subagent with its full context recovered it from stream failures. Losing a session
  (not found) lost the context of one task and forced a restart.
- Parallel agents sharing one git index produced mixed commits twice. The content was correct but not
  atomic, which silently weakens the history.
- A durable notes file outside compaction, together with compaction, was an effective way to survive long
  work.
- Event-driven completion notices were better than polling in both token use and responsiveness.
- A read-only high-capability review found a confused-deputy weakness in the approval flow. It was
  cost-effective for concurrency and security work.
- Repeated stream disconnects were not fixed by unlimited retries. Stopping after three failures and
  changing the route (a new session) worked.

## Decision

Adopt:

1. Session continuation for runs through the send tool, with an append-only work ledger that survives
   compaction. A send to a finished or absent run restores it from storage as a new turn. This is the
   highest priority.
2. Background runs that finish by event notification, not polling.
3. Stream failure recovery: bounded retries with exponential backoff (default three), then escalation.
   Authentication errors are not retried.
4. Approval UX with explicit correlation IDs (run, call, attempt).

Corrections recorded with this decision:

- Workspace isolation and compaction are already implemented. Compaction is observable through its
  reason. The open question is that the default workspace mode is shared, so parallel runs write to one
  repository by default. The policy for that is open.

Reject:

1. Silent compaction. Compaction must be reconstructable from storage, the CLI, or files.
2. Large parallelism without isolation. Parallelism stays within the capacity of the isolation mechanism.
3. Automatic execution of irreversible operations. Push, send, delete, and label changes keep an explicit
   request gate. The narrow automatic claim of unowned work does not extend to other operations.
4. Showing all information at once. Hiding unknown prices and low cache rates is kept.

## Consequences

- The four adopted items are queued for implementation.
- Experience-based evaluation becomes a recurring input for the self-improvement feature.
