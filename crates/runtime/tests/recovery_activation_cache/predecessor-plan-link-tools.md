# Pre-plan-link tool fixture

`predecessor-plan-link-tools.json` is the actual `delegate`, `plan_read` and `plan_update` ToolSpecs
as `meta::specs::tool_spec("delegate")`, `conversation_plan::tools::read_spec` and `update_spec`
returned them at commit `b29379c3` (main after #1229), before `plan_task_id` and the tracked-leaf
sentences were added. They were serialized by a temporary unit test with `serde_json::to_vec_pretty`;
no field was reconstructed from the successor.
