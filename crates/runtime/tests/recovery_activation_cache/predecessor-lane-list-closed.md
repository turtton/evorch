# Pre-`include_closed` `lane_list` fixture

`predecessor-lane-list-closed.json` is the actual `lane_list` ToolSpec as
`meta::specs::tool_spec("lane_list")` returned it at `origin/main` `9997eebb` (before `include_closed`
and the default exclusion of closed lanes were added). It was serialized by a temporary unit test with
`serde_json::to_vec_pretty` from the unmodified spec; no field was reconstructed from the successor.

Three states of `lane_list` are compared by the tests: A (`predecessor-lane-revision-tools.json`, description only),
B (this file, the state right before this change) and C (the current spec). A→B differs in the
description only; B→C differs in the description and the one optional `include_closed` property.
