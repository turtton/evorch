//! How a read of the snapshot ends, told apart by what the person's window must do next:
//! read it again on this connection, treat it as the core's goodbye, or call it a failure.
//! The core is scripted on an in-memory pipe, and every wait is for a message it sends.
use super::*;
use workbench_client::fake::FakeServer;
use workbench_protocol::{
    envelope::{Control, ReplyPayload, ReplyResult, RequestBody},
    errors::{RetryAdvice, WorkbenchError},
    events::{CloseReason, EventCursor, ResyncReason, SnapshotItem, SubscriptionStarted},
    handshake::WireLimits,
    ids::{PageCursor, SnapshotId, SubscriptionId},
    namespaces::{ExecutionEvent, WorkspaceEvent, projection::ProjectionQuery},
    queries::SnapshotPage,
    views::{Page, RunPhase, ThreadState, ThreadSummary},
    wire::{InstanceEpoch, Nonce, Revision, Sequence, UnixMillis},
};

pub(super) const CUT: u64 = 40;

pub(super) fn cursor(sequence: u64) -> EventCursor {
    EventCursor {
        core_epoch: InstanceEpoch(7),
        sequence: Sequence(sequence),
    }
}

pub(super) fn thread(id: &str, title: &str) -> ThreadSummary {
    ThreadSummary {
        archived: false,
        pinned: false,
        tree: None,
        id: ThreadId::new(id).unwrap(),
        project: ProjectId::new("p").unwrap(),
        title: title.into(),
        state: ThreadState::Idle,
        lead_thread: None,
        branch_origin: None,
        lane: false,
        lane_delivery_scan_stalled: false,
        plan_progress: None,
        reminders: None,
        revision: Revision(1),
        updated_at: UnixMillis(0),
    }
}

pub(super) fn changed(sequence: u64, title: &str) -> EventEnvelope {
    EventEnvelope {
        subscription_id: SubscriptionId::new("s").unwrap(),
        cursor: cursor(sequence),
        caused_by_request_id: None,
        event: UiEvent::Workspace(WorkspaceEvent::ThreadChanged {
            thread: thread(&format!("event-{sequence}"), title),
        }),
    }
}

pub(super) fn committed(sequence: u64, text: &str) -> EventEnvelope {
    let message = serde_json::from_value(serde_json::json!({
        "thread": "t",
        "run": "r",
        "index": sequence.to_string(),
        "role": "assistant",
        "content": {"type": "inline", "payload": {"text": text}},
    }))
    .unwrap();
    EventEnvelope {
        subscription_id: SubscriptionId::new("s").unwrap(),
        cursor: cursor(sequence),
        caused_by_request_id: None,
        event: UiEvent::Conversation(
            workbench_protocol::namespaces::ConversationEvent::MessageCommitted { message },
        ),
    }
}

pub(super) fn ending(sequence: u64, event: ProjectionEvent) -> EventEnvelope {
    EventEnvelope {
        subscription_id: SubscriptionId::new("s").unwrap(),
        cursor: cursor(sequence),
        caused_by_request_id: None,
        event: UiEvent::Projection(event),
    }
}

fn items(prefix: &str, count: usize) -> Vec<SnapshotItem> {
    (0..count)
        .map(|n| SnapshotItem::Thread(thread(&format!("{prefix}-{n}"), "snapshot")))
        .collect()
}

fn page(prefix: &str, count: usize, next: Option<&str>) -> Page<SnapshotItem> {
    Page {
        items: items(prefix, count),
        next_cursor: next.map(|next| PageCursor::new(next).unwrap()),
        snapshot_revision: Revision(CUT),
    }
}

fn page_reply(prefix: &str, count: usize, next: Option<&str>) -> ReplyResult {
    ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
        ProjectionReply::Snapshot(SnapshotPage {
            snapshot_id: SnapshotId::new("cut").unwrap(),
            high_water: cursor(CUT),
            page: page(prefix, count, next),
        }),
    )))
}

