# ADR 0046: Self-review plans and implementations, and use an opposing model for the final verdict on implementations

## Status

Accepted. It inherits and amends the following decisions:

- [ADR 0002](0002-role-capability-boundaries.md): roles are runtime permission boundaries. A Planner may write and run prototypes in its own run scratch, without changing the workspace. Requiring a fresh Reviewer for each plan revision is relaxed. The implementer and the final Reviewer stay separate.
- [ADR 0030](0030-role-model-chains.md): the two tiers (route pool and role chain) stay. For the final review only, the model candidates come from the opposing list in the binding of the Worker under review, not from the Reviewer's own binding.
- [ADR 0035](0035-advisor-consultation-boundary.md) and [ADR 0040](0040-advisor-stuck-point-triggers.md): the Advisor's permissions, output contract, and the rule that it never gives a pass or fail verdict stay. The Advisor's remit also covers requirement clarification and extension proposals, and optimization. Consultation can start from a Planner or a Worker, and also when a final review has failed twice.
- The scratch management and cleanup of [ADR 0033](0033-file-tool-path-boundary.md) is reused. A file-submitting Planner gets a scratch dedicated to its own run, not the shared scratch of a thread.

## Context

The existing orchestrator instructions send any plan with design decisions to a plan review before implementation. Local fixes with obvious scope and verification need no plan. A
re-review of a plan needed a new Reviewer with the revised plan. The Planner could not write plan or prototype files and returned its plan only in the final response body.

A study of 23 lanes (20 reviewed, 3 compared) found: plan reviews were run 56 times, and 25 of 51 usable reviews (49.0%) required a must-level fix. The first review found must-level issues in 21 of
28 plans (75.0%), and a re-review in 4 of 23 (17.4%). First reviews found real defects, such as a default that would send credentials to an unintended destination, and a design that broke an accepted ADR.
Re-reviews also found issues the first review had missed. About 186 must-level findings arose after plan review. Many of them were violations of constraints that the plan already stated, so
more pre-review would not have prevented them all. There was no data showing that self-review can replace the first independent review. Therefore the decision keeps the first independent review for plans with design decisions, and stops mandatory re-review when the Reviewer can already fix the conditions. The Worker's self-review checks each constraint against the actual diff.

## Decision

### 1. The development flow is Plan → Work → Final review

| role | responsibility | hands over |
|---|---|---|
| Orchestrator | manages scope, ownership, dependency order, and starting and stopping consultation and review. Passes on decisions that need the user | requirements, source of permission, acceptance unit, target version |
| Planner | tests what needs testing in its own run scratch, checks grounds and counter-examples, and revises its own plan. It makes no production change | the submitted plan, with constraint IDs, scope, grounds, verification, prototype results and remaining assumptions |
| Worker | implements the specified version and checks each constraint against the actual diff and test results | the implemented version, evidence for each constraint, deviations from the plan, and unverified items |
| Reviewer | separate context from the author. Checks the target version against requirements and constraints. Does not implement fixes | for plans, the three-way verdict of section 4 with the constraints; for implementations, the verdict of section 5 with musts and how to recheck |
| Advisor | before a decision, returns options, trade-offs, a recommendation, uncertainty, and information that would change the decision | advice only. No implementation, no running of checks, no verdict, no permission |

A self-review is not an independent pass. The Orchestrator decides progress on the Reviewer's verdict and never turns an open must into a pass. Explorers, WebResearchers, multimodal lookers, and Evaluators stay for specialised uses and are not required steps.
A research-only request does not get implementation added, and an obvious local fix is not forced through a separate Planner.

### 2. A Planner tests in its scratch and submits its plan as a file

