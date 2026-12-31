//! The browser's connection, run on the desktop: the adapter is a table that records every
//! request, and time stands still until a test moves it.
use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{oneshot, watch};
use workbench_client::{ClientError, TransportError};
use workbench_protocol::{
    commands::{Command, CommandReply},
    envelope::{ReplyEnvelope, ReplyPayload, ReplyResult, RequestBody, RequestEnvelope},
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::{
        EventCursor, EventEnvelope, ResyncReason, SnapshotItem, SubscriptionStarted, UiEvent,
    },
    handshake::{
        ActivityCounts, BuildInfo, Capability, CoreState, CoreStatus, ProtocolVersion, ServerHello,
        WireLimits,
    },
    ids::{CoreIdentity, PageCursor, ProjectId, RequestId, SnapshotId, SubscriptionId, ThreadId},
    namespaces::{
        ProjectionEvent, ProjectionQuery, ProjectionReply, WorkspaceEvent,
        settings::{
            BindingSettingsView, ImageInputCheck, ImageInputStatus, ImageInputWarning,
            RouteCandidateView, RouteView, SettingsProblem, SettingsReply, SettingsRevision,
        },
    },
    queries::{CommandReceipt, CommandReceiptState, Query, QueryReply, SnapshotPage},
    views::{Page, ThreadState, ThreadSummary},
    wire::{InstanceEpoch, Revision, Sequence, UnixMillis},
};

use super::gate::PENDING_PREFIX;
use crate::core_client::connection::*;
use crate::core_client::link::CoreLink;

const CUT: u64 = 40;

fn cursor(sequence: u64) -> EventCursor {
    EventCursor {
        core_epoch: InstanceEpoch(7),
        sequence: Sequence(sequence),
    }
}

fn hello(core: &str, epoch: u64, protocol: ProtocolVersion) -> ServerHello {
    ServerHello {
        protocol_version: protocol,
        capabilities: Capability::IMPLEMENTED.to_vec(),
        server_build: BuildInfo {
            name: "test".into(),
            version: "0".into(),
            revision: None,
        },
        core: CoreIdentity::new(core).unwrap(),
        instance_epoch: InstanceEpoch(epoch),
        limits: WireLimits::default(),
        status: CoreStatus {
            tool_sandbox: workbench_protocol::handshake::ToolSandbox::Unavailable,
            state: CoreState::Ready,
            retention_reasons: vec![],
            running: ActivityCounts::default(),
        },
    }
}

fn current() -> ServerHello {
    hello("core-1", 7, ProtocolVersion::CURRENT)
}

fn thread_summary(id: &str, title: &str) -> ThreadSummary {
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

fn event(sequence: u64, event: UiEvent) -> EventEnvelope {
    EventEnvelope {
        subscription_id: SubscriptionId::new("s").unwrap(),
        cursor: cursor(sequence),
        caused_by_request_id: None,
        event,
    }
}

fn changed(sequence: u64) -> EventEnvelope {
    event(
        sequence,
        UiEvent::Workspace(WorkspaceEvent::ThreadChanged {
            thread: thread_summary(&format!("event-{sequence}"), "after the cut"),
        }),
    )
}

#[test]
fn compact_applies_stats_without_waking_the_view_but_the_dock_repaints() {
    use crate::core_client::web_shell::{Layout, WebShell};
    use workbench_protocol::namespaces::diagnostics::{DiagnosticsEvent, SystemStats};

    let screen = Screen::new();
    screen.shared.lock().unwrap().cache.at(cursor(CUT));
    let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let repaints = repaints.clone();
        screen.ctx.set_repaint_observer(move |_| {
            repaints.fetch_add(1, Ordering::Relaxed);
        });
    }
    let mut web = WebShell::default();
    for (index, layout) in [Layout::Compact, Layout::Dock].into_iter().enumerate() {
        web.begin_frame(&screen.ctx, layout);
        let before = repaints.load(Ordering::Relaxed);
        let stats = SystemStats {
            cpu_basis_points: Some(20 + index as u16),
            memory: None,
            disk: None,
        };
        let sequence = CUT + 1 + index as u64;
        let result = serve::apply_live_event(
            &screen.shared,
            &screen.ctx,
            event(
                sequence,
                UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { stats }),
            ),
            false,
        );
        assert!(result.end.is_none());
        assert_eq!(
            repaints.load(Ordering::Relaxed) - before,
            usize::from(layout == Layout::Dock)
        );
        let shared = screen.shared.lock().unwrap();
        assert_eq!(shared.cache.cursor(), Some(cursor(sequence)));
        assert_eq!(
            shared.features.diagnostics().unwrap().system_stats(),
            Some(&stats)
        );
    }
}

fn heavy(sequence: u64, text: &str) -> EventEnvelope {
    let message = serde_json::from_value(serde_json::json!({
        "thread": "t",
        "run": "r",
        "index": sequence.to_string(),
        "role": "assistant",
        "content": {"type": "inline", "payload": {"text": text}},
    }))
    .unwrap();
    event(
        sequence,
        UiEvent::Conversation(
            workbench_protocol::namespaces::ConversationEvent::MessageCommitted { message },
        ),
    )
}

#[test]
fn one_pending_paint_covers_a_burst_in_cursor_order() {
    let screen = Screen::new();
    for _ in 0..8 {
        let mut initial = screen.ctx.run_ui(egui::RawInput::default(), |_| {});
        initial.textures_delta.clear();
        if initial.viewport_output[&egui::ViewportId::ROOT].repaint_delay == Duration::MAX {
            break;
        }
    }
    assert!(!screen.ctx.has_requested_repaint());
    screen.shared.lock().unwrap().cache.at(cursor(CUT));
    let delays = Arc::new(Mutex::new(Vec::new()));
    let scheduled = delays.clone();
    screen.ctx.set_request_repaint_callback(move |info| {
        scheduled.lock().unwrap().push(info.delay);
    });
    for sequence in CUT + 1..=CUT + 3 {
        let applied =
            serve::apply_live_event(&screen.shared, &screen.ctx, changed(sequence), false);
        assert!(applied.end.is_none());
    }
    assert_eq!(*delays.lock().unwrap(), [Duration::from_nanos(1)]);
    let mut rendered = screen.ctx.run_ui(egui::RawInput::default(), |_| {
        let shared = screen.shared.lock().unwrap();
        assert_eq!(shared.cache.cursor(), Some(cursor(CUT + 3)));
        assert_eq!(
            shared.published,
            (CUT + 1..=CUT + 3)
                .map(|n| Some(cursor(n)))
                .collect::<Vec<_>>()
        );
        for sequence in CUT + 1..=CUT + 3 {
            assert!(
                shared
                    .cache
                    .threads
                    .contains_key(&format!("event-{sequence}"))
            );
        }
    });
    rendered.textures_delta.clear();
    assert_eq!(
        rendered.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::MAX
    );
}

#[test]
fn progress_is_published_now_but_a_commit_can_paint_before_its_delay() {
    use workbench_protocol::namespaces::{ConversationEvent, ExecutionEvent};

    let screen = Screen::new();
    screen.shared.lock().unwrap().cache.at(cursor(CUT));
    let delays = Arc::new(Mutex::new(Vec::new()));
    let observed = delays.clone();
    screen.ctx.set_repaint_observer(move |info| {
        observed.lock().unwrap().push(info.delay);
    });
    let composing = |preview| {
        UiEvent::Conversation(ConversationEvent::ComposingChanged {
            thread: ThreadId::new("t").unwrap(),
            run: workbench_protocol::ids::RunId::new("r").unwrap(),
            preview,
        })
    };
    let progress = [
        event(
            CUT + 1,
            composing(Some(
                serde_json::from_value(serde_json::json!({"text": "so far"})).unwrap(),
            )),
        ),
        event(
            CUT + 2,
            UiEvent::Execution(ExecutionEvent::ShellJobOutput {
                thread: ThreadId::new("t").unwrap(),
                run: workbench_protocol::ids::RunId::new("r").unwrap(),
                job_uid: "job".into(),
                offset: 0,
                chunk: "line\n".into(),
            }),
        ),
    ];
    for next in progress {
        let expected = next.cursor;
        assert!(
            serve::apply_live_event(&screen.shared, &screen.ctx, next, false)
                .end
                .is_none()
        );
        assert_eq!(screen.shared.lock().unwrap().cache.cursor(), Some(expected));
    }
    assert_eq!(*delays.lock().unwrap(), [Duration::from_millis(50); 2]);
    serve::apply_live_event(&screen.shared, &screen.ctx, heavy(CUT + 3, "final"), false);
    serve::apply_live_event(
        &screen.shared,
        &screen.ctx,
        event(CUT + 4, composing(None)),
        false,
    );
    assert_eq!(&delays.lock().unwrap()[2..], [Duration::from_nanos(1); 2]);
    assert_eq!(
        screen.shared.lock().unwrap().cache.cursor(),
        Some(cursor(CUT + 4))
    );
}

fn resync_required(sequence: u64) -> EventEnvelope {
    event(
        sequence,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::SlowSubscriber,
        }),
    )
}

fn closed(sequence: u64) -> EventEnvelope {
    event(
        sequence,
        UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
            reason: workbench_protocol::events::CloseReason::CoreShuttingDown,
        }),
    )
}

#[test]
fn ending_the_stream_requests_an_immediate_repaint() {
    for ending in [resync_required(CUT + 1), closed(CUT + 1)] {
        let screen = Screen::new();
        screen.shared.lock().unwrap().cache.at(cursor(CUT));
        let delays = Arc::new(Mutex::new(Vec::new()));
        let observed = delays.clone();
        screen.ctx.set_repaint_observer(move |info| {
            observed.lock().unwrap().push(info.delay);
        });
        assert!(
            serve::apply_live_event(&screen.shared, &screen.ctx, ending, false)
                .end
                .is_some()
        );
        assert_eq!(*delays.lock().unwrap(), [Duration::ZERO]);
    }
}

fn error_body(request_id: Option<&RequestId>, code: ErrorCode) -> Vec<u8> {
    let error = WorkbenchError::new(code, "refused", RetryAdvice::Never);
    let mut body = serde_json::json!({"status": "error", "payload": error});
    if let Some(request_id) = request_id {
        body["request_id"] = serde_json::json!(request_id);
    }
    serde_json::to_vec(&body).unwrap()
}

fn ok(body: Vec<u8>) -> Result<HttpReply, NetworkError> {
    Ok(HttpReply { status: 200, body })
}

fn reply_body(request_id: &RequestId, payload: ReplyPayload) -> Vec<u8> {
    serde_json::to_vec(&ReplyEnvelope {
        request_id: request_id.clone(),
        result: ReplyResult::Success(payload),
    })
    .unwrap()
}

fn accepted() -> CommandReply {
    CommandReply::accepted()
}

// ---- the adapter -------------------------------------------------------------------------

/// What the adapter was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Health,
    Command {
        request_id: RequestId,
        session: String,
    },
    Query {
        request_id: RequestId,
        session: String,
        what: String,
    },
    Events {
        scope: String,
        source: usize,
    },
    Closed {
        source: usize,
    },
}

struct Source {
    tx: tokio::sync::mpsc::UnboundedSender<SseItem>,
    closed: Arc<AtomicBool>,
}

struct Inner {
    hello: ServerHello,
    log: Vec<Entry>,
    /// The bytes of every command POST, in order.
    command_bodies: Vec<Vec<u8>>,
    health: VecDeque<Result<HttpReply, NetworkError>>,
    commands: VecDeque<Result<HttpReply, NetworkError>>,
    receipts: VecDeque<Result<CommandReceiptState, WorkbenchError>>,
    sources: Vec<Source>,
    /// How many items the snapshot a subscribe starts from has after its first page.
    paged: bool,
    generation: usize,
    held_pages: Vec<oneshot::Sender<()>>,
    hold_pages: bool,
    /// The next replies of the page query that are errors instead of a page.
    page_errors: VecDeque<ErrorCode>,
    health_gate: watch::Sender<bool>,
    start_gate: watch::Sender<bool>,
}

#[derive(Clone)]
struct Adapter(Arc<Mutex<Inner>>);

