use super::*;
use event_bus::{Event, EventBus, LifecycleEvent};
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use std::sync::{
    Barrier,
    atomic::{AtomicUsize, Ordering},
};
use workbench_protocol::namespaces::conversation::ComposingPreview;
use workbench_protocol::namespaces::{LifecycleEvent as WireLifecycleEvent, ProjectionEvent};
use workbench_protocol::queries::ReadBody;

struct NoModel;
#[async_trait::async_trait]
impl AgentModel for NoModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "unused".into()
    }
}
fn make(
    handle: &tokio::runtime::Handle,
    capacity: usize,
    limits: SubscriptionLimits,
) -> (Arc<Projection>, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(capacity));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        Arc::new(NoModel),
    );
    (Projection::new(runtime, handle, limits), bus)
}
fn all(after: Option<EventCursor>) -> Subscribe {
    Subscribe {
        scope: SubscriptionScope::All,
        after,
    }
}
fn event(n: u32) -> UiEvent {
    UiEvent::Lifecycle(WireLifecycleEvent::CoreStatusChanged {
        status: workbench_protocol::handshake::CoreStatus {
            tool_sandbox: workbench_protocol::handshake::ToolSandbox::Unavailable,
            state: workbench_protocol::handshake::CoreState::Ready,
            retention_reasons: vec![],
            running: workbench_protocol::handshake::ActivityCounts {
                turns: n,
                ..Default::default()
            },
        },
    })
}

#[tokio::test]
async fn saved_archive_and_pin_reach_existing_subscribers_without_the_sqlite_mirror() {
    use crate::areas::workspace::WorkspaceArea;
    use workbench_protocol::commands::CommandResult;
    use workbench_protocol::namespaces::workspace::{
        FamilyIdentity, SetFamilyArchived, SetFamilyPinned, WorkspaceCommand, WorkspaceQuery,
        WorkspaceReply, WorkspaceResult,
    };

    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("host.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some("p".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    let bus = Arc::new(EventBus::new(64));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(NoModel),
    )
    .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let projection = Projection::new(
        runtime,
        &tokio::runtime::Handle::current(),
        Default::default(),
    );
    let sidebar = workspace_state::SidebarStore::new(dir.path().join("sidebar.json"));
    let mut doc = workspace_state::SidebarDocument::default();
    let project = workspace_state::ProjectId::new("p");
    doc.sidebar
        .add_project(project.clone(), "repo", dir.path())
        .unwrap();
    doc.sidebar.threads.push(workspace_state::ThreadRecord::new(
        workspace_state::ThreadId::new("thread"),
        project,
        "Thread",
    ));
    sidebar.write(&sidebar.lock().unwrap(), &doc).unwrap();
    // No mirror on this area: the view must follow the saved sidebar, even
    // when the async projection never updates the SQLite archive/pin columns.
    let area = WorkspaceArea::with_store(
        sidebar,
        None,
        vec![],
        Some(projection.source("workspace").unwrap()),
        |_| false,
    );
    projection.set_reminder_archive(area.archive_reader());
    projection
        .configure_projects(
            vec![(ProjectId::new("p").unwrap(), dir.path().into())],
            Default::default(),
        )
        .unwrap();
    let mut sub = projection.subscribe_with_snapshot(&all(None)).unwrap();
    let first = sub
        .started
        .initial_page
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find_map(|item| match item {
            SnapshotItem::Thread(thread) => Some(thread.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!first.archived && !first.pinned);
    let mut last_revision = first.revision;
    for (archived, pinned) in [(true, false), (false, true)] {
        let WorkspaceReply::Families(page) = area
            .query(&WorkspaceQuery::ListFamilies(Default::default()))
            .unwrap()
        else {
            panic!("expected the family view");
        };
        let family = &page.items[0];
        let expected_family = FamilyIdentity {
            key: family.key.clone(),
            membership_epoch: family.membership_epoch,
        };
        let command = if archived {
            WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                thread: first.id.clone(),
                archived,
                expected_family,
                expected_revision: family.archive_revision,
            })
        } else {
            WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
                thread: first.id.clone(),
                pinned,
                expected_family,
                expected_revision: family.pin_revision,
            })
        };
        let reply = area
            .command(command, &crate::provenance::local_desktop())
            .unwrap();
        assert!(
            matches!(reply.result.as_deref(), Some(CommandResult::Workspace(WorkspaceResult::Applied(applied))) if applied.changed)
        );
        loop {
            match sub.recv().await.unwrap().event {
                UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => {
                    assert_eq!((thread.archived, thread.pinned), (archived, pinned));
                    assert_ne!(thread.revision, last_revision);
                    last_revision = thread.revision;
                    break;
                }
                UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged { .. }) => {}
                event => panic!("unexpected event: {event:?}"),
            }
        }
    }
    let db = storage::Database::open(&config).unwrap();
    let row = db.thread("thread").unwrap().unwrap();
    assert!(!row.archived && !row.pinned);
    projection.set_reminder_archive(None);
    projection.refresh_models().unwrap();
    let cut = projection.subscribe_with_snapshot(&all(None)).unwrap();
    assert!(cut.started.initial_page.unwrap().items.iter().any(|item|
        matches!(item, SnapshotItem::Thread(thread) if !thread.archived && !thread.pinned && thread.tree.is_none())));
}
// Given: saved sidebar threads: one whose root only the runtime recorded, one whose record
//        names an older root than the stored row, and one whose root only the record names
// When: the thread list is projected
// Then: each names the stored root when there is one, and the record's otherwise
#[tokio::test]
async fn a_listed_thread_names_the_root_the_runtime_recorded() {
    use crate::areas::workspace::WorkspaceArea;

    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("host.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let row = |thread: &str, root: Option<&str>| storage::threads::ThreadUpsert {
        thread_id: thread.into(),
        project_id: Some("p".into()),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        root_run_id: root.map(Into::into),
        ..Default::default()
    };
    // (thread, root the record names, root the runtime stored, root listed)
    let cases = [
        ("unnamed", None, Some("run-1"), "run-1"),
        ("replaced", Some("run-2"), Some("run-3"), "run-3"),
        ("recorded", Some("run-4"), None, "run-4"),
    ];
    let sidebar = workspace_state::SidebarStore::new(dir.path().join("sidebar.json"));
    let mut doc = workspace_state::SidebarDocument::default();
    let project = workspace_state::ProjectId::new("p");
    doc.sidebar
        .add_project(project.clone(), "repo", dir.path())
        .unwrap();
    for (thread, recorded, stored, _) in cases {
        storage
            .handle()
            .upsert_threads_host(&[row(thread, None)])
            .unwrap();
        storage
            .handle()
            .upsert_thread_runtime(&row(thread, stored))
            .unwrap();
        let mut record = workspace_state::ThreadRecord::new(
            workspace_state::ThreadId::new(thread),
            project.clone(),
            thread,
        );
        record.root_run_id = recorded.map(Into::into);
        doc.sidebar.threads.push(record);
    }
    sidebar.write(&sidebar.lock().unwrap(), &doc).unwrap();
    let bus = Arc::new(EventBus::new(64));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(NoModel),
    )
    .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let projection = Projection::new(
        runtime,
        &tokio::runtime::Handle::current(),
        Default::default(),
    );
    let area = WorkspaceArea::with_store(
        sidebar,
        None,
        vec![],
        Some(projection.source("workspace").unwrap()),
        |_| false,
    );
    projection.set_reminder_archive(area.archive_reader());
    projection
        .configure_projects(
            vec![(ProjectId::new("p").unwrap(), dir.path().into())],
            Default::default(),
        )
        .unwrap();
    let sub = projection.subscribe_with_snapshot(&all(None)).unwrap();
    let listed: std::collections::BTreeMap<String, Option<String>> = sub
        .started
        .initial_page
        .unwrap()
        .items
        .into_iter()
        .filter_map(|item| match item {
            SnapshotItem::Thread(thread) => Some((
                thread.id.as_str().to_owned(),
                thread
                    .tree
                    .and_then(|tree| tree.root_run)
                    .map(|run| run.as_str().to_owned()),
            )),
            _ => None,
        })
        .collect();
    for (thread, _, _, expected) in cases {
        assert_eq!(listed[thread].as_deref(), Some(expected), "{thread}");
    }
    projection.set_reminder_archive(None);
}

#[tokio::test]
async fn replay_in_range_repeats_exactly_the_suffix_and_ids_never_recur() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let initial = p.subscribe_with_snapshot(&all(None)).unwrap();
    let after = initial.started.high_water;
    {
        let mut state = p.state.lock().unwrap();
        state.publish(event(1), p.limits);
        state.publish(event(2), p.limits);
    }
    let mut resumed = p.subscribe_with_snapshot(&all(Some(after))).unwrap();
    assert_eq!(resumed.started.high_water, after);
    assert!(resumed.started.initial_page.is_none());
    let first = resumed.recv().await.unwrap();
    let second = resumed.recv().await.unwrap();
    assert_eq!(first.event, event(1));
    assert_eq!(second.event, event(2));
    assert_eq!(first.cursor.sequence.get(), after.sequence.get() + 1);
    assert_eq!(second.cursor.sequence.get(), after.sequence.get() + 2);
    assert_ne!(
        initial.started.subscription_id,
        resumed.started.subscription_id
    );
    p.unsubscribe(&resumed.started.subscription_id);
    assert!(matches!(
        resumed.recv().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::Unsubscribed
        })
    ));
    assert!(resumed.recv().await.is_none());
    let next = p.subscribe_with_snapshot(&all(None)).unwrap();
    assert_ne!(
        next.started.subscription_id,
        resumed.started.subscription_id
    );
}
#[tokio::test]
async fn replay_eviction_epoch_mismatch_and_future_cursor_require_resync() {
    let limits = SubscriptionLimits {
        replay_events: 1,
        ..Default::default()
    };
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, limits);
    let initial = p.subscribe_with_snapshot(&all(None)).unwrap();
    let after = initial.started.high_water;
    {
        let mut s = p.state.lock().unwrap();
        s.publish(event(1), limits);
        s.publish(event(2), limits);
    }
    for (cursor, reason) in [
        (after, ResyncReason::CursorTooOld),
        (
            EventCursor {
                core_epoch: InstanceEpoch(after.core_epoch.get() + 1),
                ..after
            },
            ResyncReason::EpochChanged,
        ),
        (
            EventCursor {
                sequence: Sequence(999),
                ..after
            },
            ResyncReason::CursorTooOld,
        ),
    ] {
        let mut sub = p.subscribe_with_snapshot(&all(Some(cursor))).unwrap();
        assert!(sub.started.snapshot_id.is_some());
        let terminal = sub.recv().await.unwrap();
        assert!(terminal.cursor.sequence > sub.started.high_water.sequence);
        assert_eq!(
            terminal.event,
            UiEvent::Projection(ProjectionEvent::ResyncRequired { reason })
        );
        assert!(sub.recv().await.is_none());
    }
}
#[tokio::test]
async fn a_fixed_epoch_is_the_hello_epoch_and_the_cursor_epoch_and_rejects_the_previous_one() {
    let bus = Arc::new(EventBus::new(64));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        Arc::new(NoModel),
    );
    let predecessor = 0x1234_5678_9abc_u64;
    let successor = predecessor + 1;
    let p = Projection::with_epoch(
        runtime,
        &tokio::runtime::Handle::current(),
        Default::default(),
        Some(successor),
    );
    assert_eq!(p.instance_epoch(), InstanceEpoch(successor));
    let first = p.subscribe_with_snapshot(&all(None)).unwrap();
    assert_eq!(
        first.started.high_water.core_epoch,
        InstanceEpoch(successor)
    );
    // A cursor of the same epoch resumes; the predecessor's cursor, even at a
    // sequence the successor has, is refused with a fresh snapshot.
    let resumed = p
        .subscribe_with_snapshot(&all(Some(first.started.high_water)))
        .unwrap();
    assert!(resumed.started.snapshot_id.is_none());
    let mut refused = p
        .subscribe_with_snapshot(&all(Some(EventCursor {
            core_epoch: InstanceEpoch(predecessor),
            sequence: first.started.high_water.sequence,
        })))
        .unwrap();
    assert!(refused.started.snapshot_id.is_some());
    assert_eq!(
        refused.recv().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::EpochChanged
        })
    );
}
#[tokio::test]
async fn slow_consumer_receives_terminal_resync_for_both_count_and_byte_budgets() {
    for limits in [
        SubscriptionLimits {
            queue_events: 1,
            ..Default::default()
        },
        SubscriptionLimits {
            queue_bytes: 1,
            ..Default::default()
        },
    ] {
        let (p, _) = make(&tokio::runtime::Handle::current(), 64, limits);
        let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
        {
            let mut s = p.state.lock().unwrap();
            s.publish(event(1), limits);
            s.publish(event(2), limits);
        }
        assert_eq!(
            sub.recv().await.unwrap().event,
            UiEvent::Projection(ProjectionEvent::ResyncRequired {
                reason: ResyncReason::SlowSubscriber
            })
        );
        assert!(sub.recv().await.is_none());
    }
}
#[tokio::test]
async fn lag_on_the_host_bus_invalidates_the_epoch_instead_of_silently_continuing() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 1, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    for _ in 0..4 {
        bus.emit(Event::new(LifecycleEvent::BackgroundTaskCompleted {
            task_id: "task".into(),
        }));
    }
    // The current-thread executor cannot run the projection until this await;
    // the broadcast ring has deterministically overflowed already.
    let terminal = sub.recv().await.unwrap();
    assert_eq!(
        terminal.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::EpochChanged
        })
    );
    assert_ne!(
        terminal.cursor.core_epoch,
        sub.started.high_water.core_epoch
    );
}
fn wakeup(n: usize) -> Event {
    Event::new(LifecycleEvent::BackgroundTaskCompleted {
        task_id: n.to_string(),
    })
}

#[tokio::test]
async fn refresh_wakeups_coalesce_a_ready_burst_but_leave_a_bounded_suffix() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 8, Default::default());
    let bus = EventBus::new(MAX_REFRESH_WAKEUPS * 2);
    let mut events = BusInput::new(bus.subscribe());
    for n in 0..=MAX_REFRESH_WAKEUPS {
        bus.emit(wakeup(n));
    }
    let first = events.recv().await;
    let batch = RefreshWakeups::drain(&p, &mut events, first).await;
    assert_eq!(
        batch,
        RefreshWakeups {
            dirty: true,
            ..Default::default()
        }
    );
    // Do not consume the next batch's first event, or wait to fill a partial batch.
    let last = events.recv().await.unwrap();
    assert_eq!(last.kind, wakeup(MAX_REFRESH_WAKEUPS).kind);
    assert_eq!(
        RefreshWakeups::drain(&p, &mut events, Ok(last)).await,
        batch
    );
}

#[tokio::test(start_paused = true)]
async fn refresh_wakeups_coalesce_spaced_bursts_and_keep_the_trailing_dirty() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut completed = p.model_refreshes.subscribe();
    bus.emit(wakeup(0));
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 1);
    // Six separately scheduled bursts used to cause six additional collects.
    for burst in 1..=6 {
        tokio::time::advance(std::time::Duration::from_millis(50)).await;
        for n in 0..8 {
            bus.emit(wakeup(burst * 8 + n));
        }
        tokio::task::yield_now().await;
        assert_eq!(*completed.borrow(), 1);
    }
    tokio::time::advance(std::time::Duration::from_millis(199)).await;
    bus.emit(wakeup(99)); // The last dirty, just before the minimum interval.
    tokio::task::yield_now().await;
    assert_eq!(*completed.borrow(), 1);
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 2);
    tokio::time::advance(MIN_REFRESH_INTERVAL * 2).await;
    tokio::task::yield_now().await;
    assert_eq!(*completed.borrow(), 2); // No periodic collect while clean.
}

#[tokio::test(start_paused = true)]
async fn refresh_interval_starts_at_completion_not_at_collect_start() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut completed = p.model_refreshes.subscribe();
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    let released = Mutex::new(released);
    p.state.lock().unwrap().refresh_hook = Some(Arc::new(move || {
        entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
        released.lock().unwrap().recv().unwrap();
    }));
    bus.emit(wakeup(0));
    entered.await.unwrap();
    tokio::time::advance(MIN_REFRESH_INTERVAL * 10).await;
    bus.emit(wakeup(1)); // A change during collect must not disappear.
    release.send(()).unwrap();
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 1);
    tokio::time::advance(MIN_REFRESH_INTERVAL - std::time::Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(*completed.borrow(), 1);
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 2);
}

#[tokio::test(start_paused = true)]
async fn refresh_cooldown_keeps_draining_fragments_without_lag_or_extra_collects() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 8, Default::default());
    let epoch = p.instance_epoch();
    let mut completed = p.model_refreshes.subscribe();
    let mut drained = p.model_event_batches.subscribe();
    bus.emit(wakeup(0));
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 1);
    drained.borrow_and_update();
    let cooldown_started = tokio::time::Instant::now();
    // Pace batches on receiver progress, not a clock or scheduler guess. The
    // total exceeds the bus capacity while refresh remains in its cooldown.
    for _ in 0..16 {
        for _ in 0..8 {
            bus.emit(Event::new(event_bus::MessageEvent::ReasoningDelta {
                run_id: None,
                delta: "fragment".into(),
            }));
        }
        drained.changed().await.unwrap();
        drained.borrow_and_update();
        assert_eq!(tokio::time::Instant::now(), cooldown_started);
        assert_eq!(p.instance_epoch(), epoch);
        assert_eq!(*completed.borrow(), 1);
    }
    bus.emit(wakeup(1));
    drained.changed().await.unwrap();
    tokio::time::advance(MIN_REFRESH_INTERVAL).await;
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 2);
    assert_eq!(p.instance_epoch(), epoch);
}

#[tokio::test]
async fn refresh_receiver_releases_projection_before_yielding() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 8, Default::default());
    let weak = Arc::downgrade(&p);
    let mut drained = p.model_event_batches.subscribe();
    bus.emit(Event::new(event_bus::MessageEvent::ReasoningDelta {
        run_id: None,
        delta: "fragment".into(),
    }));
    drained.changed().await.unwrap();
    // The receiver signals progress before yielding. Dropping the last client
    // must not require another poll of that receiver to release the runtime.
    drop(p);
    assert!(weak.upgrade().is_none());
}

#[tokio::test(start_paused = true)]
async fn shutdown_with_a_trailing_dirty_does_not_wait_for_the_refresh_timer() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 8, Default::default());
    let weak = Arc::downgrade(&p);
    let mut completed = p.model_refreshes.subscribe();
    bus.emit(wakeup(0));
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 1);
    let mut drained = p.model_event_batches.subscribe();
    let now = tokio::time::Instant::now();
    bus.emit(wakeup(1));
    drained.changed().await.unwrap();
    assert_eq!(*completed.borrow(), 1, "dirty is pending in the cooldown");
    drop(p);
    assert!(weak.upgrade().is_none());
    assert!(completed.changed().await.is_err());
    assert_eq!(tokio::time::Instant::now(), now);
}

fn fragment() -> Event {
    Event::new(event_bus::MessageEvent::ReasoningDelta {
        run_id: None,
        delta: "fragment".into(),
    })
}

// The paused clock advances only while nothing is runnable, so a refresh that waited for a
// timer, even one for "now" off a millisecond boundary, would start later than the command.
#[tokio::test(start_paused = true)]
async fn a_command_refresh_waits_for_no_timer_tick() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut completed = p.model_refreshes.subscribe();
    bus.emit(wakeup(0));
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 1);
    let first_completed = tokio::time::Instant::now();
    tokio::time::advance(std::time::Duration::from_micros(500)).await;
    let commanded = tokio::time::Instant::now();
    let (entered, release) = p.hold_next_refresh();
    p.command_changed_models();
    entered.await.unwrap();
    assert_eq!(tokio::time::Instant::now(), commanded);
    release.send(()).unwrap();
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 2);

    // The ordinary throttle still counts from the last refresh that was no command's.
    let due = first_completed + MIN_REFRESH_INTERVAL;
    bus.emit(wakeup(1));
    tokio::time::advance(due - std::time::Duration::from_millis(1) - tokio::time::Instant::now())
        .await;
    tokio::task::yield_now().await;
    assert_eq!(*completed.borrow(), 2);
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    completed.changed().await.unwrap();
    assert_eq!(*completed.borrow_and_update(), 3);
    assert_eq!(tokio::time::Instant::now(), due);
}

