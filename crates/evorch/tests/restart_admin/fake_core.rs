//! A core that speaks the workbench protocol over a local socket or pipe and
//! answers the restart administration. Everything it saw is kept, and tests
//! wait on what it saw (never on time).
#![allow(dead_code)]

#[cfg(target_os = "linux")]
use std::path::{Path as Endpoint, PathBuf};
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeServer as Stream;
#[cfg(target_os = "linux")]
use tokio::net::{UnixListener, UnixStream as Stream};
#[cfg(windows)]
#[path = "windows_pipe.rs"]
mod windows_pipe;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, mpsc},
    task::JoinHandle,
};
#[cfg(windows)]
pub use windows_pipe::Endpoint;
use workbench_protocol::namespaces::lifecycle::restart::RestartRequest;
use workbench_protocol::{
    ErrorCode, RetryAdvice, WorkbenchError,
    commands::{Command, CommandDisposition, CommandReply, CommandResult},
    envelope::{
        Control, ReplyEnvelope, ReplyPayload, ReplyResult, RequestBody, RequestEnvelope,
        ServerFrame,
    },
    events::{EventCursor, EventEnvelope, SubscriptionStarted, UiEvent},
    framing::{FrameDecoder, decode_payload, encode_frame},
    handshake::{
        ActivityCounts, BuildInfo, Capability, ClientHello, CoreState, CoreStatus, HandshakeReply,
        ProtocolVersion, ServerHello, WireLimits,
    },
    ids::{CoreIdentity, RestartId, SnapshotId, SubscriptionId},
    namespaces::lifecycle::{
        AdminId, AdminOperationState, AdminOutcome, AdminReceipt, LifecycleCommand, LifecycleEvent,
        LifecycleQuery, LifecycleReply, LifecycleResult, RestartPhase,
        owned_graphs::{OwnedGraphView, OwnedGraphsQuery, OwnedGraphsReply, UndisposedGraphs},
        quarantine::{QuarantineDetail, QuarantineQuery, QuarantineReply},
        restart::{
            AdminAuditDiagnostics, RestartCommand, RestartManagementStatus, RestartQuery,
            RestartReply, RestartStatus, RestartTarget, RestartTargets, ShellBlockers,
        },
    },
    queries::{Query, QueryReply},
    wire::{InstanceEpoch, Revision, Sequence},
};

#[derive(Clone, Debug)]
pub struct Seen {
    pub conn: usize,
    pub epoch: u64,
    pub body: RequestBody,
}

/// A page query the core was asked to hold back.
#[derive(Clone, Debug)]
pub struct ParkedPage {
    pub conn: usize,
    pub request_id: workbench_protocol::ids::RequestId,
    pub query: workbench_protocol::queries::ReadSnapshot,
}