impl Adapter {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            hello: current(),
            log: Vec::new(),
            command_bodies: Vec::new(),
            health: VecDeque::new(),
            commands: VecDeque::new(),
            receipts: VecDeque::new(),
            sources: Vec::new(),
            paged: false,
            generation: 0,
            held_pages: Vec::new(),
            hold_pages: false,
            page_errors: VecDeque::new(),
            health_gate: watch::channel(true).0,
            start_gate: watch::channel(true).0,
        })))
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap()
    }

    fn set_hello(&self, hello: ServerHello) {
        self.inner().hello = hello;
    }

    fn log(&self) -> Vec<Entry> {
        self.inner().log.clone()
    }

    fn count(&self, wanted: impl Fn(&Entry) -> bool) -> usize {
        self.inner()
            .log
            .iter()
            .filter(|entry| wanted(entry))
            .count()
    }

    fn healths(&self) -> usize {
        self.count(|entry| matches!(entry, Entry::Health))
    }

    fn opened(&self) -> usize {
        self.count(|entry| matches!(entry, Entry::Events { .. }))
    }

    fn commands(&self) -> usize {
        self.count(|entry| matches!(entry, Entry::Command { .. }))
    }

    fn queries(&self) -> usize {
        self.count(|entry| matches!(entry, Entry::Query { .. }))
    }

    fn is_closed(&self, source: usize) -> bool {
        self.inner().sources[source].closed.load(Ordering::SeqCst)
    }

    fn send(&self, source: usize, envelope: &EventEnvelope) {
        let data = serde_json::to_string(envelope).unwrap();
        let _ = self.inner().sources[source].tx.send(SseItem::Message {
            name: "ui_event".into(),
            data,
        });
    }

    fn fail(&self, source: usize) {
        let _ = self.inner().sources[source].tx.send(SseItem::Failed);
    }

    fn hold_health(&self, hold: bool) {
        self.inner().health_gate.send_replace(!hold);
    }

    fn hold_start(&self, hold: bool) {
        self.inner().start_gate.send_replace(!hold);
    }

    fn release_pages(&self) {
        for release in self.inner().held_pages.drain(..) {
            let _ = release.send(());
        }
    }

    fn started(&self, generation: usize) -> SubscriptionStarted {
        let paged = self.inner().paged;
        SubscriptionStarted {
            subscription_id: SubscriptionId::new(format!("sub-{generation}")).unwrap(),
            snapshot_id: Some(SnapshotId::new(format!("cut-{generation}")).unwrap()),
            high_water: cursor(CUT),
            initial_page: Some(Page {
                items: vec![SnapshotItem::Thread(thread_summary(
                    &format!("g{generation}-first"),
                    "snapshot",
                ))],
                next_cursor: paged.then(|| PageCursor::new("c1").unwrap()),
                snapshot_revision: Revision(CUT),
            }),
        }
    }

    fn page_answer(&self, request_id: &RequestId, snapshot_id: &SnapshotId) -> Vec<u8> {
        let generation = snapshot_id
            .as_str()
            .strip_prefix("cut-")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        if let Some(code) = self.inner().page_errors.pop_front() {
            return error_body(Some(request_id), code);
        }
        reply_body(
            request_id,
            ReplyPayload::Query(QueryReply::Projection(ProjectionReply::Snapshot(
                SnapshotPage {
                    snapshot_id: snapshot_id.clone(),
                    high_water: cursor(CUT),
                    page: Page {
                        items: vec![SnapshotItem::Thread(thread_summary(
                            &format!("g{generation}-last"),
                            "snapshot",
                        ))],
                        next_cursor: None,
                        snapshot_revision: Revision(CUT),
                    },
                },
            ))),
        )
    }
}

struct FakeSource {
    rx: tokio::sync::mpsc::UnboundedReceiver<SseItem>,
    gate: watch::Receiver<bool>,
    index: usize,
    adapter: Adapter,
    closed: Arc<AtomicBool>,
}

impl FakeSource {
    fn mark_closed(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let index = self.index;
            self.adapter
                .inner()
                .log
                .push(Entry::Closed { source: index });
        }
    }
}

impl EventSource for FakeSource {
    async fn next(&mut self) -> SseItem {
        let _ = self.gate.wait_for(|open| *open).await;
        self.rx.recv().await.unwrap_or(SseItem::Failed)
    }

    fn close(&mut self) {
        self.mark_closed();
        self.rx.close();
    }
}

impl Drop for FakeSource {
    fn drop(&mut self) {
        self.mark_closed();
    }
}

/// What a POST will answer, decided when it is made.
enum Plan {
    Ready(Result<HttpReply, NetworkError>),
    Held(oneshot::Receiver<()>, Vec<u8>),
}

fn receipt_body(request_id: &RequestId, asked: &RequestId, state: CommandReceiptState) -> Vec<u8> {
    reply_body(
        request_id,
        ReplyPayload::Query(QueryReply::Projection(ProjectionReply::CommandReceipt(
            CommandReceipt {
                request_id: asked.clone(),
                state,
            },
        ))),
    )
}

impl HttpTransport for Adapter {
    type Events = FakeSource;

    fn post(
        &self,
        body: Vec<u8>,
    ) -> impl std::future::Future<Output = Result<HttpReply, NetworkError>> + Send {
        let envelope: RequestEnvelope = serde_json::from_slice(&body).expect("a request envelope");
        let session = envelope.session_id.to_string();
        let request_id = envelope.request_id.clone();
        let plan = match &envelope.body {
            RequestBody::Command(_) => {
                let mut inner = self.inner();
                inner.log.push(Entry::Command {
                    request_id: request_id.clone(),
                    session,
                });
                inner.command_bodies.push(body);
                Plan::Ready(inner.commands.pop_front().unwrap_or_else(|| {
                    ok(reply_body(&request_id, ReplyPayload::Command(accepted())))
                }))
            }
            RequestBody::Query(query) => {
                let what = match query {
                    Query::Projection(ProjectionQuery::GetCommandReceipt { .. }) => "receipt",
                    Query::Projection(ProjectionQuery::ReadSnapshot(_)) => "page",
                    _ => "other",
                };
                self.inner().log.push(Entry::Query {
                    request_id: request_id.clone(),
                    session,
                    what: what.into(),
                });
                match query {
                    Query::Projection(ProjectionQuery::GetCommandReceipt { request_id: asked }) => {
                        let state = self.inner().receipts.pop_front();
                        Plan::Ready(match state {
                            None => ok(receipt_body(
                                &request_id,
                                asked,
                                CommandReceiptState::Unknown,
                            )),
                            Some(Ok(state)) => ok(receipt_body(&request_id, asked, state)),
                            Some(Err(error)) => ok(error_body(Some(&request_id), error.code)),
                        })
                    }
                    Query::Projection(ProjectionQuery::ReadSnapshot(page)) => {
                        let answer = self.page_answer(&request_id, &page.snapshot_id);
                        let mut inner = self.inner();
                        if inner.hold_pages {
                            let (release, released) = oneshot::channel();
                            inner.held_pages.push(release);
                            Plan::Held(released, answer)
                        } else {
                            Plan::Ready(ok(answer))
                        }
                    }
                    _ => Plan::Ready(ok(error_body(Some(&request_id), ErrorCode::NotFound))),
                }
            }
            RequestBody::Control(_) => {
                Plan::Ready(ok(error_body(Some(&request_id), ErrorCode::InvalidRequest)))
            }
        };
        async move {
            match plan {
                Plan::Ready(answer) => answer,
                Plan::Held(released, answer) => {
                    let _ = released.await;
                    ok(answer)
                }
            }
        }
    }

    fn health(&self) -> impl std::future::Future<Output = Result<HttpReply, NetworkError>> + Send {
        let adapter = self.clone();
        let mut gate = self.inner().health_gate.subscribe();
        self.inner().log.push(Entry::Health);
        async move {
            let _ = gate.wait_for(|open| *open).await;
            let scripted = adapter.inner().health.pop_front();
            scripted.unwrap_or_else(|| {
                let hello = adapter.inner().hello.clone();
                ok(serde_json::to_vec(&serde_json::json!({
                    "status": "ok",
                    "adapter": {"name": "workbench-web", "version": "0"},
                    "hello": hello,
                }))
                .unwrap())
            })
        }
    }

    fn open_events(&self, scope: &str) -> FakeSource {
        let mut inner = self.inner();
        let index = inner.sources.len();
        let generation = inner.generation;
        inner.generation += 1;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let closed = Arc::new(AtomicBool::new(false));
        inner.sources.push(Source {
            tx: tx.clone(),
            closed: closed.clone(),
        });
        inner.log.push(Entry::Events {
            scope: scope.into(),
            source: index,
        });
        let gate = inner.start_gate.subscribe();
        drop(inner);
        let started = self.started(generation);
        let _ = tx.send(SseItem::Message {
            name: "subscription_started".into(),
            data: serde_json::to_string(&started).unwrap(),
        });
        FakeSource {
            rx,
            gate,
            index,
            adapter: self.clone(),
            closed,
        }
    }
}

// ---- fixtures of the commands -------------------------------------------------------------

fn rid(id: &str) -> RequestId {
    RequestId::new(id).unwrap()
}

fn tid(id: &str) -> ThreadId {
    ThreadId::new(id).unwrap()
}

/// A message with every field of `SendChat` filled.
fn full_chat(thread: &str, submission: &str, text: &str) -> Command {
    command_from(serde_json::json!({
        "project": "p",
        "thread": thread,
        "submission_id": submission,
        "composer_role": "orchestrator",
        "text": text,
        "skills": ["review", "plan"],
        "attachments": [],
        "model_preference": {"profile": "default", "model": "m"},
        "fork_seed": {"source_run_id": "run-1", "context_len": "3"},
        "thread_review": {"type": "inherit", "payload": {}},
    }))
}

fn first_chat(thread: &str, submission: &str, text: &str) -> Command {
    let Command::Conversation(workbench_protocol::namespaces::ConversationCommand::SendChat(chat)) =
        full_chat(thread, submission, text)
    else {
        unreachable!("full_chat is a SendChat");
    };
    Command::Conversation(
        workbench_protocol::namespaces::ConversationCommand::CreateExecution(chat),
    )
}

fn chat_with_attachment(thread: &str, submission: &str, text: &str) -> Command {
    command_from(serde_json::json!({
        "project": "p",
        "thread": thread,
        "submission_id": submission,
        "text": text,
        "attachments": ["attachment-1"],
    }))
}

fn command_from(chat: serde_json::Value) -> Command {
    Command::Conversation(
        workbench_protocol::namespaces::ConversationCommand::SendChat(
            serde_json::from_value(chat).expect("a SendChat"),
        ),
    )
}

fn answer() -> Command {
    Command::Questions(
        workbench_protocol::namespaces::QuestionsCommand::AnswerUserQuestionGroup(
            serde_json::from_value(serde_json::json!({
                "thread": "t1",
                "group_id": "group-1",
                "answers": [{"question_id": "q-1", "question_revision": "1", "answer": "yes"}],
            }))
            .expect("an answer"),
        ),
    )
}

fn pending_key(submission: &str) -> String {
    format!("{PENDING_PREFIX}{submission}")
}

fn network() -> Result<HttpReply, NetworkError> {
    Err(NetworkError("offline".into()))
}

fn unknown_outcome(result: &Result<CommandReply, ClientError>) -> bool {
    matches!(
        result,
        Err(ClientError::Transport(
            TransportError::OutcomeUnknown { .. }
        ))
    )
}

fn refused_with(result: &Result<CommandReply, ClientError>, code: ErrorCode) -> bool {
    matches!(result, Err(ClientError::Server(error)) if error.code == code)
}

fn web_core(adapter: &Adapter, store: &MemoryStore) -> WebCore<Adapter, MemoryStore> {
    WebCore::new(adapter.clone(), Gate::new(store.clone()))
}

// ---- what an answer means (§2.2) ----------------------------------------------------------

use super::classify::{command_outcome, health_outcome, query_outcome};

