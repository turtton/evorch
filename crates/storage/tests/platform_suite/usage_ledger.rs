//! Usage ledger: backfill from provider events, attribution joins and retention rollup.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use event_bus::{
    Event, EventMeta, LifecycleEvent, ProviderEvent, ProviderFailureKind, RequestPurpose,
};
use rusqlite::Connection;
#[path = "support/undo_v35.rs"]
mod undo_v35;
use storage::usage::{RunAttribution, UsageRequestRecord, UsageStatus};
use storage::{Database, Storage, StorageConfig, system_time_to_ns};
use tempfile::TempDir;
use undo_v35::undo_v35;

fn config(temp_dir: &TempDir) -> StorageConfig {
    StorageConfig {
        db_path: temp_dir.path().join("evorch.db"),
        ..StorageConfig::default()
    }
}

fn event(kind: impl Into<event_bus::EventKind>, seconds: u64) -> Event {
    Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::from_secs(seconds),
            wall_clock: UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds),
        },
        kind: kind.into(),
    }
}

fn completed(request_id: &str, run_id: Option<&str>) -> ProviderEvent {
    ProviderEvent::RequestCompleted {
        generation: None,
        cursor_transport: None,
        usage_reported: true,
        request_id: request_id.into(),
        provider: "openai".into(),
        profile: Some("main".into()),
        protocol: "openai-chat-completions".into(),
        model: "gpt-test".into(),
        streaming: true,
        duration_ms: 900,
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 60,
        cache_write_tokens: 5,
        finish_reason: "stop".into(),
        service_tier: None,
        run_id: run_id.map(Into::into),
        reasoning_tokens: Some(7),
        purpose: Some(RequestPurpose::Compaction),
        access_program: None,
    }
}

fn record(request_id: &str, at: SystemTime, cost_usd: Option<f64>) -> UsageRequestRecord {
    UsageRequestRecord {
        context_tokens: None,
        usage_reported: true,
        request_id: request_id.into(),
        at_ns: system_time_to_ns(at).unwrap(),
        provider: "openai".into(),
        profile: Some("main".into()),
        model: "gpt-test".into(),
        run_id: Some("run-1".into()),
        parent_run_id: None,
        role: Some("worker".into()),
        purpose: Some("agent".into()),
        status: UsageStatus::Ok,
        failure: None,
        finish_reason: Some("stop".into()),
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 60,
        cache_write_tokens: 5,
        reasoning_tokens: None,
        ttft_ms: Some(300),
        generation: None,
        duration_ms: 900,
        cost_usd,
        service_tier: None,
    }
}