/// A subscription whose first page of `first` items continues at `next`.
pub(super) async fn subscription(
    client: &WorkbenchClient,
    core: &mut FakeServer,
    first: usize,
    next: Option<&str>,
) -> Subscription {
    let subscribing = client.subscribe(Subscribe {
        scope: SubscriptionScope::All,
        after: None,
    });
    let answering = async {
        let request = core.recv_request().await.unwrap();
        assert!(
            matches!(request.body, RequestBody::Control(_)),
            "the subscribe is not a page query"
        );
        core.reply(
            &request.request_id,
            ReplyResult::Success(ReplyPayload::SubscriptionStarted(SubscriptionStarted {
                subscription_id: SubscriptionId::new("s").unwrap(),
                snapshot_id: Some(SnapshotId::new("cut").unwrap()),
                high_water: cursor(CUT),
                initial_page: Some(page("first", first, next)),
            })),
        );
    };
    tokio::join!(subscribing, answering).0.unwrap()
}

/// The page query the client asks for next: its limit and cursor.
async fn next_page_query(
    core: &mut FakeServer,
) -> (workbench_protocol::ids::RequestId, PageRequest) {
    let request = core.recv_request().await.unwrap();
    match request.body {
        RequestBody::Query(Query::Projection(ProjectionQuery::ReadSnapshot(query))) => {
            assert_eq!(query.snapshot_id.as_str(), "cut");
            (request.request_id, query.page)
        }
        other => panic!("a page query was expected, not {other:?}"),
    }
}

#[tokio::test]
async fn only_the_pages_after_the_first_are_asked_for_at_the_largest_size() {
    let (client, mut core) = tests::connect().await;
    let mut subscription = subscription(&client, &mut core, 50, Some("c1")).await;
    // A page the core cut short of the limit (a byte-heavy one) still continues.
    let sizes = [(200, Some("c2")), (150, Some("c3")), (7, None)];
    let progress = super::super::reread::Progress::default();
    let reading = snapshot_delivering(&client, &mut subscription, &progress);
    let answering = async {
        for (index, (count, next)) in sizes.into_iter().enumerate() {
            let (request_id, asked) = next_page_query(&mut core).await;
            assert_eq!(asked.limit, 200, "page {index}");
            assert_eq!(asked.cursor.unwrap().as_str(), format!("c{}", index + 1));
            core.reply(&request_id, page_reply(&format!("p{index}"), count, next));
        }
    };
    let (read, ()) = tokio::join!(reading, answering);
    let Ok((cache, _, read)) = read else {
        panic!("the snapshot is read in full");
    };
    assert_eq!(cache.threads.len(), 50 + 200 + 150 + 7);
    assert_eq!(read.pages, 4);
    assert_eq!(read.events, 0);
}

/// Runs a read of one continuation page while the core sends `events` first and then, if
/// it is given, `reply`.
async fn read_with(
    events: Vec<EventEnvelope>,
    reply: Option<ReplyResult>,
) -> (
    Result<(Cache, Vec<UiEvent>, Read), SnapshotFault>,
    Subscription,
) {
    let (client, mut core) = tests::connect().await;
    let mut subscription = subscription(&client, &mut core, 1, Some("c1")).await;
    let progress = super::super::reread::Progress::default();
    let reading = snapshot_delivering(&client, &mut subscription, &progress);
    let answering = async {
        let (request_id, _) = next_page_query(&mut core).await;
        for event in events {
            core.event(event);
        }
        if let Some(reply) = reply {
            core.reply(&request_id, reply);
        }
        core
    };
    let (read, _core) = tokio::join!(reading, answering);
    (read, subscription)
}

#[tokio::test]
async fn a_buffer_filled_to_its_limit_is_still_a_snapshot_and_its_events_apply_once() {
    let events = (CUT + 1..=CUT + 256)
        .map(|sequence| changed(sequence, "after the cut"))
        .collect();
    let (read, mut subscription) = read_with(events, Some(page_reply("last", 1, None))).await;
    let Ok((cache, delivered, read)) = read else {
        panic!("256 events fit");
    };
    assert_eq!(read.pages, 2);
    assert_eq!(read.events, 256);
    assert_eq!(delivered.len(), 256, "each event reaches the features once");
    assert_eq!(cache.cursor(), Some(cursor(CUT + 256)));
    for sequence in CUT + 1..=CUT + 256 {
        assert!(cache.threads.contains_key(&format!("event-{sequence}")));
    }
    assert!(
        !matches!(
            tokio::time::timeout(Duration::ZERO, subscription.next()).await,
            Ok(Some(_))
        ),
        "nothing was left in the stream to apply twice"
    );
}