// Given: every kind of answer the adapter can give to a command
// When: each is classified
// Then: only an answer that names the request and is not a failure after the core took the
//       command in is decided; a request id that is absent is a refusal of the adapter's own
#[test]
fn every_answer_to_a_command_is_classified_by_the_plan_table() {
    let sent = rid("req-1");
    let other = rid("req-2");
    let reply = |status, body: Vec<u8>| Ok(HttpReply { status, body });

    let accepted_body = reply_body(&sent, ReplyPayload::Command(accepted()));
    assert!(command_outcome(&sent, reply(200, accepted_body)).is_ok());

    // The core named the request.
    for code in [ErrorCode::Internal, ErrorCode::StorageUnavailable] {
        let result = command_outcome(&sent, reply(500, error_body(Some(&sent), code)));
        assert!(unknown_outcome(&result), "{code:?} with the id is unknown");
    }
    for code in [
        ErrorCode::Busy,
        ErrorCode::StaleRevision,
        ErrorCode::PermissionDenied,
        ErrorCode::AlreadyResolved,
    ] {
        let result = command_outcome(&sent, reply(409, error_body(Some(&sent), code)));
        assert!(
            refused_with(&result, code),
            "{code:?} with the id is decided"
        );
    }

    // The adapter refused before the backend saw the request: no id.
    for (status, code) in [
        (413, ErrorCode::LimitExceeded),
        (403, ErrorCode::PermissionDenied),
        (429, ErrorCode::Busy),
    ] {
        let result = command_outcome(&sent, reply(status, error_body(None, code)));
        assert!(
            refused_with(&result, code),
            "{status} without an id is decided"
        );
    }
    for code in [ErrorCode::Internal, ErrorCode::StorageUnavailable] {
        let result = command_outcome(&sent, reply(500, error_body(None, code)));
        assert!(
            unknown_outcome(&result),
            "{code:?} without an id is unknown"
        );
    }

    // Not an answer to this request.
    let others = [
        reply(409, error_body(Some(&other), ErrorCode::Busy)),
        reply(200, reply_body(&other, ReplyPayload::Command(accepted()))),
        reply(200, b"not json".to_vec()),
        reply(502, b"<html>Bad Gateway</html>".to_vec()),
        reply(502, br#"{"message":"bad gateway"}"#.to_vec()),
        reply(500, br#"{"status":"error"}"#.to_vec()),
        reply(
            500,
            br#"{"status":"error","payload":{"message":"x"}}"#.to_vec(),
        ),
        reply(502, reply_body(&sent, ReplyPayload::Command(accepted()))),
        network(),
    ];
    for (index, answer) in others.into_iter().enumerate() {
        let result = command_outcome(&sent, answer);
        assert!(unknown_outcome(&result), "answer {index} is unknown");
    }
}

#[test]
fn a_query_is_read_or_the_link_counts_as_disconnected() {
    let sent = rid("req-1");
    let other = rid("req-2");
    let reply = |status, body: Vec<u8>| Ok(HttpReply { status, body });
    let page = reply_body(
        &sent,
        ReplyPayload::Query(QueryReply::Projection(ProjectionReply::CommandReceipt(
            CommandReceipt {
                request_id: rid("req-0"),
                state: CommandReceiptState::Unknown,
            },
        ))),
    );
    assert!(query_outcome(&sent, reply(200, page)).is_ok());
    for (status, id) in [(500, Some(&sent)), (413, None), (409, Some(&sent))] {
        let result = query_outcome(&sent, reply(status, error_body(id, ErrorCode::Internal)));
        assert!(
            matches!(result, Err(ClientError::Server(_))),
            "{status} is an error that can be asked again"
        );
    }
    for answer in [
        reply(409, error_body(Some(&other), ErrorCode::ResyncRequired)),
        reply(200, b"nope".to_vec()),
        reply(502, b"<html></html>".to_vec()),
        network(),
    ] {
        assert!(matches!(
            query_outcome(&sent, answer),
            Err(ClientError::Transport(TransportError::Disconnected))
        ));
    }
}

// Given: a bindings reply with image input warnings / When: a warning points outside the view
// Then: it is not an answer, as the desktop refuses such a frame; a sound one is read
#[test]
fn a_bindings_reply_is_read_only_when_its_warnings_point_into_the_view() {
    let sent = rid("req-1");
    let answer = |image_input: Option<ImageInputCheck>| {
        let mut view = BindingSettingsView::unavailable(
            SettingsRevision::from_bytes(&[1; 32]),
            "default".into(),
            SettingsProblem::InvalidConfig,
        );
        view.problem = None;
        view.routes = vec![RouteView {
            name: "fast".into(),
            candidates: vec![RouteCandidateView {
                provider_profile: "local".into(),
                model: None,
                auto: false,
                kind: None,
                speed: Default::default(),
                daybreak: Default::default(),
            }],
            efforts: Vec::new(),
            explicit_users: Vec::new(),
            implicit_users: Vec::new(),
            fits_conversation: true,
            fits_image_generation: false,
        }];
        view.image_input = image_input;
        let body = reply_body(
            &sent,
            ReplyPayload::Query(QueryReply::Settings(SettingsReply::BindingSettings(
                Box::new(view),
            ))),
        );
        query_outcome(&sent, Ok(HttpReply { status: 200, body }))
    };
    let warning = |route, candidate| {
        Some(ImageInputCheck {
            catalog_fetched_at: None,
            multimodal_looker: vec![ImageInputWarning {
                route,
                candidate,
                status: ImageInputStatus::Unknown,
            }],
            visual: Vec::new(),
        })
    };
    assert!(answer(warning(0, 0)).is_ok());
    assert!(answer(None).is_ok());
    for outside in [warning(1, 0), warning(0, 1)] {
        assert!(matches!(
            answer(outside),
            Err(ClientError::Transport(TransportError::Disconnected))
        ));
    }
}

// Given: a healthy core one protocol version behind, whose status this page's strict decoding cannot
// read / When: its health answer is read / Then: it is named as incompatible with its version, so the
// page shows the reload notice and not an unreadable answer.
#[test]
fn an_older_core_whose_hello_does_not_decode_is_named_incompatible() {
    let mut hello = serde_json::to_value(current()).unwrap();
    let older = ProtocolVersion::CURRENT.0 - 1;
    hello["protocol_version"] = older.into();
    hello["status"]
        .as_object_mut()
        .unwrap()
        .remove("tool_sandbox");
    let body = serde_json::to_vec(&serde_json::json!({
        "status": "ok",
        "adapter": {"name": "workbench-web", "version": "0"},
        "hello": hello,
    }))
    .unwrap();
    assert_eq!(
        health_outcome(Ok(HttpReply { status: 200, body })),
        Err(HealthFailure::Incompatible(older))
    );
}

#[test]
fn a_health_answer_is_a_hello_or_a_failure_that_says_which() {
    let body = serde_json::to_vec(&serde_json::json!({
        "status": "ok",
        "adapter": {"name": "workbench-web", "version": "0"},
        "hello": current(),
    }))
    .unwrap();
    assert_eq!(
        health_outcome(Ok(HttpReply { status: 200, body })).unwrap(),
        current()
    );
    assert!(matches!(
        health_outcome(network()),
        Err(HealthFailure::Network(_))
    ));
    assert!(matches!(
        health_outcome(Ok(HttpReply {
            status: 200,
            body: b"{}".to_vec()
        })),
        Err(HealthFailure::Unreadable)
    ));
    assert!(matches!(
        health_outcome(Ok(HttpReply {
            status: 503,
            body: error_body(None, ErrorCode::Draining)
        })),
        Err(HealthFailure::Refused(_))
    ));
}

// ---- a request is fixed before it is sent (F4) --------------------------------------------

fn session_of_post(adapter: &Adapter, index: usize) -> String {
    match &adapter.log()[index] {
        Entry::Command { session, .. } | Entry::Query { session, .. } => session.clone(),
        other => panic!("{other:?} is not a request"),
    }
}

// Given: a message with every field filled, whose reply is lost
// When: it is sent, then sent again on the person's request
// Then: the stored envelope, the first POST and the resend are the same bytes, and the receipt
//       was asked for in the session it was first sent in
#[tokio::test]
async fn a_resend_posts_the_bytes_that_were_stored_and_first_posted() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    adapter.inner().commands.push_back(network());
    let command = full_chat("t1", "sub-1", "hello 日本語");

    let first = link.command(command.clone()).await;
    let ClientError::Transport(TransportError::OutcomeUnknown { request_id }) = first.unwrap_err()
    else {
        panic!("a lost reply is of unknown outcome");
    };
    let posted = adapter.inner().command_bodies[0].clone();
    let stored: serde_json::Value = serde_json::from_str(
        &store
            .get(&pending_key("sub-1"))
            .expect("stored before the POST"),
    )
    .unwrap();
    assert_eq!(stored["envelope"].as_str().unwrap().as_bytes(), posted);
    assert_eq!(stored["protocol_version"], ProtocolVersion::CURRENT.0);
    assert_eq!(stored["core"], "core-1");
    assert_eq!(stored["thread"], "t1");
    let envelope: RequestEnvelope = serde_json::from_slice(&posted).unwrap();
    assert_eq!(envelope.request_id, request_id);
    assert_eq!(&envelope.session_id, core.gate().session_id());
    assert_eq!(envelope.body, RequestBody::Command(command));

    let resend = core.resend(&request_id).await;
    assert!(matches!(resend, Resend::Posted(Ok(_))), "{resend:?}");
    let bodies = adapter.inner().command_bodies.clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0], bodies[1],
        "the same bytes, with the same request id"
    );
    assert_eq!(adapter.healths(), 1, "the core is checked right before");
    assert_eq!(adapter.queries(), 1, "and so is the receipt");
    assert_eq!(
        session_of_post(&adapter, 2),
        envelope.session_id.to_string()
    );
    assert!(
        store.get(&pending_key("sub-1")).is_none(),
        "taken in: the record is gone"
    );
}

// Given: an answer to a question, a message with an attachment and a message without one, each
//        of unknown outcome
// When: the page is opened again
// Then: only the plain message is found; the others were held in the tab alone and are not
//       restored, and asking to resend them posts nothing
#[tokio::test]
async fn only_a_plain_message_outlasts_the_page() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    let mut ids = Vec::new();
    for command in [
        answer(),
        chat_with_attachment("t1", "sub-a", "with a file"),
        full_chat("t1", "sub-b", "plain"),
    ] {
        adapter.inner().commands.push_back(network());
        let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) =
            link.command(command).await
        else {
            panic!("unknown outcome");
        };
        ids.push(request_id);
    }
    assert_eq!(store.keys(PENDING_PREFIX), [pending_key("sub-b")]);
    // In the tab, every one of them can be asked about and sent again from its own bytes.
    for id in &ids {
        assert!(core.gate().lookup(id).is_some());
    }

    let reopened = WebCore::new(adapter.clone(), Gate::new(store.clone()));
    assert_ne!(reopened.gate().session_id(), core.gate().session_id());
    let found = reopened.gate().recover();
    assert_eq!(brief(&found), [(ids[2].clone(), tid("t1"), false)]);
    let posts = adapter.commands();
    for id in &ids[..2] {
        assert!(matches!(
            reopened.resend(id).await,
            Resend::Refused(NotResent::NoRecord)
        ));
    }
    assert_eq!(adapter.commands(), posts, "nothing was posted for them");
    assert_eq!(adapter.healths(), 0, "and the core was not even asked");
}

// Given: a plain message whose first page is gone, found in storage by the next page
// When: it is resent from that page
// Then: the receipt is asked for in the session of the first page, and the stored bytes go out
#[tokio::test]
async fn a_record_from_an_earlier_page_is_asked_about_in_its_own_session() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let first = web_core(&adapter, &store);
    adapter.inner().commands.push_back(network());
    let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) = first
        .link(current())
        .command(full_chat("t1", "sub-1", "kept"))
        .await
    else {
        panic!("unknown outcome");
    };
    let original = session_of_post(&adapter, 0);

    let second = web_core(&adapter, &store);
    second.gate().recover();
    let resend = second.resend(&request_id).await;
    assert!(matches!(resend, Resend::Posted(Ok(_))), "{resend:?}");
    assert_eq!(session_of_post(&adapter, 2), original, "the receipt query");
    assert_eq!(session_of_post(&adapter, 3), original, "the resent command");
    let bodies = adapter.inner().command_bodies.clone();
    assert_eq!(
        bodies[0], bodies[1],
        "the record of the earlier page is posted as the first POST was, byte for byte"
    );
    let stored: RequestEnvelope = serde_json::from_slice(&bodies[1]).unwrap();
    assert_eq!(stored.request_id, request_id);
    assert_eq!(
        stored.body,
        RequestBody::Command(full_chat("t1", "sub-1", "kept")),
        "every field of the message is the one first sent"
    );
    assert_ne!(original, second.gate().session_id().to_string());
}

// ---- an explicit resend asks first (N2) ----------------------------------------------------

async fn lost_message(
    adapter: &Adapter,
    core: &WebCore<Adapter, MemoryStore>,
    link: &HttpLink<Adapter, MemoryStore>,
) -> RequestId {
    adapter.inner().commands.push_back(network());
    let _ = core;
    let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) =
        link.command(full_chat("t1", "sub-1", "kept")).await
    else {
        panic!("unknown outcome");
    };
    request_id
}