/// Persist events through the writer, then rewind the schema to v13 so the
/// next open replays the v14 backfill over them.
fn v13_database_with_events(config: &StorageConfig, events: &[Event]) {
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    for event in events {
        handle.append_event(Some("session"), event).unwrap();
    }
    storage.close();
    let conn = Connection::open(&config.db_path).unwrap();
    undo_v35(&conn);
    conn.execute_batch(
        "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
         DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
         DROP TABLE threads; DROP TABLE thread_runs;
         DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
         ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
         DROP TABLE eval_samples; DROP TABLE thread_start_untracked; DROP TABLE thread_start_states;
         DROP TABLE assistant_references; DROP TABLE review_evidence; DROP TABLE review_lineage_edges;
         DROP TABLE usage_requests; DROP TABLE usage_run_threads; DROP TABLE usage_daily;
         DROP INDEX idx_memory_entries_scope_status;
         ALTER TABLE memory_entries DROP COLUMN scope; ALTER TABLE memory_ledger DROP COLUMN scope;
         ALTER TABLE improvement_candidates DROP COLUMN occurrences;
         ALTER TABLE improvement_candidates DROP COLUMN last_seen_at_ns;
         ALTER TABLE improvement_candidates DROP COLUMN recent_run_ids;",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 13).unwrap();
}

#[test]
fn v14_backfills_requests_from_persisted_provider_events() {
    // Given: a v13 database holding a subagent request with TTFT, a failed
    // entry-routing request and a request without a run.
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    v13_database_with_events(
        &config,
        &[
            event(
                LifecycleEvent::AgentRunStarted {
                    run_id: "run-2".into(),
                    parent_run_id: Some("run-1".into()),
                    agent_name: "explorer".into(),
                    role: "explorer".into(),
                },
                1,
            ),
            event(
                ProviderEvent::FirstTokenObserved {
                    request_id: "req-a".into(),
                    provider: "openai".into(),
                    profile: Some("main".into()),
                    protocol: "openai-chat-completions".into(),
                    model: "gpt-test".into(),
                    ttft_ms: 250,
                    run_id: Some("run-2".into()),
                },
                2,
            ),
            event(completed("req-a", Some("run-2")), 3),
            event(
                ProviderEvent::RequestFailed {
                    cursor_transport: None,
                    detail: None,
                    request_id: "req-b".into(),
                    provider: "openai".into(),
                    profile: None,
                    protocol: "openai-chat-completions".into(),
                    model: "gpt-test".into(),
                    streaming: false,
                    duration_ms: 40,
                    failure: ProviderFailureKind::Http { status: 503 },
                    run_id: Some("entry-routing".into()),
                    purpose: None,
                },
                4,
            ),
            event(completed("req-c", None), 5),
        ],
    );

    // When: the database is opened by the current schema.
    let database = Database::open_unchecked(&config).unwrap();
    let rows = database.usage_requests_between(0, i64::MAX).unwrap();

    // Then: every terminal attempt becomes one row with what legacy events know.
    let ids: Vec<_> = rows
        .iter()
        .map(|row| row.record.request_id.as_str())
        .collect();
    assert_eq!(ids, ["req-a", "req-b", "req-c"]);
    let subagent = &rows[0].record;
    assert_eq!(subagent.ttft_ms, Some(250));
    assert_eq!(subagent.role.as_deref(), Some("explorer"));
    assert_eq!(subagent.parent_run_id.as_deref(), Some("run-1"));
    assert_eq!(subagent.purpose.as_deref(), Some("agent"));
    assert_eq!(
        (
            subagent.input_tokens,
            subagent.cache_read_tokens,
            subagent.cache_write_tokens
        ),
        (100, 60, 5)
    );
    assert_eq!(subagent.cost_usd, None);
    assert_eq!(subagent.reasoning_tokens, None);
    let routing = &rows[1].record;
    assert_eq!(routing.status, UsageStatus::Failed);
    assert_eq!(routing.failure.as_deref(), Some("Http:503"));
    assert_eq!(routing.purpose.as_deref(), Some("routing"));
    assert_eq!(rows[2].record.purpose, None);
}

/// Binds runs to threads (and their projects) the way the canonical run ownership records it,
/// leaving the usage attribution table empty, as the product does.
fn own_runs(config: &StorageConfig, threads: &[(&str, &str)], runs: &[(&str, &str)]) {
    let conn = Connection::open(&config.db_path).unwrap();
    for (thread, project) in threads {
        conn.execute(
            "INSERT INTO threads (thread_id, project_id, project_root, created_at_ns, \
             updated_at_ns, source) VALUES (?1, ?2, '/root', 0, 0, 'host')",
            [thread, project],
        )
        .unwrap();
    }
    for (run, thread) in runs {
        conn.execute(
            "INSERT INTO thread_runs (run_id, thread_id, root_run_id, depth) \
             VALUES (?1, ?2, ?1, 0)",
            [run, thread],
        )
        .unwrap();
    }
}

#[test]
fn recorded_requests_are_owned_by_the_thread_their_run_is_bound_to_later() {
    // Given: a request recorded before its run is bound to a thread.
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    let now = SystemTime::now();
    let inserted = handle
        .record_usage_requests(vec![record("req-1", now, Some(0.25))])
        .unwrap();
    assert_eq!(inserted, 1, "a new request ID is inserted");

    // When: the run is bound to a thread afterwards and the same request is re-delivered.
    let mut duplicate = record("req-1", now, Some(9.0));
    duplicate.output_tokens = 999;
    let ignored = handle.record_usage_requests(vec![duplicate]).unwrap();
    assert_eq!(ignored, 0, "a taken request ID reports no inserted row");
    storage.close();
    own_runs(
        &config,
        &[("thread-1", "project-1")],
        &[("run-1", "thread-1")],
    );

    // Then: the original row is kept and reads carry the owner the run has now, although the
    // attribution table was never written.
    let rows = Database::open_unchecked(&config)
        .unwrap()
        .usage_requests_between(0, i64::MAX)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].record, record("req-1", now, Some(0.25)));
    assert_eq!(rows[0].thread_id.as_deref(), Some("thread-1"));
    assert_eq!(rows[0].project_id.as_deref(), Some("project-1"));
}

