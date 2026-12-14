//! Events the reader already holds are published together; what is done on a cut that is being
//! replaced is not sent; how a run of events that ends the subscription is told apart. The
//! core is scripted on an in-memory pipe, and every wait is for a message it sends.
use super::resync_tests::{
    CUT, changed, commands_sent_by_stop, committed, cursor, ending, new_cut, stop_chat,
    stop_command, subscription,
};
use super::*;
use crate::core_client::features::{FeatureAction, FeatureRequest};
use web_time::Instant;
use workbench_client::fake::FakeServer;
use workbench_protocol::{
    envelope::{Control, ReplyPayload, ReplyResult, RequestBody},
    events::{CloseReason, ResyncReason},
    wire::Nonce,
};

/// Records, in order, the titles of the thread changes the workspace feature is given.
pub(super) struct Probe(pub(super) Arc<Mutex<Vec<String>>>);

impl super::super::features::Feature for Probe {
    fn id(&self) -> FeatureId {
        FeatureId::Workspace
    }
    fn title(&self) -> &'static str {
        "probe"
    }
    fn event(&mut self, event: &UiEvent) {
        if let UiEvent::Workspace(workbench_protocol::namespaces::WorkspaceEvent::ThreadChanged {
            thread,
        }) = event
        {
            self.0.lock().unwrap().push(thread.title.clone());
        }
    }
    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let outcome = match reply {
            FeatureReply::Command(Ok(_)) => "applied".to_owned(),
            FeatureReply::Command(Err(_)) => "refused".to_owned(),
            FeatureReply::Query(Ok(_)) => "read".to_owned(),
            FeatureReply::Query(Err(error)) => format!("not read: {}", error.message),
        };
        self.0
            .lock()
            .unwrap()
            .push(format!("reply {tag} {outcome}"));
    }
}

struct World {
    client: WorkbenchClient,
    core: FakeServer,
    stream: Subscription,
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
    log: Arc<Mutex<Vec<String>>>,
}

async fn world() -> World {
    let (client, mut core) = tests::connect().await;
    let stream = subscription(&client, &mut core, 1, None).await;
    let shared = Arc::new(Mutex::new(Shared::default()));
    let log = Arc::new(Mutex::new(Vec::new()));
    {
        let mut state = shared.lock().unwrap();
        let (cache, caps, delivered) = new_cut();
        state.begin_session(cache, caps, &delivered, Vec::new());
        state.features.install(Box::new(Probe(log.clone())));
    }
    World {
        client,
        core,
        stream,
        shared,
        ctx: egui::Context::default(),
        log,
    }
}

impl World {
    /// Returns once the reader holds every event the core sent before: the answer to a Ping
    /// comes after them on the same connection.
    async fn received(&mut self) {
        let pinging = self.client.ping(Nonce(1));
        let answering = async {
            let request = self.core.recv_request().await.unwrap();
            self.core.reply(
                &request.request_id,
                ReplyResult::Success(ReplyPayload::Pong { nonce: Nonce(1) }),
            );
        };
        tokio::join!(pinging, answering).0.unwrap();
    }

    fn apply(&self, events: Vec<EventEnvelope>, orderly: bool) -> catch_up::Applied {
        let mut applied = None;
        update(&self.shared, &self.ctx, |s| {
            applied = Some(catch_up::apply(
                |s| stands_in(&self.client, s),
                s,
                events,
                orderly,
                Instant::now(),
            ));
        });
        applied.unwrap()
    }

    fn titles(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

// Given: one event ready, and then none
// When: the reader is read
// Then: the one is returned without waiting for more
#[tokio::test]
async fn a_single_ready_event_is_not_held_for_more() {
    let mut world = world().await;
    world.core.event(changed(CUT + 1, "alone"));
    world.received().await;
    let events = world.stream.next_ready().await.unwrap();
    assert_eq!(events.len(), 1);
    let pending = {
        let mut next = std::pin::pin!(world.stream.next_ready());
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(next.as_mut(), cx).is_pending())
        })
        .await
    };
    assert!(pending, "nothing more is ready, and the read does not end");
    world.apply(events, false);
    assert_eq!(world.titles(), ["alone"]);
}