/// The thread a snapshot page of this fake carries: named by the cut (the subscribe it
/// answers), the page and the place on it, so a reader can tell which cut an item is of.
pub fn snapshot_thread(
    snapshot: &str,
    page: usize,
    item: usize,
) -> workbench_protocol::views::ThreadSummary {
    use workbench_protocol::{
        ids::{ProjectId, ThreadId},
        views::{ThreadState, ThreadSummary},
        wire::UnixMillis,
    };
    ThreadSummary {
        archived: false,
        pinned: false,
        tree: None,
        id: ThreadId::new(format!("{snapshot}-p{page}-i{item}")).unwrap(),
        project: ProjectId::new("p").unwrap(),
        title: "t".into(),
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

#[derive(Clone, Debug)]
pub enum OnRequest {
    /// Accept the restart: a pending receipt.
    Accept,
    /// Read the request and close the connection without a reply: the ACK is lost.
    DropConnection,
    /// Emit the armed handoff notice, then EOF before replying to the command.
    RestartBeforeReply,
    Reject(WorkbenchError),
    /// Read the request and say nothing; the connection stays open.
    Silent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Readback {
    Operation,
    AfterFirstOperation,
    StatusFor,
}

#[derive(Clone, Debug)]
pub enum PrepareMode {
    /// A build that never ends.
    Silent,
    Reply(Box<workbench_protocol::namespaces::lifecycle::update::UpdatePrepared>),
    Error(WorkbenchError),
}

/// How a save of the whole config document is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveMode {
    /// Applied, and answered as done.
    Ready,
    /// Applied, and answered as under way until the operation is asked about.
    Pending,
    /// Not applied; the operation ends with this code.
    Failed(ErrorCode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscribeMode {
    /// Replay when the cursor is of this epoch, a snapshot otherwise.
    Honest,
    /// Always answer with a replay, as a broken successor would.
    AlwaysReplay,
}

pub struct State {
    pub phase: RestartPhase,
    pub revision: u64,
    pub restart_id: Option<RestartId>,
    pub audit_warning: bool,
    pub on_request: OnRequest,
    pub subscribe_mode: SubscribeMode,
    /// Read subscribe requests but never answer them.
    pub hold_subscribe: bool,
    /// Fail this many subscriptions before answering normally.
    pub fail_subscribes: usize,
    pub reject_handshake: bool,
    /// Offer a second snapshot page that is never answered, so that the snapshot
    /// stays unread while the core says something else.
    pub hold_snapshot_page: bool,
    /// Pages after the initial one that the snapshot of every subscription has; each is
    /// answered with [`State::items_per_page`] threads.
    pub snapshot_continuations: usize,
    /// A snapshot of this many threads and runs, paged by the limit each query asks for
    /// (the subscribe returns the first 50), instead of the fixed pages above.
    pub sized_snapshot: Option<(usize, usize)>,
    /// Name the items of a sized snapshot alike in every cut, so that a thread stays the
    /// same one across cuts and a window can keep it selected.
    pub stable_item_ids: bool,
    /// Items and bytes of a sized snapshot the core has put on the wire, pages and the
    /// subscribe's first page together.
    pub served_items: usize,
    pub served_bytes: usize,
    /// Answer a committed-history read with one message.
    pub answer_history: bool,
    /// Hold the answers to committed-history reads (see [`State::answer_history`]) until
    /// [`FakeCore::release_history`]: the asker waits on a round trip the test controls.
    pub park_history: bool,
    pub parked_history: Vec<(usize, workbench_protocol::ids::RequestId, ReplyResult)>,
    pub items_per_page: usize,
    /// Park the page queries instead of answering them; [`FakeCore::release_snapshot_pages`]
    /// answers every parked one, late, as the core of the cut it was asked for would.
    pub park_snapshot_pages: bool,
    pub parked_pages: Vec<ParkedPage>,
    /// Refuse this many page queries as stale (`ResyncRequired`).
    pub refuse_snapshot_pages: usize,
    /// The sequence of the cut every snapshot is taken at.
    pub snapshot_sequence: u64,
    /// The subscription each subscribe started, by connection.
    pub started: Vec<(usize, SubscriptionId)>,
    /// Handshakes accepted: one per connection a client made.
    pub handshakes: usize,
    /// Read operation queries but never answer them.
    pub hold_operation_status: bool,
    pub busy_read: Option<Readback>,
    pub blockers: Option<ShellBlockers>,
    pub quarantine: Option<QuarantineDetail>,
    pub graph: Option<OwnedGraphView>,
    pub undisposed: Option<UndisposedGraphs>,
    pub operations: HashMap<String, AdminReceipt>,
    /// The update targets the core lists (`None`: it has no Update facade).
    pub update_targets: Option<Vec<String>>,
    /// What the core says is running (`GetCoreStatus`).
    pub running: ActivityCounts,
    /// How a Prepare is answered.
    pub prepare: PrepareMode,
    /// The text of the config file the core holds (`None`: it answers no settings read), and how
    /// many times a save changed it; the revision it names follows that count.
    pub settings_document: Option<String>,
    pub settings_saves: u8,
    /// Why the snapshot has no usable document; a file that cannot be shown is answered with an
    /// empty text and the revision of the real file, as the core does.
    pub settings_problem: Option<workbench_protocol::namespaces::settings::SettingsProblem>,
    pub save: SaveMode,
    pub seen: Vec<Seen>,
    pub served_status: Vec<RestartPhase>,
    pub subscribes: Vec<(usize, Option<EventCursor>, bool)>,
}

pub struct FakeCore {
    pub epoch: u64,
    #[cfg(target_os = "linux")]
    path: PathBuf,
    #[cfg(windows)]
    endpoint: Endpoint,
    shared: Arc<Shared>,
    #[cfg(target_os = "linux")]
    accept: JoinHandle<()>,
}

type Connection = (usize, mpsc::UnboundedSender<Vec<u8>>, JoinHandle<()>);

struct Shared {
    epoch: u64,
    identity: String,
    capabilities: Vec<Capability>,
    state: Mutex<State>,
    changed: Notify,
    connections: Mutex<Vec<Connection>>,
    subscription_ids: Mutex<HashMap<usize, Vec<SubscriptionId>>>,
    sequence: Mutex<u64>,
}

fn build() -> BuildInfo {
    BuildInfo {
        name: "fake-core".into(),
        version: "0".into(),
        revision: None,
    }
}

pub fn id(text: &str) -> AdminId {
    AdminId::new(text).unwrap()
}

pub fn cursor(epoch: u64, sequence: u64) -> EventCursor {
    EventCursor {
        core_epoch: InstanceEpoch(epoch),
        sequence: Sequence(sequence),
    }
}

impl FakeCore {
    pub fn start(path: &Endpoint, epoch: u64, capabilities: Vec<Capability>) -> Self {
        Self::start_as(path, epoch, capabilities, "fake-core")
    }

    /// A core of the given identity, as a launcher that names the core it wants requires.
    pub fn start_as(
        path: &Endpoint,
        epoch: u64,
        capabilities: Vec<Capability>,
        identity: &str,
    ) -> Self {
        let shared = Arc::new(Shared {
            epoch,
            identity: identity.to_owned(),
            capabilities,
            state: Mutex::new(State {
                phase: RestartPhase::Running,
                revision: 1,
                restart_id: None,
                audit_warning: false,
                on_request: OnRequest::Accept,
                subscribe_mode: SubscribeMode::Honest,
                hold_subscribe: false,
                fail_subscribes: 0,
                reject_handshake: false,
                hold_snapshot_page: false,
                snapshot_continuations: 0,
                sized_snapshot: None,
                stable_item_ids: false,
                served_items: 0,
                served_bytes: 0,
                answer_history: false,
                park_history: false,
                parked_history: Vec::new(),
                items_per_page: 0,
                park_snapshot_pages: false,
                parked_pages: Vec::new(),
                refuse_snapshot_pages: 0,
                snapshot_sequence: 1,
                started: Vec::new(),
                handshakes: 0,
                hold_operation_status: false,
                busy_read: None,
                blockers: None,
                quarantine: None,
                graph: None,
                undisposed: None,
                operations: HashMap::new(),
                update_targets: None,
                running: ActivityCounts::default(),
                prepare: PrepareMode::Silent,
                settings_document: None,
                settings_saves: 0,
                settings_problem: None,
                save: SaveMode::Ready,
                seen: Vec::new(),
                served_status: Vec::new(),
                subscribes: Vec::new(),
            }),
            changed: Notify::new(),
            connections: Mutex::new(Vec::new()),
            subscription_ids: Mutex::new(HashMap::new()),
            sequence: Mutex::new(1),
        });
        #[cfg(target_os = "linux")]
        let accept = {
            let _ = std::fs::remove_file(path);
            let listener =
                core_instance::bind_private_socket(path).expect("bind the fake core socket");
            listener.set_nonblocking(true).unwrap();
            let listener = UnixListener::from_std(listener).unwrap();
            let shared = shared.clone();
            tokio::spawn(async move {
                let mut next = 0usize;
                while let Ok((stream, _)) = listener.accept().await {
                    next += 1;
                    register(stream, &shared, next);
                }
            })
        };
        #[cfg(windows)]
        path.activate(shared.clone());
        Self {
            epoch,
            #[cfg(target_os = "linux")]
            path: path.to_owned(),
            #[cfg(target_os = "linux")]
            accept,
            #[cfg(windows)]
            endpoint: path.clone(),
            shared,
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until `ready` holds. Re-checked after every request the core handles.
    pub async fn wait_for(&self, ready: impl Fn(&State) -> bool) {
        loop {
            let notified = self.shared.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready(&self.state()) {
                return;
            }
            notified.await;
        }
    }

    pub fn commands(&self) -> Vec<Command> {
        self.state()
            .seen
            .iter()
            .filter_map(|s| match &s.body {
                RequestBody::Command(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn restart_commands(&self) -> Vec<RestartCommand> {
        self.commands()
            .into_iter()
            .filter_map(|c| match c {
                Command::Lifecycle(LifecycleCommand::Restart(r)) => Some(r),
                _ => None,
            })
            .collect()
    }

    /// Change the phase and tell every subscriber the management state changed.
    pub fn set_phase(&self, phase: RestartPhase) {
        {
            let mut state = self.state();
            state.phase = phase;
            state.revision += 1;
        }
        self.push(UiEvent::Lifecycle(LifecycleEvent::AdminChanged {
            revision: Revision(self.state().revision),
            restarting: phase != RestartPhase::Running,
        }));
    }

    pub fn complete_operation(&self, op: &str, outcome: AdminOutcome) {
        let mut state = self.state();
        let audit_warning = state.audit_warning;
        state.operations.insert(
            op.into(),
            AdminReceipt {
                operation_id: id(op),
                state: AdminOperationState::Completed,
                outcome,
                audit_warning,
            },
        );
    }

    pub fn announce_handoff(&self) {
        use workbench_protocol::{events::CloseReason, namespaces::projection::ProjectionEvent};
        let mut status = hello(&self.shared).status;
        status.state = CoreState::Restarting;
        self.push(UiEvent::Lifecycle(LifecycleEvent::CoreStatusChanged {
            status,
        }));
        self.push(UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::CoreShuttingDown,
        }));
        self.stop_after_flush();
    }

    /// Push an event to every live subscription.
    pub fn push(&self, event: UiEvent) {
        let sequence = {
            let mut s = self.shared.sequence.lock().unwrap();
            *s += 1;
            *s
        };
        self.push_at(sequence, event);
    }

    /// Push an event to every live subscription at this sequence of the core's epoch.
    pub fn push_at(&self, sequence: u64, event: UiEvent) {
        let subs = self.shared.subscription_ids.lock().unwrap().clone();
        let connections = self.shared.connections.lock().unwrap();
        for (conn, tx, _) in connections.iter() {
            for subscription_id in subs.get(conn).into_iter().flatten() {
                let frame = ServerFrame::Event(Box::new(EventEnvelope {
                    subscription_id: subscription_id.clone(),
                    cursor: cursor(self.epoch, sequence),
                    caused_by_request_id: None,
                    event: event.clone(),
                }));
                let _ = tx.send(encode_frame(&frame, u32::MAX).unwrap());
            }
        }
    }

    /// Answer every page query that was parked, in the order they came.
    pub fn release_snapshot_pages(&self) {
        let parked = std::mem::take(&mut self.state().parked_pages);
        let connections = self.shared.connections.lock().unwrap();
        for page in parked {
            let result = snapshot_page(self.epoch, &self.state(), &page.query);
            count_served(&mut self.state(), &result);
            let frame = ServerFrame::Reply(ReplyEnvelope {
                request_id: page.request_id,
                result,
            });
            if let Some((_, tx, _)) = connections.iter().find(|(conn, ..)| *conn == page.conn) {
                let _ = tx.send(encode_frame(&frame, u32::MAX).unwrap());
            }
        }
    }

    /// Answer every committed-history read that was parked, in the order they came.
    pub fn release_history(&self) {
        let parked = std::mem::take(&mut self.state().parked_history);
        let connections = self.shared.connections.lock().unwrap();
        for (conn, request_id, result) in parked {
            let frame = ServerFrame::Reply(ReplyEnvelope { request_id, result });
            if let Some((_, tx, _)) = connections.iter().find(|(c, ..)| *c == conn) {
                let _ = tx.send(encode_frame(&frame, u32::MAX).unwrap());
            }
        }
    }

    pub fn push_stop(
        &self,
        connection: usize,
        notice: workbench_protocol::namespaces::lifecycle::restart::StopNotice,
    ) {
        let connections = self.shared.connections.lock().unwrap();
        let (_, tx, _) = connections
            .iter()
            .find(|(conn, ..)| *conn == connection)
            .unwrap();
        tx.send(encode_frame(&ServerFrame::Stop(notice), u32::MAX).unwrap())
            .unwrap();
    }

    /// Drop sockets without stopping the core's listener.
    pub fn disconnect_clients(&self) {
        for (_, _, task) in self.shared.connections.lock().unwrap().drain(..) {
            task.abort();
        }
    }

    /// Close admission before a shutdown notice, while preserving established subscriptions.
    pub fn stop_admitting(&self) {
        #[cfg(target_os = "linux")]
        {
            let _ = std::fs::remove_file(&self.path);
            self.accept.abort();
        }
        #[cfg(windows)]
        self.endpoint.deactivate(&self.shared);
    }

    /// Withdraw this generation, then close its existing sessions.
    /// On Unix this also removes the socket from the filesystem.
    ///
    /// A real core ends its sessions first, but it removes its socket before it
    /// releases its lifetime lock (evorch-core drops the instance last), so a peer
    /// never finds the lock free and the socket still there. This fake holds no
    /// lifetime lock, so it removes the socket before anything else instead: a
    /// peer that reacts to the end of its connection (a launcher deciding whether
    /// the core crashed, or reconnecting) must not still find it. Aborting a task
    /// only schedules its cancellation, so the connections can close and the
    /// listener accept again on another worker before this thread runs on; a
    /// socket left behind then reads as a crash (the launcher counts it against
    /// the budget) or is connected to and served by a core that was stopped.
    pub fn stop_by_ref(&self) {
        self.stop_admitting();
        for (_, _, task) in self.shared.connections.lock().unwrap().drain(..) {
            task.abort();
        }
    }

    /// The core goes away *after* what it queued has been written: the peer reads
    /// those frames and then the end of the stream, nearly at once. The socket is
    /// removed first, as in [`Self::stop_by_ref`].
    pub fn stop_after_flush(&self) {
        self.stop_admitting();
        let connections: Vec<_> = self.shared.connections.lock().unwrap().drain(..).collect();
        for (_, tx, _task) in connections {
            drop(tx);
        }
    }

    pub fn stop(self) {
        self.stop_by_ref();
    }
}

fn hello(shared: &Shared) -> ServerHello {
    ServerHello {
        protocol_version: ProtocolVersion::CURRENT,
        capabilities: shared.capabilities.clone(),
        server_build: build(),
        core: CoreIdentity::new(shared.identity.as_str()).unwrap(),
        instance_epoch: InstanceEpoch(shared.epoch),
        limits: WireLimits::default(),
        status: CoreStatus {
            state: CoreState::Ready,
            retention_reasons: vec![],
            running: ActivityCounts::default(),
        },
    }
}

fn management_status(shared: &Shared, state: &State) -> RestartManagementStatus {
    RestartManagementStatus {
        audit: AdminAuditDiagnostics::default(),
        core_epoch: InstanceEpoch(shared.epoch),
        status: RestartStatus {
            restart_id: state.restart_id.clone(),
            phase: state.phase,
            revision: state.revision,
            blockers: vec![],
            blocker_total: 0,
            blocker_omitted: 0,
            active_producers: 0,
            cancel_reason: None,
        },
        diagnostic: None,
        resolving: None,
        refusal: None,
    }
}

fn settings_revision(saves: u8) -> workbench_protocol::namespaces::settings::SettingsRevision {
    workbench_protocol::namespaces::settings::SettingsRevision::from_bytes(&[saves; 32])
}

fn save_view(
    operation_id: &workbench_protocol::ids::OperationId,
    state: workbench_protocol::operation::OperationState,
) -> workbench_protocol::namespaces::settings::SettingsOperationView {
    workbench_protocol::namespaces::settings::SettingsOperationView {
        operation: workbench_protocol::operation::OperationView {
            operation_id: operation_id.clone(),
            state,
            revision: Revision(1),
            result: None,
        },
        kind: workbench_protocol::namespaces::settings::SettingsOperationKind::SaveDocument,
        revision: None,
        message: None,
    }
}

fn lifecycle_reply(reply: LifecycleReply) -> ReplyResult {
    ReplyResult::Success(ReplyPayload::Query(QueryReply::Lifecycle(reply)))
}

/// The `index`th item of a sized snapshot: the threads first, then the runs.
pub fn sized_item(
    snapshot: &str,
    index: usize,
    threads: usize,
) -> workbench_protocol::events::SnapshotItem {
    use workbench_protocol::events::SnapshotItem;
    if index < threads {
        return SnapshotItem::Thread(snapshot_thread(snapshot, 0, index));
    }
    SnapshotItem::Run(
        serde_json::from_value(serde_json::json!({
            "id": format!("{snapshot}-r{index}"),
            "thread": format!("{snapshot}-p0-i{}", index % threads.max(1)),
            "role": "worker",
            "phase": "done",
            "revision": "1",
        }))
        .unwrap(),
    )
}

/// The page of a sized snapshot that starts after `offset` items, `limit` at most.
pub fn sized_page(
    snapshot: &str,
    sized: (usize, usize),
    offset: usize,
    limit: usize,
) -> workbench_protocol::views::Page<workbench_protocol::events::SnapshotItem> {
    let total = sized.0 + sized.1;
    let end = (offset + limit).min(total);
    workbench_protocol::views::Page {
        items: (offset..end)
            .map(|index| sized_item(snapshot, index, sized.0))
            .collect(),
        next_cursor: (end < total)
            .then(|| workbench_protocol::ids::PageCursor::new(format!("off-{end}")).unwrap()),
        snapshot_revision: Revision(0),
    }
}

fn snapshot_name(ordinal: usize) -> String {
    format!("snap-{ordinal}")
}

/// What a sized snapshot's page put on the wire, for [`State::served_items`] and bytes.
fn count_served(state: &mut State, reply: &ReplyResult) {
    if state.sized_snapshot.is_none() {
        return;
    }
    if let ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
        workbench_protocol::namespaces::ProjectionReply::Snapshot(page),
    ))) = reply
    {
        state.served_items += page.page.items.len();
        state.served_bytes += serde_json::to_vec(&page.page.items).map_or(0, |v| v.len());
    }
}

/// The page a snapshot query asks for: `page-N` of the cut it names.
fn snapshot_page(
    epoch: u64,
    state: &State,
    query: &workbench_protocol::queries::ReadSnapshot,
) -> ReplyResult {
    use workbench_protocol::{events::SnapshotItem, queries::SnapshotPage, views::Page};
    if let Some(sized) = state.sized_snapshot {
        let offset = query
            .page
            .cursor
            .as_ref()
            .and_then(|cursor| cursor.as_str().strip_prefix("off-"))
            .and_then(|number| number.parse::<usize>().ok())
            .unwrap_or(0);
        return ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
            workbench_protocol::namespaces::ProjectionReply::Snapshot(SnapshotPage {
                snapshot_id: query.snapshot_id.clone(),
                high_water: cursor(epoch, state.snapshot_sequence),
                page: sized_page(
                    if state.stable_item_ids {
                        "snap"
                    } else {
                        query.snapshot_id.as_str()
                    },
                    sized,
                    offset,
                    query.page.limit as usize,
                ),
            }),
        )));
    }
    let page = query
        .page
        .cursor
        .as_ref()
        .and_then(|cursor| cursor.as_str().strip_prefix("page-"))
        .and_then(|number| number.parse::<usize>().ok())
        .unwrap_or(1);
    let snapshot = query.snapshot_id.as_str();
    ReplyResult::Success(ReplyPayload::Query(QueryReply::Projection(
        workbench_protocol::namespaces::ProjectionReply::Snapshot(SnapshotPage {
            snapshot_id: query.snapshot_id.clone(),
            high_water: cursor(epoch, state.snapshot_sequence),
            page: Page {
                items: (0..state.items_per_page)
                    .map(|item| SnapshotItem::Thread(snapshot_thread(snapshot, page, item)))
                    .collect(),
                next_cursor: (page < state.snapshot_continuations).then(|| {
                    workbench_protocol::ids::PageCursor::new(format!("page-{}", page + 1)).unwrap()
                }),
                snapshot_revision: Revision(0),
            },
        }),
    )))
}

enum Reaction {
    Reply(ReplyResult),
    Close,
    Restart(Box<EventEnvelope>),
    Silent,
}

fn react(shared: &Shared, conn: usize, request: &RequestEnvelope) -> Reaction {
    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    state.seen.push(Seen {
        conn,
        epoch: shared.epoch,
        body: request.body.clone(),
    });
    let reaction = match &request.body {
        RequestBody::Control(Control::Subscribe(_)) if state.fail_subscribes > 0 => {
            state.fail_subscribes -= 1;
            Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                ErrorCode::Internal,
                "injected subscribe failure",
                RetryAdvice::Never,
            )))
        }
        RequestBody::Control(Control::Subscribe(_)) if state.hold_subscribe => Reaction::Silent,
        RequestBody::Query(Query::Projection(
            workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(_),
        )) if state.hold_snapshot_page => Reaction::Silent,
        RequestBody::Query(Query::Projection(
            workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(query),
        )) if state.park_snapshot_pages => {
            state.parked_pages.push(ParkedPage {
                conn,
                request_id: request.request_id.clone(),
                query: query.clone(),
            });
            Reaction::Silent
        }
        RequestBody::Query(Query::Projection(
            workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(_),
        )) if state.refuse_snapshot_pages > 0 => {
            state.refuse_snapshot_pages -= 1;
            Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                ErrorCode::ResyncRequired,
                "snapshot expired or its epoch changed",
                RetryAdvice::AfterResync,
            )))
        }
        RequestBody::Query(Query::Projection(
            workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(query),
        )) => {
            let reply = snapshot_page(shared.epoch, &state, query);
            count_served(&mut state, &reply);
            Reaction::Reply(reply)
        }
        RequestBody::Query(Query::Lifecycle(query))
            if matches!(
                (state.busy_read, query),
                (
                    Some(Readback::Operation),
                    LifecycleQuery::OperationStatus { .. }
                ) | (
                    Some(Readback::StatusFor),
                    LifecycleQuery::Restart(RestartQuery::StatusFor { .. })
                )
            ) =>
        {
            Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                ErrorCode::Busy,
                "management capacity is exhausted",
                RetryAdvice::Never,
            )))
        }
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::OperationStatus { .. }))
            if state.hold_operation_status =>
        {
            Reaction::Silent
        }
        RequestBody::Control(Control::Subscribe(subscribe)) => {
            let replay = match state.subscribe_mode {
                SubscribeMode::AlwaysReplay => true,
                SubscribeMode::Honest => subscribe
                    .after
                    .is_some_and(|c| c.core_epoch.get() == shared.epoch),
            };
            state.subscribes.push((conn, subscribe.after, !replay));
            let mut ids = shared.subscription_ids.lock().unwrap();
            let sid =
                SubscriptionId::new(format!("s{conn}-{}", ids.entry(conn).or_default().len()))
                    .unwrap();
            ids.entry(conn).or_default().push(sid.clone());
            state.started.push((conn, sid.clone()));
            let continues = state.hold_snapshot_page || state.snapshot_continuations > 0;
            let snapshot = snapshot_name(state.subscribes.len());
            let items_name = if state.stable_item_ids {
                "snap".to_owned()
            } else {
                snapshot.clone()
            };
            if let Some(sized) = state.sized_snapshot
                && !replay
            {
                let first = sized_page(&items_name, sized, 0, 50);
                state.served_items += first.items.len();
                state.served_bytes += serde_json::to_vec(&first.items).map_or(0, |v| v.len());
            }
            Reaction::Reply(ReplyResult::Success(ReplyPayload::SubscriptionStarted(
                SubscriptionStarted {
                    subscription_id: sid,
                    snapshot_id: (!replay).then(|| SnapshotId::new(snapshot.as_str()).unwrap()),
                    high_water: cursor(shared.epoch, state.snapshot_sequence),
                    initial_page: (!replay).then(|| match state.sized_snapshot {
                        Some(sized) => sized_page(&items_name, sized, 0, 50),
                        None => workbench_protocol::views::Page {
                            items: (0..state.items_per_page)
                                .map(|item| {
                                    workbench_protocol::events::SnapshotItem::Thread(
                                        snapshot_thread(&snapshot, 0, item),
                                    )
                                })
                                .collect(),
                            next_cursor: continues.then(|| {
                                workbench_protocol::ids::PageCursor::new("page-1").unwrap()
                            }),
                            snapshot_revision: Revision(0),
                        },
                    }),
                },
            )))
        }
        RequestBody::Query(Query::Conversation(
            workbench_protocol::namespaces::ConversationQuery::ReadCommittedHistory(read),
        )) if state.answer_history => {
            let message = serde_json::from_value(serde_json::json!({
                "thread": read.thread.as_str(),
                "run": "run-1",
                "index": "1",
                "role": "assistant",
                "content": {"type": "inline", "payload": {"text": format!("The newest reply of cut {}", state.subscribes.len())}},
            }))
            .unwrap();
            let reply = ReplyResult::Success(ReplyPayload::Query(QueryReply::Conversation(
                workbench_protocol::namespaces::ConversationReply::CommittedHistory(
                    workbench_protocol::views::Page {
                        items: vec![message],
                        next_cursor: None,
                        snapshot_revision: Revision(0),
                    },
                ),
            )));
            if state.park_history {
                state
                    .parked_history
                    .push((conn, request.request_id.clone(), reply));
                Reaction::Silent
            } else {
                Reaction::Reply(reply)
            }
        }
        RequestBody::Control(Control::Unsubscribe { subscription_id }) => {
            Reaction::Reply(ReplyResult::Success(ReplyPayload::Unsubscribed {
                subscription_id: subscription_id.clone(),
            }))
        }
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::Update(
            workbench_protocol::namespaces::lifecycle::update::UpdateQuery::Targets,
        ))) => match state.update_targets.clone() {
            Some(ids) => Reaction::Reply(lifecycle_reply(LifecycleReply::Update(
                workbench_protocol::namespaces::lifecycle::update::UpdateReply::Targets(
                    workbench_protocol::namespaces::lifecycle::update::UpdateTargets {
                        core_epoch: InstanceEpoch(shared.epoch),
                        targets: ids
                            .iter()
                            .map(|i| {
                                workbench_protocol::namespaces::lifecycle::update::UpdateTarget {
                                    id: id(i),
                                }
                            })
                            .collect(),
                    },
                ),
            ))),
            None => Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                ErrorCode::UnsupportedCapability,
                "no update facade",
                RetryAdvice::Never,
            ))),
        },
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::GetCoreStatus)) => {
            Reaction::Reply(lifecycle_reply(LifecycleReply::CoreStatus(CoreStatus {
                state: CoreState::Ready,
                retention_reasons: vec![],
                running: state.running,
            })))
        }
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::Restart(RestartQuery::Targets))) => {
            Reaction::Reply(lifecycle_reply(LifecycleReply::Restart(
                RestartReply::Targets(RestartTargets {
                    core_epoch: InstanceEpoch(shared.epoch),
                    revision: Revision(4),
                    targets: vec![RestartTarget {
                        id: id("current"),
                        revision: Revision(11),
                    }],
                    truncated: false,
                }),
            )))
        }
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::Restart(
            RestartQuery::Status | RestartQuery::StatusFor { .. },
        ))) => {
            let phase = state.phase;
            state.served_status.push(phase);
            Reaction::Reply(lifecycle_reply(LifecycleReply::Restart(
                RestartReply::Status(Box::new(management_status(shared, &state))),
            )))
        }
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::Restart(
            RestartQuery::ShellBlockers,
        ))) => Reaction::Reply(lifecycle_reply(LifecycleReply::Restart(
            RestartReply::ShellBlockers(state.blockers.clone().unwrap_or(ShellBlockers {
                blockers: vec![],
                total: Revision(0),
                omitted: Revision(0),
            })),
        ))),
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::Quarantine(query))) => {
            match (query, state.quarantine.clone()) {
                (QuarantineQuery::Detail { .. }, Some(detail)) => Reaction::Reply(lifecycle_reply(
                    LifecycleReply::Quarantine(QuarantineReply::Detail(detail)),
                )),
                (QuarantineQuery::List, Some(detail)) => Reaction::Reply(lifecycle_reply(
                    LifecycleReply::Quarantine(QuarantineReply::List {
                        items: vec![detail.item],
                        revision: Revision(1),
                        truncated: false,
                    }),
                )),
                _ => Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                    ErrorCode::NotFound,
                    "unknown graph",
                    RetryAdvice::Never,
                ))),
            }
        }
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::OwnedGraphs(query))) => match query {
            OwnedGraphsQuery::Undisposed => {
                state.undisposed.clone().map(OwnedGraphsReply::Undisposed)
            }
            OwnedGraphsQuery::Detail { .. } => state
                .graph
                .clone()
                .map(|view| OwnedGraphsReply::Detail(Box::new(view))),
            OwnedGraphsQuery::Operation { .. } => None,
        }
        .map_or_else(
            || {
                Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                    ErrorCode::NotFound,
                    "unknown graph",
                    RetryAdvice::Never,
                )))
            },
            |reply| Reaction::Reply(lifecycle_reply(LifecycleReply::OwnedGraphs(reply))),
        ),
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::OperationStatus { operation_id })) => {
            if state.busy_read == Some(Readback::AfterFirstOperation) {
                state.busy_read = Some(Readback::Operation);
            }
            match state.operations.get(operation_id.as_str()) {
                Some(receipt) => Reaction::Reply(lifecycle_reply(LifecycleReply::OperationStatus(
                    receipt.clone(),
                ))),
                None => Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                    ErrorCode::NotFound,
                    "unknown operation",
                    RetryAdvice::Never,
                ))),
            }
        }
        RequestBody::Query(Query::Settings(
            workbench_protocol::namespaces::settings::SettingsQuery::GetSettingsSnapshot {},
        )) => match state.settings_document.clone() {
            Some(document) => {
                use workbench_protocol::namespaces::settings::SettingsProblem;
                let problem = state.settings_problem;
                let document = match problem {
                    Some(SettingsProblem::DocumentTooLarge | SettingsProblem::Unreadable) => {
                        String::new()
                    }
                    _ => document,
                };
                Reaction::Reply(ReplyResult::Success(ReplyPayload::Query(
                    QueryReply::Settings(
                        workbench_protocol::namespaces::settings::SettingsReply::Settings(
                            Box::new(workbench_protocol::namespaces::settings::SettingsSnapshot {
                                revision: settings_revision(state.settings_saves),
                                applied_revision: None,
                                apply_failure: None,
                                document,
                                providers: vec![],
                                provider_templates: vec![],
                                problem,
                                include_notices: vec![],
                                resident_sessions: None,
                            }),
                        ),
                    ),
                )))
            }
            None => Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
                ErrorCode::UnsupportedCapability,
                "no settings",
                RetryAdvice::Never,
            ))),
        },
        RequestBody::Query(Query::Settings(
            workbench_protocol::namespaces::settings::SettingsQuery::GetSettingsOperation {
                operation_id,
            },
        )) => Reaction::Reply(ReplyResult::Success(ReplyPayload::Query(
            QueryReply::Settings(
                workbench_protocol::namespaces::settings::SettingsReply::Operation(save_view(
                    operation_id,
                    workbench_protocol::operation::OperationState::Ready,
                )),
            ),
        ))),
        RequestBody::Command(Command::Settings(
            workbench_protocol::namespaces::settings::SettingsCommand::SaveDocument(save),
        )) => {
            let current = settings_revision(state.settings_saves);
            let ends = match state.save {
                SaveMode::Failed(code) => {
                    workbench_protocol::operation::OperationState::Failed { code }
                }
                _ if save.expected_revision != current => {
                    workbench_protocol::operation::OperationState::Failed {
                        code: ErrorCode::StaleRevision,
                    }
                }
                SaveMode::Ready => workbench_protocol::operation::OperationState::Ready,
                SaveMode::Pending => workbench_protocol::operation::OperationState::Pending,
            };
            if matches!(
                ends,
                workbench_protocol::operation::OperationState::Ready
                    | workbench_protocol::operation::OperationState::Pending
            ) {
                state.settings_document = Some(save.text.clone());
                state.settings_saves += 1;
            }
            Reaction::Reply(ReplyResult::Success(ReplyPayload::Command(CommandReply {
                disposition: CommandDisposition::Accepted,
                submission_id: None,
                run_id: None,
                thread_revision: None,
                result: Some(Box::new(CommandResult::Settings(
                    workbench_protocol::namespaces::settings::SettingsResult::Operation(save_view(
                        &save.operation_id,
                        ends,
                    )),
                ))),
            })))
        }
        RequestBody::Command(Command::Lifecycle(LifecycleCommand::Update(_))) => {
            match state.prepare.clone() {
                PrepareMode::Silent => Reaction::Silent,
                PrepareMode::Error(error) => Reaction::Reply(ReplyResult::Error(error)),
                PrepareMode::Reply(prepared) => {
                    Reaction::Reply(ReplyResult::Success(ReplyPayload::Command(CommandReply {
                        disposition: CommandDisposition::Accepted,
                        submission_id: None,
                        run_id: None,
                        thread_revision: None,
                        result: Some(Box::new(CommandResult::Lifecycle(
                            LifecycleResult::UpdatePrepared(*prepared),
                        ))),
                    })))
                }
            }
        }
        RequestBody::Command(Command::Lifecycle(command)) => {
            let operation_id = command.operation_id().clone();
            match state.on_request.clone() {
                OnRequest::DropConnection => Reaction::Close,
                OnRequest::RestartBeforeReply => {
                    let mut status = hello(shared).status;
                    status.state = CoreState::Restarting;
                    let (_, id) = state
                        .started
                        .iter()
                        .find(|(c, _)| *c == conn)
                        .expect("subscribed before send");
                    Reaction::Restart(Box::new(EventEnvelope {
                        subscription_id: id.clone(),
                        cursor: cursor(shared.epoch, state.snapshot_sequence + 1),
                        caused_by_request_id: None,
                        event: UiEvent::Lifecycle(LifecycleEvent::CoreStatusChanged { status }),
                    }))
                }
                OnRequest::Silent => Reaction::Silent,
                OnRequest::Reject(error) => Reaction::Reply(ReplyResult::Error(error)),
                OnRequest::Accept => {
                    if let LifecycleCommand::Restart(RestartCommand::Request(
                        RestartRequest::Planned(_),
                    )) = command
                    {
                        state.restart_id = Some(RestartId::new("restart-1").unwrap());
                    }
                    let receipt = AdminReceipt {
                        operation_id: operation_id.clone(),
                        state: AdminOperationState::Pending,
                        outcome: AdminOutcome::Pending,
                        audit_warning: state.audit_warning,
                    };
                    state
                        .operations
                        .insert(operation_id.as_str().into(), receipt.clone());
                    Reaction::Reply(ReplyResult::Success(ReplyPayload::Command(CommandReply {
                        disposition: CommandDisposition::Accepted,
                        submission_id: None,
                        run_id: None,
                        thread_revision: None,
                        result: Some(Box::new(CommandResult::Lifecycle(
                            LifecycleResult::Accepted(receipt),
                        ))),
                    })))
                }
            }
        }
        RequestBody::Control(Control::Ping { nonce }) => {
            Reaction::Reply(ReplyResult::Success(ReplyPayload::Pong { nonce: *nonce }))
        }
        _ => Reaction::Reply(ReplyResult::Error(WorkbenchError::new(
            ErrorCode::UnsupportedCapability,
            "not served by the fake core",
            RetryAdvice::Never,
        ))),
    };
    drop(state);
    shared.changed.notify_waiters();
    reaction
}

