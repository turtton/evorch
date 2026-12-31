//! Core-local read projection and its single publication boundary.
use crate::{
    queries::{self, Bodies, Models, Pager},
    refs::{QuestionRefs, RefRead, ReportRefs},
    subscriptions::{self, Subscriber, Subscription, SubscriptionLimits},
};
use event_bus::{EventKind, RecvError};
use runtime::AgentRuntime;
use sandbox::approval::{ApprovalRegistry, ApprovalSnapshot};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use workbench_protocol::namespaces::diagnostics::{DiagnosticsEvent, SystemStats};
use workbench_protocol::namespaces::{
    ApprovalsEvent, ApprovalsQuery, ApprovalsReply, ConversationEvent, ConversationQuery,
    ConversationReply, ExecutionEvent, ExecutionQuery, ExecutionReply, LifecycleEvent,
    LifecycleQuery, LifecycleReply, ProjectionEvent, ProjectionQuery, ProjectionReply,
    QuestionGroupContextQuery, QuestionsEvent, QuestionsQuery, QuestionsReply, WorkspaceEvent,
    WorkspaceQuery, WorkspaceReply,
};
use workbench_protocol::{
    envelope::Provenance,
    errors::{ErrorCode, WorkbenchError},
    events::*,
    handshake::CoreStatus,
    ids::*,
    limits::{MAX_QUESTION_CONTEXT_REPORTS, MAX_TITLE_BYTES},
    queries::{PageRequest, Query, QueryReply, ReadSnapshot, SnapshotPage},
    views::*,
    wire::*,
};

mod activity;
mod compaction;
mod composing;
mod shell_jobs;

struct Replay {
    cursor: EventCursor,
    event: UiEvent,
    bytes: usize,
    /// Thread/project scopes that stopped seeing the event's subject when it
    /// was published (a question rerouted away from them). A cursor older than
    /// this entry cannot resume in such a scope: replay would never carry the
    /// loss, so the client would keep a DTO the scope no longer shows. The
    /// list lives and is evicted with its entry, so it is bounded by the replay
    /// limits and is empty for every other event.
    lost: Vec<SubscriptionScope>,
}
/// Why the projection ended every subscription by moving its epoch. It is
/// written to the core log, one line per epoch change, so that a client that
/// lost its stream (`ResyncRequired: EpochChanged`) can be matched afterwards to
/// the cause on the core side. It carries counts and fixed codes only: never a
/// subject id, a body, or a free-text error, which the log must not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InvalidateReason {
    /// [`Projection::invalidate`] called from outside the projection.
    Explicit,
    /// The host event bus dropped `dropped` events this receiver had not read.
    BusLagged { dropped: u64 },
    /// The approval registry dropped `dropped` changes this receiver had not read.
    ApprovalLagged { dropped: u64 },
    /// Reading the models failed.
    RefreshFailed { code: ErrorCode },
    /// A committed message was rewritten or reordered under the body cursor.
    BodiesRewritten,
    /// Advancing the body cursor failed.
    BodiesFailed { code: ErrorCode },
    /// Subjects a cut, a replay entry or a queued event may still show were
    /// removed (or a thread changed project): see [`Removal`].
    Removed(Removal),
}
/// How many subjects a model refresh found removed, per kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Removal {
    /// Threads present in both models whose project differs.
    threads_moved: usize,
    threads_gone: usize,
    runs_gone: usize,
    questions_gone: usize,
    approvals_gone: usize,
    receipts_gone: usize,
}
impl Removal {
    fn between(old: &Models, new: &Models) -> Self {
        let mut removal = Self::default();
        for (id, old) in &old.threads {
            match new.threads.get(id) {
                None => removal.threads_gone += 1,
                Some(new) if new.summary.project != old.summary.project => {
                    removal.threads_moved += 1;
                }
                Some(_) => {}
            }
        }
        removal.runs_gone = old
            .runs
            .keys()
            .filter(|id| !new.runs.contains_key(*id))
            .count();
        // A vanished question is a true removal. A changed target (for
        // example Lead -> User after a lane policy change) is not: the
        // question and its new value still exist, so it is published as an
        // ordinary QuestionChanged and only the thread/project scopes that
        // stop seeing it are revoked (`revoke_scopes`; #1026).
        removal.questions_gone = old
            .questions
            .keys()
            .filter(|id| !new.questions.contains_key(*id))
            .count();
        removal.approvals_gone = old
            .approvals
            .keys()
            .filter(|id| !new.approvals.contains_key(*id))
            .count();
        removal.receipts_gone = old
            .receipts
            .keys()
            .filter(|id| !new.receipts.contains_key(*id))
            .count();
        removal
    }
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
impl InvalidateReason {
    /// The fixed identifier logged as `reason`.
    fn id(&self) -> &'static str {
        match self {
            Self::Explicit => "Explicit",
            Self::BusLagged { .. } => "BusLagged",
            Self::ApprovalLagged { .. } => "ApprovalLagged",
            Self::RefreshFailed { .. } => "RefreshFailed",
            Self::BodiesRewritten => "BodiesRewritten",
            Self::BodiesFailed { .. } => "BodiesFailed",
            Self::Removed(_) => "Removed",
        }
    }
}
/// Frozen cuts survive connection closure, but not epoch invalidation.
const SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOTS: usize = 4;
struct Frozen {
    id: SnapshotId,
    /// What the cut was taken for. A scope that loses sight of a question
    /// revokes only its own cuts; every other cut is read to the end.
    scope: SubscriptionScope,
    items: Vec<SnapshotItem>,
    revision: Revision,
    high_water: EventCursor,
    created_at: tokio::time::Instant,
}
struct State {
    #[cfg(test)]
    snapshot_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(any(test, feature = "test-support"))]
    refresh_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    epoch: u64,
    epoch_tx: Arc<tokio::sync::watch::Sender<u64>>,
    sequence: u64,
    next_subscription: u64,
    models_ready: bool,
    projects: Vec<(ProjectId, PathBuf)>,
    /// The names saved with the projects; an id stands in for a missing one.
    project_names: std::collections::BTreeMap<String, String>,
    models: Models,
    activities: BTreeMap<(String, String), activity::LiveTool>,
    /// The profile/model of the last Agent attempt that actually started, by run.
    observed_models: BTreeMap<String, String>,
    /// Per run: the latest Agent request and the cache notice it earned, if any. Memory only.
    cache_notices: BTreeMap<String, activity::CacheNoticeState>,
    composing: composing::Composing,
    compactions: compaction::Compactions,
    shell_jobs: shell_jobs::ShellJobs,
    replay: VecDeque<Replay>,
    replay_bytes: usize,
    subscribers: Vec<Subscriber>,
    snapshots: VecDeque<Frozen>,
    answer_provenance: BTreeMap<String, Provenance>,
    /// Approvals a command decided, with the generation of that command. Every refresh reads
    /// them from the registry like the published ones until one that covers the generation
    /// publishes, so a decision no refresh saw pending is not lost to a lag of the registry's
    /// channel or to a read that runs before the model task (#2148).
    decided: Vec<(sandbox::approval::ApprovalId, u64)>,
}
/// The registry keeps this many terminal tombstones: an older decision cannot be read again.
const DECIDED_MAX: usize = 1024;
impl State {
    fn expire_snapshots(&mut self) {
        let now = tokio::time::Instant::now();
        self.snapshots
            .retain(|s| now.saturating_duration_since(s.created_at) < SNAPSHOT_TTL);
    }
    fn next_cursor(&mut self) -> EventCursor {
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("event sequence exhausted");
        self.cursor()
    }
    fn cursor(&self) -> EventCursor {
        EventCursor {
            core_epoch: InstanceEpoch(self.epoch),
            sequence: Sequence(self.sequence),
        }
    }
    fn publish(&mut self, event: UiEvent, limits: SubscriptionLimits) {
        self.publish_losing(event, Vec::new(), limits);
    }
    fn wants_system_stats(&self) -> bool {
        self.subscribers.iter().any(|s| {
            s.scope == SubscriptionScope::AllWithSystemStats
                && s.queue.upgrade().is_some_and(|queue| queue.is_open())
        })
    }
    /// Publishes `event`, which took the subject away from the scopes in
    /// `lost`. Their subscribers and cuts must already be revoked (see
    /// [`Self::revoke_scopes`]); the entry only keeps older cursors from
    /// resuming in them.
    fn publish_losing(
        &mut self,
        event: UiEvent,
        lost: Vec<SubscriptionScope>,
        limits: SubscriptionLimits,
    ) {
        let cursor = self.next_cursor();
        let bytes = serde_json::to_vec(&event).expect("event").len()
            + 256
            + lost
                .iter()
                .map(|scope| serde_json::to_vec(scope).expect("scope").len())
                .sum::<usize>();
        self.subscribers.retain(|s| s.queue.strong_count() > 0);
        for s in &self.subscribers {
            if matches_scope(&self.models, &s.scope, &event)
                && let Some(queue) = s.queue.upgrade()
            {
                queue.push(
                    EventEnvelope {
                        subscription_id: s.id.clone(),
                        cursor,
                        caused_by_request_id: None,
                        event: event.clone(),
                    },
                    limits,
                );
            }
        }
        self.replay_bytes += bytes;
        self.replay.push_back(Replay {
            cursor,
            event,
            bytes,
            lost,
        });
        while self.replay.len() > limits.replay_events || self.replay_bytes > limits.replay_bytes {
            if let Some(old) = self.replay.pop_front() {
                self.replay_bytes -= old.bytes;
            }
        }
    }
    /// Ends what the thread/project scopes in `lost` hold of a subject they
    /// can no longer see, without touching any other scope or the epoch:
    /// their frozen cuts are dropped (a page read says the snapshot expired)
    /// and their subscribers end with `ResyncRequired(CursorTooOld)`, which
    /// discards the queue not yet sent. The terminal cursor keeps the epoch
    /// and advances the sequence, so a client cannot drop it as a duplicate.
    /// Offline cursors are handled by the `lost` list of the replay entry.
    fn revoke_scopes(&mut self, lost: &[SubscriptionScope], limits: SubscriptionLimits) {
        if lost.is_empty() {
            return;
        }
        let cuts_before = self.snapshots.len();
        self.snapshots.retain(|cut| !lost.contains(&cut.scope));
        let cuts = cuts_before - self.snapshots.len();
        let (revoked, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.subscribers)
            .into_iter()
            .partition(|s| lost.contains(&s.scope));
        self.subscribers = kept;
        // Cuts alone are a revocation too (their pages now say the snapshot
        // expired), but with no stream to end the cursor does not advance.
        if revoked.is_empty() && cuts == 0 {
            return;
        }
        let cursor = if revoked.is_empty() {
            self.cursor()
        } else {
            self.next_cursor()
        };
        // Not an epoch change: a separate event, so that a log reader never
        // counts it among the full invalidations.
        tracing::info!(
            event = "scope_revoked",
            reason = "QuestionScopeLost",
            epoch = self.epoch,
            sequence = cursor.sequence.get(),
            scopes = lost.len(),
            subscribers = revoked.len(),
            snapshots = cuts,
            "projection scope revoked: ending its subscriptions only, epoch unchanged (ResyncRequired: CursorTooOld)"
        );
        for s in revoked {
            if let Some(queue) = s.queue.upgrade() {
                queue.push(
                    EventEnvelope {
                        subscription_id: s.id,
                        cursor,
                        caused_by_request_id: None,
                        event: UiEvent::Projection(ProjectionEvent::ResyncRequired {
                            reason: ResyncReason::CursorTooOld,
                        }),
                    },
                    limits,
                );
            }
        }
    }
    fn invalidate(&mut self, reason: &InvalidateReason, limits: SubscriptionLimits) {
        let invalidated_at = event_bus::EventMeta::now().monotonic;
        let previous_epoch = self.epoch;
        self.epoch = self.epoch.checked_add(1).expect("epoch exhausted");
        self.epoch_tx.send_replace(self.epoch);
        self.sequence = 0;
        self.activities.clear();
        self.cache_notices.clear();
        self.composing.invalidate(invalidated_at);
        self.compactions.clear();
        self.shell_jobs.invalidate(invalidated_at);
        let replay_events = self.replay.len();
        self.replay.clear();
        self.replay_bytes = 0;
        let cuts = self.snapshots.len();
        self.snapshots.clear();
        let cursor = self.cursor();
        // One line per epoch change, and the only one. Every field is always
        // present (zero or empty when the reason has no such detail), so the
        // lines can be counted and summed without knowing the reason.
        let (dropped, code, removal) = match reason {
            InvalidateReason::BusLagged { dropped }
            | InvalidateReason::ApprovalLagged { dropped } => (*dropped, None, Removal::default()),
            InvalidateReason::RefreshFailed { code } | InvalidateReason::BodiesFailed { code } => {
                (0, Some(*code), Removal::default())
            }
            InvalidateReason::Removed(removal) => (0, None, *removal),
            InvalidateReason::Explicit | InvalidateReason::BodiesRewritten => {
                (0, None, Removal::default())
            }
        };
        tracing::info!(
            event = "epoch_changed",
            reason = reason.id(),
            previous_epoch,
            epoch = self.epoch,
            subscribers = self.subscribers.len(),
            snapshots = cuts,
            replay_events,
            dropped,
            error_code = %code.map_or_else(|| "none".to_owned(), |code| format!("{code:?}")),
            threads_moved = removal.threads_moved,
            threads_gone = removal.threads_gone,
            runs_gone = removal.runs_gone,
            questions_gone = removal.questions_gone,
            approvals_gone = removal.approvals_gone,
            receipts_gone = removal.receipts_gone,
            "projection epoch changed: ending every subscription (ResyncRequired: EpochChanged)"
        );
        for s in self.subscribers.drain(..) {
            if let Some(queue) = s.queue.upgrade() {
                queue.push(
                    EventEnvelope {
                        subscription_id: s.id,
                        cursor,
                        caused_by_request_id: None,
                        event: UiEvent::Projection(ProjectionEvent::ResyncRequired {
                            reason: ResyncReason::EpochChanged,
                        }),
                    },
                    limits,
                );
            }
        }
    }
}
#[derive(Default)]
struct BodyCursor {
    #[cfg(test)]
    advance_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    scanner: queries::CommitScanner,
    reader: Option<storage::Database>,
}
#[derive(Default)]
struct ModelRefresh {
    reader: Option<storage::Database>,
    /// The rows the last refresh that read the whole database left out, so a later one tells
    /// the user only what is new. A refresh that fails leaves it as it was.
    skips: queries::ReadSkips,
    reminder_archive: Option<crate::areas::workspace::SidebarArchiveReader>,
}
/// Transport-independent host read service. All adapters may share this instance.
pub struct Projection {
    activity_now: Arc<dyn Fn() -> std::time::Duration + Send + Sync>,
    #[cfg(test)]
    activity_formats: std::sync::atomic::AtomicUsize,
    runtime: AgentRuntime,
    registry: Arc<ApprovalRegistry>,
    state: Mutex<State>,
    /// Lock order: model_refresh -> state. Serializes collect through publish,
    /// including project reconfiguration, without blocking readers of State.
    model_refresh: Mutex<ModelRefresh>,
    /// Counts the commands that changed what the models are read from.
    requested: AtomicU64,
    /// The value of `requested` that the published models are known to cover: read
    /// before the collect, stored only once its models replaced the old ones.
    published: AtomicU64,
    #[cfg(test)]
    model_refreshes: tokio::sync::watch::Sender<usize>,
    /// Snapshot reads that need to wait for a refresh.
    #[cfg(test)]
    snapshot_waits: tokio::sync::watch::Sender<usize>,
    /// Replaces `MIN_REFRESH_INTERVAL` so a test can tell a throttled refresh apart.
    #[cfg(test)]
    min_refresh_interval: Mutex<std::time::Duration>,
    #[cfg(test)]
    model_event_batches: tokio::sync::watch::Sender<usize>,
    /// Bus results the model task has read ahead during refreshes, cumulatively.
    #[cfg(test)]
    read_ahead: tokio::sync::watch::Sender<usize>,
    /// Replaces `MAX_AHEAD_EVENTS` so a test can fill the read-ahead queue.
    #[cfg(test)]
    read_ahead_limit: std::sync::atomic::AtomicUsize,
    epoch: Arc<tokio::sync::watch::Sender<u64>>,
    status: Mutex<CoreStatus>,
    pager: Pager,
    bodies: Bodies,
    body_cursor: Mutex<BodyCursor>,
    bodies_wake: Arc<tokio::sync::Notify>,
    models_wake: Arc<tokio::sync::Notify>,
    /// Woken when a subscription of scope `all_with_system_stats` starts, so the system
    /// stats sampler looks at the subscription table again. A wake is never a count.
    system_stats_wake: Arc<tokio::sync::Notify>,
    cut_taken: AtomicBool,
    limits: SubscriptionLimits,
    background: tokio::sync::watch::Sender<BackgroundPhase>,
    tasks: tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    #[cfg(test)]
    before_body_pass: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    _commit_observer: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackgroundPhase {
    Staged,
    Running,
    Stopping,
}

// Bound work per wakeup, not time: a continuously busy producer must still let runs advance.
const MAX_REFRESH_WAKEUPS: usize = 64;
const MIN_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
/// How many bus results the model task keeps while a model refresh runs, so that the
/// bus ring does not overflow under it. Errors count too, so the count is exact.
/// In production, 3 hours saw 88 epoch changes from lag and 122,465 dropped events:
/// about 5.5k events per stall on average (the 4,096-slot ring plus about 1.4k lost),
/// so this and the ring together take about 3.7 times the average stall.
const MAX_AHEAD_EVENTS: usize = 16_384;
/// The same byte budget as the storage bridge write queue. The size of an event is only
/// known once it is received, so the last event read may carry the total past it:
/// the bound is this budget plus one event, and the estimate is not a process-wide cap.
const MAX_AHEAD_BYTES: usize = 64 << 20;
/// Capacity kept once the read-ahead queue is empty again.
const AHEAD_KEEP_CAPACITY: usize = 1024;

#[derive(Clone, Copy)]
struct AheadLimits {
    events: usize,
    bytes: usize,
}

/// The model task's input from the bus: results read ahead during a refresh come
/// first, in bus order, then the receiver. Read ahead results are only held. They are
/// processed later at the point where they would have been without the read-ahead.
struct BusInput {
    receiver: event_bus::EventReceiver,
    ahead: VecDeque<(Result<event_bus::Event, RecvError>, usize)>,
    ahead_bytes: usize,
}

impl BusInput {
    fn new(receiver: event_bus::EventReceiver) -> Self {
        Self {
            receiver,
            ahead: VecDeque::new(),
            ahead_bytes: 0,
        }
    }