// Given: a reply that was lost while the event stream stayed alive
// When: the person presses Resend
// Then: the health answer is read again (not the stream's state) and the receipt is asked for,
//       and only then is the command posted
#[tokio::test]
async fn a_resend_checks_the_core_and_the_receipt_even_while_the_stream_is_alive() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    let subscription = link
        .subscribe(workbench_protocol::events::Subscribe {
            scope: workbench_protocol::events::SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap();
    let request_id = lost_message(&adapter, &core, &link).await;
    assert_eq!(adapter.healths(), 0);

    let resend = core.resend(&request_id).await;
    assert!(matches!(resend, Resend::Posted(Ok(_))), "{resend:?}");
    let log = adapter.log();
    let health = log.iter().position(|e| *e == Entry::Health).unwrap();
    let receipt = log
        .iter()
        .position(|e| matches!(e, Entry::Query { what, .. } if what == "receipt"))
        .unwrap();
    let post = log
        .iter()
        .rposition(|e| matches!(e, Entry::Command { .. }))
        .unwrap();
    assert!(health < receipt && receipt < post, "{log:?}");
    assert!(!adapter.is_closed(0), "the stream was not touched");
    drop(subscription);
}

// Given: a receipt that settled before the person pressed Resend
// When: Resend is pressed
// Then: nothing is posted; an applied request is forgotten, a rejected one is kept as not sent
#[tokio::test]
async fn a_receipt_that_settled_before_the_press_posts_nothing() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    let applied = lost_message(&adapter, &core, &link).await;
    adapter
        .inner()
        .receipts
        .push_back(Ok(CommandReceiptState::Applied { reply: accepted() }));
    let before = adapter.commands();
    assert!(matches!(
        core.resend(&applied).await,
        Resend::Settled(Ok(_))
    ));
    assert_eq!(adapter.commands(), before);
    assert!(core.gate().lookup(&applied).is_none());
    assert!(store.get(&pending_key("sub-1")).is_none());

    let rejected = lost_message(&adapter, &core, &link).await;
    adapter
        .inner()
        .receipts
        .push_back(Ok(CommandReceiptState::Rejected {
            error: WorkbenchError::new(ErrorCode::StaleRevision, "stale", RetryAdvice::Never),
        }));
    let before = adapter.commands();
    assert!(matches!(
        core.resend(&rejected).await,
        Resend::Settled(Err(_))
    ));
    assert_eq!(adapter.commands(), before);
    assert!(
        core.gate()
            .lookup(&rejected)
            .is_some_and(|sent| sent.refused),
        "kept as not sent, and marked so"
    );
}

// Given: a message of unknown outcome
// When: another core answers now, or the protocol differs, or the receipt cannot be read
// Then: no POST is made; a core that merely restarted (same identity, new epoch) is the same core
#[tokio::test]
async fn a_resend_is_refused_for_another_core_or_protocol_and_allowed_after_a_restart() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    let request_id = lost_message(&adapter, &core, &link).await;
    let posts = adapter.commands();

    adapter.set_hello(hello("core-2", 7, ProtocolVersion::CURRENT));
    assert!(matches!(
        core.resend(&request_id).await,
        Resend::Refused(NotResent::CoreChanged)
    ));
    adapter.set_hello(hello(
        "core-1",
        7,
        ProtocolVersion(ProtocolVersion::CURRENT.0 + 1),
    ));
    assert!(matches!(
        core.resend(&request_id).await,
        Resend::Refused(NotResent::Incompatible)
    ));
    adapter.set_hello(current());
    adapter.inner().health.push_back(network());
    assert!(matches!(
        core.resend(&request_id).await,
        Resend::Refused(NotResent::Unreachable(_))
    ));
    adapter.inner().receipts.push_back(Err(WorkbenchError::new(
        ErrorCode::Internal,
        "x",
        RetryAdvice::Never,
    )));
    assert!(matches!(
        core.resend(&request_id).await,
        Resend::Refused(NotResent::ReceiptUnavailable(_))
    ));
    assert_eq!(adapter.commands(), posts, "no command was posted");

    adapter.set_hello(hello("core-1", 8, ProtocolVersion::CURRENT));
    let resend = core.resend(&request_id).await;
    assert!(matches!(resend, Resend::Posted(Ok(_))), "{resend:?}");
    assert_eq!(adapter.commands(), posts + 1);
}

// Given: a record stored by a page of another protocol version
// When: it is resent
// Then: it is refused and nothing is asked of the core
#[tokio::test]
async fn a_record_of_another_protocol_version_is_not_resent() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let old = hello("core-1", 7, ProtocolVersion(ProtocolVersion::CURRENT.0 - 1));
    adapter.inner().commands.push_back(network());
    let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) = core
        .link(old)
        .command(full_chat("t1", "sub-1", "kept"))
        .await
    else {
        panic!("unknown outcome");
    };
    let reopened = web_core(&adapter, &store);
    assert_eq!(reopened.gate().recover().len(), 1);
    assert!(matches!(
        reopened.resend(&request_id).await,
        Resend::Refused(NotResent::Incompatible)
    ));
    assert_eq!(adapter.healths(), 0);
    assert_eq!(adapter.commands(), 1);
}

// ---- what the shared code does with an answer (F3) -----------------------------------------

struct Screen {
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
}

impl Screen {
    fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared::default())),
            ctx: egui::Context::default(),
        }
    }
}

fn plain_pending() -> Pending {
    Pending::Command {
        draft: None,
        takes_files: false,
        submission: None,
        elsewhere: false,
        continues: None,
        explicit_continue: false,
        issued: 0,
        stop: false,
        click: None,
    }
}

// Given: the adapter refuses a message that is too large before the backend sees it (413, no id)
// When: it is sent through the shared code
// Then: it is a refusal: nothing is of unknown outcome, no receipt is asked for, nothing is sent again
#[tokio::test]
async fn a_refusal_of_the_adapter_without_an_id_is_decided_and_never_asked_about() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let link = web_core(&adapter, &store).link(current());
    let screen = Screen::new();
    adapter.inner().commands.push_back(Ok(HttpReply {
        status: 413,
        body: error_body(None, ErrorCode::LimitExceeded),
    }));
    let mut uncertain = Vec::new();
    send_command(
        &link,
        &screen.shared,
        &screen.ctx,
        &mut uncertain,
        full_chat("t1", "sub-1", "too large"),
        plain_pending(),
    )
    .await;
    let mut held = Vec::new();
    reconcile_uncertain(
        &link,
        &screen.shared,
        &screen.ctx,
        &mut uncertain,
        &mut held,
    )
    .await;
    assert!(uncertain.is_empty());
    assert!(screen.shared.lock().unwrap().outcome_unknown.is_empty());
    assert_eq!((adapter.commands(), adapter.queries()), (1, 0));
}

// Given: a well-formed `internal` answer, a reply of another request and a 502
// When: each is sent through the shared code and the receipts are read after the reconnect
// Then: each is of unknown outcome, the receipt is asked for in the session it was sent in,
//       and no command is sent again under any id
#[tokio::test]
async fn an_answer_that_may_have_been_applied_is_never_sent_again_under_a_new_id() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let link = web_core(&adapter, &store).link(current());
    let screen = Screen::new();
    let mut uncertain = Vec::new();
    let answers = [
        Ok(HttpReply {
            status: 500,
            body: error_body(Some(&rid("req-x")), ErrorCode::Internal),
        }),
        Ok(HttpReply {
            status: 200,
            body: reply_body(&rid("req-other"), ReplyPayload::Command(accepted())),
        }),
        Ok(HttpReply {
            status: 502,
            body: b"<html>Bad Gateway</html>".to_vec(),
        }),
    ];
    for (index, answer) in answers.into_iter().enumerate() {
        adapter.inner().commands.push_back(answer);
        send_command(
            &link,
            &screen.shared,
            &screen.ctx,
            &mut uncertain,
            full_chat("t1", &format!("sub-{index}"), "text"),
            plain_pending(),
        )
        .await;
    }
    assert_eq!(uncertain.len(), 3);
    let sent_in = session_of_post(&adapter, 0);
    let mut held = Vec::new();
    reconcile_uncertain(
        &link,
        &screen.shared,
        &screen.ctx,
        &mut uncertain,
        &mut held,
    )
    .await;
    assert_eq!(
        uncertain.len(),
        3,
        "the core has no record: still unconfirmed"
    );
    assert_eq!(adapter.commands(), 3, "and not one of them was sent again");
    assert_eq!(adapter.queries(), 3);
    for (index, entry) in adapter.log().iter().enumerate() {
        if matches!(entry, Entry::Query { .. }) {
            assert_eq!(session_of_post(&adapter, index), sent_in);
        }
    }
}

// Given: the browser's connection, which keeps no Continue display of its own
// When: a Continue is refused for good or of unknown outcome, and a Continue and a message are
//       each refused by receipt and then accepted
// Then: the command carries no number and no thread to settle, and no outcome or number is kept
#[tokio::test]
async fn the_browser_creates_no_continue_refusal_state() {
    use workbench_protocol::{
        commands::{ComposerRole, ContinueChat},
        conversation::ConversationCommand,
    };
    let continue_chat = || {
        Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
            project: ProjectId::new("p").unwrap(),
            thread: tid("t1"),
            composer_role: ComposerRole::Orchestrator,
            model_preference: None,
        }))
    };
    for reply in [
        Ok(HttpReply {
            status: 413,
            body: error_body(None, ErrorCode::LimitExceeded),
        }),
        network(),
    ] {
        let adapter = Adapter::new();
        let rig = Rig::start(adapter.clone());
        rig.installed().await;
        adapter.inner().commands.push_back(reply);
        rig.screen.shared.lock().unwrap().web_outbox.activate();
        rig.actions
            .send(Action::Command {
                command: continue_chat(),
                draft: None,
            })
            .await
            .unwrap();
        rig.settle().await;
        let shared = rig.screen.shared.lock().unwrap();
        assert!(shared.continue_outcomes.is_empty());
        assert_eq!(shared.continue_issued, 0);
    }

    let (_, _, _, link) = draft_rig();
    let screen = Screen::new();
    screen.shared.lock().unwrap().web_outbox.activate();
    for command in [continue_chat(), full_chat("t1", "sub-1", "text")] {
        let mut pending = Pending::command(&command, None);
        pending.issue(&screen.shared);
        assert!(matches!(
            pending,
            Pending::Command {
                continues: None,
                explicit_continue: false,
                issued: 0,
                ..
            }
        ));
        pending.rejected(&mut screen.shared.lock().unwrap(), "refused by receipt");
        crate::core_client::connection::accepted(
            &link,
            &screen.shared,
            &screen.ctx,
            accepted(),
            pending,
        )
        .await;
    }
    let shared = screen.shared.lock().unwrap();
    assert!(shared.continue_outcomes.is_empty());
    assert_eq!(shared.continue_issued, 0);
}

// ---- the draft key at a send (F5, §2.3) -----------------------------------------------------

fn draft_rig() -> (
    Adapter,
    MemoryStore,
    WebCore<Adapter, MemoryStore>,
    HttpLink<Adapter, MemoryStore>,
) {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    (adapter, store, core, link)
}

fn draft_of(store: &MemoryStore, thread: &str) -> Option<String> {
    store.get(&format!("{DRAFT_PREFIX}{thread}"))
}

use super::gate::DRAFT_PREFIX;

// Given: a draft typed in a single tab
// When: it is sent, the core takes it in, and the page is opened again
// Then: the key was removed at the send, and the sent words do not come back as a draft
#[tokio::test]
async fn a_draft_is_removed_when_its_message_is_sent_and_does_not_come_back() {
    let (adapter, store, core, link) = draft_rig();
    core.gate().edit_draft(&tid("t1"), "hello");
    adapter.inner().commands.push_back(network());
    let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) =
        link.command(full_chat("t1", "sub-1", "hello")).await
    else {
        panic!("unknown outcome");
    };
    assert_eq!(
        draft_of(&store, "t1"),
        None,
        "removed at the send, before any answer"
    );
    link.command(full_chat("t1", "sub-2", "second"))
        .await
        .unwrap();
    let _ = core.resend(&request_id).await;
    let reopened = web_core(&Adapter::new(), &store);
    assert_eq!(reopened.gate().draft(&tid("t1")), None);
}

// Given: the key rewritten before the send, to words other than the ones sent
// Then: it stays
#[tokio::test]
async fn a_key_that_holds_other_words_than_the_message_stays() {
    let (_, store, core, link) = draft_rig();
    core.gate().edit_draft(&tid("t1"), "hello");
    store.write_elsewhere(&format!("{DRAFT_PREFIX}t1"), "hello and more");
    link.command(full_chat("t1", "sub-1", "hello"))
        .await
        .unwrap();
    assert_eq!(draft_of(&store, "t1").as_deref(), Some("hello and more"));
}