// Commands keep arriving faster than refreshes end. Neither the command nor the other input
// may keep the other one waiting for good; a hang here is caught by the test runner.
#[tokio::test]
async fn a_command_refresh_and_other_input_both_progress_while_commands_keep_arriving() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut read_ahead = p.read_ahead.subscribe();
    let mut processed = p.model_event_batches.subscribe();
    let (entered, first_release) = p.hold_next_refresh();
    p.command_changed_models();
    entered.await.unwrap();
    bus.emit(fragment());
    read_ahead.changed().await.unwrap();
    processed.borrow_and_update();
    p.command_changed_models();
    let (mut entered, mut release) = p.hold_next_refresh();
    first_release.send(()).unwrap();

    let refresh_first = tokio::select! {
        result = &mut entered => { result.unwrap(); true }
        result = processed.changed() => { result.unwrap(); false }
    };
    if refresh_first {
        // Another command is unpublished whenever a refresh ends, until the input is taken.
        loop {
            let (mut next, next_release) = p.hold_next_refresh();
            p.command_changed_models();
            release.send(()).unwrap();
            release = next_release;
            tokio::select! {
                result = &mut next => result.unwrap(),
                result = processed.changed() => { result.unwrap(); break; }
            }
        }
    } else {
        // More input whenever the last was taken, until the next refresh starts.
        loop {
            processed.borrow_and_update();
            bus.emit(fragment());
            tokio::select! {
                result = &mut entered => { result.unwrap(); break; }
                result = processed.changed() => result.unwrap(),
            }
        }
    }
    drop(release);
}

#[tokio::test]
async fn fragments_do_not_hide_a_state_change_or_lag_in_the_same_refresh_batch() {
    use event_bus::MessageEvent;
    let (p, _) = make(&tokio::runtime::Handle::current(), 8, Default::default());
    let bus = EventBus::new(8);
    let mut events = BusInput::new(bus.subscribe());
    let fragments = [
        MessageEvent::MessageDelta {
            run_id: None,
            delta: "draft".into(),
        },
        MessageEvent::ReasoningDelta {
            run_id: None,
            delta: "draft".into(),
        },
        MessageEvent::ToolCallDelta {
            run_id: None,
            index: 0,
            call_id: None,
            tool_name: None,
            arguments_delta: "draft".into(),
        },
    ];
    for fragment in &fragments {
        bus.emit(Event::new(fragment.clone()));
    }
    let first = events.recv().await;
    assert_eq!(
        RefreshWakeups::drain(&p, &mut events, first).await,
        RefreshWakeups::default()
    );
    for fragment in fragments {
        bus.emit(Event::new(fragment));
    }
    bus.emit(wakeup(0));
    let first = events.recv().await;
    assert_eq!(
        RefreshWakeups::drain(&p, &mut events, first).await,
        RefreshWakeups {
            dirty: true,
            ..Default::default()
        }
    );

    // Loss discovered while draining (not just the initial recv) must invalidate cursors.
    let first = Ok(wakeup(1));
    for n in 0..16 {
        bus.emit(wakeup(n));
    }
    assert_eq!(
        RefreshWakeups::drain(&p, &mut events, first).await,
        RefreshWakeups {
            dirty: true,
            lagged: true,
            closed: false,
            ..Default::default()
        }
    );
}

fn stored() -> (
    tempfile::TempDir,
    storage::Storage,
    Arc<EventBus>,
    AgentRuntime,
) {
    let bus = Arc::new(EventBus::new(128));
    let executor = Arc::new(tools::ToolExecutor::new(bus.clone()));
    let (dir, store, runtime) = stored_with_executor(&bus, executor);
    (dir, store, bus, runtime)
}

fn stored_with_executor(
    bus: &Arc<EventBus>,
    executor: Arc<tools::ToolExecutor>,
) -> (tempfile::TempDir, storage::Storage, AgentRuntime) {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("host.db"),
        ..Default::default()
    };
    let store = storage::Storage::open(config.clone()).unwrap();
    let runtime = AgentRuntime::new(bus.clone(), executor, Arc::new(NoModel))
        .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
    (dir, store, runtime)
}

