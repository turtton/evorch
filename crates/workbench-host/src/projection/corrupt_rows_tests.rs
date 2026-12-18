//! A stored row that does not decode hides only what depends on it: the projection keeps
//! serving every subscription, and the user is told once. The rows are damaged the way an
//! older or foreign writer leaves them, with real SQLite writes, and every wait is for an
//! event the projection itself publishes.

use super::*;
use event_bus::{DiagnosticEvent, DiagnosticSeverity, EventKind, EventReceiver};
use rusqlite::params;
use workbench_protocol::envelope::Surface;

const CODE: &str = event_bus::event::diagnostic_codes::WORKBENCH_MODEL_ROW_SKIPPED;

struct World {
    dir: tempfile::TempDir,
    store: storage::Storage,
    bus: Arc<EventBus>,
    p: Arc<Projection>,
}

fn blob() -> Vec<u8> {
    vec![0xff, 0x00, 0xfe]
}

impl World {
    /// Two healthy threads, each with one saved run, read once.
    fn new() -> Self {
        let (dir, store, bus, runtime) = stored();
        let p = Projection::new(
            runtime,
            &tokio::runtime::Handle::current(),
            Default::default(),
        );
        p.configure(vec![(
            ProjectId::new("project").unwrap(),
            dir.path().to_path_buf(),
        )]);
        let world = Self { dir, store, bus, p };
        let sql = world.sql();
        world.add_thread(&sql, "thread-a", "A", 20);
        world.add_run(&sql, "thread-a", "run-a1", &"run-a1");
        world.add_thread(&sql, "thread-b", "B", 10);
        world.add_run(&sql, "thread-b", "run-b1", &"run-b1");
        drop(sql);
        world.p.refresh().unwrap();
        world
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap()
    }

    fn add_thread(&self, sql: &rusqlite::Connection, id: &str, title: &str, updated: i64) {
        sql.execute(
            "INSERT INTO threads(thread_id,project_id,project_root,title,created_at_ns,\
             updated_at_ns,source) VALUES(?1,'project',?2,?3,0,?4,'host')",
            params![id, self.dir.path().to_string_lossy(), title, updated],
        )
        .unwrap();
    }

    fn add_run(
        &self,
        sql: &rusqlite::Connection,
        thread: &str,
        run: &str,
        name: &dyn rusqlite::ToSql,
    ) {
        sql.execute(
            "INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,\
             terminal_phase,restorable,updated_at_ns) VALUES(?1,'worker',?2,'{}','[]','done',0,0)",
            params![run, name],
        )
        .unwrap();
        sql.execute(
            "INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth) VALUES(?1,?2,?1,0)",
            params![run, thread],
        )
        .unwrap();
    }

    fn models<T>(&self, read: impl FnOnce(&Models) -> T) -> T {
        read(&self.p.state.lock().unwrap().models)
    }
}

/// Reads `sub` until `wanted` accepts an event. The subscription ending, or a resync, is a
/// failure of the test: the whole point is that neither happens.
async fn until(sub: &mut Subscription, wanted: impl Fn(&UiEvent) -> bool) {
    loop {
        let envelope = sub
            .recv()
            .await
            .expect("the subscription ended before the awaited event");
        assert!(
            !matches!(
                envelope.event,
                UiEvent::Projection(ProjectionEvent::ResyncRequired { .. })
            ),
            "the subscription was resynchronized: {:?}",
            envelope.event
        );
        if wanted(&envelope.event) {
            return;
        }
    }
}

fn thread_titled(event: &UiEvent, id: &str, title: &str) -> bool {
    matches!(
        event,
        UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread })
            if thread.id.as_str() == id && thread.title == title
    )
}