// Given: a cut being replaced
// When: a command, a feature command and a stop reach the actor
// Then: none reaches the core, the person is told it was not sent, and a feature that asked is
//       told it was refused
#[tokio::test]
async fn the_actor_sends_nothing_while_the_cut_is_replaced() {
    let mut world = world().await;
    world.shared.lock().unwrap().begin_resync_at(Instant::now());
    let sent = commands_sent_by_stop(
        &world.client,
        &mut world.core,
        &world.stream,
        &world.shared,
        &world.ctx,
        "first-0",
    )
    .await;
    assert!(sent.is_empty(), "sent from a cut being replaced: {sent:?}");
    assert_eq!(
        world.shared.lock().unwrap().status,
        crate::core_client::NOT_SENT_SYNCING
    );

    let handling = async {
        dispatch_live_action(
            &world.client,
            &world.stream,
            &world.shared,
            &world.ctx,
            &mut Vec::new(),
            Action::Feature(FeatureAction {
                feature: FeatureId::Workspace,
                tag: 9,
                request: FeatureRequest::Command(stop_command("first-0")),
            }),
        )
        .await;
        world.client.ping(Nonce(2)).await.unwrap();
    };
    let recording = async {
        let request = world.core.recv_request().await.unwrap();
        assert!(
            matches!(request.body, RequestBody::Control(Control::Ping { .. })),
            "only the fence reaches the core"
        );
        world.core.reply(
            &request.request_id,
            ReplyResult::Success(ReplyPayload::Pong { nonce: Nonce(2) }),
        );
    };
    tokio::join!(handling, recording);
    assert!(world.titles().contains(&"reply 9 refused".to_owned()));
}

// Given: an action refused on a cut being replaced, and the same on a lost connection
// When: it is refused
// Then: the first says only that it was not sent
#[test]
fn a_refusal_while_the_cut_is_replaced_does_not_speak_of_a_lost_connection() {
    let mut state = Shared::default();
    state.begin_resync_at(Instant::now());
    refuse_in(&mut state, stop_chat("t"));
    assert_eq!(state.status, crate::core_client::NOT_SENT_SYNCING);
    assert!(!state.status.contains("disconnect"));
    let mut lost = Shared::default();
    refuse_in(&mut lost, stop_chat("t"));
    assert_eq!(lost.status, NOT_SENT);
}

fn closed(sequence: u64, reason: CloseReason) -> EventEnvelope {
    ending(sequence, ProjectionEvent::SubscriptionClosed { reason })
}

// Given: events and then the core's resync notice in one run, on a connection that stands
// When: they are applied
// Then: the events before it are applied, the notice is not, and the cut is marked as being
//       replaced
#[tokio::test]
async fn a_resync_notice_after_events_applies_them_and_starts_the_replacement() {
    for reason in [ResyncReason::SlowSubscriber, ResyncReason::EpochChanged] {
        let world = world().await;
        let events = vec![
            changed(CUT + 1, "before"),
            ending(CUT + 2, ProjectionEvent::ResyncRequired { reason }),
            changed(CUT + 3, "after"),
        ];
        let applied = world.apply(events, false);
        assert!(matches!(applied.end, Some(catch_up::End::Resync { .. })));
        assert_eq!(world.titles(), ["before"]);
        assert_eq!(
            world.shared.lock().unwrap().cache.cursor(),
            Some(cursor(CUT + 1))
        );
        assert!(world.shared.lock().unwrap().syncing());
    }
}

// Given: events, the core's goodbye and an event behind it
// When: they are applied
// Then: all are applied in order, the goodbye is seen, and the cut is not read again here
#[tokio::test]
async fn a_goodbye_is_seen_and_nothing_is_read_again() {
    let world = world().await;
    let events = vec![
        changed(CUT + 1, "before"),
        closed(CUT + 2, CloseReason::CoreShuttingDown),
        changed(CUT + 3, "behind"),
    ];
    let applied = world.apply(events, false);
    assert!(applied.orderly);
    assert!(matches!(
        applied.end,
        Some(catch_up::End::Stopped { resync: false, .. })
    ));
    assert_eq!(world.titles(), ["before", "behind"]);
    assert!(!world.shared.lock().unwrap().syncing());
}

