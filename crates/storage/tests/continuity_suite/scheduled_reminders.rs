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

const HOUR: i64 = 3_600_000_000_000;

fn series(thread: &str, key: &str, pattern: &str, end: ReminderEnd) -> NewReminderSeries {
    NewReminderSeries {
        project_id: "project".into(),
        thread_id: thread.into(),
        creator: ReminderCreator::Human,
        creation_key: key.into(),
        body: "series body".into(),
        pattern: ReminderPattern::parse(pattern).unwrap(),
        timezone: None,
        host_zone: None,
        end,
    }
}
fn agent_series(thread: &str, key: &str, run: &str, end: ReminderEnd) -> NewReminderSeries {
    NewReminderSeries {
        creator: ReminderCreator::Agent {
            run_id: run.into(),
            role: "Orchestrator".into(),
        },
        ..series(thread, key, "every 1h", end)
    }
}
fn add_series(h: &StorageHandle, s: NewReminderSeries, now: i64) -> Result<Reminder, StorageError> {
    h.create_reminder_series(s, now, h.observe_reminder_archive().unwrap())
}
fn schedule_of(r: &Reminder) -> &ReminderSchedule {
    match &r.series {
        Some(ReminderSeries::Valid(row)) => &row.schedule,
        other => panic!("expected a readable series, got {other:?}"),
    }
}
/// Promote, claim and receive the series' open row at `now`, then ACK. Returns the claim.
fn deliver(h: &StorageHandle, thread: &str, now: i64) -> ReminderClaim {
    h.promote_due_reminders(now, false).unwrap();
    let c = claimed(h, request(thread, 0, "root", now));
    accept(h, &c, now).unwrap().unwrap();
    h.ack_reminder(c.clone(), now).unwrap();
    c
}
fn row_of(db: &Db, id: &str) -> (String, Option<i64>, Option<i64>, i64) {
    db.sql().query_row(
        "SELECT state,covered_end_index,covered_last_due_ns,due_at_ns FROM reminders WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).unwrap()
}

// Given: series registrations that break a rule, or resolve a zone differently
// When: they are registered
// Then: each bad one is rejected with its own code and writes nothing, a valid one saves
//       the zone and its origin, and a retry returns the original even when the host zone changed
#[test]
fn series_registration_rejects_bad_schedules_and_replays_by_the_request() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let reject = |s: NewReminderSeries, code| {
        assert_eq!(
            add_series(&h, s, 0),
            Err(StorageError::ReminderRejected(code))
        );
    };
    reject(
        series("t", "k", "every 1h", ReminderEnd::Count(0)),
        "schedule_no_occurrence",
    );
    reject(
        series("t", "k", "every 1h", ReminderEnd::Count(31)),
        "schedule_too_many_occurrences",
    );
    reject(
        series("t", "k", "every 30d", ReminderEnd::Count(7)),
        "schedule_beyond_horizon",
    );
    reject(
        series("t", "k", "every 1h", ReminderEnd::UntilNs(HOUR - 1)),
        "schedule_no_occurrence",
    );
    reject(
        NewReminderSeries {
            timezone: Some("Mars/Base".into()),
            ..series("t", "k", "Mon 09:00", ReminderEnd::Count(2))
        },
        "invalid_zone",
    );
    reject(
        NewReminderSeries {
            timezone: Some("Asia/Tokyo".into()),
            ..series("t", "k", "every 3h", ReminderEnd::Count(2))
        },
        "zone_not_applicable",
    );
    reject(
        NewReminderSeries {
            body: " ".into(),
            ..series("t", "k", "every 3h", ReminderEnd::Count(2))
        },
        "invalid_body",
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 0);

    let weekly = |key: &str, zone: Option<&str>, host: Option<&str>| NewReminderSeries {
        timezone: zone.map(Into::into),
        host_zone: host.map(Into::into),
        ..series("t", key, "Mon-Fri 09:00", ReminderEnd::Count(3))
    };
    let describe = |r: &Reminder| {
        let z = schedule_of(r).zone().unwrap();
        (z.name(), z.origin)
    };
    use reminder_schedule::ZoneOrigin::*;
    let host = add_series(&h, weekly("host", None, Some("Asia/Tokyo")), 0).unwrap();
    assert_eq!(describe(&host), ("Asia/Tokyo", Host));
    let fallback = add_series(&h, weekly("fallback", None, None), 0).unwrap();
    assert_eq!(describe(&fallback), ("UTC", UtcFallback));
    let explicit = add_series(
        &h,
        weekly("explicit", Some("America/New_York"), Some("Asia/Tokyo")),
        0,
    )
    .unwrap();
    assert_eq!(describe(&explicit), ("America/New_York", Explicit));
    assert_eq!(host.state, ReminderState::Scheduled);
    assert_eq!(host.management_id(), host.id);

    // The retry is answered from the saved registration, not recomputed with a new host zone
    // or a new clock; a different request under the same key conflicts.
    let again = add_series(&h, weekly("host", None, Some("Europe/Paris")), 99 * HOUR).unwrap();
    assert_eq!(again, host);
    assert_eq!(
        add_series(&h, weekly("host", Some("Asia/Tokyo"), None), 0),
        Err(StorageError::ReminderRejected("operation_conflict"))
    );
    assert_eq!(
        add_series(
            &h,
            series("t", "host", "Mon-Fri 09:00", ReminderEnd::Count(4)),
            0
        ),
        Err(StorageError::ReminderRejected("operation_conflict"))
    );
    // A different spelling of the same rule is the same request.
    let spelled = NewReminderSeries {
        pattern: ReminderPattern::parse("0 9 * * 1-5").unwrap(),
        host_zone: Some("Asia/Tokyo".into()),
        ..series("t", "host", "Mon-Fri 09:00", ReminderEnd::Count(3))
    };
    assert_eq!(add_series(&h, spelled, 1).unwrap(), host);
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 3);
}

