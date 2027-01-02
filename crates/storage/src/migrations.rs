//! SQLite スキーマ移行を管理します。

use rusqlite::Connection;

use crate::StorageError;

#[path = "migrations/sql.rs"]
mod sql;

#[path = "migrations/backfill.rs"]
pub(crate) mod backfill;

pub(crate) const MIGRATIONS: &[&str] = &[
    sql::V1,
    sql::V2,
    include_str!("migrations/v3.sql"),
    include_str!("migrations/v4.sql"),
    include_str!("migrations/v5.sql"),
    include_str!("migrations/v6.sql"),
    include_str!("migrations/v7.sql"),
    include_str!("migrations/v8.sql"),
    include_str!("migrations/v9.sql"),
    include_str!("migrations/v10.sql"),
    include_str!("migrations/v11.sql"),
    include_str!("migrations/v12.sql"),
    include_str!("migrations/v13.sql"),
    include_str!("migrations/v14.sql"),
    include_str!("migrations/v15.sql"),
    include_str!("migrations/v16.sql"),
    include_str!("migrations/v17.sql"),
    include_str!("migrations/v18.sql"),
    include_str!("migrations/v19.sql"),
    include_str!("migrations/v20.sql"),
    include_str!("migrations/v21.sql"),
    include_str!("migrations/v22.sql"),
    include_str!("migrations/v23.sql"),
    include_str!("migrations/v24.sql"),
    include_str!("migrations/v25.sql"),
    include_str!("migrations/v26.sql"),
    include_str!("migrations/v27.sql"),
    include_str!("migrations/v28.sql"),
    include_str!("migrations/v29.sql"),
    include_str!("migrations/v30.sql"),
    include_str!("migrations/v31.sql"),
    include_str!("migrations/v32.sql"),
    include_str!("migrations/v33.sql"),
    include_str!("migrations/v34.sql"),
    include_str!("migrations/v35.sql"),
    include_str!("migrations/v36.sql"),
    include_str!("migrations/v37.sql"),
    include_str!("migrations/v38.sql"),
    include_str!("migrations/v39.sql"),
    concat!(
        include_str!("migrations/v40_drop.sql"),
        include_str!("migrations/v40_prepare.sql")
    ),
    include_str!("migrations/v41.sql"),
    include_str!("migrations/v42.sql"),
    concat!(
        include_str!("migrations/v43_drop.sql"),
        include_str!("migrations/v43_prepare.sql")
    ),
    include_str!("migrations/event_bodies.sql"),
    include_str!("migrations/v45.sql"),
    include_str!("migrations/v46.sql"),
    include_str!("migrations/v47.sql"),
    include_str!("migrations/v48.sql"),
    include_str!("migrations/v49.sql"),
    include_str!("migrations/v50.sql"),
    include_str!("migrations/v51.sql"),
    include_str!("migrations/v52.sql"),
    include_str!("migrations/v53.sql"),
    include_str!("migrations/v54.sql"),
    include_str!("migrations/v55.sql"),
    include_str!("migrations/v56.sql"),
    include_str!("migrations/v57.sql"),
    include_str!("migrations/v58.sql"),
    include_str!("migrations/v59.sql"),
    include_str!("migrations/v60.sql"),
    include_str!("migrations/v61.sql"),
    include_str!("migrations/v62.sql"),
    include_str!("migrations/v63.sql"),
    include_str!("migrations/v64.sql"),
    include_str!("migrations/v65.sql"),
    include_str!("migrations/v66.sql"),
    include_str!("migrations/v67.sql"),
    include_str!("migrations/v68.sql"),
    include_str!("migrations/v69.sql"),
    include_str!("migrations/v70.sql"),
    include_str!("migrations/v71.sql"),
    include_str!("migrations/v72.sql"),
    include_str!("migrations/v73.sql"),
    include_str!("migrations/v74.sql"),
    include_str!("migrations/v75.sql"),
    include_str!("migrations/v76.sql"),
    include_str!("migrations/v77.sql"),
    include_str!("migrations/v78.sql"),
    include_str!("migrations/v79.sql"),
    include_str!("migrations/v80.sql"),
    include_str!("migrations/v81.sql"),
    include_str!("migrations/v82.sql"),
    include_str!("migrations/v83.sql"),
    include_str!("migrations/v84.sql"),
    include_str!("migrations/v85.sql"),
    include_str!("migrations/v86.sql"),
    include_str!("migrations/v87.sql"),
    include_str!("migrations/v88.sql"),
    include_str!("migrations/v89.sql"),
    include_str!("migrations/v90.sql"),
    include_str!("migrations/v91.sql"),
    include_str!("migrations/v92.sql"),
    include_str!("migrations/v93.sql"),
    include_str!("migrations/v94.sql"),
    include_str!("migrations/v95.sql"),
    include_str!("migrations/v96.sql"),
    include_str!("migrations/v97.sql"),
    include_str!("migrations/v98.sql"),
    include_str!("migrations/v99.sql"),
    include_str!("migrations/v100.sql"),
    include_str!("migrations/v101.sql"),
    include_str!("migrations/v102.sql"),
    include_str!("migrations/v103.sql"),
    include_str!("migrations/v104.sql"),
    include_str!("migrations/v105.sql"),
    include_str!("migrations/v106.sql"),
    include_str!("migrations/v107.sql"),
    include_str!("migrations/v108.sql"),
    include_str!("migrations/v109.sql"),
    include_str!("migrations/v110.sql"),
    include_str!("migrations/v111.sql"),
    include_str!("migrations/v112.sql"),
    include_str!("migrations/v113.sql"),
    include_str!("migrations/v114.sql"),
    include_str!("migrations/v115.sql"),
    include_str!("migrations/v116.sql"),
    include_str!("migrations/v117.sql"),
    include_str!("migrations/v118.sql"),
    include_str!("migrations/v119.sql"),
    include_str!("migrations/v120.sql"),
    include_str!("migrations/v121.sql"),
    include_str!("migrations/v122.sql"),
    include_str!("migrations/v123.sql"),
    include_str!("migrations/v124.sql"),
    include_str!("migrations/v125.sql"),
    include_str!("migrations/v126.sql"),
    include_str!("migrations/v127.sql"),
    include_str!("migrations/v128.sql"),
    include_str!("migrations/v129.sql"),
    include_str!("migrations/v130.sql"),
    include_str!("migrations/v131.sql"),
    include_str!("migrations/v132.sql"),
    include_str!("migrations/v133.sql"),
    include_str!("migrations/v134.sql"),
    include_str!("migrations/v135.sql"),
    include_str!("migrations/v136.sql"),
    concat!(
        include_str!("migrations/v137.sql"),
        include_str!("migrations/v137_collect.sql")
    ),
    include_str!("migrations/v139.sql"),
];

