//! `rusqlite` ベースの single-writer 永続化層です。
//! event-sourced な `events` テーブルを正として projection からセッションを復元します。
//! ADR 0012 に従い、provider / model ごとの usage を 1 分バケットへ downsample します。
//! SQLite は WAL、`synchronous=NORMAL`、`wal_autocheckpoint` で運用します。
//! writer は定期的な PASSIVE checkpoint とハード上限の検査を行います。
//! 起動時にも DB / WAL サイズを検査し、上限到達時の書き込みを制御します。
//! `watch_exclusions` は DB 副ファイルを監視対象から除き、自己参照を防止します。
//! ADR 0008 の credential 非永続化は、公開書き込み API の型付きレコードで保証します。
//!
//! # 公開境界
//!
//! 読み取りは [`Database`]、書き込みは [`StorageHandle`] を使用します。
//!
//! ```
//! let db = storage::Database::open_in_memory()?;
//! let sessions = db.restore_sessions()?;
//! assert!(sessions.is_empty());
//! # Ok::<(), storage::StorageError>(())
//! ```
//!
//! ```compile_fail,E0603
//! use storage::repo;
//! ```
//!
//! ```
//! let db = storage::Database::open_in_memory()?;
//! assert!(db.session("missing")?.is_none());
//! # Ok::<(), storage::StorageError>(())
//! ```
//!
//! ```compile_fail,E0603
//! use storage::repo::session::create;
//! ```
//!
//! ```
//! let db = storage::Database::open_in_memory()?;
//! assert!(db.events_all_ordered()?.is_empty());
//! # Ok::<(), storage::StorageError>(())
//! ```
//!
//! ```compile_fail,E0603
//! use storage::projection::reconcile;
//! ```
//!
//! ```compile_fail,E0616
//! let db = storage::Database::open_in_memory().unwrap();
//! let _ = db.conn;
//! ```
//!
//! ```compile_fail,E0532
//! fn unwrap_handle(handle: storage::StorageHandle) {
//!     let storage::StorageHandle(_) = handle;
//! }
//! ```

pub mod admin_audit;
mod startup_timing;
pub use startup_timing::{STARTUP_TIMING_LOG_TARGET, timed_startup_step};
pub mod artifact_refs;
mod body_ref;
mod body_store;
pub mod cloud_ledger;
mod codec;
pub mod config;
pub mod conversation_plan;
mod db;
mod diagnostic;
pub mod durable_tasks;
pub mod entity;
pub mod error;
pub mod eval_sample;
pub mod federation;
pub mod federation_link;
pub mod file_proposals;
pub mod github_binding;
pub mod github_candidate;
pub mod github_comment;
pub mod github_notice;
pub mod handoffs;
mod harness_notice_history;
pub mod history;
pub use harness_notice_history::{AdoptedHarnessNotice, HarnessNoticeSnapshot};
pub mod discord_candidate;
pub mod discord_delete;
pub mod discord_notice;
pub mod discord_reply;
pub mod discord_role;
#[cfg(feature = "goal-usage-test-support")]
pub mod goal_usage_test_support;
pub mod host_input;
pub mod improvement;
pub mod inspect;
pub mod issue_submissions;
pub mod lane_control;
pub mod lane_delivery;
pub mod lane_instructions;
pub mod lane_management;
pub mod lanes;
mod learning;
pub mod learning_jobs;
pub mod learning_progress;
pub mod lenient;
#[cfg(unix)]
mod live_read;
pub mod maintenance;
pub mod management;
pub mod memory;
mod migrations;
mod projection;
pub mod pull_request_auto_fix;
pub mod pull_requests;
pub mod question_refs;
mod read;
pub mod recovery;
pub mod ref_targets;
pub mod reminders;
mod replay_secrets;
pub use replay_secrets::scan_tool_input;
mod repo;
pub use repo::run_context::run_context_redactions;
pub mod resume_intent;
mod review;
mod run;
pub mod sidebar_projection;
pub mod task_queue;
pub mod thread_index;
mod thread_ledger_fence;
pub mod thread_retention;
pub mod thread_root_start;
pub mod thread_search;
pub mod thread_start;
pub mod threads;
pub mod usage;
mod writer;
pub use thread_ledger_fence::{CloseCleanupObservation, ThreadLedgerObservation};

