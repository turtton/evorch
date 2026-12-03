//! ADR 0041 順序 5 acceptance: settings, budget eviction order, oversize,
//! retry backoff, physical admission / reclaim, leases and requests, and the
//! background schedule. Time is passed explicitly or observed through
//! channels; nothing sleeps.

use std::sync::mpsc;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use secret_guard::SecretRedactor;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::capacity::{self, MEASURED_POLICY, Measurement};
use super::work::{self, Env, IndexRuntime};
use super::{Control, Registration, RegistrationProgress, ThreadIndexCounters, should_step};
use crate::db::{FileSizes, file_sizes};
use crate::repo::thread_index::{SqliteSnapshotStore, SqliteThreadIndex};
use crate::thread_index::*;
use crate::writer::Command;
use crate::{Database, HardLimits, RunContextRecord, Storage, StorageConfig};

const S: i64 = 1_000_000_000;
const HOUR: i64 = 3_600 * S;
const MIB: u64 = 1 << 20;

fn gui() -> IndexOwner {
    IndexOwner {
        id: "gui-1".into(),
        kind: IndexOwnerKind::Gui,
    }
}

fn cli() -> IndexOwner {
    IndexOwner {
        id: "cli-1".into(),
        kind: IndexOwnerKind::Cli,
    }
}

fn enabled(max_bytes: u64) -> ThreadIndexSettings {
    ThreadIndexSettings {
        enabled: true,
        max_bytes,
    }
}

fn messages(body: &str) -> Value {
    json!([{"role": "user", "content": [{"type": "text", "text": body}]}])
}

fn write(run_id: &str, body: &str, at: i64, status: ProvenanceStatus) -> SnapshotWrite {
    let messages = messages(body);
    SnapshotWrite {
        record: RunContextRecord {
            run_id: run_id.into(),
            role: "worker".into(),
            name: "worker".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: messages.to_string(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Done".into(),
            restorable: true,
            updated_at_ns: at,
            host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: None,
        binding: None,
        status,
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 1,
            checkpoint_count: 0,
            messages: vec![MessageProvenance {
                raw_index: 0,
                ordinal: 0,
                blocks: vec![BlockProvenance {
                    block_index: 0,
                    origin: BlockOrigin::Native,
                    excluded_reason: None,
                }],
            }],
        },
    }
}

fn verified(run_id: &str, body: &str, at: i64) -> SnapshotWrite {
    write(
        run_id,
        body,
        at,
        ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
    )
}

#[derive(Debug)]
struct Row {
    state: String,
    evicted_reason: Option<String>,
    last_error_code: Option<String>,
    attempts: u32,
    next_attempt_at_ns: Option<i64>,
    charged: u64,
    indexed_at_ns: Option<i64>,
    blocks: u64,
}

fn row(conn: &Connection, run_id: &str) -> Row {
    conn.query_row(
        "SELECT state, evicted_reason, last_error_code, attempt_count, next_attempt_at_ns, \
         charged_bytes, indexed_at_ns, \
         (SELECT COUNT(*) FROM conversation_blocks b WHERE b.run_id = r.run_id) \
         FROM thread_index_runs r WHERE run_id = ?1",
        [run_id],
        |row| {
            Ok(Row {
                state: row.get(0)?,
                evicted_reason: row.get(1)?,
                last_error_code: row.get(2)?,
                attempts: row.get(3)?,
                next_attempt_at_ns: row.get(4)?,
                charged: row.get(5)?,
                indexed_at_ns: row.get(6)?,
                blocks: row.get(7)?,
            })
        },
    )
    .unwrap()
}

struct Fixture {
    _dir: Option<TempDir>,
    db: Database,
    config: StorageConfig,
    rt: IndexRuntime,
    redactor: SecretRedactor,
}

impl Fixture {
    fn new(max_bytes: u64) -> Self {
        Self::at(TempDir::new().unwrap(), max_bytes)
    }

    fn at(dir: TempDir, max_bytes: u64) -> Self {
        let config = StorageConfig {
            db_path: dir.path().join("index.db"),
            thread_index: enabled(max_bytes),
            ..StorageConfig::default()
        };
        let db = Database::open(&config).unwrap();
        let mut rt = IndexRuntime::new(config.thread_index);
        let env = Env {
            conn: &db.conn,
            db_path: &config.db_path,
            limits: &config.hard_limits,
        };
        work::apply_settings(env, &mut rt, config.thread_index, S).unwrap();
        Self {
            _dir: Some(dir),
            db,
            config,
            rt,
            redactor: SecretRedactor::from_env(),
        }
    }

    /// Another process on the same database (own connection and runtime).
    fn peer(&self) -> Self {
        let db = Database::open(&self.config).unwrap();
        let mut rt = IndexRuntime::new(self.config.thread_index);
        let env = Env {
            conn: &db.conn,
            db_path: &self.config.db_path,
            limits: &self.config.hard_limits,
        };
        work::apply_settings(env, &mut rt, self.config.thread_index, S).unwrap();
        Self {
            _dir: None,
            db,
            config: self.config.clone(),
            rt,
            redactor: SecretRedactor::from_env(),
        }
    }

    fn conn(&self) -> &Connection {
        &self.db.conn
    }

    fn control(&mut self, now_ns: i64) -> Control<'_> {
        Control {
            env: Env {
                conn: &self.db.conn,
                db_path: &self.config.db_path,
                limits: &self.config.hard_limits,
            },
            rt: &mut self.rt,
            redactor: &self.redactor,
            now_ns,
        }
    }

    fn save(&self, write: &SnapshotWrite) -> SnapshotReceipt {
        SqliteSnapshotStore::new(self.conn())
            .save_snapshot_bundle(write)
            .unwrap()
    }

    fn lease(&mut self, owner: &IndexOwner, now_ns: i64) -> IndexLease {
        match self
            .control(now_ns)
            .acquire_lease(owner, now_ns, HOUR)
            .unwrap()
        {
            LeaseResult::Acquired(lease) => lease,
            other => panic!("lease not acquired: {other:?}"),
        }
    }

    /// Steps until the job reports anything but progress.
    fn drive(&mut self, lease: &IndexLease, now_ns: i64) -> IndexStepResult {
        for _ in 0..10_000 {
            let result = self.control(now_ns).step(lease, now_ns).unwrap();
            if result != IndexStepResult::Progress {
                return result;
            }
        }
        panic!("index did not settle");
    }

    fn charge(&self, run_id: &str) -> u64 {
        let bundle = SqliteSnapshotStore::new(self.conn())
            .load_snapshot_bundle(run_id)
            .unwrap()
            .unwrap();
        let input = extract_snapshot_bundle(&bundle, &self.redactor).unwrap();
        account_index_input(&input, DEFAULT_ACCOUNTING_POLICY)
            .unwrap()
            .charged_bytes
    }

    fn row(&self, run_id: &str) -> Row {
        row(self.conn(), run_id)
    }

    fn sizes(&self) -> FileSizes {
        file_sizes(&self.config.db_path).unwrap()
    }

    fn pinned_wal_reader(&self) -> Connection {
        // Migrations can cross SQLite's autocheckpoint threshold and leave a
        // fully checkpointed, preallocated WAL. A reader of that snapshot need
        // not pin WAL frames, so first start a fresh WAL with committed data.
        assert!(
            capacity::checkpoint_truncate(self.conn())
                .unwrap()
                .complete()
        );
        self.conn()
            .execute_batch(
                "CREATE TABLE test_wal_pin(value INTEGER); INSERT INTO test_wal_pin VALUES(1);",
            )
            .unwrap();
        let reader = Connection::open(&self.config.db_path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM conversation_blocks;")
            .unwrap();
        assert!(
            !capacity::checkpoint_truncate(self.conn())
                .unwrap()
                .complete(),
            "the active reader must prevent WAL truncation"
        );
        reader
    }
}

fn idle() -> IndexStepResult {
    IndexStepResult::Idle {
        next_wake_at_ns: None,
    }
}

#[test]
fn step_scheduling_prefers_idle_but_never_starves() {
    assert!(should_step(true, 0, Duration::ZERO));
    assert!(!should_step(false, 31, Duration::from_millis(99)));
    assert!(should_step(false, 32, Duration::ZERO));
    assert!(should_step(false, 0, Duration::from_millis(100)));
}

#[test]
fn startup_applies_accounting_version_and_indexes_newest_first() {
    let mut fx = Fixture::new(512 * MIB);
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, S), idle());
    let versions: (u32, u32) = fx
        .conn()
        .query_row(
            "SELECT extractor_version, accounting_version FROM thread_index_state",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(versions, (EXTRACTOR_VERSION, ACCOUNTING_VERSION));
    fx.save(&verified("run-old", "older conversation", 10 * S));
    fx.save(&verified("run-new", "newer conversation", 20 * S));
    let lease = fx.lease(&gui(), 100 * S);
    let mut now = 100 * S;
    loop {
        now += 1;
        match fx.control(now).step(&lease, now).unwrap() {
            IndexStepResult::Progress => {}
            result => {
                assert_eq!(result, idle());
                break;
            }
        }
    }
    let (old, new) = (fx.row("run-old"), fx.row("run-new"));
    assert_eq!(
        (old.state.as_str(), new.state.as_str()),
        ("indexed", "indexed")
    );
    assert!(
        new.indexed_at_ns < old.indexed_at_ns,
        "newer run must be indexed first"
    );
    assert_eq!(fx.rt.counters.commits, 2);
}

#[test]
fn logical_budget_evicts_only_older_runs_one_per_step() {
    let mut fx = Fixture::new(512 * MIB);
    for (run, at) in [("run-a", 30), ("run-b", 20), ("run-c", 10)] {
        fx.save(&verified(
            run,
            &format!("{run} body {}", "x".repeat(2_000)),
            at * S,
        ));
    }
    let charge = fx.charge("run-a");
    // Room for exactly two runs.
    let budget = enabled(2 * charge + charge / 2);
    fx.control(S).apply_index_settings(budget).unwrap();
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    assert_eq!(fx.row("run-a").state, "indexed");
    assert_eq!(fx.row("run-b").state, "indexed");
    // Nothing older than run-c holds bytes: it evicts itself, never a newer run.
    let c = fx.row("run-c");
    assert_eq!(
        (c.state.as_str(), c.evicted_reason.as_deref()),
        ("evicted", Some("logical_budget"))
    );
    fx.save(&verified(
        "run-d",
        &format!("run-d body {}", "x".repeat(2_000)),
        40 * S,
    ));
    let before = fx.rt.counters.evictions;
    assert_eq!(fx.drive(&lease, 3 * S), idle());
    assert_eq!(
        fx.rt.counters.evictions,
        before + 1,
        "one older run per step"
    );
    assert_eq!(fx.row("run-b").state, "evicted");
    assert_eq!(fx.row("run-a").state, "indexed");
    assert_eq!(fx.row("run-d").state, "indexed");
    let total: u64 = fx
        .conn()
        .query_row(
            "SELECT SUM(charged_bytes) FROM thread_index_runs",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(total <= budget.max_bytes);
}

#[test]
fn raising_the_limit_keeps_evicted_runs_until_include_evicted() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-new", &"n".repeat(3_000), 20 * S));
    fx.save(&verified("run-old", &"o".repeat(3_000), 10 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let charge = fx.row("run-new").charged;
    fx.control(3 * S)
        .apply_index_settings(enabled(charge + 10))
        .unwrap();
    assert_eq!(fx.drive(&lease, 3 * S), idle());
    assert_eq!(fx.row("run-old").state, "evicted");
    let receipt = fx
        .control(4 * S)
        .apply_index_settings(enabled(512 * MIB))
        .unwrap();
    assert_eq!(receipt.settings.max_bytes, 512 * MIB);
    assert_eq!(fx.drive(&lease, 5 * S), idle());
    assert_eq!(
        fx.row("run-old").state,
        "evicted",
        "a raised limit revives nothing"
    );
    let request = ReindexRequest {
        canonical_project: None,
        since_ns: None,
        include_evicted: true,
    };
    let submitted = fx
        .control(6 * S)
        .submit_request(&request, &gui(), 6 * S, HOUR)
        .unwrap();
    assert_eq!(fx.drive(&lease, 7 * S), idle());
    assert_eq!(fx.row("run-old").state, "indexed");
    let status = fx
        .control(8 * S)
        .request_status(&submitted.request_id, 8 * S)
        .unwrap();
    assert!(matches!(
        status.progress,
        RequestProgress::Terminal(ReindexResult::Completed { .. })
    ));
}

#[test]
fn settings_shrink_is_deferred_and_evicts_one_oldest_run_per_step() {
    let mut fx = Fixture::new(512 * MIB);
    for run in ["run-c", "run-b", "run-a"] {
        fx.save(&verified(run, &"old index ".repeat(300), 10 * S));
    }
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let before = fx.rt.counters.evictions;
    let receipt = fx.control(3 * S).apply_index_settings(enabled(0)).unwrap();
    assert_eq!(receipt.settings.max_bytes, 0);
    assert_eq!(
        fx.rt.counters.evictions, before,
        "receipt is not bulk eviction"
    );
    fx.save(&verified("run-new", "no growth during adjustment", 20 * S));
    for (offset, run) in ["run-a", "run-b", "run-c"].into_iter().enumerate() {
        assert_eq!(
            fx.control(4 * S).step(&lease, 4 * S).unwrap(),
            IndexStepResult::Progress
        );
        assert_eq!(fx.rt.counters.evictions, before + offset as u64 + 1);
        assert_eq!(
            fx.row(run).state,
            "evicted",
            "creation time ties use run_id"
        );
        assert_eq!(fx.row("run-new").blocks, 0);
    }
}

#[test]
fn settings_shrink_preserves_old_blocks_when_db_or_pinned_wal_cannot_admit_delete() {
    for wal_limited in [false, true] {
        let mut fx = Fixture::new(512 * MIB);
        fx.save(&verified("run-old", &"retained ".repeat(400), 10 * S));
        let lease = fx.lease(&gui(), S);
        assert_eq!(fx.drive(&lease, 2 * S), idle());
        let reader = fx.pinned_wal_reader();
        let sizes = fx.sizes();
        if wal_limited {
            fx.config.hard_limits.max_wal_bytes = sizes.wal + 1;
        } else {
            fx.config.hard_limits.max_db_bytes = sizes.total() + MEASURED_POLICY.reserve_bytes();
        }
        fx.control(3 * S).apply_index_settings(enabled(0)).unwrap();
        assert_eq!(
            fx.row("run-old").state,
            "indexed",
            "no unadmitted settings delete"
        );
        let outcome = fx.drive(&lease, 4 * S);
        if wal_limited {
            waiting(outcome);
        } else {
            assert!(matches!(outcome, IndexStepResult::Paused(_)));
        }
        assert_eq!(fx.row("run-old").blocks, 1);
        assert_eq!(fx.rt.counters.evictions, 0);
        assert!(
            !capacity::checkpoint_truncate(fx.conn()).unwrap().complete(),
            "reader pins WAL"
        );
        reader.execute_batch("ROLLBACK").unwrap();
        fx.config.hard_limits = HardLimits::default();
        fx.control(5 * S).apply_index_settings(enabled(0)).unwrap();
        assert_eq!(fx.drive(&lease, 6 * S), idle());
        assert_eq!(fx.row("run-old").state, "evicted");
    }
}

#[test]
fn self_eviction_of_previous_revision_requires_delete_admission() {
    for oversized_step in [false, true] {
        let mut fx = Fixture::new(512 * MIB);
        fx.save(&verified("run-old", &"old ".repeat(800), 10 * S));
        let lease = fx.lease(&gui(), S);
        assert_eq!(fx.drive(&lease, 2 * S), idle());
        let old_charge = fx.row("run-old").charged;
        fx.control(3 * S)
            .apply_index_settings(enabled(old_charge + 1))
            .unwrap();
        let body = "new ".repeat(if oversized_step { 140_000 } else { 2_000 });
        fx.save(&verified("run-old", &body, 20 * S));
        let mut work = work::next_work(fx.conn()).unwrap().unwrap();
        work.lease_epoch = lease.epoch;
        let input = work::extract(fx.conn(), &work, &fx.redactor).unwrap();
        fx.rt.ready = Some((work, Ok(input)));
        let reader = Connection::open(&fx.config.db_path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM conversation_blocks;")
            .unwrap();
        fx.config.hard_limits.max_wal_bytes = fx.sizes().wal + 1;
        waiting(fx.drive(&lease, 4 * S));
        let retained = fx.row("run-old");
        assert_eq!(
            (retained.state.as_str(), retained.blocks, retained.charged),
            ("pending", 1, old_charge)
        );
        assert_eq!(fx.rt.counters.evictions, 0);
        reader.execute_batch("ROLLBACK").unwrap();
        fx.config.hard_limits = HardLimits::default();
        fx.control(5 * S)
            .apply_index_settings(enabled(old_charge + 1))
            .unwrap();
        assert_eq!(fx.drive(&lease, 6 * S), idle());
        assert_eq!(fx.row("run-old").state, "evicted");
    }
}

#[test]
fn reaccounting_is_deferred_and_cannot_delete_through_pinned_wal_limit() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-old", &"old ".repeat(800), 10 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let old_charge = fx.row("run-old").charged;
    let reader = fx.pinned_wal_reader();
    fx.config.hard_limits.max_wal_bytes = fx.sizes().wal + 1;
    fx.rt.accounting.version += 1;
    fx.rt.accounting.per_run_bytes += old_charge;
    fx.control(3 * S)
        .apply_index_settings(enabled(old_charge + 1))
        .unwrap();
    assert_eq!(
        fx.row("run-old").charged,
        old_charge,
        "receipt must not reaccount eagerly"
    );
    waiting(fx.drive(&lease, 4 * S));
    assert_eq!(fx.row("run-old").blocks, 1);
    reader.execute_batch("ROLLBACK").unwrap();
    fx.config.hard_limits = HardLimits::default();
    fx.control(5 * S)
        .apply_index_settings(enabled(old_charge + 1))
        .unwrap();
    assert_eq!(fx.drive(&lease, 6 * S), idle());
    assert_eq!(fx.row("run-old").state, "evicted");
}

#[test]
fn settings_adjustment_resumes_from_persisted_rows_after_restart() {
    let mut fx = Fixture::new(512 * MIB);
    for (run, at) in [("run-c", 30), ("run-b", 20), ("run-a", 10)] {
        fx.save(&verified(run, &"persistent index ".repeat(200), at * S));
    }
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.config.thread_index = enabled(0);
    let settings = fx.config.thread_index;
    fx.control(3 * S).apply_index_settings(settings).unwrap();
    let zero = PlannedGrowth::Bounded {
        db: 0,
        wal: 0,
        shm: 0,
    };
    assert_eq!(
        fx.control(3 * S).capacity_status(zero).unwrap().state,
        CapacityState::IndexPaused(IndexPauseReason::SettingsAdjustment)
    );
    assert_eq!(
        fx.control(4 * S).step(&lease, 4 * S).unwrap(),
        IndexStepResult::Progress
    );
    assert_eq!(fx.row("run-a").state, "evicted");
    let mut restarted = fx.peer();
    let lease = restarted.lease(&gui(), 5 * S);
    assert_eq!(
        restarted.row("run-b").state,
        "indexed",
        "restart receipt deletes nothing"
    );
    assert_eq!(restarted.drive(&lease, 6 * S), idle());
    assert_eq!(restarted.rt.counters.evictions, 2);
    assert_eq!(restarted.row("run-c").state, "evicted");
}

#[test]
fn admitted_settings_delete_grows_pinned_wal_within_the_planned_bound() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-old", &"deletion WAL ".repeat(400), 10 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let reader = fx.pinned_wal_reader();
    let page_size = capacity::page_size(fx.conn()).unwrap();
    let growth = MEASURED_POLICY.planned_growth(
        fx.row("run-old").charged,
        page_size,
        capacity::freelist_bytes(fx.conn(), page_size).unwrap(),
        true,
    );
    let PlannedGrowth::Bounded { db, wal, shm } = growth else {
        panic!("bounded deletion");
    };
    fx.control(3 * S).apply_index_settings(enabled(0)).unwrap();
    let before = fx.sizes();
    fx.config.hard_limits.max_db_bytes =
        before.total() + db + wal + shm + MEASURED_POLICY.reserve_bytes() + 1;
    fx.config.hard_limits.max_wal_bytes = before.wal + wal + 1;
    assert_eq!(
        fx.control(4 * S).step(&lease, 4 * S).unwrap(),
        IndexStepResult::Progress
    );
    assert_eq!(fx.row("run-old").state, "evicted");
    let after = fx.sizes();
    assert!(
        after.wal > before.wal,
        "logical deletion still appends WAL frames"
    );
    assert!(after.wal <= before.wal + wal);
    assert!(after.total() <= before.total() + db + wal + shm);
    assert!(after.total() + MEASURED_POLICY.reserve_bytes() < fx.config.hard_limits.max_db_bytes);
    assert!(!capacity::checkpoint_truncate(fx.conn()).unwrap().complete());
    reader.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn deletion_outside_the_measured_step_keeps_the_old_index() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified(
        "run-old",
        &"legacy large index ".repeat(200),
        10 * S,
    ));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    // A future smaller envelope (or an index written by an older policy).
    fx.rt.policy.step_max_text_bytes = 1;
    fx.control(3 * S).apply_index_settings(enabled(0)).unwrap();
    let IndexStepResult::Paused(status) = fx.drive(&lease, 4 * S) else {
        panic!("must pause");
    };
    assert_eq!(
        status.state,
        CapacityState::IndexPaused(IndexPauseReason::GrowthUnbounded)
    );
    assert_eq!(fx.row("run-old").blocks, 1);
    assert_eq!(fx.rt.counters.evictions, 0);
    let env = Env {
        conn: &fx.db.conn,
        db_path: &fx.config.db_path,
        limits: &fx.config.hard_limits,
    };
    assert!(
        !work::recheck_pause(env, &mut fx.rt).unwrap(),
        "an unbounded delete cannot falsely resume with the insert bound"
    );
}

