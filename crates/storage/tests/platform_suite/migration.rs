//! SQLite スキーマ移行と接続設定の統合テスト。

use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::Connection;
#[path = "support/undo_v35.rs"]
mod undo_v35;

use storage::thread_index::{RequestFailure, RequestProgress};
use storage::{Database, Storage, StorageConfig, StorageError};
use tempfile::TempDir;
use undo_v35::{undo_v35, undo_v36, undo_v38, undo_v42};

fn latest_schema() -> u32 {
    *storage::supported_schema_versions().unwrap().end()
}

const EXPECTED_TABLES: [&str; 201] = [
    "cloud_environments",
    "cloud_restores",
    "cloud_incarnations",
    "cloud_start_ops",
    "cloud_start_outcomes",
    "cloud_waivers",
    "cloud_destroy_ops",
    "cloud_destroy_outcomes",
    "cloud_env_ends",
    "cloud_env_uses",
    "cloud_dispatches",
    "federation_link_identity",
    "federation_bindings",
    "federated_lanes",
    "federation_outbound",
    "federation_notices",
    "federated_questions",
    "federation_state",
    "federation_peers",
    "federation_lanes",
    "federation_journal",
    "federation_ops",
    "discord_threads",
    "discord_scan_state",
    "discord_delete_attempts",
    "discord_delete_pause",
    "discord_role_attempts",
    "discord_role_attempt_channels",
    "discord_role_pause",
    "discord_role_quiet",
    "discord_candidate_routes",
    "discord_candidates",
    "discord_candidate_posts",
    "discord_candidate_receipts",
    "discord_candidate_outcomes",
    "discord_candidate_budget",
    "discord_candidate_sources",
    "discord_intake_attention",
    "discord_notices",
    "discord_reply_attempts",
    "discord_reply_pause",
    "reminders",
    "issue_submission_drafts",
    "issue_submission_resolutions",
    "issue_submissions",
    "history_control",
    "history_run_state",
    "history_event_cuts",
    "history_messages",
    "history_message_sources",
    "history_pending_parts",
    "history_tool_starts",
    "thread_goal_usage_current",
    "cli_continuity_grants",
    "cli_continuity_clock",
    "recovery_graph_control",
    "recovery_graph_effects",
    "recovery_graph_thread_progress",
    "recovery_graph_thread_progress_v1",
    "restart_learning_inventory",
    "restart_learning_members",
    "restart_run_tools",
    "restart_transactions",
    "restart_expected_members",
    "restart_excluded_members",
    "restart_components",
    "restart_owner_progress",
    "pr_auto_fix_state",
    "pr_notices",
    "pr_auto_fix_limit_events",
    "thread_pull_request_state",
    "thread_pull_requests",
    "pull_request_snapshots",
    "thread_pull_request_candidates",
    "thread_pull_request_inheritance",
    "lane_state",
    "lane_handoffs",
    "lane_handoff_questions",
    "lane_management_receipts",
    "lanes",
    "lane_recovery_episodes",
    "lane_reports",
    "lane_delivery_keys",
    "lane_list_snapshots",
    "lane_list_snapshot_rows",
    "content_blobs",
    "content_blob_gc_queue",
    "content_blob_refs_event",
    "content_blob_refs_header",
    "content_blob_refs_message",
    "run_messages",
    "artifact_refs",
    "accepted_admin_operations",
    "admin_denials",
    "archive_blocker_cleanup_receipts",
    "gc_state",
    "gc_unknown_meta",
    "reclaim_jobs",
    "reclaim_oversized",
    "retention_binding",
    "retention_identity",
    "retention_staging",
    "retention_staging_state",
    "retention_unresolved",
    "run_ledger_delete_grants",
    "run_tombstones",
    "task_queue_delete_grants",
    "task_tombstones",
    "thread_tombstones",
    "learning_claims",
    "learning_claim_roots",
    "run_context_provenance",
    "run_message_provenance",
    "thread_index_runs",
    "conversation_blocks",
    "thread_index_state",
    "thread_index_lease",
    "thread_index_requests",
    "thread_index_request_targets",
    "host_input_receipts",
    "threads",
    "thread_runs",
    "eval_samples",
    "thread_start_states",
    "thread_start_untracked",
    "thread_root_starts",
    "assistant_references",
    "review_evidence",
    "review_lineage_edges",
    "usage_requests",
    "usage_run_threads",
    "usage_daily",
    "improvement_candidates",
    "improvement_intake",
    "improvement_file_proposals",
    "improvement_observations",
    "user_questions",
    "user_question_links",
    "user_question_refs",
    "user_question_supersessions",
    "user_question_wake",
    "github_intake_state",
    "github_binding_state",
    "github_poll_state",
    "github_scan_state",
    "github_notices",
    "github_wake_slots",
    "github_candidate_routes",
    "github_candidates",
    "github_candidate_receipts",
    "github_candidate_budget",
    "github_intake_inbox",
    "github_comment_attempts",
    "run_ledger",
    "run_contexts",
    "task_queue_ledger",
    "memory_ledger",
    "memory_entries",
    "memory_fts",
    "memory_fts_data",
    "memory_fts_idx",
    "memory_fts_docsize",
    "memory_fts_config",
    "task_links",
    "agent_runs",
    "catalog_updates",
    "downsampled_metrics",
    "events",
    "event_session_bytes",
    "event_day_bytes",
    "messages",
    "sessions",
    "tasks",
    "lane_closes",
    "lane_stall_episodes",
    "lane_verifications",
    "lane_forward_receipts",
    "lane_question_routes",
    "lane_notifications",
    "lane_delivery_destinations",
    "host_chat_submissions",
    "lane_instructions",
    "lane_instruction_receipts",
    "lane_instruction_withdrawals",
    "resume_intents",
    "recovery_manifests",
    "recovery_members",
    "recovery_claims",
    "recovery_claim_members",
    "learning_jobs",
    "learning_progress",
    "learning_progress_runs",
    "learning_progress_messages",
    "learning_job_evidence",
    "learning_job_staging",
    "learning_job_publications",
    "learning_attempt_receipts",
    "conversation_plans",
    "conversation_plan_nodes",
    "conversation_plan_history",
    "conversation_plan_links",
];

