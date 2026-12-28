//! Providers account-facing contracts and real-account probes: model discovery, Codex
//! subscription errors, and the ignored live checks of OpenCode Go and Sign in with ChatGPT.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod anthropic_model_display_names;
mod codex_subscription_errors;
mod opencode_go_live;
mod siwc_live;