pub use config::{HardLimits, LimitKind, StorageConfig};
pub use db::{Database, ns_to_system_time, system_time_to_ns, watch_exclusions};
pub use diagnostic::{
    DIAGNOSTIC_RETENTION_DAYS, DiagnosticCleanupScope, DiagnosticCleanupSummary,
    ESCALATION_AUDIT_RETENTION_DAYS,
};
pub use entity::CatalogUpdateRecord;
pub use error::{FailureClass, ReplaySecretFinding, StorageError};
pub use host_input::{
    CLOUD_RECOVERY_PREFIX, HOST_INPUT_EDIT_TEXT_BYTES, HOST_INPUT_PREVIEW_BYTES,
    HostChatSubmission, HostChatSubmissionEdit, HostChatSubmissionState, HostInputDraft,
    HostInputOrigin, HostInputPreview, HostInputProvenance, HostInputReceipt, HostInputStatus,
    HostInputTransition, HostInputWrite, INTAKE_UNVERIFIED, NoticeReceiptRow,
};
pub use maintenance::offline::{
    ExclusiveLeases, RecoveryStartupComplete, SharedLeases, improvement_lease, reclaim_lease,
    shared_with_wait, try_exclusive,
};
pub use maintenance::writer_leases::{DbWriterLease, WRITER_LEASE_WAIT, WriterLeases};
pub use migrations::backfill::{
    BackfillProgress, DEFAULT_BACKFILL_BATCH_ROWS, EventBackfillOptions, EventBackfillSummary,
};
pub use projection::{ReconcileSummary, SessionSnapshot};
pub use read::{
    LearningWindow, LearningWindowRun, RunContextHeader, RunContextMeta, StoredAgentMessage,
};
pub use repo::event::committed::{
    COMMITTED_SUBKINDS, EventStamp, event_stamps, for_each_committed_event_after,
    for_each_committed_event_of_run, max_committed_id,
};
pub use repo::event::deferred::{
    BodyFailure, BodyFailureClass, BodyRef, DeferredPage, DeferredRow, DeferredStoredEvent,
    MAX_RESOLVE_REFS, StoredEventFailure, StoredEventFailureReason, deferred_events_after,
    for_each_event_for_runs_deferred, for_each_event_ordered_deferred, resolve_bodies,
};
pub use repo::event::state_history::{RunStateHistory, StateTransition};
pub use repo::event::{EventPage, StoredEvent, StoredFormat};
pub use repo::run_messages::saved_children::{ChildSnapshotIdentity, ChildSnapshotMetadata};
pub use repo::user_questions::{
    GroupAnswerItem, GroupAnswered, LegacyPendingQuestions, LegacyQuestionCounts,
    MAX_ANSWER_BYTES as MAX_USER_ANSWER_BYTES,
};
pub use review::{AssistantReferenceRow, EvidenceAttachment, LineageEdge, ReviewEvidenceRow};
pub use run::{RunContextReceipt, RunContextRecord, RunLedgerEntry};
pub use writer::{
    HeldGlobalAdmission, MutationAdmission, StateChangeObserver, Storage, StorageHandle,
    StorageStatistics, THREAD_INDEX_LEASE_NS, ThreadIndexCounters, ThreadIndexJobStatus,
    UsageCommitObserver, WalWaitStatus,
};

/// A pause point in the conversation plan write, for tests of a stop around the commit.
#[cfg(feature = "plan-write-gate")]
pub mod plan_write_gate;

/// The SQL that collects the instructions left over from before they were withdrawn, for tests
/// that set such rows up at the latest schema.
#[cfg(feature = "test-support")]
pub const WITHDRAWAL_COLLECT_SQL: &str = migrations::WITHDRAWAL_COLLECT;

/// Full-body read instrumentation, available only to test consumers.
#[cfg(feature = "test-support")]
pub mod test_support;

/// Read-only format range accepted by this build, without opening a database.
pub fn supported_schema_versions() -> Result<std::ops::RangeInclusive<u32>, StorageError> {
    let maximum = u32::try_from(migrations::MIGRATIONS.len())
        .map_err(|_| StorageError::OutOfRange("migration count"))?;
    let minimum = migrations::MESSAGE_ROWS_VERSION
        .max(migrations::PROVENANCE_ROWS_VERSION)
        .max(migrations::EVENT_BODIES_VERSION);
    Ok(minimum..=maximum)
}

#[cfg(test)]
mod supported_schema_tests {
    #[test]
    fn supported_range_tracks_every_current_format_gate_at_the_lower_boundary() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrations::apply_migrations(&conn).unwrap();
        let range = super::supported_schema_versions().unwrap();
        conn.pragma_update(None, "user_version", range.start() - 1)
            .unwrap();
        assert!(crate::migrations::require_current_format(&conn).is_err());
        conn.pragma_update(None, "user_version", range.start())
            .unwrap();
        assert!(
            crate::migrations::require_current_format(&conn).is_ok(),
            "a newly added format gate must update the public supported range"
        );
        conn.pragma_update(None, "user_version", range.end() + 1)
            .unwrap();
        assert!(crate::migrations::require_current_format(&conn).is_err());
    }
}
