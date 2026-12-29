# Pre-question-group tool fixture

`predecessor-question-group-tools.json` holds the ToolSpecs of `lane_open`, `lane_questions`, `lane_answer`, `lane_forward_question`, `ask_user`, `user_answers`, `subagent_questions` and `answer_subagent_question` exactly as `meta::specs::tool_spec` returned them at `origin/main` 29e8ef9f (before `ask_user` groups). They are the only tools of the catalog whose spec the change rewrote; the test asserts that the successor differs from the fixture in exactly these tools (all in description, and in input schema for the four that took a group ID or the new `ask_user` shape) and in nothing else, with the same tools in the same order. The fixture was produced by dumping every `META_OPS` spec at that commit and at the successor and keeping the ones that differ.

## Fixed successor definition

`successor-question-group-tools.json` holds the same eight ToolSpecs as the question-group change defines them. It is written down, not read back from the build under test: `ask_user_schema::assert_transition` requires the current catalog to equal it, and the tests of older predecessors (`codex_nullable_*`, `team_removal*`) take it, in each wire's form with the independent Codex projection, as the expectation for these tools. An unintended edit to any of their words or schemas therefore fails those tests; an intended one updates this file in the same change.

`ask_user` has gained `refs` and `supersedes` since. `ask_user_schema::fixed_current` lays the written definition of that change (`../ask_user_refs_fixture`) over this file's successor for `ask_user` alone; the files themselves are unchanged.
