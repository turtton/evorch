# ADR 0040: Define when Advisor is consulted when stuck

## Status

Accepted (2026-10-23). It keeps the Advisor role of [ADR 0035](0035-advisor-consultation-boundary.md), keeps the role
boundaries (read-only, no delegation, output contract, separate context from the final Reviewer), and defines three
situations in which the Advisor is consulted.

Amended by [ADR 0046](0046-development-roles-and-review-rounds.md): consultation can start from a Planner or a Worker,
and the Orchestrator consults before the next fix when a final review has failed twice.

## Context

The Oracle role was renamed Advisor in [ADR 0035](0035-advisor-consultation-boundary.md). After the rename, no run
used the Advisor. The measurements showed the following:

- Over about five weeks, no run was an Advisor run. The old name appeared only in a few early runs. Most of those failed,
  and the completed ones were review tasks that ADR 0035 had moved to the Reviewer.
- The work an Advisor would do was already done by other roles. Design comparisons were done by Planners, by Workers at a
  deep reasoning level, and by the user. Root-cause comparisons were given to Workers, although they need shell and logs
  that a read-only Advisor does not have. Independent plan opinions came from the Reviewer's plan review.
- Three situations had no role at all: repeated review and fix rounds, technical choices that the specification does not
  decide, and hypotheses that evidence cannot narrow down. The Orchestrator answered such questions on its own without
  independent analysis.

Only the Orchestrator can delegate to an Advisor ([ADR 0002](0002-role-capability-boundaries.md)). The rest of the system
therefore had no route to consult one.

## Decision

The Advisor is a consultant for three situations. Each is the Orchestrator's judgment, not a fixed workflow step.

1. A must finding survives re-review after a fix, or a Worker and a Reviewer disagree. Before the next fix is delegated,
   the Advisor receives the findings and the history of fixes and judges whether the design or premise is off, or whether
   the finding is wrong.
2. A child's question is a technical choice that the specification does not decide, and the Orchestrator lacks grounds to
   decide it without asking the user.
3. Evidence cannot narrow the cause to one hypothesis. The Advisor compares the evidence against each hypothesis and returns
   the next check that would tell them apart, with what to look at and how to read each result. A Worker runs the check.

Questions about permissions or the user's intent are not sent to the Advisor. The user is asked. When the Advisor sees the
decision as hinging on the user's intent, it returns that as a question for the parent to ask the user.

The Advisor's permissions and output contract do not change.

### Where the role is described

The Orchestrator's preset, its key triggers, and the delegation description all reach the same prompt. Each piece of
information is written in one place only:

- Key triggers hold the role's purpose and trigger conditions: the three situations, the exclusion of permission and intent
  questions, and how to choose between roles.
- The delegation description holds the delegation contract: what to pass, that the Advisor does not run anything, what it
  returns, and the separate context from the final Reviewer.
- The Orchestrator's preset does not repeat the trigger conditions.
- The Advisor's own preset holds the situations in which it is called and its response contract.

## Alternatives

- Abolishing the Advisor and absorbing its work into Planner, Reviewer, and Worker. The gaps above would remain, and the
  compatibility handling of ADR 0035 would have to change again.
- Giving Workers a tool to consult an Advisor. That would change the delegation rule of ADR 0002.
- Keeping the role as it was. It stayed unused.

## Consequences

- Trigger conditions are verified by prompt tests. This does not guarantee that a model follows them or that loops converge
  faster. Usage and convergence are tracked after adoption, and the decision is reviewed if the effect is absent.
