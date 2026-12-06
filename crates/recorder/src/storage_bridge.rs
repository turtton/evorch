//! Event persistence and downsampled usage delivery.

use std::{future::Future, sync::Arc, task::Poll, time::Duration};

use event_bus::{
    DiagnosticSeverity, Event, EventBus, EventKind, FaultEvent, LifecycleEvent, MessageEvent,
    RecvError, ToolEvent, UsageAggregator,
};
use storage::{LimitKind, StorageError, StorageHandle};

mod cache_reuse;
mod drain;
mod halt;
mod lifecycle;
mod monitor;
mod queue;
mod usage_ledger;
pub use drain::{DrainReport, OversizeSample, SecretRejectionSample};
pub use lifecycle::OwnedStorageBridge;
pub use monitor::{StorageBridgeMonitor, StorageBridgeSnapshot};
use queue::{EventQueue, MONITOR_INTERVAL, QueuedEvent, WRITE_QUEUE_CAPACITY};

/// Controls durable diagnostic rows; live diagnostics continue on the event bus.
/// Sandbox escalation review audit records are always persisted, including `Off`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiagnosticPersistence {
    Off,
    #[default]
    Warnings,
    All,
}

#[derive(Clone, Copy)]
struct PersistencePolicy {
    diagnostics: DiagnosticPersistence,
    metrics_enabled: bool,
}

impl Default for PersistencePolicy {
    fn default() -> Self {
        Self {
            diagnostics: DiagnosticPersistence::default(),
            metrics_enabled: true,
        }
    }
}

impl PersistencePolicy {
    fn skip(self, event: &Event, monitor: &StorageBridgeMonitor) -> bool {
        match &event.kind {
            EventKind::Compaction(
                event_bus::CompactionEvent::Progress { .. }
                | event_bus::CompactionEvent::Aborted { .. },
            ) => true,
            EventKind::Diagnostic(event)
                if !event.is_escalation_audit()
                    && (self.diagnostics == DiagnosticPersistence::Off
                        || (self.diagnostics == DiagnosticPersistence::Warnings
                            && event.severity == DiagnosticSeverity::Info
                            && !event.is_user_image_delivery())) =>
            {
                monitor.skipped_diagnostic();
                true
            }
            EventKind::Usage(_) if !self.metrics_enabled => true,
            // Live shell output is display-only; the job's output artifact is
            // the durable record.
            EventKind::Tool(ToolEvent::ShellJobOutput { .. }) => true,
            // The response text is durable as MessageCompleted, which carries
            // the full accepted text; replay never needs the streamed fragments.
            EventKind::Message(MessageEvent::MessageDelta { .. }) => {
                monitor.skipped_message_delta();
                true
            }
            // The accepted, displayable reasoning is durable as ReasoningCompleted. The
            // streamed fragments feed only the live display; a reasoning that never completed
            // is not replayed from storage.
            EventKind::Message(MessageEvent::ReasoningDelta { .. }) => {
                monitor.skipped_reasoning_delta();
                true
            }
            // Progress ticks are live display only; the run's state transitions
            // and ledger rows are the durable record.
            EventKind::Lifecycle(LifecycleEvent::RunProgress { .. }) => {
                monitor.skipped_run_progress();
                true
            }
            // Each process reads its own configuration: a change of the global auto fix switch
            // concerns this process's displays only. Storing it would hand it, through the
            // event log, to the shared feed of every other process.
            EventKind::PullRequest(event_bus::PullRequestEvent::AutoFixChanged {
                reason: event_bus::PullRequestAutoFixChange::Settings,
                ..
            }) => true,
            // The plan transaction stored this event in the same commit as the projection it
            // describes. Storing it again here would duplicate the row; the bus carries it only
            // as a post-commit notification.
            EventKind::ConversationPlan(_) | EventKind::ReminderChanged { .. } => true,
            // The bus already logs each lag episode and live subscribers still
            // see the fault. Persisting it let a saturated subscriber write one
            // row per episode, and nothing reads those rows back.
            EventKind::Fault(FaultEvent::SubscriberLagged { skipped, .. }) => {
                monitor.skipped_subscriber_lag(*skipped);
                true
            }
            // Tool calls still being composed are display-only; the accepted
            // response and ToolStarted/ToolCompleted are the durable record.
            EventKind::Message(
                MessageEvent::ToolCallDelta { .. } | MessageEvent::StreamRetried { .. },
            ) => true,
            _ => false,
        }
    }
}