#[tokio::test]
async fn run_details_follow_the_actual_agent_attempt_after_a_model_or_profile_switch() {
    use crate::areas::execution::ExecutionArea;
    use event_bus::{ProviderEvent, RequestPurpose};
    use workbench_protocol::namespaces::execution::{RunDetailsQuery, RunRef, RunScope};

    let (dir, store, bus, runtime) = stored();
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some("project".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    let p = Projection::new(
        runtime.clone(),
        &tokio::runtime::Handle::current(),
        Default::default(),
    );
    p.configure_projects(
        vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let id = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "hello".into(),
            runtime::RunConfig {
                project_root: Some(dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    let target = RunRef {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new(id.to_string()).unwrap(),
    };
    let area = ExecutionArea::with_runtime(runtime).with_projection(p.source("execution").unwrap());
    let get_run = || {
        let q = ExecutionQuery::GetRun(target.clone());
        let QueryReply::Execution(ExecutionReply::Run(run)) =
            area.query(&Query::Execution(q.clone()), &q).unwrap()
        else {
            panic!("expected run detail");
        };
        run
    };
    let started = |request: &str, profile: &str, model: &str, purpose| {
        Event::new(ProviderEvent::RequestStarted {
            request_id: request.into(),
            provider: "generic-provider-kind".into(),
            profile: Some(profile.into()),
            protocol: "openai-chat-completions".into(),
            model: model.into(),
            streaming: true,
            run_id: Some(id.to_string()),
            reasoning_effort: None,
            purpose: Some(purpose),
            cache_input: None,
        })
    };
    assert_eq!(get_run().model.as_deref(), Some("unused"));
    for (request, profile, model, expected) in [
        ("primary", "personal", "alpha", "personal/alpha"),
        ("role-chain", "personal", "beta", "personal/beta"),
        ("provider", "backup", "beta", "backup/beta"),
    ] {
        bus.emit(started(request, profile, model, RequestPurpose::Agent));
        loop {
            let event = sub.recv().await.unwrap().event;
            if matches!(event, UiEvent::Execution(ExecutionEvent::ThreadExecutionChanged { thread, .. })
                if thread == target.thread)
                && get_run().model.as_deref() == Some(expected)
            {
                break;
            }
        }
    }
    p.observe_activity(started(
        "aux",
        "other",
        "ignored",
        RequestPurpose::Compaction,
    ));
    let q = ExecutionQuery::ListRunDetails(RunDetailsQuery {
        thread: target.thread.clone(),
        scope: RunScope::Roots,
        page: PageRequest {
            limit: 20,
            cursor: None,
        },
    });
    let QueryReply::Execution(ExecutionReply::RunDetails(page)) =
        area.query(&Query::Execution(q.clone()), &q).unwrap()
    else {
        panic!("expected a page of run details");
    };
    let [listed] = page.items.as_slice() else {
        panic!("expected one run");
    };
    assert_eq!(listed.model.as_deref(), Some("backup/beta"));
    assert_eq!(listed, get_run().as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_updates_the_projection_and_snapshot_without_invalidating_run_cursors() {
    use crate::areas::execution::ExecutionArea;
    use workbench_protocol::namespaces::execution::{RunDetailsQuery, RunScope};
    use workbench_protocol::queries::ThreadQuery;

    struct HeldRequest {
        resolving: tokio::sync::Notify,
        window: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        complete: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl AgentModel for HeldRequest {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "test-model".into()
        }
        fn catalog_context_window(&self, _: &str) -> Option<u64> {
            let gate = self.window.lock().unwrap().take();
            if let Some(gate) = gate {
                // Stop immediately before the request estimate, with the run
                // already Running. Dropping the sender also frees this worker.
                self.resolving.notify_one();
                let _ = gate.recv();
            }
            Some(12_000)
        }
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            self.complete.notified().await;
            Ok(ChatResponse {
                message: Message {
                    role: providers::Role::Assistant,
                    content: vec![providers::ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage_reported: true,
                usage: providers::Usage {
                    context_tokens: Some(3_000),
                    ..Default::default()
                },
                finish_reason: providers::FinishReason::Stop,
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("context.db"),
        ..Default::default()
    };
    let store = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let (advance, held) = std::sync::mpsc::channel();
    let model = Arc::new(HeldRequest {
        resolving: Default::default(),
        window: Mutex::new(Some(held)),
        complete: Default::default(),
    });
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        model.clone(),
    )
    .with_sequential_run_ids()
    .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
    let historic = runtime.reserve_run_id();
    let projects = vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())];
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some("project".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    let handle = tokio::runtime::Handle::current();
    let p = Projection::new(runtime.clone(), &handle, Default::default());
    p.configure_projects(projects.clone(), Default::default())
        .unwrap();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let run = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "hello".into(),
            runtime::RunConfig {
                project_root: Some(dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    model.resolving.notified().await;
    let id = RunId::new(run.to_string()).unwrap();
    store
        .handle()
        .upsert_run_context(&storage::RunContextRecord {
            run_id: historic.to_string(),
            role: "worker".into(),
            name: "old root".into(),
            parent_run_id: None,
            config_json: r#"{"thread_id":"thread"}"#.into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Done".into(),
            restorable: false,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        })
        .unwrap();

    let thread = ThreadId::new("thread").unwrap();
    let query = |cursor| {
        Query::Execution(ExecutionQuery::ListRuns(ThreadQuery {
            thread: thread.clone(),
            page: PageRequest { limit: 1, cursor },
        }))
    };
    let execution = ExecutionArea::with_runtime(runtime.clone());
    let detail = |cursor| {
        let q = ExecutionQuery::ListRunDetails(RunDetailsQuery {
            thread: thread.clone(),
            scope: RunScope::Roots,
            page: PageRequest { limit: 1, cursor },
        });
        match execution.query(&Query::Execution(q.clone()), &q) {
            Ok(QueryReply::Execution(ExecutionReply::RunDetails(page))) => Ok(page),
            Err(error) => Err(error),
            other => panic!("{other:?}"),
        }
    };
    let runs = |cursor| match p.query(&query(cursor)) {
        Ok(QueryReply::Execution(ExecutionReply::Runs(page))) => Ok(page),
        Err(error) => Err(error),
        other => panic!("{other:?}"),
    };
    let first = runs(None).unwrap();
    let first_detail = detail(None).unwrap();
    assert!(first.items[0].context.is_none());
    assert!(first_detail.items[0].summary.context.is_none());
    let next = first.next_cursor.unwrap();
    let next_detail = first_detail.next_cursor.unwrap();
    assert_eq!(
        detail(Some(next.clone())).unwrap_err().code,
        ErrorCode::Conflict
    );
    advance.send(()).unwrap();
    let changed = loop {
        if let UiEvent::Execution(ExecutionEvent::RunChanged { run }) =
            sub.recv().await.unwrap().event
            && run.id == id
            && run.context.is_some()
        {
            break run;
        }
    };
    let second = runs(Some(next.clone())).unwrap();
    assert_eq!(second.items, [changed]);
    assert_ne!(first.items[0].id, second.items[0].id);
    assert_eq!(first.snapshot_revision, second.snapshot_revision);
    let second_detail = detail(Some(next_detail.clone())).unwrap();
    assert_ne!(
        first_detail.items[0].summary.id,
        second_detail.items[0].summary.id
    );
    assert!(second_detail.items[0].summary.context.is_none());

    model.complete.notify_one();
    assert_eq!(
        runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    assert_eq!(runs(Some(next)).unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(
        detail(Some(next_detail)).unwrap_err().code,
        ErrorCode::Conflict
    );
    let cut_run = |p: &Projection| {
        p.subscribe_with_snapshot(&all(None))
            .unwrap()
            .started
            .initial_page
            .unwrap()
            .items
            .into_iter()
            .find_map(|item| match item {
                SnapshotItem::Run(summary) if summary.id == id => Some(summary),
                _ => None,
            })
            .expect("the run is in the snapshot")
    };
    assert_eq!(
        cut_run(&p).context,
        Some(RunContextUsage {
            used_tokens: 3_000,
            window_tokens: 12_000
        })
    );
    let bus = Arc::new(EventBus::new(64));
    let cold_runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(NoModel),
    )
    .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
    let reconnected = Projection::new(cold_runtime, &handle, Default::default());
    reconnected
        .configure_projects(projects, Default::default())
        .unwrap();
    assert!(cut_run(&reconnected).context.is_none());
}

fn run_summary(phase: RunPhase, kind: Option<RunWaitingKind>) -> RunSummary {
    RunSummary {
        id: RunId::new("run-1").unwrap(),
        thread: ThreadId::new("thread").unwrap(),
        parent_run: None,
        role: RunRole::Worker,
        phase,
        waiting_kind: kind,
        idle_compact_due_at: None,
        automatic_wake_failure: None,
        context: None,
        revision: Revision(7),
    }
}

// Given: a run waiting for a finished turn
// When: its pages are cut and an approval then decides its phase
// Then: a change of the reason, of the context or of the planned compaction time alone leaves the ListRuns cursor valid, a
//       change of phase does not, and the approval takes the reason away
#[test]
fn only_a_change_of_phase_or_membership_invalidates_run_cursors() {
    let idle = run_summary(
        RunPhase::WaitingForUser,
        Some(RunWaitingKind::TurnCompleted),
    );
    let mut asking = idle.clone();
    asking.waiting_kind = Some(RunWaitingKind::BlockingQuestions);
    asking.context = Some(RunContextUsage {
        used_tokens: 1,
        window_tokens: 2,
    });
    asking.revision = Revision(8);
    asking.idle_compact_due_at = Some(workbench_protocol::wire::UnixMillis(1_800_000_240_000));
    assert_eq!(paging_shape(&idle), paging_shape(&asking));
    let running = run_summary(RunPhase::Running, None);
    assert_ne!(paging_shape(&idle), paging_shape(&running));

    let mut approving = asking.clone();
    await_approval(&mut approving);
    assert_eq!(approving.phase, RunPhase::WaitingForApproval);
    assert_eq!(approving.waiting_kind, None);
}

async fn waiting_chat() -> (
    tempfile::TempDir,
    storage::Storage,
    Arc<Projection>,
    RunSummary,
) {
    struct Answers;
    #[async_trait::async_trait]
    impl AgentModel for Answers {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "test-model".into()
        }
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            Ok(ChatResponse {
                message: Message {
                    role: providers::Role::Assistant,
                    content: vec![providers::ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage_reported: true,
                usage: providers::Usage::default(),
                finish_reason: providers::FinishReason::Stop,
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("wait.db"),
        ..Default::default()
    };
    let store = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(Answers),
    )
    .with_sequential_run_ids()
    .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
    let projects = vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())];
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some("project".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    let handle = tokio::runtime::Handle::current();
    let p = Projection::new(runtime.clone(), &handle, Default::default());
    p.configure_projects(projects, Default::default()).unwrap();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let run = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "hello".into(),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                project_root: Some(dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    let id = RunId::new(run.to_string()).unwrap();
    let event = loop {
        if let UiEvent::Execution(ExecutionEvent::RunChanged { run }) =
            sub.recv().await.unwrap().event
            && run.id == id
            && run.phase == RunPhase::WaitingForUser
        {
            break run;
        }
    };
    assert_eq!(event.waiting_kind, Some(RunWaitingKind::TurnCompleted));

    (dir, store, p, event)
}

#[test]
fn snapshot_during_restore_refresh_uses_live_wait_instead_of_saved_checkpoint() {
    // Only drive background actors until the run is waiting. The snapshot and
    // refresh below run on separate threads, without any other refreshes.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (dir, _store, p, live) = rt.block_on(waiting_chat());
    let conn = rusqlite::Connection::open(dir.path().join("wait.db")).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE run_contexts SET terminal_phase='Checkpoint' WHERE run_id=?1",
            [live.id.as_str()]
        )
        .unwrap(),
        1
    );
    // Recreate the boot cut: same database, before the runtime has live runs.
    let bus = Arc::new(EventBus::new(16));
    let empty = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(NoModel),
    );
    let reader = p.runtime.open_storage_reader().unwrap().unwrap();
    let projects = p.state.lock().unwrap().projects.clone();
    let (before, _) =
        queries::collect(&empty, Some(&reader), &projects, &BTreeMap::new(), None).unwrap();
    assert_eq!(before.runs[live.id.as_str()].phase, RunPhase::Failed);
    p.state.lock().unwrap().models = before;

    let (entered, release) = p.hold_next_refresh();
    let refreshing = std::thread::spawn({
        let p = p.clone();
        move || p.refresh_models()
    });
    entered.blocking_recv().unwrap();
    // A cut that cannot include this run still does not wait.
    p.subscribe_with_snapshot(&Subscribe {
        scope: SubscriptionScope::Management,
        after: None,
    })
    .unwrap();
    let mut waits = p.snapshot_waits();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let subscribing = std::thread::spawn({
        let p = p.clone();
        move || tx.send(p.subscribe_with_snapshot(&all(None))).ok()
    });
    // The old implementation returns immediately instead of waiting. Accept
    // either signal so the regression fails on the snapshot, not a timeout.
    let sub = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            tokio::select! {
                result = &mut rx => result,
                _ = waits.changed() => { drop(release); rx.await }
            }
        })
        .unwrap()
        .unwrap();
    refreshing.join().unwrap().unwrap();
    subscribing.join().unwrap();
    let cut = sub
        .started
        .initial_page
        .unwrap()
        .items
        .into_iter()
        .find_map(|item| match item {
            SnapshotItem::Run(run) if run.id == live.id => Some(run),
            _ => None,
        });
    assert_eq!(cut.as_ref(), Some(&live));
    let run = live.id.as_str().parse().unwrap();
    p.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    rt.block_on(p.runtime.wait(run)).unwrap();
}

// Given: a chat run that answers at once and then waits for the next message
// When: the projection is read the three ways a client can (the live event, a query of the
//       run list, a snapshot) and by the execution area's detail, and then the run is stopped
// Then: all four carry the same reason (a finished turn) while it waits, and none once it
//       has stopped
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_turn_reaches_every_view_of_the_run_as_its_wait_reason() {
    use crate::areas::execution::ExecutionArea;
    use workbench_protocol::namespaces::execution::{RunDetailsQuery, RunScope};
    use workbench_protocol::queries::ThreadQuery;

    let (_dir, _store, p, event) = waiting_chat().await;
    let runtime = p.runtime.clone();
    let id = event.id.clone();
    let run = id.as_str().parse().unwrap();

    let thread = ThreadId::new("thread").unwrap();
    let listed = match p
        .query(&Query::Execution(ExecutionQuery::ListRuns(ThreadQuery {
            thread: thread.clone(),
            page: PageRequest {
                limit: 10,
                cursor: None,
            },
        })))
        .unwrap()
    {
        QueryReply::Execution(ExecutionReply::Runs(page)) => page.items,
        other => panic!("{other:?}"),
    };
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0], event);
    let cut = |p: &Projection| {
        p.subscribe_with_snapshot(&all(None))
            .unwrap()
            .started
            .initial_page
            .unwrap()
            .items
            .into_iter()
            .find_map(|item| match item {
                SnapshotItem::Run(summary) if summary.id == id => Some(summary),
                _ => None,
            })
            .expect("the run is in the snapshot")
    };
    assert_eq!(cut(&p), event);
    let execution = ExecutionArea::with_runtime(runtime.clone());
    let detail = || {
        let q = ExecutionQuery::ListRunDetails(RunDetailsQuery {
            thread: thread.clone(),
            scope: RunScope::Roots,
            page: PageRequest {
                limit: 10,
                cursor: None,
            },
        });
        match execution.query(&Query::Execution(q.clone()), &q) {
            Ok(QueryReply::Execution(ExecutionReply::RunDetails(page))) => page.items,
            other => panic!("{other:?}"),
        }
    };
    let details = detail();
    assert_eq!(details.len(), 1);
    assert_eq!(details[0].summary.phase, RunPhase::WaitingForUser);
    assert_eq!(
        details[0].summary.waiting_kind,
        Some(RunWaitingKind::TurnCompleted)
    );

    runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    assert_eq!(
        runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert_eq!(detail()[0].summary.waiting_kind, None);
    assert_eq!(cut(&p).waiting_kind, None);
}

// Given: a chat root that an automatic wake started and whose model call then fails
// When: its pages are read the ways a client can (the live event, the run list, a snapshot and
//       the execution area's detail), and the root is stopped
// Then: all four carry the execution that failed, only on that root, and none once it is stopped
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_automatic_wake_reaches_every_view_of_the_run_until_it_is_stopped() {
    use crate::areas::execution::ExecutionArea;
    use workbench_protocol::namespaces::execution::{RunDetailsQuery, RunScope};
    use workbench_protocol::queries::ThreadQuery;

    struct FailsOnRelease {
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        arrived: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl AgentModel for FailsOnRelease {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "test-model".into()
        }
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            self.arrived.notify_one();
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await.ok();
            }
            Err(RuntimeError::Model {
                reason: "injected failure".into(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("failed-wake.db"),
        ..Default::default()
    };
    let store = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let (release, gate) = tokio::sync::oneshot::channel();
    let model = Arc::new(FailsOnRelease {
        gate: Mutex::new(Some(gate)),
        arrived: tokio::sync::Notify::new(),
    });
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        model.clone(),
    )
    .with_sequential_run_ids()
    .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some("project".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    let handle = tokio::runtime::Handle::current();
    let p = Projection::new(runtime.clone(), &handle, Default::default());
    p.configure_projects(
        vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let run = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "hello".into(),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                project_root: Some(dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    let id = RunId::new(run.to_string()).unwrap();
    // The runtime marks the execution before it can publish its failure; the seam does it
    // while the request is still in flight.
    model.arrived.notified().await;
    runtime.mark_automatic_wake_for_test(run);
    release.send(()).unwrap();
    let event = loop {
        if let UiEvent::Execution(ExecutionEvent::RunChanged { run }) =
            sub.recv().await.unwrap().event
            && run.id == id
            && run.phase == RunPhase::Failed
        {
            break run;
        }
    };
    let shown = runtime
        .automatic_wake_failure(run)
        .and_then(|execution| RunId::new(execution).ok());
    assert!(shown.is_some());
    assert_eq!(event.automatic_wake_failure, shown);

    let thread = ThreadId::new("thread").unwrap();
    let listed = match p
        .query(&Query::Execution(ExecutionQuery::ListRuns(ThreadQuery {
            thread: thread.clone(),
            page: PageRequest {
                limit: 10,
                cursor: None,
            },
        })))
        .unwrap()
    {
        QueryReply::Execution(ExecutionReply::Runs(page)) => page.items,
        other => panic!("{other:?}"),
    };
    assert_eq!(listed, vec![event.clone()]);
    let cut = |p: &Projection| {
        p.subscribe_with_snapshot(&all(None))
            .unwrap()
            .started
            .initial_page
            .unwrap()
            .items
            .into_iter()
            .find_map(|item| match item {
                SnapshotItem::Run(summary) if summary.id == id => Some(summary),
                _ => None,
            })
            .expect("the run is in the snapshot")
    };
    assert_eq!(cut(&p), event);
    let execution = ExecutionArea::with_runtime(runtime.clone());
    let detail = || {
        let q = ExecutionQuery::ListRunDetails(RunDetailsQuery {
            thread: thread.clone(),
            scope: RunScope::Roots,
            page: PageRequest {
                limit: 10,
                cursor: None,
            },
        });
        match execution.query(&Query::Execution(q.clone()), &q) {
            Ok(QueryReply::Execution(ExecutionReply::RunDetails(page))) => page.items,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(detail()[0].summary.automatic_wake_failure, shown);

    runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    assert_eq!(detail()[0].summary.automatic_wake_failure, None);
    assert_eq!(cut(&p).automatic_wake_failure, None);
}

/// Diagnostic only: wall time is reported, never a correctness assertion.
/// 250 threads / 5,000 total runs mirrors the profiling report, without opening
/// the operator's database. Run with --ignored --nocapture in a release build.
#[test]
#[ignore = "synthetic collect measurement"]
fn measure_collect_synthetic() {
    let (dir, _store, _bus, runtime) = stored();
    let mut conn = rusqlite::Connection::open(dir.path().join("host.db")).unwrap();
    let tx = conn.transaction().unwrap();
    for thread in 0..250 {
        let id = format!("thread-{thread}");
        tx.execute(
            "INSERT INTO threads(thread_id,project_id,project_root,title,created_at_ns,updated_at_ns,source)
             VALUES(?1,'project',?2,?1,0,0,'host')",
            rusqlite::params![id, dir.path().to_string_lossy()],
        ).unwrap();
        for run in 0..20 {
            let run_id = format!("run-{thread}-{run}");
            tx.execute(
                "INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns)
                 VALUES(?1,'worker',?1,'{}','[]','done',0,0)",
                [&run_id],
            ).unwrap();
            tx.execute(
                "INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth) VALUES(?1,?2,?1,0)",
                rusqlite::params![run_id, id],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    let projects = [(ProjectId::new("project").unwrap(), dir.path().to_path_buf())];
    let reader = runtime.open_storage_reader().unwrap().unwrap();
    for sample in 0..6 {
        let start = std::time::Instant::now();
        let (models, _skips) = queries::collect(
            &runtime,
            Some(&reader),
            &projects,
            &Default::default(),
            None,
        )
        .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(models.threads.len(), 250);
        assert_eq!(models.runs.len(), 5000);
        println!(
            "collect sample={sample} elapsed_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0
        );
    }
}

#[test]
fn a_change_during_refresh_reaches_the_subscriber_without_an_extra_wakeup() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (dir, store, bus, runtime) = stored();
    let project = ProjectId::new("project").unwrap();
    let title = |value: &str| {
        store
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "thread".into(),
                project_id: Some(project.as_str().into()),
                project_root: Some(dir.path().to_string_lossy().into_owned()),
                title: Some(value.into()),
                ..Default::default()
            }])
            .unwrap();
    };
    title("before");
    let p = Projection::new(runtime, rt.handle(), Default::default());
    p.configure_projects(
        vec![(project.clone(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    assert!(
        sub.started
            .initial_page
            .as_ref()
            .unwrap()
            .items
            .iter()
            .any(|item| matches!(item, SnapshotItem::Thread(thread) if thread.title == "before"))
    );

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    p.state.lock().unwrap().refresh_hook = Some({
        let entered = entered.clone();
        let release = release.clone();
        Arc::new(move || {
            entered.wait();
            release.wait();
        })
    });
    bus.emit(wakeup(0));
    entered.wait(); // The in-flight refresh has already read the "before" state.
    title("after");
    bus.emit(wakeup(1)); // The change's own notification; no subsequent tick or refresh.
    release.wait();

    let changed = rt.block_on(async {
        loop {
            let event = sub.recv().await.expect("open subscription").event;
            match event {
                UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread })
                    if thread.title == "after" =>
                {
                    break thread;
                }
                UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                    panic!("unexpected resync: {reason:?}")
                }
                _ => {}
            }
        }
    });
    assert_eq!(changed.id.as_str(), "thread");
}

#[test]
fn a_project_rename_during_a_snapshot_cut_is_reannounced_after_publication() {
    project_change_during_snapshot_cut(false);
}

#[test]
fn a_project_registration_during_a_snapshot_cut_is_reannounced_after_publication() {
    project_change_during_snapshot_cut(true);
}

fn project_change_during_snapshot_cut(register: bool) {
    // Background actors are not polled until the cut and publication are fixed.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (p, _) = make(rt.handle(), 64, Default::default());
    let project = ProjectId::new("project").unwrap();
    let mut projects = vec![(project, PathBuf::from("/workspace/project"))];
    p.configure_projects(
        projects.clone(),
        BTreeMap::from([("project".into(), "before".into())]),
    )
    .unwrap();
    // The workspace area publishes before the host resynchronizes the project
    // directory. A new subscriber can include this event in its high-water cut.
    p.source("workspace")
        .unwrap()
        .publish(UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(1),
        }))
        .unwrap();
    let announced = p.state.lock().unwrap().cursor();
    let expected = if register {
        projects.push((
            ProjectId::new("new-project").unwrap(),
            PathBuf::from("/workspace/new-project"),
        ));
        BTreeMap::from([
            ("project".to_owned(), "before".to_owned()),
            ("new-project".to_owned(), "registered".to_owned()),
        ])
    } else {
        BTreeMap::from([("project".to_owned(), "renamed".to_owned())])
    };
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    p.state.lock().unwrap().refresh_hook = Some({
        let (entered, release) = (entered.clone(), release.clone());
        Arc::new(move || {
            entered.wait();
            release.wait();
        })
    });
    let configuring = {
        let p = p.clone();
        let names = expected.clone();
        std::thread::spawn(move || p.configure_projects(projects, names))
    };
    entered.wait(); // New models collected, but not published.
    let subscription = p.subscribe_with_snapshot(&all(None));
    release.wait();
    configuring.join().unwrap().unwrap();
    let mut sub = subscription.unwrap();
    assert_eq!(sub.started.high_water, announced);
    let snapshot: BTreeMap<_, _> = sub
        .started
        .initial_page
        .as_ref()
        .unwrap()
        .items
        .iter()
        .filter_map(|item| match item {
            SnapshotItem::Project(project) => {
                Some((project.id.as_str(), project.display_name.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(snapshot, BTreeMap::from([("project", "before")]));
    // A nonterminal marker bounds the receive loop even on the broken version.
    // Unsubscribe would clear queued events, including the notification we need.
    let marker = event(99);
    p.source("lifecycle")
        .unwrap()
        .publish(marker.clone())
        .unwrap();
    let mut reannounced = false;
    while let Some(envelope) = rt.block_on(sub.recv()) {
        if envelope.event == marker {
            break;
        }
        if matches!(
            envelope.event,
            UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged { .. })
        ) {
            assert!(envelope.cursor.sequence > sub.started.high_water.sequence);
            let reply = p
                .query(&Query::Workspace(WorkspaceQuery::ListProjects(
                    Default::default(),
                )))
                .unwrap();
            let QueryReply::Workspace(WorkspaceReply::Projects(page)) = reply else {
                panic!("expected project listing");
            };
            let names: BTreeMap<_, _> = page
                .items
                .into_iter()
                .map(|project| (project.id.as_str().to_owned(), project.display_name))
                .collect();
            assert_eq!(names, expected);
            reannounced = true;
        }
    }
    assert!(
        reannounced,
        "stale snapshot needs a new workspace notification"
    );
    p.unsubscribe(&sub.started.subscription_id);
    let published = p.state.lock().unwrap().cursor();
    p.refresh_models().unwrap();
    assert_eq!(
        p.state.lock().unwrap().cursor(),
        published,
        "unchanged projects do not create a refetch loop"
    );
}

#[test]
fn hello_epoch_and_status_do_not_wait_for_a_refresh() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (p, _) = make(rt.handle(), 64, Default::default());
    p.refresh().unwrap();
    let status = p.cached_status();
    let mut epochs = p.epoch_changes();
    p.invalidate();
    rt.block_on(epochs.changed()).unwrap();
    let epoch = InstanceEpoch(*epochs.borrow_and_update());
    assert_eq!(p.instance_epoch(), epoch);

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    p.state.lock().unwrap().refresh_hook = Some({
        let entered = entered.clone();
        let release = release.clone();
        Arc::new(move || {
            entered.wait();
            release.wait();
        })
    });
    let refreshing = {
        let p = p.clone();
        std::thread::spawn(move || p.refresh())
    };
    entered.wait();
    assert_eq!(p.instance_epoch(), epoch);
    assert_eq!(p.cached_status(), status);
    release.wait();
    refreshing.join().unwrap().unwrap();
}

#[test]
fn collect_has_its_own_reader_and_leaves_history_and_snapshot_cuts_available() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (dir, store, _bus, runtime) = stored();
    let project = ProjectId::new("project").unwrap();
    let projects = vec![(project.clone(), dir.path().to_path_buf())];
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some(project.as_str().into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            title: Some("before".into()),
            ..Default::default()
        }])
        .unwrap();
    let p = Projection::new(runtime.clone(), rt.handle(), Default::default());
    p.configure_projects(projects.clone(), Default::default())
        .unwrap();
    let initial = p.subscribe_with_snapshot(&all(None)).unwrap();
    let snapshot_id = initial.started.snapshot_id.clone().unwrap();
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    p.state.lock().unwrap().refresh_hook = Some({
        let (entered, release) = (entered.clone(), release.clone());
        Arc::new(move || {
            entered.wait();
            release.wait();
        })
    });
    // Hold the shared runtime reader until collect has completed on its own
    // connection. This would deadlock if collect fell back to that reader.
    let refreshing = runtime
        .with_storage_reader(|_| {
            let p = p.clone();
            let refreshing = std::thread::spawn(move || p.refresh_models());
            entered.wait();
            Ok(refreshing)
        })
        .unwrap()
        .unwrap();
    assert!(matches!(
        p.model_refresh.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
    assert!(p.state.try_lock().is_ok());
    let history = p
        .query(&Query::Conversation(
            ConversationQuery::ReadCommittedHistory(
                workbench_protocol::queries::ReadCommittedHistory {
                    thread: ThreadId::new("thread").unwrap(),
                    run: None,
                    direction: Default::default(),
                    page: Default::default(),
                },
            ),
        ))
        .unwrap();
    assert!(
        matches!(history, QueryReply::Conversation(ConversationReply::CommittedHistory(page)) if page.items.is_empty())
    );
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let page = p
        .read_snapshot(&ReadSnapshot {
            snapshot_id,
            page: Default::default(),
        })
        .unwrap();
    assert_eq!(page.high_water, initial.started.high_water);
    // The dedicated connection must not retain a read transaction between
    // queries (or during diff/publish), even after a concurrent write.
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            title: Some("after".into()),
            ..Default::default()
        }])
        .unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("host.db")).unwrap();
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(FULL)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(busy, 0);
    assert_eq!(log, checkpointed);
    let reconfigured = {
        let p = p.clone();
        std::thread::spawn(move || {
            p.configure_projects(
                projects,
                BTreeMap::from([("project".into(), "renamed".into())]),
            )
        })
    };
    release.wait();
    refreshing.join().unwrap().unwrap();
    reconfigured.join().unwrap().unwrap();
    let changed = rt.block_on(sub.recv()).unwrap();
    assert!(changed.cursor.sequence > page.high_water.sequence);
    assert!(
        matches!(changed.event, UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) if thread.title == "after")
    );
    let state = p.state.lock().unwrap();
    assert_eq!(state.models.threads["thread"].summary.title, "after");
    assert_eq!(state.models.projects["project"].display_name, "renamed");
}

#[test]
fn hello_and_lane_reads_do_not_wait_for_a_bodies_advance() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (dir, store, _bus, runtime) = stored();
    let project = ProjectId::new("project").unwrap();
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some(project.as_str().into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            title: Some("title".into()),
            ..Default::default()
        }])
        .unwrap();
    let p = Projection::new(runtime.clone(), rt.handle(), Default::default());
    p.configure_projects(
        vec![(project.clone(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    let status = p.cached_status();
    let epoch = p.instance_epoch();

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    p.body_cursor.lock().unwrap().advance_hook = Some({
        let entered = entered.clone();
        let release = release.clone();
        Arc::new(move || {
            entered.wait();
            release.wait();
        })
    });
    let advancing = {
        let p = p.clone();
        std::thread::spawn(move || p.refresh())
    };
    entered.wait();
    assert_eq!(p.instance_epoch(), epoch);
    assert_eq!(p.cached_status(), status);
    let QueryReply::Workspace(WorkspaceReply::Threads(threads)) = p
        .query(&Query::Workspace(WorkspaceQuery::ListThreads(
            workbench_protocol::queries::ListThreads {
                project,
                page: PageRequest::default(),
            },
        )))
        .unwrap()
    else {
        panic!("expected threads")
    };
    assert_eq!(threads.items.len(), 1);
    assert!(
        runtime
            .with_storage_reader(|db| db.thread("thread"))
            .unwrap()
            .flatten()
            .is_some()
    );
    release.wait();
    advancing.join().unwrap().unwrap();
}

#[test]
fn update_during_snapshot_cannot_cross_registration_or_high_water() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (p, _) = make(rt.handle(), 64, Default::default());
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    p.state.lock().unwrap().snapshot_hook = Some({
        let entered = entered.clone();
        let release = release.clone();
        Arc::new(move || {
            entered.wait();
            release.wait();
        })
    });
    let snap = {
        let p = p.clone();
        std::thread::spawn(move || p.subscribe_with_snapshot(&all(None)).unwrap())
    };
    entered.wait();
    let updating = Arc::new(Barrier::new(2));
    let update = {
        let p = p.clone();
        let updating = updating.clone();
        std::thread::spawn(move || {
            updating.wait();
            p.state.lock().unwrap().publish(event(1), p.limits);
        })
    };
    updating.wait();
    release.wait();
    let mut sub = snap.join().unwrap();
    update.join().unwrap();
    let change = rt.block_on(sub.recv()).unwrap();
    assert_eq!(change.event, event(1));
    assert_eq!(
        change.cursor.sequence.get(),
        sub.started.high_water.sequence.get() + 1
    );
    assert!(
        sub.started.initial_page.as_ref().unwrap().items.iter().any(
            |item| matches!(item, SnapshotItem::CoreStatus(status) if status.running.turns == 0)
        )
    );
}

#[tokio::test]
async fn reading_snapshot_pages_does_not_refresh_models_and_invalidation_still_rejects_them() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let refreshes = Arc::new(AtomicUsize::new(0));
    p.state.lock().unwrap().refresh_hook = Some({
        let refreshes = refreshes.clone();
        Arc::new(move || {
            refreshes.fetch_add(1, Ordering::Relaxed);
        })
    });
    let initial = p.subscribe_with_snapshot(&all(None)).unwrap();
    let snapshot_id = initial.started.snapshot_id.unwrap();
    assert_eq!(refreshes.load(Ordering::Relaxed), 1);

    // Make this a genuine multi-page frozen cut without involving storage data.
    {
        let mut state = p.state.lock().unwrap();
        let status = state.models.status();
        let snapshot = state
            .snapshots
            .iter_mut()
            .find(|snapshot| snapshot.id == snapshot_id)
            .unwrap();
        snapshot.items = vec![
            SnapshotItem::CoreStatus(status);
            workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize * 2 + 1
        ];
    }
    p.state.lock().unwrap().refresh_hook = Some({
        let refreshes = refreshes.clone();
        Arc::new(move || {
            refreshes.fetch_add(1, Ordering::Relaxed);
        })
    });

    let first = p
        .read_snapshot(&ReadSnapshot {
            snapshot_id: snapshot_id.clone(),
            page: PageRequest {
                cursor: None,
                limit: workbench_protocol::limits::DEFAULT_PAGE_SIZE,
            },
        })
        .unwrap();
    assert_eq!(
        first.page.items.len(),
        workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize
    );
    let second = p
        .read_snapshot(&ReadSnapshot {
            snapshot_id: snapshot_id.clone(),
            page: PageRequest {
                cursor: first.page.next_cursor.clone(),
                limit: workbench_protocol::limits::DEFAULT_PAGE_SIZE,
            },
        })
        .unwrap();
    assert_eq!(
        second.page.items.len(),
        workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize
    );
    let third_cursor = second.page.next_cursor.clone().unwrap();
    assert_eq!(refreshes.load(Ordering::Relaxed), 1);

    // Explicit invalidation between pages still removes the frozen cut, so
    // the next page requires a resync without collecting the models.
    p.invalidate();
    let error = p
        .read_snapshot(&ReadSnapshot {
            snapshot_id,
            page: PageRequest {
                cursor: Some(third_cursor),
                limit: workbench_protocol::limits::DEFAULT_PAGE_SIZE,
            },
        })
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ResyncRequired);
    assert_eq!(refreshes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn replay_byte_eviction_and_shutdown_have_observable_terminal_events() {
    let (p, _) = make(
        &tokio::runtime::Handle::current(),
        64,
        SubscriptionLimits {
            replay_bytes: 1,
            ..Default::default()
        },
    );
    let mut active = p.subscribe_with_snapshot(&all(None)).unwrap();
    let after = active.started.high_water;
    p.state.lock().unwrap().publish(event(1), p.limits);
    assert_eq!(active.recv().await.unwrap().event, event(1));
    let mut stale = p.subscribe_with_snapshot(&all(Some(after))).unwrap();
    assert!(matches!(
        stale.recv().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld
        })
    ));
    drop(p);
    let closed = active.recv().await.unwrap();
    assert!(closed.cursor.sequence > after.sequence);
    assert_eq!(
        closed.event,
        UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::CoreShuttingDown
        })
    );
    assert!(active.recv().await.is_none());
}

#[test]
fn page_budget_counts_json_escaping_as_well_as_items() {
    let pager = Pager::default();
    let values = vec!["\\".repeat(100_000); 10];
    let mut page = PageRequest {
        limit: 200,
        cursor: None,
    };
    let mut seen = 0;
    loop {
        let result = pager.page("escaped", &values, &page, Revision(1)).unwrap();
        assert!(!result.items.is_empty());
        assert!(
            serde_json::to_vec(&result).unwrap().len()
                < workbench_protocol::limits::DEFAULT_FRAME_BYTES as usize
        );
        seen += result.items.len();
        page.cursor = result.next_cursor;
        if page.cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, values.len());
    let first = pager
        .page(
            "shrunk",
            &[1, 2, 3],
            &PageRequest {
                limit: 2,
                cursor: None,
            },
            Revision(1),
        )
        .unwrap();
    assert_eq!(
        pager
            .page(
                "shrunk",
                &[1],
                &PageRequest {
                    limit: 2,
                    cursor: first.next_cursor
                },
                Revision(1)
            )
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}

#[test]
fn control_rich_question_preview_fits_the_wire_budget_without_breaking_utf8() {
    let preview = queries::text(&"\0".repeat(256 * 1024), 256 * 1024);
    assert!(!preview.is_empty());
    assert!(serde_json::to_vec(&preview).unwrap().len() <= 512 * 1024);
    assert_eq!(queries::text("日本語\nformat?", 1024), "日本語\nformat?");
}

#[test]
fn client_view_text_keeps_secret_shaped_words_but_is_still_cut() {
    // Synthetic test value assembled at run time; no credential is loaded.
    let secret = format!("sk-{}", "a".repeat(32));
    let shown = queries::text(&format!("run {secret} now"), 1024);
    assert_eq!(shown, format!("run {secret} now"));
    let cut = queries::text(&format!("run {secret} now"), 8);
    assert_eq!(cut, "run sk-a");
}

// The display-only text carries the original, while the strings that leave the
// owner's display (browser title, CLI stderr, a link target, an answer sent back)
// are masked by the same cut.
#[test]
fn protected_text_masks_what_display_text_keeps() {
    let secret = format!("sk-{}", "a".repeat(32));
    let word = format!("run {secret} now");
    assert!(queries::text(&word, 1024).contains(&secret));
    let protected = queries::protected_text(&word, 1024);
    assert!(!protected.contains(&secret));
    assert!(protected.contains("[REDACTED:openai-style-key]"));
    assert!(queries::protected_text("日本語", 4).len() <= 4);
}

// Committed history is masked, live tool activity is shown as written; both go
// through the same body registry.
#[test]
fn committed_history_bodies_are_masked_and_live_activity_bodies_are_not() {
    let bodies = queries::Bodies::default();
    let thread = ThreadId::new("thread").unwrap();
    let run = RunId::new("run").unwrap();
    let secret = format!("sk-{}", "a".repeat(32));
    let word = format!("see [link](https://x.test/?k={secret})");
    for (protect, expected) in [(true, false), (false, true)] {
        let MessageContent::Inline { text } = bodies.content(&thread, &run, &word, false, protect)
        else {
            panic!("a short body stays inline")
        };
        assert_eq!(text.contains(&secret), expected, "{text}");
    }
}

#[test]
fn an_approval_view_masks_its_summary_and_tool_name_for_the_cli_diagnostics() {
    let (_rt, _dir, _store, p, _now, bus) = activity_fixture();
    let _ = &p;
    let secret = format!("sk-{}", "a".repeat(32));
    let registry = sandbox::approval::ApprovalRegistry::for_bus(&bus);
    let pending = registry
        .register(
            sandbox::approval::ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "run",
                thread_id: Some("thread"),
                tool_name: &format!("mcp__{secret}"),
                call_id: "call",
                input: Some(serde_json::json!({"credential": secret})),
            },
            std::time::Duration::from_secs(3600),
        )
        .unwrap();
    let snapshot = registry.get(pending.id()).unwrap();
    assert!(
        snapshot.summary.contains(&secret),
        "the registry holds the original"
    );
    let view = queries::approval_view(&snapshot).unwrap();
    assert!(!view.summary.contains(&secret));
    assert!(!view.tool_name.contains(&secret));
    assert!(view.summary.contains("[REDACTED"));
}

#[tokio::test(start_paused = true)]
async fn snapshot_age_and_epoch_expiry_require_resync_without_wall_clock_waits() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let q = ReadSnapshot {
        snapshot_id: sub.started.snapshot_id.unwrap(),
        page: PageRequest::default(),
    };
    tokio::time::advance(SNAPSHOT_TTL - std::time::Duration::from_nanos(1)).await;
    assert_eq!(
        p.read_snapshot(&q).unwrap().high_water,
        sub.started.high_water
    );
    tokio::time::advance(std::time::Duration::from_nanos(1)).await;
    assert_eq!(
        p.read_snapshot(&q).unwrap_err().code,
        ErrorCode::ResyncRequired
    );
    let next = p.subscribe_with_snapshot(&all(None)).unwrap();
    let q = ReadSnapshot {
        snapshot_id: next.started.snapshot_id.unwrap(),
        page: PageRequest::default(),
    };
    p.state
        .lock()
        .unwrap()
        .invalidate(&InvalidateReason::Explicit, p.limits);
    assert_eq!(
        p.read_snapshot(&q).unwrap_err().code,
        ErrorCode::ResyncRequired
    );
}

#[test]
fn backward_pages_respect_encoded_byte_and_item_limits_without_gaps() {
    let pager = Pager::default();
    let values: Vec<_> = (0..201)
        .map(|i| format!("{i}:{}", "\0".repeat(8192)))
        .collect();
    let mut request = PageRequest {
        limit: 200,
        cursor: None,
    };
    let mut pages = vec![];
    loop {
        let page = pager
            .page_backward("backward-budget", &values, &request, Revision(7))
            .unwrap();
        assert!(!page.items.is_empty());
        assert!(page.items.len() <= 200);
        assert!(serde_json::to_vec(&page).unwrap().len() <= queries::PAGE_BYTES);
        request.cursor = page.next_cursor;
        pages.push(page.items);
        if request.cursor.is_none() {
            break;
        }
    }
    let all: Vec<_> = pages.into_iter().rev().flatten().collect();
    assert_eq!(all, values);
    let empty = pager
        .page_backward::<String>("empty", &[], &PageRequest::default(), Revision(1))
        .unwrap();
    assert!(empty.items.is_empty());
    assert!(empty.next_cursor.is_none());
}

#[tokio::test]
async fn an_area_source_publishes_only_its_own_namespace_through_the_one_boundary() {
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let mut subscriber = p.subscribe_with_snapshot(&all(None)).unwrap();
    let after = subscriber.started.high_water;

    // The projection's own control channel and names that are no namespace
    // have no source.
    for refused in ["projection", "no_such_namespace"] {
        assert_eq!(
            p.source(refused).err().map(|e| e.code),
            Some(ErrorCode::InvalidRequest),
            "{refused}"
        );
    }

    // An event of another namespace is refused and never published.
    let workspace = p.source("workspace").unwrap();
    assert_eq!(
        workspace.publish(event(1)).unwrap_err().code,
        ErrorCode::InvalidRequest
    );

    // An event of its own namespace gets the next cursor and reaches the
    // subscriber like any other event.
    let lifecycle = p.source("lifecycle").unwrap();
    lifecycle.publish(event(2)).unwrap();
    let delivered = subscriber.recv().await.unwrap();
    assert_eq!(delivered.event, event(2));
    assert_eq!(delivered.cursor.sequence.get(), after.sequence.get() + 1);

    // A source keeps nothing alive: once the projection is gone it reports so.
    drop(subscriber);
    drop(p);
    assert_eq!(
        lifecycle.publish(event(3)).unwrap_err().code,
        ErrorCode::Draining
    );
}

// Activity fixtures stamp both event clocks and inject a manual monotonic "now".
fn activity_fixture() -> (
    tokio::runtime::Runtime,
    tempfile::TempDir,
    storage::Storage,
    Arc<Projection>,
    Arc<std::sync::atomic::AtomicU64>,
    Arc<EventBus>,
) {
    activity_fixture_with_limits(Default::default())
}

fn activity_fixture_with_limits(
    limits: SubscriptionLimits,
) -> (
    tokio::runtime::Runtime,
    tempfile::TempDir,
    storage::Storage,
    Arc<Projection>,
    Arc<std::sync::atomic::AtomicU64>,
    Arc<EventBus>,
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (dir, store, bus, runtime) = stored();
    seed_run_models(
        &store,
        dir.path(),
        [("thread", "run"), ("other-thread", "other-run")],
    );
    let now = Arc::new(std::sync::atomic::AtomicU64::new(2000));
    let clock = now.clone();
    let p = Projection::with_activity_clock(
        runtime,
        rt.handle(),
        limits,
        None,
        Arc::new(move || std::time::Duration::from_millis(clock.load(Ordering::Relaxed))),
        BackgroundPhase::Running,
    );
    p.configure_projects(
        vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    (rt, dir, store, p, now, bus)
}
fn seed_run_models(
    store: &storage::Storage,
    project_root: &std::path::Path,
    runs: impl IntoIterator<Item = (&'static str, &'static str)>,
) {
    for (thread, run) in runs {
        store
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: thread.into(),
                project_id: Some("project".into()),
                project_root: Some(project_root.to_string_lossy().into_owned()),
                root_run_id: Some(run.into()),
                ..Default::default()
            }])
            .unwrap();
        store
            .handle()
            .upsert_run_context(&storage::RunContextRecord {
                run_id: run.into(),
                role: "worker".into(),
                name: "activity".into(),
                parent_run_id: None,
                config_json: "{}".into(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "running".into(),
                restorable: false,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
    }
}
fn activity_start(call: &str, name: &str, input: serde_json::Value) -> Event {
    activity_at(
        event_bus::ToolEvent::ToolStarted {
            run_id: Some("run".into()),
            call_id: call.into(),
            parent_call_id: Some("parent".into()),
            tool_name: name.into(),
            input: Some(input),
        },
        1000,
    )
}
fn activity_at(kind: impl Into<EventKind>, millis: u64) -> Event {
    let mut event = Event::new(kind);
    event.meta.monotonic = std::time::Duration::from_millis(millis);
    event.meta.wall_clock = std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis);
    event
}
fn activity_done(call: &str, millis: u64, failed: bool) -> Event {
    activity_at(
        event_bus::ToolEvent::ToolCompleted {
            run_id: Some("run".into()),
            call_id: call.into(),
            parent_call_id: Some("parent".into()),
            tool_name: "shell".into(),
            output: None,
            detail: None,
            is_error: failed,
        },
        millis,
    )
}
fn activity_snapshot(
    p: &Projection,
) -> Vec<workbench_protocol::namespaces::execution::ToolActivityView> {
    let sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    sub.started
        .initial_page
        .unwrap()
        .items
        .into_iter()
        .filter_map(|v| match v {
            SnapshotItem::ToolActivity(tool) => Some(tool),
            _ => None,
        })
        .collect()
}
#[test]
fn activity_bus_order_scopes_reconnect_and_duration_use_the_event_clocks() {
    use workbench_protocol::namespaces::execution::ToolActivityStatus;
    let (rt, _dir, _store, p, now, bus) = activity_fixture();
    let mut sub = p
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::Thread {
                thread: ThreadId::new("thread").unwrap(),
            },
            after: None,
        })
        .unwrap();
    let mut other = p
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::Thread {
                thread: ThreadId::new("other-thread").unwrap(),
            },
            after: None,
        })
        .unwrap();
    bus.emit(activity_start(
        "shell",
        "shell",
        serde_json::json!({"command":"true"}),
    ));
    let first = rt.block_on(sub.recv()).unwrap();
    let UiEvent::Execution(ExecutionEvent::ToolStarted { tool }) = first.event else {
        panic!("start")
    };
    assert_eq!(tool.elapsed_ms, 1000);
    now.store(3500, Ordering::Relaxed);
    assert_eq!(activity_snapshot(&p)[0].elapsed_ms, 2500);
    assert_eq!(activity_snapshot(&p)[0].elapsed_ms, 2500);
    assert_eq!(p.activity_formats.load(Ordering::Relaxed), 1);
    bus.emit(activity_done("shell", 2240, true));
    let end = rt.block_on(sub.recv()).unwrap();
    assert!(matches!(
        end.event,
        UiEvent::Execution(ExecutionEvent::ToolFinished {
            status: ToolActivityStatus::Failed,
            duration_ms: Some(1240),
            ..
        })
    ));
    assert!(end.cursor.sequence > first.cursor.sequence);
    assert!(activity_snapshot(&p).is_empty());
    // An explicit close is the first event in the other thread's queue.
    p.unsubscribe(&other.started.subscription_id);
    assert!(matches!(
        rt.block_on(other.recv()).unwrap().event,
        UiEvent::Projection(ProjectionEvent::SubscriptionClosed { .. })
    ));
    p.observe_activity(activity_done("missing", 900, false));
    assert!(matches!(
        rt.block_on(sub.recv()).unwrap().event,
        UiEvent::Execution(ExecutionEvent::ToolFinished {
            duration_ms: None,
            ..
        })
    ));
    p.observe_activity(activity_start("backwards", "wait", serde_json::json!({})));
    let _ = rt.block_on(sub.recv());
    p.observe_activity(activity_done("backwards", 999, false));
    assert!(matches!(
        rt.block_on(sub.recv()).unwrap().event,
        UiEvent::Execution(ExecutionEvent::ToolFinished {
            duration_ms: None,
            status: ToolActivityStatus::Succeeded,
            ..
        })
    ));
}
#[test]
fn activity_shows_the_original_input_through_the_e2_formatter_and_bodies() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    // Synthetic test value; no credential is loaded from the environment.
    let secret = format!("sk-{}", "a".repeat(32));
    for (call, name, input) in [
        (
            "shell",
            "shell",
            serde_json::json!({"command":format!("echo {secret}"), "cwd":"/work"}),
        ),
        (
            "js",
            "run_js",
            serde_json::json!({"code":format!("const token = '{secret}';\nconsole.log(token);"), "ignored":true}),
        ),
        (
            "large",
            "run_js",
            serde_json::json!({"code":format!("// {secret}\n{}", "x".repeat(20 * 1024))}),
        ),
    ] {
        let raw = input.clone();
        let start = activity_start(call, name, input);
        p.observe_activity(start);
        // A stored row is redacted on its way to the database; the live view is
        // not, so the expected rendering is the E2 formatter over the original input.
        let input = Some(storage::history::rows::tool_input(name, &raw, false));
        let expected = p
            .bodies
            .tool(
                &ThreadId::new("thread").unwrap(),
                &RunId::new("run").unwrap(),
                storage::history::ToolRow {
                    tool_name: name.into(),
                    call_id: call.into(),
                    parent_call_id: Some("parent".into()),
                    is_error: false,
                    input,
                    detail: None,
                    duration_ms: None,
                },
                false,
            )
            .unwrap();
        let tools = activity_snapshot(&p);
        let actual = tools.iter().find(|t| t.call_id == call).unwrap();
        if call != "large" {
            assert_eq!(actual.input_summary, expected.input_summary);
        }
        let read = |input: &Option<MessageContent>| {
            input.as_ref().map(|input| match input {
                MessageContent::Inline { text } => text.clone(),
                MessageContent::Body(body) => {
                    let mut text = String::new();
                    let mut offset = ByteOffset(0);
                    loop {
                        let chunk = p
                            .bodies
                            .read(
                                &p.runtime,
                                &ReadBody {
                                    body_id: body.body_id.clone(),
                                    offset,
                                    max_bytes: 65536,
                                },
                            )
                            .unwrap();
                        text.push_str(&chunk.text);
                        match chunk.next_offset {
                            Some(next) => offset = next,
                            None => break,
                        }
                    }
                    text
                }
            })
        };
        let shown = read(&actual.input).unwrap();
        assert_eq!(Some(shown.clone()), read(&expected.input));
        assert!(shown.contains(&secret));
        assert!(!shown.contains("[REDACTED"));
        if name == "run_js" {
            assert!(!shown.contains("ignored"));
        }
    }
    assert_eq!(p.activity_formats.load(Ordering::Relaxed), 3);
    assert!(p.retained_bodies() >= 1);
}
#[test]
fn only_a_shell_poll_with_a_well_formed_job_id_carries_a_poll_handle() {
    let (rt, _dir, _store, p, _now, _bus) = activity_fixture();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let long = format!(
        "job-{}",
        "9".repeat(workbench_protocol::limits::MAX_NAME_BYTES)
    );
    let cases = [
        (
            "poll",
            "shell",
            serde_json::json!({"action":"poll","job_id":"job-12"}),
            Some("job-12"),
        ),
        (
            "start",
            "shell",
            serde_json::json!({"command":"sleep 9"}),
            None,
        ),
        (
            "run",
            "shell",
            serde_json::json!({"action":"run","command":"job-3"}),
            None,
        ),
        (
            "kill",
            "shell",
            serde_json::json!({"action":"kill","job_id":"job-4"}),
            None,
        ),
        (
            "other",
            "run_js",
            serde_json::json!({"action":"poll","job_id":"job-5"}),
            None,
        ),
        ("wait", "wait", serde_json::json!({"job_id":"job-6"}), None),
        ("no-id", "shell", serde_json::json!({"action":"poll"}), None),
        (
            "number",
            "shell",
            serde_json::json!({"action":"poll","job_id":7}),
            None,
        ),
        (
            "shape",
            "shell",
            serde_json::json!({"action":"poll","job_id":"jobs-7"}),
            None,
        ),
        (
            "empty",
            "shell",
            serde_json::json!({"action":"poll","job_id":"job-"}),
            None,
        ),
        (
            "text",
            "shell",
            serde_json::json!({"action":"poll","job_id":"job-1x"}),
            None,
        ),
        (
            "long",
            "shell",
            serde_json::json!({"action":"poll","job_id":long}),
            None,
        ),
    ];
    for (call, name, input, _) in &cases {
        p.observe_activity(activity_start(call, name, input.clone()));
    }
    for (call, _, _, expected) in &cases {
        let UiEvent::Execution(ExecutionEvent::ToolStarted { tool }) =
            rt.block_on(sub.recv()).unwrap().event
        else {
            panic!("start")
        };
        assert_eq!(&tool.call_id, call);
        assert_eq!(tool.shell_poll_handle.as_deref(), *expected, "{call}");
    }
    let snapshot = activity_snapshot(&p);
    assert_eq!(snapshot.len(), cases.len());
    for (call, _, _, expected) in &cases {
        let tool = snapshot.iter().find(|t| &t.call_id == call).unwrap();
        assert_eq!(tool.shell_poll_handle.as_deref(), *expected, "{call}");
    }
}
#[test]
fn activity_bounds_inputs_but_shows_all_starts_until_terminal_or_lag() {
    use workbench_protocol::namespaces::execution::ToolActivityStatus;
    let (rt, _dir, _store, p, _now, bus) = activity_fixture();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    for n in 0..17 {
        p.observe_activity(activity_start(
            &format!("call-{n}"),
            "run_js",
            serde_json::json!({"code":"x".repeat(16 * 1024)}),
        ));
    }
    let running = activity_snapshot(&p);
    assert_eq!(running.len(), 17);
    let last = running
        .iter()
        .find(|tool| tool.call_id == "call-16")
        .unwrap();
    assert_eq!(last.elapsed_ms, 1000);
    assert!(last.input.is_none());
    assert_eq!(
        p.activity_formats.load(Ordering::Relaxed),
        activity::MAX_LIVE_TOOL_INPUTS
    );
    for n in 0..17 {
        let UiEvent::Execution(ExecutionEvent::ToolStarted { tool }) =
            rt.block_on(sub.recv()).unwrap().event
        else {
            panic!("expected a live card for call-{n}");
        };
        assert_eq!(tool.call_id, format!("call-{n}"));
        assert_eq!(tool.input.is_some(), n < activity::MAX_LIVE_TOOL_INPUTS);
    }
    p.observe_activity(activity_at(
        LifecycleEvent::AgentRunStateChanged {
            run_id: "run".into(),
            from: event_bus::AgentRunPhase::Running,
            to: event_bus::AgentRunPhase::Error,
            reason: None,
            waiting: None,
        },
        3000,
    ));
    for _ in 0..17 {
        assert!(matches!(
            rt.block_on(sub.recv()).unwrap().event,
            UiEvent::Execution(ExecutionEvent::ToolFinished {
                status: ToolActivityStatus::Interrupted,
                ..
            })
        ));
    }
    assert!(activity_snapshot(&p).is_empty());
    p.observe_activity(activity_start("lost", "wait", serde_json::json!({})));
    let mut epoch = p.epoch_changes();
    // The current-thread executor has not polled the bus task; force a real bus lag.
    for n in 0..256 {
        bus.emit(wakeup(n));
    }
    rt.block_on(epoch.changed()).unwrap();
    assert!(activity_snapshot(&p).is_empty());
}