/// The collection step of the instruction withdrawal migration. The migration runs it once;
/// tests run it over rows set up at the latest schema.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const WITHDRAWAL_COLLECT: &str = include_str!("migrations/v137_collect.sql");

/// Migration v40 without its last step: the new tables, the header columns and the
/// triggers. The conversion command runs it on a v39 database that still has
/// `messages_json`, while it moves the messages.
pub(crate) const V40_PREPARE: &str = include_str!("migrations/v40_prepare.sql");

/// The step of migration v40 that removes `run_contexts.messages_json`; the conversion
/// command runs it once every run is converted.
pub(crate) const V40_DROP: &str = include_str!("migrations/v40_drop.sql");

/// Migration v43 without its last step: the header columns, the message table and the
/// triggers. The conversion command runs it while it moves the maps.
pub(crate) const V43_PREPARE: &str = include_str!("migrations/v43_prepare.sql");

/// The step of migration v43 that removes `run_context_provenance.map_json`; the
/// conversion command runs it once every map is converted.
pub(crate) const V43_DROP: &str = include_str!("migrations/v43_drop.sql");

/// Migration 44 (event bodies as tokens): the new `events` columns, the event reference
/// table and the accounting triggers. The conversion command runs it as its "events
/// prepare" step, after the runs and the maps are converted and before the events are.
pub(crate) const EVENT_BODIES: &str = include_str!("migrations/event_bodies.sql");