/// Routes bus events to the storage writer.
pub struct StorageBridge {
    storage: StorageHandle,
    session_id: String,
    usage: UsageAggregator,
    usage_dirty: bool,
    policy: PersistencePolicy,
    monitor: StorageBridgeMonitor,
    redactor: secret_guard::SecretRedactor,
    ledger: Option<usage_ledger::UsageRecorder>,
    halt: halt::HaltRecorder,
    #[cfg(test)]
    automatic_flush_enabled: bool,
}

enum AppendFailure {
    NonAuditOversize(OversizeSample),
    NonAuditSecret(SecretRejectionSample),
    Fatal(StorageError),
}

impl StorageBridge {
    /// `session_id` is the stream the events are persisted under. GUI processes
    /// sharing one database use a distinct id each so a follower can recognise
    /// and skip its own rows.
    pub fn new(storage: StorageHandle, session_id: impl Into<String>) -> Self {
        Self {
            storage,
            session_id: session_id.into(),
            usage: UsageAggregator::new(),
            usage_dirty: false,
            policy: PersistencePolicy::default(),
            monitor: StorageBridgeMonitor::default(),
            redactor: secret_guard::SecretRedactor::from_env(),
            ledger: None,
            halt: halt::HaltRecorder::default(),
            #[cfg(test)]
            automatic_flush_enabled: true,
        }
    }

    pub fn with_diagnostic_persistence(mut self, policy: DiagnosticPersistence) -> Self {
        self.policy.diagnostics = policy;
        self
    }

    pub fn with_metrics_enabled(mut self, enabled: bool) -> Self {
        self.policy.metrics_enabled = enabled;
        if !enabled {
            self.usage = UsageAggregator::new();
            self.usage_dirty = false;
            self.ledger = None;
        }
        self
    }

    /// Record one usage ledger row per provider attempt, priced from `pricing`.
    /// Has no effect while metrics are disabled.
    pub fn with_usage_ledger(mut self, pricing: crate::pricing::SharedUsagePricing) -> Self {
        self.ledger = self
            .policy
            .metrics_enabled
            .then(|| usage_ledger::UsageRecorder::new(pricing));
        self
    }

    /// Spool a `StorageWriterHalted` fault into `dir` (the self-improvement crash
    /// spool) when writes stop, since storage itself cannot record it.
    pub fn with_fault_spool(mut self, dir: std::path::PathBuf) -> Self {
        self.halt = halt::HaltRecorder::spooling_to(dir);
        self
    }

    /// Retain this handle before passing the bridge to [`run`].
    pub fn monitor(&self) -> StorageBridgeMonitor {
        self.monitor.clone()
    }

    pub fn handle_event(&mut self, event: &Event) -> Result<(), StorageError> {
        self.handle_event_checked(event)
            .map_err(|failure| match failure {
                AppendFailure::NonAuditOversize(sample) => sample.storage_error(),
                AppendFailure::NonAuditSecret(sample) => sample.storage_error(),
                AppendFailure::Fatal(error) => error,
            })
    }

    fn handle_event_checked(&mut self, event: &Event) -> Result<(), AppendFailure> {
        if self.policy.skip(event, &self.monitor) {
            return Ok(());
        }
        let max_bytes = usize::try_from(self.storage.max_event_bytes()).unwrap_or(usize::MAX);
        if let Some(parts) = queue::split_oversize(event, max_bytes, &self.redactor) {
            for part in parts {
                self.persist_event(&part)?;
            }
            return Ok(());
        }
        self.persist_event(event)
    }

