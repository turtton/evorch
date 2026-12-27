//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;
#[path = "../memory_reads/support.rs"]
mod support;

mod maintenance_online;