#[tokio::test]
async fn one_event_over_the_buffer_is_a_resync_by_count_and_a_late_page_changes_nothing() {
    let events = (CUT + 1..=CUT + 257)
        .map(|sequence| changed(sequence, "after the cut"))
        .collect();
    let (read, _subscription) = read_with(events, None).await;
    let Err(SnapshotFault::Resync(cause, read)) = read else {
        panic!("257 events do not fit");
    };
    assert_eq!(cause, Cause::BufferEvents);
    assert_eq!(read.pages, 1);
    assert_eq!(
        read.events, 257,
        "what arrived, the event that did not fit included"
    );
    assert!(read.bytes > 0 && read.bytes <= SNAPSHOT_BUFFER_BYTES);
}

#[tokio::test]
async fn a_buffer_over_its_bytes_is_a_resync_by_bytes_long_before_its_count() {
    let heavy = "x".repeat(16 * 1024);
    let events = (CUT + 1..=CUT + 200)
        .map(|sequence| committed(sequence, &heavy))
        .collect();
    let (read, _subscription) = read_with(events, None).await;
    let Err(SnapshotFault::Resync(cause, read)) = read else {
        panic!(
            "2 MiB do not fit: {:?}",
            read.map(|(_, d, r)| (d.len(), r))
                .map_err(|e| e.to_string())
        );
    };
    assert_eq!(cause, Cause::BufferBytes);
    assert!(read.bytes > SNAPSHOT_BUFFER_BYTES);
    assert!(
        read.events < SNAPSHOT_BUFFER_EVENTS,
        "the byte limit came first: {}",
        read.events
    );
}

#[tokio::test]
async fn a_page_the_core_refuses_as_stale_is_a_resync_of_its_own() {
    let refused = ReplyResult::Error(WorkbenchError::new(
        ErrorCode::ResyncRequired,
        "snapshot expired or its epoch changed",
        RetryAdvice::AfterResync,
    ));
    let (read, _subscription) = read_with(vec![], Some(refused)).await;
    let Err(SnapshotFault::Resync(cause, read)) = read else {
        panic!("a stale page asks for a new cut");
    };
    assert_eq!(cause, Cause::ReadSnapshot);
    assert_eq!(read.pages, 1);
}

#[tokio::test]
async fn the_cores_word_that_arrived_with_a_refused_page_is_not_lost() {
    let refused = || {
        ReplyResult::Error(WorkbenchError::new(
            ErrorCode::ResyncRequired,
            "snapshot expired or its epoch changed",
            RetryAdvice::AfterResync,
        ))
    };
    let goodbye = ending(
        CUT + 1,
        ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::CoreShuttingDown,
        },
    );
    let (read, _subscription) = read_with(vec![goodbye], Some(refused())).await;
    let Err(SnapshotFault::Ended(events, _)) = read else {
        panic!("the goodbye is the core's word");
    };
    assert!(
        events
            .last()
            .is_some_and(|event| { auto_reconnect::is_orderly_shutdown(&event.event) })
    );

    let notice = ending(
        CUT + 1,
        ProjectionEvent::ResyncRequired {
            reason: ResyncReason::EpochChanged,
        },
    );
    let (read, _subscription) = read_with(vec![notice], Some(refused())).await;
    let Err(SnapshotFault::Ended(events, read)) = read else {
        panic!("the notice that ended the subscription is read first");
    };
    assert_eq!(events.len(), 1);
    assert_eq!(read.pages, 1);
}

#[tokio::test]
async fn an_ended_subscription_keeps_what_the_read_took_so_far() {
    let notice = ending(
        CUT + 3,
        ProjectionEvent::ResyncRequired {
            reason: ResyncReason::SlowSubscriber,
        },
    );
    let (read, _subscription) = read_with(vec![changed(CUT + 2, "before"), notice], None).await;
    let Err(SnapshotFault::Ended(events, read)) = read else {
        panic!("the core ended the subscription");
    };
    assert_eq!(read.pages, 1);
    assert_eq!(events.len(), 2, "what arrived, the ending last");
    assert!(events[1].event.ends_subscription());
}