    /// Cancellation-safe: a held result is returned from the first poll.
    async fn recv(&mut self) -> Result<event_bus::Event, RecvError> {
        if let Some((result, size)) = self.ahead.pop_front() {
            self.ahead_bytes = self.ahead_bytes.saturating_sub(size);
            if self.ahead.is_empty() {
                self.ahead_bytes = 0;
                if self.ahead.capacity() > AHEAD_KEEP_CAPACITY {
                    self.ahead.shrink_to(AHEAD_KEEP_CAPACITY);
                }
            }
            return result;
        }
        self.receiver.recv().await
    }

    /// Checked before every receive, so the count never goes past the limit.
    fn has_room(&self, limits: AheadLimits) -> bool {
        self.ahead.len() < limits.events && self.ahead_bytes < limits.bytes
    }

    /// Keeps `result` behind what is already held. Returns whether to read on: never
    /// after a lag or a close, which stay in their place in the order.
    fn hold(&mut self, result: Result<event_bus::Event, RecvError>, limits: AheadLimits) -> bool {
        let size = ahead_size(&result);
        let readable = result.is_ok();
        self.ahead_bytes = self.ahead_bytes.saturating_add(size);
        self.ahead.push_back((result, size));
        readable && self.has_room(limits)
    }
}

/// Estimated memory of one held result. The high-volume kinds are summed from their
/// strings; any other kind counts twice its serialized length, to cover the structure
/// a JSON value adds.
fn ahead_size(result: &Result<event_bus::Event, RecvError>) -> usize {
    use event_bus::{MessageEvent, ToolEvent};
    let slot = std::mem::size_of::<(Result<event_bus::Event, RecvError>, usize)>();
    let Ok(event) = result else { return slot };
    let opt = |text: &Option<String>| text.as_ref().map_or(0, String::len);
    let held = match &event.kind {
        EventKind::Message(
            MessageEvent::MessageDelta { delta, run_id }
            | MessageEvent::ReasoningDelta { delta, run_id },
        ) => delta.len() + opt(run_id),
        EventKind::Message(MessageEvent::ToolCallDelta {
            run_id,
            call_id,
            tool_name,
            arguments_delta,
            ..
        }) => opt(run_id) + opt(call_id) + opt(tool_name) + arguments_delta.len(),
        EventKind::Tool(ToolEvent::ShellJobOutput {
            job_uid,
            job_id,
            call_id,
            run_id,
            chunk,
            status,
            ..
        }) => opt(job_uid) + job_id.len() + opt(call_id) + opt(run_id) + chunk.len() + status.len(),
        kind => json_len(kind).saturating_mul(2),
    };
    slot.saturating_add(held)
}

/// Serialized length without allocating the serialized text, counted the way the
/// storage bridge write queue counts it.
fn json_len(value: &(impl serde::Serialize + ?Sized)) -> usize {
    #[derive(Default)]
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter::default();
    if serde_json::to_writer(&mut counter, value).is_err() {
        return usize::MAX;
    }
    counter.0
}

#[derive(Default, Debug, PartialEq)]
struct RefreshWakeups {
    dirty: bool,
    lagged: bool,
    closed: bool,
    activities: Vec<event_bus::Event>,
}

impl RefreshWakeups {
    async fn drain(
        projection: &Projection,
        events: &mut BusInput,
        mut event: Result<event_bus::Event, RecvError>,
    ) -> Self {
        let mut wakeups = Self::default();
        for index in 0..MAX_REFRESH_WAKEUPS {
            match event {
                Ok(event) => {
                    // Raw fragments never wake a model refresh or enter replay.
                    projection.observe_composing(&event);
                    projection.observe_compaction(&event);
                    if let EventKind::ReminderChanged {
                        thread_id,
                        reminder_id,
                        revision,
                    } = &event.kind
                        && let (Ok(thread), Ok(id)) = (
                            ThreadId::new(thread_id),
                            workbench_protocol::ids::ReminderId::new(reminder_id),
                        )
                    {
                        projection.state.lock().unwrap().publish(
                            UiEvent::Conversation(ConversationEvent::ReminderChanged {
                                thread,
                                id,
                                revision: Revision(*revision),
                            }),
                            projection.limits,
                        );
                    }
                    wakeups.dirty |= !matches!(
                        event.kind,
                        EventKind::Tool(event_bus::ToolEvent::ShellJobOutput { .. })
                            | EventKind::Compaction(event_bus::CompactionEvent::Progress { .. })
                            | EventKind::Message(
                                event_bus::MessageEvent::MessageDelta { .. }
                                    | event_bus::MessageEvent::ReasoningDelta { .. }
                                    | event_bus::MessageEvent::ToolCallDelta { .. }
                            )
                    );
                    if activity::relevant(&event.kind)
                        || matches!(
                            event.kind,
                            EventKind::Tool(event_bus::ToolEvent::ShellJobOutput { .. })
                        )
                    {
                        wakeups.activities.push(event);
                    }
                }
                Err(RecvError::Lagged(dropped)) => {
                    projection.invalidate_for(&InvalidateReason::BusLagged { dropped });
                    wakeups.activities.clear();
                    wakeups.lagged = true;
                    wakeups.dirty = true;
                }
                Err(RecvError::Closed) => {
                    wakeups.closed = true;
                    break;
                }
            }
            if index + 1 == MAX_REFRESH_WAKEUPS {
                break;
            }
            // recv is cancellation-safe. Never wait for another event to form a batch;
            // also stop if recv yields cooperatively with more events still queued.
            event = tokio::select! {
                biased;
                event = events.recv() => event,
                () = std::future::ready(()) => break,
            };
        }
        wakeups
    }
}

impl Projection {
    pub fn new(
        runtime: AgentRuntime,
        handle: &tokio::runtime::Handle,
        limits: SubscriptionLimits,
    ) -> Arc<Self> {
        Self::with_epoch(runtime, handle, limits, None)
    }
    /// Like [`Self::new`], with the initial epoch fixed by the caller instead
    /// of drawn at random. A planned successor passes the `successor_epoch`
    /// its restart transaction fixed, so that the epoch in hello and in
    /// subscription cursors is the one its endpoint record publishes.
    ///
    /// `epoch` must be nonzero, and below `u64::MAX` because an invalidation
    /// advances it; a cold start passes `None`.
    pub fn with_epoch(
        runtime: AgentRuntime,
        handle: &tokio::runtime::Handle,
        limits: SubscriptionLimits,
        epoch: Option<u64>,
    ) -> Arc<Self> {
        Self::with_activity_clock(
            runtime,
            handle,
            limits,
            epoch,
            Arc::new(|| event_bus::EventMeta::now().monotonic),
            BackgroundPhase::Running,
        )
    }

