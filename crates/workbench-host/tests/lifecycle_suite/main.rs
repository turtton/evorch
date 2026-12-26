//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;

mod auto_archive;
mod closed_lane_archive;
mod deletion;
mod lane_management;
mod online_retention_measure;
mod scratch_archive_checker;
mod scratch_archive_hint;