// Given: one thread with a limit of 8 open reminders
// When: series and one-time reminders are mixed, and a series is delivered from
// Then: a series takes one slot however many occurrences remain and the 9th is refused
#[test]
fn a_series_takes_one_slot_however_many_occurrences_remain() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    for i in 0..4 {
        add_series(
            &h,
            series("t", &format!("h{i}"), "every 1h", ReminderEnd::Count(30)),
            0,
        )
        .unwrap();
    }
    for i in 0..4 {
        add(
            &h,
            new(
                "t",
                &format!("single{i}"),
                REMINDER_MAX_DELAY_NS,
                "text".into(),
            ),
            0,
        )
        .unwrap();
    }
    assert_eq!(
        add_series(
            &h,
            series("t", "ninth", "every 1h", ReminderEnd::Count(2)),
            0
        ),
        Err(StorageError::ReminderRejected("active_limit"))
    );
    let open = "SELECT COUNT(*) FROM reminders WHERE state IN ('scheduled','pending')";
    assert_eq!(db.count(open), 8);
    // Delivering an occurrence replaces the series' open row: its slot is still one.
    deliver(&h, "t", HOUR);
    assert_eq!(db.count(open), 8);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE series_id IS NOT NULL"),
        5
    );
    let counts = Database::open(&db.config)
        .unwrap()
        .reminder_counts(&["t".to_owned()])
        .unwrap();
    assert_eq!(counts["t"].active, 8);
    assert_eq!(
        add(
            &h,
            new("t", "tenth", REMINDER_MIN_DELAY_NS, "text".into()),
            0
        ),
        Err(StorageError::ReminderRejected("active_limit"))
    );
}

// Given: a thread where an agent has two open series
// When: a third is registered by another run, a series is delivered from, and one is cancelled
// Then: the third is refused whichever run asks, delivery does not free a slot, a person
//       is not limited, and cancelling frees one
#[test]
fn an_agent_may_hold_two_open_series_on_a_thread_across_runs() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let a = |key: &str, run: &str| agent_series("t", key, run, ReminderEnd::Count(30));
    let one = add_series(&h, a("one", "run-a"), 0).unwrap();
    add_series(&h, a("two", "run-b"), 0).unwrap();
    let refused = Err(StorageError::ReminderRejected("agent_series_limit"));
    assert_eq!(add_series(&h, a("three", "run-c"), 0), refused);
    deliver(&h, "t", HOUR);
    assert_eq!(add_series(&h, a("three", "run-c"), 0), refused);
    add_series(
        &h,
        series("t", "human", "every 1h", ReminderEnd::Count(30)),
        0,
    )
    .unwrap();
    // Cancelling frees the slot, whichever of its rows is open.
    h.cancel_reminder("project".into(), "t".into(), one.id, false)
        .unwrap();
    add_series(&h, a("three", "run-c"), 6).unwrap();
}

