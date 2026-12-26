//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;

mod auto_archive_entries;
mod chat_root_entries;
mod core_retention;
mod execution_learning;
mod ledger;
mod workspace_retention;
mod writer_authority;