#[tokio::test]
async fn faults_that_are_not_stale_stay_failures_and_are_not_read_again_in_place() {
    // A refusal that is no request to resync.
    let internal = ReplyResult::Error(WorkbenchError::new(
        ErrorCode::Internal,
        "internal",
        RetryAdvice::Never,
    ));
    let (read, _subscription) = read_with(vec![], Some(internal)).await;
    assert!(matches!(read, Err(SnapshotFault::Failed(_))));

    // A page of another cut.
    let other_cut = ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
        ProjectionReply::Snapshot(SnapshotPage {
            snapshot_id: SnapshotId::new("other").unwrap(),
            high_water: cursor(CUT),
            page: page("other", 1, None),
        }),
    )));
    let (read, _subscription) = read_with(vec![], Some(other_cut)).await;
    assert!(matches!(read, Err(SnapshotFault::Failed(_))));
}

#[tokio::test]
async fn only_a_standing_connection_and_the_cores_own_resync_notice_are_read_again_in_place() {
    let (client, mut core) = tests::connect().await;
    let shared = Arc::new(Mutex::new(Shared::default()));
    let notice =
        |reason| OpenFailed::Ended(vec![ending(1, ProjectionEvent::ResyncRequired { reason })]);
    let again = |failure: &OpenFailed| resyncable(failure, &client, &shared);

    for reason in [
        ResyncReason::EpochChanged,
        ResyncReason::SlowSubscriber,
        ResyncReason::CursorTooOld,
    ] {
        assert_eq!(again(&notice(reason)), Some(Cause::Core(reason)));
    }
    assert_eq!(
        again(&OpenFailed::Resync(Cause::BufferBytes)),
        Some(Cause::BufferBytes)
    );
    let goodbye = OpenFailed::Ended(vec![ending(
        1,
        ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::CoreShuttingDown,
        },
    )]);
    let removed = OpenFailed::Ended(vec![ending(
        1,
        ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::ScopeRemoved,
        },
    )]);
    for failure in [
        goodbye,
        removed,
        OpenFailed::Ended(vec![]),
        OpenFailed::Subscribe("refused".into()),
        OpenFailed::Snapshot("cut changed".into()),
    ] {
        assert_eq!(again(&failure), None);
    }

    // Once the transport is gone nothing is read again on it, whatever the reason.
    core.close();
    client.closed().await;
    assert_eq!(again(&notice(ResyncReason::EpochChanged)), None);
    assert_eq!(again(&OpenFailed::Resync(Cause::BufferEvents)), None);
}

pub(super) fn stop_command(thread: &str) -> Command {
    Command::Execution(workbench_protocol::namespaces::ExecutionCommand::StopChat(
        workbench_protocol::commands::StopChat::root_only(
            ThreadId::new(thread).unwrap(),
            RunId::new("run-1").unwrap(),
        ),
    ))
}

pub(super) fn stop_chat(thread: &str) -> Action {
    Action::Command {
        command: stop_command(thread),
        draft: Some((thread.into(), 1)),
    }
}

/// The Ping comes after the actor finishes handling the action. By then the
/// fake core has recorded and answered every command that action could send.
pub(super) async fn commands_sent_by_stop(
    client: &WorkbenchClient,
    core: &mut FakeServer,
    stream: &Subscription,
    shared: &Arc<Mutex<Shared>>,
    ctx: &egui::Context,
    thread: &str,
) -> Vec<Command> {
    let handling = async {
        dispatch_live_action(
            client,
            stream,
            shared,
            ctx,
            &mut Vec::new(),
            Action::Command {
                command: stop_command(thread),
                draft: None,
            },
        )
        .await;
        client.ping(Nonce(1)).await.unwrap();
    };
    let recording = async {
        let mut commands = Vec::new();
        loop {
            let request = core.recv_request().await.unwrap();
            let payload = match request.body {
                RequestBody::Command(command) => {
                    commands.push(command);
                    ReplyPayload::Command(CommandReply::accepted())
                }
                RequestBody::Control(Control::Ping { nonce }) => {
                    core.reply(
                        &request.request_id,
                        ReplyResult::Success(ReplyPayload::Pong { nonce }),
                    );
                    return commands;
                }
                other => panic!("expected the stop command or the fence, got {other:?}"),
            };
            core.reply(&request.request_id, ReplyResult::Success(payload));
        }
    };
    tokio::join!(handling, recording).1
}