const EXPECTED_INDICES: [&str; 177] = [
    "cloud_destroy_ops_auto_once",
    "cloud_destroy_ops_env",
    "cloud_destroy_ops_thread",
    "cloud_destroy_ops_unattributed",
    "federated_lanes_remote",
    "federated_lanes_lead",
    "federation_outbound_pending",
    "federation_journal_lane",
    "discord_threads_thread",
    "discord_delete_budget",
    "discord_delete_target_taken",
    "discord_role_member_busy",
    "discord_role_budget",
    "discord_role_attempt_channels_channel",
    "discord_role_quiet_open",
    "discord_role_quiet_member",
    "discord_candidates_waiting",
    "discord_candidates_intake",
    "discord_reply_target_taken",
    "discord_reply_budget",
    "discord_notices_pending",
    "discord_notices_thread",
    "discord_scan_state_thread",
    "idx_issue_submission_previews",
    "idx_issue_submission_problem",
    "reminder_creation",
    "reminder_due",
    "reminder_history",
    "reminder_undelivered",
    "reminder_agent_registrations",
    "reminder_receiver",
    "reminder_series_index",
    "reminder_series_open",
    "lane_notifications_reminder",
    "pr_auto_fix_destination",
    "lane_recovery_destination",
    "lane_recovery_saved_root",
    "lane_management_projection_pending",
    "recovery_claim_members_run",
    "idx_retention_questions_root_pending",
    "idx_events_goal_by_run",
    "idx_events_state_changed_by_run",
    "host_input_receipts_run_accepted",
    "host_chat_submissions_run_accepted",
    "idx_history_discovery",
    "idx_history_merge",
    "cli_continuity_live",
    "cli_continuity_by_restart",
    "learning_jobs_state",
    "idx_conversation_plan_nodes_ord",
    "idx_conversation_plan_links_leaf",
    "idx_conversation_plan_links_plan",
    "restart_expected_run",
    "recovery_members_run",
    "recovery_claim_prepared",
    "lane_recovery_active_destination",
    "lane_handoff_questions_operation",
    "pr_notices_destination",
    "pr_notices_budget",
    "lane_management_receipts_lane",
    "lane_verifications_lane",
    "lane_closes_lane",
    "lane_close_projection_pending",
    "lane_close_archive_due",
    "lane_forward_receipts_lane",
    "idx_thread_pull_requests_active_key",
    "idx_thread_pull_requests_key",
    "idx_thread_pull_request_inheritance_pending",
    "idx_content_blob_refs_event_blob",
    "idx_lanes_lead_activity",
    "idx_lanes_lead_id",
    "idx_lanes_origin",
    "idx_lanes_retention_root",
    "idx_lanes_unstarted",
    "idx_lane_list_snapshots_lead",
    "idx_content_blob_refs_header_blob",
    "idx_content_blob_refs_message_blob",
    "idx_artifact_refs_sha",
    "idx_admin_denials_window",
    "idx_admin_operations_finished",
    "idx_admin_operations_pending",
    "idx_admin_operations_restart",
    "idx_artifact_refs_thread_artifact",
    "idx_assistant_references_source",
    "idx_events_orchestrator_unattributed",
    "idx_retention_staging_member",
    "idx_run_contexts_chat_thread",
    "idx_reclaim_jobs_runnable",
    "idx_reclaim_jobs_waiting",
    "idx_reclaim_jobs_state",
    "idx_reclaim_oversized_order",
    "idx_run_tombstones_family",
    "idx_task_tombstones_family",
    "idx_tasks_parent_run",
    "idx_thread_tombstones_family",
    "idx_threads_archived",
    "idx_threads_archived_by_id",
    "idx_threads_escalation_source",
    "idx_threads_root_run",
    "learning_claims_day",
    "learning_progress_thread",
    "learning_claim_roots_run",
    "idx_thread_index_runs_work",
    "idx_thread_index_runs_archived_pending",
    "idx_thread_index_runs_retention",
    "idx_thread_index_runs_retry",
    "idx_conversation_blocks_kind",
    "idx_thread_index_request_targets_run",
    "idx_thread_index_requests_state_created",
    "idx_events_durable_retention",
    "idx_events_durable_retention_scan",
    "idx_events_task_lifecycle",
    "host_input_receipts_run",
    "host_input_receipts_seq",
    "host_chat_submissions_run",
    "idx_threads_project_updated",
    "idx_threads_parent",
    "idx_thread_runs_thread",
    "idx_thread_runs_thread_run",
    "idx_run_contexts_parent",
    "idx_usage_requests_parent",
    "idx_usage_requests_parent_run",
    "idx_thread_start_states_captured",
    "thread_root_starts_thread",
    "github_binding_state_thread",
    "github_notices_binding",
    "github_notices_thread",
    "github_wake_slots_claimed",
    "github_candidates_binding",
    "github_candidates_lead",
    "github_candidates_thread",
    "github_candidates_item",
    "github_candidate_receipts_run",
    "github_intake_inbox_binding",
    "github_intake_inbox_thread",
    "github_intake_inbox_state",
    "review_evidence_id",
    "review_evidence_target",
    "review_evidence_root",
    "review_lineage_edges_parent",
    "idx_usage_requests_at",
    "idx_usage_requests_run",
    "idx_improvement_intake_dedup",
    "idx_improvement_intake_daily",
    "idx_improvement_file_proposals_project",
    "idx_improvement_file_proposals_target",
    "idx_improvement_candidates_dedup",
    "idx_improvement_candidates_status",
    "user_questions_run",
    "user_questions_root",
    "user_questions_pending",
    "user_question_links_run",
    "user_question_supersessions_thread",
    "idx_run_ledger_run",
    "idx_eval_trace_identity",
    "idx_eval_trace_project",
    "idx_memory_ledger_entry",
    "idx_memory_entries_project_status",
    "idx_memory_entries_scope_status",
    "idx_task_links_blocked",
    "idx_agent_runs_session_id",
    "idx_events_kind_subkind_id",
    "idx_events_run_id",
    "idx_events_unbackfilled",
    "idx_events_blank_subkind",
    "idx_events_wall_clock",
    "idx_events_diagnostic_retention",
    "idx_messages_session_created",
    "idx_sessions_status",
    "idx_tasks_session_id",
    "lane_notifications_pending",
    "lane_notifications_lane_pending",
    "lane_question_routes_lane",
    "lane_routes_responder",
    "lane_instruction_receipts_lane",
    "lane_instruction_withdrawals_lane",
    "lane_instruction_withdrawals_not_yet",
];

fn database_path(temp_dir: &TempDir) -> std::path::PathBuf {
    temp_dir.path().join("storage.db")
}

fn config_for(path: &Path) -> StorageConfig {
    StorageConfig {
        db_path: path.to_path_buf(),
        ..StorageConfig::default()
    }
}

fn schema_objects(connection: &Connection, object_type: &str) -> BTreeSet<String> {
    let mut statement = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = ?1 AND name NOT LIKE 'sqlite_%'")
        .expect("sqlite_master query must prepare");
    statement
        .query_map([object_type], |row| row.get(0))
        .expect("sqlite_master query must execute")
        .collect::<Result<_, _>>()
        .expect("schema names must decode")
}

#[test]
fn fresh_open_applies_latest_schema() {
    // Given: 空の一時ディレクトリに置くデータベースパス
    let temp_dir = TempDir::new().expect("temporary directory must be created");
    let path = database_path(&temp_dir);

    // When: データベースを初めて開く
    let database = Database::open(&config_for(&path)).expect("fresh database must open");

    // Then: 最新版の定義済みテーブル・インデックスが作成される
    let connection = Connection::open(path).expect("migrated database must reopen");
    assert_eq!(
        database.pragma_i64("user_version").unwrap(),
        i64::from(latest_schema())
    );
    assert_eq!(
        schema_objects(&connection, "table"),
        EXPECTED_TABLES.into_iter().map(String::from).collect()
    );
    assert_eq!(
        schema_objects(&connection, "index"),
        EXPECTED_INDICES.into_iter().map(String::from).collect()
    );
    let triggers = schema_objects(&connection, "trigger");
    assert!(triggers.contains("run_ledger_no_replace"));
    assert!(triggers.contains("thread_start_untracked_replayable"));
    assert!(triggers.contains("eval_samples_replayable"));
}

