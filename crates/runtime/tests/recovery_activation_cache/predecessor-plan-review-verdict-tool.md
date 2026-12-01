# Pre-PR4 delegate tool fixture

`predecessor-plan-review-verdict-tool.json` is the actual `delegate` ToolSpec, as the Orchestrator is offered it, returned by `meta::specs::tool_spec` filtered by `ExecutionPolicy::for_role(Orchestrator)` at origin/main `a5710142` (ADR 0046 PR3 merged, before PR4 changed the plan-review wording: the three verdicts replace "returns the agreed design constraints" in the `plan-review` category guidance, and the reviewer branch no longer repeats it). It was dumped from that unmodified code with a temporary unit test serializing the spec via `serde_json::to_vec_pretty`; nothing was reconstructed from the successor schema.

Only descriptions differ from the current spec. The test compares both specs with every `description` removed, so a changed field, enum or required list would fail it.

`../../fixtures/adr0046-pr4/predecessor-presets/presets/role-orchestrator.md` is `role-orchestrator.md` of the same commit, used to build the catalog of the build that sent the history.