// Given: an agent whose series has delivered once, so a row it created for itself exists
// When: it registers seven more one-time reminders in 24 hours and one more
// Then: the eighth registration is allowed and the ninth refused, so the row the series
//       created itself is not counted as a registration
#[test]
fn rows_a_series_creates_for_itself_are_not_agent_registrations() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    add_series(
        &h,
        agent_series("t", "s", "run-a", ReminderEnd::Count(3)),
        0,
    )
    .unwrap();
    deliver(&h, "t", HOUR);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE creator_kind='agent'"),
        2
    );
    let agent = |key: String| NewReminder {
        creator: ReminderCreator::Agent {
            run_id: "run-b".into(),
            role: "Orchestrator".into(),
        },
        time: ReminderTime::AfterNs(REMINDER_MIN_DELAY_NS),
        ..new("t", &key, 0, "text".into())
    };
    for i in 0..7 {
        let r = add(&h, agent(format!("single{i}")), 10).unwrap();
        h.cancel_reminder("project".into(), "t".into(), r.id, false)
            .unwrap();
    }
    assert_eq!(
        add(&h, agent("ninth".into()), 11),
        Err(StorageError::ReminderRejected("agent_daily_limit"))
    );
}

// Given: a five-occurrence hourly series (1h..5h) and a core that was away
// When: it is received at 3h40m, 4h10m, and 6h, each time after a promotion
// Then: each delivery is one receipt that consumes every elapsed occurrence, the next row
//       appears in the same commit on the original grid, the last delivery ends the series,
//       and the occurrences are never counted twice
#[test]
fn one_delivery_consumes_every_elapsed_occurrence_and_creates_the_next_row() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let first = add_series(&h, series("t", "s", "every 1h", ReminderEnd::Count(5)), 0).unwrap();
    let id = first.id.clone();
    assert_eq!(first.due_at_ns, HOUR);
    // Promotion only moves the row; it creates nothing and decodes nothing.
    assert_eq!(
        h.promote_due_reminders_page(3 * HOUR + 40 * 60_000_000_000, true)
            .unwrap(),
        1
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 1);
    assert_eq!(
        h.promote_due_reminders_page(3 * HOUR + 41 * 60_000_000_000, true)
            .unwrap(),
        0
    );

    let now = 3 * HOUR + 40 * 60_000_000_000;
    let c = claimed(&h, request("t", 0, "root", now));
    accept(&h, &c, now).unwrap().unwrap();
    assert!(
        accept(&h, &c, now).unwrap().is_none(),
        "a repeat adds neither input nor row"
    );
    h.ack_reminder(c, now).unwrap();
    assert_eq!(
        row_of(&db, &id),
        ("delivered".into(), Some(3), Some(3 * HOUR), HOUR)
    );
    let second = format!("{id}-4");
    assert_eq!(row_of(&db, &second).0, "scheduled");
    assert_eq!(row_of(&db, &second).3, 4 * HOUR);
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 2);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 1);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='acked'"),
        1
    );

    deliver(&h, "t", 4 * HOUR + 10 * 60_000_000_000);
    assert_eq!(
        row_of(&db, &second),
        ("delivered".into(), Some(4), Some(4 * HOUR), 4 * HOUR)
    );
    let third = format!("{id}-5");
    assert_eq!(row_of(&db, &third).0, "scheduled");

    deliver(&h, "t", 6 * HOUR);
    assert_eq!(
        row_of(&db, &third),
        ("delivered".into(), Some(5), Some(5 * HOUR), 5 * HOUR)
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders"),
        3,
        "the final delivery creates no row"
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 3);
    assert_eq!(db.count("SELECT COUNT(*) FROM lane_notifications"), 3);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE state IN ('scheduled','pending')"),
        0
    );
    assert_eq!(h.has_undelivered_reminder("t".into()), Ok(false));
    assert!(matches!(
        h.promote_due_reminders_page(100 * HOUR, true),
        Ok(0)
    ));
    // Each occurrence group has its own receipt, so cards cannot overwrite each other.
    let db_read = Database::open(&db.config).unwrap();
    for (row, covered) in [(&id, 3), (&second, 4), (&third, 5)] {
        let delivered = db_read
            .reminder_delivery(&format!("harness-notice:reminder:{row}"))
            .unwrap()
            .unwrap();
        assert_eq!(delivered.id, *row);
        assert_eq!(delivered.management_id(), id);
        let Some(ReminderSeries::Valid(info)) = delivered.series else {
            panic!()
        };
        assert_eq!(info.covered_end_index, Some(covered));
    }
    assert_eq!(
        h.cancel_reminder("project".into(), "t".into(), id.clone(), true),
        Err(StorageError::ReminderRejected("already_delivered"))
    );
    let reread = h.reminder("t".into(), id).unwrap().unwrap();
    assert_eq!(reread.state, ReminderState::Delivered);
}