#[tokio::test]
async fn a_stop_from_the_backlog_of_an_ended_subscription_is_not_sent() {
    let (client, mut core) = tests::connect_with_limits(
        7,
        WireLimits {
            subscription_queue_events: 2,
            ..WireLimits::default()
        },
    )
    .await;
    let mut stream = subscription(&client, &mut core, 1, None).await;
    let shared = Arc::new(Mutex::new(Shared::default()));
    let ctx = egui::Context::default();
    let (cache, caps, delivered) = new_cut();
    shared
        .lock()
        .unwrap()
        .begin_session(cache, caps, &delivered, Vec::new());

    let run = |sequence, phase| EventEnvelope {
        subscription_id: stream.id().clone(),
        cursor: cursor(sequence),
        caused_by_request_id: None,
        event: UiEvent::Execution(ExecutionEvent::RunChanged {
            run: serde_json::from_value(serde_json::json!({
                "id": "r",
                "thread": "first-0",
                "role": "worker",
                "phase": phase,
                "revision": sequence.to_string(),
            }))
            .unwrap(),
        }),
    };
    // The reader receives the stopped root before the GUI drains the active one.
    for (offset, phase) in [(1, "running"), (2, "cancelled"), (3, "cancelled")] {
        core.event(run(CUT + offset, phase));
    }
    let unsubscribe = core.recv_request().await.unwrap();
    assert_eq!(
        unsubscribe.body,
        RequestBody::Control(Control::Unsubscribe {
            subscription_id: stream.id().clone()
        })
    );
    core.reply(
        &unsubscribe.request_id,
        ReplyResult::Success(ReplyPayload::Unsubscribed {
            subscription_id: stream.id().clone(),
        }),
    );

    // The oldest delta can still be on screen, and the resync marker is behind
    // another delta. An action selected between these updates must not get through.
    let first = stream.next().await.unwrap();
    assert_eq!(first.cursor, cursor(CUT + 1));
    assert!(shared.lock().unwrap().deliver_event(first));
    assert_eq!(
        shared.lock().unwrap().cache.runs["r"].phase,
        RunPhase::Running
    );
    let stale_commands =
        commands_sent_by_stop(&client, &mut core, &stream, &shared, &ctx, "first-0").await;
    assert!(
        stale_commands.is_empty(),
        "a stop on the old cut reached the core: {stale_commands:?}"
    );
    let second = stream.next().await.unwrap();
    assert_eq!(second.cursor, cursor(CUT + 2));
    assert!(matches!(
        stream.next().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::SlowSubscriber
        })
    ));

    let fresh = subscription(&client, &mut core, 1, None).await;
    let (cache, caps, delivered) = new_cut();
    shared
        .lock()
        .unwrap()
        .begin_session(cache, caps, &delivered, Vec::new());
    let fresh_commands =
        commands_sent_by_stop(&client, &mut core, &fresh, &shared, &ctx, "first-0").await;
    assert_eq!(fresh_commands, [stop_command("first-0")]);
}

// Given: a Stop the window sent for a root and its drafts, and a core that refuses it as a
//        target that changed
// When: the actor handles it
// Then: the connection is told to read the session again, nothing else is sent (the Stop is
//       not sent again), the draft is kept, and the reason is the status the new session
//       shows, once
#[tokio::test]
async fn a_stop_refused_for_a_changed_target_rereads_the_session_and_is_not_sent_again() {
    let (client, mut core) = tests::connect().await;
    let stream = subscription(&client, &mut core, 1, None).await;
    let shared = Arc::new(Mutex::new(Shared::default()));
    let ctx = egui::Context::default();
    let (cache, caps, delivered) = new_cut();
    {
        let mut state = shared.lock().unwrap();
        state.begin_session(cache, caps, &delivered, Vec::new());
        state.drafts.insert(
            "first-0".into(),
            crate::core_client::Draft {
                text: "keep me".into(),
                revision: 1,
                ..Default::default()
            },
        );
    }
    let handling = async {
        let handled = dispatch_live_action(
            &client,
            &stream,
            &shared,
            &ctx,
            &mut Vec::new(),
            stop_chat("first-0"),
        )
        .await;
        client.ping(Nonce(1)).await.unwrap();
        handled
    };
    let refusing = async {
        let mut commands = Vec::new();
        loop {
            let request = core.recv_request().await.unwrap();
            match request.body {
                RequestBody::Command(command) => {
                    commands.push(command);
                    core.reply(
                        &request.request_id,
                        ReplyResult::Error(WorkbenchError::stop_target_changed()),
                    );
                }
                RequestBody::Control(Control::Ping { nonce }) => {
                    core.reply(
                        &request.request_id,
                        ReplyResult::Success(ReplyPayload::Pong { nonce }),
                    );
                    return commands;
                }
                other => panic!("expected the stop command or the fence, got {other:?}"),
            }
        }
    };
    let (handled, commands) = tokio::join!(handling, refusing);
    assert!(matches!(handled, Dispatched::StopTargetChanged));
    assert_eq!(commands, [stop_command("first-0")], "the Stop is sent once");
    let (cache, caps, delivered) = new_cut();
    let mut state = shared.lock().unwrap();
    assert_eq!(state.drafts["first-0"].text, "keep me");
    assert_eq!(state.status, STOP_TARGET_CHANGED);
    // The one-column Web has no footer: the same reason is kept for its banner.
    assert_eq!(state.stop_notice.as_deref(), Some(STOP_TARGET_CHANGED));
    state.begin_session(cache, caps, &delivered, Vec::new());
    assert_eq!(
        state.status, STOP_TARGET_CHANGED,
        "the reason survives the new session"
    );
    assert_eq!(
        state.stop_notice.as_deref(),
        Some(STOP_TARGET_CHANGED),
        "the banner stays until it is dismissed"
    );
    assert_eq!(state.refusal_notice, None);
    let (cache, caps, delivered) = new_cut();
    state.begin_session(cache, caps, &delivered, Vec::new());
    assert_eq!(state.status, crate::core_client::CONNECTED);
}

