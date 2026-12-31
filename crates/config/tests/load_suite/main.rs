//! Config loading, layering, migration and schema contracts.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod auto_review_prompt;
mod chain_migration_precedence;
mod discord;
mod eval_overlay;
mod explicit_include;
mod github;
mod github_intake_production;
mod intake_category;
mod issue_submission;
mod load_candidate_text;
mod load_file_overrides;
mod load_layers;
mod mcp_config;
mod merge_required_checks;
mod migration_marker_visibility;
mod model_presets;
mod preset_resolver;
mod project_layout;
mod resident_sessions;
mod review_route_overlap;
mod schema_artifact;
mod sdk_fallback;
mod storage_thread_index;
mod strict_rejection;
mod tolerant_load;