#[test]
fn replacement_admits_old_delete_and_new_insert_as_one_bounded_step() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-old", &"o".repeat(4_000), 10 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.save(&verified("run-old", &"n".repeat(4_000), 20 * S));
    // Each half is within the envelope, their combined write is not.
    fx.rt.policy.step_max_text_bytes = 7_999;
    let IndexStepResult::Paused(status) = fx.drive(&lease, 3 * S) else {
        panic!("must pause");
    };
    assert_eq!(
        status.state,
        CapacityState::IndexPaused(IndexPauseReason::GrowthUnbounded)
    );
    assert_eq!(fx.row("run-old").state, "pending");
    assert_eq!(fx.row("run-old").blocks, 1);
    let text: String = fx
        .conn()
        .query_row(
            "SELECT text FROM conversation_blocks WHERE run_id = 'run-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(text, "o".repeat(4_000));
}

fn searchable_runs(fx: &Fixture, runs: &[String]) -> Vec<String> {
    fx.db
        .conversation_scan_chunk(
            &crate::thread_search::ConversationScan {
                runs,
                kinds: &[IndexBlockKind::Text],
                after: None,
            },
            crate::thread_search::ScanLimits {
                max_blocks: 100,
                max_bytes: usize::MAX,
            },
        )
        .unwrap()
        .blocks
        .into_iter()
        .map(|candidate| candidate.run_id)
        .collect()
}

#[test]
fn lowering_coefficients_and_budget_keeps_every_run_that_fits_after_reaccounting() {
    for count in [1, 3] {
        let mut fx = Fixture::new(512 * MIB);
        fx.rt.accounting.version += 1;
        fx.rt.accounting.per_run_bytes = 100_000;
        fx.control(S)
            .apply_index_settings(enabled(512 * MIB))
            .unwrap();
        let runs: Vec<String> = (0..count).map(|n| format!("run-{n}")).collect();
        for (n, run) in runs.iter().enumerate() {
            fx.save(&verified(
                run,
                "retained searchable conversation",
                (10 + n as i64) * S,
            ));
        }
        let lease = fx.lease(&gui(), S);
        assert_eq!(fx.drive(&lease, 2 * S), idle());
        let mut policy = DEFAULT_ACCOUNTING_POLICY;
        policy.version = fx.rt.accounting.version + 1;
        let expected: u64 = runs.iter().map(|run| {
            let (text, attrs, blocks) = fx.conn().query_row(
                "SELECT text_bytes, attribute_bytes, block_count FROM thread_index_runs WHERE run_id = ?1",
                [run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            reaccount_index(text, attrs, blocks, policy).unwrap().charged_bytes
        }).sum();
        assert!(expected < fx.row(&runs[0]).charged);
        fx.rt.accounting = policy;
        fx.control(3 * S)
            .apply_index_settings(enabled(expected + 1))
            .unwrap();
        // The first reaccount must not evict because later runs still have
        // old charges. Search remains available throughout accounting.
        assert_eq!(
            fx.control(4 * S).step(&lease, 4 * S).unwrap(),
            IndexStepResult::Progress
        );
        assert_eq!(
            fx.rt.counters.evictions, 0,
            "mixed old/new total must not cause eviction"
        );
        assert_eq!(searchable_runs(&fx, &runs), runs);
        assert_eq!(fx.drive(&lease, 5 * S), idle());
        assert_eq!(fx.rt.counters.evictions, 0);
        assert_eq!(searchable_runs(&fx, &runs), runs);
        for run in &runs {
            assert_eq!(fx.row(run).state, "indexed");
        }
    }
}

/// Rewrites the store as accounting version 1 left it: each indexed run is
/// charged an extra `ceil(text * 2387 / 1000)` for the trigram table that no
/// longer exists, and the applied version is the previous one.
fn charge_as_previous_accounting(fx: &Fixture, runs: &[String]) {
    let previous = ACCOUNTING_VERSION - 1;
    for run in runs {
        let (text, charged): (u64, u64) = fx
            .conn()
            .query_row(
                "SELECT text_bytes, charged_bytes FROM thread_index_runs WHERE run_id = ?1",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        fx.conn()
            .execute(
                "UPDATE thread_index_runs SET charged_bytes = ?2, accounting_version = ?3, \
                 indexed_accounting_version = ?3 WHERE run_id = ?1",
                rusqlite::params![run, charged + (text * 2387).div_ceil(1000), previous],
            )
            .unwrap();
    }
    fx.conn()
        .execute(
            "UPDATE thread_index_state SET accounting_version = ?1 WHERE id = 1",
            [previous],
        )
        .unwrap();
}

#[test]
fn a_store_charged_with_the_dropped_fts_term_is_reaccounted_in_place_without_eviction() {
    let mut fx = Fixture::new(512 * MIB);
    let runs: Vec<String> = (0..3).map(|n| format!("run-{n}")).collect();
    for (n, run) in runs.iter().enumerate() {
        fx.save(&verified(
            run,
            &"fts free ".repeat(500),
            (10 + n as i64) * S,
        ));
    }
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let current: Vec<u64> = runs.iter().map(|run| fx.row(run).charged).collect();
    assert!(current.iter().all(|charge| *charge > 0));

    charge_as_previous_accounting(&fx, &runs);
    // The budget holds the re-accounted total but not the old one, so a run
    // would be evicted if the old charges were kept.
    let budget = current.iter().sum::<u64>() + 1;
    fx.control(3 * S)
        .apply_index_settings(enabled(budget))
        .unwrap();
    assert_eq!(fx.drive(&lease, 4 * S), idle());

    assert_eq!(fx.rt.counters.evictions, 0);
    assert_eq!(searchable_runs(&fx, &runs), runs);
    for (run, charge) in runs.iter().zip(&current) {
        let row = fx.row(run);
        assert_eq!(row.state, "indexed");
        assert_eq!(row.charged, *charge);
    }
}

#[test]
fn a_reindex_requested_before_the_accounting_adjustment_settles_still_reindexes_every_run() {
    // Given: runs indexed under the previous accounting version, not yet re-accounted,
    // and a WAL that a reader pins at its limit.
    let mut fx = Fixture::new(512 * MIB);
    let runs = indexed_runs(&mut fx, 3);
    charge_as_previous_accounting(&fx, &runs);
    let before: Vec<u64> = runs.iter().map(|run| fx.row(run).charged).collect();
    let reader = fx.pinned_wal_reader();

    // When: a request is registered before the adjustment step ran.
    let submitted = fx
        .control(4 * S)
        .submit_request(&all(), &cli(), 4 * S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("the lease is the request's own");
    };

    // Then: only the run headers moved to the current version. The charges are the
    // adjustment step's to rewrite, under its capacity admission, so they are
    // untouched, and the adjustment is still pending with nothing evicted.
    for (run, charged) in runs.iter().zip(&before) {
        let (version, indexed_version): (u32, Option<u32>) = fx
            .conn()
            .query_row(
                "SELECT accounting_version, indexed_accounting_version \
                 FROM thread_index_runs WHERE run_id = ?1",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(version, ACCOUNTING_VERSION);
        assert_eq!(indexed_version, Some(ACCOUNTING_VERSION - 1));
        assert_eq!(fx.row(run).charged, *charged, "a freeze must not reaccount");
    }
    let zero = PlannedGrowth::Bounded {
        db: 0,
        wal: 0,
        shm: 0,
    };
    assert_eq!(
        fx.control(4 * S).capacity_status(zero).unwrap().state,
        CapacityState::IndexPaused(IndexPauseReason::SettingsAdjustment)
    );
    assert_eq!(fx.rt.counters.evictions, 0);
    fx.config.hard_limits.max_wal_bytes = fx.sizes().wal + 1;
    waiting(fx.drive(&lease, 5 * S));
    for (run, charged) in runs.iter().zip(&before) {
        assert_eq!(
            fx.row(run).charged,
            *charged,
            "the pinned WAL admits no write"
        );
    }

    // When: the WAL is released and the owner drives the adjustment and the request.
    reader.execute_batch("ROLLBACK").unwrap();
    fx.config.hard_limits = HardLimits::default();
    assert_eq!(fx.drive(&lease, 6 * S), idle());

    // Then: every target was re-indexed; the version change alone is no gap.
    let ReindexResult::Completed { summary, .. } = terminal(&mut fx, &submitted.request_id, 7 * S)
    else {
        panic!("a request over runs that only needed re-accounting completes without gaps");
    };
    assert_eq!((summary.target_count, summary.succeeded), (3, 3));
    assert_eq!(fx.rt.counters.evictions, 0);
    for run in &runs {
        assert_eq!(fx.row(run).state, "indexed");
        assert_eq!(fx.row(run).charged, fx.charge(run));
    }
}

#[test]
fn reaccounting_and_eviction_phases_resume_separately_and_only_remove_the_needed_oldest_run() {
    let mut fx = Fixture::new(512 * MIB);
    fx.rt.accounting.version += 1;
    fx.rt.accounting.per_run_bytes = 100_000;
    fx.control(S)
        .apply_index_settings(enabled(512 * MIB))
        .unwrap();
    let runs = ["run-a", "run-b", "run-c"].map(str::to_owned);
    for run in &runs {
        fx.save(&verified(run, "phase index", 10 * S));
    }
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let policy = AccountingPolicy {
        version: fx.rt.accounting.version + 1,
        ..DEFAULT_ACCOUNTING_POLICY
    };
    let new_charge = fx.charge("run-a");
    let settings = enabled(2 * new_charge);
    fx.config.thread_index = settings;
    fx.rt.accounting = policy;
    fx.control(3 * S).apply_index_settings(settings).unwrap();
    let zero = PlannedGrowth::Bounded {
        db: 0,
        wal: 0,
        shm: 0,
    };
    assert_eq!(
        fx.control(3 * S).capacity_status(zero).unwrap().adjustment,
        Some(IndexAdjustmentPhase::Reaccounting)
    );
    assert_eq!(
        fx.control(4 * S).step(&lease, 4 * S).unwrap(),
        IndexStepResult::Progress
    );
    assert_eq!(fx.rt.counters.evictions, 0);
    let mut restarted = fx.peer();
    restarted.rt.accounting = policy;
    restarted
        .control(5 * S)
        .apply_index_settings(settings)
        .unwrap();
    let lease = restarted.lease(&gui(), 5 * S);
    for _ in 0..2 {
        assert_eq!(
            restarted.control(6 * S).step(&lease, 6 * S).unwrap(),
            IndexStepResult::Progress
        );
        assert_eq!(restarted.rt.counters.evictions, 0);
        assert_eq!(searchable_runs(&restarted, &runs), runs);
    }
    assert_eq!(
        restarted
            .control(7 * S)
            .capacity_status(zero)
            .unwrap()
            .adjustment,
        Some(IndexAdjustmentPhase::Evicting)
    );
    let mut restarted_again = restarted.peer();
    restarted_again.rt.accounting = policy;
    restarted_again
        .control(8 * S)
        .apply_index_settings(settings)
        .unwrap();
    let lease = restarted_again.lease(&gui(), 8 * S);
    assert_eq!(restarted_again.drive(&lease, 9 * S), idle());
    assert_eq!(restarted_again.rt.counters.evictions, 1);
    assert_eq!(restarted_again.row("run-a").state, "evicted");
    assert_eq!(searchable_runs(&restarted_again, &runs), runs[1..]);
    assert_eq!(
        restarted_again
            .control(10 * S)
            .capacity_status(zero)
            .unwrap()
            .adjustment,
        None
    );
}

#[test]
fn obsolete_extractor_is_hidden_without_owner_during_adjustment_and_capacity_pause() {
    let mut fx = Fixture::new(512 * MIB);
    let runs = vec!["run-a".to_owned(), "run-b".to_owned()];
    for (n, run) in runs.iter().enumerate() {
        fx.save(&verified(
            run,
            "obsolete extractor text",
            (10 + n as i64) * S,
        ));
    }
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.conn()
        .execute_batch(
            "UPDATE thread_index_runs SET extractor_version = 0, indexed_extractor_version = 0;
         UPDATE thread_index_state SET extractor_version = 0;",
        )
        .unwrap();
    let mut restarted = fx.peer(); // settings acceptance, but no owner/step
    let check_hidden = |fx: &Fixture| {
        assert!(
            searchable_runs(fx, &runs).is_empty(),
            "old extractor must not return hits"
        );
        assert!(
            fx.db
                .thread_index_coverage(&runs)
                .unwrap()
                .iter()
                .all(|r| r.coverage == crate::thread_search::RunCoverage::Pending)
        );
    };
    check_hidden(&restarted);
    let lease = restarted.lease(&gui(), 3 * S);
    assert_eq!(
        restarted.control(4 * S).step(&lease, 4 * S).unwrap(),
        IndexStepResult::Progress
    );
    assert_eq!(
        restarted.row("run-b").state,
        "indexed",
        "bounded adjustment leaves later rows untouched"
    );
    check_hidden(&restarted);
    let reader = Connection::open(&restarted.config.db_path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM conversation_blocks;")
        .unwrap();
    restarted.config.hard_limits.max_wal_bytes = restarted.sizes().wal + 1;
    waiting(restarted.drive(&lease, 5 * S));
    check_hidden(&restarted);
    reader.execute_batch("ROLLBACK").unwrap();
}

fn delegate_write(run_id: &str, leaf: &str, at: i64) -> SnapshotWrite {
    let mut write = verified(run_id, "unused", at);
    let messages = json!([{"role": "assistant", "content": [{
        "type": "tool_use", "id": "d1", "name": "delegate",
        "input": {"target": {"role": "explorer"}, "prompt": "PUBLICPROMPT", "plan_task_id": leaf},
    }]}]);
    write.record.messages_json = messages.to_string();
    write
}

fn call_texts(fx: &Fixture, runs: &[String]) -> Vec<String> {
    fx.db
        .conversation_scan_chunk(
            &crate::thread_search::ConversationScan {
                runs,
                kinds: &[IndexBlockKind::ToolUse],
                after: None,
            },
            crate::thread_search::ScanLimits {
                max_blocks: 100,
                max_bytes: usize::MAX,
            },
        )
        .unwrap()
        .blocks
        .into_iter()
        .map(|candidate| candidate.text)
        .collect()
}

#[test]
fn a_row_of_the_previous_extractor_holding_a_plan_leaf_is_hidden_until_it_is_extracted_again() {
    const LEAF: &str = "plan-link-leaf-id-77d1";
    let mut fx = Fixture::new(512 * MIB);
    let runs = vec!["run-a".to_owned()];
    fx.save(&delegate_write("run-a", LEAF, 10 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let fresh = call_texts(&fx, &runs);
    assert_eq!(fresh.len(), 1);
    assert!(
        fresh[0].contains("PUBLICPROMPT") && !fresh[0].contains(LEAF),
        "{fresh:?}"
    );

    // The state the previous extractor left: the leaf is in the indexed call.
    fx.conn()
        .execute_batch(&format!(
            "UPDATE conversation_blocks SET text = REPLACE(text, '\"prompt\"', '\"plan_task_id\":\"{LEAF}\",\"prompt\"');
             UPDATE thread_index_runs SET extractor_version = {old}, indexed_extractor_version = {old};
             UPDATE thread_index_state SET extractor_version = {old};",
            old = EXTRACTOR_VERSION - 1
        ))
        .unwrap();
    let mut restarted = fx.peer(); // settings accepted, no owner and no step yet
    let hidden = |fx: &Fixture| {
        assert!(
            call_texts(fx, &runs).is_empty(),
            "the old row must not contribute a hit"
        );
        assert!(
            fx.db
                .thread_index_coverage(&runs)
                .unwrap()
                .iter()
                .all(|r| r.coverage == crate::thread_search::RunCoverage::Pending)
        );
    };
    hidden(&restarted);
    let lease = restarted.lease(&gui(), 3 * S);
    assert_eq!(
        restarted.control(4 * S).step(&lease, 4 * S).unwrap(),
        IndexStepResult::Progress
    );
    // Stopped half-way, before the run is read again, it is hidden still.
    hidden(&restarted);
    assert_eq!(restarted.drive(&lease, 5 * S), idle());
    let again = call_texts(&restarted, &runs);
    assert_eq!(again.len(), 1);
    assert!(
        again[0].contains("PUBLICPROMPT") && !again[0].contains(LEAF),
        "{again:?}"
    );
    assert!(
        restarted
            .db
            .thread_index_coverage(&runs)
            .unwrap()
            .iter()
            .all(|r| r.coverage == crate::thread_search::RunCoverage::Indexed)
    );
}

#[test]
fn stale_unbounded_replacement_resumes_after_a_smaller_revision_without_settings_reload() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-old", &"o".repeat(4_000), 10 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.save(&verified("run-old", &"n".repeat(4_000), 20 * S));
    fx.rt.policy.step_max_text_bytes = 7_999;
    assert!(matches!(
        fx.drive(&lease, 3 * S),
        IndexStepResult::Paused(_)
    ));
    fx.save(&verified("run-old", "small updated source", 30 * S));
    fx.save(&verified("run-other", "another pending run", 40 * S));
    assert_eq!(
        fx.drive(&lease, 4 * S),
        idle(),
        "stale growth must be discarded without reload/restart"
    );
    assert_eq!(fx.row("run-old").state, "indexed");
    assert_eq!(fx.row("run-other").state, "indexed");
    assert!(fx.rt.ready.is_none());
    assert!(fx.rt.paused_growth.is_none());
}

#[test]
fn parked_background_owner_discards_a_stale_replacement_bound_on_the_next_source_command() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-old", &"o".repeat(4_000), 10 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.save(&verified("run-old", &"n".repeat(4_000), 20 * S));
    fx.rt.policy.step_max_text_bytes = 7_999;
    assert!(matches!(
        fx.drive(&lease, 3 * S),
        IndexStepResult::Paused(_)
    ));
    let mut job = super::IndexJob::inert();
    std::mem::swap(&mut job.rt, &mut fx.rt);
    // Deliberately no owner: run_due must discard an obsolete bound even
    // before its scheduling gate can authorize another step.
    super::run_due(&mut job, &fx.db.conn, &fx.config, false);
    assert!(job.rt.pause.is_some(), "unchanged bound must remain parked");
    fx.save(&verified("run-old", "now smaller", 30 * S));
    super::run_due(&mut job, &fx.db.conn, &fx.config, false);
    assert!(job.rt.pause.is_none());
    assert!(job.rt.paused_work.is_none());
    assert!(job.rt.ready.is_none());
    assert!(job.maybe_work);
}

#[test]
fn oversize_reasons_are_distinguished_in_runs_and_request_gaps() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified(
        "run-huge",
        &"h".repeat(MEASURED_POLICY.step_max_text_bytes as usize + 1),
        20 * S,
    ));
    fx.save(&verified("run-small", "small", 10 * S));
    let small = fx.charge("run-small");
    let lease = fx.lease(&gui(), S);
    let request = ReindexRequest {
        canonical_project: None,
        since_ns: None,
        include_evicted: false,
    };
    fx.control(S)
        .apply_index_settings(enabled(small - 1))
        .unwrap();
    let submitted = fx
        .control(S)
        .submit_request(&request, &gui(), S, HOUR)
        .unwrap();
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let huge = fx.row("run-huge");
    assert_eq!(huge.state, "evicted");
    assert_eq!(huge.evicted_reason.as_deref(), Some("oversized"));
    assert_eq!(huge.last_error_code.as_deref(), Some("oversized_step"));
    assert_eq!(huge.blocks, 0);
    let small_row = fx.row("run-small");
    assert_eq!(
        small_row.last_error_code.as_deref(),
        Some("oversized_budget")
    );
    let status = fx
        .control(3 * S)
        .request_status(&submitted.request_id, 3 * S)
        .unwrap();
    let RequestProgress::Terminal(ReindexResult::CompletedWithGaps { summary, .. }) =
        status.progress
    else {
        panic!("expected gaps: {status:?}");
    };
    let mut reasons: Vec<_> = summary
        .gaps
        .iter()
        .map(|gap| (gap.reason, gap.count))
        .collect();
    reasons.sort_by_key(|(reason, _)| format!("{reason:?}"));
    assert_eq!(
        reasons,
        vec![
            (RequestGapReason::OversizedBudget, 1),
            (RequestGapReason::OversizedStep, 1)
        ]
    );
}

fn ghost(fx: &Fixture, run_id: &str) {
    let mut index = SqliteThreadIndex::new(fx.conn());
    index
        .discover_source(&IndexSourceHeader {
            target: IndexTarget {
                run_id: run_id.into(),
                source_revision: 1,
                extractor_version: EXTRACTOR_VERSION,
                accounting_version: ACCOUNTING_VERSION,
            },
            snapshot_revision: 1,
            context_sha256: String::new(),
            note_seq: None,
            provenance_version: None,
            source_updated_at_ns: S,
            retention_at_ns: S,
            source_present: true,
        })
        .unwrap();
}

#[test]
fn transient_failures_back_off_and_idle_until_the_retry_time() {
    let mut fx = Fixture::new(512 * MIB);
    ghost(&fx, "run-ghost");
    let lease = fx.lease(&gui(), S);
    let mut now = 10 * S;
    let mut delays = Vec::new();
    for attempt in 1..=4 {
        let result = fx.drive(&lease, now);
        let ghost = fx.row("run-ghost");
        assert_eq!(
            (ghost.state.as_str(), ghost.attempts),
            ("retry_wait", attempt)
        );
        let due = ghost.next_attempt_at_ns.unwrap();
        assert_eq!(
            result,
            IndexStepResult::Idle {
                next_wake_at_ns: Some(due)
            }
        );
        delays.push((due - now) / S);
        // Just before the due time nothing is promoted.
        assert_eq!(
            fx.drive(&lease, due - 1),
            IndexStepResult::Idle {
                next_wake_at_ns: Some(due)
            }
        );
        now = due;
    }
    assert_eq!(delays, vec![1, 2, 4, 8]);
    assert_eq!(fx.drive(&lease, now), idle());
    let ghost = fx.row("run-ghost");
    assert_eq!((ghost.state.as_str(), ghost.attempts), ("blocked", 5));
}

#[test]
fn capacity_boundaries_stop_on_equality_and_resume_with_hysteresis() {
    let policy = MEASURED_POLICY;
    let reserve = policy.reserve_bytes();
    assert_eq!(reserve, 64 * MIB);
    let growth = PlannedGrowth::Bounded {
        db: 1_000,
        wal: 2_000,
        shm: 0,
    };
    let limits = |max_db_bytes, max_wal_bytes| HardLimits {
        max_db_bytes,
        max_wal_bytes,
        ..HardLimits::default()
    };
    let measured = |db, wal| Measurement {
        sizes: FileSizes { db, wal, shm: 0 },
    };
    let state = |limits: &HardLimits, measured, growth, paused| {
        capacity::evaluate(&policy, limits, true, measured, growth, paused).state
    };
    let h = 10 * reserve;
    let p = h - reserve - 3_000;
    let paused = CapacityState::IndexPaused(IndexPauseReason::ReserveInsufficient);
    let wide = limits(h, u64::MAX / 4);
    assert_eq!(
        state(&wide, measured(p - 1, 0), growth, false),
        CapacityState::Normal
    );
    assert_eq!(
        state(&wide, measured(p, 0), growth, false),
        paused,
        "P+G+R = H stops"
    );
    assert_eq!(state(&wide, measured(p + 1, 0), growth, false), paused);
    let j = policy.hysteresis_bytes;
    assert_eq!(
        state(&wide, measured(p - 1, 0), growth, true),
        paused,
        "resume needs +J"
    );
    assert_eq!(
        state(&wide, measured(p - j, 0), growth, true),
        paused,
        "+J equality stays"
    );
    assert_eq!(
        state(&wide, measured(p - j - 1, 0), growth, true),
        CapacityState::Normal
    );
    let wal = limits(h, 10_000);
    assert_eq!(
        state(&wal, measured(0, 7_999), growth, false),
        CapacityState::Normal
    );
    assert_eq!(
        state(&wal, measured(0, 8_000), growth, false),
        CapacityState::IndexPaused(IndexPauseReason::WalLimit)
    );
    assert_eq!(
        state(&wide, measured(0, 0), PlannedGrowth::Unbounded, false),
        CapacityState::IndexPaused(IndexPauseReason::GrowthUnbounded)
    );
    assert_eq!(
        state(
            &limits(reserve, u64::MAX / 4),
            measured(0, 0),
            growth,
            false
        ),
        paused,
        "H that cannot hold the reserve disables indexing"
    );
    assert_eq!(
        capacity::evaluate(&policy, &wide, false, measured(0, 0), growth, false).state,
        CapacityState::IndexPaused(IndexPauseReason::Disabled)
    );
    // The commit bound covers every measured commit (largest charged run).
    let PlannedGrowth::Bounded { db, wal, .. } = policy.planned_growth(3_812_201, 4096, 0, false)
    else {
        panic!("bounded");
    };
    assert!(wal >= 1_310 * 4_120 && db >= 4_161_536);
}

/// `H` such that `P + R + margin = H` at the current file sizes.
fn tight_limits(sizes: FileSizes, margin: u64) -> HardLimits {
    HardLimits {
        max_db_bytes: sizes.total() + MEASURED_POLICY.reserve_bytes() + margin,
        ..HardLimits::default()
    }
}

#[test]
fn logical_room_without_physical_reserve_pauses_without_attempts() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "fits the logical budget easily", 10 * S));
    let lease = fx.lease(&gui(), S);
    fx.config.hard_limits = tight_limits(fx.sizes(), 64 * 1024);
    let result = fx.drive(&lease, 2 * S);
    let IndexStepResult::Paused(status) = result else {
        panic!("expected a pause: {result:?}");
    };
    assert!(matches!(
        status.state,
        CapacityState::IndexPaused(
            IndexPauseReason::ReserveInsufficient | IndexPauseReason::ReclaimExhausted
        )
    ));
    let a = fx.row("run-a");
    assert_eq!((a.state.as_str(), a.attempts, a.blocks), ("pending", 0, 0));
    // The foreground keeps writing inside the reserve while the index pauses.
    fx.save(&verified(
        "run-b",
        "canonical write after the pause",
        20 * S,
    ));
    assert!(fx.sizes().total() < fx.config.hard_limits.max_db_bytes);
}