// Given: the same words stored by another tab
// Then: the shared key is removed; equal text from different tabs cannot be distinguished
#[tokio::test]
async fn the_same_words_stored_by_another_tab_go_with_the_send() {
    let (_, store, _, link) = draft_rig();
    store.write_elsewhere(&format!("{DRAFT_PREFIX}t1"), "hello");
    link.command(full_chat("t1", "sub-1", "hello"))
        .await
        .unwrap();
    assert_eq!(draft_of(&store, "t1"), None);
}

// Given: storage that refuses the record of the message, and a message with an attachment
// When: each is sent
// Then: the send is not stopped, and the key is removed as for any other
#[tokio::test]
async fn a_send_goes_on_when_the_record_cannot_be_stored() {
    let (adapter, store, core, link) = draft_rig();
    core.gate().edit_draft(&tid("t1"), "hello");
    store.refuse_writes(true);
    link.command(full_chat("t1", "sub-1", "hello"))
        .await
        .unwrap();
    assert_eq!(
        adapter.commands(),
        1,
        "the refused write does not stop the send"
    );
    assert_eq!(draft_of(&store, "t1"), None);
    store.refuse_writes(false);

    core.gate().edit_draft(&tid("t2"), "with a file");
    link.command(chat_with_attachment("t2", "sub-2", "with a file"))
        .await
        .unwrap();
    assert_eq!(adapter.commands(), 2);
    assert_eq!(draft_of(&store, "t2"), None);
}

// Given: a message sent, and a draft typed after it
// When: the core's answer arrives in each way (applied, rejected, still unknown)
// Then: the key is never written or removed by an answer
#[tokio::test]
async fn what_the_core_answers_never_touches_the_draft_key() {
    let (adapter, store, core, link) = draft_rig();
    for (index, receipt) in [
        Some(CommandReceiptState::Applied { reply: accepted() }),
        Some(CommandReceiptState::Rejected {
            error: WorkbenchError::new(ErrorCode::StaleRevision, "stale", RetryAdvice::Never),
        }),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let thread = format!("t{index}");
        let submission = format!("sub-{index}");
        core.gate().edit_draft(&tid(&thread), "sent");
        adapter.inner().commands.push_back(network());
        let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) =
            link.command(full_chat(&thread, &submission, "sent")).await
        else {
            panic!("unknown outcome");
        };
        assert_eq!(draft_of(&store, &thread), None, "removed at the send");
        // The person types again before the answer arrives.
        core.gate().edit_draft(&tid(&thread), "typed meanwhile");
        if let Some(receipt) = receipt {
            adapter.inner().receipts.push_back(Ok(receipt));
        }
        let _ = core.resend(&request_id).await;
        assert_eq!(
            draft_of(&store, &thread).as_deref(),
            Some("typed meanwhile"),
            "answer {index}"
        );
    }
}

// Given: a composer that is emptied by the person
// Then: the key is removed (the person's edit, the same one the page at `/` makes)
#[tokio::test]
async fn an_emptied_composer_removes_the_key() {
    let (_, store, core, _) = draft_rig();
    core.gate().edit_draft(&tid("t1"), "hello");
    core.gate().edit_draft(&tid("t1"), "");
    assert_eq!(draft_of(&store, "t1"), None);
}

// ---- a message the core refused is not sent again (§2.3) ----------------------------------

// Given: a message the core refused for good, by its answer or by its receipt
// When: the page is opened again and the same core's receipt is `Unknown` (the core's receipts do
//       not outlast a restart)
// Then: the record is found marked as refused, its text can be restored, and a resend posts nothing
#[tokio::test]
async fn a_message_the_core_refused_is_never_posted_again_after_the_page_is_opened_again() {
    for by_receipt in [false, true] {
        let (adapter, store, core, link) = draft_rig();
        let request_id = if by_receipt {
            let id = lost_message(&adapter, &core, &link).await;
            adapter
                .inner()
                .receipts
                .push_back(Ok(CommandReceiptState::Rejected {
                    error: WorkbenchError::new(
                        ErrorCode::StaleRevision,
                        "stale",
                        RetryAdvice::Never,
                    ),
                }));
            assert!(matches!(core.resend(&id).await, Resend::Settled(Err(_))));
            id
        } else {
            adapter.inner().commands.push_back(Ok(HttpReply {
                status: 409,
                body: error_body(None, ErrorCode::Busy),
            }));
            assert!(refused_with(
                &link.command(full_chat("t1", "sub-1", "kept")).await,
                ErrorCode::Busy
            ));
            adapter
                .log()
                .iter()
                .find_map(|entry| match entry {
                    Entry::Command { request_id, .. } => Some(request_id.clone()),
                    _ => None,
                })
                .unwrap()
        };
        let (posts, healths) = (adapter.commands(), adapter.healths());

        let reopened = web_core(&adapter, &store);
        let found = reopened.gate().recover();
        assert_eq!(
            brief(&found),
            [(request_id.clone(), tid("t1"), true)],
            "by_receipt={by_receipt}"
        );
        // The same core knows nothing of it now.
        adapter
            .inner()
            .receipts
            .push_back(Ok(CommandReceiptState::Unknown));
        assert!(
            matches!(
                reopened.resend(&request_id).await,
                Resend::Refused(NotResent::RefusedByCore)
            ),
            "by_receipt={by_receipt}"
        );
        assert_eq!(adapter.commands(), posts, "by_receipt={by_receipt}");
        assert_eq!(adapter.healths(), healths, "nothing was asked of the core");
        assert!(
            store.get(&pending_key("sub-1")).is_some(),
            "the text can still be restored"
        );
        // Dismissing it removes the record.
        reopened.gate().forget(&request_id);
        assert!(store.get(&pending_key("sub-1")).is_none());
    }
}

// Given: the draft of a new conversation, whose first message is a CreateExecution
// When: it is put to the core, and then the core takes it in
// Then: the key stays while the message is under way (nothing on screen shows it) and goes at the
//       core's answer, and stays when it holds other words by then (the same holds for SendChat
//       elsewhere: its key goes at the send)
#[tokio::test]
async fn the_first_message_of_a_new_conversation_removes_its_draft_key_when_the_core_took_it_in() {
    let (_, store, core, link) = draft_rig();
    core.gate().edit_draft(&tid("new-1"), "hello");
    let prepared = core
        .gate()
        .prepare(&first_chat("new-1", "sub-1", "hello"), &current())
        .unwrap();
    assert_eq!(
        draft_of(&store, "new-1").as_deref(),
        Some("hello"),
        "the key stays while the message is under way"
    );
    core.gate().applied(&prepared.request_id);
    assert_eq!(draft_of(&store, "new-1"), None);

    core.gate().edit_draft(&tid("new-2"), "hello");
    link.command(first_chat("new-2", "sub-2", "hello"))
        .await
        .unwrap();
    assert_eq!(draft_of(&store, "new-2"), None, "removed at the answer");
    let reopened = web_core(&Adapter::new(), &store);
    assert_eq!(
        reopened.gate().draft(&tid("new-2")),
        None,
        "the sent words do not come back as a draft after a reload"
    );

    core.gate().edit_draft(&tid("new-3"), "hello");
    store.write_elsewhere(&format!("{DRAFT_PREFIX}new-3"), "hello and more");
    link.command(first_chat("new-3", "sub-3", "hello"))
        .await
        .unwrap();
    assert_eq!(draft_of(&store, "new-3").as_deref(), Some("hello and more"));
}

// Given: the first message of a new conversation that the core refused for good, and one whose
//        answer was lost
// When: the page is opened again, and the lost one is dismissed
// Then: the words are still in the draft key (a refusal, a lost answer and Dismiss never remove it);
//       a receipt that says the core took the lost one in removes it
#[tokio::test]
async fn the_draft_of_a_first_message_that_was_not_taken_in_is_kept() {
    let (adapter, store, core, link) = draft_rig();
    core.gate().edit_draft(&tid("new-1"), "refused words");
    adapter.inner().commands.push_back(Ok(HttpReply {
        status: 409,
        body: error_body(None, ErrorCode::Busy),
    }));
    assert!(refused_with(
        &link
            .command(first_chat("new-1", "sub-1", "refused words"))
            .await,
        ErrorCode::Busy
    ));
    assert_eq!(draft_of(&store, "new-1").as_deref(), Some("refused words"));
    let reopened = web_core(&Adapter::new(), &store);
    assert_eq!(
        reopened.gate().draft(&tid("new-1")).as_deref(),
        Some("refused words"),
        "a reload finds the words of a message the core refused"
    );

    core.gate().edit_draft(&tid("new-2"), "lost words");
    adapter.inner().commands.push_back(network());
    let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) = link
        .command(first_chat("new-2", "sub-2", "lost words"))
        .await
    else {
        panic!("unknown outcome");
    };
    assert_eq!(draft_of(&store, "new-2").as_deref(), Some("lost words"));
    core.gate().forget(&request_id);
    assert_eq!(
        draft_of(&store, "new-2").as_deref(),
        Some("lost words"),
        "Dismiss does not remove the key"
    );

    core.gate().edit_draft(&tid("new-3"), "found words");
    adapter.inner().commands.push_back(network());
    let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) = link
        .command(first_chat("new-3", "sub-3", "found words"))
        .await
    else {
        panic!("unknown outcome");
    };
    adapter
        .inner()
        .receipts
        .push_back(Ok(CommandReceiptState::Applied { reply: accepted() }));
    assert!(matches!(
        core.resend(&request_id).await,
        Resend::Settled(Ok(_))
    ));
    assert_eq!(
        draft_of(&store, "new-3"),
        None,
        "the receipt says it was taken in"
    );
}

// Given: two messages of one thread with the same words, both refused by the core
// When: the bubble of one is dismissed (by its submission)
// Then: only its record goes, in storage and in the tab; the other can still be restored
#[tokio::test]
async fn dismissing_one_of_two_refused_messages_with_the_same_words_keeps_the_other() {
    let (_, store, core, _) = draft_rig();
    let gate = core.gate();
    let first = gate
        .prepare(&full_chat("t1", "sub-1", "same words"), &current())
        .unwrap();
    let second = gate
        .prepare(&full_chat("t1", "sub-2", "same words"), &current())
        .unwrap();
    gate.refused(&first.request_id);
    gate.refused(&second.request_id);

    gate.forget_submission("sub-1");

    assert!(store.get(&pending_key("sub-1")).is_none());
    assert!(
        store.get(&pending_key("sub-2")).is_some(),
        "the other record stays"
    );
    assert!(gate.lookup(&first.request_id).is_none());
    assert!(
        gate.lookup(&second.request_id)
            .is_some_and(|sent| sent.refused)
    );
}

// Given: a message put to the core whose answer has not come (it is still Sending)
// When: its bubble is dismissed, by its submission, and then the core's answer is a refusal
// Then: the record is gone from storage and stays gone: the late answer writes nothing back
#[tokio::test]
async fn dismissing_a_message_that_is_still_sending_removes_its_record() {
    let (_, store, core, _) = draft_rig();
    let gate = core.gate();
    let prepared = gate
        .prepare(&full_chat("t1", "sub-1", "waiting"), &current())
        .unwrap();
    assert!(store.get(&pending_key("sub-1")).is_some());

    gate.forget_submission("sub-1");
    assert!(store.get(&pending_key("sub-1")).is_none());
    assert!(gate.lookup(&prepared.request_id).is_none());

    gate.refused(&prepared.request_id);
    assert!(
        store.get(&pending_key("sub-1")).is_none(),
        "a late refusal brought the record back"
    );
    let reopened = web_core(&Adapter::new(), &store);
    assert!(reopened.gate().recover().is_empty());
}

// Given: storage that refuses to rewrite the record as refused
// Then: the record is removed rather than left to be posted by a later page
#[tokio::test]
async fn a_record_that_cannot_be_marked_as_refused_is_removed() {
    let (_, store, core, _) = draft_rig();
    let prepared = core
        .gate()
        .prepare(&full_chat("t1", "sub-1", "kept"), &current())
        .unwrap();
    assert!(store.get(&pending_key("sub-1")).is_some());
    store.refuse_writes(true);
    core.gate().refused(&prepared.request_id);
    assert!(store.get(&pending_key("sub-1")).is_none());
}

// ---- the loop -----------------------------------------------------------------------------

struct Rig {
    adapter: Adapter,
    store: MemoryStore,
    screen: Screen,
    actions: tokio::sync::mpsc::Sender<Action>,
    wake: tokio::sync::mpsc::UnboundedSender<Wake>,
    _task: tokio::task::JoinHandle<()>,
}

impl Rig {
    fn start(adapter: Adapter) -> Self {
        Self::start_with(adapter, MemoryStore::default())
    }