    /// Subscribe during composition, without letting the workers take a strong
    /// reference before the bootstrap can drain them on an error.
    pub(crate) fn staged(
        runtime: AgentRuntime,
        handle: &tokio::runtime::Handle,
        limits: SubscriptionLimits,
        epoch: Option<u64>,
    ) -> Arc<Self> {
        Self::with_activity_clock(
            runtime,
            handle,
            limits,
            epoch,
            Arc::new(|| event_bus::EventMeta::now().monotonic),
            BackgroundPhase::Staged,
        )
    }

    fn with_activity_clock(
        runtime: AgentRuntime,
        handle: &tokio::runtime::Handle,
        limits: SubscriptionLimits,
        epoch: Option<u64>,
        activity_now: Arc<dyn Fn() -> std::time::Duration + Send + Sync>,
        phase: BackgroundPhase,
    ) -> Arc<Self> {
        assert!(
            epoch.is_none_or(|e| e != 0 && e != u64::MAX),
            "a fixed projection epoch must be nonzero and advanceable"
        );
        let bus = runtime.event_bus();
        let mut events = BusInput::new(bus.subscribe());
        let registry = ApprovalRegistry::for_bus(&bus);
        let mut approvals = registry.subscribe();
        let bodies_wake = Arc::new(tokio::sync::Notify::new());
        let models_wake = Arc::new(tokio::sync::Notify::new());
        let wake = bodies_wake.clone();
        let observer: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake.notify_one());
        runtime.observe_event_commits(&observer);
        let epoch = epoch.unwrap_or_else(|| {
            u64::from_be_bytes(uuid::Uuid::new_v4().as_bytes()[..8].try_into().unwrap()) >> 1
        });
        let epoch_tx = Arc::new(tokio::sync::watch::Sender::new(epoch));
        let (background, mut model_phase) = tokio::sync::watch::channel(phase);
        let mut body_phase = background.subscribe();
        let this = Arc::new(Self {
            activity_now,
            #[cfg(test)]
            activity_formats: std::sync::atomic::AtomicUsize::new(0),
            _commit_observer: observer,
            runtime,
            registry,
            epoch: epoch_tx.clone(),
            status: Mutex::new(Models::default().status()),
            pager: Pager::default(),
            bodies: Bodies::default(),
            body_cursor: Mutex::default(),
            bodies_wake: bodies_wake.clone(),
            models_wake: models_wake.clone(),
            system_stats_wake: Arc::new(tokio::sync::Notify::new()),
            cut_taken: AtomicBool::new(false),
            limits,
            model_refresh: Mutex::default(),
            requested: AtomicU64::new(0),
            published: AtomicU64::new(0),
            #[cfg(test)]
            model_refreshes: tokio::sync::watch::Sender::new(0),
            #[cfg(test)]
            snapshot_waits: tokio::sync::watch::Sender::new(0),
            #[cfg(test)]
            min_refresh_interval: Mutex::new(MIN_REFRESH_INTERVAL),
            #[cfg(test)]
            model_event_batches: tokio::sync::watch::Sender::new(0),
            #[cfg(test)]
            read_ahead: tokio::sync::watch::Sender::new(0),
            #[cfg(test)]
            read_ahead_limit: std::sync::atomic::AtomicUsize::new(MAX_AHEAD_EVENTS),
            state: Mutex::new(State {
                #[cfg(test)]
                snapshot_hook: None,
                #[cfg(any(test, feature = "test-support"))]
                refresh_hook: None,
                epoch,
                epoch_tx,
                sequence: 0,
                next_subscription: 0,
                models_ready: false,
                projects: vec![],
                project_names: Default::default(),
                models: Models::default(),
                activities: BTreeMap::new(),
                observed_models: BTreeMap::new(),
                cache_notices: BTreeMap::new(),
                composing: Default::default(),
                compactions: Default::default(),
                shell_jobs: Default::default(),
                replay: VecDeque::new(),
                replay_bytes: 0,
                subscribers: vec![],
                snapshots: VecDeque::new(),
                answer_provenance: BTreeMap::new(),
                decided: Vec::new(),
            }),
            background,
            tasks: tokio::sync::Mutex::default(),
            #[cfg(test)]
            before_body_pass: Mutex::default(),
        });
        let weak = Arc::downgrade(&this);
        let models = handle.spawn(async move {
            if !Self::wait_background_start(&mut model_phase).await {
                return;
            }
            let mut flush = tokio::time::interval(shell_jobs::OUTPUT_INTERVAL);
            flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut ready_at = tokio::time::Instant::now();
            // A command's result waits for no throttle.
            let mut command_waits = false;
            let mut pending = RefreshWakeups::default();
            let mut observed = Vec::new();
            let mut approvals_closed = false;
            loop {
                // The event carries whole questions by value, like the bus does.
                #[allow(clippy::large_enum_variant)]
                enum Change {
                    Event(Result<event_bus::Event, RecvError>),
                    Approval(Result<ApprovalSnapshot, tokio::sync::broadcast::error::RecvError>),
                    Refresh,
                    SidebarChanged,
                    ShellFlush,
                }
                // Keep draining fragments/dirty notifications during cooldown.
                // Sleeping the receiver itself can overflow the bus and change
                // the epoch under an in-flight core restart. Only activity and
                // approval identities need buffering; bound both before reading
                // more, retaining the bus's existing lag/resync behavior. A refresh
                // reads ahead only (see below) and leaves the processing to this loop.
                let change = tokio::select! {
                    biased;
                    _ = model_phase.wait_for(|phase| *phase == BackgroundPhase::Stopping) => break,
                    // A command's refresh takes no timer at all: a timer for "now" is not
                    // ready until the next tick and loses to input that is.
                    () = async move { if !command_waits { tokio::time::sleep_until(ready_at).await } },
                        if pending.dirty => Change::Refresh,
                    change = async {
                        tokio::select! {
                            e = events.recv(), if !pending.closed && pending.activities.len() < MAX_REFRESH_WAKEUPS => Change::Event(e),
                            a = approvals.recv(), if !approvals_closed && observed.len() < MAX_REFRESH_WAKEUPS => Change::Approval(a),
                            _ = models_wake.notified() => Change::SidebarChanged,
                            _ = flush.tick() => Change::ShellFlush,
                        }
                    } => change,
                };
                // Never retain the projection/runtime across a scheduler wait.
                let Some(this) = weak.upgrade() else { break };
                match (this, change) {
                    (this, Change::Event(event)) => {
                        let wakeups = RefreshWakeups::drain(&this, &mut events, event).await;
                        if wakeups.lagged {
                            pending.activities.clear();
                        }
                        pending.dirty |= wakeups.dirty;
                        pending.closed |= wakeups.closed;
                        pending.activities.extend(wakeups.activities);
                        #[cfg(test)]
                        this.model_event_batches.send_modify(|count| *count += 1);
                        // Output-only batches still bypass storage collection.
                        // Keep their order behind any already-buffered activity.
                        if !pending.dirty && !pending.activities.is_empty() {
                            let activities = std::mem::take(&mut pending.activities);
                            Self::in_background(this, move |p| {
                                for event in activities {
                                    p.observe_shell(event.clone(), tokio::time::Instant::now());
                                    p.observe_activity(event);
                                }
                            }).await;
                        }
                    }
                    (_this, Change::Approval(Ok(approval))) => {
                        pending.dirty = true;
                        observed.push(approval.id);
                    }
                    (this, Change::SidebarChanged) => {
                        pending.dirty = true;
                        // A wake that a refresh already covered keeps the throttle.
                        command_waits |= this.has_unpublished_command();
                    }
                    (this, Change::Approval(Err(tokio::sync::broadcast::error::RecvError::Lagged(dropped)))) => {
                        pending.activities.clear();
                        pending.dirty = true;
                        this.invalidate_for(&InvalidateReason::ApprovalLagged { dropped });
                    }
                    (_this, Change::Approval(Err(tokio::sync::broadcast::error::RecvError::Closed))) => {
                        approvals_closed = true;
                    }
                    (this, Change::ShellFlush) => {
                        let now = tokio::time::Instant::now();
                        this.flush_shell(now);
                        this.flush_composing(now);
                    }
                    (this, Change::Refresh) => {
                        pending.dirty = false;
                        let activities = std::mem::take(&mut pending.activities);
                        let approvals = std::mem::take(&mut observed);
                        let limits = this.ahead_limits();
                        #[cfg(test)]
                        let read_ahead = this.read_ahead.clone();
                        let job = Self::in_background(this, move |p| {
                            if let Err(error) = p.refresh_models_observed(&approvals) {
                                p.invalidate_for(&InvalidateReason::RefreshFailed { code: error.code });
                                return;
                            }
                            for event in activities {
                                p.observe_shell(event.clone(), tokio::time::Instant::now());
                                p.observe_activity(event);
                            }
                        });
                        tokio::pin!(job);
                        // While the refresh runs, only receive: the ring would otherwise
                        // overflow under it. Nothing read here is observed, published or
                        // counted as a lag; the loop processes it in bus order after
                        // the refresh, and the job is always awaited to its end.
                        let mut reading = !pending.closed && events.has_room(limits);
                        loop {
                            tokio::select! {
                                biased;
                                () = &mut job => break,
                                result = events.receiver.recv(), if reading => {
                                    reading = events.hold(result, limits);
                                    #[cfg(test)]
                                    read_ahead.send_modify(|count| *count += 1);
                                }
                            }
                        }
                        // Completion-based throttle, not debounce: even the
                        // last dirty schedules a trailing pass if input stops.
                        #[cfg(not(test))]
                        let interval = MIN_REFRESH_INTERVAL;
                        #[cfg(test)]
                        let interval = weak.upgrade().map_or(MIN_REFRESH_INTERVAL, |this| {
                            *this.min_refresh_interval.lock().unwrap()
                        });
                        // A refresh run for a command opens no window: what the command
                        // started (a run that stops, say) reports right after it.
                        if !std::mem::take(&mut command_waits) {
                            ready_at = tokio::time::Instant::now() + interval;
                        }
                        #[cfg(test)]
                        if let Some(this) = weak.upgrade() {
                            this.model_refreshes.send_modify(|count| *count += 1);
                        }
                    }
                }
                if (pending.closed || approvals_closed) && !pending.dirty { break; }
                tokio::task::yield_now().await;
            }
        });
        let weak = Arc::downgrade(&this);
        let bodies = handle.spawn(async move {
            if !Self::wait_background_start(&mut body_phase).await {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    _ = body_phase.wait_for(|phase| *phase == BackgroundPhase::Stopping) => break,
                    () = bodies_wake.notified() => {}
                }
                let Some(this) = weak.upgrade() else { break };
                Self::in_background(this, |p| {
                    #[cfg(test)]
                    {
                        let hook = p.before_body_pass.lock().unwrap().take();
                        if let Some(hook) = hook {
                            hook();
                        }
                    }
                    let _ = p.advance_bodies();
                })
                .await;
            }
        });
        this.tasks.try_lock().unwrap().extend([models, bodies]);
        this
    }

    fn ahead_limits(&self) -> AheadLimits {
        #[cfg(test)]
        let events = self.read_ahead_limit.load(Ordering::Relaxed);
        #[cfg(not(test))]
        let events = MAX_AHEAD_EVENTS;
        AheadLimits {
            events,
            bytes: MAX_AHEAD_BYTES,
        }
    }

    async fn wait_background_start(
        phase: &mut tokio::sync::watch::Receiver<BackgroundPhase>,
    ) -> bool {
        phase
            .wait_for(|phase| *phase != BackgroundPhase::Staged)
            .await
            .is_ok_and(|phase| *phase == BackgroundPhase::Running)
    }

    pub(crate) fn start_background(&self) {
        self.background.send_if_modified(|phase| {
            if *phase == BackgroundPhase::Staged {
                *phase = BackgroundPhase::Running;
                true
            } else {
                false
            }
        });
    }

    pub(crate) async fn shutdown_background(&self) -> Result<(), tokio::task::JoinError> {
        self.background.send_replace(BackgroundPhase::Stopping);
        let mut tasks = self.tasks.lock().await;
        let mut failure = None;
        // Await in place: if the caller is cancelled, another drain still
        // owns the join handles. Aborting a worker would detach spawn_blocking.
        while let Some(task) = tasks.last_mut() {
            if let Err(error) = task.await {
                failure.get_or_insert(error);
            }
            tasks.pop();
        }
        failure.map_or(Ok(()), Err)
    }

    async fn in_background(this: Arc<Self>, work: impl FnOnce(&Self) + Send + 'static) {
        let task = {
            let background = this.background.clone();
            let phase = background.borrow();
            if *phase != BackgroundPhase::Running {
                return;
            }
            // Serialize enqueue with stopping, not with the blocking work itself.
            tokio::task::spawn_blocking(move || work(&this))
        };
        let _ = task.await;
    }

    #[cfg(test)]
    pub(crate) fn set_min_refresh_interval(&self, interval: std::time::Duration) {
        *self.min_refresh_interval.lock().unwrap() = interval;
    }

    /// The model task's completed refreshes.
    #[cfg(test)]
    pub(crate) fn completed_refreshes(&self) -> tokio::sync::watch::Receiver<usize> {
        self.model_refreshes.subscribe()
    }

    /// Snapshot reads that wait for a refresh.
    #[cfg(test)]
    pub(crate) fn snapshot_waits(&self) -> tokio::sync::watch::Receiver<usize> {
        self.snapshot_waits.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn hold_next_body_pass(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_body_pass.lock().unwrap() = Some(Box::new(hook));
        self.bodies_wake.notify_one();
    }

    #[cfg(test)]
    pub(crate) async fn background_stopping(&self) {
        let _ = self
            .background
            .subscribe()
            .wait_for(|phase| *phase == BackgroundPhase::Stopping)
            .await;
    }
    /// Asks the model task to read again after a command, without waiting for it.
    /// The command's writes are done, so a refresh that starts from here sees them.
    pub(crate) fn command_changed_models(&self) {
        self.requested.fetch_add(1, Ordering::SeqCst);
        self.models_wake.notify_one();
    }

    /// As `command_changed_models`, for a decided approval: the identity is recorded with the
    /// command's generation under the one state lock, so a refresh that covers it reads it.
    pub(crate) fn approval_decided(&self, id: sandbox::approval::ApprovalId) {
        {
            let mut state = self.state.lock().unwrap();
            if state.decided.len() >= DECIDED_MAX {
                state.decided.remove(0);
            }
            let generation = self.requested.fetch_add(1, Ordering::SeqCst) + 1;
            state.decided.push((id, generation));
        }
        self.models_wake.notify_one();
    }

    fn has_unpublished_command(&self) -> bool {
        self.published.load(Ordering::SeqCst) < self.requested.load(Ordering::SeqCst)
    }

    /// Blocks the next model refresh after its storage read. The receiver fires once
    /// the refresh is blocked; sending on the sender (or dropping it) lets it finish.
    #[cfg(any(test, feature = "test-support"))]
    pub fn hold_next_refresh(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);
        self.state.lock().unwrap().refresh_hook = Some(Arc::new(move || {
            if let Some(entered) = entered_tx.lock().unwrap().take() {
                let _ = entered.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
        }));
        (entered_rx, release_tx)
    }

    pub(crate) fn configure(&self, projects: Vec<(ProjectId, PathBuf)>) {
        let _refresh = self.model_refresh.lock().unwrap();
        self.state.lock().unwrap().projects = projects;
    }
    /// Sets the project directory and the names shown for it, and reads the
    /// models again so that a listing reflects them at once.
    pub(crate) fn configure_projects(
        &self,
        projects: Vec<(ProjectId, PathBuf)>,
        names: std::collections::BTreeMap<String, String>,
    ) -> Result<(), WorkbenchError> {
        {
            let mut refresh = self.model_refresh.lock().unwrap();
            let mut state = self.state.lock().unwrap();
            state.projects = projects;
            state.project_names = names;
            drop(state);
            self.refresh_models_serialized(&mut refresh, &[])?;
        }
        self.models_changed();
        Ok(())
    }
    /// Epoch used by the handshake and subscription cursors.
    pub fn instance_epoch(&self) -> InstanceEpoch {
        InstanceEpoch(*self.epoch.borrow())
    }

    pub fn epoch_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.epoch.subscribe()
    }

    /// As of the last refresh; unlike `GetCoreStatus`, never waits for one.
    pub fn cached_status(&self) -> CoreStatus {
        self.status.lock().unwrap().clone()
    }

    /// Subscriptions whose receiving end is still held.
    #[cfg(any(test, feature = "test-support"))]
    pub fn live_subscribers(&self) -> usize {
        let state = self.state.lock().unwrap();
        let live = state
            .subscribers
            .iter()
            .filter(|s| s.queue.strong_count() > 0);
        live.count()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn retained_bodies(&self) -> usize {
        self.bodies.retained()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn history_route(&self) -> Option<crate::queries::HistoryRoute> {
        self.bodies.history_route()
    }

    pub fn approval_registry(&self) -> &Arc<ApprovalRegistry> {
        &self.registry
    }

    /// A [`ProjectionSource`] for the events of `namespace`. The `projection`
    /// namespace is the projection's own control channel and has no source.
    ///
    /// # Errors
    /// `InvalidRequest` for the `projection` namespace or a name that is no
    /// namespace.
    pub fn source(self: &Arc<Self>, namespace: &str) -> Result<ProjectionSource, WorkbenchError> {
        let info = workbench_protocol::namespaces::namespace(namespace)
            .filter(|info| info.name != "projection")
            .ok_or_else(|| {
                queries::error(
                    ErrorCode::InvalidRequest,
                    "no event source for this namespace",
                )
            })?;
        Ok(ProjectionSource {
            projection: Arc::downgrade(self),
            namespace: info.name,
        })
    }
    pub fn invalidate(&self) {
        self.invalidate_for(&InvalidateReason::Explicit);
    }
    fn invalidate_for(&self, reason: &InvalidateReason) {
        self.state.lock().unwrap().invalidate(reason, self.limits);
    }
    /// Reads the models and publishes every committed message before returning.
    pub fn refresh(&self) -> Result<(), WorkbenchError> {
        self.refresh_models_serialized(&mut self.model_refresh.lock().unwrap(), &[])?;
        self.advance_bodies()
    }
    pub(crate) fn refresh_models(&self) -> Result<(), WorkbenchError> {
        self.refresh_models_observed(&[])
    }
    pub(crate) fn set_reminder_archive(
        &self,
        reader: Option<crate::areas::workspace::SidebarArchiveReader>,
    ) {
        self.model_refresh.lock().unwrap().reminder_archive = reader;
    }
    fn refresh_models_observed(
        &self,
        observed: &[sandbox::approval::ApprovalId],
    ) -> Result<(), WorkbenchError> {
        self.refresh_models_serialized(&mut self.model_refresh.lock().unwrap(), observed)?;
        self.models_changed();
        Ok(())
    }
    /// The first advance takes the cut that decides which messages are history, so
    /// it runs before the caller sees the models; later ones run in the background.
    fn models_changed(&self) {
        if self.cut_taken.load(Ordering::Acquire) {
            self.bodies_wake.notify_one();
        } else {
            let _ = self.advance_bodies();
        }
    }
    /// Never holds the state lock or the shared storage reader while it reads.
    fn advance_bodies(&self) -> Result<(), WorkbenchError> {
        let mut cursor = self.body_cursor.lock().unwrap();
        let runs: Vec<String> = {
            let state = self.state.lock().unwrap();
            if !state.models_ready {
                return Ok(());
            }
            state.models.runs.keys().cloned().collect()
        };
        let cursor = &mut *cursor;
        if cursor.reader.is_none() {
            cursor.reader = self.runtime.open_storage_reader().and_then(Result::ok);
        }
        #[cfg(test)]
        let mut hook = cursor.advance_hook.take();
        let scanner = &mut cursor.scanner;
        let mut messages = Vec::new();
        let mut read = |db: &storage::Database| {
            #[cfg(test)]
            if let Some(hook) = hook.take() {
                hook();
            }
            self.bodies
                .changes(db, scanner, &runs, |m| messages.push(m))
        };
        let result = match &cursor.reader {
            Some(db) => read(db),
            None => self
                .runtime
                .with_storage_reader(read)
                .map(Option::unwrap_or_default),
        }
        .map_err(queries::storage_error);
        self.cut_taken
            .store(cursor.scanner.initialized(), Ordering::Release);
        let mut state = self.state.lock().unwrap();
        if let Some(changes) = result.as_ref().ok().filter(|changes| !changes.resync) {
            // Before the rows of the same pass, which carry the new indices.
            for thread in &changes.invalidated {
                state.publish(
                    UiEvent::Conversation(ConversationEvent::HistoryInvalidated {
                        thread: thread.clone(),
                    }),
                    self.limits,
                );
            }
            for message in messages {
                // ReminderChanged already asks the client to reread this committed row.
                // Do not duplicate the reservation text into the event stream.
                if message.role == MessageRole::Reminder {
                    continue;
                }
                if state.models.threads.contains_key(message.thread.as_str()) {
                    // The same lock publishes the row and drops its part of the preview, so a
                    // later flush cannot send what the row has just taken over.
                    let (run, now) = (message.run.as_str(), (self.activity_now)());
                    match (message.role, &message.tool) {
                        (MessageRole::Assistant, _) => state.composing.retire_text(run, now),
                        (MessageRole::Reasoning, _) => state.composing.retire_reasoning(run, now),
                        (MessageRole::Tool, Some(tool)) => {
                            state.composing.retire_tool(run, &tool.call_id)
                        }
                        _ => {}
                    }
                    state.publish(
                        UiEvent::Conversation(ConversationEvent::MessageCommitted { message }),
                        self.limits,
                    );
                }
            }
        } else {
            let reason = match &result {
                Ok(_) => InvalidateReason::BodiesRewritten,
                Err(error) => InvalidateReason::BodiesFailed { code: error.code },
            };
            state.invalidate(&reason, self.limits);
        }
        result.map(drop)
    }
    fn refresh_models_serialized(
        &self,
        refresh: &mut ModelRefresh,
        observed: &[sandbox::approval::ApprovalId],
    ) -> Result<(), WorkbenchError> {
        // Read before anything is collected: the commands counted here are written.
        let covers = self.requested.load(Ordering::SeqCst);
        let (projects, names) = {
            let state = self.state.lock().unwrap();
            (state.projects.clone(), state.project_names.clone())
        };
        if refresh.reader.is_none() {
            refresh.reader = self
                .runtime
                .open_storage_reader()
                .transpose()
                .map_err(queries::storage_error)?;
        }
        let (mut next, skips) = queries::collect(
            &self.runtime,
            refresh.reader.as_ref(),
            &projects,
            &names,
            refresh.reminder_archive.as_ref(),
        )
        .map_err(queries::storage_error)?;
        // Compared and remembered before anything is sent, and sent outside the state lock:
        // the diagnostic itself wakes this projection for one more refresh, which finds the
        // same rows and says nothing.
        let announcements = skips.announcements_after(&refresh.skips);
        refresh.skips = skips;
        let bus = self.runtime.event_bus();
        for announcement in announcements {
            bus.emit(event_bus::Event::new(announcement));
        }
        #[cfg(any(test, feature = "test-support"))]
        {
            let hook = self.state.lock().unwrap().refresh_hook.take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let mut state = self.state.lock().unwrap();
        for (id, provenance) in &state.answer_provenance {
            if let Some(answer) = next.questions.get_mut(id).and_then(|q| q.answer.as_mut()) {
                answer.answered_by = Some(provenance.clone());
            }
        }
        let mut after = None;
        loop {
            let pending = self.registry.list_pending(after, 100);
            for a in &pending {
                if let Some(view) = queries::approval_view(a)
                    && next.threads.contains_key(view.thread.as_str())
                {
                    next.approvals.insert(view.id.as_str().to_owned(), view);
                }
            }
            if pending.len() < 100 {
                break;
            }
            after = pending.last().map(|a| a.attempt);
        }
        // A request can be registered and decided before a refresh sees Pending.
        // Re-read the notified identity from the canonical registry, not a stale
        // payload; retain terminal decisions for subsequent diffs as well.
        for id in state
            .models
            .approvals
            .values()
            .map(|old| sandbox::approval::ApprovalId {
                core_epoch: old.core_epoch.get(),
                value: old.id.as_str().to_owned(),
            })
            .chain(observed.iter().cloned())
            .chain(state.decided.iter().map(|(id, _)| id.clone()))
        {
            if let Some(a) = self
                .registry
                .get(&id)
                .and_then(|a| queries::approval_view(&a))
                && next.threads.contains_key(a.thread.as_str())
            {
                next.approvals.insert(a.id.as_str().to_owned(), a);
            }
        }
        // `collect` computed every revision from the finished summary, and nothing changed a
        // run or a thread since, so only what a pending approval changes is computed again.
        // Keep it so: a new step that edits `next.runs` or `next.threads` before this point has
        // to compute its own revisions.
        let mut pending_runs = std::collections::BTreeSet::new();
        let mut pending_by_thread: BTreeMap<&str, u32> = BTreeMap::new();
        for approval in next
            .approvals
            .values()
            .filter(|a| a.state == ApprovalState::Pending)
        {
            pending_runs.insert(approval.run.as_str());
            *pending_by_thread
                .entry(approval.thread.as_str())
                .or_default() += 1;
        }
        for run in next.runs.values_mut() {
            if pending_runs.contains(run.id.as_str()) {
                await_approval(run);
                run.revision = Revision(0);
                run.revision = queries::revision(&run);
            }
        }
        for thread in next.threads.values_mut() {
            thread.pending_approvals = pending_by_thread
                .get(thread.summary.id.as_str())
                .copied()
                .unwrap_or_default();
            if thread.pending_approvals > 0 {
                thread.summary.state = ThreadState::WaitingForApproval;
                thread.summary.revision = Revision(0);
                thread.summary.revision = queries::revision(&thread.summary);
            }
        }
        let mut changes = Vec::new();
        // Per question whose target moved: the thread/project scopes that no
        // longer see it. Computed against the models being replaced.
        let mut losses: Vec<(String, Vec<SubscriptionScope>)> = Vec::new();
        for (id, value) in &next.threads {
            if state.models.threads.get(id) != Some(value) {
                changes.push(UiEvent::Workspace(WorkspaceEvent::ThreadChanged {
                    thread: value.summary.clone(),
                }));
            }
        }
        for (id, value) in &next.runs {
            if state.models.runs.get(id) != Some(value) {
                changes.push(UiEvent::Execution(ExecutionEvent::RunChanged {
                    run: value.clone(),
                }));
            }
        }
        for (id, value) in &next.questions {
            if state.models.questions.get(id) != Some(value) {
                if let Some(old) = state.models.questions.get(id)
                    && old.target != value.target
                {
                    let lost = question_scopes_lost(&state.models, old, &next, value);
                    if !lost.is_empty() {
                        losses.push((id.clone(), lost));
                    }
                }
                changes.push(UiEvent::Questions(QuestionsEvent::QuestionChanged {
                    question: value.clone(),
                }));
            }
        }
        for (id, value) in &next.approvals {
            if state.models.approvals.get(id) != Some(value) {
                changes.push(UiEvent::Approvals(ApprovalsEvent::ApprovalChanged {
                    approval: value.clone(),
                }));
            }
        }
        for (id, value) in &next.receipts {
            if state.models.receipts.get(id) != Some(value) {
                changes.push(UiEvent::Conversation(
                    ConversationEvent::InputReceiptChanged {
                        receipt: value.clone(),
                    },
                ));
            }
        }
        if state.models.projects != next.projects {
            // The workspace area may have announced this before collect. A
            // snapshot cut taken during collect still needs a later refetch.
            changes.push(UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                revision: queries::revision(&next.projects),
            }));
        }
        if state.models.status() != next.status() {
            changes.push(UiEvent::Lifecycle(LifecycleEvent::CoreStatusChanged {
                status: next.status(),
            }));
        }
        // An old snapshot/replay/queued DTO must never resurrect a deleted
        // subject, or retain a question after its routing scope changed.
        let removal = Removal::between(&state.models, &next);
        let removed = !removal.is_empty();
        if removal.runs_gone > 0 {
            state
                .observed_models
                .retain(|id, _| next.runs.contains_key(id));
        }
        state.models = next;
        state.models_ready = true;
        self.published.fetch_max(covers, Ordering::SeqCst);
        state.decided.retain(|(_, generation)| *generation > covers);
        *self.status.lock().unwrap() = state.models.status();
        // Refresh, visibility, revocation and publication are one boundary: the
        // state lock is held throughout. A true removal supersedes the scoped
        // revocation, as it ends every subscription and cut anyway.
        let mut revoked = Vec::new();
        if removed {
            state.invalidate(&InvalidateReason::Removed(removal), self.limits);
        } else {
            for (_, lost) in &losses {
                for scope in lost {
                    if !revoked.contains(scope) {
                        revoked.push(scope.clone());
                    }
                }
            }
            state.revoke_scopes(&revoked, self.limits);
        }
        for event in changes {
            let lost = match &event {
                UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) if !removed => {
                    losses
                        .iter()
                        .find(|(id, _)| id == question.id.as_str())
                        .map(|(_, lost)| lost.clone())
                        .unwrap_or_default()
                }
                _ => Vec::new(),
            };
            state.publish_losing(event, lost, self.limits);
        }
        Ok(())
    }
    /// An in-flight refresh will publish after the snapshot's high-water cut.
    /// Use the last complete models instead of waiting for its database work;
    /// bootstrap still needs an initial model set, and a snapshot taken after a
    /// command's reply has to show that command: then this blocks until the
    /// refresh lock is free and collects at most once itself.
    fn refresh_for_snapshot(
        &self,
        scope: &SubscriptionScope,
    ) -> Result<std::sync::MutexGuard<'_, State>, WorkbenchError> {
        let ready = self.state.lock().unwrap().models_ready;
        let need = self.requested.load(Ordering::SeqCst);
        let refresh = if !ready {
            Some(self.model_refresh.lock().unwrap())
        } else if self.published.load(Ordering::SeqCst) >= need {
            match self.model_refresh.try_lock() {
                Ok(refresh) => Some(refresh),
                Err(std::sync::TryLockError::WouldBlock) => None,
                Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
            }
        } else {
            #[cfg(test)]
            self.snapshot_waits.send_modify(|count| *count += 1);
            let refresh = self.model_refresh.lock().unwrap();
            (self.published.load(Ordering::SeqCst) < need).then_some(refresh)
        };
        if let Some(mut refresh) = refresh {
            self.refresh_models_serialized(&mut refresh, &[])?;
            return Ok(self.state.lock().unwrap());
        }

        // Check the actual cut under the state lock. Bootstrap may have collected
        // before recovery registered the live runs. A saved Checkpoint then looks
        // failed even if its run is now waiting. Even the in-flight read may have
        // preceded recovery, so collect again instead of just waiting for it.
        let state = self.state.lock().unwrap();
        let models = &state.models;
        if models.saved_checkpoints.iter().any(|id| {
            models
                .runs
                .get(id)
                .is_some_and(|run| run_in_scope(models, scope, run))
        }) {
            drop(state);
            #[cfg(test)]
            self.snapshot_waits.send_modify(|count| *count += 1);
            self.refresh_models_serialized(&mut self.model_refresh.lock().unwrap(), &[])?;
            return Ok(self.state.lock().unwrap());
        }
        Ok(state)
    }
    pub(crate) fn note_answer(&self, id: &str, provenance: &Provenance) {
        let mut state = self.state.lock().unwrap();
        // Bounded bookkeeping, not prompt content.
        if state.answer_provenance.len() < 4096 {
            state
                .answer_provenance
                .entry(id.to_owned())
                .or_insert_with(|| provenance.clone());
        }
    }
    /// Read-only queries the projection answers. Each namespace has its own
    /// reader; a namespace this projection does not serve (the host answers
    /// lane management, command receipts and approval inputs itself, and the
    /// other namespaces through their area services) is refused.
    pub fn query(&self, query: &Query) -> Result<QueryReply, WorkbenchError> {
        query.validate(&Default::default())?;
        match query {
            Query::Conversation(q) => self
                .conversation_query(query, q)
                .map(QueryReply::Conversation),
            Query::Workspace(q) => self.workspace_query(query, q).map(QueryReply::Workspace),
            Query::Execution(q) => self.execution_query(q).map(QueryReply::Execution),
            Query::Questions(q) => self.questions_query(query, q).map(QueryReply::Questions),
            Query::Approvals(q) => self.approvals_query(query, q).map(QueryReply::Approvals),
            Query::Lifecycle(q) => self.lifecycle_query(q).map(QueryReply::Lifecycle),
            Query::Projection(q) => self.projection_query(q).map(QueryReply::Projection),
            // Every other namespace is answered by the host's area service for
            // it (lane management, MCP, ...), never by this projection;
            // a namespace gaining operations does not change this match.
            Query::Lanes(_)
            | Query::Settings(_)
            | Query::Auth(_)
            | Query::Mcp(_)
            | Query::Diagnostics(_)
            | Query::Memory(_)
            | Query::Evaluation(_)
            | Query::Improvement(_)
            | Query::PullRequests(_)
            | Query::Browser(_)
            | Query::Artifacts(_)
            | Query::Maintenance(_)
            | Query::Federation(_) => Err(area_owned()),
        }
    }

    /// Run `read` on the models after bringing them up to date.
    fn with_models<T>(
        &self,
        read: impl FnOnce(&Models) -> Result<T, WorkbenchError>,
    ) -> Result<T, WorkbenchError> {
        let read = {
            let mut refresh = self.model_refresh.lock().unwrap();
            self.refresh_models_serialized(&mut refresh, &[])?;
            let state = self.state.lock().unwrap();
            read(&state.models)
        };
        self.models_changed();
        read
    }

    /// One page of `values`, identified by `query` with its cursor left out.
    fn page_of<T: Clone + serde::Serialize>(
        &self,
        query: &Query,
        values: Vec<T>,
        request: &PageRequest,
    ) -> Result<Page<T>, WorkbenchError> {
        let mut key = query.clone();
        match &mut key {
            Query::Workspace(WorkspaceQuery::ListProjects(p)) => p.cursor = None,
            Query::Workspace(WorkspaceQuery::ListThreads(q)) => q.page.cursor = None,
            Query::Conversation(ConversationQuery::GetInputReceipts(q)) => q.page.cursor = None,
            Query::Questions(QuestionsQuery::ListQuestions(q))
            | Query::Approvals(ApprovalsQuery::ListApprovals(q)) => q.page.cursor = None,
            Query::Questions(QuestionsQuery::GetLegacyPendingQuestions(q)) => q.page.cursor = None,
            _ => {}
        }
        self.pager.page(
            &serde_json::to_string(&key).unwrap(),
            &values,
            request,
            queries::revision(&values),
        )
    }

    fn conversation_query(
        &self,
        query: &Query,
        q: &ConversationQuery,
    ) -> Result<ConversationReply, WorkbenchError> {
        match q {
            ConversationQuery::GetSetupReview(_)
            | ConversationQuery::GetSetupAvailability {}
            | ConversationQuery::ListReminders(_)
            | ConversationQuery::GetReminderTemplate(_)
            | ConversationQuery::PreviewReminderSchedule(_) => Err(queries::error(
                ErrorCode::UnsupportedCapability,
                "this query requires command host",
            )),
            ConversationQuery::ReadCommittedHistory(q) => Ok(ConversationReply::CommittedHistory(
                self.bodies.history(&self.runtime, &self.pager, q)?,
            )),
            ConversationQuery::GetInputDraft(q) => Ok(ConversationReply::InputDraft(
                queries::input_draft::read(&self.runtime, q)?,
            )),
            ConversationQuery::GetInputReceipts(q) => self.with_models(|m| {
                Ok(ConversationReply::InputReceipts(
                    self.page_of(
                        query,
                        m.receipts
                            .values()
                            .filter(|r| r.thread == q.thread)
                            .cloned()
                            .collect(),
                        &q.page,
                    )?,
                ))
            }),
        }
    }

    // Operations the workspace area adds later are answered by its host service
    // and never routed here; the fallthrough keeps this reader compiling when
    // the namespace gains a variant.
    #[allow(unreachable_patterns)]
    fn workspace_query(
        &self,
        query: &Query,
        q: &WorkspaceQuery,
    ) -> Result<WorkspaceReply, WorkbenchError> {
        self.with_models(|m| {
            Ok(match q {
                WorkspaceQuery::ListProjects(p) => WorkspaceReply::Projects(self.page_of(
                    query,
                    m.projects.values().cloned().collect(),
                    p,
                )?),
                WorkspaceQuery::ListThreads(q) => WorkspaceReply::Threads(
                    self.page_of(
                        query,
                        m.threads
                            .values()
                            .filter(|t| t.summary.project == q.project)
                            .map(|t| t.summary.clone())
                            .collect(),
                        &q.page,
                    )?,
                ),
                WorkspaceQuery::GetThread(q) => WorkspaceReply::Thread(Box::new(
                    m.threads
                        .get(q.thread.as_str())
                        .cloned()
                        .ok_or_else(|| queries::error(ErrorCode::NotFound, "unknown thread"))?,
                )),
                _ => return Err(area_owned()),
            })
        })
    }

    // As for `workspace_query`: the execution area's later operations belong to
    // its host service.
    #[allow(irrefutable_let_patterns)]
    fn execution_query(&self, q: &ExecutionQuery) -> Result<ExecutionReply, WorkbenchError> {
        if let ExecutionQuery::ReadShellOutput(q) = q {
            return self
                .state
                .lock()
                .unwrap()
                .shell_jobs
                .read(q)
                .map(ExecutionReply::ShellOutput);
        }
        let ExecutionQuery::ListRuns(q) = q else {
            return Err(area_owned());
        };
        let mut without_cursor = q.clone();
        without_cursor.page.cursor = None;
        let key = Query::Execution(ExecutionQuery::ListRuns(without_cursor));
        self.with_models(|m| {
            let runs: Vec<_> = m.runs.values().filter(|r| r.thread == q.thread).collect();
            let structure: Vec<_> = runs.iter().map(|&run| paging_shape(run)).collect();
            let values: Vec<_> = runs.into_iter().cloned().collect();
            Ok(ExecutionReply::Runs(self.pager.page(
                &serde_json::to_string(&key).unwrap(),
                &values,
                &q.page,
                queries::revision(&structure),
            )?))
        })
    }

    fn questions_query(
        &self,
        query: &Query,
        q: &QuestionsQuery,
    ) -> Result<QuestionsReply, WorkbenchError> {
        let q = match q {
            QuestionsQuery::ListQuestions(q) => q,
            // Reads artifact files, so the host prepares it with `prepare_ref_query`.
            QuestionsQuery::GetQuestionGroupContext(_) => {
                return Err(queries::error(
                    ErrorCode::Internal,
                    "question group context runs outside the host lock",
                ));
            }
            QuestionsQuery::GetLegacyPendingQuestions(legacy) => {
                return self.legacy_pending_questions(query, legacy);
            }
        };
        self.with_models(|m| {
            Ok(QuestionsReply::Questions(
                self.page_of(
                    query,
                    m.questions
                        .values()
                        .filter(|v| {
                            q.thread.as_ref().is_none_or(|t| *t == v.requester.thread)
                                && (!q.pending_only || v.is_pending())
                        })
                        .cloned()
                        .collect(),
                    &q.page,
                )?,
            ))
        })
    }

    /// Where unanswered questions of the old format are stuck, one page at a time. Read from the
    /// stored rows on every call, so a client that connects after the update sees them too.
    /// A conversation is selected before the page is cut, so the bound is never what hides it.
    fn legacy_pending_questions(
        &self,
        query: &Query,
        legacy: &workbench_protocol::namespaces::LegacyPendingQuery,
    ) -> Result<QuestionsReply, WorkbenchError> {
        let stuck = self
            .runtime
            .with_storage_reader(|db| db.legacy_pending_questions())
            .map_err(queries::storage_error)?
            .unwrap_or_default();
        let entries = stuck
            .into_iter()
            .map(
                |row| workbench_protocol::views::LegacyPendingQuestionsEntry {
                    thread: row.thread_id.and_then(|id| ThreadId::new(id).ok()),
                    lane: row.lane_id.is_some(),
                    count: row.count,
                },
            )
            .filter(|entry| {
                legacy
                    .thread
                    .as_ref()
                    .is_none_or(|wanted| entry.thread.as_ref() == Some(wanted))
            })
            .collect::<Vec<_>>();
        Ok(QuestionsReply::LegacyPending(self.page_of(
            query,
            entries,
            &legacy.page,
        )?))
    }

    /// The lane reports around one question group. Only a group the user can see is
    /// readable: one that waits on a lead, or belongs to another conversation, is unknown here.
    /// The references of the reports and of the group itself are read in the same snapshot and
    /// are still to be resolved: the second value holds the reports', one per report, and the
    /// third the group's. A group has its own references whether or not a lane reported.
    pub(crate) fn question_group_context_parts(
        &self,
        context: &QuestionGroupContextQuery,
        request: &mut RefRead<'_>,
    ) -> Result<(QuestionGroupContextView, Vec<ReportRefs>, QuestionRefs), WorkbenchError> {
        let visible = self.with_models(|m| {
            Ok(m.questions.values().any(|view| {
                view.group.id == context.group_id
                    && view.requester.thread == context.thread
                    && view.target == QuestionTarget::User
            }))
        })?;
        if !visible {
            return Err(queries::error(
                ErrorCode::NotFound,
                "unknown question group",
            ));
        }
        let mut view = QuestionGroupContextView {
            group: context.group_id.clone(),
            reports: Vec::new(),
            unreadable_reports: 0,
            // Filled once the artifact files were checked.
            refs: Vec::new(),
            unreadable_refs: 0,
            wake: None,
        };
        let mut refs = Vec::new();
        let mut group = QuestionRefs::default();
        self.runtime
            .with_storage_reader(|db| {
                // One snapshot: the reports and what they refer to are one commit.
                db.read_snapshot(|db| {
                    if let Some(found) = db.question_group_reports(context.group_id.as_str())? {
                        view.unreadable_reports =
                            u32::try_from(found.unreadable.len()).unwrap_or(u32::MAX);
                        if let Ok(lane_thread) = ThreadId::new(&found.lane_thread_id) {
                            for row in found.reports.into_iter().take(MAX_QUESTION_CONTEXT_REPORTS)
                            {
                                refs.push(request.report(
                                    db,
                                    &found.lane_thread_id,
                                    &row.report.artifact_refs,
                                )?);
                                view.reports.push(QuestionContextReport {
                                    lane_thread: lane_thread.clone(),
                                    seq: Sequence(row.report.report_seq),
                                    placement: if row.after {
                                        QuestionContextPlacement::After
                                    } else {
                                        QuestionContextPlacement::Before
                                    },
                                    explicit: row.explicit,
                                    summary: queries::protected_text(
                                        &row.report.summary,
                                        MAX_TITLE_BYTES,
                                    ),
                                    created_at: UnixMillis(
                                        (row.report.created_at_ns.max(0) / 1_000_000) as u64,
                                    ),
                                    // Filled once the artifact files were checked.
                                    refs: Vec::new(),
                                    unreadable_refs: 0,
                                });
                            }
                        }
                    }
                    group = request.question_refs(
                        db,
                        context.thread.as_str(),
                        context.group_id.as_str(),
                    )?;
                    Ok(())
                })
            })
            .map_err(queries::storage_error)?;
        Ok((view, refs, group))
    }

    /// The approval input is read by the host, which owns the registry check.
    fn approvals_query(
        &self,
        query: &Query,
        q: &ApprovalsQuery,
    ) -> Result<ApprovalsReply, WorkbenchError> {
        match q {
            ApprovalsQuery::ListApprovals(q) => self.with_models(|m| {
                Ok(ApprovalsReply::Approvals(
                    self.page_of(
                        query,
                        m.approvals
                            .values()
                            .filter(|v| {
                                q.thread.as_ref().is_none_or(|t| *t == v.thread)
                                    && (!q.pending_only || v.state == ApprovalState::Pending)
                            })
                            .cloned()
                            .collect(),
                        &q.page,
                    )?,
                ))
            }),
            ApprovalsQuery::GetApprovalInput(_) => Err(queries::error(
                ErrorCode::UnsupportedCapability,
                "approval input belongs to the host ingress",
            )),
        }
    }

    fn lifecycle_query(&self, q: &LifecycleQuery) -> Result<LifecycleReply, WorkbenchError> {
        if !matches!(q, LifecycleQuery::GetCoreStatus) {
            return Err(queries::error(
                ErrorCode::PermissionDenied,
                "management query requires verified ingress",
            ));
        }
        self.with_models(|m| Ok(LifecycleReply::CoreStatus(m.status())))
    }

    fn projection_query(&self, q: &ProjectionQuery) -> Result<ProjectionReply, WorkbenchError> {
        match q {
            ProjectionQuery::ReadSnapshot(q) => {
                Ok(ProjectionReply::Snapshot(self.read_snapshot(q)?))
            }
            ProjectionQuery::ReadBody(q) => {
                Ok(ProjectionReply::Body(self.bodies.read(&self.runtime, q)?))
            }
            ProjectionQuery::GetCommandReceipt { .. } => Err(queries::error(
                ErrorCode::UnsupportedCapability,
                "command receipt belongs to its ingress session",
            )),
        }
    }
    pub fn subscribe_with_snapshot(
        &self,
        request: &Subscribe,
    ) -> Result<Subscription, WorkbenchError> {
        let subscription = self.subscribe_after_refresh(request);
        self.models_changed();
        subscription
    }
    fn subscribe_after_refresh(&self, request: &Subscribe) -> Result<Subscription, WorkbenchError> {
        let mut state = self.refresh_for_snapshot(&request.scope)?;
        match &request.scope {
            SubscriptionScope::Project { project }
                if !state.models.projects.contains_key(project.as_str()) =>
            {
                return Err(queries::error(ErrorCode::NotFound, "unknown project"));
            }
            SubscriptionScope::Thread { thread }
                if !state.models.threads.contains_key(thread.as_str()) =>
            {
                return Err(queries::error(ErrorCode::NotFound, "unknown thread"));
            }
            _ => {}
        }
        state.expire_snapshots();
        state.subscribers.retain(|s| s.queue.strong_count() > 0);
        if state.subscribers.len() >= 1024 {
            return Err(queries::error(ErrorCode::Busy, "too many subscriptions"));
        }
        state.next_subscription = state
            .next_subscription
            .checked_add(1)
            .ok_or_else(|| queries::error(ErrorCode::Busy, "subscription ids exhausted"))?;
        let id = SubscriptionId::new(state.next_subscription.to_string()).unwrap();
        let cursor = state.cursor();
        let replayable = request.after.is_some_and(|after| {
            after.core_epoch == cursor.core_epoch
                && after.sequence <= cursor.sequence
                && state
                    .replay
                    .front()
                    .map_or(after.sequence == cursor.sequence, |first| {
                        after.sequence.get().saturating_add(1) >= first.cursor.sequence.get()
                    })
                // A reroute that took a question away from this scope after
                // `after` is not in this scope's replay, so resuming would keep
                // the stale DTO: take a snapshot instead.
                && !state.replay.iter().any(|entry| {
                    entry.cursor.sequence > after.sequence && entry.lost.contains(&request.scope)
                })
        });
        if !replayable {
            self.restore_running_shells(&mut state);
        }
        let cursor = state.cursor();
        let (snapshot_id, initial_page) = if replayable {
            (None, None)
        } else {
            let id = SnapshotId::new(uuid::Uuid::new_v4().to_string()).unwrap();
            #[cfg(test)]
            if let Some(hook) = state.snapshot_hook.take() {
                hook();
            }
            let mut items = snapshot_items(&state.models, &request.scope);
            items.extend(
                state
                    .shell_jobs
                    .views()
                    .filter(|job| {
                        matches_scope(
                            &state.models,
                            &request.scope,
                            &UiEvent::Execution(ExecutionEvent::ShellJobChanged {
                                job: (*job).clone(),
                            }),
                        )
                    })
                    .cloned()
                    .map(SnapshotItem::ShellJob),
            );
            let mut snapshot_bytes = serde_json::to_vec(&items).unwrap().len();
            if snapshot_bytes > MAX_SNAPSHOT_BYTES {
                return Err(queries::error(
                    ErrorCode::Busy,
                    "snapshot exceeds retention budget; use a narrower scope",
                ));
            }
            let now = (self.activity_now)();
            for item in state.activities.values().filter_map(|live| {
                let tool = live.at(now);
                matches_scope(
                    &state.models,
                    &request.scope,
                    &UiEvent::Execution(ExecutionEvent::ToolStarted { tool: tool.clone() }),
                )
                .then_some(SnapshotItem::ToolActivity(tool))
            }) {
                // Optional live display must not turn an otherwise valid snapshot into Busy.
                let bytes = serde_json::to_vec(&item).unwrap().len() + 1;
                if snapshot_bytes + bytes <= MAX_SNAPSHOT_BYTES {
                    snapshot_bytes += bytes;
                    items.push(item);
                }
            }
            for item in state.compactions.views().filter_map(|compaction| {
                let event =
                    UiEvent::Conversation(ConversationEvent::CompactionChanged(compaction.clone()));
                matches_scope(&state.models, &request.scope, &event)
                    .then_some(SnapshotItem::Compaction(compaction))
            }) {
                let bytes = serde_json::to_vec(&item).unwrap().len() + 1;
                if snapshot_bytes + bytes <= MAX_SNAPSHOT_BYTES {
                    snapshot_bytes += bytes;
                    items.push(item);
                }
            }
            let revision = Revision(cursor.sequence.get());
            let page = self
                .pager
                .page(id.as_str(), &items, &PageRequest::default(), revision)?;
            state.snapshots.push_back(Frozen {
                id: id.clone(),
                scope: request.scope.clone(),
                items,
                revision,
                high_water: cursor,
                created_at: tokio::time::Instant::now(),
            });
            while state.snapshots.len() > MAX_SNAPSHOTS {
                state.snapshots.pop_front();
            }
            (Some(id), Some(page))
        };
        let started = SubscriptionStarted {
            subscription_id: id,
            snapshot_id,
            high_water: if replayable {
                request.after.unwrap()
            } else {
                cursor
            },
            initial_page,
        };
        let (subscription, subscriber) = subscriptions::attach(started, request.scope.clone());
        if replayable {
            for entry in state
                .replay
                .iter()
                .filter(|entry| entry.cursor.sequence > request.after.unwrap().sequence)
            {
                if matches_scope(&state.models, &request.scope, &entry.event) {
                    subscription.queue.push(
                        EventEnvelope {
                            subscription_id: subscriber.id.clone(),
                            cursor: entry.cursor,
                            caused_by_request_id: None,
                            event: entry.event.clone(),
                        },
                        self.limits,
                    );
                }
            }
        }
        // A fallback snapshot explicitly replaces stale client state. Signal the
        // rejected cursor on a terminal stream; the caller must resubscribe.
        if let Some(after) = request.after.filter(|_| !replayable) {
            let terminal_cursor = state.next_cursor();
            subscription.queue.push(
                EventEnvelope {
                    subscription_id: subscriber.id.clone(),
                    cursor: terminal_cursor,
                    caused_by_request_id: None,
                    event: UiEvent::Projection(ProjectionEvent::ResyncRequired {
                        reason: if after.core_epoch != cursor.core_epoch {
                            ResyncReason::EpochChanged
                        } else {
                            ResyncReason::CursorTooOld
                        },
                    }),
                },
                self.limits,
            );
        } else {
            let wants_stats = subscriber.scope == SubscriptionScope::AllWithSystemStats;
            state.subscribers.push(subscriber);
            if wants_stats {
                self.system_stats_wake.notify_one();
            }
        }
        Ok(subscription)
    }
    pub fn snapshot_page(
        &self,
        snapshot: &SnapshotId,
        page: &PageRequest,
    ) -> Result<Page<SnapshotItem>, WorkbenchError> {
        Ok(self
            .read_snapshot(&ReadSnapshot {
                snapshot_id: snapshot.clone(),
                page: page.clone(),
            })?
            .page)
    }
    pub fn read_snapshot(&self, request: &ReadSnapshot) -> Result<SnapshotPage, WorkbenchError> {
        request.page.validate()?;
        let page = self.read_snapshot_page(request);
        self.models_changed();
        page
    }
    fn read_snapshot_page(&self, request: &ReadSnapshot) -> Result<SnapshotPage, WorkbenchError> {
        // Refreshing models here used to notice retention tombstones, but every
        // page only returns the frozen cut. Keep the usual path cheap; if a
        // tombstone does revoke a current model, refresh once through the
        // serialized update path so that removal and snapshot invalidation are
        // committed together.
        let tombstones = self
            .runtime
            .with_storage_reader(|db| db.tombstones())
            .map_err(queries::storage_error)?;

        let tombstoned_model = {
            let mut state = self.state.lock().unwrap();
            state.expire_snapshots();
            tombstones.as_ref().is_some_and(|tombstones| {
                state
                    .models
                    .threads
                    .keys()
                    .any(|id| tombstones.contains_thread(id))
                    || state
                        .models
                        .runs
                        .keys()
                        .any(|id| tombstones.contains_run(id))
            })
        };
        if tombstoned_model {
            let mut refresh = self.model_refresh.lock().unwrap();
            // A normal refresh may have removed the tombstoned item while this
            // page waited for serialization. Only revoke if it is still live.
            let still_tombstoned = {
                let state = self.state.lock().unwrap();
                tombstones.as_ref().is_some_and(|tombstones| {
                    state
                        .models
                        .threads
                        .keys()
                        .any(|id| tombstones.contains_thread(id))
                        || state
                            .models
                            .runs
                            .keys()
                            .any(|id| tombstones.contains_run(id))
                })
            };
            if still_tombstoned {
                self.refresh_models_serialized(&mut refresh, &[])?;
            }
        }

        let mut state = self.state.lock().unwrap();
        state.expire_snapshots();
        let snapshot = state
            .snapshots
            .iter()
            .find(|s| s.id == request.snapshot_id)
            .ok_or_else(|| {
                queries::error(
                    ErrorCode::ResyncRequired,
                    "snapshot expired or its epoch changed",
                )
            })?;
        let page = self
            .pager
            .page(
                snapshot.id.as_str(),
                &snapshot.items,
                &request.page,
                snapshot.revision,
            )
            .map_err(|e| {
                if e.code == ErrorCode::Conflict {
                    queries::error(
                        ErrorCode::ResyncRequired,
                        "snapshot cursor expired or belongs to another cut",
                    )
                } else {
                    e
                }
            })?;
        Ok(SnapshotPage {
            snapshot_id: snapshot.id.clone(),
            high_water: snapshot.high_water,
            page,
        })
    }
    /// The goodbye of a core that is stopping on purpose, for a subscription a
    /// connection still serves. The connection sends it *before* it closes (see
    /// `evorch-core::unix`): the notice made by dropping the projection comes too
    /// late, when the connection tasks are already gone.
    pub fn shutdown_notice(&self, id: &SubscriptionId) -> EventEnvelope {
        let mut state = self.state.lock().unwrap();
        let cursor = state.next_cursor();
        EventEnvelope {
            subscription_id: id.clone(),
            cursor,
            caused_by_request_id: None,
            event: UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
                reason: CloseReason::CoreShuttingDown,
            }),
        }
    }
    pub fn unsubscribe(&self, id: &SubscriptionId) {
        let mut state = self.state.lock().unwrap();
        if let Some(index) = state.subscribers.iter().position(|s| &s.id == id) {
            let s = state.subscribers.remove(index);
            if let Some(queue) = s.queue.upgrade() {
                let cursor = state.next_cursor();
                queue.push(
                    EventEnvelope {
                        subscription_id: s.id,
                        cursor,
                        caused_by_request_id: None,
                        event: UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
                            reason: CloseReason::Unsubscribed,
                        }),
                    },
                    self.limits,
                );
            }
        }
    }
}
impl Drop for Projection {
    fn drop(&mut self) {
        for task in self.tasks.get_mut().drain(..) {
            task.abort();
        }
        let state = self.state.get_mut().unwrap();
        let cursor = state.next_cursor();
        for subscriber in state.subscribers.drain(..) {
            if let Some(queue) = subscriber.queue.upgrade() {
                queue.push(
                    EventEnvelope {
                        subscription_id: subscriber.id,
                        cursor,
                        caused_by_request_id: None,
                        event: UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
                            reason: CloseReason::CoreShuttingDown,
                        }),
                    },
                    self.limits,
                );
            }
        }
    }
}