#[test]
fn reclaim_gives_up_after_two_cycles_without_full_vacuum_on_auto_vacuum_none() {
    let dir = TempDir::new().unwrap();
    {
        let conn = Connection::open(dir.path().join("index.db")).unwrap();
        conn.execute_batch("PRAGMA auto_vacuum = 0; CREATE TABLE keep_none(x);")
            .unwrap();
    }
    let mut fx = Fixture::at(dir, 512 * MIB);
    assert!(!capacity::incremental_vacuum_enabled(fx.conn()).unwrap());
    for index in 0..6 {
        fx.save(&verified(
            &format!("run-{index}"),
            &"z".repeat(20_000),
            (10 + index) * S,
        ));
    }
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.save(&verified("run-late", "one more run", 100 * S));
    let pages_before: i64 = fx
        .conn()
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    // `R < H < P + R`: no amount of index deletion can make room.
    let sizes = fx.sizes();
    fx.config.hard_limits = HardLimits {
        max_db_bytes: MEASURED_POLICY.reserve_bytes() + sizes.total() / 2,
        ..HardLimits::default()
    };
    let before = fx.rt.counters.reclaim_cycles;
    let IndexStepResult::Paused(status) = fx.drive(&lease, 3 * S) else {
        panic!("expected a pause");
    };
    assert_eq!(
        status.state,
        CapacityState::IndexPaused(IndexPauseReason::ReclaimExhausted)
    );
    assert_eq!(fx.rt.counters.reclaim_cycles - before, 2);
    let pages_after: i64 = fx
        .conn()
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    assert!(
        pages_after >= pages_before,
        "no full VACUUM shrinks the file"
    );
    // Sticky: re-judged only after a measured decrease or a settings change.
    let IndexStepResult::Paused(again) = fx.drive(&lease, 4 * S) else {
        panic!("still paused");
    };
    assert_eq!(again.state, status.state);
    fx.config.hard_limits = HardLimits::default();
    fx.control(5 * S)
        .apply_index_settings(enabled(512 * MIB))
        .unwrap();
    assert_eq!(fx.drive(&lease, 6 * S), idle());
    assert_eq!(fx.row("run-late").state, "indexed");
}

#[test]
fn a_reader_pinning_the_wal_stops_reclaim_and_stays_sticky() {
    let mut fx = Fixture::new(512 * MIB);
    for index in 0..4 {
        fx.save(&verified(
            &format!("run-{index}"),
            &"w".repeat(20_000),
            (10 + index) * S,
        ));
    }
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    let reader = Connection::open(&fx.config.db_path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM run_contexts", [], |row| row.get(0))
        .unwrap();
    fx.save(&verified(
        "run-late",
        "written after the reader began",
        100 * S,
    ));
    fx.config.hard_limits = tight_limits(fx.sizes(), 64 * 1024);
    let IndexStepResult::Paused(status) = fx.drive(&lease, 3 * S) else {
        panic!("expected a pause");
    };
    assert_eq!(
        status.state,
        CapacityState::IndexPaused(IndexPauseReason::WalReaderPinned)
    );
    let env = Env {
        conn: &fx.db.conn,
        db_path: &fx.config.db_path,
        limits: &fx.config.hard_limits,
    };
    assert!(
        !work::recheck_pause(env, &mut fx.rt).unwrap(),
        "no short-cycle retry"
    );
    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    fx.config.hard_limits = HardLimits::default();
    fx.control(4 * S)
        .apply_index_settings(enabled(512 * MIB))
        .unwrap();
    assert_eq!(fx.drive(&lease, 5 * S), idle());
    assert_eq!(fx.row("run-late").state, "indexed");
}

#[test]
fn an_owner_whose_lease_was_taken_cannot_commit_its_late_result() {
    let mut gui_fx = Fixture::new(512 * MIB);
    let mut cli_fx = gui_fx.peer();
    gui_fx.save(&verified("run-a", "shared work", 10 * S));
    let gui_lease = match gui_fx.control(S).acquire_lease(&gui(), S, 10 * S).unwrap() {
        LeaseResult::Acquired(lease) => lease,
        other => panic!("{other:?}"),
    };
    let held = cli_fx
        .control(2 * S)
        .acquire_lease(&cli(), 2 * S, 10 * S)
        .unwrap();
    assert!(matches!(held, LeaseResult::HeldByOther(ref lease) if lease.epoch == gui_lease.epoch));
    // The GUI extracts (result kept in memory), then stalls past its expiry.
    let mut extracted = false;
    for _ in 0..20 {
        gui_fx.control(3 * S).step(&gui_lease, 3 * S).unwrap();
        if gui_fx
            .rt
            .ready
            .as_ref()
            .is_some_and(|(_, result)| result.is_ok())
        {
            extracted = true;
            break;
        }
    }
    assert!(extracted);
    let LeaseResult::Acquired(cli_lease) = cli_fx
        .control(12 * S)
        .acquire_lease(&cli(), 12 * S, HOUR)
        .unwrap()
    else {
        panic!("expired lease is taken over");
    };
    assert_eq!(cli_lease.epoch, gui_lease.epoch + 1);
    assert_eq!(
        gui_fx.control(12 * S).step(&gui_lease, 12 * S).unwrap(),
        IndexStepResult::LeaseLost
    );
    assert_eq!(gui_fx.row("run-a").state, "pending");
    assert_eq!(gui_fx.row("run-a").blocks, 0);
    assert_eq!(
        gui_fx
            .control(13 * S)
            .heartbeat(&gui_lease, 13 * S, HOUR)
            .unwrap(),
        LeaseResult::Lost
    );
    // The stale owner's guard is rejected by the repository as well.
    let input = {
        let bundle = SqliteSnapshotStore::new(gui_fx.conn())
            .load_snapshot_bundle("run-a")
            .unwrap()
            .unwrap();
        extract_snapshot_bundle(&bundle, &gui_fx.redactor).unwrap()
    };
    let generation: u64 = gui_fx
        .conn()
        .query_row(
            "SELECT work_generation FROM thread_index_runs WHERE run_id = 'run-a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let guard = IndexCommitGuard {
        lease: gui_lease.clone(),
        target: IndexTarget {
            run_id: "run-a".into(),
            source_revision: input.source_revision,
            extractor_version: EXTRACTOR_VERSION,
            accounting_version: ACCOUNTING_VERSION,
        },
        work_generation: generation,
        expected_state: IndexState::Pending,
        source_present: true,
        request: None,
    };
    let accounting = account_index_input(&input, DEFAULT_ACCOUNTING_POLICY).unwrap();
    assert_eq!(
        SqliteThreadIndex::new(gui_fx.conn())
            .commit_index_input(&guard, &input, accounting, 14 * S)
            .unwrap(),
        IndexCommitResult::Discarded(CommitRejection::LeaseLost)
    );
    for _ in 0..100 {
        if cli_fx.control(15 * S).step(&cli_lease, 15 * S).unwrap() != IndexStepResult::Progress {
            break;
        }
    }
    assert_eq!(cli_fx.row("run-a").state, "indexed");
    cli_fx.control(16 * S).release_lease(&cli_lease).unwrap();
    assert!(super::lease::current(cli_fx.conn()).unwrap().is_none());
}

#[test]
fn concurrent_elections_have_exactly_one_winner() {
    let fx = Fixture::new(512 * MIB);
    let config = fx.config.clone();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = [gui(), cli()]
        .into_iter()
        .map(|owner| {
            let config = config.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let db = Database::open(&config).unwrap();
                barrier.wait();
                super::lease::acquire(&db.conn, &owner, S, HOUR).unwrap()
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    let winners = results
        .iter()
        .filter(|result| matches!(result, LeaseResult::Acquired(_)))
        .count();
    assert_eq!(winners, 1, "{results:?}");
    drop(fx);
}

fn all() -> ReindexRequest {
    ReindexRequest {
        canonical_project: None,
        since_ns: None,
        include_evicted: false,
    }
}

fn terminal(fx: &mut Fixture, request_id: &str, now: i64) -> ReindexResult {
    match fx
        .control(now)
        .request_status(request_id, now)
        .unwrap()
        .progress
    {
        RequestProgress::Terminal(result) => result,
        other => panic!("not terminal: {other:?}"),
    }
}

#[test]
fn accepted_request_survives_owner_crash_and_completes_after_takeover() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "alpha", 10 * S));
    fx.save(&verified("run-b", "beta", 20 * S));
    let gui_lease = fx.lease(&gui(), S);
    let submitted = fx
        .control(2 * S)
        .submit_request(&all(), &cli(), 2 * S, 10 * S)
        .unwrap();
    // A live GUI owner: the CLI's answer would be `accepted`.
    assert!(matches!(submitted.lease, LeaseResult::HeldByOther(ref lease) if *lease == gui_lease));
    assert!(
        matches!(submitted.progress, RequestProgress::Pending(ref summary) if summary.target_count == 2)
    );
    // The GUI dies without releasing; its lease expires at 1 h + 1 s.
    let status = fx
        .control(2 * S)
        .request_status(&submitted.request_id, HOUR + 2 * S)
        .unwrap();
    assert_eq!(status.owner, None, "owner absence is diagnosable");
    let LeaseResult::Acquired(cli_lease) = fx
        .control(HOUR + 2 * S)
        .acquire_lease(&cli(), HOUR + 2 * S, HOUR)
        .unwrap()
    else {
        panic!("takeover");
    };
    assert!(cli_lease.epoch > gui_lease.epoch);
    assert_eq!(fx.drive(&cli_lease, HOUR + 3 * S), idle());
    let ReindexResult::Completed { summary, .. } =
        terminal(&mut fx, &submitted.request_id, HOUR + 4 * S)
    else {
        panic!("completed");
    };
    assert_eq!((summary.target_count, summary.succeeded), (2, 2));
}

#[test]
fn request_results_cover_zero_targets_gaps_cancel_and_late_changes() {
    let mut fx = Fixture::new(512 * MIB);
    let lease = fx.lease(&cli(), S);
    let none = ReindexRequest {
        canonical_project: Some("/no/such/project".into()),
        ..all()
    };
    let empty = fx
        .control(S)
        .submit_request(&none, &cli(), S, HOUR)
        .unwrap();
    assert!(matches!(
        empty.progress,
        RequestProgress::Terminal(ReindexResult::Completed { ref summary, .. }) if summary.target_count == 0
    ));
    assert_eq!(
        fx.control(S).submit_request(
            &ReindexRequest {
                since_ns: Some(-1),
                ..all()
            },
            &cli(),
            S,
            HOUR
        ),
        Err(RequestFailure::InvalidArguments)
    );
    fx.save(&write(
        "run-unknown",
        "provenance unknown",
        10 * S,
        ProvenanceStatus::Unknown {
            reason: ProvenanceUnknownReason::LegacyUnproven,
        },
    ));
    let blocked = fx
        .control(2 * S)
        .submit_request(&all(), &cli(), 2 * S, HOUR)
        .unwrap();
    assert_eq!(fx.drive(&lease, 3 * S), idle());
    let ReindexResult::CompletedWithGaps { summary, .. } =
        terminal(&mut fx, &blocked.request_id, 3 * S)
    else {
        panic!("all-gap is completed_with_gaps, never failed");
    };
    assert_eq!(summary.succeeded, 0);
    assert!(matches!(
        summary.gaps[0].reason,
        RequestGapReason::Blocked(_)
    ));
    // Late source update and deletion after submission.
    fx.save(&verified("run-x", "x one", 20 * S));
    fx.save(&verified("run-y", "y one", 21 * S));
    fx.save(&verified("run-z", "z one", 22 * S));
    let late = fx
        .control(4 * S)
        .submit_request(&all(), &cli(), 4 * S, HOUR)
        .unwrap();
    let shared = fx
        .control(4 * S)
        .submit_request(&all(), &cli(), 4 * S, HOUR)
        .unwrap();
    fx.control(4 * S)
        .cancel_request(&shared.request_id)
        .unwrap();
    fx.save(&verified("run-x", "x two", 30 * S));
    SqliteThreadIndex::new(fx.conn())
        .delete_index_source("run-y")
        .unwrap();
    assert_eq!(fx.drive(&lease, 5 * S), idle());
    let ReindexResult::CompletedWithGaps { summary, .. } =
        terminal(&mut fx, &late.request_id, 5 * S)
    else {
        panic!("late changes are gaps");
    };
    let reasons: Vec<_> = summary.gaps.iter().map(|gap| gap.reason).collect();
    assert!(
        reasons.contains(&RequestGapReason::Superseded),
        "{reasons:?}"
    );
    assert!(reasons.contains(&RequestGapReason::Deleted), "{reasons:?}");
    assert!(summary.succeeded >= 1);
    let cancelled = fx
        .control(6 * S)
        .request_status(&shared.request_id, 6 * S)
        .unwrap();
    assert_eq!(cancelled.progress, RequestProgress::Cancelled);
    assert_eq!(
        fx.row("run-z").state,
        "indexed",
        "a cancel does not cancel shared work"
    );
    // Disabled index: pending targets become index_disabled gaps.
    fx.save(&verified("run-w", "w", 40 * S));
    let disabled = fx
        .control(7 * S)
        .submit_request(&all(), &cli(), 7 * S, HOUR)
        .unwrap();
    fx.control(7 * S)
        .apply_index_settings(ThreadIndexSettings {
            enabled: false,
            max_bytes: 512 * MIB,
        })
        .unwrap();
    assert!(matches!(
        fx.drive(&lease, 8 * S),
        IndexStepResult::Paused(_)
    ));
    let ReindexResult::CompletedWithGaps { summary, .. } =
        terminal(&mut fx, &disabled.request_id, 8 * S)
    else {
        panic!("disabled gaps");
    };
    assert!(
        summary
            .gaps
            .iter()
            .any(|gap| gap.reason == RequestGapReason::IndexDisabled)
    );
}

fn storage(dir: &TempDir, limits: HardLimits) -> Storage {
    Storage::open(StorageConfig {
        db_path: dir.path().join("writer.db"),
        hard_limits: limits,
        ..StorageConfig::default()
    })
    .unwrap()
}

fn wait_for(
    observer: &mpsc::Receiver<ThreadIndexCounters>,
    done: impl Fn(&ThreadIndexCounters) -> bool,
) -> ThreadIndexCounters {
    loop {
        let counters = observer
            .recv_timeout(Duration::from_secs(30))
            .expect("background index step");
        if done(&counters) {
            return counters;
        }
    }
}

#[test]
fn background_job_steps_while_commands_keep_arriving_and_then_sleeps() {
    let dir = TempDir::new().unwrap();
    let storage = storage(&dir, HardLimits::default());
    let handle = storage.handle();
    for (run, at) in [("run-a", 10), ("run-b", 20), ("run-c", 30)] {
        handle
            .save_snapshot_bundle(&verified(run, &format!("{run} text"), at * S))
            .unwrap();
    }
    let (observe, observer) = mpsc::channel();
    handle
        .0
        .send(Command::Index(super::IndexCommand::Observe(observe)))
        .unwrap();
    let (release, blocked) = mpsc::channel();
    handle.block_writer(blocked).unwrap();
    // While the writer is blocked, queue the owner start and then more than 32
    // ordinary commands: they run back to back, so the step taken among them
    // is a forced (non-idle) one.
    let (reply, started) = mpsc::channel();
    handle
        .0
        .send(Command::Index(super::IndexCommand::StartOwner(
            gui(),
            handle.0.clone(),
            reply,
        )))
        .unwrap();
    for _ in 0..40 {
        handle.0.try_send(Command::Usage(Vec::new())).unwrap();
    }
    release.send(()).unwrap();
    assert!(matches!(
        started.recv().unwrap(),
        Ok(LeaseResult::Acquired(_))
    ));
    wait_for(&observer, |counters| counters.commits >= 3);
    let status = handle.thread_index_job_status().unwrap();
    assert!(status.forced_steps >= 1, "{status:?}");
    assert!(status.owner_lease.is_some());
    // Drained: nothing schedules a wake-up until a new command arrives.
    let mut status = handle.thread_index_job_status().unwrap();
    for _ in 0..100_000 {
        if !status.wake_scheduled {
            break;
        }
        status = handle.thread_index_job_status().unwrap();
    }
    assert!(!status.wake_scheduled, "{status:?}");
    assert_eq!(status.retry_wake_in, None);
    assert_eq!(status.paused, None);
    handle.stop_thread_index_owner().unwrap();
}