// Given: five hourly occurrences from 9:00 and a core that returns at 12:40 or at 14:00
// When: the first row was promoted before the stop, or the clock reads earlier than its due time
// Then: 12:40 consumes four and leaves 13:00 next, 14:00 consumes all five and ends, and a
//       rewound clock still consumes exactly the promoted occurrence and never moves back
#[test]
fn recovery_and_a_rewound_clock_consume_at_least_the_promoted_occurrence() {
    for (return_at, covered, next) in [
        (12 * HOUR + 40 * 60_000_000_000, 4, Some(13 * HOUR)),
        (14 * HOUR, 5, None),
        (9 * HOUR - 5, 1, Some(10 * HOUR)),
    ] {
        let db = Db::new();
        let storage = db.open();
        let h = storage.handle();
        db.thread("t");
        let first = add_series(
            &h,
            series("t", "s", "every 1h", ReminderEnd::Count(5)),
            8 * HOUR,
        )
        .unwrap();
        assert_eq!(first.due_at_ns, 9 * HOUR);
        // Promoted at 09:00, then the core stops.
        h.promote_due_reminders_page(9 * HOUR, false).unwrap();
        drop(h);
        drop(storage);
        let storage = db.open();
        let h = storage.handle();
        let c = claimed(&h, request("t", 0, "root", return_at));
        accept(&h, &c, return_at).unwrap().unwrap();
        assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 1);
        let (state, end, last, _) = row_of(&db, &first.id);
        assert_eq!((state.as_str(), end), ("delivered", Some(covered)));
        assert_eq!(last, Some(8 * HOUR + covered * HOUR));
        let open = db.count("SELECT COUNT(*) FROM reminders WHERE state='scheduled'");
        assert_eq!(open, i64::from(next.is_some()));
        if let Some(due) = next {
            assert_eq!(row_of(&db, &format!("{}-{}", first.id, covered + 1)).3, due);
        }
    }
}

// Given: a claimed series row
// When: the receipt faults before it commits, the lease has lapsed, or the receipt commits
//       and the core stops before the ACK
// Then: a faulted or stale receipt leaves no input and no next row; a committed one is
//       repaired by the next claim without adding input or consuming occurrences again
#[test]
fn a_series_receipt_is_all_or_nothing_across_crashes() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let first = add_series(&h, series("t", "s", "every 1h", ReminderEnd::Count(3)), 0).unwrap();
    h.promote_due_reminders_page(HOUR, false).unwrap();
    let c = claimed(&h, request("t", 0, "root", HOUR));
    db.sql().execute_batch("CREATE TRIGGER interrupt_next BEFORE INSERT ON reminders WHEN NEW.series_index=2 BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
    assert!(accept(&h, &c, HOUR).is_err());
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 1);
    assert_eq!(row_of(&db, &first.id).0, "pending");
    db.sql()
        .execute_batch("DROP TRIGGER interrupt_next")
        .unwrap();
    assert!(accept(&h, &c, HOUR + 101).is_err(), "the lease ran out");
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 1);

    let c = claimed(&h, request("t", 0, "root", HOUR + 200));
    accept(&h, &c, HOUR + 200).unwrap().unwrap();
    drop(h);
    drop(storage);
    // Stopped after the receipt and before the ACK.
    let storage = db.open();
    let h = storage.handle();
    assert_eq!(
        db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='pending'"),
        1
    );
    // The next claim repairs the committed receipt (ACK only): no input, no occurrence consumed.
    assert!(matches!(
        h.claim_reminder(request("t", 0, "root", HOUR + 400))
            .unwrap(),
        LaneClaimResult::Empty
    ));
    assert_eq!(
        db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='acked'"),
        1
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 1);
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 2);
    assert_eq!(
        row_of(&db, &first.id),
        ("delivered".into(), Some(1), Some(HOUR), HOUR)
    );
    assert_eq!(row_of(&db, &format!("{}-2", first.id)).0, "scheduled");
    assert_eq!(h.promote_due_reminders_page(HOUR + 500, false).unwrap(), 0);
}

