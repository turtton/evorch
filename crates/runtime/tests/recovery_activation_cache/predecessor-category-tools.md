# Pre-category-change delegate tool fixture

`predecessor-category-tools.json` is the actual `delegate` ToolSpec, as the Orchestrator is offered it, returned by `meta::specs::tool_spec("delegate")` filtered by `ExecutionPolicy::for_role(Orchestrator)` at commit `de473e64` (before ADR 0046 PR1 replaced the Worker categories `deep` / `high-reasoning` by `wide` / `focused` and gave the Advisor `requirements` / `optimization`). It was dumped from that code with a temporary unit test serializing the spec via `serde_json::to_vec_pretty`; nothing was reconstructed from the successor schema.

The legacy call stored in the history (`target.category = "deep"`) is refused by the current handler with the valid choices. That fixture proves the sent arguments and the refusal stay byte-for-byte in the prefix; it does not prove an alias or a silent mapping of the retired name.
