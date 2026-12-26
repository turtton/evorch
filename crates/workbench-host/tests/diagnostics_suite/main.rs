//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;
#[path = "../memory_reads/support.rs"]
mod support;

mod diagnostics_reads;
mod diagnostics_wall;
mod maintenance_online;