#[test]
fn maintenance_rolls_expired_requests_into_daily_totals() {
    // Given: two expired requests (one without a recorded price) and a recent one.
    let temp_dir = TempDir::new().unwrap();
    let config = StorageConfig {
        usage_retention_days: 30,
        ..config(&temp_dir)
    };
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    let now = SystemTime::now();
    let expired = now - Duration::from_secs(40 * 86_400);
    assert!(handle.try_attribute_usage_runs(vec![RunAttribution {
        run_id: "run-1".into(),
        thread_id: "thread-1".into(),
        project_id: Some("project-1".into()),
    }]));
    handle
        .record_usage_requests(vec![
            record("old-priced", expired, Some(0.5)),
            record("old-unpriced", expired, None),
            record("recent", now, Some(0.1)),
        ])
        .unwrap();

    // When: a maintenance tick runs.
    handle.checkpoint_now().unwrap();
    storage.close();

    // Then: expired rows move to one daily bucket and the recent row stays.
    let database = Database::open_unchecked(&config).unwrap();
    let remaining = database.usage_requests_between(0, i64::MAX).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].record.request_id, "recent");
    let daily = database
        .usage_daily_between("0000-01-01", "9999-12-31")
        .unwrap();
    assert_eq!(daily.len(), 1);
    let day = &daily[0];
    assert_eq!(day.project_id.as_deref(), Some("project-1"));
    assert_eq!(day.role.as_deref(), Some("worker"));
    assert_eq!(day.purpose.as_deref(), Some("agent"));
    assert_eq!((day.request_count, day.failed_count), (2, 0));
    assert_eq!(day.input_tokens, 200);
    assert_eq!(day.cost_usd, 0.5);
    assert_eq!(
        (
            day.unpriced_input_tokens,
            day.unpriced_output_tokens,
            day.unpriced_cache_read_tokens,
            day.unpriced_cache_write_tokens
        ),
        (100, 20, 60, 5)
    );
    assert_eq!((day.ttft_sum_ms, day.ttft_count), (600, 2));
}

#[test]
fn local_day_reads_bound_requests_by_the_ledger_clock() {
    // Given: a request now and one three days earlier.
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    let now = SystemTime::now();
    storage
        .handle()
        .record_usage_requests(vec![
            record("today", now, Some(0.1)),
            record("earlier", now - Duration::from_secs(3 * 86_400), Some(0.1)),
        ])
        .unwrap();
    storage.close();
    let database = Database::open_unchecked(&config).unwrap();

    // When: only today's local day is read.
    let today = database.usage_local_today().unwrap();
    let rows = database.usage_requests_in_days(&today, &today).unwrap();

    // Then: the row is labelled with that day and older rows are excluded.
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].record.request_id, "today");
    assert_eq!(rows[0].day, today);
    assert_eq!(rows[0].time.len(), "HH:MM:SS".len());
    let clock = database.usage_local_clock().unwrap();
    assert_eq!(clock.today, today);
    assert!(clock.day_start_ns <= rows[0].record.at_ns && rows[0].record.at_ns < clock.day_end_ns);
}