#[test]
fn paused_and_disabled_jobs_do_not_wake_and_canonical_writes_continue() {
    let dir = TempDir::new().unwrap();
    {
        drop(storage(&dir, HardLimits::default()));
    }
    let sizes = file_sizes(&dir.path().join("writer.db")).unwrap();
    let storage = storage(&dir, tight_limits(sizes, MIB));
    let handle = storage.handle();
    let (observe, observer) = mpsc::channel();
    handle
        .0
        .send(Command::Index(super::IndexCommand::Observe(observe)))
        .unwrap();
    handle
        .save_snapshot_bundle(&verified("run-a", &"p".repeat(4_000), 10 * S))
        .unwrap();
    assert!(matches!(
        handle.start_thread_index_owner(gui()),
        Ok(LeaseResult::Acquired(_))
    ));
    wait_for(&observer, |counters| counters.pauses >= 1);
    let status = handle.thread_index_job_status().unwrap();
    assert!(status.paused.is_some());
    assert!(
        !status.wake_scheduled,
        "a paused index never wakes the writer"
    );
    // Canonical snapshots and notes still fit inside the reserve.
    handle
        .save_snapshot_bundle(&verified("run-b", "after pause", 20 * S))
        .unwrap();
    handle
        .append_indexed_note("run-b", "note after pause")
        .unwrap();
    let capacity = handle.thread_index_capacity().unwrap();
    assert!(matches!(capacity.state, CapacityState::IndexPaused(_)));
    handle
        .apply_thread_index_settings(ThreadIndexSettings {
            enabled: false,
            max_bytes: 512 * MIB,
        })
        .unwrap();
    let status = handle.thread_index_job_status().unwrap();
    assert!(
        !status.wake_scheduled,
        "a disabled index never wakes the writer"
    );
}

#[test]
fn legacy_proof_supersedes_a_frozen_request_and_a_new_request_completes() {
    let mut fx = Fixture::new(512 * MIB);
    let mut legacy = crate::repo::run_messages::fixtures::record("legacy");
    legacy.config_json = "{\"thread_id\":\"legacy\",\"parent_run_id\":null,\"continuity\":{\"inherited_note\":null,\"sources\":[]}}".into();
    legacy.messages_json =
        "[{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"legacy native\"}]}]".into();
    crate::repo::run_messages::fixtures::insert(fx.conn(), &legacy, 0);
    fx.conn().execute("INSERT INTO threads(thread_id,root_run_id,created_at_ns,updated_at_ns,source) VALUES('legacy','legacy',1,1,'runtime')",[]).unwrap();
    fx.conn()
        .execute(
            "INSERT INTO thread_runs VALUES('legacy','legacy','legacy',0)",
            [],
        )
        .unwrap();
    let first = fx
        .control(S)
        .submit_request(&all(), &cli(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = first.lease else {
        panic!("owner")
    };
    let IndexStepResult::Idle { .. } = fx.drive(&lease, S) else {
        panic!("drained")
    };
    let ReindexResult::CompletedWithGaps { summary, .. } = terminal(&mut fx, &first.request_id, S)
    else {
        panic!("frozen target must not be rebound")
    };
    assert_eq!(
        summary.gaps,
        vec![RequestGapCount {
            reason: RequestGapReason::Superseded,
            count: 1
        }]
    );
    let second = fx
        .control(2 * S)
        .submit_request(&all(), &cli(), 2 * S, HOUR)
        .unwrap();
    fx.drive(&lease, 2 * S);
    assert!(
        matches!(terminal(&mut fx,&second.request_id,2*S), ReindexResult::Completed { summary, .. } if summary.succeeded == 1)
    );
    assert!(matches!(
        terminal(&mut fx, &first.request_id, 2 * S),
        ReindexResult::CompletedWithGaps { .. }
    ));
}

#[test]
fn disabled_submission_finishes_even_when_another_owner_is_parked() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "disabled source", 1));
    fx.lease(&gui(), S);
    fx.control(S)
        .apply_index_settings(ThreadIndexSettings {
            enabled: false,
            max_bytes: 512 * MIB,
        })
        .unwrap();
    let submitted = fx
        .control(S)
        .submit_request(&all(), &cli(), S, HOUR)
        .unwrap();
    assert!(matches!(submitted.lease, LeaseResult::HeldByOther(_)));
    assert!(
        matches!(submitted.progress, RequestProgress::Terminal(ReindexResult::CompletedWithGaps { summary, .. })
        if summary.gaps == vec![RequestGapCount { reason:RequestGapReason::IndexDisabled,count:1 }])
    );
}

#[test]
fn capacity_paused_submission_finishes_without_waiting_for_the_owner() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "reserve unavailable", 1));
    fx.lease(&gui(), S);
    fx.config.hard_limits.max_db_bytes = MEASURED_POLICY.reserve_bytes();
    let submitted = fx
        .control(S)
        .submit_request(&all(), &cli(), S, HOUR)
        .unwrap();
    assert!(matches!(submitted.progress,
        RequestProgress::Terminal(ReindexResult::CompletedWithGaps { summary, .. })
        if summary.gaps == vec![RequestGapCount { reason:RequestGapReason::CapacityPaused,count:1 }]));
}

#[test]
fn only_the_live_epoch_can_persist_control_failures() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "control failure", 1));
    let submitted = fx.control(S).submit_request(&all(), &gui(), S, S).unwrap();
    let LeaseResult::Acquired(old) = submitted.lease else {
        panic!("owner")
    };
    let new = fx.lease(&cli(), 3 * S);
    super::requests::fail_pending(fx.conn(), &old, 3 * S).unwrap();
    assert!(matches!(
        fx.control(3 * S)
            .request_status(&submitted.request_id, 3 * S)
            .unwrap()
            .progress,
        RequestProgress::Pending(_)
    ));
    super::requests::fail_pending(fx.conn(), &new, 3 * S).unwrap();
    assert!(matches!(
        terminal(&mut fx, &submitted.request_id, 3 * S),
        ReindexResult::Failed {
            reason: RequestFailure::UnrecoverableControlFailure,
            ..
        }
    ));
}

#[test]
fn a_new_epoch_in_the_same_process_discards_the_previous_extraction() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "old epoch", 1));
    let LeaseResult::Acquired(old) = fx.control(S).acquire_lease(&gui(), S, S).unwrap() else {
        panic!("owner")
    };
    for _ in 0..10 {
        fx.control(S).step(&old, S).unwrap();
        if fx.rt.ready.is_some() {
            break;
        }
    }
    assert!(fx.rt.ready.is_some());
    let new = fx.lease(&gui(), 3 * S);
    assert!(new.epoch > old.epoch);
    fx.control(3 * S).step(&new, 3 * S).unwrap();
    assert_eq!(fx.row("run-a").state, "pending");
    assert_eq!(fx.row("run-a").blocks, 0);
    assert_eq!(fx.rt.counters.discarded, 1);
    fx.drive(&new, 3 * S);
    assert_eq!(fx.row("run-a").state, "indexed");
}

#[test]
fn a_changed_target_cannot_evict_older_indexes_before_its_commit_is_rejected() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("old", &"o".repeat(4096), 1));
    let lease = fx.lease(&gui(), S);
    fx.drive(&lease, S);
    fx.rt.settings.max_bytes = fx.charge("old") + 10;
    fx.save(&verified("new", &"n".repeat(4096), 2));
    for _ in 0..10 {
        fx.control(S).step(&lease, S).unwrap();
        if fx.rt.ready.is_some() {
            break;
        }
    }
    assert!(fx.rt.ready.is_some());
    let evictions = fx.rt.counters.evictions;
    fx.save(&verified("new", "replacement", 3));
    fx.control(S).step(&lease, S).unwrap();
    assert_eq!(fx.row("old").state, "indexed");
    assert_eq!(fx.rt.counters.evictions, evictions);
    assert_eq!(fx.rt.counters.discarded, 1);
}

#[test]
fn public_cli_steps_use_one_extractor_without_starting_a_gui_owner() {
    let dir = TempDir::new().unwrap();
    let storage = storage(&dir, HardLimits::default());
    let handle = storage.handle();
    handle
        .save_snapshot_bundle(&verified("run-a", "foreground outside writer", 1))
        .unwrap();
    let (sender, receiver) = mpsc::channel();
    handle
        .0
        .send(Command::Index(super::IndexCommand::Observe(sender)))
        .unwrap();
    let submitted = handle
        .submit_thread_index_request(&all(), &cli(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("owner")
    };
    handle.step_thread_index(&lease, S).unwrap();
    handle.step_thread_index(&lease, S).unwrap();
    receiver.recv_timeout(Duration::from_secs(30)).unwrap();
    // The extractor notification is a barrier; no real-clock sleep advances it.
    assert!(
        handle
            .thread_index_job_status()
            .unwrap()
            .owner_lease
            .is_none()
    );
    handle
        .append_indexed_note("other", "canonical writer remains available")
        .unwrap();
    for _ in 0..1_000 {
        let step = handle.step_thread_index(&lease, S).unwrap();
        if matches!(
            handle
                .thread_index_request_status(&submitted.request_id, S)
                .unwrap()
                .progress,
            RequestProgress::Terminal(ReindexResult::Completed { .. })
        ) {
            return;
        }
        if matches!(step, IndexStepResult::Idle { .. }) {
            // The extraction is on its worker: wait for its step to be reported
            // instead of spinning against it.
            receiver.recv_timeout(Duration::from_secs(30)).unwrap();
        }
    }
    panic!("request did not finish");
}

#[test]
fn stopping_an_owner_never_joins_a_worker_blocked_on_a_full_writer_queue() {
    let (sender, receiver) = mpsc::sync_channel(1);
    sender.send(Command::Usage(Vec::new())).unwrap();
    let (ready, started) = mpsc::channel();
    let (closed, finished) = mpsc::channel();
    let (jobs, _work) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        ready.send(()).unwrap();
        assert!(sender.send(Command::Usage(Vec::new())).is_err());
        closed.send(()).unwrap();
    });
    started.recv().unwrap();
    let conn = Connection::open_in_memory().unwrap();
    let mut job = super::IndexJob::inert();
    job.extractor = Some(super::Extractor {
        jobs,
        handle: worker,
    });
    job.in_flight = true;
    super::stop_owner(&mut job, &conn).unwrap();
    assert!(
        job.in_flight,
        "restart must retain the single outstanding worker"
    );
    drop(receiver);
    super::join_extractor(&mut job);
    finished.try_recv().unwrap();
}

// Keep a real WAL high-water, not a mocked file size. Autocheckpoint must not
// hide the distinction between checkpointable high-water and a pinned reader.
fn wal_high_water(fx: &Fixture) {
    fx.conn()
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    fx.conn().execute_batch("CREATE TABLE wal_pressure(payload BLOB); INSERT INTO wal_pressure VALUES(zeroblob(1048576));").unwrap();
}

fn waiting(result: IndexStepResult) -> i64 {
    match result {
        IndexStepResult::Idle {
            next_wake_at_ns: Some(at),
        } => at,
        other => panic!("expected bounded WAL wait, got {other:?}"),
    }
}

/// Holds a snapshot in a single statement, without an explicit read transaction.
/// The barriers synchronize with the first UDF call, after SQLite has read the
/// first row and acquired its snapshot, and with statement completion.
struct StatementPin {
    release: std::sync::Arc<std::sync::Barrier>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StatementPin {
    fn new(path: &std::path::Path) -> Self {
        use std::sync::{Arc, Barrier};
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_reader = entered.clone();
        let release_reader = release.clone();
        let path = path.to_owned();
        let handle = std::thread::spawn(move || {
            let conn = Connection::open(path).unwrap();
            let first = std::sync::atomic::AtomicBool::new(true);
            conn.create_scalar_function(
                "pin_snapshot",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |ctx| {
                    if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        entered_reader.wait();
                        release_reader.wait();
                    }
                    ctx.get::<i64>(0)
                },
            )
            .unwrap();
            let mut statement = conn
                .prepare("SELECT pin_snapshot(rowid) FROM run_contexts")
                .unwrap();
            let rows = statement
                .query_map([], |row| row.get::<_, i64>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(!rows.is_empty());
            assert!(conn.is_autocommit());
        });
        entered.wait();
        Self {
            release,
            handle: Some(handle),
        }
    }
}

impl Drop for StatementPin {
    fn drop(&mut self) {
        self.release.wait();
        self.handle.take().unwrap().join().unwrap();
    }
}

fn select_ready(fx: &mut Fixture, lease: &IndexLease) {
    for _ in 0..100 {
        if fx.rt.ready.is_some() {
            return;
        }
        assert_eq!(
            fx.control(2 * S).step(lease, 2 * S).unwrap(),
            IndexStepResult::Progress
        );
    }
    panic!("no extraction selected");
}

/// The WAL growth one extraction commit of `run-a` is admitted against.
fn commit_wal_growth(fx: &Fixture) -> u64 {
    let page_size = capacity::page_size(fx.conn()).unwrap();
    let PlannedGrowth::Bounded { wal, .. } = fx.rt.policy.planned_growth(
        fx.charge("run-a"),
        page_size,
        capacity::freelist_bytes(fx.conn(), page_size).unwrap(),
        false,
    ) else {
        panic!("bounded commit");
    };
    wal
}

/// Puts the WAL under pressure that only a truncating checkpoint relieves, with the
/// extraction commit of `run-a` selected as the operation to be refused.
fn pressure_for_wait(fx: &mut Fixture, lease: &IndexLease) {
    select_ready(fx, lease);
    wal_high_water(fx);
    // High-water that the commit fits only after truncation, without settings.
    fx.conn()
        .execute_batch("INSERT INTO wal_pressure VALUES(zeroblob(8388608))")
        .unwrap();
    fx.config.hard_limits.max_wal_bytes = commit_wal_growth(fx) + fx.sizes().wal;
}

#[test]
fn wal_statement_snapshot_wait_recovers_without_gaps_and_clears_since_in_admission() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "statement snapshot searchable", 1));
    let submitted = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("lease");
    };
    select_ready(&mut fx, &lease);
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    let next = waiting(fx.drive(&lease, 3 * S));
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(3 * S));
    assert_eq!(fx.rt.counters.pauses, 0);
    assert_eq!(fx.rt.counters.wal_waits, 1);
    assert!(matches!(
        fx.control(3 * S)
            .request_status(&submitted.request_id, 3 * S)
            .unwrap()
            .progress,
        RequestProgress::Pending(_)
    ));
    drop(pin);
    let checkpoints = Arc::new(AtomicUsize::new(0));
    let observed = checkpoints.clone();
    fx.conn()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Pragma {
                    pragma_name: "wal_checkpoint",
                    ..
                }
            ) {
                observed.fetch_add(1, Ordering::SeqCst);
            }
            Authorization::Allow
        }))
        .unwrap();
    assert_eq!(
        fx.control(next).step(&lease, next).unwrap(),
        IndexStepResult::Progress
    );
    assert_eq!(checkpoints.load(Ordering::SeqCst), 1);
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), None);
    assert!(fx.rt.wal_wait.is_none());
    assert_eq!(fx.rt.counters.commits, 1);
    assert_eq!(fx.drive(&lease, next), idle());
    assert!(matches!(
        terminal(&mut fx, &submitted.request_id, next),
        ReindexResult::Completed { summary, .. } if summary.succeeded == 1
    ));
    assert_eq!(fx.rt.counters.pauses, 0);
    assert_eq!(fx.rt.counters.wal_waits, 1);
}

#[test]
fn wal_wait_backoff_is_due_inclusive_capped_and_never_past_the_job_deadline() {
    use super::wait::{BACKOFF_MAX_NS, BACKOFF_MIN_NS, WAL_WAIT_LIMIT_NS};
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "backoff source", 1));
    let lease = fx.lease(&gui(), S);
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    let since = 2 * S;
    let mut next = waiting(fx.drive(&lease, since));
    assert_eq!(next, since + BACKOFF_MIN_NS);
    let deadline = since + WAL_WAIT_LIMIT_NS;
    for delay in [
        200_000_000,
        400_000_000,
        800_000_000,
        BACKOFF_MAX_NS,
        BACKOFF_MAX_NS,
    ] {
        let counters = fx.rt.counters;
        assert_eq!(waiting(fx.drive(&lease, next - 1)), next);
        assert_eq!(fx.rt.counters.wal_wait_probes, counters.wal_wait_probes);
        let now = next;
        next = waiting(fx.drive(&lease, now));
        assert_eq!(next - now, delay);
        assert!(next <= deadline);
        assert_eq!(fx.rt.counters.wal_wait_probes, counters.wal_wait_probes + 1);
    }
    assert_eq!(waiting(fx.drive(&lease, deadline - 1)), deadline);
    assert!(matches!(
        fx.drive(&lease, deadline),
        IndexStepResult::Paused(_)
    ));
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), None);
    drop(pin);
}

#[test]
fn wal_wait_owner_handoff_inherits_since_without_extending_the_deadline() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "handoff source", 1));
    let submitted = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("lease")
    };
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    waiting(fx.drive(&lease, 2 * S));
    fx.control(3 * S).release_lease(&lease).unwrap();
    let mut peer = fx.peer();
    let successor = peer.lease(&cli(), 3 * S);
    assert!(successor.epoch > lease.epoch);
    assert_eq!(fx.drive(&lease, 3 * S), IndexStepResult::LeaseLost);
    waiting(peer.drive(&successor, 3 * S));
    assert_eq!(
        peer.rt.counters.wal_wait_probes, 1,
        "inherited probe is immediately due"
    );
    assert_eq!(peer.rt.wal_wait.unwrap().since_ns, 2 * S);
    let deadline = 2 * S + WAL_WAIT_LIMIT_NS;
    assert_eq!(waiting(peer.drive(&successor, deadline - 1)), deadline);
    assert!(matches!(
        peer.drive(&successor, deadline),
        IndexStepResult::Paused(_)
    ));
    let before = terminal(&mut peer, &submitted.request_id, deadline);
    assert!(
        matches!(&before, ReindexResult::CompletedWithGaps { summary, .. }
        if summary.gaps.len() == 1
            && summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired)
    );
    assert_eq!(super::wait::get_since(peer.conn()).unwrap(), None);
    assert_eq!(peer.rt.counters.wal_wait_expiries, 1);
    assert_eq!(fx.drive(&lease, deadline), IndexStepResult::LeaseLost);
    assert_eq!(terminal(&mut peer, &submitted.request_id, deadline), before);
    drop(pin);
}

#[test]
fn background_owner_reloads_wal_wait_since_after_reacquiring_lease() {
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };
    use std::time::Instant;

    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "lease reacquire source", 1));
    let lease = fx.lease(&gui(), S);
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    let old_since = 2 * S;
    waiting(fx.drive(&lease, old_since));
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(old_since));

    let mut job = super::IndexJob::inert();
    std::mem::swap(&mut job.rt, &mut fx.rt);
    let (sender, _receiver) = mpsc::sync_channel(1);
    let clock = Arc::new(AtomicI64::new(4 * S));
    job.clock = Some(clock.clone());
    job.owner = Some(super::OwnerState {
        owner: gui(),
        lease: Some(lease.clone()),
        next_heartbeat: Instant::now(),
        next_heartbeat_ns: 0,
        sender,
    });

    fx.control(3 * S).release_lease(&lease).unwrap();
    let mut peer = fx.peer();
    let successor = peer.lease(&cli(), 3 * S);
    assert!(successor.epoch > lease.epoch);
    super::wait::clear_since(peer.conn()).unwrap();
    let new_since = 6 * S;
    assert_eq!(
        super::wait::set_since(peer.conn(), new_since).unwrap(),
        new_since
    );

    super::run_due(&mut job, fx.conn(), &fx.config, true);
    assert!(job.owner.as_ref().unwrap().lease.is_none());
    assert!(job.rt.wal_wait.is_none());
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(new_since));

    peer.control(7 * S).release_lease(&successor).unwrap();
    clock.store(8 * S, Ordering::SeqCst);
    let owner = job.owner.as_mut().unwrap();
    owner.next_heartbeat = Instant::now();
    owner.next_heartbeat_ns = 0;
    super::run_due(&mut job, fx.conn(), &fx.config, true);

    let reacquired = job.owner.as_ref().unwrap().lease.as_ref().unwrap();
    assert!(reacquired.epoch > successor.epoch);
    assert_eq!(job.rt.wal_wait.unwrap().since_ns, new_since);
    drop(pin);
}

#[test]
fn a_stale_owner_cannot_clear_the_wal_wait_a_successor_recorded() {
    let mut fx = Fixture::new(512 * MIB);
    let lease = fx.lease(&gui(), S);
    assert_eq!(super::wait::set_since(fx.conn(), 2 * S).unwrap(), 2 * S);
    fx.control(3 * S).release_lease(&lease).unwrap();
    let mut peer = fx.peer();
    let successor = peer.lease(&cli(), 3 * S);
    assert!(successor.epoch > lease.epoch);
    // The successor ends the inherited wait and records a new one.
    assert!(work::clear_wait_if_owner(peer.conn(), &peer.rt, &successor, 4 * S).unwrap());
    assert_eq!(super::wait::set_since(peer.conn(), 5 * S).unwrap(), 5 * S);
    // The previous owner's late clear, whose lease check passed earlier, must
    // neither report success nor touch the new start.
    assert!(!work::clear_wait_if_owner(fx.conn(), &fx.rt, &lease, 6 * S).unwrap());
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(5 * S));
    assert!(work::clear_wait_if_owner(peer.conn(), &peer.rt, &successor, 6 * S).unwrap());
    assert_eq!(super::wait::get_since(peer.conn()).unwrap(), None);
}