    fn start_with(adapter: Adapter, store: MemoryStore) -> Self {
        let screen = Screen::new();
        let (actions, action_rx) = tokio::sync::mpsc::channel(64);
        let (wake, wake_rx) = tokio::sync::mpsc::unbounded_channel();
        let core = web_core(&adapter, &store);
        let task = tokio::spawn(super::serve(
            core,
            action_rx,
            wake_rx,
            screen.shared.clone(),
            screen.ctx.clone(),
        ));
        Self {
            adapter,
            store,
            screen,
            actions,
            wake,
            _task: task,
        }
    }

    /// Let every task run until it waits for something that has not happened. Time does not pass.
    async fn settle(&self) {
        for _ in 0..3000 {
            tokio::task::yield_now().await;
        }
    }

    async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..6000 {
            if done(self) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("never happened: {what}; log: {:?}", self.adapter.log());
    }

    async fn installed(&self) {
        self.until("a session is installed", |rig| {
            rig.screen.shared.lock().unwrap().connected
        })
        .await;
    }

    fn connected(&self) -> bool {
        self.screen.shared.lock().unwrap().connected
    }

    fn thread_ids(&self) -> Vec<String> {
        self.screen
            .shared
            .lock()
            .unwrap()
            .cache
            .threads
            .keys()
            .cloned()
            .collect()
    }

    fn status(&self) -> String {
        self.screen.shared.lock().unwrap().status.clone()
    }

    fn sending(&self) -> bool {
        self.screen.shared.lock().unwrap().sending.contains("t1")
    }

    fn draft(&self) -> Option<String> {
        draft_of(&self.store, "t1")
    }

    fn notice(&self) -> Option<crate::core_client::ReloadNotice> {
        self.screen.shared.lock().unwrap().reload_notice
    }

    async fn advance(&self, by: Duration) {
        self.settle().await;
        tokio::time::advance(by).await;
        self.settle().await;
    }

    /// The person types `text` into the composer of thread `t1` (the page keeps it under the draft
    /// key) and presses Send: the window marks the thread as sending and queues the command.
    async fn send_message(&self, text: &str) {
        assert!(self.store.set(&format!("{DRAFT_PREFIX}t1"), text));
        self.screen
            .shared
            .lock()
            .unwrap()
            .sending
            .insert("t1".into());
        self.actions
            .send(Action::Command {
                command: full_chat("t1", "sub-typed", text),
                draft: Some(("t1".into(), 1)),
            })
            .await
            .unwrap();
    }
}

// Given: a session that is being received
// When: the core ends the stream with `ResyncRequired`
// Then: the old source is closed, the session is read again from a snapshot on one new source,
//       and the new cut replaces the old one
#[tokio::test(start_paused = true)]
async fn a_resync_notice_while_receiving_closes_the_source_and_opens_one_new_one() {
    let rig = Rig::start(Adapter::new());
    rig.installed().await;
    assert_eq!(rig.thread_ids(), ["g0-first"]);
    assert_eq!((rig.adapter.healths(), rig.adapter.opened()), (1, 1));

    rig.adapter.send(0, &resync_required(CUT + 1));
    rig.until("the second source", |rig| rig.adapter.opened() == 2)
        .await;
    rig.settle().await;
    assert!(rig.adapter.is_closed(0), "the old source was closed");
    assert_eq!(rig.adapter.opened(), 2, "one new source, and no more");
    assert_eq!(rig.adapter.healths(), 2, "the core is checked before it");
    assert_eq!(
        rig.thread_ids(),
        ["g1-first"],
        "the new cut replaced the old"
    );
    assert!(rig.connected());
    for entry in rig.adapter.log() {
        if let Entry::Events { scope, .. } = entry {
            assert_eq!(scope, "all_with_system_stats", "never `after`");
        }
    }
}

// Given: a read of the session that is being paged
// When: the core ends the stream with `ResyncRequired` meanwhile
// Then: the pages of that read are dropped, a new read starts on one new source, and what the old
//       one held never reaches the screen; what the person does meanwhile is refused, input kept
#[tokio::test(start_paused = true)]
async fn a_resync_notice_while_paging_drops_the_old_pages_and_refuses_what_is_done_meanwhile() {
    let adapter = Adapter::new();
    adapter.inner().paged = true;
    adapter.inner().hold_pages = true;
    let rig = Rig::start(adapter.clone());
    rig.until("the first page is asked for", |rig| {
        rig.adapter.queries() == 1
    })
    .await;
    rig.adapter.hold_health(true);
    rig.adapter.send(0, &resync_required(CUT + 1));
    rig.until("the second health check", |rig| rig.adapter.healths() == 2)
        .await;
    assert!(rig.adapter.is_closed(0));

    // The new read has not begun: a command is refused and nothing is sent.
    rig.send_message("typed while it is read again").await;
    rig.settle().await;
    assert_eq!(rig.adapter.commands(), 0);
    assert!(rig.status().starts_with("Not sent"), "{}", rig.status());
    assert!(!rig.sending(), "the window is not left waiting");
    assert_eq!(
        rig.draft().as_deref(),
        Some("typed while it is read again"),
        "the input is kept"
    );

    rig.adapter.hold_health(false);
    rig.until("the second source", |rig| rig.adapter.opened() == 2)
        .await;
    rig.until("its first page is asked for", |rig| {
        rig.adapter.queries() == 2
    })
    .await;
    adapter.inner().hold_pages = false;
    rig.adapter.release_pages();
    rig.installed().await;
    assert_eq!(rig.adapter.opened(), 2);
    let mut ids = rig.thread_ids();
    ids.sort();
    assert_eq!(ids, ["g1-first", "g1-last"], "nothing of the first read");
    assert_eq!(rig.adapter.commands(), 0);
}

// Given: a snapshot page the core refuses as stale (`resync_required`), while the stream stays open
// When: the session is read
// Then: it is read again on a new source, once
#[tokio::test(start_paused = true)]
async fn a_page_refused_as_stale_reads_the_session_again_on_one_new_source() {
    let adapter = Adapter::new();
    adapter.inner().paged = true;
    adapter
        .inner()
        .page_errors
        .push_back(ErrorCode::ResyncRequired);
    let rig = Rig::start(adapter.clone());
    rig.installed().await;
    rig.settle().await;
    assert_eq!(rig.adapter.opened(), 2);
    assert!(rig.adapter.is_closed(0));
    let mut ids = rig.thread_ids();
    ids.sort();
    assert_eq!(ids, ["g1-first", "g1-last"]);
}

// Given: a read of the session whose events outgrow the buffer, by count and by bytes
// Then: each is a read again on one new source, with the old one closed
#[tokio::test(start_paused = true)]
async fn a_buffer_that_overflows_reads_the_session_again_by_count_and_by_bytes() {
    for by_bytes in [false, true] {
        let adapter = Adapter::new();
        adapter.inner().paged = true;
        adapter.inner().hold_pages = true;
        let rig = Rig::start(adapter.clone());
        rig.until("the first page is asked for", |rig| {
            rig.adapter.queries() == 1
        })
        .await;
        if by_bytes {
            let text = "x".repeat(16 * 1024);
            for sequence in CUT + 1..=CUT + 200 {
                rig.adapter.send(0, &heavy(sequence, &text));
            }
        } else {
            for sequence in CUT + 1..=CUT + 257 {
                rig.adapter.send(0, &changed(sequence));
            }
        }
        rig.until("the second source", |rig| rig.adapter.opened() == 2)
            .await;
        rig.until("its first page is asked for", |rig| {
            rig.adapter.queries() == 2
        })
        .await;
        assert!(rig.adapter.is_closed(0), "by_bytes={by_bytes}");
        adapter.inner().hold_pages = false;
        rig.adapter.release_pages();
        rig.installed().await;
        rig.settle().await;
        assert_eq!(rig.adapter.opened(), 2, "by_bytes={by_bytes}");
        let mut ids = rig.thread_ids();
        ids.sort();
        assert_eq!(ids, ["g1-first", "g1-last"], "by_bytes={by_bytes}");
    }
}

// Given: a session that is received, whose stream the browser reports as failed
// When: the page waits, then the core is read again
// Then: one new source opens after the backoff, and the loss is shown meanwhile
#[tokio::test(start_paused = true)]
async fn a_failed_stream_is_a_loss_and_one_new_source_opens_after_the_backoff() {
    let rig = Rig::start(Adapter::new());
    rig.installed().await;
    rig.adapter.fail(0);
    rig.until("the loss", |rig| !rig.connected()).await;
    assert!(rig.adapter.is_closed(0));
    rig.settle().await;
    assert_eq!((rig.adapter.healths(), rig.adapter.opened()), (1, 1));
    rig.advance(Duration::from_secs(1)).await;
    assert_eq!((rig.adapter.healths(), rig.adapter.opened()), (2, 2));
    assert!(rig.connected());
}

// Given: a core that cannot be reached
// Then: the pauses between attempts double from a second, on the clock the test moves
#[tokio::test(start_paused = true)]
async fn attempts_after_a_loss_are_paced_by_a_doubling_backoff() {
    let adapter = Adapter::new();
    for _ in 0..3 {
        adapter.inner().health.push_back(network());
    }
    let rig = Rig::start(adapter.clone());
    rig.settle().await;
    assert_eq!(adapter.healths(), 1);
    rig.advance(Duration::from_millis(999)).await;
    assert_eq!(adapter.healths(), 1);
    rig.advance(Duration::from_millis(1)).await;
    assert_eq!(adapter.healths(), 2);
    rig.advance(Duration::from_millis(1999)).await;
    assert_eq!(adapter.healths(), 2);
    rig.advance(Duration::from_millis(1)).await;
    assert_eq!(adapter.healths(), 3);
    rig.advance(Duration::from_secs(4)).await;
    assert_eq!(adapter.healths(), 4);
    assert!(rig.connected());
    assert_eq!(adapter.opened(), 1, "a source only after a healthy answer");
}

// ---- the page's wake-ups (F2) -------------------------------------------------------------