#[test]
fn v67_drops_the_retired_todo_column_from_lane_handoffs() {
    // Given: a fresh database at the latest schema
    let temp_dir = TempDir::new().expect("temporary directory must be created");
    let path = database_path(&temp_dir);
    Database::open(&config_for(&path)).expect("fresh database must open");

    // Then: the handoff row no longer has a place for a todo list
    let connection = Connection::open(path).expect("migrated database must reopen");
    let columns: Vec<String> = connection
        .prepare("SELECT name FROM pragma_table_info('lane_handoffs')")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!columns.is_empty());
    assert!(
        !columns.iter().any(|name| name == "todo_json"),
        "{columns:?}"
    );
}

#[test]
fn v68_lets_a_reindex_request_register_before_it_is_visible() {
    // Given: a fresh database at the latest schema
    let temp_dir = TempDir::new().expect("temporary directory must be created");
    let path = database_path(&temp_dir);
    Database::open(&config_for(&path)).expect("fresh database must open");
    let connection = Connection::open(path).expect("migrated database must reopen");
    let insert = |id: &str, state: &str, finished: Option<i64>| {
        connection.execute(
            "INSERT INTO thread_index_requests(request_id, include_evicted, state, \
             failure_reason, created_at_ns, finished_at_ns) VALUES (?1, 0, ?2, NULL, 1, ?3)",
            rusqlite::params![id, state, finished],
        )
    };

    // Then: a registering request is unfinished like a pending one, and a finished
    // state still needs its finish time
    insert("registering", "registering", None).expect("registering has no finish time");
    insert("pending", "pending", None).expect("pending has no finish time");
    assert!(insert("registering-finished", "registering", Some(2)).is_err());
    assert!(insert("completed-unfinished", "completed", None).is_err());
    assert!(insert("unknown", "unknown", None).is_err());
    insert("completed", "completed", Some(2)).expect("completed has a finish time");
}

#[test]
fn a_registering_request_is_not_observable_through_the_status_query() {
    // Given: an open storage and, written by another connection after it opened, a
    // request that is still registering, a pending one and a cancelled one (rows left
    // from before the open would be closed by the start-up sweep instead)
    let temp_dir = TempDir::new().expect("temporary directory must be created");
    let path = database_path(&temp_dir);
    drop(Database::open(&config_for(&path)).expect("fresh database must open"));
    let storage = Storage::open(config_for(&path)).expect("storage must open");
    let handle = storage.handle();
    let connection = Connection::open(&path).expect("migrated database must reopen");
    for (id, state, finished) in [
        ("registering", "registering", None),
        ("pending", "pending", None),
        ("cancelled", "cancelled", Some(2_i64)),
    ] {
        connection
            .execute(
                "INSERT INTO thread_index_requests(request_id, include_evicted, state, \
                 created_at_ns, finished_at_ns) VALUES (?1, 0, ?2, 1, ?3)",
                rusqlite::params![id, state, finished],
            )
            .expect("request must insert");
    }
    drop(connection);

    // When: the public status query asks about each
    let status = |id: &str| handle.thread_index_request_status(id, 10);

    // Then: the registering request is unknown, never reported as cancelled
    assert_eq!(
        status("registering").map(|status| status.progress),
        Err(RequestFailure::InvalidArguments)
    );
    assert!(matches!(
        status("pending").expect("pending is observable").progress,
        RequestProgress::Pending(_)
    ));
    assert!(matches!(
        status("cancelled")
            .expect("cancelled is observable")
            .progress,
        RequestProgress::Cancelled
    ));
    // and cancelling it by id cannot touch a registration in progress
    assert_eq!(
        handle
            .cancel_thread_index_request("registering", 11)
            .map(|status| status.progress),
        Err(RequestFailure::InvalidArguments)
    );
    storage.close();
}

#[test]
fn reopening_latest_database_is_idempotent() {
    // Given: 最新版へ移行済みのデータベース
    let temp_dir = TempDir::new().expect("temporary directory must be created");
    let path = database_path(&temp_dir);
    drop(Database::open(&config_for(&path)).expect("fresh database must open"));

    // When: 同じファイルを再度開く
    drop(Database::open(&config_for(&path)).expect("migrated database must reopen"));

    // Then: スキーマは重複せず最新版のまま維持される
    let connection = Connection::open(path).expect("database must remain readable");
    assert_eq!(
        connection
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .expect("user_version must be readable"),
        latest_schema()
    );
    assert_eq!(
        schema_objects(&connection, "table").len(),
        EXPECTED_TABLES.len()
    );
    assert_eq!(
        schema_objects(&connection, "index").len(),
        EXPECTED_INDICES.len()
    );
}

#[test]
fn newer_schema_version_is_rejected() {
    // Given: サポート外の user_version を持つデータベース
    let temp_dir = TempDir::new().expect("temporary directory must be created");
    let path = database_path(&temp_dir);
    let connection = Connection::open(&path).expect("raw database must open");
    connection
        .pragma_update(None, "user_version", latest_schema() + 1)
        .expect("user_version must be writable");
    drop(connection);

    // When: ストレージ層から開く
    let error = Database::open_unchecked(&config_for(&path)).expect_err("newer schema must fail");

    // Then: 検出値と対応可能値を含むエラーになる
    assert_eq!(
        error,
        StorageError::SchemaTooNew {
            found: latest_schema() + 1,
            supported: latest_schema(),
        }
    );
}

#[test]
fn open_initializes_required_pragmas() {
    // Given: 新規データベースの設定
    let temp_dir = TempDir::new().expect("temporary directory must be created");
    let path = database_path(&temp_dir);

    // When: ストレージ接続を開く
    let database = Database::open_unchecked(&config_for(&path)).expect("database must open");

    // Then: 接続単位の必須 PRAGMA が設定される
    assert_eq!(database.pragma_string("journal_mode").unwrap(), "wal");
    assert_eq!(database.pragma_i64("synchronous").unwrap(), 1);
    assert_eq!(database.pragma_i64("wal_autocheckpoint").unwrap(), 1_000);
    assert_eq!(database.pragma_i64("foreign_keys").unwrap(), 1);
}

#[test]
fn v2_upgrade_preserves_existing_tasks_and_events() {
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    let connection = Connection::open(&path).unwrap();
    let sql = include_str!("../../src/migrations/sql.rs");
    for migration in sql.split("r#\"").skip(1) {
        connection
            .execute_batch(migration.split("\"#;").next().unwrap())
            .unwrap();
    }
    connection.pragma_update(None, "user_version", 2).unwrap();
    connection
        .execute(
            "INSERT INTO tasks VALUES('existing',NULL,'running',10,20)",
            [],
        )
        .unwrap();
    drop(connection);
    let database = Database::open_unchecked(&config_for(&path)).unwrap();
    assert_eq!(
        database.task("existing").unwrap().unwrap().status,
        storage::entity::TaskStatus::Running
    );
    assert_eq!(
        database.pragma_i64("user_version").unwrap(),
        i64::from(latest_schema())
    );
}

