//! Config section parsing, defaults and validation contracts.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod additional_roles;
mod adr0046_category_migration;
mod advisor_compatibility;
mod browser_tools;
mod budget;
mod cloud;
mod comment_checker;
mod core;
mod edit_tool;
mod eval;
mod excluded_models;
mod image_generation_guidance;
mod image_input;
mod model_attributes;
mod model_kinds;
mod openai_compatible_schema;
mod orchestration;
mod pricing;
mod provider_model_defaults;
mod pull_requests;
mod reasoning_replay;
mod role_chains;
mod role_profiles;
mod run_js_tools;
mod sandbox_settings;
mod self_improvement;
mod subscription_providers;
mod web_researcher_binding;