// Given: a series row, claimed
// When: it is cancelled before and after its receipt, by its id or by a later row's id
// Then: cancel-first revokes the claim and ends the series, receipt-first keeps the
//       delivered row and cancels the row it created, a repeat is idempotent, and only a
//       registration id cancels
#[test]
fn cancelling_a_series_ends_it_whichever_commits_first() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let cancel =
        |id: &str, human| h.cancel_reminder("project".into(), "t".into(), id.into(), human);

    let early = add_series(
        &h,
        series("t", "early", "every 1h", ReminderEnd::Count(3)),
        0,
    )
    .unwrap();
    h.promote_due_reminders_page(HOUR, false).unwrap();
    let old = claimed(&h, request("t", 0, "root", HOUR));
    let cancelled = cancel(&early.id, true).unwrap();
    assert_eq!(
        (cancelled.id.as_str(), cancelled.state),
        (early.id.as_str(), ReminderState::Cancelled)
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='obsolete'"),
        1
    );
    assert!(
        accept(&h, &old, HOUR).is_err(),
        "the revoked claim cannot receive"
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 1);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert_eq!(cancel(&early.id, true).unwrap(), cancelled);
    assert_eq!(h.promote_due_reminders_page(100 * HOUR, true).unwrap(), 0);

    let late = add_series(
        &h,
        series("t", "late", "every 1h", ReminderEnd::Count(3)),
        0,
    )
    .unwrap();
    deliver(&h, "t", HOUR + 500);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE state='scheduled'"),
        1
    );
    // A later row is not a registration.
    assert_eq!(
        cancel(&format!("{}-2", late.id), true),
        Err(StorageError::ReminderRejected("unknown_reminder"))
    );
    let stopped = cancel(&late.id, true).unwrap();
    assert_eq!(stopped.id, format!("{}-2", late.id));
    assert_eq!(stopped.state, ReminderState::Cancelled);
    assert_eq!(stopped.management_id(), late.id);
    assert_eq!(row_of(&db, &late.id).0, "delivered");
    assert_eq!(cancel(&late.id, true).unwrap(), stopped);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE state IN ('scheduled','pending')"),
        0
    );
    assert_eq!(h.promote_due_reminders_page(100 * HOUR, true).unwrap(), 0);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 1);

    // Authority follows the registrant, as for a one-time reminder.
    let agent = add_series(
        &h,
        agent_series("t", "agent", "run-a", ReminderEnd::Count(2)),
        0,
    )
    .unwrap();
    let human = add_series(
        &h,
        series("t", "human", "every 1h", ReminderEnd::Count(2)),
        0,
    )
    .unwrap();
    assert_eq!(
        cancel(&human.id, false),
        Err(StorageError::ReminderRejected("unknown_reminder"))
    );
    assert_eq!(
        cancel(&agent.id, true).unwrap().state,
        ReminderState::Cancelled
    );
}