/// The first schema version whose `events` rows may hold their payload in token form
/// (`body_format` 1). A database below it (and not empty) is converted by the
/// conversion command, never by a normal start.
pub(crate) const EVENT_BODIES_VERSION: u32 = 44;

/// The first schema version that stores a run's messages in `run_messages`. A database
/// below it (and not empty) holds them in `run_contexts.messages_json`: this build
/// never opens it. Only the conversion command may turn one into the current format.
pub(crate) const MESSAGE_ROWS_VERSION: u32 = 40;

/// The first schema version that stores a provenance map in `run_message_provenance`
/// rows. A database below it (and not empty) holds the whole map in
/// `run_context_provenance.map_json`: only the conversion command opens one.
pub(crate) const PROVENANCE_ROWS_VERSION: u32 = 43;

/// Refuses a database that is not in the current conversation format, before anything
/// writes to it (no pragma, no migration, no row). A new (empty) database passes: it is
/// created in the current format by [`apply_migrations`].
///
/// A database whose `user_version` is current but whose `run_contexts` still has the old
/// column, or lacks the header columns, is a conversion that stopped half way, and is
/// refused the same way.
pub(crate) fn require_current_format(conn: &Connection) -> Result<(), StorageError> {
    let found = conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?;
    let supported =
        u32::try_from(MIGRATIONS.len()).map_err(|_| StorageError::OutOfRange("migration count"))?;
    if found == 0 {
        return Ok(());
    }
    if found > supported {
        return Err(StorageError::SchemaTooNew { found, supported });
    }
    if found < MESSAGE_ROWS_VERSION {
        return Err(StorageError::ConversionRequired {
            found,
            detail: "a run's messages are one column of run_contexts",
        });
    }
    if found < PROVENANCE_ROWS_VERSION {
        return Err(StorageError::ConversionRequired {
            found,
            detail: "a run's provenance map is one column of run_context_provenance",
        });
    }
    if found < EVENT_BODIES_VERSION {
        return Err(StorageError::ConversionRequired {
            found,
            detail: "the payloads of events are not in the token format",
        });
    }
    let columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('run_contexts')")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let has = |name: &str| columns.iter().any(|column| column == name);
    if has("messages_json") || !has("body_format") || !has("header_rev") {
        return Err(StorageError::ConversionRequired {
            found,
            detail: "run_contexts is not in the header format (an interrupted conversion)",
        });
    }
    let provenance_columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('run_context_provenance')")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let has_provenance = |name: &str| provenance_columns.iter().any(|column| column == name);
    if has_provenance("map_json") || !has_provenance("map_message_count") {
        return Err(StorageError::ConversionRequired {
            found,
            detail: "run_context_provenance is not in the header format (an interrupted conversion)",
        });
    }
    let event_columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('events')")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let has_event = |name: &str| event_columns.iter().any(|column| column == name);
    if !has_event("body_format") || !has_event("blob_bytes") {
        return Err(StorageError::ConversionRequired {
            found,
            detail: "events is not in the token format (an interrupted conversion)",
        });
    }
    Ok(())
}

pub(crate) fn apply_migrations(conn: &Connection) -> Result<(), StorageError> {
    require_current_format(conn)?;
    apply_pending(conn)
}

/// Applies every migration above the database's `user_version`, with no format check.
/// Tests use it to build the old shapes by hand and then migrate them.
#[cfg(any(test, feature = "unchecked-open"))]
pub(crate) fn apply_migrations_unchecked(conn: &Connection) -> Result<(), StorageError> {
    apply_pending(conn)
}

fn apply_pending(conn: &Connection) -> Result<(), StorageError> {
    let supported =
        u32::try_from(MIGRATIONS.len()).map_err(|_| StorageError::OutOfRange("migration count"))?;
    apply_up_to(conn, supported)
}