#[test]
fn v6_upgrade_protects_existing_ledger_rows_from_replace() {
    // Given: the shipped v6 ledger schema with a persisted row.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    let connection = Connection::open(&path).unwrap();
    for migration in include_str!("../../src/migrations/sql.rs")
        .split("r#\"")
        .skip(1)
    {
        connection
            .execute_batch(migration.split("\"#;").next().unwrap())
            .unwrap();
    }
    for migration in [
        include_str!("../../src/migrations/v3.sql"),
        include_str!("../../src/migrations/v4.sql"),
        include_str!("../../src/migrations/v5.sql"),
    ] {
        connection.execute_batch(migration).unwrap();
    }
    connection
        .execute_batch(include_str!("../../src/migrations/v6.sql"))
        .unwrap();
    connection.pragma_update(None, "user_version", 6).unwrap();
    connection
        .execute("INSERT INTO run_ledger VALUES (1, 'a', 'original', 10)", [])
        .unwrap();
    drop(connection);

    // When: opening the existing database applies the remaining migrations.
    let database = Database::open_unchecked(&config_for(&path)).unwrap();

    // Then: the migrated row is protected even without recursive triggers.
    assert_eq!(
        database.pragma_i64("user_version").unwrap(),
        i64::from(latest_schema())
    );
    let connection = Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "recursive_triggers", 0)
        .unwrap();
    let error = connection
        .execute("REPLACE INTO run_ledger VALUES (1, 'b', 'changed', 20)", [])
        .unwrap_err();
    assert!(
        matches!(error, rusqlite::Error::SqliteFailure(code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER)
    );
    let entries = database.run_ledger_all().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (
            entries[0].seq,
            entries[0].run_id.as_str(),
            entries[0].body.as_str(),
            entries[0].created_at_ns
        ),
        (1, "a", "original", 10)
    );
}

#[test]
fn v8_extends_tasks_with_durable_columns_and_widened_check() {
    // Given: a fresh database path.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    // When: opening migrates to the latest schema.
    let database = Database::open_unchecked(&config_for(&path)).unwrap();
    let connection = Connection::open(&path).unwrap();
    // Then: all durable columns and statuses are supported.
    assert_eq!(
        database.pragma_i64("user_version").unwrap(),
        i64::from(latest_schema())
    );
    let columns: BTreeSet<String> = connection
        .prepare("PRAGMA table_info(tasks)")
        .unwrap()
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for column in [
        "parent_run_id",
        "input_json",
        "progress_json",
        "last_artifact_json",
        "failure_reason",
        "attempts",
        "heartbeat_at_ns",
    ] {
        assert!(columns.contains(column), "missing {column}");
    }
    assert!(!columns.contains("resume_cursor_json"));
    for status in [
        "pending",
        "queued",
        "running",
        "blocked",
        "retrying",
        "completed",
        "cancelled",
        "failed",
    ] {
        connection
            .execute(
                "INSERT INTO tasks(id,status,created_at_ns,updated_at_ns) VALUES(?1,?1,0,0)",
                [status],
            )
            .unwrap();
        assert_eq!(
            database.task(status).unwrap().unwrap().status.as_str(),
            status
        );
    }
    assert!(connection.execute("INSERT INTO tasks(id,status,created_at_ns,updated_at_ns) VALUES('bad','unknown',0,0)", []).is_err());
}

#[path = "migration/durable.rs"]
mod durable;

#[path = "migration/stopped.rs"]
mod stopped;

#[path = "migration/accounting.rs"]
mod accounting;

#[test]
fn v16_backfills_candidate_occurrence_tracking() {
    // Given: a v15 database holding candidates with and without a run.
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("v15.db");
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
            "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
             DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
             ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
             DROP TABLE IF EXISTS eval_samples;
             DROP TABLE IF EXISTS thread_start_untracked;
             DROP TABLE IF EXISTS thread_start_states;
             DROP TABLE IF EXISTS assistant_references;
             DROP TABLE IF EXISTS review_evidence;
             DROP TABLE IF EXISTS review_lineage_edges;
             ALTER TABLE usage_requests DROP COLUMN service_tier;
             ALTER TABLE improvement_candidates DROP COLUMN occurrences;
             ALTER TABLE improvement_candidates DROP COLUMN last_seen_at_ns;
             ALTER TABLE improvement_candidates DROP COLUMN recent_run_ids;
             INSERT INTO improvement_candidates
               (candidate_id, project, created_at_ns, source, code, severity,
                title, evidence, dedup_key, run_id)
             VALUES ('with-run', 'p', 7, 'diagnostic', 'NoProgress', 'warning', 't', 'e', 'k1', 'run-1'),
                    ('no-run', 'p', 9, 'lesson', 'LessonPromoted', 'info', 't', 'e', 'k2', NULL);",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 15).unwrap();
    drop(connection);

    // When: the current schema opens it.
    let database = Database::open_unchecked(&config_for(&path)).unwrap();

    // Then: each candidate counts once, was last seen at creation and lists its run.
    let with_run = database.improvement_candidate("with-run").unwrap().unwrap();
    assert_eq!(
        (
            with_run.occurrences,
            with_run.last_seen_at_ns,
            with_run.recent_run_ids
        ),
        (1, 7, vec!["run-1".to_owned()])
    );
    let no_run = database.improvement_candidate("no-run").unwrap().unwrap();
    assert_eq!(
        (
            no_run.occurrences,
            no_run.last_seen_at_ns,
            no_run.recent_run_ids
        ),
        (1, 9, Vec::<String>::new())
    );
}

#[test]
fn v17_adds_review_storage_to_v16_without_changing_existing_data() {
    // Given: a v16 database with existing data and no review tables.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
        "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
         DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
         ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
         DROP TABLE IF EXISTS eval_samples;
         DROP TABLE IF EXISTS thread_start_untracked;
         DROP TABLE IF EXISTS thread_start_states;
         DROP TABLE IF EXISTS assistant_references;
         DROP TABLE IF EXISTS review_evidence;
         DROP TABLE IF EXISTS review_lineage_edges;
         ALTER TABLE usage_requests DROP COLUMN service_tier;
         INSERT INTO run_ledger(run_id, body, created_at_ns) VALUES ('existing', 'keep me', 7);
         INSERT INTO run_contexts VALUES ('existing', 'worker', 'name', NULL, '{}', '[]', '[]', 'Done', 1, 9);"
    ).unwrap();
    connection.pragma_update(None, "user_version", 16).unwrap();
    drop(connection);

    // When: opening applies v17 and reopening is idempotent.
    for _ in 0..2 {
        let database = Database::open_unchecked(&config_for(&path)).unwrap();
        assert_eq!(
            database.pragma_i64("user_version").unwrap(),
            i64::from(latest_schema())
        );
        assert_eq!(database.run_ledger("existing").unwrap()[0].body, "keep me");
        let connection = Connection::open(&path).unwrap();
        // The row survives with its header (the old conversation column is gone).
        assert_eq!(
            connection
                .query_row(
                    "SELECT name FROM run_contexts WHERE run_id = 'existing'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "name"
        );
        assert_eq!(
            schema_objects(&connection, "table"),
            EXPECTED_TABLES.into_iter().map(String::from).collect()
        );
        assert_eq!(
            schema_objects(&connection, "index"),
            EXPECTED_INDICES.into_iter().map(String::from).collect()
        );
    }
}

#[test]
fn v18_adds_assistant_references_without_rewriting_note_revisions() {
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
        "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
         DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
         ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
         DROP TABLE eval_samples;
         DROP TABLE thread_start_untracked;
         DROP TABLE thread_start_states;
         DROP TABLE assistant_references;
         ALTER TABLE usage_requests DROP COLUMN service_tier;
         INSERT INTO run_ledger(run_id, body, created_at_ns) VALUES ('existing', 'complete note', 7);"
    ).unwrap();
    connection.pragma_update(None, "user_version", 17).unwrap();
    drop(connection);
    let database = Database::open_unchecked(&config_for(&path)).unwrap();
    assert_eq!(
        database.pragma_i64("user_version").unwrap(),
        i64::from(latest_schema())
    );
    assert_eq!(
        database
            .latest_run_ledger("existing")
            .unwrap()
            .unwrap()
            .body,
        "complete note"
    );
    assert!(database.assistant_reference("missing").unwrap().is_none());
}