/// The skip diagnostics emitted so far. A marker event goes through the bus behind them, so
/// everything emitted before this call has been received when the marker is.
async fn skip_diagnostics(
    receiver: &mut EventReceiver,
    bus: &EventBus,
    marker: &str,
) -> Vec<DiagnosticEvent> {
    let marker = Event::new(LifecycleEvent::BackgroundTaskCompleted {
        task_id: marker.into(),
    });
    let marker_kind = marker.kind.clone();
    bus.emit(marker);
    let mut found = Vec::new();
    loop {
        let event = receiver.recv().await.expect("the bus lagged or closed");
        if event.kind == marker_kind {
            return found;
        }
        if let EventKind::Diagnostic(diagnostic) = event.kind
            && diagnostic.code == CODE
        {
            found.push(diagnostic);
        }
    }
}

fn skipped(kind: &str, count: u32, thread: Option<&str>) -> DiagnosticEvent {
    DiagnosticEvent {
        source: "workbench_projection".into(),
        severity: DiagnosticSeverity::Warning,
        code: CODE.into(),
        detail: format!("kind={kind} count={count}"),
        run_id: None,
        thread_id: thread.map(str::to_owned),
        call_id: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_unpublished_run_leaves_subscriptions_and_siblings_working() {
    // Given: a subscription over healthy threads, and a bus receiver for diagnostics.
    let world = World::new();
    let mut diagnostics = world.bus.subscribe();
    let mut sub = world.p.subscribe_with_snapshot(&all(None)).unwrap();
    let epoch = world.p.instance_epoch();

    // When: one commit adds a run no client has seen, whose name is a BLOB, and renames the
    // sibling thread; the core announces it.
    {
        let mut sql = world.sql();
        let tx = sql.transaction().unwrap();
        world.add_run(&tx, "thread-a", "run-damaged", &blob());
        tx.execute(
            "UPDATE threads SET title = 'renamed' WHERE thread_id = 'thread-b'",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    world.bus.emit(wakeup(0));

    // Then: the same subscription receives the sibling's change, without a resync.
    until(&mut sub, |event| {
        thread_titled(event, "thread-b", "renamed")
    })
    .await;
    assert_eq!(world.p.instance_epoch(), epoch);

    // A subscription started now succeeds, and its models hold everything readable.
    let _fresh = world.p.subscribe_with_snapshot(&all(None)).unwrap();
    world.models(|models| {
        assert!(models.threads.contains_key("thread-a"));
        assert!(models.threads.contains_key("thread-b"));
        assert!(models.runs.contains_key("run-a1"));
        assert!(models.runs.contains_key("run-b1"));
        assert!(!models.runs.contains_key("run-damaged"));
    });

    // The user is told, once, what was left out and where, and nothing of the data.
    let told = skip_diagnostics(&mut diagnostics, &world.bus, "marker-1").await;
    assert_eq!(told, [skipped("run_context", 1, Some("thread-a"))]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skipped_row_is_reported_once_until_it_is_repaired_and_damaged_again() {
    // Given
    let world = World::new();
    let mut diagnostics = world.bus.subscribe();
    let mut completed = world.p.model_refreshes.subscribe();
    {
        let sql = world.sql();
        world.add_run(&sql, "thread-a", "run-damaged", &blob());
    }

    // When: the background refresh meets the row, and so does every refresh after it.
    world.bus.emit(wakeup(0));
    completed.changed().await.unwrap();
    world.p.refresh().unwrap();
    world.p.refresh().unwrap();

    // Then: one report.
    let told = skip_diagnostics(&mut diagnostics, &world.bus, "marker-1").await;
    assert_eq!(told, [skipped("run_context", 1, Some("thread-a"))]);

    // When: the row is gone, a refresh reads a clean database, and another row is damaged.
    {
        let sql = world.sql();
        sql.execute("DELETE FROM thread_runs WHERE run_id = 'run-damaged'", [])
            .unwrap();
        sql.execute("DELETE FROM run_contexts WHERE run_id = 'run-damaged'", [])
            .unwrap();
    }
    world.p.refresh().unwrap();
    assert!(
        skip_diagnostics(&mut diagnostics, &world.bus, "marker-2")
            .await
            .is_empty()
    );
    {
        let sql = world.sql();
        world.add_run(&sql, "thread-a", "run-damaged-again", &blob());
    }
    world.p.refresh().unwrap();

    // Then: the new damage is reported again.
    let told = skip_diagnostics(&mut diagnostics, &world.bus, "marker-3").await;
    assert_eq!(told, [skipped("run_context", 1, Some("thread-a"))]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damage_to_a_published_run_ends_subscriptions_once_and_later_ones_work() {
    // Given: a subscription that has seen run-a1.
    let world = World::new();
    let mut sub = world.p.subscribe_with_snapshot(&all(None)).unwrap();
    let epoch = world.p.instance_epoch().get();

    // When: that run's row is damaged, so the next models no longer hold it.
    world
        .sql()
        .execute(
            "UPDATE run_contexts SET name = ?1 WHERE run_id = 'run-a1'",
            [blob()],
        )
        .unwrap();
    world.bus.emit(wakeup(0));

    // Then: the subscription is told to resynchronize, once.
    resync_terminal(&mut sub).await;
    assert_eq!(world.p.instance_epoch().get(), epoch + 1);

    // A new subscription starts, holds what is readable, and keeps receiving changes while
    // the same row stays damaged.
    let mut again = world.p.subscribe_with_snapshot(&all(None)).unwrap();
    world.models(|models| {
        assert!(models.threads.contains_key("thread-a"));
        assert!(!models.runs.contains_key("run-a1"));
        assert!(models.runs.contains_key("run-b1"));
    });
    world
        .sql()
        .execute(
            "UPDATE threads SET title = 'after' WHERE thread_id = 'thread-b'",
            [],
        )
        .unwrap();
    world.bus.emit(wakeup(1));
    until(&mut again, |event| {
        thread_titled(event, "thread-b", "after")
    })
    .await;
    assert_eq!(world.p.instance_epoch().get(), epoch + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lane_row_that_cannot_be_read_keeps_its_thread_a_lane_without_a_lead() {
    // Given: thread-a is in the lane ledger, with a brief that is not JSON.
    let world = World::new();
    let mut diagnostics = world.bus.subscribe();
    world
        .sql()
        .execute(
            "INSERT INTO lanes (lane_id, thread_id, origin_thread_id, origin_run_id, creation_key, \
             request_hash, scope, policy, management_revision, brief_json, brief_revision, \
             start_seed, created_at_ns, updated_at_ns, last_activity_at_ns) \
             VALUES ('lane', 'thread-a', 'origin', 'origin-run', 'key', 'hash', 'lane', 'detached', \
             1, 'not json', 1, 'seed', 1, 1, 1)",
            [],
        )
        .unwrap();

    // When
    world.p.refresh().unwrap();

    // Then: it is still shown as a lane, the other thread is untouched, and the user is told.
    world.models(|models| {
        let lane = &models.threads["thread-a"].summary;
        assert!(lane.lane);
        assert_eq!(lane.lead_thread, None);
        assert!(!models.threads["thread-b"].summary.lane);
    });
    let told = skip_diagnostics(&mut diagnostics, &world.bus, "marker-1").await;
    assert_eq!(told, [skipped("lane", 1, Some("thread-a"))]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_question_is_left_out_beside_a_readable_one() {
    // Given: two questions of one run; the stored payload of one is a BLOB.
    let world = World::new();
    let mut diagnostics = world.bus.subscribe();
    for nonce in ["ok", "damaged"] {
        world
            .store
            .handle()
            .create_user_question(&event_bus::UserQuestion::new_single(
                nonce,
                "run-a1",
                "run-a1",
                "chat:Worker:thread-a",
                "which?",
                vec!["A".into()],
                true,
            ))
            .unwrap();
    }
    world
        .sql()
        .execute(
            "UPDATE user_questions SET payload = ?1 WHERE id = 'question-damaged-0'",
            [blob()],
        )
        .unwrap();

    // When
    world.p.refresh().unwrap();

    // Then
    world.models(|models| {
        assert!(models.questions.contains_key("question-ok-0"));
        assert!(!models.questions.contains_key("question-damaged-0"));
    });
    let told = skip_diagnostics(&mut diagnostics, &world.bus, "marker-1").await;
    // A row that cannot be read at all is also a pending question nobody can answer.
    assert_eq!(
        told,
        [
            skipped("question", 1, Some("thread-a")),
            skipped("legacy_question_pending", 1, Some("thread-a"))
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_row_read_that_fails_for_another_reason_still_resynchronizes() {
    log_capture::install();
    // Given: a subscription, and a database whose lane table is gone: the read of a thread's
    // lane fails, but not because a value did not decode.
    let world = World::new();
    let mut diagnostics = world.bus.subscribe();
    let mut sub = world.p.subscribe_with_snapshot(&all(None)).unwrap();
    let before = world.p.instance_epoch().get();
    drop_table(&world.dir, "lanes");

    // When
    world.bus.emit(wakeup(0));
    resync_terminal(&mut sub).await;

    // Then: the failure is a failed refresh, not a skipped row.
    let line = log_capture::the_epoch_change(before);
    assert_eq!(line.text("reason"), "RefreshFailed");
    assert_eq!(line.text("error_code"), "StorageUnavailable");
    assert!(
        skip_diagnostics(&mut diagnostics, &world.bus, "marker-1")
            .await
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_root_start_is_counted_and_leaves_a_refused_input_shown() {
    // Given: a refused input of a start only the record of starts attributes to thread-a,
    // beside a damaged record of starts.
    let world = World::new();
    let mut diagnostics = world.bus.subscribe();
    let handle = world.store.handle();
    handle
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::User,
                prompt_id: "sub-1".into(),
                run_id: "run-a2".into(),
                root_run_id: "run-a2".into(),
                text: "words".into(),
                status: storage::HostInputStatus::Accepted,
                reason: None,
                accepted_at_ns: 1,
                status_at_ns: 1,
                evidence_id: None,
            },
        )
        .unwrap();
    handle
        .record_host_chat_submission(
            &storage::HostChatSubmission {
                submission_id: "sub-1".into(),
                fingerprint: "digest".into(),
                run_id: "run-a2".into(),
                provenance_json: serde_json::to_string(&Provenance::human(
                    Surface::Web,
                    workbench_protocol::ids::ClientId::new("web-1").unwrap(),
                ))
                .unwrap(),
                accepted_at_ns: 1,
            },
            None,
        )
        .unwrap();
    handle
        .transition_host_inputs(&[storage::HostInputTransition::new(
            "sub-1",
            storage::HostInputStatus::Dropped,
            Some(storage::INTAKE_UNVERIFIED),
        )])
        .unwrap();
    let sql = world.sql();
    for (run, thread) in [
        (Box::new("run-a2") as Box<dyn rusqlite::ToSql>, "thread-a"),
        (Box::new(blob()), "thread-a"),
    ] {
        sql.execute(
            "INSERT INTO thread_root_starts(run_id,thread_id,intake_generation,created_at_ns) \
             VALUES (?1, ?2, NULL, 1)",
            params![run, thread],
        )
        .unwrap();
    }
    drop(sql);

    // When
    world.p.refresh().unwrap();

    // Then: the record that decodes attributes the input, the damaged one is told once.
    world.models(|models| {
        let receipt = &models.receipts["sub-1"];
        assert_eq!(receipt.thread.as_str(), "thread-a");
        assert!(receipt.not_delivered.is_some());
    });
    let told = skip_diagnostics(&mut diagnostics, &world.bus, "marker-1").await;
    assert_eq!(told, [skipped("thread_runs", 1, None)]);
}
