# ADR 0002: Roles are capability boundaries enforced by permissions, not prompt discipline

## Status

Accepted. Partly amended by [ADR 0046](0046-development-roles-and-review-rounds.md) (Planner
scratch writes and the separation of the implementer from the final Reviewer). The
`can_delegate` scope is extended by [ADR 0022](0022-parent-child-tree-addressing-and-nested-delegation.md).

## Context

If one LLM investigates, designs, implements, reviews, and fixes, it tends to justify the plan it
chose first. A prompt such as "you only investigate" is a weak control.

## Decision

A role is a capability boundary, not a personality. The runtime restricts tool permissions by role.

- Roles are separated: Orchestrator, Explorer, WebResearcher (formerly Librarian), Advisor
  (formerly Oracle), Planner, Reviewer, Worker, Multimodal, and later Evaluator.
- Explorer and read-only roles cannot write, edit, or delegate. Only the Worker writes to the
  workspace. Network access is denied by default for the Worker.
- The Orchestrator cannot write, edit, apply patches, run arbitrary shell, commit, or search the web.
  It may fetch a single URL. Open-ended search belongs to WebResearcher only.
- Generation and independent review use different contexts and roles (Planner → Reviewer,
  Worker → Reviewer).
- Web fetch is untrusted content: `ContentOrigin::WebUntrusted` is derived from the declared
  permissions and is not removed by the role change.

## Additional decisions

- **2026-09-03, escalation:** escalation changes the run lifecycle, not the capability boundary.
  When a run hands its workspace over, the transfer is exclusive so two runs cannot change it at
  the same time.
- **2026-09-05, web fetch for the Orchestrator:** the Orchestrator may fetch with network access
  set to opt-in. Web search stays with WebResearcher. The session default is Denied, so a fetch
  reaches the executor only after the user approves it. A session that is not opt-in fails
  closed before execution.
- **2026-09-19, shell escalation:** a per-call non-isolated shell escalation, reviewed by a quick
  category model with an opt-in human fallback, is an approved sandbox exception. The role
  capability matrix does not change.
- **2026-09-23, rename:** Librarian was renamed WebResearcher. Pre-v1, no compatibility layer
  keeps the old role name. WebResearcher's delegation is allowed a session default of Allowed; an
  explicit opt-in requires per-call approval.
- **2026-10-21, Evaluator:** a read-only role for reviewing agent behaviour and configuration. It
  has evaluation tools that only the Evaluator holds. Writing user configuration requires the
  user's approval, and it is limited to the agents, routing, and role-profile sections. Headless
  runs do not register the evaluation tools.
- **2026-11-12, Reviewer shell:** the Reviewer may run shell for diffs, logs, and targeted tests.
  Read-only operation is enforced by instruction, not by the sandbox. Internal review purposes
  get narrower tool sets without shell.
- **2026-12-02, `code_symbols`:** a read-only code outline tool for Rust. It is allowed to the same
  roles as `grep` (not to the read-only MultimodalLooker), does not give the file-read event, and is
  not exposed to `run_js`. Adding a tool to the catalogue counts as a tools-only cache boundary.

## Consequences

- Self-justification by one agent is reduced, because the capability limits do the work instead of
  prompts.
- The role-to-sandbox mapping must stay consistent.
