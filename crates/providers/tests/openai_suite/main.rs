//! Providers contracts for OpenAI-compatible, Kimi and model-listing transports.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

// Per-file helper modules (`support`, `common`, ...) are intentionally instantiated
// once per old test file, exactly as when each file was its own binary.
#![allow(clippy::duplicate_mod)]

mod generation_observation;
mod hosted_gateway_hardening;
mod hosted_gateway_quota;
mod hosted_gateways;
mod kimi_quota;
mod kimi_reasoning;
mod list_models_contract;
mod neuralwatt_web_search;
mod openai_compatible_contract;
mod openai_contract;
mod openai_output_limits;
mod openai_sse_failures;
mod openai_timeouts;
mod reasoning_replay_marks;
mod verify_connectivity;
mod video_read;
