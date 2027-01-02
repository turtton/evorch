# ADR 0035: Rename Oracle to Advisor, a consultation-only role

## Status

Accepted. Its trigger conditions were defined by [ADR 0040](0040-advisor-stuck-point-triggers.md) on 2026-10-23.
Amended by [ADR 0046](0046-development-roles-and-review-rounds.md): the Advisor's remit also covers requirement
clarification, extension proposals, and optimization. It still gives advice only and never a pass or fail judgment.

## Context

[ADR 0002](0002-role-capability-boundaries.md) keeps the role boundaries. This decision separates consultation before a
decision from the independent acceptance review. Earlier uses of Oracle as a reviewer remain in the history of
the agent-experience evaluation (see [design-rationale](../dev/design-rationale.md)).

## Decision

- Oracle is renamed Advisor. No new role is added. Its read-only permission and its inability to delegate stay the same.
- An Advisor is called only when needed, to compare design options or root-cause hypotheses before a decision. It is not
  a fixed step in a workflow.
- The output contract lists options, trade-offs, a recommendation, uncertainty, and any extra information that would change
  the decision.
- Responsibilities are split: Workers implement; Reviewers check results against the specification and give acceptance
  verdicts; Planners write detailed execution plans.
- The Advisor consulted and the final independent Reviewer must be in different contexts. This is guidance for the parent,
  not a new runtime permission or a workflow constraint.

## Compatibility

- No large compatibility registry and no new config version. Migration is done per file, before merging, and does not
  depend on the version field, as in the earlier model-chain migration.
- Old role bindings (`oracle`, including those inside role profiles) are read and mapped to `advisor`. Saved configuration
  is written only with `advisor`.
- When both names appear in one layer, the Advisor fields take precedence and a warning is emitted. Across layers, the
  higher layer keeps precedence as before.
- The old name is still accepted as an input alias in delegate requests, and runs created from it become Advisor runs.
  Saved runs and snapshots keep the old name as a read alias. The database is not rewritten.
- Route names are user identifiers and are not renamed in bulk.
- The reference to the old preset is accepted, and only the bundled fallback text moves to the new Advisor text. An explicit
  user override of that prompt file is kept, so the user must update their own prompt if needed.
- Internal markers of the migration never appear in warnings, dumps, GUI settings, or saved files.

## Validation and limits

Automated tests cover permissions, strict load and save of configuration, migration order and precedence, delegate schema
and execution, restore of saved snapshots, GUI display, and the guidance on Advisor and Reviewer use. The change clarifies
the prompt contract. It does not guarantee that a model follows the contract or that judgment improves. Model behaviour is
evaluated separately.