#[test]
fn v19_records_service_tier_and_keeps_earlier_requests_standard() {
    // Given: a v18 database holding a request recorded before service tiers existed.
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let now = SystemTime::now();
    let storage = Storage::open(config.clone()).unwrap();
    storage
        .handle()
        .record_usage_requests(vec![record("earlier", now, Some(0.25))])
        .unwrap();
    storage.close();
    let conn = Connection::open(&config.db_path).unwrap();
    undo_v35(&conn);
    conn.execute_batch(
        "ALTER TABLE usage_requests DROP COLUMN usage_reported; ALTER TABLE usage_daily DROP COLUMN unreported_count; ALTER TABLE review_evidence DROP COLUMN attachments_json; DROP INDEX host_input_receipts_seq; ALTER TABLE host_input_receipts DROP COLUMN acceptance_seq; ALTER TABLE host_input_receipts DROP COLUMN evidence_id; DROP INDEX idx_events_kind_subkind_id; DROP INDEX idx_events_run_id; DROP INDEX idx_events_unbackfilled; DROP INDEX idx_events_blank_subkind; ALTER TABLE events DROP COLUMN subkind; ALTER TABLE events DROP COLUMN run_id; CREATE INDEX idx_events_session_id ON events(session_id, id); DROP TABLE learning_claim_roots; DROP TABLE learning_claims; DROP TABLE run_context_provenance; DROP TABLE thread_index_runs; DROP TABLE conversation_fts; DROP TABLE conversation_blocks; DROP TABLE thread_index_state; DROP TABLE thread_index_lease; DROP TABLE thread_index_requests; DROP TABLE thread_index_request_targets; ALTER TABLE run_contexts DROP COLUMN snapshot_revision;
         DROP TABLE host_input_receipts; ALTER TABLE run_contexts DROP COLUMN messages_len; ALTER TABLE run_contexts DROP COLUMN checkpoints_len; ALTER TABLE run_contexts DROP COLUMN host_inputs_json;
         DROP TABLE threads; DROP TABLE thread_runs;
         DROP INDEX idx_run_contexts_parent; DROP INDEX idx_usage_requests_parent;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_count;
         ALTER TABLE improvement_candidates DROP COLUMN reopened_at_ns;
         ALTER TABLE tasks ADD COLUMN resume_cursor_json TEXT;
         DROP TABLE eval_samples; DROP TABLE thread_start_untracked; DROP TABLE thread_start_states;
         ALTER TABLE usage_requests DROP COLUMN service_tier;",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 18).unwrap();
    drop(conn);

    // When: opening applies v19 and a fast request is recorded.
    drop(Database::open_unchecked(&config).unwrap());
    let storage = Storage::open(config.clone()).unwrap();
    let fast = UsageRequestRecord {
        service_tier: Some("priority".into()),
        ..record("fast", now, Some(1.0))
    };
    storage
        .handle()
        .record_usage_requests(vec![fast.clone()])
        .unwrap();
    storage.close();

    // Then: the earlier request reads as standard and the fast one keeps its tier.
    let rows = Database::open_unchecked(&config)
        .unwrap()
        .usage_requests_between(0, i64::MAX)
        .unwrap();
    let records: Vec<_> = rows.into_iter().map(|row| row.record).collect();
    assert_eq!(records, [record("earlier", now, Some(0.25)), fast]);
}

#[test]
fn unreported_usage_is_persisted_and_survives_the_daily_rollup() {
    // Given: an expired request that reported zero tokens, one that reported none at all,
    // and a recent unreported one.
    let temp_dir = TempDir::new().unwrap();
    let config = StorageConfig {
        usage_retention_days: 30,
        ..config(&temp_dir)
    };
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    let now = SystemTime::now();
    let expired = now - Duration::from_secs(40 * 86_400);
    let zeroed = |mut record: UsageRequestRecord, usage_reported| {
        record.usage_reported = usage_reported;
        record.input_tokens = 0;
        record.output_tokens = 0;
        record.cache_read_tokens = 0;
        record.cache_write_tokens = 0;
        record
    };
    handle
        .record_usage_requests(vec![
            zeroed(record("old-zero", expired, Some(0.0)), true),
            zeroed(record("old-gap", expired, None), false),
            zeroed(record("recent-gap", now, None), false),
        ])
        .unwrap();

    // When: maintenance rolls up the expired rows.
    handle.checkpoint_now().unwrap();
    storage.close();

    // Then: the surviving row keeps its flag, and the bucket counts the unreported request.
    let database = Database::open_unchecked(&config).unwrap();
    let remaining = database.usage_requests_between(0, i64::MAX).unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(!remaining[0].record.usage_reported);
    let daily = database
        .usage_daily_between("0000-01-01", "9999-12-31")
        .unwrap();
    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0].request_count, 2);
    assert_eq!(
        daily[0].unreported_count, 1,
        "the reported zero is not counted"
    );
}