Scope of the adopted version (issue #1550): a lightweight PR2 adopts a dedicated scratch for prototypes, and a read-only workspace and allowed directories. The plan is returned in the
final response body, and the parent hands it on by output reference. File submission (`submit_plan`) and opening `apply_patch` are not adopted.

- The Planner may write only in its own run scratch. Read-write editing tools and an isolated shell are granted for prototypes. Workspace, including `.git`, is read-only. Extra allowed directories, their home-side aliases, and shared build caches are read-only. The thread's shared temporary area is not passed as read-write. The shell and direct file tools use the same boundary.
- This works without a git repository, with no checkout or worktree needed to write a plan and run a prototype.
- No unisolated shell, no write permission outside the boundary, and no general delegation are given to the Planner. Production changes belong to the Worker.
- Changing only the tool list does not enforce this boundary. The boundary for the Planner is built so that the workspace is read-only, extra directories are read-only, and the dedicated scratch is read-write, and the mount order ensures the last read-only workspace bind wins. Where isolation cannot be
  established, write and shell are not enabled.
- Cleanup uses the existing scratch cleanup. Each Planner run has its own key. Cleanup never removes areas in use by another process, and no Planner-specific garbage collector is added. Scratch removal right after submission, or on archive, is not promised.
- A non-empty file submitted by the Planner is read by the runtime, and the content read at that moment becomes the Planner's output. The model does not transcribe it. The parent passes the same version to the Worker and the Reviewer by output reference. A changed version needs a new reference. A failed submission means no implementation.
- A submitted plan is kept as run output, not as a permanent archive. Prototypes are not kept permanently, and production documents are not put in the repository by this decision. Submission, attachment, and technical advice do not mean the user has granted permission.

### 3. A category says how to search, not which model to use

- Broad search (look widely for candidates, usages, entry points, and affected surfaces) is `wide`. Focused search (dig into one unsettled invariant, fault, race, or cause hypothesis) is `focused`, and is not used for fixes or implementation after the cause is settled. Routine work with settled inputs, outputs, and checks is `quick`.
- The difficulty labels `deep` and `high-reasoning` are removed.
- Advisor categories: `requirements` for clarifying requirements, tensions between them, scope, missing acceptance criteria, and multiple extension options. A proposal is not a requirement until the user adopts it. Advisors never decide permission or what the user wants on their behalf.
  `optimization` for cutting cost, performance, or complexity while keeping constraints, for telling apart cause hypotheses, and for judging why a fix does not converge. Checks are run by the worker, not the Advisor.
- Model assignments per category are examples and are not normative. They are provisional, to be checked by evaluation.
- The Planner uses only the base binding of its role. The Planner has no category and no `-lite` variant in this version.
- The `visual`, `writing`, and `research` categories are not removed in this decision. `conversation`, `lesson`, `lesson_review`, and `tool-execution` are not exposed for general delegation. The `quick` binding is also used for approval review of web and upload access, so changing its model affects more than routine costs.
- The initial version uses the existing ordered category registry. One ordered declaration provides the typed identifiers, the roles they belong to, whether they are exposed, selection guidance, and settings items.
- A change that makes categories configurable through settings alone has one start condition: it is designed and implemented in the same change as the planned work on effective settings (including drop-in files and environment variables), not triggered by completing the steps of this ADR. Until then, the settings view, the saved file, and the runtime's delegation list must not diverge. Internal categories do not gain configurable permissions.

### 4. Advisor consultation and plan review are different judgments

**When to consult the Advisor:**

- Requirements questions go to `requirements`. Optimization and cause questions go to `optimization`. A Planner or Worker sends its question through the existing parent-child question path. The parent picks the Advisor that fits the issue and answers the child.
- After two outs, a dispute over the interpretation of acceptance criteria goes to `requirements`, and a technical mismatch or a repair method goes to `optimization`. Only one is normally consulted. Questions about user intent or permission go back to the user, not to the Advisor.
- This extends the remit of ADR 0035 and 0040. It does not make the Advisor a routine reviewer. Consultation is also allowed before two outs when opinions disagree, when a technical decision is not settled by the specification, or when evidence cannot narrow the cause. The consulted Advisor and the final Reviewer must be in different contexts.

**Plan verdicts are three-valued.** A submitted plan with design decisions gets an independent first review inside the Plan step. This table applies to plans only. Implementations get the pass or fail of section 5.

| verdict | when the Reviewer chooses it | next step |
|---|---|---|
| Approve | no required change before work. The submitted version is identified and the constraint list to hand to the Worker is fixed | the parent hands that version and list to the Worker |
| Conditional approval | required changes exist, and for **every** one of them the fix and the place in the revised plan that proves it is applied are unambiguous. No new design decision, research, or user decision is needed | the Reviewer, at that verdict, fixes the condition IDs, the check method, and the final constraint list that applies after the fix. The Planner revises and resubmits. The parent records where each condition was applied and the new reference. The Worker receives the new version and the Reviewer's list only if all conditions match. No new Reviewer is started |
| Send back | design choices, scope or acceptance criteria, or unverified assumptions remain, or the constraint list or condition coverage cannot be fixed in advance | the Planner replans, and the revised version goes to a fresh independent Reviewer. No work begins until approval or the stated conditions are met |

If one condition is unmet, the plan does not go to the Worker. If ambiguity, a new change, or conflicting conditions appear, the case returns to an independent review.

### 5. The final review is one step, with at most three rounds

The target is one PR or one independently acceptable development deliverable. Plan reviews, lane verifications under [ADR 0044](0044-lane-threads.md), goal reviews, lesson reviews, and tool-approval reviews do not use the round limit or the opposing-model rule.

| result | next step |
|---|---|
| R1 pass | end. Optional remarks alone do not trigger re-review |
| R1 fail | one out. The Worker fixes and self-reviews, and the revised version goes to R2 |
| R2 pass | end |
| R2 fail | two outs. Before the next fix is ordered, consult the Advisor, whether the musts are the same or different. Then either go to a final fix, or return the scope and requirements to the user |
| R3 pass or fail | pass ends it. A fail stops the work unaccepted and returns the open musts and the options to the user. The lead (Orchestrator) may decide to keep working |

Several musts in one verdict count as one out. Optional remarks, CI-wait notices, duplicate deliveries, and model failures that give no verdict do not count as outs. A missing verdict is never treated as a pass. "Once only" means one final review step. Re-review inside that step happens only after a fail. R2 and R3 normally continue with the same Reviewer, who checks the previous musts, the version under review, and the fixes. If a fresh Reviewer is needed, the acceptance unit and the round count do not reset.

When the lead decides to continue after R3 fails, the lead may have the Worker fix the issues, obtain approval from a Reviewer in a new context, narrow the scope, or stop. This is not an automatic fourth round. The decision and its reasons go into the report to the user.

**The opposing model is set by the operator per category.** At the start of the final review, one primary Worker is named as the one who put the implementation together. The candidates come from that category's `review_models`, or the Worker base's `review_models` if unset. For example, a Claude-based wide implementation is reviewed by a GPT-based model, and a GPT-based focused implementation by a Claude-based model. If several Workers contributed, their models are not combined. A different Worker's later fix does not change the basis chosen at R1. The candidate lists reuse the routes and efforts of [ADR 0030](0030-role-model-chains.md). The Reviewer's role, permissions, and instructions stay the same. Only the source of the model chain changes. In the first version, the system does not infer or enforce model families from names. A duplicate route name on both sides produces a warning, and setup continues in the configured order. A duplicate never fails saving, loading, or `review_of`. Having an alias listed first does not prove that the reviewer is independent. If no candidate is configured or all are exhausted, the run stops, and the parent asks the user to change the setting or to grant an explicit exception. The system never silently falls back to an ordinary Reviewer.

## Alternatives

- Keep plan review as it is, limit it to high-risk questions, or remove it. The first review (75%) and the re-review (17.4%) are not lumped together. The detection of first review is kept, and the back-and-forth of condition fixes is removed only when the Reviewer can fix the final constraints.
- Make categories configurable right away. Model changes are already possible through the existing bindings. The initial version does not bring a settings layer, a dynamic delegation schema, and the restore of running lists in one change.
- Give the Planner a dedicated file-writing operation, or the same write permission as a Worker. The first cannot run prototypes itself, and the second cannot technically prevent production changes. The existing editing and execution tools are reused, and the sandbox limits where they can write.
- Infer model families automatically and force a Reviewer from a different family than every author. With aliases, fallbacks, and several Workers, two families could still demand a third. The first version limits this to explicit candidates.

## Validation and limits

The runtime checks permissions, the match between submitted version and reference, the resolution of opposing candidates, and the routing of questions. The three-valued verdicts and the progress of the final round are rules for Reviewers and parents, not a new workflow engine.
After adoption, compare from existing run records: the breakdown of the three verdicts, the reasons a conditional approval went back to a full review, plan changes that were pointed out, violations of stated constraints, the number of final rounds, the results of consultation, and cost and time. Finding counts alone are not a measure of quality or savings.

## Appendix A. Migration plan

Dependency order: adoption, then PR1 and the switch of settings, then PR2 and PR3, then PR4, then operation of the new flow. The only start condition for later work that makes categories configurable through settings alone is the one in section 3. No PR5 is added automatically.

- PR2 is the lightweight version (issue #1550): a dedicated scratch for the Planner's prototypes and measurements. Plans are returned in the final response body. PR1, PR3, and PR4 can proceed independently of PR2.
- Before adoption: cross-check the relevant parts of ADRs 0002, 0030, 0035, and 0040 and of the scratch operating notes. Code changes go through a worktree and a pull request, and documents go to the main branch. Live role instructions are not changed before the feature exists. The mapping of old categories to new ones is checked per profile and is not a mechanical replacement. Anonymised fixtures of the usual and the alternate configurations are used to check roles, old and new categories, candidates, and the scope of the JavaScript runner. The `oracle` alias and inheritance from base bindings are verified.
- PR1: reorganise Worker and Advisor categories in the existing registry. Worker gets `wide` and `focused`, Advisor gets `requirements` and `optimization`, and `quick` is kept. `deep` and `high-reasoning` are removed together with the instructions that select them. The generated configuration schema is part of the same code change as the type change. Switching the user to the new build also moves the saved settings that the build uses. Retired categories are answered with a normal error, not silently moved to another model.
- PR2 (lightweight, #1550): the Planner's dedicated scratch, editing, isolated shell, and read-only workspace and extra directories. The plan is returned as the final response body. Restores use the saved mode and the current build's catalogue, and a restore never widens the boundary.
- PR3: resolve the final Reviewer's candidates from the Worker's category, with the configuration key `review_models`. A duplicate route name produces a warning, not an error.
- PR4: connect the three-valued plan verdict and the final round to operations.
- Every PR must pass the cache gate: a new run gets the new preset and schema; a run already sent keeps its system message, and only a changed effective catalogue is handled as a tools-only boundary on restart.