#[test]
fn activity_snapshot_cut_keeps_starts_and_finishes_on_one_side_of_high_water() {
    for finishing in [false, true] {
        let (rt, _dir, _store, p, _now, _bus) = activity_fixture();
        if finishing {
            p.observe_activity(activity_start(
                "cut",
                "shell",
                serde_json::json!({"command":"true"}),
            ));
        }
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        p.state.lock().unwrap().snapshot_hook = Some({
            let entered = entered.clone();
            let release = release.clone();
            Arc::new(move || {
                entered.wait();
                release.wait();
            })
        });
        let snap = {
            let p = p.clone();
            std::thread::spawn(move || p.subscribe_with_snapshot(&all(None)).unwrap())
        };
        entered.wait();
        let updating = Arc::new(Barrier::new(2));
        let update = {
            let p = p.clone();
            let updating = updating.clone();
            std::thread::spawn(move || {
                updating.wait();
                p.observe_activity(if finishing {
                    activity_done("cut", 2240, false)
                } else {
                    activity_start("cut", "shell", serde_json::json!({"command":"true"}))
                });
            })
        };
        updating.wait();
        release.wait();
        let mut sub = snap.join().unwrap();
        update.join().unwrap();
        let initial = sub
            .started
            .initial_page
            .as_ref()
            .unwrap()
            .items
            .iter()
            .filter(|item| matches!(item, SnapshotItem::ToolActivity(_)))
            .count();
        assert_eq!(initial, usize::from(finishing));
        let change = rt.block_on(sub.recv()).unwrap();
        assert_eq!(
            change.cursor.sequence.get(),
            sub.started.high_water.sequence.get() + 1
        );
        assert_eq!(
            matches!(
                change.event,
                UiEvent::Execution(ExecutionEvent::ToolFinished { .. })
            ),
            finishing
        );
    }
}

