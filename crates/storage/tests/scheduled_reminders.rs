use storage::lane_delivery::{
    LANE_DELIVERY_PAGE_MAX, LaneClaimRequest, LaneClaimResult, LaneDeliveryOwner,
    LaneDestinationAction,
};
use storage::reminders::*;
use storage::thread_index::*;
use storage::{Database, Storage, StorageConfig, StorageError, StorageHandle};

struct Db {
    _dir: tempfile::TempDir,
    config: StorageConfig,
}
impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("reminder.db"),
            ..Default::default()
        };
        Self { _dir: dir, config }
    }
    fn open(&self) -> Storage {
        Storage::open(self.config.clone()).unwrap()
    }
    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }
    fn thread(&self, thread: &str) {
        self.sql().execute("INSERT INTO threads(thread_id,created_at_ns,updated_at_ns,source) VALUES(?1,0,0,'host')",[thread]).unwrap();
    }
    fn count(&self, sql: &str) -> i64 {
        self.sql().query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

fn new(thread: &str, key: &str, due: i64, body: String) -> NewReminder {
    NewReminder {
        project_id: "project".into(),
        thread_id: thread.into(),
        creator: ReminderCreator::Human,
        creation_key: key.into(),
        time: ReminderTime::Absolute(due),
        body,
    }
}
fn add(h: &StorageHandle, r: NewReminder, now: i64) -> Result<Reminder, StorageError> {
    h.create_reminder(r, now, h.observe_reminder_archive().unwrap())
}
fn request(thread: &str, epoch: u64, root: &str, now: i64) -> LaneClaimRequest {
    LaneClaimRequest {
        destination_thread_id: thread.into(),
        owner: LaneDeliveryOwner {
            root_run_id: root.into(),
            generation: 0,
        },
        expected_destination_epoch: epoch,
        token: format!("claim-{now}"),
        now_ns: now,
        lease_until_ns: now + 100,
        allow_non_waking: false,
    }
}
fn claimed(h: &StorageHandle, req: LaneClaimRequest) -> ReminderClaim {
    let LaneClaimResult::Claimed(c) = h.claim_reminder(req).unwrap() else {
        panic!("expected a reminder claim")
    };
    assert_eq!(c.notifications.len(), 1);
    c
}
fn write(c: &ReminderClaim) -> SnapshotWrite {
    let ref_id = &c.notifications[0].notification_id;
    SnapshotWrite {
        record: storage::RunContextRecord {
            run_id: c.owner.root_run_id.clone(), role: "Orchestrator".into(), name: "root".into(), parent_run_id: None,
            config_json: serde_json::json!({"harness_notice_pending":true,"thread_id":c.destination_thread_id}).to_string(),
            messages_json: r#"[{"role":"user","content":[{"type":"text","text":"scheduled reminder"}]}]"#.into(),
            checkpoints_json: "[]".into(), terminal_phase: "Checkpoint".into(), restorable: true,
            updated_at_ns: 1, host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: None, binding: None,
        status: ProvenanceStatus::Verified { evidence: ProvenanceEvidence::CompletePositionMap },
        map: ProvenanceMap { version: PROVENANCE_FORMAT_VERSION, raw_message_count: 1, checkpoint_count: 0,
            messages: vec![MessageProvenance { raw_index: 0, ordinal: 0,
                blocks: vec![BlockProvenance { block_index: 0, origin: BlockOrigin::HarnessNotice { notification_id: ref_id.clone() }, excluded_reason: None }] }] },
    }
}
fn accept(
    h: &StorageHandle,
    c: &ReminderClaim,
    now: i64,
) -> Result<Option<SnapshotReceipt>, StorageError> {
    h.accept_reminder(
        c.clone(),
        write(c),
        now,
        h.observe_reminder_archive().unwrap(),
    )
}

#[test]
fn reminder_creation_validates_limits_secret_and_idempotency_before_mutation() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let new = |key: &str, due, body| new("t", key, due, body);
    let min = REMINDER_MIN_DELAY_NS;
    let max = REMINDER_MAX_DELAY_NS;
    for (due, body, code) in [
        (min - 1, "text".into(), "deadline_range"),
        (max + 1, "text".into(), "deadline_range"),
        (min, "é".repeat(1024) + "a", "invalid_body"),
        (min, " \t\n".into(), "invalid_body"),
    ] {
        assert_eq!(
            add(&h, new("op", due, body), 0),
            Err(StorageError::ReminderRejected(code))
        );
    }
    let secret = format!("key {}{}", "AKIA", "IOSFODNN7EXAMPLE");
    let err = add(&h, new("op", min, secret.clone()), 0).unwrap_err();
    assert!(matches!(
        err,
        StorageError::SecretDetected {
            entity: "reminder",
            ..
        }
    ));
    assert!(!err.to_string().contains(&secret));
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 0);
    assert_eq!(db.count("SELECT COUNT(*) FROM lane_notifications"), 0);
    let original = add(&h, new("op", max, "é".repeat(1024)), 0).unwrap();
    for i in 1..REMINDER_ACTIVE_LIMIT {
        add(&h, new(&i.to_string(), min, "text".into()), 0).unwrap();
    }
    assert_eq!(
        add(&h, new("last", min, "text".into()), 0),
        Err(StorageError::ReminderRejected("active_limit"))
    );
    assert_eq!(
        add(&h, new("op", max, "é".repeat(1024)), max + 1).unwrap(),
        original
    );
    assert_eq!(
        add(&h, new("op", max - 1, "é".repeat(1024)), max + 1),
        Err(StorageError::ReminderRejected("operation_conflict"))
    );
    assert!(matches!(
        h.cancel_reminder(
            "project".into(),
            "elsewhere".into(),
            original.id.clone(),
            true
        ),
        Err(StorageError::ReminderRejected("unknown_reminder"))
    ));
    let cancelled = h
        .cancel_reminder("project".into(), "t".into(), original.id.clone(), true)
        .unwrap();
    assert_eq!(cancelled.state, ReminderState::Cancelled);
    assert_eq!(
        h.cancel_reminder("project".into(), "t".into(), original.id, true)
            .unwrap(),
        cancelled
    );
}

