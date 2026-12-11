# module-fix predecessor fixtures

Recorded from the base commit of the module-fix category change, before that change:
`249ece84b4a9291af052baa32900455c616efb4e` (`origin/main`).

- `predecessor-module-fix-delegate.json`: the effective `delegate` tool of an Orchestrator, per
  model family (`generic` is `ModelFamily::Unknown`, `claude`, `gpt`; the `gpt` one carries the
  subagent context note). Written by a temporary unit test in `agent_loop::tool_catalog` that
  called `tool_catalog::compose(raw_specs, ExecutionPolicy::for_role(Orchestrator),
  CatalogOptions { family, candidate_send: false, .. })` over the standard tools and serialized the
  `delegate` spec. The test is not kept; the expectations in
  `tests/module_fix_delegate_fixture` replace only the three Worker-branch strings by constants.
- `predecessor-presets/presets/role-orchestrator.md`: `crates/config/assets/presets/role-orchestrator.md`
  at the same commit. `production_prompts(Some(dir))` reads it as the user preset directory to play the
  previous build's system prompt.

Never regenerate these from the current tree; they stand for what an older build sent.