#[test]
fn a_new_projection_does_not_reconstruct_activity_from_saved_starts() {
    let (rt, dir, store, p, _now, _bus) = activity_fixture();
    let start = activity_start("saved", "wait", serde_json::json!({}));
    store.handle().append_event(None, &start).unwrap();
    p.observe_activity(start);
    assert_eq!(activity_snapshot(&p).len(), 1);
    let fresh = Projection::new(p.runtime.clone(), rt.handle(), Default::default());
    fresh
        .configure_projects(
            vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())],
            Default::default(),
        )
        .unwrap();
    assert!(activity_snapshot(&fresh).is_empty());
}

#[test]
fn activity_elapsed_uses_monotonic_time_but_finishes_use_wall_clock_stamps() {
    let (rt, _dir, _store, p, now, _bus) = activity_fixture();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let mut start = activity_start("clock", "wait", serde_json::json!({}));
    start.meta.wall_clock = std::time::UNIX_EPOCH + std::time::Duration::from_millis(500_000);
    p.observe_activity(start);
    let _ = rt.block_on(sub.recv()).unwrap();
    // The manual "now" is 2000ms and the start's monotonic stamp is 1000ms,
    // despite the unrelated wall clock (which can jump while a call runs).
    assert_eq!(activity_snapshot(&p)[0].elapsed_ms, 1000);
    now.store(3500, Ordering::Relaxed);
    assert_eq!(activity_snapshot(&p)[0].elapsed_ms, 2500);
    let mut done = activity_done("clock", 2240, false);
    done.meta.wall_clock = std::time::UNIX_EPOCH + std::time::Duration::from_millis(500_125);
    p.observe_activity(done);
    assert!(matches!(
        rt.block_on(sub.recv()).unwrap().event,
        UiEvent::Execution(ExecutionEvent::ToolFinished {
            duration_ms: Some(125),
            ..
        })
    ));
}

#[test]
fn optional_activity_cannot_overflow_an_almost_full_workspace_snapshot() {
    let (_rt, dir, store, p, _now, _bus) = activity_fixture();
    let mut template = p.state.lock().unwrap().models.threads["thread"]
        .summary
        .clone();
    template.id = ThreadId::new("bulk-00000").unwrap();
    template.title = "x".repeat(workbench_protocol::limits::MAX_TITLE_BYTES);
    let item_bytes = serde_json::to_vec(&SnapshotItem::Thread(template.clone()))
        .unwrap()
        .len()
        + 1;
    // Leave less than the 16 inline activities, but enough for per-row revision
    // digit differences and the fixture's other canonical snapshot items.
    let count = (MAX_SNAPSHOT_BYTES - 128 * 1024) / item_bytes;
    let threads: Vec<_> = (0..count)
        .map(|n| storage::threads::ThreadUpsert {
            thread_id: format!("bulk-{n:05}"),
            project_id: Some("project".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            title: Some(template.title.clone()),
            ..Default::default()
        })
        .collect();
    store.handle().upsert_threads_host(&threads).unwrap();
    for n in 0..activity::MAX_LIVE_TOOL_INPUTS {
        p.observe_activity(activity_start(
            &format!("call-{n}"),
            "run_js",
            serde_json::json!({"code":"x".repeat(16 * 1024)}),
        ));
    }
    p.subscribe_with_snapshot(&all(None)).unwrap();
    let state = p.state.lock().unwrap();
    let items = &state.snapshots.back().unwrap().items;
    let shown = items
        .iter()
        .filter(|item| matches!(item, SnapshotItem::ToolActivity(_)))
        .count();
    assert!(shown < activity::MAX_LIVE_TOOL_INPUTS);
    assert_eq!(state.activities.len(), activity::MAX_LIVE_TOOL_INPUTS);
    assert!(serde_json::to_vec(items).unwrap().len() <= MAX_SNAPSHOT_BYTES);
}

fn shell_output_event(offset: u64, chunk: &str, status: &str) -> Event {
    Event::new(event_bus::ToolEvent::ShellJobOutput {
        run_id: Some("run".into()),
        job_uid: Some("uid".into()),
        job_id: "job-1".into(),
        call_id: Some("start".into()),
        offset,
        chunk: chunk.into(),
        status: status.into(),
        exit_code: (status == "completed").then_some(0),
        ended_at: None,
    })
}
#[test]
fn shell_snapshot_query_scope_and_lag_share_the_publication_boundary() {
    use workbench_protocol::namespaces::execution::shell::*;
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    let now = tokio::time::Instant::now();
    let secret = format!("sk-{}", "a".repeat(32));
    p.observe_shell(
        activity_start(
            "start",
            "shell",
            serde_json::json!({"command": format!("echo {secret}")}),
        ),
        now,
    );
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    p.observe_shell(shell_output_event(0, "a tail", "running"), now);
    let job = sub.started.initial_page.take().unwrap().items;
    assert!(!job.iter().any(|i| matches!(i, SnapshotItem::ShellJob(_)))); // frozen pre-start cut
    let cut = p
        .subscribe_with_snapshot(&all(None))
        .unwrap()
        .started
        .initial_page
        .unwrap();
    let jobs: Vec<_> = cut
        .items
        .iter()
        .filter_map(|i| {
            if let SnapshotItem::ShellJob(j) = i {
                Some(j)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(jobs.len(), 1);
    // The owner's own client gets the command as the agent wrote it (ADR 0045 §5).
    assert!(jobs[0].command.as_ref().unwrap().contains(&secret));
    assert!(!jobs[0].command.as_ref().unwrap().contains("[REDACTED"));
    assert!(!serde_json::to_string(&cut).unwrap().contains("a tail"));
    let scoped = p
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::Thread {
                thread: ThreadId::new("other-thread").unwrap(),
            },
            after: None,
        })
        .unwrap();
    assert!(
        !scoped
            .started
            .initial_page
            .unwrap()
            .items
            .iter()
            .any(|i| matches!(i, SnapshotItem::ShellJob(_)))
    );
    let query = Query::Execution(ExecutionQuery::ReadShellOutput(ReadShellOutput {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new("run").unwrap(),
        job_uid: "uid".into(),
        offset: 0,
        max_bytes: 65536,
    }));
    assert!(
        matches!(p.query(&query).unwrap(), QueryReply::Execution(ExecutionReply::ShellOutput(output)) if output.chunk == "a tail")
    );
    let queued_before_invalidation = shell_output_event(6, "queued old output", "running");
    p.invalidate(); // same clearing path used for bus lag
    p.observe_shell(queued_before_invalidation, now);
    assert_eq!(p.query(&query).unwrap_err().code, ErrorCode::NotFound);
    assert!(
        !p.subscribe_with_snapshot(&all(None))
            .unwrap()
            .started
            .initial_page
            .unwrap()
            .items
            .iter()
            .any(|i| matches!(i, SnapshotItem::ShellJob(_)))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn shell_snapshot_restores_a_silent_job_but_not_a_terminal_job_after_invalidation() {
    use serde_json::json;
    use workbench_protocol::namespaces::execution::shell::ShellJobState;

    let bus = Arc::new(EventBus::new(128));
    let mut executor = tools::ToolExecutor::new(bus.clone());
    executor
        .register(Arc::new(tools::tools::Shell::new(Arc::new(
            sandbox::DirectSandbox::new_unchecked(),
        ))))
        .unwrap();
    let executor = Arc::new(executor);
    let (dir, store, runtime) = stored_with_executor(&bus, executor.clone());
    seed_run_models(
        &store,
        dir.path(),
        [("thread", "run-1"), ("other-thread", "run-2")],
    );
    let p = Projection::new(
        runtime,
        &tokio::runtime::Handle::current(),
        Default::default(),
    );
    p.configure_projects(
        vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    let ctx = tools::ToolExecutionContext {
        run_id: "run-1".into(),
        thread_id: Some("thread".into()),
        ..Default::default()
    };
    let shell = |call, args| executor.execute(&ctx, "shell", call, args);
    let start = || json!({"command": "IFS= read -r line", "yield_ms": 0});
    let send_line =
        |job| json!({"action": "stdin", "job_id": job, "input": "done\n", "yield_ms": 0});
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();

    let old = shell("old", start()).await.unwrap().detail.unwrap();
    let old = &old["shell_job"];
    let live = shell("live", start()).await.unwrap().detail.unwrap();
    let live = &live["shell_job"];
    shell("finish-old", send_line(&old["job_id"]))
        .await
        .unwrap();

    let mut saw_old_terminal = false;
    let mut saw_live_running = false;
    while !saw_old_terminal || !saw_live_running {
        if let UiEvent::Execution(ExecutionEvent::ShellJobChanged { job }) =
            sub.recv().await.unwrap().event
        {
            saw_old_terminal |=
                job.job_uid == old["job_uid"] && job.state == ShellJobState::Completed;
            saw_live_running |=
                job.job_uid == live["job_uid"] && job.state == ShellJobState::Running;
        }
    }

    let previous = sub.started.high_water;
    p.invalidate_for(&InvalidateReason::BusLagged { dropped: 1 });
    let restored = p.subscribe_with_snapshot(&all(Some(previous))).unwrap();
    assert_ne!(restored.started.high_water.core_epoch, previous.core_epoch);
    let items = restored.started.initial_page.unwrap().items;
    let jobs: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            SnapshotItem::ShellJob(job) => Some(job),
            _ => None,
        })
        .collect();
    let [job] = jobs.as_slice() else {
        panic!("expected only the live job after invalidation: {jobs:?}");
    };
    assert_eq!(job.job_uid, live["job_uid"]);
    assert_eq!(job.handle, live["job_id"]);
    assert_eq!(job.run.as_str(), "run-1");
    assert_eq!(job.thread.as_str(), "thread");
    assert_eq!(job.state, ShellJobState::Running);

    // Until now the child has had no input to release it and emits no output.
    // Release and reap it only after observing the replacement cut.
    shell("finish-live", send_line(&live["job_id"]))
        .await
        .unwrap();
    let identity = executor
        .shell_job_snapshots(&ctx.run_id)
        .into_iter()
        .find(|job| job.identity.id() == live["job_uid"])
        .unwrap()
        .identity;
    executor.wait_shell_job_terminal(&identity).await.unwrap();
}

fn shell_output_for(uid: &str, status: &str) -> Event {
    Event::new(event_bus::ToolEvent::ShellJobOutput {
        run_id: Some("run".into()),
        job_uid: Some(uid.into()),
        job_id: format!("handle-{uid}"),
        call_id: None,
        offset: 0,
        chunk: String::new(),
        status: status.into(),
        exit_code: (status == "completed").then_some(0),
        ended_at: None,
    })
}
fn observed_order(p: &Projection) -> Vec<(String, u64)> {
    let page = p
        .subscribe_with_snapshot(&all(None))
        .unwrap()
        .started
        .initial_page
        .unwrap();
    let mut jobs: Vec<_> = page
        .items
        .into_iter()
        .filter_map(|item| match item {
            SnapshotItem::ShellJob(job) => Some((job.job_uid, job.observed_seq)),
            _ => None,
        })
        .collect();
    jobs.sort_by_key(|(_, seq)| *seq);
    jobs
}
#[test]
fn shell_jobs_keep_the_order_they_were_first_observed_across_reconnects_and_a_clear() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    let now = tokio::time::Instant::now();
    // The uids sort the other way round from the order the jobs are first seen in.
    p.observe_shell(shell_output_for("b-uid", "running"), now);
    p.observe_shell(shell_output_for("a-uid", "running"), now);
    let first = observed_order(&p);
    assert_eq!(
        first
            .iter()
            .map(|(uid, _)| uid.as_str())
            .collect::<Vec<_>>(),
        ["b-uid", "a-uid"]
    );
    assert!(first[0].1 < first[1].1);

    p.observe_shell(shell_output_for("b-uid", "completed"), now);
    p.observe_shell(shell_output_for("c-uid", "completed"), now);
    let later = observed_order(&p);
    assert_eq!(
        later
            .iter()
            .map(|(uid, _)| uid.as_str())
            .collect::<Vec<_>>(),
        ["b-uid", "a-uid", "c-uid"],
        "a job that ends keeps its place; one first seen already ended comes after"
    );
    assert_eq!(later[..2], first[..], "numbers do not change with state");
    assert_eq!(
        observed_order(&p),
        later,
        "a reconnection sees the same order"
    );

    p.invalidate();
    p.observe_shell(shell_output_for("a-uid", "running"), now);
    let after_clear = observed_order(&p);
    assert_eq!(after_clear.len(), 1);
    assert_eq!(after_clear[0].0, "a-uid");
    assert!(
        after_clear[0].1 > later.last().unwrap().1,
        "a number from before the clear is not handed out again"
    );
}
#[tokio::test(start_paused = true)]
async fn shell_output_timer_delivers_a_terminal_tail_without_another_bus_event() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let refreshes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = refreshes.clone();
    p.state.lock().unwrap().refresh_hook = Some(Arc::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
    }));
    p.state.lock().unwrap().models.runs.insert(
        "run".into(),
        RunSummary {
            id: RunId::new("run").unwrap(),
            thread: ThreadId::new("thread").unwrap(),
            parent_run: None,
            role: RunRole::Worker,
            phase: RunPhase::Running,
            waiting_kind: None,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            context: None,
            revision: Revision(1),
        },
    );
    bus.emit(shell_output_event(0, "first", "running"));
    loop {
        if matches!(sub.recv().await.unwrap().event, UiEvent::Execution(ExecutionEvent::ShellJobOutput { chunk, .. }) if chunk == "first")
        {
            break;
        }
    }
    bus.emit(shell_output_event(5, "last", "completed"));
    loop {
        if matches!(sub.recv().await.unwrap().event, UiEvent::Execution(ExecutionEvent::ShellJobChanged { job }) if job.state == workbench_protocol::namespaces::execution::shell::ShellJobState::Completed)
        {
            break;
        }
    }
    // Only the production flush timer can now wake this receiver. Tokio advances
    // virtual time; no wall-clock deadline/sleep is part of correctness.
    loop {
        if matches!(sub.recv().await.unwrap().event, UiEvent::Execution(ExecutionEvent::ShellJobOutput { offset: 5, chunk, .. }) if chunk == "last")
        {
            break;
        }
    }
    assert_eq!(
        refreshes.load(Ordering::Relaxed),
        0,
        "output never reloads storage models"
    );
}

fn model_boundary(run: &str) -> LifecycleEvent {
    LifecycleEvent::RunProgress {
        run_id: run.into(),
        activity: event_bus::RunActivity::Model,
        compaction_operation_id: None,
        context: None,
    }
}

fn body_delta(run: &str, text: &str) -> event_bus::MessageEvent {
    event_bus::MessageEvent::MessageDelta {
        run_id: Some(run.into()),
        delta: text.into(),
    }
}