/// What decides whether a `ListRuns` cursor stays valid: the run without its display-only
/// parts, which change while a page is being read. The latest request's context and why a
/// wait is shown as it is move `revision`, and so reach the client as `RunChanged`, but they
/// do not reorder or add a run.
fn paging_shape(run: &RunSummary) -> RunSummary {
    RunSummary {
        context: None,
        waiting_kind: None,
        idle_compact_due_at: None,
        automatic_wake_failure: None,
        revision: Revision(0),
        ..run.clone()
    }
}

/// A run with an approval to decide waits on it, whatever else the runtime says it waits
/// for: the reason of a wait for the user does not apply while an approval is pending.
fn await_approval(run: &mut RunSummary) {
    run.phase = RunPhase::WaitingForApproval;
    run.waiting_kind = None;
}

fn area_owned() -> WorkbenchError {
    queries::error(
        ErrorCode::UnsupportedCapability,
        "this operation belongs to its area service",
    )
}

/// How an area service feeds events of its own namespace into the single
/// publication boundary of the projection: they get the next cursor, enter the
/// replay buffer and reach every subscriber like any other event. Obtain one
/// with [`Projection::source`]; it holds the projection weakly, so a source kept
/// by a service never keeps the projection alive.
///
/// An event that names no thread (everything an area adds, until a namespace
/// defines how its events map to threads) reaches `All`-scope subscribers only.
#[derive(Clone)]
pub struct ProjectionSource {
    projection: std::sync::Weak<Projection>,
    namespace: &'static str,
}