// Given: a subscription the core ended without a goodbye on a connection that stands
// When: it is applied
// Then: the session is read again here, and the replacement starts
#[tokio::test]
async fn an_ended_subscription_on_a_standing_connection_is_read_again() {
    let world = world().await;
    let applied = world.apply(
        vec![
            changed(CUT + 1, "before"),
            closed(CUT + 2, CloseReason::ScopeRemoved),
        ],
        false,
    );
    assert!(matches!(
        applied.end,
        Some(catch_up::End::Stopped {
            resync: true,
            ending: Some(_)
        })
    ));
    assert_eq!(world.titles(), ["before"]);
    assert!(world.shared.lock().unwrap().syncing());
}

// Given: the connection is gone, and the notice arrives in a run
// When: it is applied
// Then: it is not read again on a closed connection and no replacement is marked
#[tokio::test]
async fn nothing_is_marked_for_replacement_on_a_closed_connection() {
    let mut world = world().await;
    world.core.close();
    world.client.closed().await;
    let applied = world.apply(
        vec![
            changed(CUT + 1, "before"),
            ending(
                CUT + 2,
                ProjectionEvent::ResyncRequired {
                    reason: ResyncReason::EpochChanged,
                },
            ),
        ],
        false,
    );
    assert!(matches!(
        applied.end,
        Some(catch_up::End::Stopped { resync: false, .. })
    ));
    assert_eq!(world.titles(), ["before"]);
    assert!(!world.shared.lock().unwrap().syncing());
}

// Given: a replacement under way that was marked, and a disconnect
// When: the state disconnects, and then a new session begins
// Then: the mark is gone both times
#[test]
fn the_mark_does_not_outlive_the_connection_or_the_cut() {
    let mut state = Shared::default();
    state.begin_resync_at(Instant::now());
    state.disconnect();
    assert!(!state.syncing());
    state.begin_resync_at(Instant::now());
    let (cache, caps, delivered) = new_cut();
    state.begin_session(cache, caps, &delivered, Vec::new());
    assert!(!state.syncing());
    // A cut that was never shown has nothing to refuse.
    let mut first = Shared::default();
    first.begin_resync(Instant::now());
    assert!(!first.syncing());
}

fn rows(state: &Shared) -> serde_json::Value {
    serde_json::json!({
        "history": serde_json::to_value(&state.cache.history).unwrap(),
        "runs": serde_json::to_value(&state.cache.run_history).unwrap(),
    })
}

fn seeded() -> Shared {
    let mut state = Shared::default();
    let (cache, caps, delivered) = new_cut();
    state.begin_session(cache, caps, &delivered, Vec::new());
    for sequence in 1..=40 {
        let row = committed(sequence, &format!("seed {sequence}"));
        let mut row = row;
        row.cursor = cursor(CUT + sequence);
        let thread = workbench_protocol::ids::ThreadId::new("t").unwrap();
        state.cache.history_requested(thread.as_str());
        assert!(state.deliver_event(row));
    }
    state
}

// Given: a long history, and a run of events that adds, replaces and repeats rows
// When: it is applied with the positions kept for the run, and one event at a time
// Then: the rows, in both histories, and what the features were told are the same
#[test]
fn the_positions_kept_for_a_run_change_nothing_about_what_is_applied() {
    let mut batch = Vec::new();
    let mut next = CUT + 100;
    let mut push = |row: EventEnvelope| {
        let mut row = row;
        row.cursor = cursor(next);
        next += 1;
        batch.push(row);
    };
    for sequence in 41..=60 {
        push(committed(sequence, &format!("new {sequence}")));
    }
    for sequence in [3, 17, 17, 45, 60] {
        push(committed(sequence, &format!("replaced {sequence}")));
    }
    for sequence in [5, 30, 61, 5] {
        push(committed(sequence, &format!("again {sequence}")));
        push(changed(sequence, "between"));
    }

    let mut single = seeded();
    for event in batch.clone() {
        let _ = single.deliver_event(event);
    }
    let mut together = seeded();
    catch_up::apply_events(&mut together, batch);
    assert_eq!(rows(&together), rows(&single));
    assert_eq!(together.cache.cursor(), single.cache.cursor());
    let held = rows(&together);
    assert!(
        held["history"]["t"]
            .as_array()
            .is_some_and(|rows| rows.len() >= 50),
        "the comparison covers a long history"
    );
}