#[test]
fn reminder_agent_frame_reuses_original_relative_time_and_counts_cancelled_rows() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let agent = |key: &str, run: &str| NewReminder {
        creator: ReminderCreator::Agent {
            run_id: run.into(),
            role: "Orchestrator".into(),
        },
        time: ReminderTime::AfterNs(REMINDER_MIN_DELAY_NS),
        ..new("t", key, 0, "text".into())
    };
    let first = add(&h, agent("op", "old"), 100).unwrap();
    let first = h
        .cancel_reminder("project".into(), "t".into(), first.id, false)
        .unwrap();
    for i in 1..REMINDER_ACTIVE_LIMIT {
        let r = add(&h, agent(&i.to_string(), "old"), 100 + i64::from(i)).unwrap();
        h.cancel_reminder("project".into(), "t".into(), r.id, true)
            .unwrap();
    }
    assert_eq!(add(&h, agent("op", "old"), 200).unwrap(), first);
    assert_eq!(
        add(&h, agent("op", "new"), 100 + REMINDER_DAY_NS - 1),
        Err(StorageError::ReminderRejected("agent_daily_limit"))
    );
    let last = add(&h, agent("op", "new"), 100 + REMINDER_DAY_NS).unwrap();
    assert_eq!(
        last.due_at_ns,
        100 + REMINDER_DAY_NS + REMINDER_MIN_DELAY_NS
    );
}

#[test]
fn reminder_restart_pages_all_overdue_and_preserves_future_rows() {
    let db = Db::new();
    let n = LANE_DELIVERY_PAGE_MAX + 2;
    let due = REMINDER_MIN_DELAY_NS;
    {
        let storage = db.open();
        let h = storage.handle();
        for i in 0..n {
            let t = format!("t{i}");
            db.thread(&t);
            add(&h, new(&t, "op", due, "overdue".into()), 0).unwrap();
            add(&h, new(&t, "future", due + 10_000, "future".into()), 0).unwrap();
        }
    }
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(
        h.promote_due_reminders_page(due + 1, true).unwrap(),
        LANE_DELIVERY_PAGE_MAX
    );
    assert_eq!(h.promote_due_reminders_page(due + 1, true).unwrap(), 2);
    assert_eq!(h.promote_due_reminders_page(due + 1, true).unwrap(), 0);
    for i in 0..n {
        let t = format!("t{i}");
        let root = format!("root{i}");
        let c = claimed(&h, request(&t, 0, &root, due + 1));
        accept(&h, &c, due + 2).unwrap().unwrap();
        h.ack_reminder(c, due + 3).unwrap();
        assert!(matches!(
            h.claim_reminder(request(&t, 0, &root, due + 4)).unwrap(),
            LaneClaimResult::Empty
        ));
    }
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE state='scheduled'"),
        n as i64
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders WHERE state='delivered' AND delay_reason='startup_overdue' AND delivered_at_ns>due_at_ns"),n as i64);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM host_input_receipts"),
        n as i64
    );
}