impl ProjectionSource {
    /// Join the existing coalesced model refresh without blocking the edit's reply.
    pub(crate) fn sidebar_summaries_changed(&self) {
        if let Some(projection) = self.projection.upgrade() {
            projection.models_wake.notify_one();
        }
    }
    /// Models for the runs already authorized by a detail read. No route is re-resolved.
    pub(crate) fn observed_models(
        &self,
        runs: impl Iterator<Item = RunId>,
    ) -> BTreeMap<RunId, String> {
        let Some(projection) = self.projection.upgrade() else {
            return BTreeMap::new();
        };
        let state = projection.state.lock().unwrap();
        runs.filter_map(|run| {
            let model = state.observed_models.get(run.as_str())?;
            Some((run, model.clone()))
        })
        .collect()
    }

    pub fn namespace(&self) -> &'static str {
        self.namespace
    }

    /// The projects the core lists (the project directory) with the names
    /// `list_projects` shows for them. `None` when the projection is gone.
    pub(crate) fn project_names(&self) -> Option<Vec<(workspace_state::ProjectId, String)>> {
        let projection = self.projection.upgrade()?;
        let state = projection.state.lock().unwrap();
        Some(
            state
                .projects
                .iter()
                .map(|(id, _)| {
                    (
                        workspace_state::ProjectId::new(id.as_str()),
                        queries::project_display_name(id.as_str(), &state.project_names),
                    )
                })
                .collect(),
        )
    }

    /// Publish `event`, which must belong to this source's namespace.
    ///
    /// # Errors
    /// `InvalidRequest` when the event fails its own validation or belongs to
    /// another namespace, `Draining` when the projection is gone.
    pub fn publish(&self, event: UiEvent) -> Result<(), WorkbenchError> {
        if event.namespace() != self.namespace {
            return Err(queries::error(
                ErrorCode::InvalidRequest,
                "event belongs to another namespace",
            ));
        }
        event.validate()?;
        let projection = self.projection.upgrade().ok_or_else(|| {
            queries::error(ErrorCode::Draining, "the projection is shutting down")
        })?;
        projection
            .state
            .lock()
            .unwrap()
            .publish(event, projection.limits);
        Ok(())
    }

    /// The handle the system stats sampler waits on: it is woken when a
    /// subscription of scope `all_with_system_stats` starts. A wake says
    /// nothing about how many subscribers exist; ask [`Self::system_stats_wanted`].
    pub(crate) fn system_stats_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.projection.upgrade()?.system_stats_wake))
    }

    /// Whether a subscription of scope `all_with_system_stats` is registered,
    /// its queue is alive and it has not ended. The subscription table is the
    /// only source: connections and the Web delivery flag never count.
    pub(crate) fn system_stats_wanted(&self) -> bool {
        self.projection
            .upgrade()
            .is_some_and(|projection| projection.state.lock().unwrap().wants_system_stats())
    }

    /// Publish one reading to the subscribers that asked for it, and report
    /// whether anyone was left to receive it. The demand is judged under the
    /// same lock as the publication, so a reading nobody can receive is
    /// dropped instead of entering the replay buffer.
    pub(crate) fn publish_system_stats(&self, stats: SystemStats) -> bool {
        let event = UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { stats });
        if event.validate().is_err() {
            return false;
        }
        let Some(projection) = self.projection.upgrade() else {
            return false;
        };
        let mut state = projection.state.lock().unwrap();
        if !state.wants_system_stats() {
            return false;
        }
        state.publish(event, projection.limits);
        true
    }

    /// Recollect models after a source has durably changed data represented by
    /// the projection. This uses the same serialized refresh path as runtime
    /// event notifications.
    pub(crate) fn refresh_models(&self) -> Result<(), WorkbenchError> {
        let projection = self.projection.upgrade().ok_or_else(|| {
            queries::error(ErrorCode::Draining, "the projection is shutting down")
        })?;
        projection.refresh_models()
    }
}