fn composing_events(p: &Projection) -> Vec<(String, Option<ComposingPreview>)> {
    p.state
        .lock()
        .unwrap()
        .replay
        .iter()
        .filter_map(|entry| match &entry.event {
            UiEvent::Conversation(ConversationEvent::ComposingChanged { run, preview, .. }) => {
                Some((run.to_string(), preview.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The reply text of each replacement, for tests that show text alone.
fn composing_replay(p: &Projection) -> Vec<(String, Option<String>)> {
    composing_events(p)
        .into_iter()
        .map(|(run, preview)| (run, preview.and_then(|preview| preview.text)))
        .collect()
}

#[test]
fn composing_shows_the_unmodified_recent_text_in_live_delivery_and_replay() {
    // The owner's own client sees the draft as the model wrote it; the text is
    // only ever held in memory, so display needs no masking.
    let credential_shaped = format!("sk-{}", "a".repeat(32));
    let long = "é".repeat(workbench_protocol::limits::MAX_INLINE_MESSAGE_BYTES);
    let (rt, _dir, _store, p, _clock, _bus) = activity_fixture();
    let mut live = p.subscribe_with_snapshot(&all(None)).unwrap();
    let cursor = live.started.high_water;
    let mut now = tokio::time::Instant::now();
    p.observe_composing(&Event::new(model_boundary("run")));
    let mut append = |text: &str| {
        p.observe_composing(&Event::new(body_delta("run", text)));
        p.flush_composing(now);
        now += shell_jobs::OUTPUT_INTERVAL;
    };
    append("key is ");
    append(&credential_shaped);
    append(&long);
    append(" end");

    let mut replay = p.subscribe_with_snapshot(&all(Some(cursor))).unwrap();
    assert!(replay.started.initial_page.is_none());
    rt.block_on(async {
        for stream in [&mut live, &mut replay] {
            let received = std::future::poll_fn(|cx| {
                let mut previews = Vec::new();
                while let std::task::Poll::Ready(Some(envelope)) =
                    std::pin::pin!(stream.recv()).as_mut().poll(cx)
                {
                    if let UiEvent::Conversation(ConversationEvent::ComposingChanged {
                        preview:
                            Some(ComposingPreview {
                                text: Some(text), ..
                            }),
                        ..
                    }) = envelope.event
                    {
                        previews.push(text);
                    }
                }
                std::task::Poll::Ready(previews)
            })
            .await;
            assert_eq!(received.len(), 4);
            assert_eq!(received[0], "key is ");
            assert_eq!(received[1], format!("key is {credential_shaped}"));
            let last = received.last().unwrap();
            assert!(last.len() <= workbench_protocol::limits::MAX_INLINE_MESSAGE_BYTES);
            assert!(last.starts_with('é') && last.ends_with("é end"));
        }
    });
}

#[tokio::test(start_paused = true)]
async fn composing_tick_coalesces_text_without_refreshing_and_completion_clears_immediately() {
    use tokio::time::{Instant, advance};
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let mut drained = p.model_event_batches.subscribe();
    let refreshes = p.model_refreshes.subscribe();
    for (run, thread) in [("run", "thread"), ("other-run", "other-thread")] {
        p.state.lock().unwrap().models.runs.insert(
            run.into(),
            RunSummary {
                id: RunId::new(run).unwrap(),
                thread: ThreadId::new(thread).unwrap(),
                parent_run: None,
                role: RunRole::Worker,
                phase: RunPhase::Running,
                waiting_kind: None,
                idle_compact_due_at: None,
                automatic_wake_failure: None,
                context: None,
                revision: Revision(1),
            },
        );
        p.observe_composing(&Event::new(model_boundary(run)));
    }
    let receive = |event: EventEnvelope| match event.event {
        UiEvent::Conversation(ConversationEvent::ComposingChanged { run, preview, .. }) => {
            (run.to_string(), preview.and_then(|preview| preview.text))
        }
        other => panic!("expected preview, got {other:?}"),
    };
    bus.emit(Event::new(body_delta("run", "one")));
    bus.emit(Event::new(body_delta("run", " two")));
    let initial = receive(sub.recv().await.unwrap());
    assert_eq!(initial, ("run".into(), Some("one two".into())));
    let first = Instant::now();
    for (update, accumulated) in [
        (" three", "one two three"),
        (" four", "one two three four"),
        (" five", "one two three four five"),
        (" six", "one two three four five six"),
    ] {
        drained.borrow_and_update();
        bus.emit(Event::new(body_delta("run", update)));
        drained.changed().await.unwrap();
        assert_eq!(
            composing_replay(&p).last().unwrap().1.as_deref(),
            accumulated.rsplit_once(update).map(|(earlier, _)| earlier)
        );
        assert_eq!(
            receive(sub.recv().await.unwrap()),
            ("run".into(), Some(accumulated.into()))
        );
    }
    assert_eq!(Instant::now() - first, shell_jobs::OUTPUT_INTERVAL * 4);
    assert_eq!(*refreshes.borrow(), 0);

    advance(shell_jobs::OUTPUT_INTERVAL).await;
    bus.emit(Event::new(body_delta("other-run", "parallel preview")));
    assert_eq!(
        receive(sub.recv().await.unwrap()),
        ("other-run".into(), Some("parallel preview".into()))
    );
    assert_eq!(
        composing_replay(&p).len(),
        6,
        "unchanged ticks do not send the first run"
    );
    let before_close = Instant::now();
    bus.emit(Event::new(event_bus::MessageEvent::MessageCompleted {
        run_id: "run".into(),
        text: String::new(),
    }));
    assert_eq!(receive(sub.recv().await.unwrap()), ("run".into(), None));
    assert_eq!(Instant::now(), before_close);
}

#[test]
fn composing_is_scoped_and_slow_subscribers_use_the_existing_terminal_notice() {
    let (rt, _dir, _store, p, _clock, _bus) = activity_fixture_with_limits(SubscriptionLimits {
        queue_events: 1,
        ..Default::default()
    });
    let subscribe = |scope| {
        p.subscribe_with_snapshot(&Subscribe { scope, after: None })
            .unwrap()
    };
    let mut slow = subscribe(SubscriptionScope::All);
    let mut left = subscribe(SubscriptionScope::Thread {
        thread: ThreadId::new("thread").unwrap(),
    });
    let mut right = subscribe(SubscriptionScope::Thread {
        thread: ThreadId::new("other-thread").unwrap(),
    });
    let mut management = subscribe(SubscriptionScope::Management);
    let mut project = subscribe(SubscriptionScope::Project {
        project: ProjectId::new("project").unwrap(),
    });
    for (run, text) in [("run", "left preview"), ("other-run", "right preview")] {
        p.observe_composing(&Event::new(model_boundary(run)));
        p.observe_composing(&Event::new(body_delta(run, text)));
    }
    let now = tokio::time::Instant::now();
    p.flush_composing(now);
    rt.block_on(async {
        for (sub, expected) in [(&mut left, "left preview"), (&mut right, "right preview")] {
            assert!(matches!(
                sub.recv().await.unwrap().event,
                UiEvent::Conversation(ConversationEvent::ComposingChanged { preview: Some(ComposingPreview { text: Some(text), .. }), .. }) if text == expected
            ));
            assert!(std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::pin::pin!(sub.recv()).as_mut().poll(cx).is_pending()
            )).await);
        }
        for overflowing in [&mut slow, &mut project] {
            assert_eq!(overflowing.recv().await.unwrap().event, UiEvent::Projection(ProjectionEvent::ResyncRequired {
                reason: ResyncReason::SlowSubscriber,
            }));
            assert!(overflowing.recv().await.is_none());
        }
        assert!(std::future::poll_fn(|cx| std::task::Poll::Ready(
            std::pin::pin!(management.recv()).as_mut().poll(cx).is_pending()
        )).await);
    });
    let state = p.state.lock().unwrap();
    for event in state.replay.iter().filter(|entry| {
        matches!(
            entry.event,
            UiEvent::Conversation(ConversationEvent::ComposingChanged { .. })
        )
    }) {
        assert!(!matches_scope(
            &state.models,
            &SubscriptionScope::Project {
                project: ProjectId::new("unrelated-project").unwrap()
            },
            &event.event
        ));
    }
}

#[test]
fn composing_admission_waits_for_run_resolution_and_bus_loss_requires_a_new_boundary() {
    let (rt, _dir, _store, p, _clock, _bus) = activity_fixture();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let now = tokio::time::Instant::now();

    // The first model collection may still be in flight when the bus starts.
    let (key, summary) = p
        .state
        .lock()
        .unwrap()
        .models
        .runs
        .remove_entry("run")
        .unwrap();
    p.observe_composing(&Event::new(model_boundary("run")));
    p.observe_composing(&Event::new(body_delta("run", "waiting for routing")));
    p.flush_composing(now);
    assert!(composing_replay(&p).is_empty());
    p.state.lock().unwrap().models.runs.insert(key, summary);
    p.flush_composing(now);
    assert_eq!(
        composing_replay(&p),
        [("run".into(), Some("waiting for routing".into()))]
    );

    let bus = EventBus::new(1);
    let mut events = BusInput::new(bus.subscribe());
    bus.emit(Event::new(model_boundary("run")));
    bus.emit(Event::new(model_boundary("run"))); // survive Lagged, but from before invalidation
    rt.block_on(async {
        let first = events.recv().await;
        assert!(RefreshWakeups::drain(&p, &mut events, first).await.lagged);
        assert_eq!(
            sub.recv().await.unwrap().event,
            UiEvent::Projection(ProjectionEvent::ResyncRequired {
                reason: ResyncReason::EpochChanged,
            })
        );
        assert!(sub.recv().await.is_none());
    });
    p.observe_composing(&Event::new(body_delta("run", "unattributed after lag")));
    p.flush_composing(now);
    assert!(composing_replay(&p).is_empty());
    p.observe_composing(&Event::new(model_boundary("run")));
    p.observe_composing(&Event::new(body_delta("run", "next call")));
    p.flush_composing(now);
    assert_eq!(
        composing_replay(&p),
        [("run".into(), Some("next call".into()))]
    );
}

#[test]
fn assistant_commit_cuts_off_older_bus_deltas_without_closing_the_current_model_call() {
    use event_bus::MessageEvent;
    use tokio::time::Instant;
    use workbench_protocol::queries::ReadCommittedHistory;
    for position in ["before drain", "after next boundary", "mid-next call"] {
        let (rt, _dir, store, p, _clock, _bus) = activity_fixture();
        let bus = EventBus::new(8);
        let mut events = BusInput::new(bus.subscribe());
        let now = Instant::now();
        let tick = shell_jobs::OUTPUT_INTERVAL;
        let boundary = activity_at(model_boundary("run"), 1900);
        if position == "before drain" {
            bus.emit(boundary); // old begin and text held in the bus while the scanner commits
            bus.emit(activity_at(body_delta("run", "old reply"), 1950));
        } else {
            p.observe_composing(&boundary);
        }
        if position == "mid-next call" {
            p.observe_composing(&activity_at(body_delta("run", "next prefix"), 1950));
            p.flush_composing(now);
        }

        let query = Query::Conversation(ConversationQuery::ReadCommittedHistory(
            ReadCommittedHistory {
                thread: ThreadId::new("thread").unwrap(),
                run: Some(RunId::new("run").unwrap()),
                page: Default::default(),
                direction: Default::default(),
            },
        ));
        let history = || match p.query(&query).unwrap() {
            QueryReply::Conversation(ConversationReply::CommittedHistory(page)) => page.items,
            other => panic!("expected history, got {other:?}"),
        };
        assert!(history().is_empty(), "bus-only text is not history");
        store
            .handle()
            .append_event(
                None,
                &Event::new(MessageEvent::MessageCompleted {
                    run_id: "run".into(),
                    text: "canonical answer".into(),
                }),
            )
            .unwrap();
        p.advance_bodies().unwrap();
        if position == "before drain" {
            rt.block_on(async {
                let first = events.recv().await;
                RefreshWakeups::drain(&p, &mut events, first).await;
            });
        }
        p.flush_composing(now + tick);
        let before_new_delta = usize::from(position == "mid-next call");
        assert_eq!(composing_replay(&p).len(), before_new_delta, "{position}");
        if position == "before drain" {
            // The scanner's cutoff doesn't invalidate Model boundaries; it
            // only suppresses publication for text at or before the cutoff.
            p.observe_composing(&activity_at(model_boundary("run"), 1990));
        }
        p.observe_composing(&activity_at(body_delta("run", "more text"), 2100));
        p.flush_composing(now + tick * 2);
        let updates = composing_replay(&p);
        assert_eq!(updates.len(), before_new_delta + 1, "{position}");
        assert_eq!(
            updates.last().unwrap().1.as_deref(),
            Some(if position == "mid-next call" {
                "next prefixmore text"
            } else {
                "more text"
            }),
            "{position}"
        );
        p.advance_bodies().unwrap(); // the scanner never publishes a second copy
        let commits: Vec<_> = p
            .state
            .lock()
            .unwrap()
            .replay
            .iter()
            .filter_map(|entry| {
                if let UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) =
                    &entry.event
                {
                    Some(message.clone())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(commits.len(), 1);
        assert_eq!(history(), commits);
    }
}

fn plan_op(
    client_ref: &str,
    status: Option<event_bus::PlanTaskStatus>,
) -> storage::conversation_plan::PlanOperation {
    storage::conversation_plan::PlanOperation::Add {
        client_ref: client_ref.into(),
        parent: None,
        position: None,
        title: client_ref.into(),
        description: None,
        weight: None,
        status,
    }
}

// Given: a subscribed thread list whose thread has no plan
// When: the plan is written and its saved event reaches the bus, then the plan is cleared
// Then: the subscriber gets a ThreadChanged with 1 of 2 completed leaves, then one without
//       progress, and a fresh snapshot agrees with the last one
#[test]
fn a_plan_change_reaches_the_thread_list_with_the_counts_and_clear_removes_them() {
    use storage::conversation_plan::{PlanOperation, PlanUpdate};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (dir, store, bus, runtime) = stored();
    let project = ProjectId::new("project").unwrap();
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some(project.as_str().into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            title: Some("planned".into()),
            ..Default::default()
        }])
        .unwrap();
    let p = Projection::new(runtime, rt.handle(), Default::default());
    p.configure_projects(
        vec![(project.clone(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    let progress_in = |snapshot: &workbench_protocol::events::SubscriptionStarted| {
        snapshot
            .initial_page
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find_map(|item| match item {
                SnapshotItem::Thread(thread) => Some(thread.plan_progress),
                _ => None,
            })
            .unwrap()
    };
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    assert_eq!(progress_in(&sub.started), None);

    let write = |expected_revision: u64, operations: Vec<PlanOperation>| {
        let applied = store
            .handle()
            .update_conversation_plan(PlanUpdate {
                thread_id: "thread".into(),
                expected_revision,
                source_run_id: Some("run-1".into()),
                operations,
            })
            .unwrap();
        bus.emit(applied.event.expect("a stored event").event);
    };
    let next_progress = |sub: &mut Subscription| {
        rt.block_on(async {
            loop {
                match sub.recv().await.expect("open subscription").event {
                    UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => {
                        break thread.plan_progress;
                    }
                    UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                        panic!("unexpected resync: {reason:?}")
                    }
                    _ => {}
                }
            }
        })
    };

    write(
        0,
        vec![
            plan_op("done", Some(event_bus::PlanTaskStatus::Completed)),
            plan_op("open", None),
        ],
    );
    assert_eq!(
        next_progress(&mut sub),
        Some(ThreadPlanProgress {
            completed: 1,
            total: 2
        })
    );
    assert_eq!(
        progress_in(&p.subscribe_with_snapshot(&all(None)).unwrap().started),
        Some(ThreadPlanProgress {
            completed: 1,
            total: 2
        })
    );

    write(1, vec![PlanOperation::Clear]);
    assert_eq!(next_progress(&mut sub), None);
    assert_eq!(
        progress_in(&p.subscribe_with_snapshot(&all(None)).unwrap().started),
        None
    );
}

fn management(after: Option<EventCursor>) -> Subscribe {
    Subscribe {
        scope: SubscriptionScope::Management,
        after,
    }
}
#[tokio::test]
async fn a_scoped_revocation_ends_only_its_scope_and_keeps_older_cursors_from_resuming_there() {
    let limits = SubscriptionLimits {
        replay_events: 3,
        ..Default::default()
    };
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, limits);
    p.state.lock().unwrap().publish(event(0), limits);
    let mut everyone = p.subscribe_with_snapshot(&all(None)).unwrap();
    let mut scoped = p.subscribe_with_snapshot(&management(None)).unwrap();
    let everyone_cut = everyone.started.snapshot_id.clone().unwrap();
    let scoped_cut = scoped.started.snapshot_id.clone().unwrap();
    let before = scoped.started.high_water;
    {
        let mut s = p.state.lock().unwrap();
        s.revoke_scopes(&[SubscriptionScope::Management], limits);
        s.publish_losing(event(1), vec![SubscriptionScope::Management], limits);
    }
    let epoch = p.instance_epoch();

    let terminal = scoped.recv().await.unwrap();
    assert_eq!(
        terminal.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld
        })
    );
    assert_eq!(terminal.cursor.core_epoch, before.core_epoch);
    assert!(terminal.cursor.sequence > before.sequence);
    assert!(scoped.recv().await.is_none());
    assert_eq!(everyone.recv().await.unwrap().event, event(1));
    assert_eq!(p.instance_epoch(), epoch, "no epoch change");

    let page = PageRequest::default();
    assert_eq!(
        p.snapshot_page(&scoped_cut, &page).unwrap_err().code,
        ErrorCode::ResyncRequired
    );
    p.snapshot_page(&everyone_cut, &page).unwrap();

    // A cursor from before the loss, or the terminal's own, would resume
    // without ever learning of it; only the scope that lost sight is refused.
    for after in [before, terminal.cursor] {
        let mut resumed = p.subscribe_with_snapshot(&management(Some(after))).unwrap();
        assert!(resumed.started.snapshot_id.is_some());
        assert_eq!(
            resumed.recv().await.unwrap().event,
            UiEvent::Projection(ProjectionEvent::ResyncRequired {
                reason: ResyncReason::CursorTooOld
            })
        );
    }
    let mut resumed = p.subscribe_with_snapshot(&all(Some(before))).unwrap();
    assert!(resumed.started.snapshot_id.is_none());
    assert_eq!(resumed.recv().await.unwrap().event, event(1));

    // A cursor at the entry itself is past the loss.
    let at_entry = EventCursor {
        sequence: Sequence(terminal.cursor.sequence.get() + 1),
        ..terminal.cursor
    };
    let resumed = p
        .subscribe_with_snapshot(&management(Some(at_entry)))
        .unwrap();
    assert!(resumed.started.snapshot_id.is_none());
}
#[tokio::test]
async fn the_loss_a_replay_entry_carries_leaves_with_the_entry() {
    let limits = SubscriptionLimits {
        replay_events: 2,
        ..Default::default()
    };
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, limits);
    let before = p
        .subscribe_with_snapshot(&management(None))
        .unwrap()
        .started
        .high_water;
    {
        let mut s = p.state.lock().unwrap();
        s.publish_losing(event(1), vec![SubscriptionScope::Management], limits);
        s.publish(event(2), limits);
        s.publish(event(3), limits);
        assert_eq!(s.replay.len(), 2);
        assert!(s.replay.iter().all(|entry| entry.lost.is_empty()));
        assert_eq!(
            s.replay_bytes,
            s.replay.iter().map(|entry| entry.bytes).sum::<usize>()
        );
    }
    // The entry is gone, and so is any way to resume across it.
    let mut resumed = p
        .subscribe_with_snapshot(&management(Some(before)))
        .unwrap();
    assert!(resumed.started.snapshot_id.is_some());
    assert_eq!(
        resumed.recv().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld
        })
    );
}
#[tokio::test]
async fn a_scoped_terminal_leaves_a_sequence_gap_that_costs_other_scopes_a_snapshot_not_events() {
    let limits = SubscriptionLimits {
        replay_events: 2,
        ..Default::default()
    };
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, limits);
    p.state.lock().unwrap().publish(event(0), limits);
    let _scoped = p.subscribe_with_snapshot(&management(None)).unwrap();
    let before = p
        .subscribe_with_snapshot(&all(None))
        .unwrap()
        .started
        .high_water;
    {
        // The terminal takes the sequence after `before` and is no replay
        // entry; the entry that follows it evicts event(0) and becomes the head.
        let mut s = p.state.lock().unwrap();
        s.revoke_scopes(&[SubscriptionScope::Management], limits);
        s.publish_losing(event(1), vec![SubscriptionScope::Management], limits);
        s.publish(event(2), limits);
        assert_eq!(s.replay.len(), 2);
        assert_eq!(s.replay[0].cursor.sequence.get(), before.sequence.get() + 2);
    }
    // Not the scope that lost the question, but the continuity check cannot
    // tell the gap from lost events: a new snapshot, never a silent skip.
    let mut resumed = p.subscribe_with_snapshot(&all(Some(before))).unwrap();
    assert!(resumed.started.snapshot_id.is_some());
    assert_eq!(
        resumed.recv().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld
        })
    );
    // From the cursor of the gap itself, the events follow.
    let gap = EventCursor {
        sequence: Sequence(before.sequence.get() + 1),
        ..before
    };
    let mut resumed = p.subscribe_with_snapshot(&all(Some(gap))).unwrap();
    assert!(resumed.started.snapshot_id.is_none());
    assert_eq!(resumed.recv().await.unwrap().event, event(1));
    assert_eq!(resumed.recv().await.unwrap().event, event(2));
}

#[path = "../shared-test-support/log_capture.rs"]
mod log_capture;

async fn resync_terminal(sub: &mut Subscription) -> EventEnvelope {
    loop {
        let envelope = sub
            .recv()
            .await
            .expect("subscription ended without a terminal");
        if matches!(
            envelope.event,
            UiEvent::Projection(ProjectionEvent::ResyncRequired { .. })
        ) {
            return envelope;
        }
    }
}
fn zero_removal(line: &log_capture::Line) {
    for field in [
        "threads_moved",
        "threads_gone",
        "runs_gone",
        "questions_gone",
        "approvals_gone",
        "receipts_gone",
    ] {
        assert_eq!(line.number(field), 0, "{field}: {line:?}");
    }
}
/// Failures of the model and body reads need a database whose tables go away.
fn drop_table(dir: &tempfile::TempDir, table: &str) {
    rusqlite::Connection::open(dir.path().join("host.db"))
        .unwrap()
        .execute(&format!("DROP TABLE {table}"), [])
        .unwrap();
}

#[tokio::test]
async fn an_explicit_invalidate_logs_the_epochs_a_subscriber_sees() {
    log_capture::install();
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let before = p.instance_epoch().get();
    p.invalidate();
    let terminal = resync_terminal(&mut sub).await;

    let line = log_capture::the_epoch_change(before);
    assert_eq!(line.text("reason"), "Explicit");
    assert_eq!(line.number("previous_epoch"), before);
    assert_eq!(line.number("epoch"), terminal.cursor.core_epoch.get());
    assert_eq!(line.number("epoch"), p.instance_epoch().get());
    assert_eq!(line.number("subscribers"), 1);
    assert_eq!(line.text("error_code"), "none");
    assert_eq!(line.number("dropped"), 0);
    zero_removal(&line);
}

