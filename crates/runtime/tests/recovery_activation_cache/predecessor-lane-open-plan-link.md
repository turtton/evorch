# Pre-lane-plan-link `lane_open` fixture

`predecessor-lane-open-plan-link.json` is the actual `lane_open` ToolSpec as
`meta::specs::tool_spec("lane_open")` returned it at commit `c7fcb4b2` (main after #1231), before
`plan_task_id` and the sentence on the leaf that follows the lane were added. It was serialized by a
temporary unit test with `serde_json::to_vec_pretty` from the unmodified spec; no field was
reconstructed from the successor.