/// Every thread besides `thread_of` that shows the event's subject.
fn also_for(event: &UiEvent) -> &[ThreadId] {
    match event {
        UiEvent::Lanes(workbench_protocol::namespaces::LanesEvent::LaneChanged {
            also_for,
            ..
        }) => also_for,
        _ => &[],
    }
}

fn thread_of(event: &UiEvent) -> Option<&ThreadId> {
    match event {
        UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => Some(&thread.id),
        UiEvent::Execution(ExecutionEvent::ShellJobChanged { job }) => Some(&job.thread),
        UiEvent::Execution(ExecutionEvent::ShellJobOutput { thread, .. }) => Some(thread),
        UiEvent::Execution(ExecutionEvent::ToolStarted { tool }) => Some(&tool.thread),
        UiEvent::Execution(ExecutionEvent::ToolFinished { thread, .. }) => Some(thread),
        UiEvent::Execution(ExecutionEvent::RunChanged { run }) => Some(&run.thread),
        UiEvent::Execution(
            ExecutionEvent::ThreadExecutionChanged { thread, .. }
            | ExecutionEvent::CacheMissChanged { thread, .. }
            | ExecutionEvent::ConversationPlanChanged { thread, .. },
        ) => Some(thread),
        UiEvent::Lanes(workbench_protocol::namespaces::LanesEvent::LaneChanged {
            lane, ..
        }) => Some(lane.lead_thread_id.as_ref().unwrap_or(&lane.thread_id)),
        UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
            Some(&question.requester.thread)
        }
        UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) => Some(&approval.thread),
        UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt }) => {
            Some(&receipt.thread)
        }
        UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
            Some(&message.thread)
        }
        UiEvent::Conversation(ConversationEvent::ComposingChanged { thread, .. }) => Some(thread),
        UiEvent::Conversation(ConversationEvent::ReminderChanged { thread, .. }) => Some(thread),
        UiEvent::Conversation(ConversationEvent::HistoryInvalidated { thread }) => Some(thread),
        UiEvent::Conversation(ConversationEvent::CompactionChanged(compaction)) => {
            Some(&compaction.thread)
        }
        UiEvent::Conversation(ConversationEvent::SetupReviewReady { review }) => {
            Some(&review.thread)
        }
        _ => None,
    }
}
fn matches_scope(models: &Models, scope: &SubscriptionScope, event: &UiEvent) -> bool {
    if matches!(
        event,
        UiEvent::Diagnostics(DiagnosticsEvent::SystemStatsChanged { .. })
    ) {
        return matches!(scope, SubscriptionScope::AllWithSystemStats);
    }
    if event.ends_subscription()
        || matches!(
            event,
            UiEvent::Lifecycle(LifecycleEvent::CoreStatusChanged { .. })
        )
    {
        return true;
    }
    let routed = match event {
        UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
            match &question.target {
                QuestionTarget::Lead { lead_thread, .. } => Some(lead_thread),
                _ => None,
            }
        }
        _ => None,
    };
    let threads: Vec<&ThreadId> = [thread_of(event), routed]
        .into_iter()
        .flatten()
        .chain(also_for(event))
        .chain(match event {
            UiEvent::Lanes(workbench_protocol::namespaces::LanesEvent::LaneChanged {
                lane,
                ..
            }) => Some(&lane.thread_id),
            _ => None,
        })
        .collect();
    match scope {
        SubscriptionScope::Management => false,
        SubscriptionScope::All | SubscriptionScope::AllWithSystemStats => true,
        SubscriptionScope::Thread { thread } => threads.contains(&thread),
        SubscriptionScope::Project { project } => threads.into_iter().any(|t| {
            models
                .threads
                .get(t.as_str())
                .is_some_and(|t| &t.summary.project == project)
        }),
    }
}
/// The thread and project scopes that see `old` but not `new`, its value after
/// a reroute. A scope sees a question exactly when `matches_scope` routes
/// `QuestionChanged` to it: the requester's thread, a Lead target's thread, and
/// the project of either, so the difference of the two audiences is what
/// changes, not the kind of target. `All` always sees it and `Management`
/// never does, so neither can lose it.
fn question_scopes_lost(
    old_models: &Models,
    old: &QuestionView,
    new_models: &Models,
    new: &QuestionView,
) -> Vec<SubscriptionScope> {
    let old_event = UiEvent::Questions(QuestionsEvent::QuestionChanged {
        question: old.clone(),
    });
    let new_event = UiEvent::Questions(QuestionsEvent::QuestionChanged {
        question: new.clone(),
    });
    let mut candidates = Vec::new();
    let lead = match &old.target {
        QuestionTarget::Lead { lead_thread, .. } => Some(lead_thread),
        QuestionTarget::User => None,
    };
    for thread in std::iter::once(&old.requester.thread).chain(lead) {
        candidates.push(SubscriptionScope::Thread {
            thread: thread.clone(),
        });
        if let Some(known) = old_models.threads.get(thread.as_str()) {
            candidates.push(SubscriptionScope::Project {
                project: known.summary.project.clone(),
            });
        }
    }
    let mut lost = Vec::new();
    for scope in candidates {
        if !lost.contains(&scope)
            && matches_scope(old_models, &scope, &old_event)
            && !matches_scope(new_models, &scope, &new_event)
        {
            lost.push(scope);
        }
    }
    lost
}
fn run_in_scope(models: &Models, scope: &SubscriptionScope, run: &RunSummary) -> bool {
    matches_scope(
        models,
        scope,
        &UiEvent::Execution(ExecutionEvent::RunChanged { run: run.clone() }),
    )
}