fn register(stream: Stream, shared: &Arc<Shared>, next: usize) {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(serve(stream, shared.clone(), next, rx));
    shared.connections.lock().unwrap().push((next, tx, task));
}

async fn serve(
    stream: Stream,
    shared: Arc<Shared>,
    conn: usize,
    mut outgoing: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    #[cfg(target_os = "linux")]
    let (mut read, mut write) = stream.into_split();
    #[cfg(windows)]
    let (mut read, mut write) = tokio::io::split(stream);
    let mut decoder = FrameDecoder::new(u32::MAX);
    let mut buffer = [0u8; 4096];
    let mut accepted = false;
    loop {
        tokio::select! {
            frame = outgoing.recv() => {
                let Some(frame) = frame else { return };
                if write.write_all(&frame).await.is_err() { return }
            }
            read = read.read(&mut buffer) => {
                let Ok(n) = read else { return };
                if n == 0 { return }
                decoder.push(&buffer[..n]);
                while let Ok(Some(payload)) = decoder.next_payload() {
                    if !accepted {
                        let _: ClientHello = decode_payload(&payload).expect("a hello first");
                        let reply = if shared.state.lock().unwrap().reject_handshake {
                            use workbench_protocol::handshake::{HandshakeRejected, RejectReason, RecommendedAction};
                            HandshakeReply::Rejected(HandshakeRejected {
                                reason: RejectReason::UnsupportedVersion,
                                message: "injected incompatible core".into(),
                                supported_versions: vec![], missing_capabilities: vec![],
                                recommended_action: RecommendedAction::UpgradeCore,
                            })
                        } else { HandshakeReply::Accepted(hello(&shared)) };
                        let reply = encode_frame(&reply, u32::MAX).unwrap();
                        if write.write_all(&reply).await.is_err() { return }
                        shared.state.lock().unwrap().handshakes += 1;
                        accepted = true;
                        continue;
                    }
                    let request: RequestEnvelope = decode_payload(&payload).expect("a request");
                    match react(&shared, conn, &request) {
                        Reaction::Close => return,
                        Reaction::Restart(notice) => {
                            write.write_all(&encode_frame(&ServerFrame::Event(notice), u32::MAX).unwrap()).await.unwrap();
                            return;
                        }
                        Reaction::Silent => {}
                        Reaction::Reply(result) => {
                            let frame = ServerFrame::Reply(ReplyEnvelope { request_id: request.request_id, result });
                            if write.write_all(&encode_frame(&frame, u32::MAX).unwrap()).await.is_err() { return }
                        }
                    }
                }
            }
        }
    }
}
