# Pre-union wait tool fixture

`predecessor-wait-union-tools.json` holds the `wait` ToolSpec exactly as `meta::specs::tool_spec("wait")` returned it at `origin/main` 2a9e9cea (before `run_id` / `run_ids` became a union). It was dumped from that code, not written by hand. The successor drops the exclusive top-level `oneOf` and changes only this tool's description and the two target property descriptions; the tests assert that no other tool or tool order differs.