    fn persist_event(&mut self, event: &Event) -> Result<(), AppendFailure> {
        if let EventKind::Usage(usage) = &event.kind {
            self.usage.record(usage, &event.meta);
            self.usage_dirty = true;
            return Ok(());
        }
        // Order matters: observe the event, wait for the ledger's write acknowledgement, and
        // only then decide whether the raw row adds anything. The ledger keeps the first record
        // of a request ID, so only an acknowledgement that this record was inserted counts; a
        // failed write or an ignored duplicate leaves the raw row as the only record.
        let mut ledger_row_stored = false;
        if let Some(record) = self
            .ledger
            .as_mut()
            .and_then(|ledger| ledger.observe(event))
        {
            match self.storage.record_usage_requests(vec![record]) {
                Ok(1) => ledger_row_stored = true,
                Ok(_) => self.monitor.warn(
                    "usage ledger already holds another record for this request ID; keeping the event row",
                ),
                Err(error) => self
                    .monitor
                    .warn(&format!("failed to record usage ledger row: {error}")),
            }
        }
        if usage_ledger::ledger_covers(event, self.ledger.is_some(), ledger_row_stored) {
            self.monitor.skipped_ledger_covered();
            return Ok(());
        }
        // An ordinary cache comparison is a pure function of the event and has no ledger
        // counterpart to wait for, so it is judged here, after the ledger's observation, like
        // the rows above.
        if cache_reuse::is_ordinary_comparison(event) {
            self.monitor.skipped_ordinary_cache_reuse();
            return Ok(());
        }
        let result = self.storage.append_stream_event(&self.session_id, event);
        match &result {
            Ok(()) => {
                self.monitor.persisted();
                self.halt.resumed();
            }
            // The run or thread was deleted by retention: refusing is the
            // expected answer, not a failure, and retrying cannot succeed.
            Err(StorageError::Tombstoned { .. }) => {
                self.monitor.skipped_tombstoned();
                return Ok(());
            }
            Err(error) => {
                self.monitor.failed();
                self.halt.failed(error);
            }
        }
        result.map_err(|error| {
            let audit = matches!(&event.kind, EventKind::Diagnostic(d) if d.is_escalation_audit());
            match error {
                StorageError::LimitExceeded {
                    limit: LimitKind::EventSize,
                    actual,
                    max,
                } => {
                    let sample = OversizeSample::new(event, actual, max);
                    self.monitor.warn(&format!(
                        "stream event rejected by EventSize: kind={} subkind={} run_id={:?} actual={} max={}",
                        sample.kind, sample.subkind, sample.run_id, sample.actual, sample.max
                    ));
                    if audit {
                        AppendFailure::Fatal(error)
                    } else {
                        AppendFailure::NonAuditOversize(sample)
                    }
                }
                StorageError::SecretDetected {
                    entity: "event",
                    field,
                    rule,
                } => {
                    let sample = SecretRejectionSample::new(&event.kind, field, rule);
                    self.monitor.warn(&sample.bridge_warning());
                    if audit {
                        AppendFailure::Fatal(error)
                    } else {
                        AppendFailure::NonAuditSecret(sample)
                    }
                }
                _ => {
                    self.monitor.warn(&format!("failed to persist event: {error}"));
                    AppendFailure::Fatal(error)
                }
            }
        })
    }

    pub fn flush_usage(&mut self) {
        if let Err(error) = self.flush_usage_checked() {
            self.monitor
                .warn(&format!("failed to flush usage metrics: {error}"));
        }
    }

    fn flush_usage_checked(&mut self) -> Result<(), StorageError> {
        if !self.usage_dirty {
            return Ok(());
        }
        self.usage_dirty = false;
        self.usage.flush_into(&self.storage);
        self.storage.flush_usage_now()
    }
}

type FlushReply = std::sync::mpsc::Sender<DrainReport>;

enum WriteRequest {
    Event(QueuedEvent),
    FlushUsage,
    Barrier(FlushReply),
}

// A transient stack value from select, never retained in a collection. Boxing
// would add an allocation to every token before the bounded queue takes it.
#[allow(clippy::large_enum_variant)]
enum BridgeInput {
    Event(Result<Event, RecvError>),
    UsageTick,
    MonitorTick,
    Drained,
    Shutdown,
    Flush(FlushReply),
}

/// Persists events without blocking the caller's runtime, flushing on ticks and shutdown.
///
/// Streamed answer text, streamed reasoning, run progress and lag faults are not stored (see
/// [`StorageBridgeSnapshot`]); the accepted `MessageCompleted` and `ReasoningCompleted` are the
/// durable record. The original event bus remains untouched.
/// `flush_every` must be nonzero. Dropping the last producer drains the bridge.
pub async fn run(bus: Arc<EventBus>, bridge: StorageBridge, flush_every: Duration) {
    run_until_shutdown(bus, bridge, flush_every, std::future::pending()).await;
}