#[test]
fn reported_requests_read_back_as_reported() {
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    storage
        .handle()
        .record_usage_requests(vec![record("reported", SystemTime::now(), Some(0.1))])
        .unwrap();
    storage.close();
    let rows = Database::open_unchecked(&config)
        .unwrap()
        .usage_requests_between(0, i64::MAX)
        .unwrap();
    assert!(rows[0].record.usage_reported);
}

// Given: a stored request with a generation observation, a stored one without it, and a row
//        whose observation is later than its own duration in the same batch
// When: the batch is recorded and the rows are read back
// Then: the observation survives a reopen, the row without one stays empty, and the abnormal
//       observation is dropped without losing the row, its price or its old TTFT
#[test]
fn a_generation_observation_round_trips_and_an_impossible_one_is_dropped_alone() {
    use event_bus::GenerationObservation;
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    let now = SystemTime::now();
    let observed = |id, generation| UsageRequestRecord {
        generation,
        ..record(id, now, Some(0.1))
    };
    storage
        .handle()
        .record_usage_requests(vec![
            observed(
                "observed",
                Some(GenerationObservation {
                    first_ms: 250,
                    usable_span: true,
                }),
            ),
            observed("old", None),
            observed(
                "impossible",
                Some(GenerationObservation {
                    first_ms: 901,
                    usable_span: true,
                }),
            ),
            observed(
                "burst",
                Some(GenerationObservation {
                    first_ms: 0,
                    usable_span: false,
                }),
            ),
        ])
        .unwrap();
    storage.close();

    let rows = Database::open_unchecked(&config)
        .unwrap()
        .usage_requests_between(0, i64::MAX)
        .unwrap();
    let by_id = |id: &str| {
        rows.iter()
            .find(|row| row.record.request_id == id)
            .unwrap_or_else(|| panic!("{id} is stored"))
            .record
            .clone()
    };
    assert_eq!(
        by_id("observed").generation,
        Some(GenerationObservation {
            first_ms: 250,
            usable_span: true,
        })
    );
    assert_eq!(by_id("old").generation, None);
    assert_eq!(
        by_id("burst").generation,
        Some(GenerationObservation {
            first_ms: 0,
            usable_span: false,
        }),
        "a real zero is kept"
    );
    let impossible = by_id("impossible");
    assert_eq!(impossible.generation, None);
    assert_eq!(impossible.ttft_ms, Some(300));
    assert_eq!(impossible.output_tokens, 20);
    assert_eq!(impossible.cost_usd, Some(0.1));
}

