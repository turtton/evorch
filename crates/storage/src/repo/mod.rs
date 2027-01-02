//! 永続化エンティティごとのリポジトリを集約します。
//!
//! 各 repo 関数は single-writer 管理下の `Connection` でのみ使用すること。
//! 同一 DB ファイルを storage 外から直接開くと ADR 0012 の single-writer 規約が破綻します。

pub mod agent_run;
pub(crate) mod artifact_refs;
pub(crate) mod assistant_reference;
pub mod catalog;
pub(crate) mod cloud_dispatch;
pub(crate) mod cloud_environments;
pub(crate) mod cloud_ledger;
pub(crate) mod content_blobs;
pub(crate) mod conversation_plan;
pub(crate) mod discord_candidates;
pub(crate) mod discord_deletes;
pub(crate) mod discord_notices;
pub(crate) mod discord_replies;
pub(crate) mod discord_reports;
pub(crate) mod discord_roles;
pub(crate) mod discord_threads;
pub(crate) mod eval_sample;
pub mod event;
pub(crate) mod federation;
pub(crate) mod federation_link;
pub(crate) mod github_binding;
pub(crate) mod github_candidates;
pub(crate) mod github_comments;
pub(crate) mod github_notices;
pub(crate) mod host_chat_submission;
pub(crate) mod host_input_receipt;
pub(crate) mod lane_control;
pub(crate) mod lane_delivery;
pub(crate) mod lane_instructions;
pub(crate) mod lane_management;
pub(crate) mod lane_withdrawals;
pub(crate) mod lanes;
pub(crate) mod memory;
pub mod message;
pub mod metrics;
pub(crate) mod pull_request_auto_fix;
pub(crate) mod pull_requests;
pub(crate) mod question_refs;
pub(crate) mod ref_targets;
pub(crate) mod reminders;
pub(crate) mod review_evidence;
pub(crate) mod review_lineage;
pub mod run_context;
pub mod run_ledger;
pub(crate) mod run_messages;
pub mod session;
pub mod task;
pub(crate) mod thread_goal_usage;
pub(crate) mod thread_index;
#[cfg(test)]
mod thread_index_tests;
pub(crate) mod thread_retention;
pub(crate) mod thread_root_starts;
pub(crate) mod thread_start;
pub(crate) mod threads;
pub(crate) mod usage;
pub(crate) mod user_questions;

#[cfg(test)]
mod crud_tests;