/// Stop accepting new events when `shutdown` resolves, then persist the already
/// accepted queue and a finite snapshot of the bus backlog before returning.
/// Events arriving after that snapshot are left to live bus subscribers and are
/// not persisted by this bridge. Continuous producers cannot extend the drain.
pub async fn run_until_shutdown(
    bus: Arc<EventBus>,
    bridge: StorageBridge,
    flush_every: Duration,
    shutdown: impl Future<Output = ()>,
) {
    let subscriber = bus.subscribe_for_storage();
    let bus_lifetime = Arc::downgrade(&bus);
    drop(bus);
    let (_flush_sender, flush_requests) = tokio::sync::mpsc::unbounded_channel();
    // The unchecked entry point keeps its warnings as the only report.
    let _ = run_subscribed(
        subscriber,
        bus_lifetime,
        bridge,
        flush_every,
        shutdown,
        flush_requests,
    )
    .await;
}

async fn run_subscribed(
    mut subscriber: event_bus::EventReceiver,
    bus_lifetime: std::sync::Weak<EventBus>,
    mut bridge: StorageBridge,
    flush_every: Duration,
    shutdown: impl Future<Output = ()>,
    mut flush_requests: tokio::sync::mpsc::UnboundedReceiver<FlushReply>,
) -> DrainReport {
    #[cfg(test)]
    let automatic_flush_enabled = bridge.automatic_flush_enabled;
    #[cfg(not(test))]
    let automatic_flush_enabled = true;
    tokio::pin!(shutdown);
    let (requests, mut pending) = tokio::sync::mpsc::channel(WRITE_QUEUE_CAPACITY);
    let monitor = bridge.monitor();
    let mut queue = EventQueue::new(
        requests,
        monitor.clone(),
        bridge.policy,
        bridge.storage.max_event_bytes(),
    );
    let persistence = bus_lifetime
        .upgrade()
        .map(|bus| bus.persistence_notifications());
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    // A single blocking worker keeps SQLite off the async runtime. Queue permits
    // remain held until persistence completes, including during cancellation.
    let writer = tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || {
            let mut report = DrainReport::default();
            while let Some(request) = pending.blocking_recv() {
                match request {
                    WriteRequest::Event(queued) => {
                        tracing::trace!(target: "restart_drain", phase = "persist_begin", monotonic_ns = queued.event.meta.monotonic.as_nanos() as u64);
                        let monotonic_ns = queued.event.meta.monotonic.as_nanos() as u64;
                        let result = bridge.handle_event_checked(&queued.event);
                        if let Some(observer) = &persistence {
                            observer.notify(
                                &queued.event,
                                if result.is_ok() {
                                    event_bus::PersistenceStage::Committed
                                } else {
                                    event_bus::PersistenceStage::Failed
                                },
                            );
                        }
                        drop(queued);
                        tracing::trace!(target: "restart_drain", phase = "persist_end", monotonic_ns, pending = bridge.monitor.snapshot().pending_events);
                        match result {
                            Ok(()) => {}
                            Err(AppendFailure::NonAuditOversize(sample)) => {
                                report.record_oversize(sample);
                            }
                            Err(AppendFailure::NonAuditSecret(sample)) => {
                                report.record_secret(sample);
                            }
                            Err(AppendFailure::Fatal(error)) => {
                                report.record_fatal(error.to_string());
                            }
                        }
                    }
                    WriteRequest::FlushUsage => {
                        if let Err(error) = bridge.flush_usage_checked() {
                            report.record_fatal(error.to_string());
                            bridge
                                .monitor
                                .warn(&format!("failed to flush usage metrics: {error}"));
                        }
                    }
                    WriteRequest::Barrier(reply) => {
                        if let Err(error) = bridge.flush_usage_checked() {
                            report.record_fatal(error.to_string());
                        }
                        // This FIFO barrier runs only after preceding appends
                        // return from SQLite.
                        tracing::debug!(target: "restart_drain", phase = "flush_reply", ok = report.is_clean());
                        let _ = reply.send(std::mem::take(&mut report));
                    }
                }
            }
            // What failed after the last barrier (a barrier reports and clears
            // its own interval), and the final usage flush, are the stop's.
            tracing::debug!(target: "restart_drain", phase = "final_flush_begin");
            if let Err(error) = bridge.flush_usage_checked() {
                bridge
                    .monitor
                    .warn(&format!("failed to flush usage metrics: {error}"));
                report.record_fatal(error.to_string());
            }
            tracing::debug!(target: "restart_drain", phase = "final_flush_end", ok = report.is_clean());
            report
        })
    });
    let mut ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + flush_every, flush_every);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut monitor_ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + MONITOR_INTERVAL,
        MONITOR_INTERVAL,
    );
    monitor_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut draining = false;
    let mut stop_failure: Option<&'static str> = None;
    loop {
        let received = if draining {
            // EventReceiver owns a Sender: poll buffered events without waiting
            // on the receiver's own sender after the final producer is gone.
            std::future::poll_fn(|cx| {
                let receive = subscriber.recv();
                tokio::pin!(receive);
                Poll::Ready(match receive.poll(cx) {
                    Poll::Ready(result) => BridgeInput::Event(result),
                    Poll::Pending => BridgeInput::Drained,
                })
            })
            .await
        } else {
            tokio::select! {
                biased;
                _ = &mut shutdown => BridgeInput::Shutdown,
                Some(reply) = flush_requests.recv() => BridgeInput::Flush(reply),
                _ = ticker.tick(), if automatic_flush_enabled => BridgeInput::UsageTick,
                _ = monitor_ticker.tick(), if automatic_flush_enabled => BridgeInput::MonitorTick,
                result = subscriber.recv() => BridgeInput::Event(result),
            }
        };
        let result = match received {
            BridgeInput::Flush(reply) => {
                for event in subscriber.drain_pending_snapshot() {
                    if queue.push(event).await.is_err() {
                        break;
                    }
                }
                queue.barrier(reply).await
            }
            BridgeInput::Shutdown => {
                tracing::debug!(target: "restart_drain", phase = "subscriber_drain_begin");
                // Capture before awaiting any writes: later emissions cannot
                // keep an application close waiting forever on live producers.
                for event in subscriber.drain_pending_snapshot() {
                    if queue.push(event).await.is_err() {
                        stop_failure.get_or_insert(
                            "the write queue closed before the final snapshot was accepted",
                        );
                        break;
                    }
                }
                break;
            }
            BridgeInput::Event(Ok(event)) => queue.push(event).await,
            BridgeInput::Event(Err(RecvError::Lagged(skipped))) => {
                monitor.warn(&format!("storage bridge lagged; {skipped} events skipped"));
                Ok(())
            }
            BridgeInput::Event(Err(RecvError::Closed)) | BridgeInput::Drained => break,
            BridgeInput::UsageTick => {
                draining = bus_lifetime.strong_count() == 0;
                queue.flush_usage().await
            }
            BridgeInput::MonitorTick => {
                draining = bus_lifetime.strong_count() == 0;
                monitor.warn_if_backlogged();
                Ok(())
            }
        };
        if result.is_err() {
            stop_failure.get_or_insert("the write queue closed while events were accepted");
            break;
        }
    }
    tracing::debug!(target: "restart_drain", phase = "queue_drain_begin");
    tracing::debug!(target: "restart_drain", phase = "queue_drain_end");
    drop(queue);
    let mut report = match writer.await {
        Ok(report) => report,
        Err(error) => {
            monitor.warn(&format!("storage bridge worker failed: {error}"));
            let mut report = DrainReport::default();
            report.record_fatal(format!("the storage bridge writer failed to join: {error}"));
            report
        }
    };
    if let Some(failure) = stop_failure {
        report.record_fatal(failure.to_owned());
    }
    tracing::debug!(target: "restart_drain", phase = "bridge_worker_joined", ok = report.is_clean());
    report
}