// Given: a stored request whose generation columns hold a value the writer cannot produce
//        (a negative first ms, a non-integer span flag) next to an ordinary row
// When: the request list is read back
// Then: the whole list still loads, only that observation is absent, and the row's own
//       fields and price are intact
#[test]
fn a_corrupt_stored_generation_column_only_drops_that_observation() {
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    let now = SystemTime::now();
    storage
        .handle()
        .record_usage_requests(vec![
            UsageRequestRecord {
                generation: Some(event_bus::GenerationObservation {
                    first_ms: 200,
                    usable_span: true,
                }),
                ..record("healthy", now, Some(0.2))
            },
            UsageRequestRecord {
                generation: Some(event_bus::GenerationObservation {
                    first_ms: 100,
                    usable_span: false,
                }),
                ..record("corrupt", now, Some(0.3))
            },
        ])
        .unwrap();
    storage.close();
    {
        let conn = Connection::open(&config.db_path).unwrap();
        conn.execute(
            "UPDATE usage_requests SET generation_ttft_ms = -5, generation_span_usable = 'yes' \
             WHERE request_id = 'corrupt'",
            [],
        )
        .unwrap();
    }

    let rows = Database::open_unchecked(&config)
        .unwrap()
        .usage_requests_between(0, i64::MAX)
        .unwrap();
    let by_id = |id: &str| {
        rows.iter()
            .find(|row| row.record.request_id == id)
            .unwrap_or_else(|| panic!("{id} is still listed"))
            .record
            .clone()
    };
    assert_eq!(
        by_id("healthy").generation,
        Some(event_bus::GenerationObservation {
            first_ms: 200,
            usable_span: true,
        })
    );
    let corrupt = by_id("corrupt");
    assert_eq!(corrupt.generation, None);
    assert_eq!(corrupt.cost_usd, Some(0.3));
    assert_eq!(corrupt.output_tokens, 20);
    assert_eq!(corrupt.ttft_ms, Some(300));
}

#[test]
fn a_usage_commit_is_announced_after_the_rows_are_visible_and_only_when_the_write_succeeded() {
    use std::sync::{Arc, Mutex};

    // Given: an observer that reads the ledger from another connection the moment it is called.
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    type Announcement = (Vec<Option<String>>, usize);
    let seen: Arc<Mutex<Vec<Announcement>>> = Arc::default();
    let observer: Arc<storage::UsageCommitObserver> = {
        let seen = Arc::clone(&seen);
        let reader = Mutex::new(Database::open_read_only(&config.db_path).unwrap());
        Arc::new(move |runs: &[Option<String>]| {
            let rows = reader
                .lock()
                .unwrap()
                .usage_requests_between(0, i64::MAX)
                .unwrap()
                .len();
            seen.lock().unwrap().push((runs.to_vec(), rows));
        })
    };
    handle.observe_usage_commits(&observer);
    let now = SystemTime::now();

    // When: a write is refused (a token count the ledger cannot store), then two succeed.
    let mut unstorable = record("req-bad", now, None);
    unstorable.input_tokens = u64::MAX;
    handle.record_usage_requests(vec![unstorable]).unwrap_err();
    assert!(seen.lock().unwrap().is_empty(), "a refused write is silent");
    let mut orphan = record("req-2", now, None);
    orphan.run_id = None;
    handle
        .record_usage_requests(vec![record("req-1", now, Some(0.25)), orphan])
        .unwrap();
    handle
        .record_usage_requests(vec![record("req-3", now, None)])
        .unwrap();

    // Then: each commit was announced once, after its rows could be read, with their runs.
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            (vec![Some("run-1".to_owned()), None], 2),
            (vec![Some("run-1".to_owned())], 3),
        ]
    );

    // And: a dropped observer is not called again.
    drop(observer);
    handle
        .record_usage_requests(vec![record("req-4", now, None)])
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
}

fn page<'a>(
    database: &Database,
    day: &'a str,
    configure: impl FnOnce(&mut storage::usage::UsageRequestPageQuery<'a>),
) -> (Vec<String>, bool) {
    let mut query = storage::usage::UsageRequestPageQuery {
        from_day: day,
        to_day: day,
        limit: 2,
        ..Default::default()
    };
    configure(&mut query);
    let (rows, more) = database.usage_requests_page(&query).unwrap();
    (
        rows.into_iter().map(|row| row.record.request_id).collect(),
        more,
    )
}