// Given: the loop waits between attempts
// When: the page becomes visible (once, alone and as the backoff ends)
// Then: one attempt is made, never two
#[tokio::test(start_paused = true)]
async fn a_wake_up_while_waiting_makes_one_attempt() {
    for with_expiry in [false, true] {
        let adapter = Adapter::new();
        adapter.inner().health.push_back(network());
        let rig = Rig::start(adapter.clone());
        rig.settle().await;
        assert_eq!(adapter.healths(), 1);
        rig.wake.send(Wake::Visible).unwrap();
        rig.wake.send(Wake::Online).unwrap();
        if with_expiry {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        rig.settle().await;
        assert_eq!(adapter.healths(), 2, "with_expiry={with_expiry}");
        assert_eq!(adapter.opened(), 1);
        rig.advance(Duration::from_secs(60)).await;
        assert_eq!(
            adapter.healths(),
            2,
            "the cut-short pause does not run again"
        );
        assert_eq!(adapter.opened(), 1);
    }
}

// Given: the loop is in each of its other states: the health check, the subscription, the
//        snapshot and receiving
// When: the page becomes visible and the network comes back
// Then: no attempt is added, and what was said does not start one when the next wait begins
#[tokio::test(start_paused = true)]
async fn a_wake_up_in_any_other_state_adds_no_attempt() {
    let adapter = Adapter::new();
    adapter.inner().paged = true;
    adapter.inner().hold_pages = true;
    adapter.hold_health(true);
    adapter.hold_start(true);
    let rig = Rig::start(adapter.clone());
    let shout = |rig: &Rig| {
        for _ in 0..3 {
            rig.wake.send(Wake::Visible).unwrap();
            rig.wake.send(Wake::Online).unwrap();
        }
    };

    rig.settle().await;
    shout(&rig);
    rig.settle().await;
    assert_eq!(
        (adapter.healths(), adapter.opened()),
        (1, 0),
        "health check"
    );

    adapter.hold_health(false);
    rig.until("the subscription", |rig| rig.adapter.opened() == 1)
        .await;
    shout(&rig);
    rig.settle().await;
    assert_eq!(
        (adapter.healths(), adapter.opened()),
        (1, 1),
        "subscription"
    );

    adapter.hold_start(false);
    rig.until("the first page", |rig| rig.adapter.queries() == 1)
        .await;
    shout(&rig);
    rig.settle().await;
    assert_eq!((adapter.healths(), adapter.opened()), (1, 1), "snapshot");

    adapter.inner().hold_pages = false;
    adapter.release_pages();
    rig.installed().await;
    let before = adapter.log().len();
    shout(&rig);
    rig.settle().await;
    assert_eq!(adapter.log().len(), before, "receiving");

    // What was said while receiving is not the reason of the attempt after a loss.
    adapter.fail(0);
    rig.until("the loss", |rig| !rig.connected()).await;
    rig.settle().await;
    assert_eq!(adapter.healths(), 1, "the backoff is waited out");
    rig.advance(Duration::from_secs(1)).await;
    assert_eq!(adapter.healths(), 2);
}

// ---- a core that is not the one the page met (§2.2, N1) -----------------------------------

// Given: a session whose stream the core ends (`SubscriptionClosed`), and a core that now speaks
//        another protocol version
// When: the page reconnects
// Then: only the health check is sent to it: no subscribe, no query, no command; the Reload
//       notice is shown, what the person does is refused with the input kept, and a compatible
//       core is served again
#[tokio::test(start_paused = true)]
async fn an_incompatible_core_after_the_stream_ended_gets_the_health_check_and_nothing_more() {
    for reason in [
        workbench_protocol::events::CloseReason::CoreShuttingDown,
        workbench_protocol::events::CloseReason::ScopeRemoved,
    ] {
        let rig = Rig::start(Adapter::new());
        rig.installed().await;
        let sent_before = rig.adapter.log().len();
        let (commands, queries, opened) = (
            rig.adapter.commands(),
            rig.adapter.queries(),
            rig.adapter.opened(),
        );
        rig.adapter.set_hello(hello(
            "core-1",
            8,
            ProtocolVersion(ProtocolVersion::CURRENT.0 + 1),
        ));
        rig.adapter.send(
            0,
            &event(
                CUT + 1,
                UiEvent::Projection(ProjectionEvent::SubscriptionClosed { reason }),
            ),
        );
        rig.until("the loss", |rig| !rig.connected()).await;
        rig.advance(Duration::from_secs(1)).await;
        assert_eq!(
            rig.notice(),
            Some(crate::core_client::ReloadNotice::Incompatible {
                core: ProtocolVersion::CURRENT.0 + 1,
                page: ProtocolVersion::CURRENT.0,
            }),
            "{reason:?}"
        );

        rig.send_message("kept for the next core").await;
        rig.advance(Duration::from_secs(2)).await;
        rig.advance(Duration::from_secs(4)).await;
        assert!(!rig.sending(), "{reason:?}: the window is not left waiting");
        assert_eq!(
            rig.draft().as_deref(),
            Some("kept for the next core"),
            "{reason:?}: the input is kept"
        );
        let log = rig.adapter.log();
        assert!(
            log[sent_before..]
                .iter()
                .all(|entry| matches!(entry, Entry::Health | Entry::Closed { .. })),
            "{reason:?}: {:?}",
            &log[sent_before..]
        );
        assert_eq!(
            (
                rig.adapter.commands(),
                rig.adapter.queries(),
                rig.adapter.opened()
            ),
            (commands, queries, opened),
            "{reason:?}"
        );
        assert!(
            rig.status().starts_with("This page does not match")
                || rig.status().starts_with("Not sent")
        );
        assert!(!rig.connected());

        // The same core, compatible again: served, and the notice is gone.
        rig.adapter.set_hello(current());
        rig.advance(Duration::from_secs(30)).await;
        rig.installed().await;
        assert_eq!(rig.notice(), None);
        assert_eq!(rig.adapter.opened(), opened + 1);
        assert_eq!(
            rig.draft().as_deref(),
            Some("kept for the next core"),
            "{reason:?}: still kept once a compatible core is served"
        );
    }
}

// Given: a compatible core that is not the one the page first met (another identity, or the
//        same one on another epoch)
// When: the page reconnects to it
// Then: it is served from its own hello, and the page says the core changed
#[tokio::test(start_paused = true)]
async fn a_core_that_changed_is_served_and_the_page_says_so() {
    let mut other_build = current();
    other_build.server_build.revision = Some("another".into());
    for changed in [
        hello("core-2", 7, ProtocolVersion::CURRENT),
        hello("core-1", 9, ProtocolVersion::CURRENT),
        other_build,
    ] {
        let rig = Rig::start(Adapter::new());
        rig.installed().await;
        assert_eq!(rig.notice(), None);
        rig.adapter.set_hello(changed);
        rig.adapter.send(0, &closed(CUT + 1));
        rig.until("the loss", |rig| !rig.connected()).await;
        rig.advance(Duration::from_secs(1)).await;
        rig.installed().await;
        assert_eq!(
            rig.notice(),
            Some(crate::core_client::ReloadNotice::CoreChanged)
        );
        assert_eq!(rig.adapter.opened(), 2);
    }
}

// Given: a command the person sends while the session is connected
// When: it is dispatched by the loop
// Then: it is posted in this page's session and answered through the shared code
#[tokio::test(start_paused = true)]
async fn a_command_of_the_window_is_posted_in_the_session_of_the_page() {
    let rig = Rig::start(Adapter::new());
    rig.installed().await;
    rig.send_message("hello").await;
    rig.until("the command", |rig| rig.adapter.commands() == 1)
        .await;
    rig.settle().await;
    let bodies = rig.adapter.inner().command_bodies.clone();
    let envelope: RequestEnvelope = serde_json::from_slice(&bodies[0]).unwrap();
    assert!(envelope.session_id.as_str().starts_with("s-"));
    assert!(envelope.request_id.as_str().starts_with("req-"));
}

// Given: the core refuses an answer to a question, and a message, for good
// Then: the answer is dropped from the tab; the message stays, to be restored or dismissed
#[tokio::test]
async fn a_refused_message_is_kept_as_not_sent_and_any_other_refused_command_is_dropped() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    for command in [answer(), full_chat("t1", "sub-1", "kept")] {
        adapter.inner().commands.push_back(Ok(HttpReply {
            status: 409,
            body: error_body(None, ErrorCode::StaleRevision),
        }));
        assert!(refused_with(
            &link.command(command).await,
            ErrorCode::StaleRevision
        ));
    }
    let ids: Vec<RequestId> = adapter
        .log()
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::Command { request_id, .. } => Some(request_id),
            _ => None,
        })
        .collect();
    assert!(core.gate().lookup(&ids[0]).is_none());
    assert!(core.gate().lookup(&ids[1]).is_some());
    assert!(store.get(&pending_key("sub-1")).is_some());
}

// Given: an answer to a question and a message with an attachment, which only this tab holds,
//        each of unknown outcome
// When: the person asks to send each again in the same tab
// Then: the receipt is asked for in the session the request was first sent in, and the same
//       envelope (the same bytes, id and payload) is posted
#[tokio::test]
async fn a_request_held_in_the_tab_alone_is_resent_from_its_own_bytes() {
    let adapter = Adapter::new();
    let store = MemoryStore::default();
    let core = web_core(&adapter, &store);
    let link = core.link(current());
    let commands = [answer(), chat_with_attachment("t1", "sub-a", "with a file")];
    for (index, command) in commands.iter().enumerate() {
        adapter.inner().commands.push_back(network());
        let Err(ClientError::Transport(TransportError::OutcomeUnknown { request_id })) =
            link.command(command.clone()).await
        else {
            panic!("unknown outcome");
        };
        let first = adapter.inner().command_bodies.last().unwrap().clone();
        let first_session = core.gate().session_of(&request_id).to_string();
        let log_before = adapter.log().len();

        let resend = core.resend(&request_id).await;
        assert!(matches!(resend, Resend::Posted(Ok(_))), "{resend:?}");
        let log = adapter.log();
        let asked = log[log_before..]
            .iter()
            .find_map(|entry| match entry {
                Entry::Query { session, what, .. } if what == "receipt" => Some(session.clone()),
                _ => None,
            })
            .expect("the receipt was asked for");
        assert_eq!(asked, first_session, "command {index}");
        let posted = adapter.inner().command_bodies.last().unwrap().clone();
        assert_eq!(posted, first, "command {index}: the same bytes");
        let envelope: RequestEnvelope = serde_json::from_slice(&posted).unwrap();
        assert_eq!(envelope.request_id, request_id);
        assert_eq!(envelope.body, RequestBody::Command(command.clone()));
        assert!(
            store.keys(PENDING_PREFIX).is_empty(),
            "nothing of it was ever in storage"
        );
    }
}

// Given: a core that speaks another protocol version from the very first connection
// Then: only the health check is ever sent to it, the Reload notice is shown, and what the person
//       types is refused with the input kept
#[tokio::test(start_paused = true)]
async fn a_core_incompatible_from_the_first_connection_gets_only_the_health_check() {
    let adapter = Adapter::new();
    adapter.set_hello(hello(
        "core-1",
        7,
        ProtocolVersion(ProtocolVersion::CURRENT.0 + 1),
    ));
    let rig = Rig::start(adapter.clone());
    rig.settle().await;
    assert_eq!(
        rig.notice(),
        Some(crate::core_client::ReloadNotice::Incompatible {
            core: ProtocolVersion::CURRENT.0 + 1,
            page: ProtocolVersion::CURRENT.0,
        })
    );
    rig.send_message("kept").await;
    rig.advance(Duration::from_secs(1)).await;
    rig.advance(Duration::from_secs(2)).await;
    assert!(adapter.healths() >= 2);
    assert!(
        adapter
            .log()
            .iter()
            .all(|entry| matches!(entry, Entry::Health)),
        "{:?}",
        adapter.log()
    );
    assert!(!rig.connected());
    assert!(!rig.sending());
    assert_eq!(rig.draft().as_deref(), Some("kept"));
    assert!(rig.status().contains("Reload") || rig.status().starts_with("Not sent"));
}

// Given: a connection that was lost, and a reconnection whose health check has passed but whose
//        snapshot is not read yet; the old screen is still shown
// When: the person presses Send on it
// Then: nothing is posted, not even once the new cut is installed, and the input is kept
#[tokio::test(start_paused = true)]
async fn what_is_done_on_the_old_screen_while_reconnecting_is_not_sent_on_the_new_connection() {
    let adapter = Adapter::new();
    let rig = Rig::start(adapter.clone());
    rig.installed().await;
    adapter.inner().paged = true;
    adapter.inner().hold_pages = true;
    adapter.fail(0);
    rig.until("the loss", |rig| !rig.connected()).await;
    rig.advance(Duration::from_secs(1)).await;
    rig.until("the first page of the new read", |rig| {
        rig.adapter.queries() == 2
    })
    .await;
    assert_eq!(adapter.healths(), 2, "the new core passed its health check");

    rig.send_message("typed on the old screen").await;
    rig.settle().await;
    assert_eq!(adapter.commands(), 0);
    assert!(!rig.sending());
    assert_eq!(rig.draft().as_deref(), Some("typed on the old screen"));

    // Pressed so late that it is still queued when the new cut is installed.
    adapter.inner().hold_pages = false;
    rig.send_message("typed at the last moment").await;
    adapter.release_pages();
    rig.installed().await;
    rig.settle().await;
    assert_eq!(adapter.commands(), 0, "nothing of the old screen is posted");
    assert!(!rig.sending());
    assert_eq!(rig.draft().as_deref(), Some("typed at the last moment"));
}

// Given: a message of unknown outcome, whose explicit resend is itself refused for good
// When: the page is opened again and the same core's receipt is `Unknown`
// Then: the text can be restored, and no POST is made from the record
#[tokio::test]
async fn a_resend_that_is_refused_for_good_is_never_posted_again() {
    let (adapter, store, core, link) = draft_rig();
    let request_id = lost_message(&adapter, &core, &link).await;
    adapter.inner().commands.push_back(Ok(HttpReply {
        status: 409,
        body: error_body(Some(&request_id), ErrorCode::Busy),
    }));
    let resend = core.resend(&request_id).await;
    assert!(
        matches!(&resend, Resend::Posted(Err(ClientError::Server(error))) if error.code == ErrorCode::Busy),
        "{resend:?}"
    );
    assert!(
        core.gate()
            .lookup(&request_id)
            .is_some_and(|sent| sent.refused)
    );
    assert!(matches!(
        core.resend(&request_id).await,
        Resend::Refused(NotResent::RefusedByCore)
    ));

    let reopened = web_core(&adapter, &store);
    assert_eq!(
        brief(&reopened.gate().recover()),
        [(request_id.clone(), tid("t1"), true)]
    );
    adapter
        .inner()
        .receipts
        .push_back(Ok(CommandReceiptState::Unknown));
    let posts = adapter.commands();
    assert!(matches!(
        reopened.resend(&request_id).await,
        Resend::Refused(NotResent::RefusedByCore)
    ));
    assert_eq!(adapter.commands(), posts, "no POST from the record");
    assert!(
        store.get(&pending_key("sub-1")).is_some(),
        "text restorable"
    );
}

/// What a test compares of the records found in storage: which request, of which thread, and
/// whether the core refused it.
fn brief(found: &[Recovered]) -> Vec<(RequestId, ThreadId, bool)> {
    found
        .iter()
        .map(|record| {
            (
                record.request_id.clone(),
                record.thread.clone(),
                record.refused,
            )
        })
        .collect()
}

