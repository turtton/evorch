//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;

mod settings_bindings;
mod settings_features;
mod settings_project_profile;
mod settings_web_access;
