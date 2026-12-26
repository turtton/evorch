//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;
#[path = "../memory_reads/support.rs"]
mod support;

mod context_message_measure;
mod context_preview_measure;
mod context_preview_reads;
mod context_window_reload;
mod diagnostics_reads;
mod diagnostics_wall;
mod evaluation_jobs;
mod evaluation_reads;
mod evaluation_trials;
mod improvement_reads;
mod maintenance_online;
mod memory_reads;
mod queries;
mod side_questions;
mod usage_requests_measure;