#[test]
fn wal_wait_clear_checks_lease_expiry_after_begin() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };

    let mut fx = Fixture::new(512 * MIB);
    let lease = fx.lease(&gui(), S);
    let since = 2 * S;
    super::wait::set_since(fx.conn(), since).unwrap();
    let now = 3 * S;
    let clock = Arc::new(AtomicI64::new(now));
    fx.rt.admission_clock = Some(clock.clone());
    let expires_at_ns = lease.expires_at_ns;
    fx.conn()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Transaction {
                    operation: TransactionOperation::Begin
                }
            ) {
                // BEGIN has not acquired the lock yet. Only time changes;
                // the same owner and epoch must be refused at exact expiry.
                clock.store(expires_at_ns, Ordering::SeqCst);
            }
            Authorization::Allow
        }))
        .unwrap();

    assert_eq!(
        fx.control(now).step(&lease, now).unwrap(),
        IndexStepResult::LeaseLost
    );
    assert!(fx.rt.last_checkpoint.unwrap().complete());
    assert_eq!(super::lease::current(fx.conn()).unwrap(), Some(lease));
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(since));
}

#[test]
fn wal_wait_expiry_cannot_settle_requests_or_clear_the_successors_wait() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};

    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "wait expiry handoff", 1));
    let lease = fx.lease(&gui(), S);
    let mut peer = fx.peer();
    let submitted = peer
        .control(S)
        .submit_request(&all(), &cli(), S, HOUR)
        .unwrap();
    assert_eq!(submitted.lease, LeaseResult::HeldByOther(lease.clone()));
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    let since = 2 * S;
    waiting(fx.drive(&lease, since));
    let deadline = since + WAL_WAIT_LIMIT_NS;
    let before = fx
        .control(deadline)
        .request_status(&submitted.request_id, deadline)
        .unwrap();
    assert!(matches!(before.progress, RequestProgress::Pending(_)));

    let peer = peer.db.conn;
    let old_lease = lease.clone();
    fx.conn()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Transaction {
                    operation: TransactionOperation::Begin
                }
            ) {
                // The failed probe and its outer lease check are already
                // done, but the expiry transaction does not hold IMMEDIATE.
                super::lease::release(&peer, &old_lease).unwrap();
                super::lease::acquire(&peer, &cli(), deadline, HOUR).unwrap();
                super::wait::clear_since(&peer).unwrap();
                super::wait::set_since(&peer, deadline).unwrap();
            }
            Authorization::Allow
        }))
        .unwrap();

    assert_eq!(
        fx.control(deadline).step(&lease, deadline).unwrap(),
        IndexStepResult::LeaseLost
    );
    assert!(!fx.rt.last_checkpoint.unwrap().complete());
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(deadline));
    let after = fx
        .control(deadline)
        .request_status(&submitted.request_id, deadline)
        .unwrap();
    assert_eq!(after.progress, before.progress);
    assert!(
        matches!(after.owner, Some(successor) if successor.owner == cli() && successor.epoch > lease.epoch)
    );
    drop(pin);
}

#[test]
fn wal_wait_cancellation_does_not_cancel_shared_work_or_expire_cancelled_targets() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "cancel source", 1));
    let submitted = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("lease")
    };
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    waiting(fx.drive(&lease, 2 * S));
    assert_eq!(
        fx.control(3 * S)
            .cancel_request(&submitted.request_id)
            .unwrap()
            .progress,
        RequestProgress::Cancelled
    );
    waiting(fx.drive(&lease, 3 * S));
    assert!(fx.rt.wal_wait.is_some());
    let deadline = 2 * S + WAL_WAIT_LIMIT_NS;
    assert!(matches!(
        fx.drive(&lease, deadline),
        IndexStepResult::Paused(_)
    ));
    assert_eq!(fx.rt.counters.wal_wait_expiries, 0);
    let gap_count: u64 = fx
        .conn()
        .query_row(
            "SELECT count(*) FROM thread_index_request_targets WHERE state = 'gap'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(gap_count, 0);
    assert_eq!(
        fx.control(deadline)
            .request_status(&submitted.request_id, deadline)
            .unwrap()
            .progress,
        RequestProgress::Cancelled
    );
    drop(pin);
    fx.config.hard_limits = HardLimits::default();
    assert_eq!(fx.drive(&lease, deadline + S), idle());
    assert_eq!(fx.row("run-a").state, "indexed");
}

#[test]
fn wal_wait_source_update_discards_frozen_input_but_preserves_the_episode() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "obsoleteword", 1));
    let lease = fx.lease(&gui(), S);
    select_ready(&mut fx, &lease);
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    waiting(fx.drive(&lease, 3 * S));
    assert!(fx.rt.ready.is_some());
    fx.save(&verified("run-a", "replacementword", 4 * S));
    let env = Env {
        conn: &fx.db.conn,
        db_path: &fx.config.db_path,
        limits: &fx.config.hard_limits,
    };
    assert!(work::discard_stale_pause(env, &mut fx.rt).unwrap());
    assert!(fx.rt.ready.is_none());
    assert_eq!(fx.rt.wal_wait.unwrap().since_ns, 3 * S);
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(3 * S));
    drop(pin);
    assert_eq!(fx.drive(&lease, 5 * S), idle());
    assert_eq!(fx.row("run-a").state, "indexed");
    let matches = |word: &str| -> u64 {
        fx.conn()
            .query_row(
                "SELECT count(*) FROM conversation_blocks WHERE instr(text, ?1) > 0",
                [word],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(matches("obsoleteword"), 0);
    assert_eq!(matches("replacementword"), 1);
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), None);
    assert_eq!(fx.rt.counters.wal_waits, 1);
}

#[test]
fn non_pinned_wal_and_reserve_refusals_pause_immediately_without_a_wait() {
    for wal_limit in [false, true] {
        let mut fx = Fixture::new(512 * MIB);
        fx.save(&verified("run-a", "impossible envelope", 1));
        let submitted = fx
            .control(S)
            .submit_request(&all(), &gui(), S, HOUR)
            .unwrap();
        let LeaseResult::Acquired(lease) = submitted.lease else {
            panic!("lease")
        };
        if wal_limit {
            select_ready(&mut fx, &lease);
            fx.config.hard_limits.max_wal_bytes = commit_wal_growth(&fx);
        } else {
            fx.config.hard_limits.max_db_bytes = MEASURED_POLICY.reserve_bytes();
        }
        assert!(
            matches!(fx.drive(&lease, 2 * S), IndexStepResult::Paused(status)
            if status.state == CapacityState::IndexPaused(
                if wal_limit { IndexPauseReason::WalLimit } else { IndexPauseReason::ReserveInsufficient }
            ))
        );
        assert_eq!(fx.rt.counters.wal_waits, 0);
        assert_eq!(fx.rt.counters.pauses, 1);
        assert_eq!(super::wait::get_since(fx.conn()).unwrap(), None);
        assert!(fx.rt.wal_wait.is_none());
        if wal_limit {
            assert!(fx.rt.last_checkpoint.unwrap().complete());
        }
        assert!(matches!(
            terminal(&mut fx, &submitted.request_id, 2 * S),
            ReindexResult::CompletedWithGaps { summary, .. }
                if summary.gaps.len() == 1 && summary.gaps[0].reason == RequestGapReason::CapacityPaused
        ));
    }
}

#[test]
fn wal_wait_settings_probe_is_immediate_and_a_complete_probe_cannot_retry_checkpoint() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "settings source", 1));
    let lease = fx.lease(&gui(), S);
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    let next = waiting(fx.drive(&lease, 2 * S));
    let early = 2 * S + 1;
    fx.control(early)
        .apply_index_settings(enabled(512 * MIB))
        .unwrap();
    assert!(early < next);
    waiting(fx.drive(&lease, early));
    assert_eq!(fx.rt.counters.wal_wait_probes, 1);
    assert_eq!(fx.rt.wal_wait.unwrap().since_ns, 2 * S);
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(2 * S));
    drop(pin);
    // Even a complete checkpoint cannot admit G_wal >= max_wal. This ends
    // the episode with the normal capacity gap, rather than another wait.
    fx.config.hard_limits.max_wal_bytes = commit_wal_growth(&fx);
    let checkpoints = Arc::new(AtomicUsize::new(0));
    let observed = checkpoints.clone();
    let begins = Arc::new(AtomicUsize::new(0));
    let observed_begins = begins.clone();
    fx.conn()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Pragma {
                    pragma_name: "wal_checkpoint",
                    ..
                }
            ) {
                observed.fetch_add(1, Ordering::SeqCst);
            }
            if matches!(
                ctx.action,
                AuthAction::Transaction {
                    operation: rusqlite::hooks::TransactionOperation::Begin,
                }
            ) {
                observed_begins.fetch_add(1, Ordering::SeqCst);
            }
            Authorization::Allow
        }))
        .unwrap();
    let due = fx.rt.wal_wait.unwrap().next_retry_at_ns;
    assert!(
        matches!(fx.drive(&lease, due), IndexStepResult::Paused(status)
        if status.state == CapacityState::IndexPaused(IndexPauseReason::WalLimit))
    );
    assert_eq!(checkpoints.load(Ordering::SeqCst), 1);
    // Bookkeeping, admission attempt 0, and pause publication: no attempt 1.
    assert_eq!(begins.load(Ordering::SeqCst), 3);
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), None);
    assert!(fx.rt.wal_wait.is_none());
}

#[test]
fn wal_wait_expires_requests_individually_and_the_job_waits_for_the_last_deadline() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "independent request deadlines", 1));
    let early = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = early.lease else {
        panic!("lease")
    };
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    waiting(fx.drive(&lease, 2 * S));
    // Exercise the state machine with an already-accepted request. Admission
    // of new requests during a wait is wired separately in U3.
    let (late_id, _) = super::requests::submit_for_test(fx.conn(), &all(), 10 * S).unwrap();
    let early_deadline = 2 * S + WAL_WAIT_LIMIT_NS;
    let late_deadline = 10 * S + WAL_WAIT_LIMIT_NS;
    let next = waiting(fx.drive(&lease, early_deadline));
    assert!(next <= late_deadline);
    assert_eq!(fx.rt.counters.pauses, 0);
    let early_result = terminal(&mut fx, &early.request_id, early_deadline);
    assert!(
        matches!(&early_result, ReindexResult::CompletedWithGaps { summary, .. }
        if summary.gaps.len() == 1
            && summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired)
    );
    assert!(matches!(
        fx.control(early_deadline)
            .request_status(&late_id, early_deadline)
            .unwrap()
            .progress,
        RequestProgress::Pending(_)
    ));
    assert!(matches!(
        fx.drive(&lease, late_deadline),
        IndexStepResult::Paused(_)
    ));
    assert_eq!(fx.rt.counters.wal_wait_expiries, 2);
    assert_eq!(fx.rt.counters.pauses, 1);
    assert!(matches!(terminal(&mut fx, &late_id, late_deadline),
        ReindexResult::CompletedWithGaps { summary, .. }
            if summary.gaps.len() == 1
                && summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired));
    assert_eq!(
        terminal(&mut fx, &early.request_id, late_deadline),
        early_result
    );
    drop(pin);
}

#[test]
fn wal_admission_recovers_high_water_before_terminalizing_a_request() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "private body never diagnostic", 1));
    let submitted = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("lease")
    };
    select_ready(&mut fx, &lease);
    wal_high_water(&fx);
    // Enough for the commit bound only after truncation.
    fx.config.hard_limits.max_wal_bytes = commit_wal_growth(&fx) + fx.sizes().wal;
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    assert_eq!(fx.rt.counters.pauses, 0);
    assert!(matches!(terminal(&mut fx, &submitted.request_id, 2*S),
        ReindexResult::Completed { summary, .. } if summary.succeeded == 1));
}

#[test]
fn wal_admission_pinned_reader_pauses_without_index_writes_and_gap_stays_terminal() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "private body never diagnostic", 1));
    let submitted = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("lease")
    };
    let reader = Connection::open(&fx.config.db_path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM run_contexts;")
        .unwrap();
    select_ready(&mut fx, &lease);
    wal_high_water(&fx);
    let before = fx.sizes();
    fx.config.hard_limits.max_wal_bytes = commit_wal_growth(&fx) + before.wal;
    waiting(fx.drive(&lease, 2 * S));
    assert_eq!(fx.rt.counters.pauses, 0);
    assert!(matches!(
        fx.control(2 * S)
            .request_status(&submitted.request_id, 2 * S)
            .unwrap()
            .progress,
        RequestProgress::Pending(_)
    ));
    let expired_at = 2 * S + super::wait::WAL_WAIT_LIMIT_NS;
    let IndexStepResult::Paused(status) = fx.drive(&lease, expired_at) else {
        panic!("pause")
    };
    assert_eq!(
        status.state,
        CapacityState::IndexPaused(IndexPauseReason::WalLimit)
    );
    assert_eq!(fx.rt.counters.commits, 0);
    assert_eq!(fx.row("run-a").attempts, 0);
    assert_eq!(fx.rt.counters.wal_wait_expiries, 1);
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), None);
    let terminal_before = terminal(&mut fx, &submitted.request_id, expired_at);
    assert!(matches!(
        &terminal_before,
        ReindexResult::CompletedWithGaps { summary, .. }
            if summary.gaps.len() == 1
                && summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired
    ));
    let finished_at: i64 = fx
        .conn()
        .query_row(
            "SELECT finished_at_ns FROM thread_index_requests WHERE request_id = ?1",
            [&submitted.request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(finished_at, expired_at);
    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    // The expired request's frozen result is stale; judge the physical rule alone.
    fx.rt.paused_work = None;
    // At equality with +J even a truncated WAL must remain paused.
    let PlannedGrowth::Bounded {
        wal: paused_wal, ..
    } = fx.rt.paused_growth.unwrap()
    else {
        panic!("bounded")
    };
    fx.config.hard_limits.max_wal_bytes = paused_wal + MEASURED_POLICY.hysteresis_bytes;
    let env = Env {
        conn: &fx.db.conn,
        db_path: &fx.config.db_path,
        limits: &fx.config.hard_limits,
    };
    assert!(!work::recheck_pause(env, &mut fx.rt).unwrap());
    fx.config.hard_limits.max_wal_bytes += 1;
    // Total (+R+J) is independently required.
    let PlannedGrowth::Bounded { db, wal, shm } = fx.rt.paused_growth.unwrap() else {
        panic!("bounded")
    };
    fx.config.hard_limits.max_db_bytes = fx.sizes().total()
        + db
        + wal
        + shm
        + MEASURED_POLICY.reserve_bytes()
        + MEASURED_POLICY.hysteresis_bytes;
    let env = Env {
        conn: &fx.db.conn,
        db_path: &fx.config.db_path,
        limits: &fx.config.hard_limits,
    };
    assert!(!work::recheck_pause(env, &mut fx.rt).unwrap());
    fx.config.hard_limits.max_db_bytes += 1;
    let env = Env {
        conn: &fx.db.conn,
        db_path: &fx.config.db_path,
        limits: &fx.config.hard_limits,
    };
    assert!(work::recheck_pause(env, &mut fx.rt).unwrap());
    assert_eq!(fx.drive(&lease, expired_at + S), idle());
    assert_eq!(fx.row("run-a").state, "indexed");
    assert_eq!(
        terminal(&mut fx, &submitted.request_id, expired_at + S),
        terminal_before
    );
}

#[test]
fn wal_bounded_step_exact_stop_and_resume_boundaries() {
    let growth = PlannedGrowth::Bounded {
        db: 8_388_608,
        wal: 8_437_792,
        shm: 32_768,
    };
    let limits = HardLimits::default();
    assert_eq!(limits.max_wal_bytes, 64 * MIB);
    for (wal, paused, normal) in [
        (58_671_071, false, true),
        (58_671_072, false, false),
        (41_893_856, true, false),
        (41_893_855, true, true),
    ] {
        let status = capacity::evaluate(
            &MEASURED_POLICY,
            &limits,
            true,
            Measurement {
                sizes: FileSizes { db: 0, wal, shm: 0 },
            },
            growth,
            paused,
        );
        assert_eq!(
            status.state == CapacityState::Normal,
            normal,
            "wal={wal} paused={paused}"
        );
    }
}

#[test]
fn wal_checkpoint_attempt_is_single_and_outside_immediate_even_when_busy() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for pinned in [false, true] {
        let mut fx = Fixture::new(512 * MIB);
        fx.save(&verified("run-a", "private body", 1));
        let submitted = fx
            .control(S)
            .submit_request(&all(), &gui(), S, HOUR)
            .unwrap();
        let LeaseResult::Acquired(lease) = submitted.lease else {
            panic!("lease")
        };
        let reader = Connection::open(&fx.config.db_path).unwrap();
        if pinned {
            reader
                .execute_batch("BEGIN; SELECT count(*) FROM run_contexts;")
                .unwrap();
        }
        select_ready(&mut fx, &lease);
        wal_high_water(&fx);
        fx.config.hard_limits.max_wal_bytes = commit_wal_growth(&fx) + fx.sizes().wal;
        let checkpoints = Arc::new(AtomicUsize::new(0));
        let observed = checkpoints.clone();
        let transactions = Arc::new(AtomicUsize::new(0));
        let observed_transactions = transactions.clone();
        fx.conn()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Pragma {
                    pragma_name: "wal_checkpoint",
                    pragma_value,
                } = ctx.action
                {
                    assert_eq!(pragma_value, Some("TRUNCATE"));
                    observed.fetch_add(1, Ordering::SeqCst);
                    // checkpoint_truncate asserts is_autocommit immediately before
                    // this PRAGMA, so moving it into IMMEDIATE fails this test too.
                }
                if let AuthAction::Transaction { operation } = ctx.action
                    && operation == rusqlite::hooks::TransactionOperation::Begin
                {
                    observed_transactions.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();
        let outcome = fx.control(2 * S).step(&lease, 2 * S).unwrap();
        assert_eq!(checkpoints.load(Ordering::SeqCst), 1);
        if pinned {
            let mut next = waiting(outcome);
            assert_eq!(fx.rt.counters.pauses, 0);
            checkpoints.store(0, Ordering::SeqCst);
            transactions.store(0, Ordering::SeqCst);
            assert_eq!(
                waiting(fx.control(next - 1).step(&lease, next - 1).unwrap()),
                next
            );
            assert_eq!(checkpoints.load(Ordering::SeqCst), 0);
            assert_eq!(transactions.load(Ordering::SeqCst), 0);
            let blocker = Connection::open(&fx.config.db_path).unwrap();
            // Neither a pinned reader nor a concurrent writer makes a
            // pre-deadline probe eligible to acquire the writer lock.
            let mut probes = 0;
            for writer_holds_lock in [false, true] {
                if writer_holds_lock {
                    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
                }
                for _ in 0..6 {
                    assert!(next < 2 * S + super::wait::WAL_WAIT_LIMIT_NS);
                    next = waiting(fx.control(next).step(&lease, next).unwrap());
                    probes += 1;
                    assert_eq!(checkpoints.load(Ordering::SeqCst), probes);
                    assert_eq!(transactions.load(Ordering::SeqCst), 0);
                }
                if writer_holds_lock {
                    blocker.execute_batch("COMMIT").unwrap();
                }
            }
            assert!(matches!(
                fx.control(next)
                    .request_status(&submitted.request_id, next)
                    .unwrap()
                    .progress,
                RequestProgress::Pending(_)
            ));
            reader.execute_batch("COMMIT").unwrap();
        } else {
            assert_eq!(outcome, IndexStepResult::Progress);
        }
    }
}

#[test]
fn pending_request_detection_does_not_scan_terminal_history() {
    fn measured(conn: &Connection) -> (bool, i32) {
        let mut statement = conn
            .prepare(super::requests::HAS_PENDING_TARGETS_SQL)
            .unwrap();
        let pending = statement
            .query_row([], |row| row.get::<_, bool>(0))
            .unwrap();
        assert_eq!(pending, super::requests::has_pending_targets(conn).unwrap());
        assert_eq!(
            statement.get_status(rusqlite::StatementStatus::FullscanStep),
            0
        );
        (
            pending,
            statement.get_status(rusqlite::StatementStatus::VmStep),
        )
    }

    for pending in [false, true] {
        let mut fx = Fixture::new(512 * MIB);
        fx.save(&verified("run-a", "pending target", 1));
        let submitted = fx
            .control(S)
            .submit_request(&all(), &gui(), S, HOUR)
            .unwrap();
        if !pending {
            fx.control(2 * S)
                .cancel_request(&submitted.request_id)
                .unwrap();
        }
        // A pending request without pending targets is not work for an owner.
        fx.conn().execute(
            "INSERT INTO thread_index_requests(request_id, include_evicted, state, created_at_ns) \
             VALUES ('empty', 0, 'pending', 0)", [],
        ).unwrap();
        let before = measured(fx.conn());
        assert_eq!(before.0, pending);
        fx.conn().execute_batch(
            "WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n<4000) \
             INSERT INTO thread_index_requests(request_id, include_evicted, state, created_at_ns, finished_at_ns) \
             SELECT printf('terminal-%d', n), 0, 'completed', n, n FROM history",
        ).unwrap();
        assert_eq!(measured(fx.conn()), before);
    }
}

#[test]
fn wal_retry_rechecks_frozen_revision_generation_and_lease_before_commit() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    for mutation in [
        "UPDATE thread_index_runs SET source_revision = source_revision + 1 WHERE run_id='run-a'",
        "UPDATE thread_index_runs SET work_generation = work_generation + 1 WHERE run_id='run-a'",
        "UPDATE thread_index_lease SET epoch = epoch + 1 WHERE id=1",
    ] {
        let mut fx = Fixture::new(512 * MIB);
        fx.save(&verified("run-a", "private body", 1));
        let lease = fx.lease(&gui(), S);
        for _ in 0..10 {
            if fx.rt.ready.is_some() {
                break;
            }
            assert_eq!(
                fx.control(2 * S).step(&lease, 2 * S).unwrap(),
                IndexStepResult::Progress
            );
        }
        assert!(fx.rt.ready.is_some());
        wal_high_water(&fx);
        // A normal commit bound is smaller than the merge bound.
        fx.config.hard_limits.max_wal_bytes = fx.sizes().wal + 1;
        let peer = Connection::open(&fx.config.db_path).unwrap();
        fx.conn()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Pragma {
                    pragma_name: "wal_checkpoint",
                    ..
                } = ctx.action
                {
                    peer.execute_batch(mutation).unwrap();
                }
                Authorization::Allow
            }))
            .unwrap();
        let result = fx.control(3 * S).step(&lease, 3 * S).unwrap();
        assert!(matches!(
            result,
            IndexStepResult::Progress | IndexStepResult::LeaseLost
        ));
        assert_eq!(fx.rt.counters.commits, 0);
        assert_eq!(fx.row("run-a").blocks, 0);
    }
}