#[test]
fn v20_adds_thread_start_storage_without_changing_existing_data() {
    // Given: a v19 database with existing data and no thread start tables.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
            "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
             DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
             ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
             DROP TABLE eval_samples;
             DROP TABLE thread_start_untracked;
             DROP TABLE thread_start_states;
             INSERT INTO run_ledger(run_id, body, created_at_ns) VALUES ('existing', 'keep me', 7);",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 19).unwrap();
    drop(connection);

    // When: opening applies v20 and reopening is idempotent.
    for _ in 0..2 {
        let database = Database::open_unchecked(&config_for(&path)).unwrap();

        // Then: earlier data stays and the thread start schema is complete.
        assert_eq!(
            database.pragma_i64("user_version").unwrap(),
            i64::from(latest_schema())
        );
        assert_eq!(database.run_ledger("existing").unwrap()[0].body, "keep me");
        assert!(database.thread_start_state("missing").unwrap().is_none());
        let connection = Connection::open(&path).unwrap();
        assert_eq!(
            schema_objects(&connection, "table"),
            EXPECTED_TABLES.into_iter().map(String::from).collect()
        );
        assert_eq!(
            schema_objects(&connection, "index"),
            EXPECTED_INDICES.into_iter().map(String::from).collect()
        );
    }
}

#[test]
fn v21_adds_head_ref_and_keeps_earlier_thread_starts_without_one() {
    // Given: a v20 database holding a replayable thread start without the head ref column.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
            "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
             DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
             ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
             DROP TABLE eval_samples;
             ALTER TABLE thread_start_states DROP COLUMN head_ref;
             INSERT INTO thread_start_states (thread_id, root_run_id, project_root, repo_prefix, \
             head_commit, diff, captured_at_ns, replayable, reason) \
             VALUES ('old', 'run-1', '/repo', '', 'abc', x'', 7, 1, NULL);",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 20).unwrap();
    drop(connection);

    // When: opening applies v21 and reopening is idempotent.
    for _ in 0..2 {
        let database = Database::open_unchecked(&config_for(&path)).unwrap();

        // Then: the earlier start reads back with an unknown head ref.
        assert_eq!(
            database.pragma_i64("user_version").unwrap(),
            i64::from(latest_schema())
        );
        let state = database.thread_start_state("old").unwrap().unwrap();
        let storage::thread_start::ThreadStartCapture::Replayable(snapshot) = state.capture else {
            panic!("expected a replayable start");
        };
        assert_eq!(snapshot.head_commit, "abc");
        assert_eq!(snapshot.head_ref, None);
    }
}

#[test]
fn v22_adds_eval_samples_without_changing_thread_starts() {
    // Given: a v21 database holding a replayable thread start and no sample table.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
            "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
             DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
             ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
             ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
             DROP TABLE eval_samples;
             INSERT INTO thread_start_states (thread_id, root_run_id, project_root, repo_prefix, \
             head_commit, diff, captured_at_ns, replayable, reason) \
             VALUES ('old', 'run-1', '/repo', '', 'abc', x'', 7, 1, NULL);",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 21).unwrap();
    drop(connection);

    // When: opening applies v22 and reopening is idempotent.
    for _ in 0..2 {
        let database = Database::open_unchecked(&config_for(&path)).unwrap();

        // Then: the start stays and the sample schema is complete.
        assert_eq!(
            database.pragma_i64("user_version").unwrap(),
            i64::from(latest_schema())
        );
        assert!(database.thread_start_state("old").unwrap().is_some());
        assert!(database.eval_samples().unwrap().is_empty());
        let connection = Connection::open(&path).unwrap();
        assert_eq!(
            schema_objects(&connection, "table"),
            EXPECTED_TABLES.into_iter().map(String::from).collect()
        );
        assert!(schema_objects(&connection, "trigger").contains("eval_samples_replayable"));
    }
}

#[test]
fn v23_adds_reopening_metadata_and_drops_task_resume_cursor() {
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
        "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
         DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
         ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
         INSERT INTO improvement_candidates
           (candidate_id, project, created_at_ns, source, code, severity, title, evidence, dedup_key)
         VALUES ('existing', 'p', 7, 'diagnostic', 'NoProgress', 'warning', 'title', 'evidence', 'key');
         INSERT INTO tasks (id, status, created_at_ns, updated_at_ns, resume_cursor_json)
         VALUES ('task', 'running', 1, 2, 'legacy-cursor');"
    ).unwrap();
    connection.pragma_update(None, "user_version", 22).unwrap();
    drop(connection);
    for _ in 0..2 {
        let database = Database::open_unchecked(&config_for(&path)).unwrap();
        assert_eq!(
            database.pragma_i64("user_version").unwrap(),
            i64::from(latest_schema())
        );
        let candidate = database.improvement_candidate("existing").unwrap().unwrap();
        assert_eq!(candidate.reopened_count, 0);
        assert_eq!(candidate.reopened_at_ns, None);
        assert_eq!(candidate.evidence, "evidence");
        let connection = Connection::open(&path).unwrap();
        let columns: BTreeSet<String> = connection
            .prepare("PRAGMA table_info(tasks)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!columns.contains("resume_cursor_json"));
        let task: (String, i64, i64) = connection
            .query_row(
                "SELECT status, created_at_ns, updated_at_ns FROM tasks WHERE id = 'task'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(task, ("running".into(), 1, 2));
        let reopened_column: (String, i64, String) = connection.query_row(
            "SELECT type, [notnull], dflt_value FROM pragma_table_info('improvement_candidates') WHERE name = 'reopened_count'", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(reopened_column, ("INTEGER".into(), 1, "0".into()));
        let timestamp_column: (String, i64) = connection.query_row(
            "SELECT type, [notnull] FROM pragma_table_info('improvement_candidates') WHERE name = 'reopened_at_ns'", [],
            |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(timestamp_column, ("INTEGER".into(), 0));
    }
}

#[test]
fn v24_adds_threads_backfilled_from_v23_runs_and_read_only_needs_the_upgrade() {
    // Given: a v23 database holding a named conversation root and its child.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
            "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             DROP TABLE threads; DROP TABLE thread_runs;
             DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
             INSERT INTO run_contexts VALUES ('run-1', 'worker', 'chat:Worker:t-1', NULL,
                 '{\"project_root\":\"/repo\"}', '[]', '[]', 'Done', 1, 7);
             INSERT INTO run_contexts VALUES ('run-2', 'explore', 'explore', 'run-1',
                 '{}', '[]', '[]', 'Done', 1, 9);",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 23).unwrap();
    drop(connection);

    // When: a read-only open is attempted before the upgrade.
    let error = Database::open_read_only(&path).unwrap_err();
    // Then: it refuses the old conversation format without migrating it.
    assert!(
        matches!(&error, StorageError::ConversionRequired { found: 23, .. }),
        "{error:?}"
    );

    // When: the current schema opens it, twice.
    for _ in 0..2 {
        let database = Database::open_unchecked(&config_for(&path)).unwrap();
        assert_eq!(
            database.pragma_i64("user_version").unwrap(),
            i64::from(latest_schema())
        );
    }

    // Then: the schema is complete, read-only access works and the runs are a thread.
    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        schema_objects(&connection, "table"),
        EXPECTED_TABLES.into_iter().map(String::from).collect()
    );
    assert_eq!(
        schema_objects(&connection, "index"),
        EXPECTED_INDICES.into_iter().map(String::from).collect()
    );
    let database = Database::open_read_only(&path).unwrap();
    let thread = database.thread("t-1").unwrap().unwrap();
    assert_eq!(
        (
            thread.project_root.as_deref(),
            thread.root_run_id.as_deref()
        ),
        (Some("/repo"), Some("run-1"))
    );
    assert_eq!(
        database
            .thread_of_run("run-2")
            .unwrap()
            .map(|run| run.depth),
        Some(1)
    );
}

#[test]
fn v25_adds_host_input_receipts_and_keeps_v24_run_contexts() {
    // Given: a v24 database holding a saved run context.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection.execute_batch(
            "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
             DROP TABLE host_input_receipts;
             ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
             INSERT INTO run_contexts VALUES ('run-1', 'worker', 'chat:Worker:t-1', NULL,
                 '{}', '[]', '[]', 'Done', 1, 7);",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 24).unwrap();
    drop(connection);

    // When: the current schema opens it, twice.
    for _ in 0..2 {
        let database = Database::open_unchecked(&config_for(&path)).unwrap();
        assert_eq!(
            database.pragma_i64("user_version").unwrap(),
            i64::from(latest_schema())
        );
        // Then: the old snapshot has no host inputs and no receipts.
        let host_inputs: String = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT host_inputs_json FROM run_contexts WHERE run_id = 'run-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(host_inputs, "[]");
        assert!(
            database
                .host_input_receipts_for_run("run-1")
                .unwrap()
                .is_empty()
        );
    }
    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        schema_objects(&connection, "table"),
        EXPECTED_TABLES.into_iter().map(String::from).collect()
    );
    assert_eq!(
        schema_objects(&connection, "index"),
        EXPECTED_INDICES.into_iter().map(String::from).collect()
    );
}

#[test]
fn failed_v25_migration_rolls_back_its_ddl_and_keeps_the_version() {
    // Given: a v24 database whose run_contexts already has the v25 column, so
    // the migration's last statement fails after creating the receipt table.
    let dir = TempDir::new().unwrap();
    let path = database_path(&dir);
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("DROP TABLE host_input_receipts;")
        .unwrap();
    connection.pragma_update(None, "user_version", 24).unwrap();
    drop(connection);

    // When: opening applies v25.
    let Err(error) = Database::open_unchecked(&config_for(&path)) else {
        panic!("v25 must fail");
    };

    // Then: the error names v25 and none of its DDL or the version bump remain.
    assert!(
        matches!(&error, StorageError::Migration { version: 25, .. }),
        "{error:?}"
    );
    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        connection
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        24
    );
    assert!(!schema_objects(&connection, "table").contains("host_input_receipts"));
    assert!(!schema_objects(&connection, "index").contains("host_input_receipts_run"));
}

