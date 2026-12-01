//! egui-free view models shared by the panes.

pub mod agent_features;
pub mod artifact_opener;
pub mod bindings;
pub mod commands;
pub mod composer;
pub mod context_inspector;
pub mod conversation_plan;
pub mod effort;
pub mod evaluations;
pub mod failure_text;
pub mod fuzzy;
pub mod lane_attention;
pub mod latest_job;
pub mod local_day;
pub mod model_attributes;
pub mod model_picker;
pub mod notifications;
pub mod provider_defaults;
pub mod provider_settings;
pub mod role_profiles;
pub mod role_settings;
pub mod routing_settings;
pub mod scoped_call;
pub mod self_improvement_settings;
pub mod telemetry;
pub mod transcript;
pub mod transcript_registry;
pub mod usage_stats;

pub mod subscription_provider;
pub mod subscription_quota;

#[cfg(test)]
#[path = "../../view-support/view_fixture.rs"]
pub(crate) mod view_fixture;