/// Applies the migrations above the database's `user_version` up to and including
/// `target`, each in its own transaction, with no format check. The conversion command
/// uses it to bring an older database to version 39 before it converts the messages.
pub(crate) fn apply_up_to(conn: &Connection, target: u32) -> Result<(), StorageError> {
    let current = conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?;
    let supported =
        u32::try_from(MIGRATIONS.len()).map_err(|_| StorageError::OutOfRange("migration count"))?;
    if current > supported {
        return Err(StorageError::SchemaTooNew {
            found: current,
            supported,
        });
    }
    let target_index =
        usize::try_from(target).map_err(|_| StorageError::OutOfRange("target migration"))?;
    let current_index = usize::try_from(current)
        .map_err(|_| StorageError::OutOfRange("current migration version"))?;
    for (index, migration) in MIGRATIONS
        .iter()
        .enumerate()
        .take(target_index)
        .skip(current_index)
    {
        let version =
            u32::try_from(index + 1).map_err(|_| StorageError::OutOfRange("migration version"))?;
        let transaction = conn
            .unchecked_transaction()
            .map_err(|error| migration_error(version, error))?;
        transaction
            .execute_batch(migration)
            .map_err(|error| migration_error(version, error))?;
        transaction
            .pragma_update(None, "user_version", version)
            .map_err(|error| migration_error(version, error))?;
        transaction
            .commit()
            .map_err(|error| migration_error(version, error))?;
    }

    Ok(())
}

fn migration_error(version: u32, error: rusqlite::Error) -> StorageError {
    StorageError::Migration {
        version,
        message: error.to_string(),
    }
}

/// Reverts migrations v139 through v46 (see `undo/undo_v46.sql`).
/// v90 only sets values in the columns dropped by `undo_v85.sql`;
/// apply it before [`UNDO_V45`].
#[cfg(test)]
pub(crate) const UNDO_V46: &str = concat!(
    concat!(
        include_str!("../undo/undo_v139.sql"),
        include_str!("../undo/undo_v137.sql"),
        include_str!("../undo/undo_v136.sql"),
        include_str!("../undo/undo_v135.sql"),
        include_str!("../undo/undo_v134.sql"),
        include_str!("../undo/undo_v133.sql"),
        include_str!("../undo/undo_v132.sql"),
        include_str!("../undo/undo_v131.sql"),
        include_str!("../undo/undo_v130.sql"),
        include_str!("../undo/undo_v129.sql"),
        include_str!("../undo/undo_v128.sql"),
        include_str!("../undo/undo_v127.sql"),
        include_str!("../undo/undo_v126.sql"),
        include_str!("../undo/undo_v125.sql"),
        include_str!("../undo/undo_v124.sql"),
        include_str!("../undo/undo_v123.sql"),
        include_str!("../undo/undo_v122.sql"),
        include_str!("../undo/undo_v121.sql"),
        include_str!("../undo/undo_v120.sql"),
        include_str!("../undo/undo_v119.sql"),
        include_str!("../undo/undo_v118.sql"),
        include_str!("../undo/undo_v117.sql"),
        include_str!("../undo/undo_v116.sql"),
        include_str!("../undo/undo_v115.sql"),
        include_str!("../undo/undo_v114.sql"),
        include_str!("../undo/undo_v113.sql"),
        include_str!("../undo/undo_v112.sql"),
        include_str!("../undo/undo_v111.sql"),
        include_str!("../undo/undo_v110.sql"),
        include_str!("../undo/undo_v109.sql"),
        include_str!("../undo/undo_v108.sql"),
        include_str!("../undo/undo_v107.sql"),
        include_str!("../undo/undo_v106.sql"),
        include_str!("../undo/undo_v105.sql"),
        include_str!("../undo/undo_v104.sql"),
        include_str!("../undo/undo_v103.sql"),
        include_str!("../undo/undo_v102.sql"),
        include_str!("../undo/undo_v101.sql"),
        include_str!("../undo/undo_v100.sql"),
        include_str!("../undo/undo_v99.sql"),
        include_str!("../undo/undo_v98.sql"),
        include_str!("../src/migrations/v5.sql"),
        include_str!("../undo/undo_v96.sql"),
        include_str!("../undo/undo_v95.sql"),
        include_str!("../undo/undo_v94.sql"),
        include_str!("../undo/undo_v93.sql"),
        include_str!("../undo/undo_v92.sql"),
        include_str!("../undo/undo_v91.sql"),
        include_str!("../undo/undo_v89.sql"),
        include_str!("../undo/undo_v88.sql"),
        include_str!("../undo/undo_v87.sql"),
        include_str!("../undo/undo_v86.sql"),
        include_str!("../undo/undo_v85.sql"),
        include_str!("../undo/undo_v84.sql"),
        include_str!("../undo/undo_v83.sql"),
        include_str!("../undo/undo_v82.sql"),
        include_str!("../undo/undo_v81.sql"),
        include_str!("../undo/undo_v80.sql"),
        include_str!("../undo/undo_v79.sql"),
        include_str!("../undo/undo_v78.sql"),
        include_str!("../undo/undo_v77.sql"),
        include_str!("../undo/undo_v76.sql"),
        include_str!("../undo/undo_v75.sql"),
        include_str!("../undo/undo_v74.sql"),
        include_str!("../undo/undo_v73.sql"),
        include_str!("../undo/undo_v72.sql"),
        include_str!("../undo/undo_v71.sql"),
        include_str!("../undo/undo_v70.sql"),
        include_str!("../undo/undo_v69.sql"),
        include_str!("../undo/undo_v68.sql"),
        include_str!("../undo/undo_v67.sql"),
        include_str!("../undo/undo_v66.sql"),
        include_str!("../undo/undo_v65.sql"),
        include_str!("../undo/undo_v64.sql"),
        include_str!("../undo/undo_v63.sql"),
        include_str!("../undo/undo_v62.sql"),
        include_str!("../undo/undo_v61.sql"),
        include_str!("../undo/undo_v60.sql"),
        include_str!("../undo/undo_v59.sql"),
        include_str!("../undo/undo_v58.sql"),
        include_str!("../undo/undo_v57.sql"),
        include_str!("../undo/undo_v56.sql"),
        include_str!("../undo/undo_v55.sql"),
        include_str!("../undo/undo_v54.sql"),
        include_str!("../undo/undo_v53.sql"),
        include_str!("../undo/undo_v52.sql"),
        include_str!("../undo/undo_v51.sql"),
        include_str!("../undo/undo_v50.sql"),
        include_str!("../undo/undo_v49.sql"),
        include_str!("../undo/undo_v48.sql"),
        include_str!("../undo/undo_v47.sql")
    ),
    include_str!("../undo/undo_v46.sql")
);

