//! In-memory diagnostics; observing the writer never adds storage traffic.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
struct State {
    pending_events: usize,
    pending_bytes: usize,
    oldest: BTreeMap<u64, Instant>,
    next_id: u64,
    last_warning: Option<Instant>,
    #[cfg(test)]
    emitted_warnings: Vec<String>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    peak_pending_events: AtomicUsize,
    peak_pending_bytes: AtomicUsize,
    persisted_events: AtomicU64,
    skipped_diagnostics: AtomicU64,
    skipped_message_deltas: AtomicU64,
    skipped_reasoning_deltas: AtomicU64,
    skipped_run_progress: AtomicU64,
    skipped_subscriber_lags: AtomicU64,
    skipped_ledger_covered: AtomicU64,
    skipped_ordinary_cache_reuses: AtomicU64,
    skipped_tombstoned: AtomicU64,
    lagged_events: AtomicU64,
    failed_events: AtomicU64,
    #[cfg(test)]
    changes: TestChanges,
}

#[cfg(test)]
struct TestChanges(tokio::sync::watch::Sender<()>);

#[cfg(test)]
impl Default for TestChanges {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(()).0)
    }
}

/// Memory-only health counters for one storage bridge.
#[derive(Clone, Default)]
pub struct StorageBridgeMonitor(Arc<Inner>);

/// A point-in-time view of the queue and the write counters.
#[derive(Debug, Default, Clone)]
pub struct StorageBridgeSnapshot {
    /// Events accepted but not yet completed.
    pub pending_events: usize,
    /// Sum of the pending events' serialized sizes.
    /// One event exceeding the byte budget is admitted exclusively and then
    /// checked against the storage event-size limit.
    pub pending_bytes: usize,
    pub peak_pending_events: usize,
    pub peak_pending_bytes: usize,
    pub oldest_pending_age: Duration,
    /// Successfully persisted rows, excluding usage buckets and skipped events.
    pub persisted_events: u64,
    pub skipped_diagnostics: u64,
    /// `MessageDelta` events left to the durable `MessageCompleted` text.
    pub skipped_message_deltas: u64,
    /// `ReasoningDelta` events, which are live display only: the durable reasoning is
    /// `ReasoningCompleted`.
    pub skipped_reasoning_deltas: u64,
    /// `RunProgress` events, which are live display only.
    pub skipped_run_progress: u64,
    /// `SubscriberLagged` faults. The bus still logs each episode; only the
    /// durable row is dropped.
    pub skipped_subscriber_lags: u64,
    /// `FirstTokenObserved` and ordinary `RequestCompleted` events whose values the usage
    /// ledger already holds. Live subscribers still see them; only the durable row is dropped.
    pub skipped_ledger_covered: u64,
    /// `CacheReuseObserved` events that are an ordinary comparison (compared, stable input, no
    /// boundary, expiry or retention drop). Live subscribers still see them; only the durable
    /// row is dropped. Every other cache observation is stored.
    pub skipped_ordinary_cache_reuses: u64,
    /// Events refused because their run or thread was deleted by retention.
    /// They are neither retried nor counted in `failed_events`.
    pub skipped_tombstoned: u64,
    /// Events the lagged subscribers reported as dropped, summed over the
    /// skipped `SubscriberLagged` faults.
    pub lagged_events: u64,
    /// Failed storage requests, including stale-generation rejection.
    pub failed_events: u64,
}

impl StorageBridgeMonitor {
    /// Only tests subscribe to these changes; production adds no notification
    /// work or synchronization to the persistence path.
    #[cfg(test)]
    pub(super) async fn wait_for(&self, ready: impl Fn(&StorageBridgeSnapshot) -> bool) {
        let mut changes = self.0.changes.0.subscribe();
        loop {
            if ready(&self.snapshot()) {
                return;
            }
            changes.changed().await.unwrap();
        }
    }