// Given: an agent series whose pending row was altered to another project, to another
//        registrant, or to a row id its series does not produce
// When: the agent cancels the series by its registration id (the first two cases)
// Then: that row and its unread outbox row are left untouched; a row id that does not
//       match its series is listed as unreadable series data
#[test]
fn cancelling_a_series_never_updates_a_row_outside_its_project_or_authority() {
    for case in ["project", "registrant", "row id"] {
        let db = Db::new();
        let storage = db.open();
        let h = storage.handle();
        db.thread("t");
        let first = add_series(
            &h,
            agent_series("t", "agent", "run-a", ReminderEnd::Count(4)),
            0,
        )
        .unwrap();
        deliver(&h, "t", HOUR + 500);
        h.promote_due_reminders_page(2 * HOUR, false).unwrap();
        let next = format!("{}-2", first.id);
        assert_eq!(row_of(&db, &next).0, "pending");
        let sql = db.sql();
        match case {
            "project" => sql.execute("UPDATE reminders SET project_id='other' WHERE id=?1", [&next]),
            "registrant" => sql.execute(
                "UPDATE reminders SET creator_kind='human',creator_run_id=NULL,creator_role=NULL WHERE id=?1",
                [&next],
            ),
            _ => sql.execute("UPDATE reminders SET series_index=7 WHERE id=?1", [&next]),
        }
        .unwrap();
        let target = next.as_str();
        let before = row_of(&db, target);
        let revision = |id: &str| -> i64 {
            sql.query_row("SELECT revision FROM reminders WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        let revision_before = revision(target);

        // The stray row of the "row id" case is not a candidate either: the cancel answers for
        // the delivered first row and leaves it untouched.
        let result = h.cancel_reminder("project".into(), "t".into(), first.id.clone(), false);
        assert_eq!(
            result,
            Err(StorageError::ReminderRejected("already_delivered"))
        );
        assert_eq!(row_of(&db, target), before);
        assert_eq!(revision(target), revision_before);
        assert_eq!(
            db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='obsolete'"),
            0
        );
        assert_eq!(
            db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='pending' AND reminder_id IS NOT NULL"),
            1
        );
        let listed = Database::open(&db.config)
            .unwrap()
            .reminder_page("project", "t", true, None, 50)
            .unwrap();
        if case == "row id" {
            let stray = listed.iter().find(|r| r.id == next).unwrap();
            assert!(matches!(stray.series, Some(ReminderSeries::Invalid { .. })));
        }
    }
}

// Given: a poisoned series row (unreadable rule), a derived row with no first row, a row
//        whose first row is in another thread, and an ordinary reminder, all due together
// When: they are promoted, claimed, listed, and the bad rows are failed before receipt
// Then: only the bad rows fail with invalid_recurrence (no input, no next row), the
//       ordinary reminder is delivered, and the list returns every row, marking only the
//       bad ones, in order, with the same cursor
#[test]
fn unreadable_series_data_fails_only_its_own_row_before_receipt() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    db.thread("u");
    let due = REMINDER_MIN_DELAY_NS;
    let other = add_series(
        &h,
        series("u", "other", "every 1h", ReminderEnd::Count(3)),
        0,
    )
    .unwrap();
    // Cancelled, so a row of another thread can name it without breaking one open row per series.
    h.cancel_reminder("project".into(), "u".into(), other.id.clone(), true)
        .unwrap();
    let sql = db.sql();
    let insert = |id: &str, series: &str, index: i64, recurrence: Option<&str>, at: i64| {
        sql.execute(
            "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,series_id,series_index,recurrence) VALUES(?1,'project','t',0,?5,'poison','human',?1,'{}',?2,?3,?4)",
            rusqlite::params![id, series, index, recurrence, at],
        )
        .unwrap();
    };
    insert(
        "bad-rule",
        "bad-rule",
        1,
        Some(r#"{"pattern":"*/3 * * * *","zone":null,"zone_origin":null,"end":{"count":3}}"#),
        due,
    );
    insert("ghost-2", "ghost", 2, None, due + 1);
    insert("cross-2", &other.id, 2, None, due + 2);
    let good = add(&h, new("t", "good", due + 3, "ordinary".into()), 0).unwrap();

    let page = |active| {
        Database::open(&db.config)
            .unwrap()
            .reminder_page("project", "t", active, None, 50)
            .unwrap()
    };
    let listed = page(true);
    assert_eq!(
        listed.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["bad-rule", "ghost-2", "cross-2", good.id.as_str()]
    );
    assert!(
        listed[..3]
            .iter()
            .all(|r| matches!(r.series, Some(ReminderSeries::Invalid { .. })))
    );
    assert_eq!(listed[0].management_id(), "bad-rule");
    assert_eq!(
        listed[1].management_id(),
        "ghost-2",
        "a stored series id is not trusted"
    );
    assert_eq!(listed[2].management_id(), "cross-2");
    assert!(listed[3].series.is_none());
    let tail = Database::open(&db.config)
        .unwrap()
        .reminder_page("project", "t", true, Some((due + 1, "ghost-2")), 50)
        .unwrap();
    assert_eq!(
        tail.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["cross-2", good.id.as_str()]
    );

    h.promote_due_reminders_page(due + 10, false).unwrap();
    for (n, id) in ["bad-rule", "ghost-2", "cross-2"].into_iter().enumerate() {
        // Each claim starts after the previous lease ran out.
        let at = due + 200 * (n as i64 + 1);
        let c = claimed(&h, request("t", 0, "root", at));
        assert_eq!(c.notifications[0].reminder_id, id);
        let revision = h.reminder("t".into(), id.into()).unwrap().unwrap().revision;
        // Defence in depth: even if a receipt were attempted, it is refused whole.
        assert_eq!(
            accept(&h, &c, at),
            Err(StorageError::ReminderRejected("invalid_recurrence"))
        );
        h.fail_reminder(
            c,
            revision,
            ReminderFailure::InvalidRecurrence,
            at + 1,
            h.observe_reminder_archive().unwrap(),
        )
        .unwrap();
        let failed = h.reminder("t".into(), id.into()).unwrap().unwrap();
        assert_eq!(failed.state, ReminderState::Failed);
        assert_eq!(
            failed.failure_code,
            Some(ReminderFailure::InvalidRecurrence)
        );
    }
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts"), 0);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM lane_notifications WHERE state='obsolete'"),
        3
    );
    let c = claimed(&h, request("t", 0, "root", due + 1000));
    assert_eq!(c.notifications[0].reminder_id, good.id);
    accept(&h, &c, due + 1000).unwrap().unwrap();
    h.ack_reminder(c, due + 1001).unwrap();
    assert_eq!(row_of(&db, &good.id).0, "delivered");
    assert_eq!(
        db.count("SELECT COUNT(*) FROM reminders WHERE series_id IN ('bad-rule','ghost')"),
        2
    );
    let history = page(false);
    assert_eq!(history.len(), 4);
    assert_eq!(
        history
            .iter()
            .filter(|r| r.state == ReminderState::Failed)
            .count(),
        3
    );
    // The other thread's series was not touched by any of it.
    assert_eq!(row_of(&db, &other.id).0, "cancelled");
}