pub(super) fn new_cut() -> (
    Cache,
    Vec<workbench_protocol::handshake::Capability>,
    Vec<UiEvent>,
) {
    let mut cache = Cache::default();
    cache.at(cursor(CUT));
    (cache, Vec::new(), Vec::new())
}

#[tokio::test]
async fn what_was_queued_on_the_replaced_cut_is_refused_before_the_new_one_is_installed() {
    let (tx, mut rx) = mpsc::channel(8);
    let shared = Arc::new(Mutex::new(Shared::default()));
    let ctx = egui::Context::default();
    shared.lock().unwrap().sending.insert("old".into());
    let projection = shared.lock().unwrap().projection;
    // Made on the old cut, still in the queue when the new one is ready.
    tx.send(stop_chat("old")).await.unwrap();
    tx.send(Action::History(ThreadId::new("old").unwrap(), None, false))
        .await
        .unwrap();

    let late = install(&shared, &ctx, &mut rx, true, Vec::new(), new_cut());
    assert!(late.is_none());
    {
        let shared = shared.lock().unwrap();
        assert_eq!(
            shared.projection,
            projection + 1,
            "the new cut is installed"
        );
        assert!(
            !shared.sending.contains("old"),
            "the command was refused, so its input is free to be sent again by the person"
        );
    }
    assert!(
        rx.try_recv().is_err(),
        "nothing of the old cut is left to send"
    );

    // What the person does on the new cut is queued and reaches the actor as usual.
    tx.send(stop_chat("new")).await.unwrap();
    assert!(matches!(rx.try_recv(), Ok(Action::Command { .. })));
}

#[tokio::test]
async fn a_reconnect_or_a_shutdown_in_the_queue_at_install_is_not_dropped() {
    let ctx = egui::Context::default();
    for (queued, expected) in [
        (vec![Action::Reconnect], "reconnect"),
        (vec![Action::Shutdown], "shutdown"),
        (vec![Action::Shutdown, Action::Reconnect], "shutdown"),
        (vec![Action::Reconnect, Action::Shutdown], "shutdown"),
    ] {
        let (tx, mut rx) = mpsc::channel(8);
        let shared = Arc::new(Mutex::new(Shared::default()));
        for action in queued {
            tx.send(action).await.unwrap();
        }
        let late = install(&shared, &ctx, &mut rx, true, Vec::new(), new_cut());
        let name = match late {
            Some(Action::Reconnect) => "reconnect",
            Some(Action::Shutdown) => "shutdown",
            _ => "none",
        };
        assert_eq!(name, expected);
    }
}

#[tokio::test]
async fn nothing_is_taken_from_the_queue_when_no_cut_is_replaced() {
    let (tx, mut rx) = mpsc::channel(8);
    let shared = Arc::new(Mutex::new(Shared::default()));
    let ctx = egui::Context::default();
    tx.send(stop_chat("t")).await.unwrap();
    let late = install(&shared, &ctx, &mut rx, false, Vec::new(), new_cut());
    assert!(late.is_none());
    assert!(matches!(rx.try_recv(), Ok(Action::Command { .. })));
}