#[test]
fn wal_retry_rejects_ready_commit_when_only_time_crosses_lease_expiry() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };

    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "expiry fence searchable phrase", 1));
    let submission = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submission.lease else {
        panic!("lease")
    };
    for _ in 0..10 {
        if fx.rt.ready.is_some() {
            break;
        }
        assert_eq!(
            fx.control(2 * S).step(&lease, 2 * S).unwrap(),
            IndexStepResult::Progress
        );
    }
    assert!(fx.rt.ready.is_some());
    wal_high_water(&fx);
    fx.config.hard_limits.max_wal_bytes = fx.sizes().wal + 1;
    let clock = Arc::new(AtomicI64::new(3 * S));
    fx.rt.admission_clock = Some(clock.clone());
    fx.conn()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Pragma {
                pragma_name: "wal_checkpoint",
                ..
            } = ctx.action
            {
                // Neither owner, epoch nor expiry changes: only current time does.
                clock.store(lease.expires_at_ns, Ordering::SeqCst);
            }
            Authorization::Allow
        }))
        .unwrap();
    let before = fx
        .control(3 * S)
        .request_status(&submission.request_id, 3 * S)
        .unwrap();
    let outcome = fx.control(3 * S).step(&lease, 3 * S).unwrap();
    assert_eq!(outcome, IndexStepResult::LeaseLost);
    assert_eq!(super::lease::current(fx.conn()).unwrap(), Some(lease));
    assert_eq!(fx.rt.counters.commits, 0);
    assert_eq!(fx.row("run-a").state, "pending");
    assert_eq!(fx.row("run-a").blocks, 0);
    assert_eq!(fx.row("run-a").charged, 0);
    assert_eq!(fx.row("run-a").indexed_at_ns, None);
    let expiry_blocks: u64 = fx
        .conn()
        .query_row(
            "SELECT count(*) FROM conversation_blocks WHERE instr(text, 'expiry') > 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(expiry_blocks, 0);
    assert_eq!(
        fx.control(3 * S)
            .request_status(&submission.request_id, 3 * S)
            .unwrap(),
        before
    );
}

#[test]
fn wal_retry_refreshes_commit_and_request_completion_timestamps() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };

    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "unexpired retry", 1));
    let submission = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submission.lease else {
        panic!("lease")
    };
    for _ in 0..10 {
        if fx.rt.ready.is_some() {
            break;
        }
        assert_eq!(
            fx.control(2 * S).step(&lease, 2 * S).unwrap(),
            IndexStepResult::Progress
        );
    }
    assert!(fx.rt.ready.is_some());
    wal_high_water(&fx);
    fx.config.hard_limits.max_wal_bytes = fx.sizes().wal + 1;
    let clock = Arc::new(AtomicI64::new(3 * S));
    fx.rt.admission_clock = Some(clock.clone());
    fx.conn()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Pragma {
                pragma_name: "wal_checkpoint",
                ..
            } = ctx.action
            {
                clock.store(4 * S, Ordering::SeqCst);
            }
            Authorization::Allow
        }))
        .unwrap();
    assert_eq!(
        fx.control(3 * S).step(&lease, 3 * S).unwrap(),
        IndexStepResult::Progress
    );
    assert_eq!(fx.row("run-a").indexed_at_ns, Some(4 * S));
    let completed_at: i64 = fx
        .conn()
        .query_row(
            "SELECT finished_at_ns FROM thread_index_requests WHERE request_id=?1",
            [&submission.request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(completed_at, 4 * S);
    assert!(matches!(terminal(&mut fx, &submission.request_id, 4*S),
        ReindexResult::Completed { summary, .. } if summary.succeeded == 1));
}

#[test]
fn wal_retry_expiration_stops_commit_adjustment_and_self_eviction() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };

    for operation in ["commit", "adjustment", "self_eviction", "budget_eviction"] {
        let mut fx = Fixture::new(512 * MIB);
        if operation == "budget_eviction" {
            fx.save(&verified("run-old", "older index", 0));
            let lease = fx.lease(&gui(), S);
            assert_eq!(fx.drive(&lease, 2 * S), idle());
        }
        let oversized = "x".repeat(MEASURED_POLICY.step_max_text_bytes as usize + 1);
        let body = if operation == "self_eviction" {
            &oversized
        } else {
            "bounded source"
        };
        fx.save(&verified("run-a", body, 1));
        let lease = fx.lease(&gui(), S);
        if operation == "adjustment" {
            assert_eq!(fx.drive(&lease, 2 * S), idle());
            fx.control(2 * S).apply_index_settings(enabled(0)).unwrap();
        } else if matches!(operation, "commit" | "self_eviction" | "budget_eviction") {
            for _ in 0..10 {
                if fx.rt.ready.is_some() {
                    break;
                }
                assert_eq!(
                    fx.control(2 * S).step(&lease, 2 * S).unwrap(),
                    IndexStepResult::Progress
                );
            }
            assert!(fx.rt.ready.is_some());
            if operation == "budget_eviction" {
                let max_bytes = fx.charge("run-a");
                assert!(fx.row("run-old").charged <= max_bytes);
                fx.control(2 * S)
                    .apply_index_settings(enabled(max_bytes))
                    .unwrap();
            }
        }
        let before = fx.row("run-a");
        let counters = fx.rt.counters;
        wal_high_water(&fx);
        fx.config.hard_limits.max_wal_bytes = fx.sizes().wal + 1;
        let clock = Arc::new(AtomicI64::new(3 * S));
        fx.rt.admission_clock = Some(clock.clone());
        fx.conn()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Pragma {
                    pragma_name: "wal_checkpoint",
                    ..
                } = ctx.action
                {
                    clock.store(lease.expires_at_ns + 1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();
        assert_eq!(
            fx.control(3 * S).step(&lease, 3 * S).unwrap(),
            IndexStepResult::LeaseLost,
            "{operation}"
        );
        assert_eq!(super::lease::current(fx.conn()).unwrap(), Some(lease));
        let after = fx.row("run-a");
        assert_eq!(
            (after.state, after.blocks, after.charged),
            (before.state, before.blocks, before.charged),
            "{operation}"
        );
        assert_eq!(fx.rt.counters.commits, counters.commits);
        assert_eq!(fx.rt.counters.evictions, counters.evictions);
        if operation == "budget_eviction" {
            assert_eq!(fx.row("run-old").state, "indexed");
            assert_eq!(fx.row("run-old").blocks, 1);
        }
    }
}

#[test]
fn wal_pause_left_by_an_expiry_admits_new_requests_that_wait_for_their_own_deadline() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "request deadlines", 1));
    let first = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = first.lease else {
        panic!("lease")
    };
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    waiting(fx.drive(&lease, 2 * S));
    let expired_at = 2 * S + WAL_WAIT_LIMIT_NS;
    assert!(matches!(
        fx.drive(&lease, expired_at),
        IndexStepResult::Paused(_)
    ));
    assert!(matches!(
        fx.rt.pause,
        Some(status) if status.state == CapacityState::IndexPaused(IndexPauseReason::WalLimit)
    ));
    assert!(matches!(
        terminal(&mut fx, &first.request_id, expired_at),
        ReindexResult::CompletedWithGaps { .. }
    ));

    // The expired WAL pause does not turn the next request into a gap.
    let second_at = expired_at + S;
    let second = fx
        .control(second_at)
        .submit_request(&all(), &gui(), second_at, HOUR)
        .unwrap();
    assert!(matches!(second.progress, RequestProgress::Pending(_)));
    assert_eq!(fx.rt.pause, None);
    waiting(fx.drive(&lease, second_at));
    assert_eq!(fx.rt.wal_wait.unwrap().since_ns, second_at);
    assert_eq!(fx.rt.counters.wal_waits, 2);

    // A later request keeps waiting after the earlier one has expired.
    let third_at = second_at + 100 * S;
    let third = fx
        .control(third_at)
        .submit_request(&all(), &gui(), third_at, HOUR)
        .unwrap();
    assert!(matches!(third.progress, RequestProgress::Pending(_)));
    let next = waiting(fx.drive(&lease, second_at + WAL_WAIT_LIMIT_NS));
    assert!(matches!(
        terminal(&mut fx, &second.request_id, second_at + WAL_WAIT_LIMIT_NS),
        ReindexResult::CompletedWithGaps { summary, .. }
            if summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired
    ));
    assert!(matches!(
        fx.control(next)
            .request_status(&third.request_id, next)
            .unwrap()
            .progress,
        RequestProgress::Pending(_)
    ));
    assert!(next < third_at + WAL_WAIT_LIMIT_NS);

    drop(pin);
    assert_eq!(fx.drive(&lease, next), idle());
    assert!(matches!(
        terminal(&mut fx, &third.request_id, next),
        ReindexResult::Completed { summary, .. } if summary.succeeded == 1
    ));
    assert_eq!(fx.rt.counters.pauses, 1);
}

#[test]
fn db_size_pause_still_closes_new_requests_at_acceptance() {
    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "fits the logical budget easily", 10 * S));
    let lease = fx.lease(&gui(), S);
    fx.config.hard_limits = tight_limits(fx.sizes(), 64 * 1024);
    assert!(matches!(
        fx.drive(&lease, 2 * S),
        IndexStepResult::Paused(_)
    ));
    let submitted = fx
        .control(3 * S)
        .submit_request(&all(), &gui(), 3 * S, HOUR)
        .unwrap();
    assert!(matches!(
        submitted.progress,
        RequestProgress::Terminal(ReindexResult::CompletedWithGaps { ref summary, .. })
            if summary.gaps[0].reason == RequestGapReason::CapacityPaused
    ));
}

#[test]
fn wal_job_expiry_rechecks_a_concurrent_submission_inside_immediate() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    };

    let mut fx = Fixture::new(512 * MIB);
    fx.save(&verified("run-a", "concurrent request deadline", 1));
    let first = fx
        .control(S)
        .submit_request(&all(), &gui(), S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = first.lease else {
        panic!("lease")
    };
    let pin = StatementPin::new(&fx.config.db_path);
    pressure_for_wait(&mut fx, &lease);
    waiting(fx.drive(&lease, 2 * S));
    let at = 2 * S + WAL_WAIT_LIMIT_NS;
    let path = fx.config.db_path.clone();
    let entering = Arc::new(Barrier::new(2));
    let submitted = Arc::new(Barrier::new(2));
    let submit_entering = entering.clone();
    let submit_done = submitted.clone();
    let peer = std::thread::spawn(move || {
        let conn = Connection::open(path).unwrap();
        submit_entering.wait();
        let (request_id, targets) = super::requests::submit_for_test(&conn, &all(), at).unwrap();
        assert_eq!(targets, 1);
        submit_done.wait();
        request_id
    });
    let first_begin = AtomicBool::new(true);
    fx.conn()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Transaction {
                    operation: TransactionOperation::Begin
                }
            ) && first_begin.swap(false, Ordering::SeqCst)
            {
                // BEGIN has been prepared but has not acquired the writer lock.
                // The old implementation had already read the job deadline here.
                entering.wait();
                submitted.wait();
            }
            Authorization::Allow
        }))
        .unwrap();
    let next = waiting(fx.drive(&lease, at));
    fx.conn()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    let second_id = peer.join().unwrap();
    assert_eq!(fx.rt.counters.pauses, 0);
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), Some(2 * S));
    assert!(matches!(
        terminal(&mut fx, &first.request_id, at),
        ReindexResult::CompletedWithGaps { summary, .. }
            if summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired
    ));
    assert!(matches!(
        fx.control(next)
            .request_status(&second_id, next)
            .unwrap()
            .progress,
        RequestProgress::Pending(_)
    ));
    assert!(next < at + WAL_WAIT_LIMIT_NS);
    assert!(matches!(
        fx.drive(&lease, at + WAL_WAIT_LIMIT_NS),
        IndexStepResult::Paused(_)
    ));
    assert!(matches!(
        terminal(&mut fx, &second_id, at + WAL_WAIT_LIMIT_NS),
        ReindexResult::CompletedWithGaps { summary, .. }
            if summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired
    ));
    drop(pin);
}

#[test]
fn failed_wal_probe_rejudges_non_wal_pressure_including_after_restart() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    for restart in [false, true] {
        for pressure in ["total", "reserve"] {
            for at in [3 * S, 2 * S + WAL_WAIT_LIMIT_NS] {
                let mut fx = Fixture::new(512 * MIB);
                fx.save(&verified("run-a", "pressure transition", 1));
                let submitted = fx
                    .control(S)
                    .submit_request(&all(), &gui(), S, HOUR)
                    .unwrap();
                let LeaseResult::Acquired(lease) = submitted.lease else {
                    panic!("lease")
                };
                let pin = StatementPin::new(&fx.config.db_path);
                pressure_for_wait(&mut fx, &lease);
                waiting(fx.drive(&lease, 2 * S));
                match pressure {
                    "total" => {
                        fx.config.hard_limits.max_db_bytes =
                            fx.sizes().total() + MEASURED_POLICY.reserve_bytes()
                    }
                    "reserve" => {
                        fx.config.hard_limits.max_db_bytes = MEASURED_POLICY.reserve_bytes()
                    }
                    _ => unreachable!(),
                }
                let mut restarted = restart.then(|| fx.peer());
                let active = restarted.as_mut().unwrap_or(&mut fx);
                assert_eq!(super::wait::get_since(active.conn()).unwrap(), Some(2 * S));
                let IndexStepResult::Paused(status) = active.drive(&lease, at) else {
                    panic!("non-WAL pressure must pause: {pressure} restart={restart}");
                };
                assert_ne!(
                    status.state,
                    CapacityState::IndexPaused(IndexPauseReason::WalLimit)
                );
                assert_eq!(active.rt.wal_wait, None);
                assert_eq!(super::wait::get_since(active.conn()).unwrap(), None);
                assert_eq!(active.rt.counters.wal_wait_expiries, 0);
                assert_eq!(active.rt.counters.wal_wait_probes, 1);
                assert_eq!(active.rt.counters.commits, 0);
                assert!(matches!(
                    terminal(active, &submitted.request_id, at),
                    ReindexResult::CompletedWithGaps { summary, .. }
                        if summary.gaps.len() == 1
                            && summary.gaps[0].reason == RequestGapReason::CapacityPaused
                ));
                drop(pin);
            }
        }
    }
}

struct BackgroundWalWait {
    dir: TempDir,
    storage: Storage,
    pressure: Connection,
    pin: Option<StatementPin>,
    clock: std::sync::Arc<std::sync::atomic::AtomicI64>,
    observer: mpsc::Receiver<ThreadIndexCounters>,
    request_id: String,
    limits: HardLimits,
}

impl BackgroundWalWait {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("writer.db");
        storage(&dir, HardLimits::default())
            .handle()
            .save_snapshot_bundle(&verified("run-a", "pinned wal background", 10 * S))
            .unwrap();
        // A real, uncheckpointed WAL high-water kept by another connection.
        let pressure = Connection::open(&db_path).unwrap();
        pressure
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        pressure
            .execute_batch(
                "CREATE TABLE wal_pressure(payload BLOB); \
                 INSERT INTO wal_pressure VALUES(zeroblob(12582912));",
            )
            .unwrap();
        let high_water = file_sizes(&db_path).unwrap().wal;
        assert!(high_water > 12 * MIB);
        let limits = HardLimits {
            max_wal_bytes: high_water + 1,
            ..HardLimits::default()
        };
        let storage = storage(&dir, limits.clone());
        let handle = storage.handle();
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(S));
        handle
            .0
            .send(Command::Index(super::IndexCommand::Clock(clock.clone())))
            .unwrap();
        let submitted = handle
            .submit_thread_index_request(&all(), &gui(), S, HOUR)
            .unwrap();
        let pin = Some(StatementPin::new(&db_path));
        let (observe, observer) = mpsc::channel();
        handle
            .0
            .send(Command::Index(super::IndexCommand::Observe(observe)))
            .unwrap();
        assert!(matches!(
            handle.start_thread_index_owner(gui()),
            Ok(LeaseResult::Acquired(_))
        ));
        wait_for(&observer, |counters| counters.wal_waits >= 1);
        Self {
            dir,
            storage,
            pressure,
            pin,
            clock,
            observer,
            request_id: submitted.request_id,
            limits,
        }
    }

    fn tick(&self, at: i64) -> super::ThreadIndexJobStatus {
        self.clock.store(at, std::sync::atomic::Ordering::SeqCst);
        let handle = self.storage.handle();
        handle
            .0
            .send(Command::Index(super::IndexCommand::Tick))
            .unwrap();
        // Writer ordering puts run_due_work between Tick and JobStatus.
        handle.thread_index_job_status().unwrap()
    }
}

#[test]
fn background_owner_waits_for_a_pinned_wal_and_probes_when_capacity_changes() {
    let mut fx = BackgroundWalWait::new();
    let handle = fx.storage.handle();

    // Waiting: no wake-up without a timer, no pause, no index write.
    let status = handle.thread_index_job_status().unwrap();
    assert!(status.wal_wait.is_some(), "{status:?}");
    assert!(!status.wake_scheduled, "{status:?}");
    assert!(
        status
            .retry_wake_in
            .is_some_and(|in_| in_ <= Duration::from_secs(1)),
        "{status:?}"
    );
    assert_eq!(status.paused, None);
    assert_eq!(status.counters.pauses, 0);
    assert_eq!(status.counters.commits, 0);

    // A maintenance checkpoint is a capacity notification: the probe runs in
    // the same writer iteration, before the next command is handled.
    let wait = status.wal_wait.unwrap();
    let frozen_now = fx.clock.load(std::sync::atomic::Ordering::SeqCst);
    assert!(wait.next_retry_at_ns > frozen_now);
    let probes = status.counters.wal_wait_probes;
    handle.checkpoint_now().unwrap();
    let status = handle.thread_index_job_status().unwrap();
    assert!(status.counters.wal_wait_probes > probes, "{status:?}");
    assert_eq!(
        fx.clock.load(std::sync::atomic::Ordering::SeqCst),
        frozen_now
    );
    assert!(status.wal_wait.is_some(), "{status:?}");
    assert_eq!(status.counters.pauses, 0);

    drop(fx.pin.take());
    fx.clock.store(2 * S, std::sync::atomic::Ordering::SeqCst);
    handle.checkpoint_now().unwrap();
    wait_for(&fx.observer, |counters| counters.commits >= 1);
    let status = handle.thread_index_job_status().unwrap();
    assert_eq!(status.paused, None);
    assert_eq!(status.counters.pauses, 0);
    assert_eq!(status.counters.wal_wait_expiries, 0);
    handle.stop_thread_index_owner().unwrap();
}

#[test]
fn background_disable_terminalizes_waiting_requests_without_another_step() {
    let fx = BackgroundWalWait::new();
    let handle = fx.storage.handle();
    handle
        .apply_thread_index_settings(ThreadIndexSettings {
            enabled: false,
            max_bytes: 512 * MIB,
        })
        .unwrap();
    let after = handle.thread_index_job_status().unwrap();
    assert!(!after.wake_scheduled);
    assert_eq!(after.wal_wait, None);
    assert_eq!(super::wait::get_since(&fx.pressure).unwrap(), None);
    assert!(matches!(
        handle.thread_index_request_status(&fx.request_id, S).unwrap().progress,
        RequestProgress::Terminal(ReindexResult::CompletedWithGaps { summary, .. })
            if summary.gaps.len() == 1 && summary.gaps[0].reason == RequestGapReason::IndexDisabled
    ));
}

#[test]
fn background_owner_detects_another_storages_request_after_wal_expiry() {
    use super::wait::WAL_WAIT_LIMIT_NS;
    let fx = BackgroundWalWait::new();
    let handle = fx.storage.handle();
    // Keep the GUI lease live through a virtual five minutes.
    for n in 1..=30 {
        fx.tick(S + n * 10 * S);
    }
    // The expired request's frozen commit no longer describes live work: the owner drops
    // that pause and goes on waiting for the pinned WAL on behalf of the run itself.
    let expired = handle.thread_index_job_status().unwrap();
    assert_eq!(expired.counters.wal_wait_expiries, 1, "{expired:?}");
    let terminal_before = handle
        .thread_index_request_status(&fx.request_id, S + WAL_WAIT_LIMIT_NS)
        .unwrap()
        .progress;
    assert!(matches!(terminal_before, RequestProgress::Terminal(_)));

    let peer = storage(&fx.dir, fx.limits.clone());
    let second_at = 3 * S + WAL_WAIT_LIMIT_NS;
    let submitted = peer
        .handle()
        .submit_thread_index_request(&all(), &cli(), second_at, HOUR)
        .unwrap();
    assert!(matches!(submitted.lease, LeaseResult::HeldByOther(_)));
    assert!(matches!(submitted.progress, RequestProgress::Pending(_)));
    // Submission changed only B's runtime: A's owner learns of it on its next tick.
    fx.tick(second_at);
    for n in 1..=30 {
        fx.tick(second_at + n * 10 * S);
    }
    assert!(matches!(
        peer.handle()
            .thread_index_request_status(&submitted.request_id, second_at + WAL_WAIT_LIMIT_NS)
            .unwrap().progress,
        RequestProgress::Terminal(ReindexResult::CompletedWithGaps { summary, .. })
            if summary.gaps[0].reason == RequestGapReason::CapacityWaitExpired
    ));
    assert_eq!(
        handle
            .thread_index_request_status(&fx.request_id, second_at + WAL_WAIT_LIMIT_NS)
            .unwrap()
            .progress,
        terminal_before
    );
}