/// Subscribe synchronously so events emitted immediately after starting a test
/// cannot be lost while the spawned task is waiting to be scheduled.
#[cfg(test)]
fn spawn_test_bridge(
    bus: &Arc<EventBus>,
    bridge: StorageBridge,
    flush_every: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_test_bridge_until_shutdown(bus, bridge, flush_every, std::future::pending())
}

#[cfg(test)]
fn spawn_test_bridge_until_shutdown(
    bus: &Arc<EventBus>,
    bridge: StorageBridge,
    flush_every: Duration,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let subscriber = bus.subscribe_for_storage();
    let lifetime = Arc::downgrade(bus);
    let (flush_sender, flush_requests) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _flush_sender = flush_sender;
        let _ = run_subscribed(
            subscriber,
            lifetime,
            bridge,
            flush_every,
            shutdown,
            flush_requests,
        )
        .await;
    })
}

#[cfg(test)]
#[path = "storage_bridge/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "storage_bridge/limit_tests.rs"]
mod limit_tests;

#[cfg(test)]
#[path = "storage_bridge/live_only_tests.rs"]
mod live_only_tests;

#[cfg(test)]
#[path = "storage_bridge/usage_ledger_tests.rs"]
mod usage_ledger_tests;

#[cfg(test)]
#[path = "storage_bridge/cache_reuse_tests.rs"]
mod cache_reuse_tests;
