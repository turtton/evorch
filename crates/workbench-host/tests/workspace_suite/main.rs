//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;

mod execution_teams_lanes;
mod workspace_layout;
mod workspace_writer;