#[test]
fn a_request_page_follows_an_exclusive_keyset_newest_first_and_never_repeats_a_row() {
    // Given: five requests, three of them in the same nanosecond (ordered by id), one failed.
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    let base = SystemTime::now();
    let mut failed = record("c", base, None);
    failed.status = UsageStatus::Failed;
    failed.failure = Some("Timeout".into());
    handle
        .record_usage_requests(vec![
            record("a", base - Duration::from_secs(2), Some(0.1)),
            record("b", base - Duration::from_secs(1), Some(0.1)),
            failed,
            record("d", base, Some(0.1)),
            record("e", base, Some(0.1)),
        ])
        .unwrap();
    let database = Database::open_unchecked(&config).unwrap();
    let day = database.usage_local_today().unwrap();
    let at = |id: &str| {
        database
            .usage_requests_between(0, i64::MAX)
            .unwrap()
            .into_iter()
            .find(|row| row.record.request_id == id)
            .unwrap()
            .record
            .at_ns
    };

    // When: the pages are read one after another by the last row of the page before.
    let (first, more) = page(&database, &day, |_| {});
    assert_eq!(
        (first.as_slice(), more),
        (["e".into(), "d".into()].as_slice(), true)
    );
    let (second, more) = page(&database, &day, |query| query.before = Some((at("d"), "d")));
    assert_eq!(
        (second.as_slice(), more),
        (["c".into(), "b".into()].as_slice(), true)
    );

    // And: a request that arrives meanwhile does not move the page that follows.
    handle
        .record_usage_requests(vec![record("z", base + Duration::from_secs(5), Some(0.1))])
        .unwrap();
    let (third, more) = page(&database, &day, |query| query.before = Some((at("b"), "b")));

    // Then: the pages are disjoint, complete and the end is told.
    assert_eq!((third.as_slice(), more), (["a".into()].as_slice(), false));
    let (newest, _) = page(&database, &day, |_| {});
    assert_eq!(newest, ["z", "e"]);

    // And: Failed keeps the failed rows only; a limit larger than the rows reads them all.
    let (failed, more) = page(&database, &day, |query| query.failed_only = true);
    assert_eq!((failed.as_slice(), more), (["c".into()].as_slice(), false));
    storage.close();
}

#[test]
fn a_request_page_applies_the_owner_run_and_attribute_conditions() {
    // Given: requests of two runs, bound to two threads of two projects, by two roles.
    let temp_dir = TempDir::new().unwrap();
    let config = config(&temp_dir);
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    let now = SystemTime::now();
    let mut other = record("other", now - Duration::from_secs(1), Some(0.1));
    other.run_id = Some("run-2".into());
    other.role = Some("reviewer".into());
    other.model = "gpt-other".into();
    let mut unowned = record("unowned", now - Duration::from_secs(2), Some(0.1));
    unowned.run_id = None;
    // A child run is owned through its parent; a run no thread owns has no owner at all.
    let mut child = record("child", now - Duration::from_secs(3), Some(0.1));
    child.run_id = Some("run-3".into());
    child.parent_run_id = Some("run-1".into());
    let mut detached = record("detached", now - Duration::from_secs(4), Some(0.1));
    detached.run_id = Some("run-4".into());
    handle
        .record_usage_requests(vec![
            record("mine", now, Some(0.1)),
            other,
            unowned,
            child,
            detached,
        ])
        .unwrap();
    storage.close();
    own_runs(
        &config,
        &[("thread-1", "project-1"), ("thread-2", "project-2")],
        &[("run-1", "thread-1"), ("run-2", "thread-2")],
    );
    let database = Database::open_unchecked(&config).unwrap();
    let day = database.usage_local_today().unwrap();
    let ids = |configure: fn(&mut storage::usage::UsageRequestPageQuery<'_>)| {
        let mut ids = page(&database, &day, |query| {
            query.limit = 10;
            configure(query);
        })
        .0;
        ids.sort();
        ids
    };
    let runs = ["run-2".to_owned(), "other-run".to_owned()];

    // Then: each condition narrows the same way the summary's predicate does, and a
    // request without an owner matches no project.
    assert_eq!(
        ids(|_| {}),
        ["child", "detached", "mine", "other", "unowned"]
    );
    assert_eq!(ids(|q| q.project_id = Some("project-1")), ["child", "mine"]);
    assert_eq!(ids(|q| q.project_id = Some("project-2")), ["other"]);
    assert_eq!(
        ids(|q| {
            q.project_id = Some("project-1");
            q.run_id = Some("run-3");
        }),
        ["child"]
    );
    assert_eq!(
        ids(|q| q.project_id = Some("project-unknown")),
        Vec::<String>::new()
    );
    let owners = database
        .usage_requests_between(0, i64::MAX)
        .unwrap()
        .into_iter()
        .map(|row| (row.record.request_id, (row.thread_id, row.project_id)))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        owners["child"],
        (Some("thread-1".into()), Some("project-1".into()))
    );
    assert_eq!(owners["detached"], (None, None));
    assert_eq!(owners["unowned"], (None, None));
    // The rows the page itself returns carry the owner too: under a project, the root and the
    // child of the project's thread name that project; without one, a row nobody owns has none.
    let returned = |project: Option<&str>| {
        let query = storage::usage::UsageRequestPageQuery {
            from_day: &day,
            to_day: &day,
            project_id: project,
            limit: 10,
            ..Default::default()
        };
        let (rows, more) = database.usage_requests_page(&query).unwrap();
        assert!(!more);
        rows.into_iter()
            .map(|row| (row.record.request_id, row.thread_id, row.project_id))
            .collect::<Vec<_>>()
    };
    let owned = |id: &str, thread: &str, project: &str| {
        (
            id.to_owned(),
            Some(thread.to_owned()),
            Some(project.to_owned()),
        )
    };
    assert_eq!(
        returned(Some("project-1")),
        [
            owned("mine", "thread-1", "project-1"),
            owned("child", "thread-1", "project-1")
        ]
    );
    assert_eq!(
        returned(None),
        [
            owned("mine", "thread-1", "project-1"),
            owned("other", "thread-2", "project-2"),
            ("unowned".to_owned(), None, None),
            owned("child", "thread-1", "project-1"),
            ("detached".to_owned(), None, None),
        ]
    );
    assert_eq!(ids(|q| q.run_id = Some("run-2")), ["other"]);
    assert_eq!(ids(|q| q.model = Some("gpt-other")), ["other"]);
    assert_eq!(
        ids(|q| q.role = Some("worker")),
        ["child", "detached", "mine", "unowned"]
    );
    assert_eq!(
        ids(|q| q.purpose = Some("compaction")),
        Vec::<String>::new()
    );
    assert_eq!(
        page(&database, &day, |q| q.run_ids = Some(&runs)).0,
        ["other"]
    );
    assert_eq!(
        page(&database, &day, |q| {
            q.run_ids = Some(&[]);
        })
        .0,
        Vec::<String>::new()
    );
}

