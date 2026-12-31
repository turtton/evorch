//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;

mod answers;
mod compaction;
mod conversation;
mod durable_receipts;
mod github_designation;
mod input_draft;
mod invocation;
mod list_skills;
mod namespaces;
mod provenance_prompt;
mod question_wake;
mod recovery_bindings;