fn read_of(tag: u64) -> FeatureAction {
    FeatureAction {
        feature: FeatureId::Workspace,
        tag,
        request: FeatureRequest::Query(Query::Lifecycle(
            workbench_protocol::namespaces::lifecycle::LifecycleQuery::Restart(
                workbench_protocol::namespaces::lifecycle::restart::RestartQuery::Targets,
            ),
        )),
    }
}

fn state_telling(told: &Arc<Mutex<Vec<String>>>) -> Arc<Mutex<Shared>> {
    let shared = Arc::new(Mutex::new(Shared::default()));
    shared
        .lock()
        .unwrap()
        .features
        .install(Box::new(super::catch_up_tests::Probe(told.clone())));
    shared
}

#[tokio::test]
async fn a_read_in_the_queue_at_install_is_kept_for_the_new_cut_and_not_refused() {
    let (tx, mut rx) = mpsc::channel(8);
    let told = Arc::new(Mutex::new(Vec::new()));
    let shared = state_telling(&told);
    let ctx = egui::Context::default();
    shared
        .lock()
        .unwrap()
        .begin_resync_at(web_time::Instant::now());
    // Made on the old cut, still in the queue when the new one is ready.
    for tag in [1, 2] {
        tx.send(Action::Feature(read_of(tag))).await.unwrap();
    }

    let late = install(&shared, &ctx, &mut rx, true, Vec::new(), new_cut());
    assert!(late.is_none());
    assert!(told.lock().unwrap().is_empty(), "no read was refused");
    let held = std::mem::take(&mut shared.lock().unwrap().held_queries);
    assert_eq!(
        held.iter().map(|action| action.tag).collect::<Vec<_>>(),
        [1, 2],
        "both are kept, in order, for the connection to send"
    );
}

#[tokio::test]
async fn a_held_read_is_refused_when_the_connection_is_really_lost() {
    let told = Arc::new(Mutex::new(Vec::new()));
    let shared = state_telling(&told);
    {
        let mut state = shared.lock().unwrap();
        state.begin_resync_at(web_time::Instant::now());
        refuse_in(&mut state, Action::Feature(read_of(5)));
        assert!(told.lock().unwrap().is_empty(), "held, not refused");
        state.disconnect();
        assert!(state.held_queries.is_empty());
    }
    assert_eq!(
        *told.lock().unwrap(),
        ["reply 5 not read: disconnected"],
        "its owner is told once, as for any lost connection"
    );
}

#[tokio::test]
async fn a_read_is_still_refused_when_no_cut_is_replaced() {
    let told = Arc::new(Mutex::new(Vec::new()));
    let shared = state_telling(&told);
    refuse_in(&mut shared.lock().unwrap(), Action::Feature(read_of(6)));
    assert_eq!(*told.lock().unwrap(), ["reply 6 not read: disconnected"]);
}

/// A subscription the reader has already ended (its queue overflowed) while the actor has not
/// yet read the events that say so: a read queued before any resync was begun is taken in
/// between. Returns once `stream.end()` is known and `syncing()` is still false.
async fn ended_before_it_is_read() -> (
    WorkbenchClient,
    FakeServer,
    Subscription,
    Arc<Mutex<Shared>>,
    Arc<Mutex<Vec<String>>>,
) {
    let (client, mut core) = tests::connect_with_limits(
        7,
        WireLimits {
            subscription_queue_events: 2,
            ..WireLimits::default()
        },
    )
    .await;
    let stream = subscription(&client, &mut core, 1, None).await;
    let told = Arc::new(Mutex::new(Vec::new()));
    let shared = state_telling(&told);
    let (cache, caps, delivered) = new_cut();
    shared
        .lock()
        .unwrap()
        .begin_session(cache, caps, &delivered, Vec::new());
    for sequence in 1..=3 {
        core.event(changed(CUT + sequence, "behind"));
    }
    let unsubscribe = core.recv_request().await.unwrap();
    assert!(matches!(
        unsubscribe.body,
        RequestBody::Control(Control::Unsubscribe { .. })
    ));
    core.reply(
        &unsubscribe.request_id,
        ReplyResult::Success(ReplyPayload::Unsubscribed {
            subscription_id: stream.id().clone(),
        }),
    );
    // The first event is read; the reader already holds the end behind it.
    let mut stream = stream;
    let first = stream.next().await.unwrap();
    assert!(shared.lock().unwrap().deliver_event(first));
    assert!(stream.end().is_some(), "the reader knows the end");
    assert!(!shared.lock().unwrap().syncing(), "the actor does not yet");
    (client, core, stream, shared, told)
}