// Given: a later series row whose index column holds text
// When: the thread's reminders are listed
// Then: that row comes back as an unreadable series and the first row is still readable
#[test]
fn a_series_column_of_the_wrong_type_marks_only_that_row() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    let first = add_series(&h, series("t", "s", "every 1h", ReminderEnd::Count(3)), 0).unwrap();
    db.sql().execute("INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,series_id,series_index) VALUES('typed-2','project','t',0,5,'b','human','typed-2','{}','cancelled',?1,'x')", [&first.id]).unwrap();
    let rows = Database::open(&db.config)
        .unwrap()
        .reminder_page("project", "t", false, None, 50)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].series,
        Some(ReminderSeries::Invalid {
            series_id: Some(first.id.clone())
        })
    );
    let open = Database::open(&db.config)
        .unwrap()
        .reminder_page("project", "t", true, None, 50)
        .unwrap();
    assert_eq!(open.len(), 1);
    assert!(matches!(open[0].series, Some(ReminderSeries::Valid(_))));
}

// Given: a reminder that was already pending when the database was at the previous version
// When: the database is upgraded and the reminder is delivered
// Then: it is delivered once with its original outbox payload and receipt id, and nothing
//       about it became a series
#[test]
fn a_reminder_pending_before_the_upgrade_is_delivered_once_unchanged() {
    let db = Db::new();
    let due = REMINDER_MIN_DELAY_NS;
    let (payload, id) = {
        let storage = db.open();
        let h = storage.handle();
        db.thread("t");
        let r = add(&h, new("t", "old", due, "pending before upgrade".into()), 0).unwrap();
        h.promote_due_reminders_page(due, false).unwrap();
        let payload: String = db
            .sql()
            .query_row("SELECT payload FROM lane_notifications", [], |r| r.get(0))
            .unwrap();
        (payload, r.id)
    };
    let conn = db.sql();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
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
        include_str!("../../undo/undo_v107.sql")
    ))
    .unwrap();
    conn.execute_batch(include_str!("../../undo/undo_v106.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../undo/undo_v105.sql"))
        .unwrap();
    conn.execute_batch(include_str!("../../undo/undo_v104.sql"))
        .unwrap();
    conn.pragma_update(None, "user_version", 103).unwrap();
    assert_eq!(
        db.count("SELECT COUNT(*) FROM pragma_table_info('reminders') WHERE name='series_id'"),
        0
    );
    drop(conn);

    let storage = db.open();
    let h = storage.handle();
    assert_eq!(
        db.count("SELECT COUNT(*) FROM pragma_table_info('reminders') WHERE name='series_id'"),
        1
    );
    let c = claimed(&h, request("t", 0, "root", due + 5));
    assert_eq!(c.notifications[0].reminder_id, id);
    accept(&h, &c, due + 5).unwrap().unwrap();
    h.ack_reminder(c, due + 6).unwrap();
    let after: String = db
        .sql()
        .query_row("SELECT payload FROM lane_notifications", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after, payload);
    let delivered = h.reminder("t".into(), id.clone()).unwrap().unwrap();
    assert_eq!(
        (delivered.state, delivered.series),
        (ReminderState::Delivered, None)
    );
    assert_eq!(db.count("SELECT COUNT(*) FROM reminders"), 1);
    assert_eq!(db.count("SELECT COUNT(*) FROM host_input_receipts WHERE prompt_id='harness-notice:reminder:'||?1".replace("?1", &format!("'{id}'")).as_str()), 1);
}