#[test]
fn reminder_claim_cancel_lease_and_crash_ack_repair_are_atomic() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let due = REMINDER_MIN_DELAY_NS;
    let body = "\u{1}".repeat(REMINDER_BODY_BYTES);
    let _first = add(&h, new("t", "a", due, body.clone()), 0).unwrap();
    let _second = add(&h, new("t", "b", due, body), 0).unwrap();
    db.sql().execute_batch("CREATE TRIGGER interrupt_promotion BEFORE INSERT ON lane_notifications BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    assert!(h.promote_due_reminders_page(due, false).is_err());
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE state='scheduled'"),
        2
    );
    db.sql()
        .execute_batch("DROP TRIGGER interrupt_promotion")
        .unwrap();
    assert_eq!(h.promote_due_reminders_page(due, false).unwrap(), 2);
    let old = claimed(&h, request("t", 0, "root", due));
    let old_id = old.notifications[0].reminder_id.clone();
    drop(h);
    drop(storage);
    let storage = db.open();
    let h = storage.handle();
    assert!(matches!(
        h.claim_reminder(request("t", 0, "root", due + 10)).unwrap(),
        LaneClaimResult::Busy
    ));
    let new_claim = claimed(&h, request("t", 0, "root", due + 101));
    assert_eq!(new_claim.notifications, old.notifications);
    assert!(accept(&h, &old, due + 101).is_err());
    h.cancel_reminder("project".into(), "t".into(), old_id, true)
        .unwrap();
    assert!(accept(&h, &new_claim, due + 102).is_err());
    h.nack_reminder(
        new_claim,
        storage::lane_delivery::LaneDeliveryNack::BindingConflict,
        due + 103,
    )
    .unwrap();
    let accepted = claimed(&h, request("t", 0, "root", due + 104));
    db.sql().execute_batch("CREATE TRIGGER interrupt_receipt BEFORE INSERT ON host_input_receipts BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    assert!(accept(&h, &accepted, due + 105).is_err());
    assert_eq!(db.count("SELECT COUNT(*) FROM run_contexts"), 0);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE state='pending'"),
        1
    );
    db.sql()
        .execute_batch("DROP TRIGGER interrupt_receipt")
        .unwrap();
    assert!(accept(&h, &accepted, due + 106).unwrap().is_some());
    assert!(accept(&h, &accepted, due + 107).unwrap().is_none());
    let id = accepted.notifications[0].reminder_id.clone();
    assert_eq!(
        h.cancel_reminder("project".into(), "t".into(), id.clone(), true),
        Err(StorageError::ReminderRejected("already_delivered"))
    );
    drop(h);
    drop(storage);
    let storage = db.open();
    let h = storage.handle();
    let owner = LaneDeliveryOwner {
        root_run_id: "other".into(),
        generation: 0,
    };
    let epoch = h
        .bind_lane_delivery_destination("t".into(), 0, owner, LaneDestinationAction::Bind)
        .unwrap();
    assert!(matches!(
        h.claim_reminder(request("t", epoch, "other", due + 205))
            .unwrap(),
        LaneClaimResult::Empty
    ));
    assert_eq!(
        db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='acked'"),
        1
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 1);
    assert_eq!(
        h.recovery_reminder("t".into(), "root".into())
            .unwrap()
            .unwrap()
            .id,
        id
    );
    assert!(
        h.recovery_reminder("t".into(), "other".into())
            .unwrap()
            .is_none()
    );
    assert!(!h.has_undelivered_reminder("t".into()).unwrap());
    assert_eq!(
        Database::open(&db.config)
            .unwrap()
            .run_context("root")
            .unwrap()
            .unwrap()
            .host_inputs_json,
        "[]"
    );
}