    #[cfg(test)]
    pub(super) fn wait_for_blocking(&self, ready: impl Fn(&StorageBridgeSnapshot) -> bool) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(self.wait_for(ready));
    }

    pub fn snapshot(&self) -> StorageBridgeSnapshot {
        let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        StorageBridgeSnapshot {
            pending_events: state.pending_events,
            pending_bytes: state.pending_bytes,
            peak_pending_events: self.0.peak_pending_events.load(Ordering::Relaxed),
            peak_pending_bytes: self.0.peak_pending_bytes.load(Ordering::Relaxed),
            oldest_pending_age: state
                .oldest
                .first_key_value()
                .map_or(Duration::ZERO, |(_, age)| age.elapsed()),
            persisted_events: self.0.persisted_events.load(Ordering::Relaxed),
            skipped_diagnostics: self.0.skipped_diagnostics.load(Ordering::Relaxed),
            skipped_message_deltas: self.0.skipped_message_deltas.load(Ordering::Relaxed),
            skipped_reasoning_deltas: self.0.skipped_reasoning_deltas.load(Ordering::Relaxed),
            skipped_run_progress: self.0.skipped_run_progress.load(Ordering::Relaxed),
            skipped_subscriber_lags: self.0.skipped_subscriber_lags.load(Ordering::Relaxed),
            skipped_ledger_covered: self.0.skipped_ledger_covered.load(Ordering::Relaxed),
            skipped_ordinary_cache_reuses: self
                .0
                .skipped_ordinary_cache_reuses
                .load(Ordering::Relaxed),
            skipped_tombstoned: self.0.skipped_tombstoned.load(Ordering::Relaxed),
            lagged_events: self.0.lagged_events.load(Ordering::Relaxed),
            failed_events: self.0.failed_events.load(Ordering::Relaxed),
        }
    }

    pub(super) fn persisted(&self) {
        self.0.persisted_events.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.0.changes.0.send_replace(());
    }

    pub(super) fn failed(&self) {
        self.0.failed_events.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.0.changes.0.send_replace(());
    }

    pub(super) fn skipped_diagnostic(&self) {
        self.0.skipped_diagnostics.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn skipped_message_delta(&self) {
        self.0
            .skipped_message_deltas
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn skipped_reasoning_delta(&self) {
        self.0
            .skipped_reasoning_deltas
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn skipped_run_progress(&self) {
        self.0.skipped_run_progress.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn skipped_tombstoned(&self) {
        self.0.skipped_tombstoned.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn skipped_subscriber_lag(&self, skipped: u64) {
        self.0
            .skipped_subscriber_lags
            .fetch_add(1, Ordering::Relaxed);
        self.0.lagged_events.fetch_add(skipped, Ordering::Relaxed);
    }

    pub(super) fn skipped_ledger_covered(&self) {
        self.0
            .skipped_ledger_covered
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn skipped_ordinary_cache_reuse(&self) {
        self.0
            .skipped_ordinary_cache_reuses
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn register(&self, bytes: usize) -> PendingRegistration {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.next_id;
        state.next_id += 1;
        state.oldest.insert(id, Instant::now());
        state.pending_events += 1;
        state.pending_bytes += bytes;
        self.0
            .peak_pending_events
            .fetch_max(state.pending_events, Ordering::Relaxed);
        self.0
            .peak_pending_bytes
            .fetch_max(state.pending_bytes, Ordering::Relaxed);
        #[cfg(test)]
        self.0.changes.0.send_replace(());
        PendingRegistration {
            monitor: self.clone(),
            id,
            count: 1,
            bytes,
        }
    }

    pub(super) fn warn_if_backlogged(&self) {
        let snapshot = self.snapshot();
        if snapshot.oldest_pending_age >= Duration::from_secs(5) {
            self.warn(&format!(
                "storage backlog: {} events / {} bytes; oldest pending {:.1}s",
                snapshot.pending_events,
                snapshot.pending_bytes,
                snapshot.oldest_pending_age.as_secs_f64(),
            ));
        }
    }

    // Bypass tracing/EventBus so a failed persistence path cannot persist its own
    // warnings. All bridge warnings share a one-minute rate limit.
    /// Warnings that passed the rate limit, in emission order.
    #[cfg(test)]
    pub(super) fn emitted_warnings(&self) -> Vec<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .emitted_warnings
            .clone()
    }

    pub(super) fn warn(&self, message: &str) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .last_warning
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        state.last_warning = Some(Instant::now());
        #[cfg(test)]
        state.emitted_warnings.push(message.to_owned());
        drop(state);
        use std::io::Write;
        // A closed stderr pipe must not terminate the persistence worker.
        let _ = writeln!(std::io::stderr().lock(), "evorch: {message}");
    }
}

pub(super) struct PendingRegistration {
    monitor: StorageBridgeMonitor,
    id: u64,
    count: usize,
    bytes: usize,
}

impl Drop for PendingRegistration {
    fn drop(&mut self) {
        if self.count == 0 {
            return;
        }
        let mut state = self
            .monitor
            .0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.oldest.remove(&self.id);
        state.pending_events -= self.count;
        state.pending_bytes -= self.bytes;
        #[cfg(test)]
        self.monitor.0.changes.0.send_replace(());
    }
}