#[test]
fn a_request_page_does_not_see_rows_a_roll_up_moved_and_its_cursor_still_works() {
    // Given: an old request, a recent one and a cursor on the recent one.
    let temp_dir = TempDir::new().unwrap();
    let config = StorageConfig {
        usage_retention_days: 30,
        ..config(&temp_dir)
    };
    let storage = Storage::open(config.clone()).unwrap();
    let now = SystemTime::now();
    let old = now - Duration::from_secs(40 * 86_400);
    storage
        .handle()
        .record_usage_requests(vec![
            record("old", old, Some(0.1)),
            record("recent", now, Some(0.1)),
        ])
        .unwrap();
    let database = Database::open_unchecked(&config).unwrap();
    let today = database.usage_local_clock().unwrap().today;
    let wide = |database: &Database, before: Option<(i64, &str)>| {
        let query = storage::usage::UsageRequestPageQuery {
            from_day: "0000-01-01",
            to_day: &today,
            before,
            limit: 10,
            ..Default::default()
        };
        database
            .usage_requests_page(&query)
            .unwrap()
            .0
            .into_iter()
            .map(|row| row.record.request_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(wide(&database, None), ["recent", "old"]);
    let recent_at = system_time_to_ns(now).unwrap();

    // When: maintenance moves the old row into the daily totals.
    storage.handle().checkpoint_now().unwrap();
    let database = Database::open_unchecked(&config).unwrap();

    // Then: the old row is no longer listed, and the page after the cursor is empty
    // rather than failing.
    assert_eq!(wide(&database, None), ["recent"]);
    assert!(wide(&database, Some((recent_at, "recent"))).is_empty());
    storage.close();
}