fn targets_reply() -> ReplyResult {
    ReplyResult::Success(ReplyPayload::Query(QueryReply::Lifecycle(
        workbench_protocol::namespaces::lifecycle::LifecycleReply::Restart(
            workbench_protocol::namespaces::lifecycle::restart::RestartReply::Targets(
                workbench_protocol::namespaces::lifecycle::restart::RestartTargets {
                    core_epoch: workbench_protocol::wire::InstanceEpoch(7),
                    revision: Revision(1),
                    targets: Vec::new(),
                    truncated: false,
                },
            ),
        ),
    )))
}

// Given: a read queued before any resync, taken by the actor after the reader recorded the end
//        of the subscription and before the actor processed the events that say why
// When: the end turns out to be a resync, and the new cut is installed
// Then: the read is neither refused nor sent before the install, is sent once after it, and
//       its owner is told it was read
#[tokio::test]
async fn a_read_taken_after_the_reader_saw_the_end_and_before_the_actor_did_is_sent_once_after_the_install()
 {
    let (client, mut core, stream, shared, told) = ended_before_it_is_read().await;
    let ctx = egui::Context::default();
    let dispatched = dispatch_live_action(
        &client,
        &stream,
        &shared,
        &ctx,
        &mut Vec::new(),
        Action::Feature(read_of(7)),
    )
    .await;
    assert!(matches!(dispatched, Dispatched::Done));
    assert!(replies(&told).is_empty(), "not refused: {told:?}");
    assert_eq!(shared.lock().unwrap().held_queries.len(), 1);

    // The actor learns it is a resync, and the new cut is installed.
    shared
        .lock()
        .unwrap()
        .begin_resync_at(web_time::Instant::now());
    let (_tx, mut rx) = mpsc::channel(1);
    assert!(install(&shared, &ctx, &mut rx, true, Vec::new(), new_cut()).is_none());
    let held = std::mem::take(&mut shared.lock().unwrap().held_queries);
    assert_eq!(held.len(), 1);
    let sending = async {
        for action in held {
            send_feature(&client, &shared, &ctx, &mut Vec::new(), action).await;
        }
        client.ping(Nonce(1)).await.unwrap();
    };
    let serving = async {
        let mut reads = 0;
        loop {
            let request = core.recv_request().await.unwrap();
            match request.body {
                RequestBody::Query(_) => {
                    reads += 1;
                    core.reply(&request.request_id, targets_reply());
                }
                RequestBody::Control(Control::Ping { nonce }) => {
                    core.reply(
                        &request.request_id,
                        ReplyResult::Success(ReplyPayload::Pong { nonce }),
                    );
                    return reads;
                }
                other => panic!("unexpected request {other:?}"),
            }
        }
    };
    let (_, reads) = tokio::join!(sending, serving);
    assert_eq!(reads, 1, "sent once");
    assert_eq!(replies(&told), ["reply 7 read"]);
}

// Given: the same read, and an end of the subscription that is a loss of the connection
// When: the actor disconnects
// Then: the read is refused once, as for any lost connection
#[tokio::test]
async fn a_read_taken_after_the_reader_saw_the_end_is_refused_when_it_was_a_loss() {
    let (client, _core, stream, shared, told) = ended_before_it_is_read().await;
    let ctx = egui::Context::default();
    dispatch_live_action(
        &client,
        &stream,
        &shared,
        &ctx,
        &mut Vec::new(),
        Action::Feature(read_of(8)),
    )
    .await;
    assert!(replies(&told).is_empty());
    shared.lock().unwrap().disconnect();
    assert_eq!(replies(&told), ["reply 8 not read: disconnected"]);
}

fn replies(told: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    let told = told.lock().unwrap();
    told.iter()
        .filter(|told| told.starts_with("reply"))
        .cloned()
        .collect()
}