#[test]
fn v31_records_plaintext_lengths_of_existing_snapshots() {
    // Given: a v30 database holding a plain snapshot with multibyte text.
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("v30.db");
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v35(&connection);
    connection
        .execute_batch(
            "DROP INDEX idx_thread_index_requests_state_created;
             ALTER TABLE thread_index_state DROP COLUMN wal_wait_since_ns;
             ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json;
             DROP INDEX host_input_receipts_seq;
             ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq;
             ALTER TABLE host_input_receipts DROP COLUMN evidence_id;
             ALTER TABLE run_contexts DROP COLUMN messages_len;
             ALTER TABLE run_contexts DROP COLUMN checkpoints_len;
             INSERT INTO run_contexts(run_id, role, name, config_json, messages_json,
                 checkpoints_json, terminal_phase, restorable, updated_at_ns)
             VALUES ('run-old', 'worker', 'n', '{}', '[\"こんにちは\"]', '[]', 'Done', 1, 1);",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 30).unwrap();
    drop(connection);

    // When: the current schema opens it.
    drop(Database::open_unchecked(&config_for(&path)).unwrap());

    // Then: the recorded lengths are byte lengths, and the row still reads as before.
    let connection = Connection::open(&path).unwrap();
    let lengths: (i64, i64) = connection
        .query_row(
            "SELECT messages_len, checkpoints_len FROM run_contexts WHERE run_id = 'run-old'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        lengths,
        (i64::try_from("[\"こんにちは\"]".len()).unwrap(), 2)
    );
}

#[test]
fn v36_leaves_the_archive_backfill_to_do_only_when_a_thread_is_already_archived() {
    for archived in [false, true] {
        // Given: a v35 database with one thread, archived or not.
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("v35.db");
        drop(Database::open_unchecked(&config_for(&path)).unwrap());
        let connection = Connection::open(&path).unwrap();
        undo_v36(&connection);
        connection
            .execute_batch(&format!(
                "INSERT INTO threads(thread_id, project_root, archived, created_at_ns,
                     updated_at_ns, source) VALUES ('t', '/p', {}, 1, 1, 'host');",
                u8::from(archived)
            ))
            .unwrap();
        connection.pragma_update(None, "user_version", 35).unwrap();
        drop(connection);

        // When: the current schema opens it.
        drop(Database::open_unchecked(&config_for(&path)).unwrap());

        // Then: the backfill is pending exactly when a thread was archived.
        let connection = Connection::open(&path).unwrap();
        let done: bool = connection
            .query_row(
                "SELECT archive_backfill_done FROM thread_index_state",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(done, !archived, "archived = {archived}");
    }
}

#[test]
fn v38_drops_the_unnumbered_writer_markers_and_keeps_the_series() {
    // Given: a v37 database whose archived thread carries the old markers.
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("v37.db");
    drop(Database::open_unchecked(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    undo_v38(&connection);
    connection
        .execute_batch(
            "INSERT INTO threads(thread_id, project_root, archived, archive_revision,
                 archive_unnumbered, created_at_ns, updated_at_ns, source)
                 VALUES ('t', '/p', 1, 4, 1, 1, 1, 'host');",
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 37).unwrap();
    drop(connection);

    // When: the current schema opens it.
    let database = Database::open_unchecked(&config_for(&path)).unwrap();

    // Then: the markers are gone and the series is unchanged.
    let row = database.thread("t").unwrap().unwrap();
    assert_eq!((row.archived, row.archive_revision), (true, Some(4)));
    let connection = Connection::open(&path).unwrap();
    let markers: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('threads')
             WHERE name IN ('archive_unnumbered', 'pin_unnumbered')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(markers, 0);
}

type LedgerRow = (i64, String, String, String, String, String, String, String);
type EntryRow = (i64, String, String, i64, String);

fn ledger_rows(connection: &Connection) -> Vec<LedgerRow> {
    let mut statement = connection
        .prepare(
            "SELECT seq, entry_id, project, content, evidence, status, kind, scope
             FROM memory_ledger ORDER BY seq",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn entry_rows(connection: &Connection) -> Vec<EntryRow> {
    let mut statement = connection
        .prepare("SELECT rowid, id, status, ledger_seq, scope FROM memory_entries ORDER BY rowid")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Runs the offline conversion on `path`, which holds a version 41 database whose
/// provenance maps are still a column.
fn convert_to_current(path: &Path) {
    // Windows leaves the lease to the conversion: a file made here would not be private.
    #[cfg(unix)]
    {
        let lock = path.with_extension("db.maintenance-lock");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true);
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        drop(options.open(&lock).unwrap());
    }
    storage::maintenance::convert_bodies(
        path,
        &storage::maintenance::ConvertBodiesOptions {
            apply: true,
            backup: None,
            event_batch_rows: None,
        },
    )
    .unwrap();
}

#[test]
fn v42_adds_the_favorite_flag_without_moving_any_lesson() {
    // Given: a v41 database whose projection rowids and ledger sequence numbers are in
    // different orders, with lessons of several scopes and statuses, a finding and an
    // eval trace in the ledger.
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("v41.db");
    drop(Database::open(&config_for(&path)).unwrap());
    let connection = Connection::open(&path).unwrap();
    // This fixture starts from the latest database: undo the later v46 tables and the
    // lane-only v45 column before reconstructing v41, so each migration runs exactly once.
    connection
        .execute_batch(concat!(
            concat!(
                include_str!("../../undo/undo_v138.sql"),
                include_str!("../../undo/undo_v137.sql"),
                include_str!("../../undo/undo_v135.sql"),
                include_str!("../../undo/undo_v134.sql"),
                include_str!("../../undo/undo_v133.sql"),
                include_str!("../../undo/undo_v132.sql"),
                include_str!("../../undo/undo_v131.sql"),
                include_str!("../../undo/undo_v130.sql"),
                include_str!("../../undo/undo_v129.sql"),
                include_str!("../../undo/undo_v128.sql"),
                include_str!("../../undo/undo_v127.sql"),
                include_str!("../../undo/undo_v126.sql"),
                include_str!("../../undo/undo_v125.sql"),
                include_str!("../../undo/undo_v124.sql"),
                include_str!("../../undo/undo_v123.sql"),
                include_str!("../../undo/undo_v122.sql"),
                include_str!("../../undo/undo_v121.sql"),
                include_str!("../../undo/undo_v120.sql"),
                include_str!("../../undo/undo_v119.sql"),
                include_str!("../../undo/undo_v118.sql"),
                include_str!("../../undo/undo_v117.sql"),
                include_str!("../../undo/undo_v116.sql"),
                include_str!("../../undo/undo_v115.sql"),
                include_str!("../../undo/undo_v114.sql"),
                include_str!("../../undo/undo_v113.sql"),
                include_str!("../../undo/undo_v112.sql"),
                include_str!("../../undo/undo_v111.sql"),
                include_str!("../../undo/undo_v110.sql"),
                include_str!("../../undo/undo_v109.sql"),
                include_str!("../../undo/undo_v108.sql"),
                include_str!("../../undo/undo_v107.sql"),
                include_str!("../../undo/undo_v106.sql"),
                include_str!("../../undo/undo_v105.sql"),
                include_str!("../../undo/undo_v104.sql"),
                include_str!("../../undo/undo_v103.sql"),
                include_str!("../../undo/undo_v102.sql"),
                include_str!("../../undo/undo_v101.sql"),
                include_str!("../../undo/undo_v100.sql"),
                include_str!("../../undo/undo_v99.sql"),
                include_str!("../../undo/undo_v98.sql"),
                include_str!("../../src/migrations/v5.sql"),
                include_str!("../../undo/undo_v96.sql"),
                include_str!("../../undo/undo_v95.sql"),
                include_str!("../../undo/undo_v94.sql"),
                include_str!("../../undo/undo_v93.sql"),
                include_str!("../../undo/undo_v92.sql"),
                include_str!("../../undo/undo_v91.sql"),
                include_str!("../../undo/undo_v89.sql"),
                include_str!("../../undo/undo_v88.sql"),
                include_str!("../../undo/undo_v87.sql"),
                include_str!("../../undo/undo_v86.sql"),
                include_str!("../../undo/undo_v85.sql"),
                include_str!("../../undo/undo_v84.sql"),
                include_str!("../../undo/undo_v83.sql"),
                include_str!("../../undo/undo_v82.sql"),
                include_str!("../../undo/undo_v81.sql"),
                include_str!("../../undo/undo_v80.sql"),
                include_str!("../../undo/undo_v79.sql"),
                include_str!("../../undo/undo_v78.sql"),
                include_str!("../../undo/undo_v77.sql"),
                include_str!("../../undo/undo_v76.sql"),
                include_str!("../../undo/undo_v75.sql"),
                include_str!("../../undo/undo_v74.sql"),
                include_str!("../../undo/undo_v73.sql"),
                include_str!("../../undo/undo_v72.sql"),
                include_str!("../../undo/undo_v71.sql"),
                include_str!("../../undo/undo_v70.sql"),
                include_str!("../../undo/undo_v69.sql"),
                include_str!("../../undo/undo_v68.sql"),
                include_str!("../../undo/undo_v67.sql"),
                include_str!("../../undo/undo_v66.sql"),
                include_str!("../../undo/undo_v65.sql"),
                include_str!("../../undo/undo_v64.sql"),
                include_str!("../../undo/undo_v63.sql"),
                include_str!("../../undo/undo_v62.sql"),
                include_str!("../../undo/undo_v61.sql"),
                include_str!("../../undo/undo_v60.sql"),
                include_str!("../../undo/undo_v59.sql"),
                include_str!("../../undo/undo_v58.sql"),
                include_str!("../../undo/undo_v57.sql"),
                include_str!("../../undo/undo_v56.sql"),
                include_str!("../../undo/undo_v55.sql"),
                include_str!("../../undo/undo_v54.sql"),
                include_str!("../../undo/undo_v53.sql"),
                include_str!("../../undo/undo_v52.sql"),
                include_str!("../../undo/undo_v51.sql"),
                include_str!("../../undo/undo_v50.sql"),
                include_str!("../../undo/undo_v49.sql"),
                include_str!("../../undo/undo_v48.sql"),
                include_str!("../../undo/undo_v47.sql")
            ),
            include_str!("../../undo/undo_v46.sql")
        ))
        .unwrap();
    connection
        .execute_batch("ALTER TABLE lanes DROP COLUMN start_blocked_reason;")
        .unwrap();
    undo_v42(&connection);
    connection
        .execute_batch(
            "INSERT INTO memory_ledger(seq, entry_id, project, task_id, content, evidence, status, kind, scope) VALUES
                 (1, 'a', 'p', 't', 'alpha quokka', 'ev', 'candidate', 'lesson', 'project'),
                 (2, 'b', 'p', 't', 'bravo wombat', 'ev', 'candidate', 'lesson', 'project'),
                 (3, 'f', 'p', 't', 'finding text', 'ev', 'candidate', 'finding', 'project'),
                 (4, 'b', 'p', 't', 'bravo wombat', 'ev', 'validated', 'lesson', 'project'),
                 (5, 'c', 'p', 't', 'charlie quokka', 'ev', 'candidate', 'lesson', 'user'),
                 (6, 'a', 'p', 't', 'alpha quokka', 'ev', 'validated', 'lesson', 'project'),
                 (7, 'e', 'p', 't', 'eval trace', 'ev', 'candidate', 'eval_trace', 'project'),
                 (8, 'b', 'p', 't', 'bravo wombat', 'ev', 'promoted', 'lesson', 'project'),
                 (9, 'c', 'p', 't', 'charlie quokka', 'ev', 'promoted', 'lesson', 'user'),
                 (10, 'a', 'p', 't', 'alpha quokka', 'ev', 'promoted', 'lesson', 'project');
             INSERT INTO memory_entries(rowid, id, project, task_id, content, evidence, status, ledger_seq, scope) VALUES
                 (7, 'c', 'p', 't', 'charlie quokka', 'ev', 'promoted', 9, 'user'),
                 (3, 'a', 'p', 't', 'alpha quokka', 'ev', 'promoted', 10, 'project'),
                 (5, 'b', 'p', 't', 'bravo wombat', 'ev', 'promoted', 8, 'project');",
        )
        .unwrap();
    connection
        .execute_batch(include_str!("../../undo/undo_v44.sql"))
        .unwrap();
    connection
        .execute_batch(include_str!("../../undo/undo_v43.sql"))
        .unwrap();
    connection.pragma_update(None, "user_version", 41).unwrap();
    connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    let ledger_before = ledger_rows(&connection);
    let entries_before = entry_rows(&connection);
    drop(connection);
    // A database whose provenance maps are still a column opens only after the conversion
    // command has run; that command applies the migrations after version 40 (v42 here).
    convert_to_current(&path);
    let ids = |entries: Vec<storage::memory::MemoryEntry>| -> Vec<String> {
        entries.into_iter().map(|entry| entry.lesson.id).collect()
    };

    // When: the current schema opens it.
    let database = Database::open(&config_for(&path)).unwrap();
    let connection = Connection::open(&path).unwrap();

    // Then: every ledger row, projection rowid and ledger sequence is unchanged.
    assert_eq!(ledger_rows(&connection), ledger_before);
    assert_eq!(entry_rows(&connection), entries_before);
    // And: lessons list and are injected in the same order as before, unmarked.
    let listed = database.search_memory("p", "", None).unwrap();
    assert!(listed.iter().all(|entry| !entry.favorite));
    assert_eq!(ids(listed), ["a", "c", "b"]);
    assert_eq!(ids(database.boundary_memory("p").unwrap()), ["a", "c", "b"]);
    // And: full-text search is aligned with the rebuilt projection.
    assert_eq!(
        ids(database.search_memory("p", "quokka", None).unwrap()),
        ["a", "c"]
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM memory_ledger WHERE kind='finding' AND project='p'",
                [],
                |row| row.get::<_, u32>(0)
            )
            .unwrap(),
        1
    );
    assert_eq!(database.memory_history("a").unwrap().len(), 3);

    // And: the rebuilt tables take the new ledger kinds, and sequence numbers go on.
    drop(database);
    let storage = storage::Storage::open(config_for(&path)).unwrap();
    storage.handle().set_lesson_favorite("b", true).unwrap();
    let after = ledger_rows(&connection);
    assert_eq!(after.len(), ledger_before.len() + 1);
    assert_eq!((after[10].0, after[10].6.as_str()), (11, "favorite"));
    assert_eq!(entry_rows(&connection), entries_before);
}

#[test]
fn removing_team_ledger_preserves_run_task_and_shared_memory_data() {
    let dir = TempDir::new().unwrap();
    let previous = dir.path().join("before-removal.db");
    let fresh = dir.path().join("fresh.db");
    for path in [&previous, &fresh] {
        drop(Database::open(&config_for(path)).unwrap());
    }
    let schema = |path: &std::path::Path| {
        let conn = Connection::open(path).unwrap();
        conn.prepare("SELECT type, name, sql FROM sqlite_schema ORDER BY type, name")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let conn = Connection::open(&previous).unwrap();
    conn.execute_batch(concat!(
        include_str!("../../undo/undo_v138.sql"),
        include_str!("../../undo/undo_v137.sql"),
        include_str!("../../undo/undo_v135.sql"),
        include_str!("../../undo/undo_v134.sql"),
        include_str!("../../undo/undo_v133.sql"),
        include_str!("../../undo/undo_v132.sql"),
        include_str!("../../undo/undo_v131.sql"),
        include_str!("../../undo/undo_v130.sql"),
        include_str!("../../undo/undo_v129.sql"),
        include_str!("../../undo/undo_v128.sql"),
        include_str!("../../undo/undo_v127.sql"),
        include_str!("../../undo/undo_v126.sql"),
        include_str!("../../undo/undo_v125.sql"),
        include_str!("../../undo/undo_v124.sql"),
        include_str!("../../undo/undo_v123.sql"),
        include_str!("../../undo/undo_v122.sql"),
        include_str!("../../undo/undo_v121.sql"),
        include_str!("../../undo/undo_v120.sql"),
        include_str!("../../undo/undo_v119.sql"),
        include_str!("../../undo/undo_v118.sql"),
        include_str!("../../undo/undo_v117.sql"),
        include_str!("../../undo/undo_v116.sql"),
        include_str!("../../undo/undo_v115.sql"),
        include_str!("../../undo/undo_v114.sql"),
        include_str!("../../undo/undo_v113.sql"),
        include_str!("../../undo/undo_v112.sql"),
        include_str!("../../undo/undo_v111.sql"),
        include_str!("../../undo/undo_v110.sql"),
        include_str!("../../undo/undo_v109.sql"),
        include_str!("../../undo/undo_v108.sql"),
        include_str!("../../undo/undo_v107.sql"),
        include_str!("../../undo/undo_v106.sql"),
        include_str!("../../undo/undo_v105.sql"),
        include_str!("../../undo/undo_v104.sql"),
        include_str!("../../undo/undo_v103.sql"),
        include_str!("../../undo/undo_v102.sql"),
        include_str!("../../undo/undo_v101.sql"),
        include_str!("../../undo/undo_v100.sql"),
        include_str!("../../undo/undo_v99.sql"),
        include_str!("../../undo/undo_v98.sql"),
        include_str!("../../src/migrations/v5.sql"),
    ))
    .unwrap();
    conn.pragma_update(None, "user_version", 96).unwrap();
    conn.execute_batch("INSERT INTO team_ledger (team_id, revision, state) VALUES ('old-board', 1, '{}');
        INSERT INTO run_ledger (run_id, body, created_at_ns) VALUES ('run-1', '{}', 1);
        INSERT INTO tasks (id, status, created_at_ns, updated_at_ns) VALUES ('ordinary-task', 'pending', 1, 1);
        INSERT INTO memory_ledger (entry_id, project, task_id, content, evidence, status, kind) VALUES
            ('lesson-1', 'project', 'ordinary-task', 'lesson text', 'test', 'candidate', 'lesson'),
            ('finding-1', 'project', 'ordinary-task', 'old finding', 'test', 'candidate', 'finding');").unwrap();
    drop(conn);

    drop(Database::open(&config_for(&previous)).unwrap());
    assert_eq!(schema(&previous), schema(&fresh));
    assert!(
        schema(&fresh)
            .iter()
            .all(|(_, name, _)| !name.starts_with("team_ledger"))
    );
    let conn = Connection::open(&previous).unwrap();
    for (sql, expected) in [
        (
            "SELECT count(*) FROM run_ledger WHERE run_id='run-1' AND body='{}'",
            1,
        ),
        (
            "SELECT count(*) FROM tasks WHERE id='ordinary-task' AND status='pending'",
            1,
        ),
        (
            "SELECT count(*) FROM memory_ledger WHERE (kind='lesson' AND content='lesson text') OR (kind='finding' AND content='old finding')",
            2,
        ),
    ] {
        assert_eq!(
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap(),
            expected
        );
    }
}