// Given: a one-time reminder, an open series, a series that has run out, and a series
//        whose rule no longer reads
// When: each is read as the template of a re-registration
// Then: a registration of this project and thread gives its first row and whether anything
//       of it is still undelivered; a delivery row of a series, another project or thread,
//       a project the thread has left, and an unknown id give nothing; an unreadable series
//       is refused as invalid_recurrence; and reading changes no row
#[test]
fn a_registration_is_read_for_re_registering_only_inside_its_own_project_and_thread() {
    let db = Db::new();
    let storage = db.open();
    let h = storage.handle();
    db.thread("t");
    db.thread("u");
    let once = add(
        &h,
        new("t", "once", REMINDER_MIN_DELAY_NS, "once body".into()),
        0,
    )
    .unwrap();
    let open = add_series(
        &h,
        series("t", "open", "every 1h", ReminderEnd::Count(3)),
        0,
    )
    .unwrap();
    let ended = add_series(
        &h,
        series("t", "ended", "every 1h", ReminderEnd::Count(1)),
        0,
    )
    .unwrap();
    let read = |project: &str, thread: &str, id: &str| {
        Database::open(&db.config)
            .unwrap()
            .reminder_template(project, thread, id)
    };
    let revisions = |db: &Db| {
        db.sql()
            .prepare("SELECT id,revision FROM reminders ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    let template = read("project", "t", &once.id).unwrap().unwrap();
    assert!(template.active);
    assert_eq!(template.first.body, "once body");
    assert!(template.first.series.is_none());
    let template = read("project", "t", &open.id).unwrap().unwrap();
    assert!(template.active);
    assert_eq!(
        schedule_of(&template.first).pattern().to_string(),
        "every 1h"
    );
    assert_eq!(template.first.body, "series body");

    // Everything fires once: the one-time reminder is done, the ended series has no next
    // row, and the open one has its second.
    for _ in 0..3 {
        deliver(&h, "t", HOUR + 500);
    }
    assert!(!read("project", "t", &once.id).unwrap().unwrap().active);
    let second = format!("{}-2", open.id);
    assert_eq!(row_of(&db, &second).0, "scheduled");
    assert!(read("project", "t", &open.id).unwrap().unwrap().active);
    assert!(!read("project", "t", &ended.id).unwrap().unwrap().active);
    assert_eq!(
        read("project", "t", &second).unwrap(),
        None,
        "a delivery row is not a registration"
    );

    assert_eq!(read("project", "u", &open.id).unwrap(), None);
    assert_eq!(read("other", "t", &open.id).unwrap(), None);
    assert_eq!(read("project", "t", "no-such-id").unwrap(), None);
    let before = revisions(&db);
    // The thread moved to another project: the old registrations are not served to it.
    db.sql()
        .execute("UPDATE reminders SET project_id='old'", [])
        .unwrap();
    for id in [&once.id, &open.id, &ended.id] {
        assert_eq!(read("project", "t", id).unwrap(), None, "{id}");
    }
    db.sql()
        .execute("UPDATE reminders SET project_id='project'", [])
        .unwrap();
    assert_eq!(revisions(&db), before, "reading changes nothing");

    // A later delivery row whose own series data does not read refuses the template too,
    // although the first row is fine.
    deliver(&h, "t", 10 * HOUR);
    let (state, covered, _, _) = row_of(&db, &second);
    assert_eq!(state, "delivered");
    assert!(read("project", "t", &open.id).is_ok());
    db.sql()
        .execute(
            "UPDATE reminders SET covered_end_index='x' WHERE id=?1",
            [&second],
        )
        .unwrap();
    assert_eq!(
        read("project", "t", &open.id),
        Err(StorageError::ReminderRejected("invalid_recurrence"))
    );
    db.sql()
        .execute(
            "UPDATE reminders SET covered_end_index=?2 WHERE id=?1",
            rusqlite::params![&second, covered],
        )
        .unwrap();
    assert!(read("project", "t", &open.id).is_ok());
    db.sql()
        .execute(
            "UPDATE reminders SET recurrence='garbage' WHERE id=?1",
            [&open.id],
        )
        .unwrap();
    assert_eq!(
        read("project", "t", &open.id),
        Err(StorageError::ReminderRejected("invalid_recurrence"))
    );
}