#[tokio::test]
async fn bus_lag_logs_how_many_events_were_dropped() {
    log_capture::install();
    let (p, bus) = make(&tokio::runtime::Handle::current(), 1, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let before = p.instance_epoch().get();
    for n in 0..4 {
        bus.emit(wakeup(n));
    }
    let terminal = resync_terminal(&mut sub).await;

    let line = log_capture::the_epoch_change(before);
    assert_eq!(line.text("reason"), "BusLagged");
    assert!(line.number("dropped") >= 1, "{line:?}");
    assert_eq!(line.number("epoch"), terminal.cursor.core_epoch.get());
    assert_eq!(line.text("error_code"), "none");
    zero_removal(&line);
}

#[tokio::test]
async fn approval_lag_logs_how_many_changes_were_dropped() {
    log_capture::install();
    // The bus is large enough that only the approval channel (256) overflows.
    let (p, bus) = make(&tokio::runtime::Handle::current(), 4096, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let before = p.instance_epoch().get();
    let registry = ApprovalRegistry::for_bus(&bus);
    // Nothing reads the channel until this test awaits.
    let approvals: Vec<_> = (0..300)
        .map(|n| {
            registry
                .register(
                    sandbox::approval::ApprovalRequest {
                        kind: sandbox::approval::ApprovalWaitKind::Prepared,
                        run_id: "run",
                        thread_id: None,
                        tool_name: "shell",
                        call_id: &format!("call-{n}"),
                        input: None,
                    },
                    std::time::Duration::from_secs(3600),
                )
                .unwrap()
        })
        .collect();
    let terminal = resync_terminal(&mut sub).await;
    drop(approvals);

    let line = log_capture::the_epoch_change(before);
    assert_eq!(line.text("reason"), "ApprovalLagged");
    assert!(line.number("dropped") >= 1, "{line:?}");
    assert_eq!(line.number("epoch"), terminal.cursor.core_epoch.get());
    zero_removal(&line);
}

#[tokio::test]
async fn a_failed_model_read_logs_the_error_code_and_nothing_of_the_error() {
    log_capture::install();
    let (dir, _store, bus, runtime) = stored();
    let p = Projection::new(
        runtime,
        &tokio::runtime::Handle::current(),
        Default::default(),
    );
    p.configure(vec![(
        ProjectId::new("project-1").unwrap(),
        dir.path().to_path_buf(),
    )]);
    p.refresh().unwrap();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let before = p.instance_epoch().get();
    drop_table(&dir, "threads");
    bus.emit(wakeup(0));
    let terminal = resync_terminal(&mut sub).await;

    let line = log_capture::the_epoch_change(before);
    assert_eq!(line.text("reason"), "RefreshFailed");
    assert_eq!(line.text("error_code"), "StorageUnavailable");
    assert_eq!(line.number("epoch"), terminal.cursor.core_epoch.get());
    assert!(
        !line.rendered().contains("host.db") && !line.rendered().contains("no such table"),
        "{line:?}"
    );
    zero_removal(&line);
}

#[tokio::test]
async fn a_failed_body_read_logs_the_error_code() {
    log_capture::install();
    let (dir, _store, bus, runtime) = stored();
    let p = Projection::new(
        runtime,
        &tokio::runtime::Handle::current(),
        Default::default(),
    );
    p.configure(vec![(
        ProjectId::new("project-1").unwrap(),
        dir.path().to_path_buf(),
    )]);
    p.refresh().unwrap();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let before = p.instance_epoch().get();
    drop_table(&dir, "events");
    bus.emit(wakeup(0));
    let terminal = resync_terminal(&mut sub).await;

    let line = log_capture::the_epoch_change(before);
    assert_eq!(line.text("reason"), "BodiesFailed");
    assert_eq!(line.text("error_code"), "StorageUnavailable");
    assert_eq!(line.number("epoch"), terminal.cursor.core_epoch.get());
    zero_removal(&line);
}

#[tokio::test]
async fn a_scoped_revocation_is_logged_apart_from_an_epoch_change() {
    log_capture::install();
    let limits = SubscriptionLimits::default();
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, limits);
    let _scoped = p.subscribe_with_snapshot(&management(None)).unwrap();
    let _other = p.subscribe_with_snapshot(&all(None)).unwrap();
    let epoch = p.instance_epoch().get();
    p.state
        .lock()
        .unwrap()
        .revoke_scopes(&[SubscriptionScope::Management], limits);

    let lines = log_capture::scope_revocations(epoch);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].text("reason"), "QuestionScopeLost");
    assert_eq!(lines[0].number("subscribers"), 1);
    assert_eq!(lines[0].number("snapshots"), 1);
    assert_eq!(lines[0].level, tracing::Level::INFO);
    assert!(log_capture::epoch_changes(epoch).is_empty());
    assert_eq!(p.instance_epoch().get(), epoch);
}

#[tokio::test]
async fn a_scoped_revocation_that_only_expires_a_cut_is_logged_without_moving_the_cursor() {
    log_capture::install();
    let limits = SubscriptionLimits::default();
    let (p, _) = make(&tokio::runtime::Handle::current(), 64, limits);
    // The subscription is gone; its frozen cut is not.
    let scoped = p.subscribe_with_snapshot(&management(None)).unwrap();
    let cut = scoped.started.snapshot_id.clone().unwrap();
    drop(scoped);
    p.state.lock().unwrap().subscribers.clear();
    let epoch = p.instance_epoch().get();
    let sequence = p.state.lock().unwrap().sequence;
    p.state
        .lock()
        .unwrap()
        .revoke_scopes(&[SubscriptionScope::Management], limits);

    let lines = log_capture::scope_revocations(epoch);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].number("subscribers"), 0);
    assert_eq!(lines[0].number("snapshots"), 1);
    assert_eq!(lines[0].number("sequence"), sequence);
    assert_eq!(p.state.lock().unwrap().sequence, sequence);
    assert_eq!(
        p.snapshot_page(&cut, &PageRequest::default())
            .unwrap_err()
            .code,
        ErrorCode::ResyncRequired
    );
}

fn reasoning_delta(run: &str, text: &str) -> event_bus::MessageEvent {
    event_bus::MessageEvent::ReasoningDelta {
        run_id: Some(run.into()),
        delta: text.into(),
    }
}

fn tool_delta(
    run: &str,
    index: usize,
    call: Option<&str>,
    name: Option<&str>,
    arguments: &str,
) -> event_bus::MessageEvent {
    event_bus::MessageEvent::ToolCallDelta {
        run_id: Some(run.into()),
        index,
        call_id: call.map(str::to_owned),
        tool_name: name.map(str::to_owned),
        arguments_delta: arguments.into(),
    }
}

/// What a client that follows the replay shows for `run`: replacements applied in order,
/// each part removed by the event that takes it over.
fn client_view(p: &Projection, run: &str) -> Option<ComposingPreview> {
    let mut view = None;
    for entry in p.state.lock().unwrap().replay.iter() {
        match &entry.event {
            UiEvent::Conversation(ConversationEvent::ComposingChanged {
                run: changed,
                preview,
                ..
            }) if changed.as_str() == run => view = preview.clone(),
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message })
                if message.run.as_str() == run =>
            {
                match (message.role, &message.tool) {
                    (MessageRole::Assistant, _) => ComposingPreview::retire_text(&mut view),
                    (MessageRole::Reasoning, _) => ComposingPreview::retire_reasoning(&mut view),
                    (MessageRole::Tool, Some(tool)) => {
                        ComposingPreview::retire_tool(&mut view, &tool.call_id)
                    }
                    _ => {}
                }
            }
            UiEvent::Execution(ExecutionEvent::ToolStarted { tool })
                if tool.run.as_str() == run =>
            {
                ComposingPreview::retire_tool(&mut view, &tool.call_id)
            }
            _ => {}
        }
    }
    view
}

fn tool_names(preview: &Option<ComposingPreview>) -> Vec<String> {
    preview
        .iter()
        .flat_map(|preview| &preview.tools)
        .map(|tool| tool.call_id.clone().unwrap_or_default())
        .collect()
}

// Given: a run showing text, reasoning and two prepared calls
// When: each part's successor arrives in an order the bus and the scanner do not fix
// Then: the client's view loses exactly that part each time, later ticks send nothing
//       stale, and the host believes what the client shows
#[test]
fn each_successor_takes_over_only_its_own_part_and_nothing_stale_is_sent_afterwards() {
    use tokio::time::Instant;
    let (_rt, _dir, store, p, _clock, _bus) = activity_fixture();
    let now = Instant::now();
    let tick = shell_jobs::OUTPUT_INTERVAL;
    p.observe_composing(&Event::new(model_boundary("run")));
    p.observe_composing(&Event::new(reasoning_delta("run", "thinking")));
    p.observe_composing(&Event::new(body_delta("run", "answer")));
    p.observe_composing(&Event::new(tool_delta(
        "run",
        0,
        Some("call-a"),
        Some("shell"),
        "{",
    )));
    p.observe_composing(&Event::new(tool_delta(
        "run",
        1,
        Some("call-b"),
        Some("shell"),
        "{",
    )));
    p.flush_composing(now);
    let view = client_view(&p, "run").unwrap();
    assert_eq!(view.text.as_deref(), Some("answer"));
    assert_eq!(view.reasoning.as_ref().unwrap().text, "thinking");
    assert_eq!(tool_names(&Some(view)), ["call-a", "call-b"]);
    assert_eq!(
        composing_events(&p).len(),
        1,
        "one replacement for all parts"
    );

    // The reasoning row is committed first: only the reasoning goes.
    p.observe_composing(&Event::new(event_bus::MessageEvent::ReasoningCompleted {
        run_id: "run".into(),
        text: "thinking".into(),
    }));
    store
        .handle()
        .append_event(
            None,
            &Event::new(event_bus::MessageEvent::ReasoningCompleted {
                run_id: "run".into(),
                text: "thinking".into(),
            }),
        )
        .unwrap();
    p.advance_bodies().unwrap();
    let view = client_view(&p, "run");
    assert_eq!(view.as_ref().unwrap().text.as_deref(), Some("answer"));
    assert!(view.as_ref().unwrap().reasoning.is_none());
    assert_eq!(tool_names(&view), ["call-a", "call-b"]);
    let sent = composing_events(&p).len();
    p.flush_composing(now + tick * 2);
    assert_eq!(composing_events(&p).len(), sent, "nothing stale is resent");

    // One of the two calls starts: only that call goes.
    p.observe_activity(activity_start(
        "call-a",
        "shell",
        serde_json::json!({"command": "ls"}),
    ));
    let view = client_view(&p, "run");
    assert_eq!(tool_names(&view), ["call-b"]);
    assert_eq!(view.as_ref().unwrap().text.as_deref(), Some("answer"));
    p.flush_composing(now + tick * 4);
    assert_eq!(composing_events(&p).len(), sent);

    // The other call's row is committed before its start is seen; a late start brings
    // nothing back.
    store
        .handle()
        .append_event(None, &activity_done("call-b", 1500, false))
        .unwrap();
    p.advance_bodies().unwrap();
    let view = client_view(&p, "run");
    assert!(view.as_ref().unwrap().tools.is_empty());
    p.observe_activity(activity_start(
        "call-b",
        "shell",
        serde_json::json!({"command": "pwd"}),
    ));
    p.flush_composing(now + tick * 6);
    assert_eq!(
        client_view(&p, "run").unwrap().text.as_deref(),
        Some("answer")
    );
    assert_eq!(composing_events(&p).len(), sent);

    // The response is accepted: the text goes at once, and the last part's removal
    // leaves no preview, not an empty one.
    p.observe_composing(&Event::new(event_bus::MessageEvent::MessageCompleted {
        run_id: "run".into(),
        text: "answer".into(),
    }));
    assert_eq!(client_view(&p, "run"), None);
    assert_eq!(composing_events(&p).len(), sent + 1);
    p.flush_composing(now + tick * 8);
    assert_eq!(
        composing_events(&p).len(),
        sent + 1,
        "the host shows nothing either"
    );
}

// Given: a run that shows a call and a reasoning whose response has just been accepted
// When: the card, then the committed reasoning, take over
// Then: they stay on screen until then (no blank in between), and a fresh model call
//       drops whatever of the old one was left
#[test]
fn an_accepted_response_keeps_what_has_a_successor_until_the_successor_arrives() {
    use tokio::time::Instant;
    let (_rt, _dir, _store, p, _clock, _bus) = activity_fixture();
    let now = Instant::now();
    p.observe_composing(&Event::new(model_boundary("run")));
    p.observe_composing(&Event::new(reasoning_delta("run", "thinking")));
    p.observe_composing(&Event::new(body_delta("run", "answer")));
    p.observe_composing(&Event::new(tool_delta(
        "run",
        0,
        Some("call-a"),
        Some("shell"),
        "{",
    )));
    p.observe_composing(&Event::new(tool_delta(
        "run",
        1,
        None,
        Some("anonymous"),
        "{",
    )));
    p.flush_composing(now);
    p.observe_composing(&Event::new(event_bus::MessageEvent::ReasoningCompleted {
        run_id: "run".into(),
        text: "thinking".into(),
    }));
    p.observe_composing(&Event::new(event_bus::MessageEvent::MessageCompleted {
        run_id: "run".into(),
        text: "answer".into(),
    }));
    let view = client_view(&p, "run").unwrap();
    assert!(view.text.is_none(), "the text goes with the response");
    assert_eq!(view.reasoning.as_ref().unwrap().text, "thinking");
    assert_eq!(
        tool_names(&Some(view)),
        ["call-a"],
        "a call without an id has no successor"
    );
    let sent = composing_events(&p).len();
    p.flush_composing(now + shell_jobs::OUTPUT_INTERVAL * 2);
    assert_eq!(composing_events(&p).len(), sent);

    p.observe_composing(&Event::new(model_boundary("run")));
    assert_eq!(
        client_view(&p, "run"),
        None,
        "the next model call starts clean"
    );
    assert_eq!(composing_events(&p).len(), sent + 1);
}

// Given: a run streaming text, reasoning and a tool call in bursts
// When: the bursts arrive between ticks
// Then: each tick sends one replacement holding every part, at the existing interval,
//       and no raw fragment refreshes the models
#[tokio::test(start_paused = true)]
async fn mixed_fragment_bursts_become_one_replacement_per_tick_without_refreshing() {
    use tokio::time::Instant;
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let mut drained = p.model_event_batches.subscribe();
    let refreshes = p.model_refreshes.subscribe();
    p.state.lock().unwrap().models.runs.insert(
        "run".into(),
        RunSummary {
            id: RunId::new("run").unwrap(),
            thread: ThreadId::new("thread").unwrap(),
            parent_run: None,
            role: RunRole::Worker,
            phase: RunPhase::Running,
            waiting_kind: None,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            context: None,
            revision: Revision(1),
        },
    );
    p.observe_composing(&Event::new(model_boundary("run")));
    let receive = |event: EventEnvelope| match event.event {
        UiEvent::Conversation(ConversationEvent::ComposingChanged {
            preview: Some(preview),
            ..
        }) => preview,
        other => panic!("expected a preview, got {other:?}"),
    };
    bus.emit(Event::new(tool_delta(
        "run",
        0,
        Some("call"),
        Some("write_file"),
        "",
    )));
    bus.emit(Event::new(reasoning_delta("run", "plan ")));
    bus.emit(Event::new(reasoning_delta("run", "the edit")));
    bus.emit(Event::new(body_delta("run", "Editing")));
    let first = receive(sub.recv().await.unwrap());
    assert_eq!(first.text.as_deref(), Some("Editing"));
    assert_eq!(first.reasoning.as_ref().unwrap().text, "plan the edit");
    assert_eq!(
        first.tools[0].received_bytes.get(),
        0,
        "shown from its name, before any argument"
    );
    let started = Instant::now();
    for (burst, bytes) in [("{\"path\":", 8_u64), ("\"é.rs\"", 8 + 7)] {
        drained.borrow_and_update();
        bus.emit(Event::new(tool_delta("run", 0, None, None, burst)));
        bus.emit(Event::new(reasoning_delta("run", ".")));
        drained.changed().await.unwrap();
        let next = receive(sub.recv().await.unwrap());
        assert_eq!(next.tools[0].received_bytes.get(), bytes);
        assert!(next.reasoning.as_ref().unwrap().text.ends_with('.'));
        assert_eq!(next.text.as_deref(), Some("Editing"));
    }
    assert_eq!(Instant::now() - started, shell_jobs::OUTPUT_INTERVAL * 2);
    assert_eq!(*refreshes.borrow(), 0);
    assert_eq!(composing_events(&p).len(), 3);
}

mod cache_notice {
    use super::*;
    use event_bus::{
        CacheInputComponent, CacheInputDiagnosis, CacheInputOutcome, CacheMissDiagnosis,
        ProviderEvent, RequestPurpose,
    };
    use workbench_protocol::namespaces::execution::CacheMissReasonView;

    fn diagnosis(outcome: CacheInputOutcome) -> CacheInputDiagnosis {
        let unexpected = outcome == CacheInputOutcome::Unexpected;
        CacheInputDiagnosis {
            previous_request_id: Some("before".into()),
            outcome,
            changed: if unexpected {
                vec![CacheInputComponent::Tools]
            } else {
                Vec::new()
            },
            boundaries: Vec::new(),
            incomparable: Vec::new(),
            unexplained: if unexpected {
                vec![CacheInputComponent::Tools]
            } else {
                Vec::new()
            },
        }
    }

    fn started(
        request: &str,
        run: &str,
        purpose: RequestPurpose,
        input: Option<CacheInputDiagnosis>,
    ) -> Event {
        activity_at(
            ProviderEvent::RequestStarted {
                request_id: request.into(),
                provider: "p".into(),
                profile: None,
                protocol: "openai-chat-completions".into(),
                model: "m".into(),
                streaming: true,
                run_id: Some(run.into()),
                reasoning_effort: None,
                purpose: Some(purpose),
                cache_input: input,
            },
            1000,
        )
    }

    fn reused(
        request: &str,
        run: &str,
        purpose: RequestPurpose,
        input: CacheInputDiagnosis,
        drop: bool,
    ) -> Event {
        activity_at(
            ProviderEvent::CacheReuseObserved {
                request_id: request.into(),
                cache_read_tokens: 0,
                comparison: event_bus::CacheComparison::NoBaseline {
                    reason: event_bus::CacheBaselineMissing::NoPreviousRequest,
                },
                run_id: Some(run.into()),
                purpose: Some(purpose),
                diagnosis: Some(CacheMissDiagnosis {
                    input,
                    retention_drop: drop,
                    window_expired: false,
                }),
            },
            1100,
        )
    }

    fn ended(run: &str) -> Event {
        activity_at(
            event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id: run.into(),
                from: event_bus::AgentRunPhase::Running,
                to: event_bus::AgentRunPhase::Done,
                reason: None,
                waiting: None,
            },
            1200,
        )
    }

    fn drain(
        sub: &mut crate::subscriptions::Subscription,
    ) -> Vec<Option<workbench_protocol::namespaces::execution::CacheMissNoticeView>> {
        let mut seen = Vec::new();
        // Publication is synchronous, so what an observation published is already queued.
        while let Some(Some(envelope)) = futures_util::FutureExt::now_or_never(sub.recv()) {
            if let UiEvent::Execution(ExecutionEvent::CacheMissChanged { notice, .. }) =
                envelope.event
            {
                seen.push(notice);
            }
        }
        seen
    }

    // Given: Agent requests of one run
    // When: one changes an input nothing explains, then the next is ordinary, then a late
    //       completion of the flagged one arrives
    // Then: one notice appears (completion repeats it without a second event), the next
    //       request clears it, the late completion does not bring it back, and
    //       Expected / Incomparable / Stable requests and auxiliary purposes stay silent
    #[test]
    fn only_an_unexplained_agent_request_shows_one_notice_that_the_next_request_replaces() {
        let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
        let mut sub = p
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::Thread {
                    thread: ThreadId::new("thread").unwrap(),
                },
                after: None,
            })
            .unwrap();
        let mut other = p
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::Thread {
                    thread: ThreadId::new("other-thread").unwrap(),
                },
                after: None,
            })
            .unwrap();
        let agent = RequestPurpose::Agent;
        for quiet in [
            CacheInputOutcome::Stable,
            CacheInputOutcome::Expected,
            CacheInputOutcome::Incomparable,
        ] {
            p.observe_activity(started("quiet", "run", agent, Some(diagnosis(quiet))));
            p.observe_activity(reused("quiet", "run", agent, diagnosis(quiet), false));
        }
        p.observe_activity(started(
            "aux",
            "run",
            RequestPurpose::Compaction,
            Some(diagnosis(CacheInputOutcome::Unexpected)),
        ));
        p.observe_activity(started("no-handle", "run", agent, None));
        assert!(drain(&mut sub).is_empty(), "nothing quiet is shown");

        p.observe_activity(started(
            "bad",
            "run",
            agent,
            Some(diagnosis(CacheInputOutcome::Unexpected)),
        ));
        let shown = drain(&mut sub);
        assert_eq!(shown.len(), 1);
        let notice = shown[0].as_ref().unwrap();
        assert_eq!(notice.request_id, "bad");
        assert_eq!(notice.reason, CacheMissReasonView::UnexplainedInputChange);
        let text = serde_json::to_string(notice).unwrap();
        assert!(
            !text.contains("before"),
            "no diagnostic prose or ids beyond its own request"
        );
        p.observe_activity(reused(
            "bad",
            "run",
            agent,
            diagnosis(CacheInputOutcome::Unexpected),
            false,
        ));
        assert!(
            drain(&mut sub).is_empty(),
            "the same request is not announced twice"
        );

        p.observe_activity(started(
            "next",
            "run",
            agent,
            Some(diagnosis(CacheInputOutcome::Stable)),
        ));
        assert_eq!(drain(&mut sub), [None], "the next request clears it");
        p.observe_activity(reused(
            "bad",
            "run",
            agent,
            diagnosis(CacheInputOutcome::Unexpected),
            false,
        ));
        assert!(
            drain(&mut sub).is_empty(),
            "a late answer never overwrites a newer request"
        );

        p.observe_activity(started(
            "drop",
            "run",
            agent,
            Some(diagnosis(CacheInputOutcome::Stable)),
        ));
        p.observe_activity(reused(
            "drop",
            "run",
            agent,
            diagnosis(CacheInputOutcome::Stable),
            true,
        ));
        let shown = drain(&mut sub);
        assert_eq!(
            shown[0].as_ref().unwrap().reason,
            CacheMissReasonView::ReuseDropWithoutInputChange
        );
        p.observe_activity(ended("run"));
        let kept = p.subscribe_with_snapshot(&all(None)).unwrap();
        drop(kept);
        assert!(
            drain(&mut sub).is_empty(),
            "the last notice stays after the run ends"
        );
        p.observe_activity(started(
            "after",
            "run",
            agent,
            Some(diagnosis(CacheInputOutcome::Stable)),
        ));
        assert_eq!(drain(&mut sub), [None]);
        assert!(drain(&mut other).is_empty(), "another thread sees nothing");
    }
}

