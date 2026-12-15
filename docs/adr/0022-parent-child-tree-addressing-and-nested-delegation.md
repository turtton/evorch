# ADR 0022: Parent-child tree addressing and opening can_delegate to other roles

## Status

Accepted (2026-08-30). Partly amended on 2026-10-27 and 2026-11-16 (see Consequences). The
wait timeout and the reply-only wait mentioned there are removed by [ADR 0042](0042-event-driven-waits.md).

## Context

The operator used the herdr-opencode-loop workflow for delegation across panes and relays, with
worktree and sandbox constraints that required bundle operations. The plan was to bring delegation
and messaging into the harness. Before implementation, the topology for sending messages between
subagents and the rule for nested delegation had to be fixed.

A study of oh-my-pi found flat peer messaging, where any running peer may message any other. Parent
and child relations were used for lifecycle and display, not for message authorization. Its IRC bridge,
however, treats messages from a parent differently from messages from others, which shows that the
relation matters for communication.

## Decision

Message routes follow the delegation tree only. An agent run may send messages to its parent (the run
that delegated to it) and to its children (the runs it delegated to). Siblings cannot message each other.
When siblings need to communicate, the Orchestrator at the root relays.

Nested delegation is allowed. `can_delegate` is a role capability that is no longer limited to the
Orchestrator, so a Worker may call subagents. Conditions:

- a maximum delegation depth,
- no self-spawning,
- the delegation-abuse framework in the product overview applies.

## Rejected alternatives

- Flat peer messaging, as in oh-my-pi. The parent-child rule is stricter because the domain needs it.

## Consequences

- Message authorization is decided by whether two runs are parent and child in the delegation tree.
  This keeps authorization, audit, and retry simple.
- Nesting to any depth adds no new sibling access path, so the topology stays safe. Mutual waiting cannot
  form a cycle under this tree rule.
- Amendment (2026-10-27): the wait timeout was removed by ADR 0042. The tree rule still prevents mutual
  waits.
- Amendment (2026-11-16): the reply-only wait was removed. Ordinary sends, replies, lanes, the parent, and
  the shell are observed through one event-driven wait.
- Amendment (2026-12-09, [ADR 0049](0049-project-discord-multi-source-intake.md) §7): a `send` that
  records a result on a Discord intake candidate is not a delegation-tree message. It delivers no mailbox
  message and does not make the intake a route target. The parent-child rule for messages is unchanged.