fn snapshot_items(models: &Models, scope: &SubscriptionScope) -> Vec<SnapshotItem> {
    let mut items = vec![SnapshotItem::CoreStatus(models.status())];
    items.extend(
        models
            .projects
            .values()
            .filter(|p| match scope {
                SubscriptionScope::Management => false,
                SubscriptionScope::All | SubscriptionScope::AllWithSystemStats => true,
                SubscriptionScope::Project { project } => &p.id == project,
                SubscriptionScope::Thread { thread } => models
                    .threads
                    .get(thread.as_str())
                    .is_some_and(|t| t.summary.project == p.id),
            })
            .cloned()
            .map(SnapshotItem::Project),
    );
    items.extend(
        models
            .threads
            .values()
            .filter(|t| {
                matches_scope(
                    models,
                    scope,
                    &UiEvent::Workspace(WorkspaceEvent::ThreadChanged {
                        thread: t.summary.clone(),
                    }),
                )
            })
            .map(|t| SnapshotItem::Thread(t.summary.clone())),
    );
    items.extend(
        models
            .runs
            .values()
            .filter(|r| run_in_scope(models, scope, r))
            .cloned()
            .map(SnapshotItem::Run),
    );
    items.extend(
        models
            .questions
            .values()
            .filter(|q| {
                q.is_pending()
                    && matches_scope(
                        models,
                        scope,
                        &UiEvent::Questions(QuestionsEvent::QuestionChanged {
                            question: (*q).clone(),
                        }),
                    )
            })
            .cloned()
            .map(SnapshotItem::Question),
    );
    items.extend(
        models
            .approvals
            .values()
            .filter(|a| {
                a.state == ApprovalState::Pending
                    && matches_scope(
                        models,
                        scope,
                        &UiEvent::Approvals(ApprovalsEvent::ApprovalChanged {
                            approval: (*a).clone(),
                        }),
                    )
            })
            .cloned()
            .map(SnapshotItem::Approval),
    );
    items
}

#[cfg(test)]
#[path = "projection_tests.rs"]
mod tests;
