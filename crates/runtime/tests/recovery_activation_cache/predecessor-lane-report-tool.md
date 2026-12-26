# Pre-typed-refs `lane_report` fixture

`predecessor-lane-report-tool.json` is the actual `lane_report` ToolSpec the lane root's catalog
carried at `origin/main` `885ef616` (before `artifact_refs` became typed references). It was
serialized by a temporary unit test with `serde_json::to_string_pretty` from the unmodified
`meta::lanes::report_spec("lane_report").with_codex_nullable_closed_mark()` (the same call the
registry makes); no field was reconstructed from the successor.

The cache tests take it as the previous build's `lane_report`; the successor's expectation is a
constant in the test, never read back from the product.