/// Reverts migration v45 (see `undo/undo_v45.sql`); apply it before [`UNDO_V44`].
#[cfg(test)]
pub(crate) const UNDO_V45: &str = include_str!("../undo/undo_v45.sql");

/// Reverts migration v44 (see `undo/undo_v44.sql`); apply it before [`UNDO_V43`].
#[cfg(test)]
pub(crate) const UNDO_V44: &str = include_str!("../undo/undo_v44.sql");

/// Reverts migration v43 (see `undo/undo_v43.sql`); apply it before [`UNDO_V40`].
#[cfg(test)]
pub(crate) const UNDO_V43: &str = include_str!("../undo/undo_v43.sql");

/// Reverts migration v40 (see `undo/undo_v40.sql`); apply it before [`UNDO_V35`].
#[cfg(test)]
pub(crate) const UNDO_V40: &str = include_str!("../undo/undo_v40.sql");

/// Reverts migration v35 on a database whose `threads` table is kept, for tests
/// that rebuild an older schema by hand. `thread_index_runs` is not restored:
/// the caller drops it, as v35 rebuilds it from scratch.
#[cfg(test)]
pub(crate) const UNDO_V35: &str = r#"
DROP TABLE content_blob_gc_queue; DROP TABLE content_blobs;
DROP INDEX idx_events_orchestrator_unattributed;
DROP TRIGGER fence_run_contexts_insert;
DROP TRIGGER fence_run_contexts_update;
DROP TRIGGER fence_run_context_provenance_insert;
DROP TRIGGER fence_run_context_provenance_update;
DROP TRIGGER fence_run_ledger_insert;
DROP TRIGGER fence_host_input_receipts_insert;
DROP TRIGGER fence_host_input_receipts_update;
DROP TRIGGER fence_review_evidence_insert;
DROP TRIGGER fence_review_evidence_update;
DROP TRIGGER fence_review_lineage_edges_insert;
DROP TRIGGER fence_review_lineage_edges_update;
DROP TRIGGER fence_assistant_references_insert;
DROP TRIGGER fence_assistant_references_update;
DROP TRIGGER fence_user_questions_insert;
DROP TRIGGER fence_user_questions_update;
DROP TRIGGER fence_user_question_links_insert;
DROP TRIGGER fence_user_question_links_update;
DROP TRIGGER fence_conversation_blocks_insert;
DROP TRIGGER fence_conversation_blocks_update;
DROP TRIGGER fence_thread_runs_insert;
DROP TRIGGER fence_thread_runs_update;
DROP TRIGGER fence_thread_start_states_insert;
DROP TRIGGER fence_thread_start_states_update;
DROP TRIGGER fence_thread_start_untracked_insert;
DROP TRIGGER fence_thread_start_untracked_update;
DROP TRIGGER fence_eval_samples_insert;
DROP TRIGGER fence_eval_samples_update;
DROP TRIGGER fence_usage_run_threads_insert;
DROP TRIGGER fence_usage_run_threads_update;
DROP TRIGGER fence_threads_insert;
DROP TRIGGER fence_threads_update;
DROP TRIGGER fence_tasks_insert;
DROP TRIGGER fence_tasks_update;
DROP TRIGGER fence_task_links_insert;
DROP TRIGGER fence_thread_index_runs_insert;
DROP TRIGGER fence_thread_index_runs_update;
DROP TRIGGER fence_task_queue_ledger_insert;
DROP TRIGGER fence_events_insert;
DROP INDEX idx_tasks_parent_run; DROP INDEX idx_assistant_references_source;
DROP INDEX idx_run_contexts_chat_thread; DROP INDEX idx_threads_archived;
DROP INDEX idx_threads_root_run; DROP INDEX idx_threads_escalation_source;
ALTER TABLE threads DROP COLUMN archived_at_ns; ALTER TABLE threads DROP COLUMN pinned;
ALTER TABLE threads DROP COLUMN archive_revision; ALTER TABLE threads DROP COLUMN pin_revision;
DROP TRIGGER run_ledger_no_delete;
CREATE TRIGGER run_ledger_no_delete BEFORE DELETE ON run_ledger
BEGIN SELECT RAISE(ABORT, 'run ledger is append-only'); END;
DROP TRIGGER task_queue_no_delete;
CREATE TRIGGER task_queue_no_delete BEFORE DELETE ON task_queue_ledger
BEGIN SELECT RAISE(ABORT, 'task queue ledger is append-only'); END;
DROP TABLE artifact_refs; DROP TABLE gc_state; DROP TABLE gc_unknown_meta;
DROP TABLE reclaim_jobs; DROP TABLE reclaim_oversized;
DROP TABLE retention_binding; DROP TABLE retention_identity;
DROP TABLE retention_unresolved; DROP TABLE retention_staging; DROP TABLE retention_staging_state;
DROP TABLE run_ledger_delete_grants; DROP TABLE task_queue_delete_grants;
DROP TABLE run_tombstones; DROP TABLE task_tombstones; DROP TABLE thread_tombstones;
"#;