#[test]
fn a_durable_wal_wait_with_nothing_left_to_write_ends_at_the_first_complete_probe() {
    // A restarted owner finds the previous episode's durable start, but no run is
    // waiting for adjustment or extraction, so no admitted write will ever end it.
    let mut fx = Fixture::new(512 * MIB);
    let lease = fx.lease(&gui(), S);
    super::wait::set_since(fx.conn(), S).unwrap();
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    assert_eq!(super::wait::get_since(fx.conn()).unwrap(), None);
    assert!(fx.rt.wal_wait.is_none());
    assert_eq!(fx.rt.counters.pauses, 0);
}

// ---- Archived threads (PR-2) ----

fn host_thread(fx: &Fixture, thread: &str, root: &str, archived: bool) {
    // Every host edit of the series is numbered: one past the stored revision.
    let revision = fx
        .conn()
        .query_row(
            "SELECT archive_revision FROM threads WHERE thread_id = ?1",
            [thread],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .unwrap()
        .flatten()
        .map_or(0, |revision| u64::try_from(revision).unwrap() + 1);
    crate::repo::threads::upsert(
        fx.conn(),
        crate::threads::ThreadWriter::Host,
        &[crate::threads::ThreadUpsert {
            thread_id: thread.into(),
            root_run_id: Some(root.into()),
            archived: Some(archived),
            archive_revision: revision,
            created_at_ns: 1,
            updated_at_ns: 1,
            ..crate::threads::ThreadUpsert::default()
        }],
    )
    .unwrap();
}

fn bound(run_id: &str, thread: &str, body: &str, at: i64) -> SnapshotWrite {
    let mut write = verified(run_id, body, at);
    write.binding = Some(crate::threads::ThreadRunRow {
        run_id: run_id.into(),
        thread_id: thread.into(),
        root_run_id: run_id.into(),
        depth: 0,
    });
    write
}

#[test]
fn archived_thread_runs_are_never_scheduled_or_reindexed_and_return_on_unarchive() {
    let mut fx = Fixture::new(512 * MIB);
    host_thread(&fx, "t-arch", "run-a", false);
    host_thread(&fx, "t-live", "run-b", false);
    fx.save(&bound("run-a", "t-arch", "alpha", 10 * S));
    fx.save(&bound("run-b", "t-live", "beta", 20 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    assert_eq!(
        (
            fx.row("run-a").state.as_str(),
            fx.row("run-b").state.as_str()
        ),
        ("indexed", "indexed")
    );

    host_thread(&fx, "t-arch", "run-a", true);
    assert_eq!(fx.drive(&lease, 3 * S), idle());
    let archived = fx.row("run-a");
    assert_eq!(
        (archived.state.as_str(), archived.evicted_reason.as_deref()),
        ("evicted", Some("archived"))
    );
    // The purge runs on the writer's maintenance tick, with no job involved.
    loop {
        let progress = crate::maintenance::archive_purge::tick(fx.conn()).unwrap();
        if progress.runs == 0 && progress.evicted == 0 && !progress.backfill_pending {
            break;
        }
    }
    assert_eq!(fx.row("run-a").blocks, 0);
    assert_eq!(fx.row("run-a").charged, 0);

    // A new snapshot and an include-evicted reindex both leave it evicted.
    fx.save(&bound("run-a", "t-arch", "alpha two", 30 * S));
    assert_eq!(fx.row("run-a").state, "evicted");
    let request = ReindexRequest {
        canonical_project: None,
        since_ns: None,
        include_evicted: true,
    };
    let submitted = fx
        .control(4 * S)
        .submit_request(&request, &gui(), 4 * S, HOUR)
        .unwrap();
    assert_eq!(fx.drive(&lease, 5 * S), idle());
    assert_eq!(fx.row("run-a").state, "evicted");
    assert_eq!(fx.row("run-a").blocks, 0);
    assert!(matches!(
        terminal(&mut fx, &submitted.request_id, 6 * S),
        ReindexResult::Completed { .. }
    ));

    host_thread(&fx, "t-arch", "run-a", false);
    assert_eq!(fx.row("run-a").state, "pending");
    assert_eq!(fx.drive(&lease, 7 * S), idle());
    let back = fx.row("run-a");
    assert_eq!(back.state, "indexed");
    assert!(back.blocks > 0);
}

#[test]
fn next_work_skips_a_pending_run_of_an_archived_thread_by_binding_or_by_root() {
    let fx = Fixture::new(512 * MIB);
    host_thread(&fx, "t1", "run-a", false);
    fx.save(&bound("run-a", "t1", "alpha", 10 * S));
    // A run that only the thread's recorded root names (no run binding).
    host_thread(&fx, "t-root", "run-root", false);
    fx.save(&verified("run-root", "beta", 20 * S));
    let pending = || {
        work::next_work(fx.conn())
            .unwrap()
            .map(|work| work.target.run_id)
    };
    assert_eq!(pending().as_deref(), Some("run-root"));
    // Flags flipped behind the mirror's back: the scheduler still refuses both.
    fx.conn()
        .execute(
            "UPDATE threads SET archived = 1 WHERE thread_id = 't-root'",
            [],
        )
        .unwrap();
    assert_eq!(pending().as_deref(), Some("run-a"));
    fx.conn()
        .execute("UPDATE threads SET archived = 1 WHERE thread_id = 't1'", [])
        .unwrap();
    assert_eq!(pending(), None);
}

/// A run evicted for another reason before its thread is archived keeps that reason,
/// so an explicit reindex must judge the thread's archive state, not the reason.
fn reindex_with_evicted(fx: &mut Fixture, lease: &IndexLease, now: i64) -> (String, ReindexResult) {
    let request = ReindexRequest {
        canonical_project: None,
        since_ns: None,
        include_evicted: true,
    };
    let submitted = fx
        .control(now)
        .submit_request(&request, &gui(), now, HOUR)
        .unwrap();
    assert_eq!(fx.drive(lease, now + S), idle());
    let result = terminal(fx, &submitted.request_id, now + 2 * S);
    (submitted.request_id, result)
}

#[test]
fn explicit_reindex_never_revives_an_archived_thread_whatever_the_evict_reason() {
    let mut fx = Fixture::new(512 * MIB);
    host_thread(&fx, "t-bound", "run-bound", false);
    host_thread(&fx, "t-root", "run-root", false);
    fx.save(&bound("run-bound", "t-bound", "alpha", 10 * S));
    fx.save(&verified("run-root", "beta", 20 * S));
    let lease = fx.lease(&gui(), S);
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    // Both runs were evicted by the budget first; archiving keeps that reason.
    fx.conn()
        .execute(
            "UPDATE thread_index_runs SET state = 'evicted', evicted_reason = 'logical_budget'",
            [],
        )
        .unwrap();
    fx.conn()
        .execute("DELETE FROM conversation_blocks", [])
        .unwrap();
    host_thread(&fx, "t-bound", "run-bound", true);
    host_thread(&fx, "t-root", "run-root", true);
    for run in ["run-bound", "run-root"] {
        let kept = fx.row(run);
        assert_eq!(
            (kept.state.as_str(), kept.evicted_reason.as_deref()),
            ("evicted", Some("logical_budget"))
        );
    }

    let (request_id, result) = reindex_with_evicted(&mut fx, &lease, 3 * S);
    assert!(
        matches!(result, ReindexResult::Completed { .. }),
        "{result:?}"
    );
    for run in ["run-bound", "run-root"] {
        let row = fx.row(run);
        assert_eq!(
            (
                row.state.as_str(),
                row.evicted_reason.as_deref(),
                row.blocks
            ),
            ("evicted", Some("logical_budget"), 0),
            "{run} stays out of the index"
        );
    }
    let open_targets: i64 = fx
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM thread_index_request_targets WHERE request_id = ?1",
            [&request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        open_targets, 0,
        "no target is left pending behind the scheduler"
    );

    // The same holds for a run the backfill has not reached yet: still `indexed`.
    fx.conn()
        .execute("UPDATE threads SET archived = 0", [])
        .unwrap();
    fx.conn()
        .execute(
            "UPDATE thread_index_runs SET state = 'pending', evicted_reason = NULL",
            [],
        )
        .unwrap();
    assert_eq!(fx.drive(&lease, 8 * S), idle());
    assert_eq!(fx.row("run-bound").state, "indexed");
    fx.conn()
        .execute("UPDATE threads SET archived = 1", [])
        .unwrap();
    let (_, result) = reindex_with_evicted(&mut fx, &lease, 9 * S);
    assert!(
        matches!(result, ReindexResult::Completed { .. }),
        "{result:?}"
    );
    assert_eq!(
        fx.row("run-bound").state,
        "indexed",
        "left as it was, not made pending"
    );
    assert_eq!(fx.row("run-root").state, "indexed");
}

fn request_state(fx: &Fixture, request_id: &str) -> String {
    fx.conn()
        .query_row(
            "SELECT state FROM thread_index_requests WHERE request_id = ?1",
            [request_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn target_count(fx: &Fixture, request_id: &str) -> u64 {
    fx.conn()
        .query_row(
            "SELECT COUNT(*) FROM thread_index_request_targets WHERE request_id = ?1",
            [request_id],
            |row| row.get(0),
        )
        .unwrap()
}

/// Saves `count` runs, indexes them and returns their ids.
fn indexed_runs(fx: &mut Fixture, count: usize) -> Vec<String> {
    let lease = fx.lease(&cli(), S);
    let ids: Vec<String> = (0..count).map(|index| format!("run-{index:03}")).collect();
    for (index, run_id) in ids.iter().enumerate() {
        fx.save(&verified(run_id, "alpha", (10 + index as i64) * S));
    }
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.control(3 * S).release_lease(&lease).unwrap();
    assert_eq!(searchable_runs(fx, &ids).len(), count);
    ids
}

/// Opens a registration, discovers every run and freezes `batches` batches of two runs.
fn partial_registration(
    fx: &mut Fixture,
    batches: usize,
    now: i64,
) -> (String, Option<FreezeCursor>) {
    let request_id = fx
        .control(now)
        .begin_registration(&all(), now)
        .unwrap()
        .request_id;
    while !fx.control(now).discover_batch(now).unwrap() {}
    let mut cursor = None;
    for _ in 0..batches {
        cursor = super::requests::freeze_batch(
            fx.conn(),
            &request_id,
            cursor.as_ref(),
            2,
            DEFAULT_ACCOUNTING_POLICY,
        )
        .unwrap()
        .next;
    }
    (request_id, cursor)
}

use super::requests::FreezeCursor;

#[test]
fn a_registering_request_is_invisible_to_status_and_to_the_scheduler() {
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 5);
    let (request_id, cursor) = partial_registration(&mut fx, 1, 4 * S);
    assert!(cursor.is_some(), "two of five runs frozen");
    assert_eq!(request_state(&fx, &request_id), "registering");
    assert_eq!(target_count(&fx, &request_id), 2);
    // Unknown, never `cancelled` or `pending`.
    assert_eq!(
        fx.control(5 * S).request_status(&request_id, 5 * S),
        Err(RequestFailure::InvalidArguments)
    );
    // Cancelling it from outside cannot touch a registration that is still being frozen.
    assert_eq!(
        fx.control(5 * S).cancel_request(&request_id),
        Err(RequestFailure::InvalidArguments)
    );
    assert_eq!(request_state(&fx, &request_id), "registering");
    // The scheduler sees no pending target: nothing leases or steps for it.
    let has_pending: bool = fx
        .conn()
        .query_row(super::requests::HAS_PENDING_TARGETS_SQL, [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(!has_pending);
}

#[test]
fn registration_resumes_at_each_batch_boundary_and_publishes_once() {
    let mut fx = Fixture::new(512 * MIB);
    let ids = indexed_runs(&mut fx, 5);
    let (request_id, mut cursor) = partial_registration(&mut fx, 1, 4 * S);
    // Each batch is its own committed transaction; the cursor alone resumes the scan.
    let mut frozen = 2;
    while cursor.is_some() {
        let batch = super::requests::freeze_batch(
            fx.conn(),
            &request_id,
            cursor.as_ref(),
            2,
            DEFAULT_ACCOUNTING_POLICY,
        )
        .unwrap();
        frozen += batch.targets;
        cursor = batch.next;
    }
    assert_eq!(frozen, 5);
    assert_eq!(target_count(&fx, &request_id), 5);
    // No run is frozen twice and none is skipped across the batch boundaries.
    let order: Vec<String> = fx
        .conn()
        .prepare(
            "SELECT run_id FROM thread_index_request_targets WHERE request_id = ?1 \
             ORDER BY run_id DESC",
        )
        .unwrap()
        .query_map([&request_id], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut expected = ids;
    expected.reverse();
    assert_eq!(order, expected);
    let submitted = fx
        .control(6 * S)
        .publish_registration(&request_id, false, &cli(), 6 * S, HOUR)
        .unwrap()
        .published();
    assert!(
        matches!(submitted.progress, RequestProgress::Pending(ref summary) if summary.target_count == 5)
    );
    assert_eq!(request_state(&fx, &request_id), "pending");
    // A second publish of the same registration is refused, not applied twice.
    assert!(
        fx.control(6 * S)
            .publish_registration(&request_id, false, &cli(), 6 * S, HOUR)
            .is_err()
    );
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("lease");
    };
    assert_eq!(fx.drive(&lease, 7 * S), idle());
    let ReindexResult::Completed { summary, .. } = terminal(&mut fx, &request_id, 8 * S) else {
        panic!("completed");
    };
    assert_eq!((summary.target_count, summary.succeeded), (5, 5));
}

#[test]
fn the_start_up_sweep_cancels_a_dead_registration_only_and_keeps_the_index() {
    let mut fx = Fixture::new(512 * MIB);
    let ids = indexed_runs(&mut fx, 5);
    let blocks_before: u64 = fx
        .conn()
        .query_row("SELECT COUNT(*) FROM conversation_blocks", [], |row| {
            row.get(0)
        })
        .unwrap();
    let (request_id, _) = partial_registration(&mut fx, 1, 4 * S);
    // A registration this process still runs survives the start-up of another storage
    // of the same file.
    let peer = fx.peer();
    drop(super::IndexJob::new(peer.conn(), &peer.config));
    assert_eq!(request_state(&fx, &request_id), "registering");
    // The registering process dies here: nothing marks it live any more, and the next
    // start-up closes it.
    super::registration::unmark_live(&fx.config.db_path, &request_id);
    drop(super::IndexJob::new(peer.conn(), &peer.config));
    assert_eq!(request_state(&fx, &request_id), "cancelled");
    assert_eq!(
        fx.control(5 * S)
            .request_status(&request_id, 5 * S)
            .unwrap()
            .progress,
        RequestProgress::Cancelled
    );
    // The registration only marked two runs for re-index: every block is still stored,
    // and the ordinary background indexing makes them searchable again.
    let blocks: u64 = fx
        .conn()
        .query_row("SELECT COUNT(*) FROM conversation_blocks", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(blocks, blocks_before);
    let lease = fx.lease(&cli(), 6 * S);
    assert_eq!(fx.drive(&lease, 6 * S), idle());
    assert_eq!(searchable_runs(&fx, &ids).len(), 5);
    // A new request then settles cleanly.
    let (new_id, targets) = super::requests::submit_for_test(fx.conn(), &all(), 6 * S).unwrap();
    assert_eq!(targets, 5);
    assert_eq!(fx.drive(&lease, 7 * S), idle());
    assert!(matches!(
        terminal(&mut fx, &new_id, 8 * S),
        ReindexResult::Completed { .. }
    ));
    assert_eq!(searchable_runs(&fx, &ids).len(), 5);
}

#[test]
fn an_aborted_registration_is_cancelled_and_never_pending() {
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 3);
    let (request_id, _) = partial_registration(&mut fx, 1, 4 * S);
    fx.control(5 * S)
        .abort_registration(&Registration::new(request_id.clone()));
    assert_eq!(request_state(&fx, &request_id), "cancelled");
    // Publishing an aborted registration is refused.
    assert!(
        fx.control(5 * S)
            .publish_registration(&request_id, false, &cli(), 5 * S, HOUR)
            .is_err()
    );
}

#[test]
fn a_target_frozen_before_a_later_registration_follows_the_new_generation() {
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 4);
    // `slow` froze two runs and waits; `fast` registers and publishes in between,
    // which bumps the generation of every run.
    let (slow, mut cursor) = partial_registration(&mut fx, 1, 4 * S);
    let (fast, fast_targets) = super::requests::submit_for_test(fx.conn(), &all(), 5 * S).unwrap();
    assert_eq!(fast_targets, 4);
    while cursor.is_some() {
        cursor = super::requests::freeze_batch(
            fx.conn(),
            &slow,
            cursor.as_ref(),
            2,
            DEFAULT_ACCOUNTING_POLICY,
        )
        .unwrap()
        .next;
    }
    let submitted = fx
        .control(6 * S)
        .publish_registration(&slow, false, &cli(), 6 * S, HOUR)
        .unwrap()
        .published();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("lease");
    };
    assert_eq!(fx.drive(&lease, 7 * S), idle());
    for request_id in [&slow, &fast] {
        let ReindexResult::Completed { summary, .. } = terminal(&mut fx, request_id, 8 * S) else {
            panic!("{request_id} must complete without stale-generation gaps");
        };
        assert_eq!(summary.succeeded, summary.target_count);
    }
}

/// VM steps one freeze batch of `request` costs on `fx`.
fn freeze_batch_cost(fx: &Fixture, request_id: &str, cursor: Option<&FreezeCursor>) -> u64 {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    fx.conn()
        .progress_handler(
            1,
            Some(move || {
                count.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    super::requests::freeze_batch(fx.conn(), request_id, cursor, 2, DEFAULT_ACCOUNTING_POLICY)
        .unwrap();
    fx.conn().progress_handler(0, None::<fn() -> bool>).unwrap();
    steps.load(Ordering::Relaxed)
}

fn nowhere() -> ReindexRequest {
    ReindexRequest {
        canonical_project: Some("/no/such/project".to_owned()),
        ..all()
    }
}

#[test]
fn a_freeze_batch_reads_one_window_whatever_the_table_size_and_the_filter() {
    let mut fx = Fixture::new(512 * MIB);
    for index in 0..8 {
        fx.save(&verified(
            &format!("run-{index:04}"),
            "small",
            (10 + index) * S,
        ));
    }
    let request_id = fx
        .control(4 * S)
        .begin_registration(&nowhere(), 4 * S)
        .unwrap()
        .request_id;
    while !fx.control(4 * S).discover_batch(4 * S).unwrap() {}
    let middle = FreezeCursor {
        run_id: "run-0004".to_owned(),
    };
    let small = [
        freeze_batch_cost(&fx, &request_id, None),
        freeze_batch_cost(&fx, &request_id, Some(&middle)),
    ];
    for index in 8..600 {
        fx.save(&verified(
            &format!("run-{index:04}"),
            "large",
            (10 + index) * S,
        ));
    }
    while !fx.control(5 * S).discover_batch(5 * S).unwrap() {}
    let middle = FreezeCursor {
        run_id: "run-0300".to_owned(),
    };
    let large = [
        freeze_batch_cost(&fx, &request_id, None),
        freeze_batch_cost(&fx, &request_id, Some(&middle)),
    ];
    assert!(small.into_iter().all(|steps| steps > 0));
    assert_eq!(
        large, small,
        "a batch examines `limit` runs after the cursor, never the filtered table"
    );
    assert_eq!(
        target_count(&fx, &request_id),
        0,
        "no run is in the project"
    );
}

#[test]
fn policy_gap_batches_close_only_the_registration_within_their_limit() {
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 5);
    let published = fx
        .control(4 * S)
        .submit_request(&all(), &cli(), 4 * S, HOUR)
        .unwrap();
    let (request_id, cursor) = partial_registration(&mut fx, 3, 5 * S);
    assert_eq!(cursor, None);
    assert_eq!(target_count(&fx, &request_id), 5);
    let before = request_rows(&fx, &published.request_id);
    let mut windows = 0;
    let mut cursor = None;
    loop {
        let batch = super::requests::gap_batch(
            fx.conn(),
            &request_id,
            RequestGapReason::IndexDisabled,
            cursor.as_ref(),
            4,
        )
        .unwrap();
        windows += 1;
        cursor = batch.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(windows, 2, "five targets in windows of four");
    let pending: u64 = fx
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM thread_index_request_targets \
             WHERE request_id = ?1 AND state = 'pending'",
            [&request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(
        request_rows(&fx, &published.request_id),
        before,
        "the gap batches touch the registration's own targets only"
    );
}

/// Every row of one request (its state and its targets), as text.
fn request_rows(fx: &Fixture, request_id: &str) -> Vec<String> {
    let mut statement = fx
        .conn()
        .prepare(
            "SELECT 'request|' || state || '|' || COALESCE(finished_at_ns, '') \
             FROM thread_index_requests WHERE request_id = ?1 \
             UNION ALL \
             SELECT 'target|' || run_id || '|' || state || '|' || COALESCE(gap_reason, '') \
             FROM thread_index_request_targets WHERE request_id = ?1 ORDER BY 1",
        )
        .unwrap();
    statement
        .query_map([request_id], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_policy_that_turns_into_a_gap_before_the_publish_is_replanned_in_batches() {
    use super::registration::Phase;
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 3);
    let mut registration = fx.control(4 * S).begin_registration(&all(), 4 * S).unwrap();
    while registration.phase != Phase::Publish {
        let progress = fx
            .control(4 * S)
            .advance_registration(&mut registration, &cli(), 4 * S, HOUR)
            .unwrap();
        assert_eq!(progress, RegistrationProgress::InProgress);
    }
    // The index is disabled while the last transaction has not run yet.
    fx.control(5 * S)
        .apply_index_settings(ThreadIndexSettings {
            enabled: false,
            max_bytes: 512 * MIB,
        })
        .unwrap();
    // The publish commits nothing: it asks for the gap batches first.
    let progress = fx
        .control(5 * S)
        .advance_registration(&mut registration, &cli(), 5 * S, HOUR)
        .unwrap();
    assert_eq!(progress, RegistrationProgress::InProgress);
    assert_eq!(registration.phase, Phase::Gap(None));
    assert_eq!(request_state(&fx, registration.request_id()), "registering");
    let submission = loop {
        match fx
            .control(5 * S)
            .advance_registration(&mut registration, &cli(), 5 * S, HOUR)
            .unwrap()
        {
            RegistrationProgress::InProgress => {}
            RegistrationProgress::Published(submission) => break submission,
        }
    };
    assert!(matches!(
        submission.progress,
        RequestProgress::Terminal(ReindexResult::CompletedWithGaps { summary, .. })
            if summary.gaps == vec![RequestGapCount { reason: RequestGapReason::IndexDisabled, count: 3 }]
    ));
}

#[test]
fn a_registration_driven_through_the_handle_can_stop_between_steps() {
    let dir = TempDir::new().unwrap();
    let storage = storage(&dir, HardLimits::default());
    let handle = storage.handle();
    for index in 0..3 {
        handle
            .save_snapshot_bundle(&verified(
                &format!("run-{index}"),
                "stepwise",
                (10 + index) * S,
            ))
            .unwrap();
    }
    let mut registration = handle.begin_thread_index_registration(&all(), S).unwrap();
    let progress = handle
        .advance_thread_index_registration(&mut registration, &cli(), S, HOUR)
        .unwrap();
    assert_eq!(progress, RegistrationProgress::InProgress);
    // The writer serves other commands between two steps, and the request stays hidden.
    assert_eq!(
        handle.thread_index_request_status(registration.request_id(), S),
        Err(RequestFailure::InvalidArguments)
    );
    // The caller stops here: the request ends cancelled and the index is untouched.
    handle
        .abort_thread_index_registration(&registration)
        .unwrap();
    assert_eq!(
        handle
            .thread_index_request_status(registration.request_id(), S)
            .unwrap()
            .progress,
        RequestProgress::Cancelled
    );
    // The one-shot submit is the same steps driven to the end.
    let submitted = handle
        .submit_thread_index_request(&all(), &cli(), 2 * S, HOUR)
        .unwrap();
    assert!(matches!(submitted.lease, LeaseResult::Acquired(_)));
    assert!(matches!(
        submitted.progress,
        RequestProgress::Pending(ref summary) if summary.target_count == 3
    ));
}

/// A published request with a target for every indexed run: all `succeeded` but the one
/// with the greatest run id, which is still `pending`.
fn seed_published_request(fx: &Fixture, request_id: &str) {
    fx.conn()
        .execute(
            "INSERT INTO thread_index_requests(request_id, include_evicted, state, created_at_ns) \
             VALUES (?1, 0, 'pending', 1)",
            [request_id],
        )
        .unwrap();
    fx.conn()
        .execute(
            "INSERT INTO thread_index_request_targets(request_id, run_id, source_revision, \
             extractor_version, accounting_version, work_generation, state) \
             SELECT ?1, run_id, source_revision, extractor_version, accounting_version, \
             work_generation, CASE WHEN run_id = (SELECT MAX(run_id) FROM thread_index_runs) \
             THEN 'pending' ELSE 'succeeded' END FROM thread_index_runs",
            [request_id],
        )
        .unwrap();
}

fn drive_to_publish(fx: &mut Fixture, registration: &mut Registration, now: i64) {
    use super::registration::Phase;
    while registration.phase != Phase::Publish {
        let progress = fx
            .control(now)
            .advance_registration(registration, &cli(), now, HOUR)
            .unwrap();
        assert_eq!(progress, RegistrationProgress::InProgress);
    }
}

/// The VM steps and the rows changed by the publish step of a registration that
/// closes `runs` targets under a capacity gap while a published request with as many
/// succeeded targets (and one pending) exists.
fn gap_publish_cost(runs: usize) -> (u64, i64) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let mut fx = Fixture::new(512 * MIB);
    let lease = fx.lease(&cli(), S);
    for index in 0..runs {
        fx.save(&verified(
            &format!("run-{index:05}"),
            "alpha",
            (10 + index as i64) * S,
        ));
    }
    assert_eq!(fx.drive(&lease, 2 * S), idle());
    fx.control(3 * S).release_lease(&lease).unwrap();
    seed_published_request(&fx, "old");
    fx.config.hard_limits.max_db_bytes = 1;
    let mut registration = fx.control(4 * S).begin_registration(&all(), 4 * S).unwrap();
    drive_to_publish(&mut fx, &mut registration, 4 * S);
    assert!(registration.gap_closed);
    // A registration does not terminalize a published request: its owner does.
    assert_eq!(request_state(&fx, "old"), "pending");
    // The transaction alone: the policy is read before it and the status after it.
    let policy = fx.control(5 * S).policy().unwrap();
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    fx.conn()
        .progress_handler(
            1,
            Some(move || {
                count.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let changes = fx.conn().total_changes();
    let published = fx
        .control(5 * S)
        .publish_transaction(registration.request_id(), true, policy, &cli(), 5 * S, HOUR)
        .unwrap();
    let changed = i64::try_from(fx.conn().total_changes() - changes).unwrap();
    fx.conn().progress_handler(0, None::<fn() -> bool>).unwrap();
    assert!(published.is_some());
    let status = fx
        .control(5 * S)
        .request_status(registration.request_id(), 5 * S)
        .unwrap();
    assert!(matches!(
        status.progress,
        RequestProgress::Terminal(ReindexResult::CompletedWithGaps { ref summary, .. })
            if summary.gaps == vec![RequestGapCount {
                reason: RequestGapReason::CapacityPaused,
                count: runs as u64,
            }]
    ));
    // The succeeded targets of the earlier request were re-checked, not rewritten.
    let held: u64 = fx
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM thread_index_request_targets \
             WHERE request_id = 'old' AND state = 'succeeded'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(held, runs as u64 - 1);
    (steps.load(Ordering::Relaxed), changed)
}

#[test]
fn the_publish_transaction_of_a_gap_registration_does_not_scale_with_the_targets() {
    // More than one freeze window apart, so a per-target cost shows.
    let (small_steps, small_changes) = gap_publish_cost(300);
    let (large_steps, large_changes) = gap_publish_cost(1200);
    assert!(
        small_changes <= 12 && large_changes <= 12,
        "rows changed by the publish: {small_changes} / {large_changes}"
    );
    assert!(
        large_steps <= small_steps + small_steps / 4,
        "VM steps of the publish grew with the targets: {small_steps} -> {large_steps}"
    );
}

#[test]
fn a_gap_registration_changes_no_row_of_another_request_at_any_phase() {
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 5);
    fx.control(4 * S)
        .apply_index_settings(ThreadIndexSettings {
            enabled: false,
            max_bytes: 512 * MIB,
        })
        .unwrap();
    // A request published at an earlier moment, still pending, with one pending target.
    seed_published_request(&fx, "old");
    let before = request_rows(&fx, "old");
    let mut registration = fx.control(5 * S).begin_registration(&all(), 5 * S).unwrap();
    // Every command of the registration, including the one that publishes it, and an
    // abort at each boundary, leave the other request as it was.
    let mut commands = 0;
    loop {
        assert_eq!(
            request_rows(&fx, "old"),
            before,
            "after {commands} commands"
        );
        match fx
            .control(5 * S)
            .advance_registration(&mut registration, &cli(), 5 * S, HOUR)
            .unwrap()
        {
            RegistrationProgress::InProgress => commands += 1,
            RegistrationProgress::Published(submission) => {
                assert!(matches!(
                    submission.progress,
                    RequestProgress::Terminal(ReindexResult::CompletedWithGaps { .. })
                ));
                break;
            }
        }
    }
    assert_eq!(request_rows(&fx, "old"), before);
    assert_eq!(request_state(&fx, "old"), "pending");
    let mut aborted = fx.control(6 * S).begin_registration(&all(), 6 * S).unwrap();
    fx.control(6 * S)
        .advance_registration(&mut aborted, &cli(), 6 * S, HOUR)
        .unwrap();
    fx.control(6 * S).abort_registration(&aborted);
    assert_eq!(request_rows(&fx, "old"), before);
}

/// VM steps of one gap window of `request_id` after `cursor`.
fn gap_window_cost(
    fx: &Fixture,
    request_id: &str,
    cursor: Option<&super::requests::GapCursor>,
) -> (u64, Option<super::requests::GapCursor>) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    fx.conn()
        .progress_handler(
            1,
            Some(move || {
                count.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let batch = super::requests::gap_batch(
        fx.conn(),
        request_id,
        RequestGapReason::CapacityPaused,
        cursor,
        256,
    )
    .unwrap();
    fx.conn().progress_handler(0, None::<fn() -> bool>).unwrap();
    (steps.load(Ordering::Relaxed), batch.next)
}

/// A request in `request_state` with `targets` targets in `target_state`.
fn seed_targets(
    fx: &Fixture,
    request_id: &str,
    request_state: &str,
    targets: usize,
    target_state: &str,
) {
    fx.conn()
        .execute(
            "INSERT INTO thread_index_requests(request_id, include_evicted, state, created_at_ns) \
             VALUES (?1, 0, ?2, 1)",
            rusqlite::params![request_id, request_state],
        )
        .unwrap();
    fx.conn()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < ?2) \
             INSERT INTO thread_index_request_targets(request_id, run_id, source_revision, \
             extractor_version, accounting_version, work_generation, state, gap_reason) \
             SELECT ?1, printf('run-%06d', i), 1, 1, 1, 0, ?3, \
             CASE WHEN ?3 = 'gap' THEN 'index_disabled' END FROM n",
            rusqlite::params![request_id, i64::try_from(targets).unwrap(), target_state],
        )
        .unwrap();
}

/// Costs (VM steps) of the first, a middle and the last window of a registration of
/// `total` targets, with `others` other pending requests alongside.
fn gap_window_costs(total: usize, others: usize) -> (u64, u64, u64) {
    let fx = Fixture::new(512 * MIB);
    seed_targets(&fx, "registering-one", "registering", total, "pending");
    for index in 0..others {
        seed_targets(&fx, &format!("other-{index:05}"), "pending", 1, "pending");
    }
    let (first, mut cursor) = gap_window_cost(&fx, "registering-one", None);
    let windows_total = total.div_ceil(256);
    let (mut middle, mut last, mut windows) = (0, 0, 1);
    while cursor.is_some() {
        let (steps, next) = gap_window_cost(&fx, "registering-one", cursor.as_ref());
        windows += 1;
        if windows == windows_total / 2 {
            middle = steps;
        }
        last = steps;
        cursor = next;
    }
    assert_eq!(windows, windows_total, "{total} targets in windows of 256");
    let pending: u64 = fx
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM thread_index_request_targets WHERE state = 'pending' \
             AND request_id = 'registering-one'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
    (first, middle, last)
}

/// `a` and `b` are within a quarter of each other, in both directions.
fn same_cost(what: &str, a: u64, b: u64) {
    assert!(a > 0 && b > 0, "{what}: no cost measured ({a}, {b})");
    assert!(
        a <= b + b / 4 && b <= a + a / 4,
        "{what}: the cost depends on where the window is or how many targets there are \
         ({a} vs {b})"
    );
}

#[test]
fn a_gap_window_costs_the_same_wherever_it_is_and_however_many_targets_there_are() {
    let (small_first, small_middle, _) = gap_window_costs(5_000, 0);
    let (large_first, large_middle, large_last) = gap_window_costs(20_000, 0);
    // A window anywhere in the registration costs what the first one does.
    same_cost("5000: middle vs first", small_middle, small_first);
    same_cost("20000: middle vs first", large_middle, large_first);
    // A window of the same size costs the same whatever the total (the window that
    // ends the scan reads fewer targets, so it is not held to the full-window cost).
    same_cost("first, 5000 vs 20000", small_first, large_first);
    same_cost("middle, 5000 vs 20000", small_middle, large_middle);
    assert!(large_last <= large_first + large_first / 4);
}

#[test]
fn a_gap_window_costs_the_same_whatever_else_is_pending() {
    let (alone_first, alone_middle, _) = gap_window_costs(5_000, 0);
    let (crowded_first, crowded_middle, _) = gap_window_costs(5_000, 3_000);
    same_cost("first, alone vs crowded", alone_first, crowded_first);
    same_cost("middle, alone vs crowded", alone_middle, crowded_middle);
}

#[test]
fn a_gap_window_update_is_a_range_of_the_primary_key_closed_by_the_window() {
    let fx = Fixture::new(512 * MIB);
    seed_targets(&fx, "registering-one", "registering", 600, "pending");
    let plan: String = fx
        .conn()
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            super::requests::GAP_CLOSED_WINDOW_SQL
        ))
        .unwrap()
        .query_map(
            rusqlite::params!["registering-one", "gap", "", "run-000255"],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan.contains("run_id>?") && plan.contains("run_id<?"),
        "the window is not bounded above in the index range: {plan}"
    );
}

#[test]
fn a_gap_window_counts_the_targets_it_examines_not_only_the_ones_it_changes() {
    let fx = Fixture::new(512 * MIB);
    // Every target is closed already: no window changes a row, yet each ends at its limit.
    seed_targets(&fx, "closed", "registering", 600, "gap");
    let mut cursor = None;
    let mut windows = 0;
    loop {
        let batch = super::requests::gap_batch(
            fx.conn(),
            "closed",
            RequestGapReason::CapacityPaused,
            cursor.as_ref(),
            256,
        )
        .unwrap();
        windows += 1;
        cursor = batch.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(windows, 3, "600 examined targets in windows of 256");
}

#[test]
fn a_run_that_lost_its_index_is_a_gap_in_the_result_the_owner_terminalizes() {
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 5);
    // The same terminalization the owner's step does, after the last pending target
    // succeeded: the held targets are re-checked in the transaction that ends the request.
    let settle = |fx: &Fixture, lost: Option<&str>| {
        fx.conn()
            .execute("DELETE FROM thread_index_request_targets", [])
            .unwrap();
        fx.conn()
            .execute("DELETE FROM thread_index_requests", [])
            .unwrap();
        seed_published_request(fx, "old");
        fx.conn()
            .execute(
                "UPDATE thread_index_request_targets SET state = 'succeeded' \
                 WHERE state = 'pending'",
                [],
            )
            .unwrap();
        if let Some(run_id) = lost {
            fx.conn()
                .execute(
                    "UPDATE thread_index_runs SET state = 'deleted', source_present = 0 \
                     WHERE run_id = ?1",
                    [run_id],
                )
                .unwrap();
        }
        super::requests::finalize(fx.conn(), 9 * S).unwrap();
    };
    settle(&fx, None);
    assert_eq!(request_state(&fx, "old"), "completed");
    settle(&fx, Some("run-000"));
    assert_eq!(request_state(&fx, "old"), "completed_with_gaps");
    let gaps = request_rows(&fx, "old")
        .into_iter()
        .filter(|row| row.starts_with("target|run-000|gap|"))
        .count();
    assert_eq!(gaps, 1, "the lost run is a gap, not a success");
}

/// What the retention does to a deleted run: the tombstone, then the purge of its index rows
/// until the row ends `deleted`.
fn lose_index_by_retention(fx: &Fixture, run_id: &str) {
    use crate::repo::thread_index::purge_index_rows;
    fx.conn()
        .execute(
            "INSERT INTO run_tombstones(run_id, thread_id, family_key) VALUES (?1, 't', 'f')",
            [run_id],
        )
        .unwrap();
    for _ in 0..1_000 {
        let progress =
            purge_index_rows(fx.conn(), run_id, PurgeTarget::Tombstoned, 64, 1 << 20).unwrap();
        if !progress.remaining {
            assert_eq!(fx.row(run_id).state, "deleted");
            return;
        }
    }
    panic!("the purge did not settle");
}

#[test]
fn runs_that_lose_their_index_by_retention_or_another_connection_end_as_gaps() {
    // Given: a published request whose targets were indexed when it froze them, with one
    // run still to index so that the request stays pending.
    let mut fx = Fixture::new(512 * MIB);
    indexed_runs(&mut fx, 5);
    fx.save(&verified("run-new", "fresh", 30 * S));
    let submitted = fx
        .control(4 * S)
        .submit_request(&all(), &cli(), 4 * S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("the lease is the request's own");
    };
    assert!(matches!(
        submitted.progress,
        RequestProgress::Pending(ref summary) if summary.target_count == 6
    ));
    // When: one run loses its index through the retention's own purge, another one is
    // removed by a different connection, and the owner finishes the request.
    lose_index_by_retention(&fx, "run-000");
    let other = Connection::open(&fx.config.db_path).unwrap();
    other
        .execute("DELETE FROM thread_index_runs WHERE run_id = 'run-001'", [])
        .unwrap();
    drop(other);
    assert_eq!(fx.drive(&lease, 5 * S), idle());
    // Then: neither is counted as a success, and no new registration was needed.
    let ReindexResult::CompletedWithGaps { summary, .. } =
        terminal(&mut fx, &submitted.request_id, 6 * S)
    else {
        panic!("completed_with_gaps");
    };
    assert_eq!((summary.target_count, summary.succeeded), (6, 4));
    assert_eq!(
        summary.gaps,
        vec![RequestGapCount {
            reason: RequestGapReason::Deleted,
            count: 2
        }]
    );
}

/// Drives the owner step by step until a request that has `new_runs` runs to index is terminal,
/// with one unrelated run losing its index by the retention between every two steps when
/// `unrelated` is set. After every step a request without a pending target must already be
/// terminal: the owner ends it in the step that finishes its last target, in one pass.
fn drive_request_with_retention_changes(unrelated: bool, new_runs: usize) -> ReindexResult {
    let mut fx = Fixture::new(512 * MIB);
    let others = indexed_runs(&mut fx, 8);
    for index in 0..new_runs {
        fx.save(&verified(
            &format!("run-new-{index}"),
            "fresh",
            (100 + index as i64) * S,
        ));
    }
    let request = ReindexRequest {
        since_ns: Some(100 * S),
        ..all()
    };
    let submitted = fx
        .control(4 * S)
        .submit_request(&request, &cli(), 4 * S, HOUR)
        .unwrap();
    let LeaseResult::Acquired(lease) = submitted.lease else {
        panic!("the lease is the request's own");
    };
    assert!(matches!(
        submitted.progress,
        RequestProgress::Pending(ref summary) if summary.target_count == new_runs as u64
    ));
    let pending_targets = |fx: &Fixture| -> u64 {
        fx.conn()
            .query_row(
                "SELECT COUNT(*) FROM thread_index_request_targets \
                 WHERE request_id = ?1 AND state = 'pending'",
                [&submitted.request_id],
                |row| row.get(0),
            )
            .unwrap()
    };
    let mut unrelated_runs = others.iter();
    for _ in 0..1_000 {
        let result = fx.control(5 * S).step(&lease, 5 * S).unwrap();
        if pending_targets(&fx) == 0 {
            assert_ne!(
                request_state(&fx, &submitted.request_id),
                "pending",
                "a request without a pending target is ended by the step that finished it"
            );
        }
        if result != IndexStepResult::Progress {
            assert_eq!(result, idle());
            return terminal(&mut fx, &submitted.request_id, 6 * S);
        }
        if unrelated && let Some(run_id) = unrelated_runs.next() {
            lose_index_by_retention(&fx, run_id);
        }
    }
    panic!("the request did not settle");
}

#[test]
fn unrelated_retention_changes_between_steps_do_not_delay_the_end_of_a_request() {
    // Given/When: the same request driven with and without a retention change of a run
    // that is not one of its targets between every two steps.
    let quiet = drive_request_with_retention_changes(false, 4);
    let busy = drive_request_with_retention_changes(true, 4);
    // Then: it ends in one pass with the same result.
    assert_eq!(busy, quiet);
    let ReindexResult::Completed { summary, .. } = busy else {
        panic!("completed");
    };
    assert_eq!((summary.target_count, summary.succeeded), (4, 4));
}

#[test]
fn creating_and_sweeping_registrations_exclude_each_other() {
    use super::registration;
    let path = std::path::Path::new("/exclusion/db");
    let id = registration::begin_live::<()>(path, || {
        assert!(
            registration::is_locked(),
            "the sweep cannot run between the commit of a registering row and its mark"
        );
        Ok("reindex-x".to_owned())
    })
    .unwrap();
    registration::sweep_dead(path, |live| {
        assert!(registration::is_locked());
        assert_eq!(live, std::slice::from_ref(&id));
    });
    registration::unmark_live(path, &id);
    registration::sweep_dead(path, |live| assert!(live.is_empty()));
}