#[path = "projection/corrupt_rows_tests.rs"]
mod corrupt_rows;

#[path = "projection/compaction_tests.rs"]
mod compaction_live;

#[path = "projection/system_stats_tests.rs"]
mod system_stats;

#[path = "projection/refresh_sequence_tests.rs"]
mod refresh_sequence;

fn reminder_event(thread: &str, revision: u64) -> Event {
    Event::new(EventKind::ReminderChanged {
        thread_id: thread.into(),
        reminder_id: format!("reminder-{revision}"),
        revision,
    })
}

/// The revisions of the reminder notices the projection has published, in order.
fn replayed_reminders(p: &Projection) -> Vec<u64> {
    p.state
        .lock()
        .unwrap()
        .replay
        .iter()
        .filter_map(|entry| match &entry.event {
            UiEvent::Conversation(ConversationEvent::ReminderChanged { revision, .. }) => {
                Some(revision.0)
            }
            _ => None,
        })
        .collect()
}

/// Measurement, not a regression test: what a refresh that is blocked on its job
/// costs the event bus at its production capacity. Run it with
/// `cargo test --release -p workbench-host --lib -- --ignored --exact
/// projection::tests::measure_bus_lag_under_blocked_refresh --nocapture`.
/// The numbers are printed; nothing about time is asserted.
///
/// The sender is paced: `MT_BATCH` events (default 100), then `MT_PAUSE_US` microseconds
/// (default 1000) of sleep on its blocking thread, which is load pacing and not
/// synchronization. About 50-90k events/s is far above what a real core emits, yet below
/// what the receiver can take: unpaced (millions of events/s) the receiver lags even with
/// no refresh held, so such a burst would measure receive throughput, not the stall.
///
/// `MT_STALL=0` is the control: the same burst with no refresh held. It needs
/// `MT_DELTAS_ONLY=1` (every event a body delta) to be a clean control: the activity and
/// shell output events of the full mix lag the bus even with no refresh held, before and
/// after the read-ahead (by the model loop's guards, most likely because it stops reading
/// once 64 of them are pending during the 500 ms refresh cooldown), which the read-ahead
/// does not cover.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement"]
async fn measure_bus_lag_under_blocked_refresh() {
    const CYCLES: usize = 5;
    const BURST: usize = 12_000;
    const BUS_CAPACITY: usize = 4096;
    const RUNS: [&str; 4] = ["lane-run-0", "lane-run-1", "lane-run-2", "lane-run-3"];
    let knob = |name: &str, default: u64| -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let stall = knob("MT_STALL", 1) != 0;
    let deltas_only = knob("MT_DELTAS_ONLY", 0) != 0;
    let batch = knob("MT_BATCH", 100) as usize;
    let pause = std::time::Duration::from_micros(knob("MT_PAUSE_US", 1000));
    log_capture::install();
    let bus = Arc::new(EventBus::new(BUS_CAPACITY));
    let executor = Arc::new(tools::ToolExecutor::new(bus.clone()));
    let (dir, store, runtime) = stored_with_executor(&bus, executor);
    seed_run_models(
        &store,
        dir.path(),
        [
            ("lane-0", RUNS[0]),
            ("lane-1", RUNS[1]),
            ("lane-2", RUNS[2]),
            ("lane-3", RUNS[3]),
        ],
    );
    let p = Projection::new(
        runtime,
        &tokio::runtime::Handle::current(),
        Default::default(),
    );
    p.configure_projects(
        vec![(ProjectId::new("project").unwrap(), dir.path().to_path_buf())],
        Default::default(),
    )
    .unwrap();
    let mut drained = p.model_event_batches.subscribe();
    let first_epoch = p.instance_epoch().get();
    let (mut lagged_epochs, mut dropped_total, mut previews_seen) = (0, 0, 0);
    let mut refreshes = p.model_refreshes.subscribe();
    println!(
        "mode={} cycles={CYCLES} burst={BURST} bus_capacity={BUS_CAPACITY} batch={batch} pause_us={}",
        if stall { "stall" } else { "control" },
        pause.as_micros(),
    );
    for cycle in 0..CYCLES {
        let epoch_before = p.instance_epoch().get();
        let release = if stall {
            let (entered, release) = p.hold_next_refresh();
            bus.emit(wakeup(cycle));
            entered.await.unwrap();
            Some(release)
        } else {
            // The same wakeup, but its refresh is not held: wait until it is done, so
            // the burst meets an idle model task.
            let before = *refreshes.borrow_and_update();
            bus.emit(wakeup(cycle));
            refreshes.wait_for(|count| *count > before).await.unwrap();
            None
        };
        for run in RUNS {
            bus.emit(Event::new(model_boundary(run)));
        }
        // A different body in every cycle, so a preview of an earlier cycle (or the
        // notice that clears one) cannot pass for this cycle's.
        let body = char::from(b'a' + cycle as u8).to_string().repeat(40);
        // Emitted from a plain thread: a task that wakes the model task from a worker
        // leaves it in that worker's LIFO slot, which no other worker steals, so it
        // would not run until the producer yields. Real producers are not that tight.
        let producer = tokio::task::spawn_blocking({
            let (bus, body) = (bus.clone(), body.clone());
            move || {
                for n in 0..BURST {
                    let event = match n % 100 {
                        0..=93 => Event::new(body_delta(RUNS[n % 4], &body)),
                        _ if deltas_only => Event::new(body_delta(RUNS[n % 4], &body)),
                        94 | 95 => {
                            activity_start(&format!("c{cycle}-{n}"), "shell", serde_json::json!({}))
                        }
                        96 | 97 => activity_done(&format!("c{cycle}-{}", n - 2), 1500, false),
                        _ => shell_output_event(n as u64, &"x".repeat(512), "running"),
                    };
                    bus.emit(event);
                    // Spreads the load; it is not a synchronization point.
                    if n % batch == batch - 1 {
                        #[cfg_attr(
                            dylint_lib = "evorch_lints",
                            allow(
                                evorch_std_thread_sleep,
                                reason = "measurement load pacing on the sender's own thread, not a wait for completion"
                            )
                        )]
                        std::thread::sleep(pause);
                    }
                }
            }
        });
        let sent_at = std::time::Instant::now();
        producer.await.unwrap();
        let rate = BURST as f64 / sent_at.elapsed().as_secs_f64();
        if let Some(release) = release {
            release.send(()).unwrap();
        }
        let sentinel = cycle as u64 + 1;
        bus.emit(reminder_event("lane-0", sentinel));
        // The last event is processed once its notice is published.
        loop {
            drained.borrow_and_update();
            if replayed_reminders(&p).contains(&sentinel) {
                break;
            }
            drained.changed().await.unwrap();
        }
        p.flush_composing(
            tokio::time::Instant::now() + std::time::Duration::from_secs(3600 * (cycle as u64 + 1)),
        );
        let previewed = composing_replay(&p)
            .iter()
            .any(|(_, text)| text.as_deref().is_some_and(|text| text.contains(&body)));
        let mut reasons = Vec::new();
        let mut dropped = 0;
        for epoch in epoch_before..p.instance_epoch().get() {
            for line in log_capture::epoch_changes(epoch) {
                reasons.push(line.text("reason").to_owned());
                dropped += line.number("dropped");
            }
        }
        lagged_epochs += reasons.iter().filter(|r| *r == "BusLagged").count();
        dropped_total += dropped;
        previews_seen += usize::from(previewed);
        println!(
            "cycle={cycle} sent_per_s={rate:.0} epoch_changes={} reasons={reasons:?} dropped={dropped} sentinel=processed preview_of_this_cycle={}",
            reasons.len(),
            if previewed { "yes" } else { "no" },
        );
    }
    println!(
        "total: epoch_diff={} bus_lagged_epoch_changes={lagged_epochs} sum_dropped={dropped_total} cycles_with_preview={previews_seen}/{CYCLES}",
        p.instance_epoch().get() - first_epoch,
    );
}

fn filler_delta() -> Event {
    Event::new(event_bus::MessageEvent::ReasoningDelta {
        run_id: None,
        delta: "thinking".into(),
    })
}

#[test]
fn refresh_reads_the_bus_ahead_but_keeps_its_boundary_order() {
    let (rt, dir, store, p, _clock, bus) = activity_fixture();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    // The run exists in storage only: the refresh in flight reads it, the
    // compaction below belongs to it, and it is published after the refresh.
    seed_run_models(&store, dir.path(), [("new-thread", "new-run")]);
    let epoch = p.instance_epoch().get();
    let mut read_ahead = p.read_ahead.subscribe();
    let (entered, release) = p.hold_next_refresh();
    rt.block_on(async {
        bus.emit(activity_start("A", "shell", serde_json::json!({})));
        entered.await.unwrap();
        // More than the ring (128) holds, in chunks the batch limit would take whole.
        let mut read = 0;
        let mut emit = |events: Vec<Event>| {
            read += events.len();
            for event in events {
                bus.emit(event);
            }
            read
        };
        let chunks = [
            vec![
                reminder_event("thread", 1),
                Event::new(LifecycleEvent::RunProgress {
                    run_id: "new-run".into(),
                    activity: event_bus::RunActivity::Compaction,
                    compaction_operation_id: Some("op".into()),
                    context: None,
                }),
            ],
            (0..64).map(|_| filler_delta()).collect(),
            (0..64).map(|_| filler_delta()).collect(),
            (0..64).map(|_| filler_delta()).collect(),
            (0..64).map(|_| filler_delta()).collect(),
            vec![reminder_event("thread", 2)],
        ];
        for chunk in chunks {
            let total = emit(chunk);
            read_ahead.wait_for(|count| *count >= total).await.unwrap();
        }
    });
    assert_eq!(p.instance_epoch().get(), epoch, "reading ahead is no lag");
    assert_eq!(*p.model_refreshes.borrow(), 0, "the refresh is still held");

    release.send(()).unwrap();
    let seen = rt.block_on(async {
        let mut seen = Vec::new();
        loop {
            match sub.recv().await.expect("open subscription").event {
                UiEvent::Execution(ExecutionEvent::ToolStarted { .. }) => {
                    seen.push("ToolStarted".to_owned());
                }
                UiEvent::Conversation(ConversationEvent::ReminderChanged { revision, .. }) => {
                    seen.push(format!("ReminderChanged({})", revision.0));
                    if revision.0 == 2 {
                        break;
                    }
                }
                UiEvent::Conversation(ConversationEvent::CompactionChanged(change)) => {
                    seen.push(format!("CompactionChanged({})", change.run.as_str()));
                }
                UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                    panic!("unexpected resync: {reason:?}")
                }
                _ => {}
            }
        }
        seen
    });
    assert_eq!(
        seen,
        [
            "ToolStarted",
            "ReminderChanged(1)",
            "CompactionChanged(new-run)",
            "ReminderChanged(2)",
        ]
    );
    assert_eq!(p.instance_epoch().get(), epoch);
}

#[test]
fn a_full_read_ahead_keeps_what_it_read_and_leaves_loss_to_the_bus() {
    log_capture::install();
    let (rt, _dir, _store, p, _clock, bus) = activity_fixture();
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    p.read_ahead_limit.store(16, Ordering::Relaxed);
    let replay_before = p.state.lock().unwrap().replay.len();
    let before = p.instance_epoch().get();
    let mut read_ahead = p.read_ahead.subscribe();
    let mut drained = p.model_event_batches.subscribe();
    let (entered, release) = p.hold_next_refresh();
    let terminal = rt.block_on(async {
        bus.emit(activity_start("pre", "shell", serde_json::json!({})));
        entered.await.unwrap();
        for revision in 0..16 {
            bus.emit(reminder_event("thread", revision));
        }
        read_ahead.wait_for(|count| *count >= 16).await.unwrap();
        // The read-ahead is full: these stay in the ring (128), which overflows.
        for _ in 0..199 {
            bus.emit(filler_delta());
        }
        bus.emit(reminder_event("thread", 100));
        release.send(()).unwrap();
        let terminal = resync_terminal(&mut sub).await;
        loop {
            drained.borrow_and_update();
            if replayed_reminders(&p).contains(&100) {
                break;
            }
            drained.changed().await.unwrap();
        }
        terminal
    });
    assert_eq!(
        terminal.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::EpochChanged
        })
    );

    // The first change is the bus's own loss: everything read ahead was
    // processed before it, and nothing was lost on this side.
    let line = log_capture::the_epoch_change(before);
    assert_eq!(line.text("reason"), "BusLagged");
    // ToolStarted(pre) from the refresh, then the sixteen reminders read ahead.
    assert_eq!(line.number("replay_events"), replay_before as u64 + 17);
    assert_eq!(line.number("dropped"), 200 - 128);
    // A fault the bus re-emits after a lag may cost a further, smaller change.
    for epoch in before + 1..p.instance_epoch().get() {
        for line in log_capture::epoch_changes(epoch) {
            assert_eq!(line.text("reason"), "BusLagged");
            assert!(line.number("dropped") >= 1, "{line:?}");
        }
    }
    let state = p.state.lock().unwrap();
    assert!(state.activities.is_empty(), "the lag clears the activity");
}

fn bus_input_limits(events: usize, bytes: usize) -> AheadLimits {
    AheadLimits { events, bytes }
}

#[tokio::test]
async fn bus_input_serves_what_it_holds_before_the_receiver_in_bus_order() {
    let bus = EventBus::new(16);
    let mut input = BusInput::new(bus.subscribe());
    let limits = bus_input_limits(16, usize::MAX);
    for n in 0..3 {
        bus.emit(wakeup(n));
    }
    for _ in 0..2 {
        let result = input.receiver.recv().await;
        input.hold(result, limits);
    }
    bus.emit(wakeup(3));
    for n in 0..4 {
        assert_eq!(input.recv().await.unwrap().kind, wakeup(n).kind);
    }
}

#[tokio::test]
async fn bus_input_never_holds_more_than_the_count_limit() {
    let bus = EventBus::new(32);
    let mut input = BusInput::new(bus.subscribe());
    let limits = bus_input_limits(3, usize::MAX);
    for n in 0..10 {
        bus.emit(wakeup(n));
    }
    let mut keeps_reading = true;
    while input.has_room(limits) {
        let result = input.receiver.recv().await;
        keeps_reading = input.hold(result, limits);
    }
    assert!(!keeps_reading);
    assert_eq!(input.ahead.len(), 3);
    // What it did not read waits in the receiver, in order.
    for n in 0..10 {
        assert_eq!(input.recv().await.unwrap().kind, wakeup(n).kind);
    }
}

#[tokio::test]
async fn bus_input_keeps_a_lag_or_a_close_in_place_and_stops_reading() {
    let bus = EventBus::new(2);
    let mut input = BusInput::new(bus.subscribe());
    let limits = bus_input_limits(16, usize::MAX);
    for n in 0..5 {
        bus.emit(wakeup(n));
    }
    let lagged = input.receiver.recv().await;
    assert_eq!(lagged, Err(RecvError::Lagged(3)));
    assert!(!input.hold(lagged, limits), "no reading past a lag");
    assert!(!input.hold(Err(RecvError::Closed), limits));
    assert_eq!(input.ahead.len(), 2, "an error counts toward the limit");
    assert_eq!(input.recv().await, Err(RecvError::Lagged(3)));
    assert_eq!(input.recv().await, Err(RecvError::Closed));
    assert!(input.ahead.is_empty(), "both came from the held queue");
}

#[tokio::test]
async fn bus_input_goes_past_the_byte_budget_by_exactly_the_event_that_crossed_it() {
    let bus = EventBus::new(16);
    let mut input = BusInput::new(bus.subscribe());
    let size = ahead_size(&Ok(wakeup(0)));
    // Room for two whole events and a part of the third.
    let limits = bus_input_limits(usize::MAX, 2 * size + 1);
    for n in 0..5 {
        bus.emit(wakeup(n));
    }
    let mut reads = 0;
    while input.has_room(limits) {
        let result = input.receiver.recv().await;
        input.hold(result, limits);
        reads += 1;
    }
    assert_eq!(reads, 3);
    assert_eq!(input.ahead_bytes, 3 * size);
}

#[test]
fn ahead_size_counts_large_text_and_json_bodies() {
    use event_bus::{MessageEvent, ToolEvent};
    const BODY: usize = 32 * 1024;
    let text = "x".repeat(BODY);
    let held = |event: Event| ahead_size(&Ok(event));
    let delta = held(Event::new(MessageEvent::MessageDelta {
        run_id: Some("run".into()),
        delta: text.clone(),
    }));
    assert!(delta >= BODY, "{delta}");
    let output = held(shell_output_event(0, &text, "running"));
    assert!(output >= BODY, "{output}");
    let call_delta = held(Event::new(MessageEvent::ToolCallDelta {
        run_id: Some("run".into()),
        index: 0,
        call_id: None,
        tool_name: None,
        arguments_delta: text.clone(),
    }));
    assert!(call_delta >= BODY, "{call_delta}");
    // Kinds without a summed field count their serialized length, twice.
    let completed = held(Event::new(MessageEvent::MessageCompleted {
        run_id: "run".into(),
        text: text.clone(),
    }));
    assert!(completed >= 2 * BODY, "{completed}");
    let nested = serde_json::json!({ "a": { "b": [text.clone(), { "c": text }] } });
    let started = Event::new(ToolEvent::ToolStarted {
        run_id: Some("run".into()),
        call_id: "call".into(),
        parent_call_id: None,
        tool_name: "shell".into(),
        input: Some(nested),
    });
    let serialized = serde_json::to_vec(&started.kind).unwrap().len();
    assert!(held(started) >= 2 * serialized);
    assert!(ahead_size(&Err(RecvError::Closed)) > 0);
}

#[tokio::test]
async fn bus_input_returns_its_capacity_once_it_is_empty_again() {
    let bus = EventBus::new(8192);
    let mut input = BusInput::new(bus.subscribe());
    let limits = bus_input_limits(usize::MAX, usize::MAX);
    for n in 0..5000 {
        bus.emit(wakeup(n));
    }
    for _ in 0..5000 {
        let result = input.receiver.recv().await;
        input.hold(result, limits);
    }
    assert!(input.ahead.capacity() >= 5000);
    for _ in 0..5000 {
        input.recv().await.unwrap();
    }
    assert!(input.ahead.capacity() <= AHEAD_KEEP_CAPACITY);
    assert_eq!(input.ahead_bytes, 0);
}
