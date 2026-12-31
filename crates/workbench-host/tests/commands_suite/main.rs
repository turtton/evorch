//! Aggregated integration tests: one module per former test file.
//! Layout rules: .agents/skills/test-policy/SKILL.md, "Integration test layout".

#[path = "../common/mod.rs"]
mod common;
#[path = "../memory_reads/support.rs"]
mod support;

mod auth_login;
mod codex_draft_sign_in;
mod codex_issuer;
mod handle_command;
mod management_cas_parity;
mod management_updates;
mod settings_sign_in;