fn invalidated(sequence: u64, thread: &str) -> EventEnvelope {
    EventEnvelope {
        event: UiEvent::Conversation(
            workbench_protocol::conversation::ConversationEvent::HistoryInvalidated {
                thread: ThreadId::new(thread).unwrap(),
            },
        ),
        ..changed(sequence, "")
    }
}

// Given: a run of events with a thread's history invalidated twice and another's once
// When: it is applied
// Then: each thread is named once, in the order it was first named, the events around the
//       notices are applied, and the run does not end the session
#[tokio::test]
async fn invalidations_of_a_run_are_named_once_per_thread() {
    let world = world().await;
    let applied = world.apply(
        vec![
            invalidated(CUT + 1, "thr-a"),
            changed(CUT + 2, "between"),
            invalidated(CUT + 3, "thr-b"),
            invalidated(CUT + 4, "thr-a"),
        ],
        false,
    );
    let named: Vec<_> = applied.invalidated.iter().map(ThreadId::as_str).collect();
    assert_eq!(named, ["thr-a", "thr-b"]);
    assert!(applied.end.is_none());
    assert!(applied.reminders.is_empty());
    assert_eq!(world.titles(), ["between"]);
}

/// What the context was asked to repaint, in order: every request, and the ones that made the
/// next repaint come sooner (what an integration is called for).
#[derive(Clone, Default)]
struct Repaints {
    asked: Arc<Mutex<Vec<std::time::Duration>>>,
    scheduled: Arc<Mutex<Vec<std::time::Duration>>>,
}

impl Repaints {
    fn watch(ctx: &egui::Context) -> Self {
        let repaints = Self::default();
        let asked = repaints.asked.clone();
        ctx.set_repaint_observer(move |info| asked.lock().unwrap().push(info.delay));
        let scheduled = repaints.scheduled.clone();
        ctx.set_request_repaint_callback(move |info| scheduled.lock().unwrap().push(info.delay));
        repaints
    }

    fn asked(&self) -> Vec<std::time::Duration> {
        self.asked.lock().unwrap().clone()
    }

    fn scheduled(&self) -> Vec<std::time::Duration> {
        self.scheduled.lock().unwrap().clone()
    }
}

mod live_repaint {
    use super::*;
    use std::time::Duration;
    use workbench_protocol::namespaces::{
        ApprovalsEvent, ConversationEvent, ExecutionEvent, QuestionsEvent,
        diagnostics::{DiagnosticsEvent, SystemStats},
    };

    const NOW: Duration = Duration::ZERO;

    fn envelope(sequence: u64, event: UiEvent) -> EventEnvelope {
        EventEnvelope {
            event,
            ..changed(sequence, "")
        }
    }

    fn preview(sequence: u64) -> EventEnvelope {
        let preview = serde_json::from_value(serde_json::json!({"text": "so far"})).unwrap();
        envelope(
            sequence,
            UiEvent::Conversation(ConversationEvent::ComposingChanged {
                thread: ThreadId::new("t").unwrap(),
                run: workbench_protocol::ids::RunId::new("r").unwrap(),
                preview: Some(preview),
            }),
        )
    }

    fn preview_cleared(sequence: u64) -> EventEnvelope {
        envelope(
            sequence,
            UiEvent::Conversation(ConversationEvent::ComposingChanged {
                thread: ThreadId::new("t").unwrap(),
                run: workbench_protocol::ids::RunId::new("r").unwrap(),
                preview: None,
            }),
        )
    }

    fn shell_output(sequence: u64) -> EventEnvelope {
        envelope(
            sequence,
            UiEvent::Execution(ExecutionEvent::ShellJobOutput {
                thread: ThreadId::new("t").unwrap(),
                run: workbench_protocol::ids::RunId::new("r").unwrap(),
                job_uid: "job".into(),
                offset: 0,
                chunk: "line\n".into(),
            }),
        )
    }