#[cfg(test)]
mod v41_tests;

#[cfg(test)]
mod v48_tests;

#[cfg(test)]
mod v50_tests;

#[cfg(test)]
mod v53_tests;

#[cfg(test)]
mod v56_tests;

#[cfg(test)]
mod v57_tests;

#[cfg(test)]
mod v79_tests;
#[cfg(test)]
#[path = "migrations/v80_tests.rs"]
mod v80_tests;

#[cfg(test)]
#[path = "migrations/v81_tests.rs"]
mod v81_tests;

#[cfg(test)]
#[path = "migrations/v82_tests.rs"]
mod v82_tests;

#[cfg(test)]
#[path = "migrations/v83_tests.rs"]
mod v83_tests;

#[cfg(test)]
#[path = "migrations/v84_tests.rs"]
mod v84_tests;

#[cfg(test)]
#[path = "migrations/v86_tests.rs"]
mod v86_tests;

#[cfg(test)]
#[path = "migrations/v87_tests.rs"]
mod v87_tests;

#[cfg(test)]
#[path = "migrations/v88_tests.rs"]
mod v88_tests;
#[cfg(test)]
#[path = "migrations/v89_tests.rs"]
mod v89_tests;

#[cfg(test)]
#[path = "migrations/v90_tests.rs"]
mod v90_tests;