// ---- what the screen finds when the page opens, and Resend (plan v3 §2.3, C5) ----------------

impl Rig {
    fn outbox(&self) -> Vec<(String, crate::core_client::web_shell::outbox::State)> {
        self.screen
            .shared
            .lock()
            .unwrap()
            .web_outbox
            .entries()
            .iter()
            .map(|entry| (entry.text.clone(), entry.state.clone()))
            .collect()
    }
}

/// A store that an earlier page left a message of unknown outcome in.
async fn store_with_a_lost_message() -> (Adapter, MemoryStore, RequestId) {
    let (adapter, store, core, link) = draft_rig();
    let request_id = lost_message(&adapter, &core, &link).await;
    (adapter, store, request_id)
}

// Given: an earlier page left a message of unknown outcome, and the receipt of the core says
//        Unknown, Rejected or Applied
// When: the page opens and connects
// Then: Unknown is shown as Unconfirmed, Rejected as Not sent, and Applied is not shown at all
#[tokio::test]
async fn what_an_earlier_page_left_is_asked_about_and_shown_by_its_receipt() {
    use crate::core_client::web_shell::outbox::State;
    for (receipt, shown) in [
        (CommandReceiptState::Unknown, Some(State::Unconfirmed)),
        (
            CommandReceiptState::Rejected {
                error: WorkbenchError::new(ErrorCode::Busy, "busy", RetryAdvice::Never),
            },
            None,
        ),
        (CommandReceiptState::Applied { reply: accepted() }, None),
    ] {
        let (adapter, store, _) = store_with_a_lost_message().await;
        adapter.inner().receipts.push_back(Ok(receipt.clone()));
        let rig = Rig::start_with(adapter, store);
        rig.installed().await;
        rig.settle().await;
        let outbox = rig.outbox();
        match (&receipt, shown) {
            (CommandReceiptState::Unknown, Some(state)) => {
                assert_eq!(outbox, [("kept".to_owned(), state)]);
            }
            (CommandReceiptState::Rejected { .. }, _) => {
                assert!(matches!(
                    outbox.as_slice(),
                    [(text, State::NotSent(_))] if text == "kept"
                ));
            }
            _ => assert!(outbox.is_empty(), "the core took it in: {outbox:?}"),
        }
    }
}

// Given: a recovered message that is Unconfirmed
// When: the screen asks Resend
// Then: the receipt is asked again, the stored bytes are posted once the receipt says Unknown,
//       and the bubble goes when the core takes it in
#[tokio::test]
async fn resend_from_the_screen_posts_the_stored_message_and_settles_the_bubble() {
    let (adapter, store, request_id) = store_with_a_lost_message().await;
    adapter
        .inner()
        .receipts
        .push_back(Ok(CommandReceiptState::Unknown));
    let rig = Rig::start_with(adapter.clone(), store);
    rig.installed().await;
    rig.settle().await;
    assert_eq!(rig.outbox().len(), 1);
    let posts = adapter.commands();
    adapter
        .inner()
        .receipts
        .push_back(Ok(CommandReceiptState::Unknown));
    rig.actions
        .send(Action::Web(
            crate::core_client::connection::WebAction::Resend(request_id),
        ))
        .await
        .unwrap();
    rig.until("the message is posted again", |rig| {
        rig.adapter.commands() == posts + 1
    })
    .await;
    rig.settle().await;
    assert!(rig.outbox().is_empty(), "taken in: {:?}", rig.outbox());
}

// Given: a message of this page, answered at once, or lost and then sent again with Resend
// When: the core takes it in
// Then: its bubble waits for its row, and the Resend is over
#[tokio::test]
async fn a_reply_or_a_resend_leaves_the_bubble_waiting_for_its_row() {
    use crate::core_client::web_shell::outbox::State;
    for lost in [false, true] {
        let adapter = Adapter::new();
        let rig = Rig::start(adapter.clone());
        rig.installed().await;
        if lost {
            adapter.inner().commands.push_back(network());
        }
        {
            let mut shared = rig.screen.shared.lock().unwrap();
            shared.web_outbox.activate();
            shared
                .web_outbox
                .begin(tid("t1"), "words".to_owned(), Some("sub-1".into()));
            shared.sending.insert("t1".into());
        }
        rig.actions
            .send(Action::Command {
                command: full_chat("t1", "sub-1", "words"),
                draft: Some(("t1".into(), 1)),
            })
            .await
            .unwrap();
        rig.settle().await;
        if lost {
            assert_eq!(rig.outbox(), [("words".to_owned(), State::Unconfirmed)]);
            let posts = adapter.commands();
            let request = {
                let mut shared = rig.screen.shared.lock().unwrap();
                let request = shared.web_outbox.entries()[0].request.clone().unwrap();
                shared.web_outbox.resending(&request, true, None);
                request
            };
            adapter
                .inner()
                .receipts
                .push_back(Ok(CommandReceiptState::Unknown));
            rig.actions
                .send(Action::Web(
                    crate::core_client::connection::WebAction::Resend(request),
                ))
                .await
                .unwrap();
            rig.until("the message is posted again", |rig| {
                rig.adapter.commands() == posts + 1
            })
            .await;
            rig.settle().await;
        }
        assert_eq!(
            rig.outbox(),
            [("words".to_owned(), State::Accepted)],
            "lost: {lost}"
        );
        let shared = rig.screen.shared.lock().unwrap();
        let entry = &shared.web_outbox.entries()[0];
        assert!(entry.accepted_at.is_some() && !entry.busy);
    }
}

// Given: a message the screen shows as sending, and the adapter refuses it before the backend
//        sees it (413, no request id), or the reply is lost
// When: the answer arrives
// Then: a refusal is Not sent (never Unconfirmed), and a lost reply is Unconfirmed
#[tokio::test]
async fn a_refusal_in_front_of_the_backend_is_not_sent_and_a_lost_reply_is_unconfirmed() {
    use crate::core_client::web_shell::outbox::State;
    for (reply, unconfirmed) in [
        (
            Ok(HttpReply {
                status: 413,
                body: error_body(None, ErrorCode::LimitExceeded),
            }),
            false,
        ),
        (network(), true),
    ] {
        let adapter = Adapter::new();
        let rig = Rig::start(adapter.clone());
        rig.installed().await;
        adapter.inner().commands.push_back(reply);
        {
            let mut shared = rig.screen.shared.lock().unwrap();
            shared.web_outbox.activate();
            shared
                .web_outbox
                .begin(tid("t1"), "a very long message".to_owned(), None);
            shared.sending.insert("t1".into());
        }
        rig.actions
            .send(Action::Command {
                command: full_chat("t1", "sub-413", "a very long message"),
                draft: Some(("t1".into(), 1)),
            })
            .await
            .unwrap();
        rig.settle().await;
        let outbox = rig.outbox();
        match outbox.as_slice() {
            [(text, State::Unconfirmed)] if unconfirmed => {
                assert_eq!(text, "a very long message");
            }
            [(text, State::NotSent(_))] if !unconfirmed => {
                assert_eq!(text, "a very long message");
            }
            other => panic!("unconfirmed={unconfirmed}: {other:?}"),
        }
    }
}

// Given: the first message of a new conversation, whose screen draws no bubble, and the person
//        has typed nothing since
// When: the core (or the adapter in front of it) refuses it for good
// Then: its words are back in the composer, there is no bubble left to hide them in, and the
//       conversation is still a new one
#[tokio::test]
async fn a_first_message_refused_for_good_goes_back_to_the_composer_of_the_new_conversation() {
    for reply in [
        Ok(HttpReply {
            status: 413,
            body: error_body(None, ErrorCode::LimitExceeded),
        }),
        Ok(HttpReply {
            status: 409,
            body: error_body(None, ErrorCode::Busy),
        }),
    ] {
        let adapter = Adapter::new();
        let rig = Rig::start(adapter.clone());
        rig.installed().await;
        adapter.inner().commands.push_back(reply);
        {
            let mut shared = rig.screen.shared.lock().unwrap();
            shared.web_outbox.activate();
            shared
                .web_outbox
                .begin(tid("new-1"), "first words".to_owned(), Some("sub-1".into()));
            shared.sending.insert("new-1".into());
            shared.new_conversations.insert(
                workbench_protocol::ids::ProjectId::new("p").unwrap(),
                tid("new-1"),
            );
        }
        rig.actions
            .send(Action::Command {
                command: first_chat("new-1", "sub-1", "first words"),
                draft: Some(("new-1".into(), 1)),
            })
            .await
            .unwrap();
        rig.settle().await;
        let shared = rig.screen.shared.lock().unwrap();
        assert_eq!(
            shared.drafts.get("new-1").map(|draft| draft.text.as_str()),
            Some("first words")
        );
        assert!(shared.web_outbox.entries().is_empty());
        assert!(!shared.sending.contains("new-1"));
        assert_eq!(shared.new_conversations.len(), 1);
    }
}

// Given: the first message A of a new conversation whose answer was lost (Unconfirmed), and then a
//        message B of the same conversation
// When: B is refused for good
// Then: B's words are in the composer and in the draft key, not A's; A is still waiting as it was
#[tokio::test]
async fn a_refused_first_message_restores_its_own_words_and_not_an_older_one_of_the_thread() {
    use crate::core_client::web_shell::{drafts::MemoryDrafts, outbox::State};
    let drafts = MemoryDrafts::installed();
    let adapter = Adapter::new();
    let rig = Rig::start(adapter.clone());
    rig.installed().await;
    {
        let mut shared = rig.screen.shared.lock().unwrap();
        shared.web_outbox.activate();
        shared.new_conversations.insert(
            workbench_protocol::ids::ProjectId::new("p").unwrap(),
            tid("new-1"),
        );
    }
    for (words, submission, reply) in [
        ("A words", "sub-a", network()),
        (
            "B words",
            "sub-b",
            Ok(HttpReply {
                status: 409,
                body: error_body(None, ErrorCode::Busy),
            }),
        ),
    ] {
        adapter.inner().commands.push_back(reply);
        {
            let mut shared = rig.screen.shared.lock().unwrap();
            shared
                .web_outbox
                .begin(tid("new-1"), words.to_owned(), Some(submission.into()));
            shared.sending.insert("new-1".into());
        }
        rig.actions
            .send(Action::Command {
                command: first_chat("new-1", submission, words),
                draft: Some(("new-1".into(), 1)),
            })
            .await
            .unwrap();
        rig.settle().await;
    }
    let shared = rig.screen.shared.lock().unwrap();
    assert_eq!(
        shared.drafts.get("new-1").map(|draft| draft.text.as_str()),
        Some("B words")
    );
    assert_eq!(drafts.text("new-1").as_deref(), Some("B words"));
    let waiting: Vec<_> = shared
        .web_outbox
        .entries()
        .iter()
        .map(|entry| (entry.text.as_str(), entry.state.clone()))
        .collect();
    assert_eq!(waiting, [("A words", State::Unconfirmed)]);
}

// Given: the unsent new conversation of a project, kept by one tab (its own storage for the tab)
// When: the page is opened again in that tab, and in another tab of the same browser
// Then: the same tab finds the id (and the project of that id); the other tab finds none, while the
//       drafts of both are in the one storage the browser shares
#[test]
fn the_id_of_a_new_conversation_belongs_to_the_tab_that_made_it() {
    use crate::core_client::web_shell::drafts::DraftStore;
    let project = workbench_protocol::ids::ProjectId::new("p").unwrap();
    let (local, tab) = (MemoryStore::default(), MemoryStore::default());
    let first = Gate::new(local.clone()).with_tab_store(tab.clone());
    first.keep_new_conversation(&project, &tid("new-1"));
    first.edit_draft(&tid("new-1"), "kept words");

    let reloaded = Gate::new(local.clone()).with_tab_store(tab);
    assert_eq!(reloaded.new_conversation(&project), Some(tid("new-1")));
    assert_eq!(
        reloaded.new_conversation_project(&tid("new-1")),
        Some(project.clone())
    );
    assert_eq!(reloaded.draft(&tid("new-1")).as_deref(), Some("kept words"));

    let other = Gate::new(local.clone()).with_tab_store(MemoryStore::default());
    assert_eq!(other.new_conversation(&project), None);
    assert_eq!(other.new_conversation_project(&tid("new-1")), None);
    assert_eq!(
        other.draft(&tid("new-1")).as_deref(),
        Some("kept words"),
        "the drafts are the browser's, not the tab's"
    );

    reloaded.forget_new_conversation("new-1");
    assert_eq!(reloaded.new_conversation(&project), None);
}
