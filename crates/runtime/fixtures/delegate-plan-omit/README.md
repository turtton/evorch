# delegate plan-omit predecessor fixture

Recorded from the base commit of the change that made a `delegate` without `plan_task_id` leave the
plan alone, before that change: `9baa493b9b2b1ea258271efcb8f03f6103b56632` (`origin/main`).

- `predecessor-delegate.json`: the effective `delegate` tool of an Orchestrator, per model family
  (`generic` is `ModelFamily::Unknown`, `claude`, `gpt`; the `gpt` one carries the subagent context
  note). Written by a temporary unit test in `agent_loop::tool_catalog` that called
  `tool_catalog::compose(raw_specs, ExecutionPolicy::for_role(Orchestrator), CatalogOptions {
  family, candidate_send: false, .. })` over the standard tools and serialized the `delegate` spec,
  on the unmodified base commit. The test is not kept; the expectations in
  `tests/module_fix_delegate_fixture/plan_omit.rs` replace only two strings (the plan sentence of
  the description and the description of `plan_task_id`) by constants written out there.

Never regenerate this from the current tree; it stands for what the previous build sent. If another
change to `delegate` merges first, record the predecessor again at the new base.