    fn stats(sequence: u64) -> EventEnvelope {
        envelope(
            sequence,
            UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged {
                stats: SystemStats {
                    cpu_basis_points: Some(1200),
                    memory: None,
                    disk: None,
                },
            }),
        )
    }

    fn message_as(sequence: u64, role: &str) -> EventEnvelope {
        let message = serde_json::from_value(serde_json::json!({
            "thread": "t", "run": "r", "index": sequence.to_string(), "role": role,
            "content": {"type": "inline", "payload": {"text": "x"}},
        }))
        .unwrap();
        envelope(
            sequence,
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message }),
        )
    }

    fn run_changed(sequence: u64, phase: &str) -> EventEnvelope {
        let run = serde_json::from_value(serde_json::json!({
            "id": "r", "thread": "t", "role": "worker", "phase": phase, "revision": "1",
        }))
        .unwrap();
        envelope(
            sequence,
            UiEvent::Execution(ExecutionEvent::RunChanged { run }),
        )
    }

    fn tool_started(sequence: u64) -> EventEnvelope {
        let tool = serde_json::from_value(serde_json::json!({
            "thread": "t", "run": "r", "call_id": "call-1", "tool_name": "run_js",
            "elapsed_ms": 0,
        }))
        .unwrap();
        envelope(
            sequence,
            UiEvent::Execution(ExecutionEvent::ToolStarted { tool }),
        )
    }

    fn tool_finished(sequence: u64) -> EventEnvelope {
        envelope(
            sequence,
            UiEvent::Execution(ExecutionEvent::ToolFinished {
                thread: ThreadId::new("t").unwrap(),
                run: workbench_protocol::ids::RunId::new("r").unwrap(),
                call_id: "call-1".into(),
                status: workbench_protocol::namespaces::execution::ToolActivityStatus::Succeeded,
                duration_ms: Some(5),
            }),
        )
    }

    fn question_changed(sequence: u64) -> EventEnvelope {
        let question = serde_json::from_value(serde_json::json!({
            "id": "q",
            "requester": {"run": "r", "thread": "t", "root_run": "r"},
            "target": {"type": "user"},
            "management_revision": "1", "routing_revision": "1", "blocking": true,
            "group": {"id": "qgroup-q", "title": "q", "index": 0, "size": 1},
            "heading": "q", "body": "q", "options": [], "revision": "1", "sequence": "1",
            "raised_by": {"actor": "agent", "agent_run_id": "r", "surface": "none"},
        }))
        .unwrap();
        envelope(
            sequence,
            UiEvent::Questions(QuestionsEvent::QuestionChanged { question }),
        )
    }

    fn approval_changed(sequence: u64) -> EventEnvelope {
        let approval = serde_json::from_value(serde_json::json!({
            "id": "ap", "core_epoch": "7", "revision": "1", "thread": "t", "run": "r",
            "tool_name": "shell", "summary": "cargo test", "summary_truncated": false,
            "input_bytes": "10", "state": "pending",
        }))
        .unwrap();
        envelope(
            sequence,
            UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }),
        )
    }

    impl World {
        /// What the actor does with events the reader holds, on this world's context.
        fn receive(&self, events: Vec<EventEnvelope>) -> catch_up::Applied {
            apply_received(
                |s| stands_in(&self.client, s),
                &self.shared,
                &self.ctx,
                events,
                false,
            )
        }
    }

    // Given: events that only the live view of a run shows, alone and together
    // When: the actor applies what the reader holds
    // Then: the state is published once and whoever waits for it is told at once, and the
    //       one repaint asked for is the scheduled one
    #[tokio::test]
    async fn live_only_events_are_published_at_once_and_drawn_one_wait_later() {
        let cases: [(&str, Vec<EventEnvelope>); 5] = [
            ("a preview", vec![preview(CUT + 1)]),
            ("a shell output", vec![shell_output(CUT + 1)]),
            ("the load", vec![stats(CUT + 1)]),
            (
                "one of each",
                vec![
                    preview(CUT + 1),
                    shell_output(CUT + 2),
                    stats(CUT + 3),
                    preview(CUT + 4),
                ],
            ),
            (
                "a replaced preview",
                vec![preview(CUT + 1), preview(CUT + 2)],
            ),
        ];
        for (name, events) in cases {
            let world = world().await;
            let repaints = Repaints::watch(&world.ctx);
            let last = CUT + events.len() as u64;
            let published = world.shared.lock().unwrap().published.len();
            let changed = world.shared.lock().unwrap().changed.clone();
            let mut notified = std::pin::pin!(changed.notified());
            notified.as_mut().enable();

            let applied = world.receive(events);

            notified.await;
            assert!(applied.end.is_none(), "{name}");
            let shared = world.shared.lock().unwrap();
            assert_eq!(shared.published.len(), published + 1, "{name}");
            assert_eq!(shared.cache.cursor(), Some(cursor(last)), "{name}");
            assert_eq!(repaints.asked(), [LIVE_REPAINT], "{name}");
        }
    }

    // Given: what the person must see at once, alone and among live-only events
    // When: the actor applies it
    // Then: the repaint asked for is at once, and no scheduled one is asked for
    #[tokio::test]
    async fn everything_else_is_drawn_at_once() {
        let cases: [(&str, Vec<EventEnvelope>); 12] = [
            ("a question", vec![question_changed(CUT + 1)]),
            ("an approval", vec![approval_changed(CUT + 1)]),
            ("a run ending", vec![run_changed(CUT + 1, "done")]),
            (
                "a run waiting",
                vec![run_changed(CUT + 1, "waiting_for_user")],
            ),
            ("an error", vec![message_as(CUT + 1, "error")]),
            ("a reply", vec![message_as(CUT + 1, "assistant")]),
            ("a tool starting", vec![tool_started(CUT + 1)]),
            ("a tool ending", vec![tool_finished(CUT + 1)]),
            ("the end of a preview", vec![preview_cleared(CUT + 1)]),
            (
                "a reply among previews",
                vec![
                    preview(CUT + 1),
                    message_as(CUT + 2, "assistant"),
                    preview(CUT + 3),
                ],
            ),
            (
                "an error after output",
                vec![shell_output(CUT + 1), message_as(CUT + 2, "error")],
            ),
            (
                "a tool among the load",
                vec![stats(CUT + 1), tool_started(CUT + 2)],
            ),
        ];
        for (name, events) in cases {
            let world = world().await;
            let repaints = Repaints::watch(&world.ctx);
            let published = world.shared.lock().unwrap().published.len();

            let applied = world.receive(events);

            assert!(applied.end.is_none(), "{name}");
            assert_eq!(
                world.shared.lock().unwrap().published.len(),
                published + 1,
                "{name}"
            );
            assert_eq!(repaints.asked(), [NOW], "{name}");
        }
    }

    // Given: a preview of a core that is not the one the cut belongs to
    // When: the actor applies it
    // Then: the session ends, which is drawn at once
    #[tokio::test]
    async fn a_run_that_ends_the_session_is_drawn_at_once() {
        let world = world().await;
        let repaints = Repaints::watch(&world.ctx);
        let mut stranger = preview(CUT + 1);
        stranger.cursor.core_epoch = workbench_protocol::wire::InstanceEpoch(8);

        let applied = world.receive(vec![stranger]);

        assert!(applied.end.is_some());
        assert_eq!(repaints.asked(), [NOW]);
    }

    // Given: a repaint scheduled for what only the live view shows
    // When: another one is scheduled, and then something to draw at once arrives
    // Then: the integration is called once for the schedule, and again for the one at once
    #[tokio::test]
    async fn a_schedule_is_kept_once_and_what_is_at_once_goes_before_it() {
        let world = world().await;
        let repaints = Repaints::watch(&world.ctx);

        world.receive(vec![preview(CUT + 1)]);
        world.receive(vec![shell_output(CUT + 2)]);
        assert_eq!(repaints.asked(), [LIVE_REPAINT, LIVE_REPAINT]);
        assert_eq!(repaints.scheduled(), [LIVE_REPAINT]);

        world.receive(vec![message_as(CUT + 3, "error")]);
        assert_eq!(repaints.scheduled(), [LIVE_REPAINT, NOW]);
    }

    // Given: a change that is not of an event stream
    // When: it is published through `update`
    // Then: the repaint is at once, as it was
    #[tokio::test]
    async fn an_update_is_drawn_at_once() {
        let world = world().await;
        let repaints = Repaints::watch(&world.ctx);

        update(&world.shared, &world.ctx, |_| {});

        assert_eq!(repaints.asked(), [NOW]);
        assert_eq!(repaints.scheduled(), [NOW]);
    }
}