#[cfg(test)]
#[path = "migrations/v94_tests.rs"]
mod v94_tests;

#[cfg(test)]
#[path = "migrations/v102_tests.rs"]
mod v102_tests;

#[cfg(test)]
#[path = "migrations/v103_tests.rs"]
mod v103_tests;

#[cfg(test)]
#[path = "migrations/v104_tests.rs"]
mod v104_tests;

#[cfg(test)]
#[path = "migrations/v107_tests.rs"]
mod v107_tests;

#[cfg(test)]
#[path = "migrations/v108_tests.rs"]
mod v108_tests;

#[cfg(test)]
#[path = "migrations/v109_tests.rs"]
mod v109_tests;

#[cfg(test)]
#[path = "migrations/v110_tests.rs"]
mod v110_tests;

#[cfg(test)]
#[path = "migrations/v111_tests.rs"]
mod v111_tests;

#[cfg(test)]
#[path = "migrations/v112_tests.rs"]
mod v112_tests;

#[cfg(test)]
#[path = "migrations/v113_tests.rs"]
mod v113_tests;

#[cfg(test)]
#[path = "migrations/v114_tests.rs"]
mod v114_tests;

#[cfg(test)]
#[path = "migrations/v115_tests.rs"]
mod v115_tests;

#[cfg(test)]
#[path = "migrations/v116_tests.rs"]
mod v116_tests;
#[cfg(test)]
#[path = "migrations/v117_tests.rs"]
mod v117_tests;

#[cfg(test)]
#[path = "migrations/v118_tests.rs"]
mod v118_tests;

#[cfg(test)]
#[path = "migrations/v119_tests.rs"]
mod v119_tests;

#[cfg(test)]
#[path = "migrations/v120_tests.rs"]
mod v120_tests;

#[cfg(test)]
#[path = "migrations/v121_tests.rs"]
mod v121_tests;

#[cfg(test)]
#[path = "migrations/v122_tests.rs"]
mod v122_tests;

#[cfg(test)]
#[path = "migrations/v123_tests.rs"]
mod v123_tests;

#[cfg(test)]
#[path = "migrations/v124_tests.rs"]
mod v124_tests;

#[cfg(test)]
#[path = "migrations/v125_tests.rs"]
mod v125_tests;
#[cfg(test)]
#[path = "migrations/v126_tests.rs"]
mod v126_tests;
#[cfg(test)]
#[path = "migrations/v127_tests.rs"]
mod v127_tests;
#[cfg(test)]
#[path = "migrations/v128_tests.rs"]
mod v128_tests;
#[cfg(test)]
#[path = "migrations/v129_tests.rs"]
mod v129_tests;
#[cfg(test)]
#[path = "migrations/v130_tests.rs"]
mod v130_tests;
#[cfg(test)]
#[path = "migrations/v131_tests.rs"]
mod v131_tests;
#[cfg(test)]
#[path = "migrations/v132_tests.rs"]
mod v132_tests;
#[cfg(test)]
#[path = "migrations/v133_tests.rs"]
mod v133_tests;
#[cfg(test)]
#[path = "migrations/v134_tests.rs"]
mod v134_tests;
#[cfg(test)]
#[path = "migrations/v135_tests.rs"]
mod v135_tests;

#[cfg(test)]
#[path = "migrations/v136_tests.rs"]
mod v136_tests;

#[cfg(test)]
#[path = "migrations/v137_tests.rs"]
mod v137_tests;

#[cfg(test)]
#[path = "migrations/v139_tests.rs"]
mod v139_tests;
