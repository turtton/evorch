//! Observation seam for the clean stop storage drain: the `restart_drain` tracing
//! that the recorder already emits in the product, read by a global subscriber that
//! only the dedicated worker subprocess installs. Channels control progress.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use storage::recovery::restart::RestartPhase;
use tokio::sync::{Notify, oneshot};
use tracing_subscriber::{Layer, layer::SubscriberExt};

/// The restart row as a separate connection reads it inside the
/// `subscriber_join_end` event, so before the drain returns to the owner that
/// seals or invalidates.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct JoinSnapshot {
    pub(super) phase: RestartPhase,
    pub(super) seal_revision: Option<u64>,
    pub(super) seal_digest: Option<String>,
}

struct Probe {
    database: PathBuf,
    restart_id: String,
}

impl Probe {
    fn read(&self) -> Result<JoinSnapshot, String> {
        let row = storage::Database::open_read_only(&self.database)
            .and_then(|db| db.restart_headers())
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|row| row.restart_id == self.restart_id)
            .ok_or("no restart row at the subscriber join")?;
        let authority = row.authority.ok_or("restart row without authority")?;
        Ok(JoinSnapshot {
            phase: row.phase,
            seal_revision: authority.seal_revision,
            seal_digest: authority.seal_digest,
        })
    }
}

#[derive(Default)]
struct Fields {
    phase: String,
    pending: usize,
    capacity: usize,
    monotonic_ns: u64,
}

impl tracing::field::Visit for Fields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "phase" {
            self.phase = value.into();
        }
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        match field.name() {
            "pending" => self.pending = value as usize,
            "capacity" => self.capacity = value as usize,
            "monotonic_ns" => self.monotonic_ns = value,
            _ => (),
        }
    }
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

struct Block {
    phase: &'static str,
    monotonic_ns: Option<u64>,
    entered: oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[derive(Default)]
pub(super) struct State {
    events: Vec<String>,
    pub(super) pending: usize,
    pub(super) capacity: usize,
    blocks: Vec<Block>,
    panic_on: Option<&'static str>,
    joins: Vec<Result<JoinSnapshot, String>>,
}

impl State {
    pub(super) fn saw(&self, phase: &str) -> bool {
        self.events.iter().any(|seen| seen == phase)
    }
}

#[derive(Default)]
pub(super) struct Trace {
    state: Mutex<State>,
    changed: Notify,
    probe: OnceLock<Probe>,
}

impl Trace {
    /// Name the row that `subscriber_join_end` reads. A join seen before this
    /// call is recorded as a failure.
    pub(super) fn probe(&self, database: &Path, restart_id: &str) {
        let probe = Probe {
            database: database.into(),
            restart_id: restart_id.into(),
        };
        assert!(self.probe.set(probe).is_ok(), "probe set twice");
    }

    /// Panic the recorder thread that next emits `phase`.
    pub(super) fn panic_on(&self, phase: &'static str) {
        self.state.lock().unwrap().panic_on = Some(phase);
    }

    /// Hold the recorder thread that emits `phase` until the sender is used.
    pub(super) fn block(
        &self,
        phase: &'static str,
        monotonic_ns: Option<u64>,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered, seen) = oneshot::channel();
        let (release, receive) = std::sync::mpsc::channel();
        self.state.lock().unwrap().blocks.push(Block {
            phase,
            monotonic_ns,
            entered,
            release: receive,
        });
        (seen, release)
    }

    /// Wait for the observed state. Only one task may wait at a time.
    pub(super) async fn until(&self, ready: impl Fn(&State) -> bool) {
        loop {
            let changed = self.changed.notified();
            if ready(&self.state.lock().unwrap()) {
                return;
            }
            changed.await;
        }
    }

    pub(super) fn read<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        f(&self.state.lock().unwrap())
    }

    pub(super) fn assert_order(&self, pairs: &[(&str, &str)]) {
        let events = self.read(|state| state.events.clone());
        let position = |phase: &str| {
            events
                .iter()
                .position(|seen| seen == phase)
                .unwrap_or_else(|| panic!("missing {phase}: {events:?}"))
        };
        for (earlier, later) in pairs {
            assert!(
                position(earlier) < position(later),
                "{earlier} < {later}: {events:?}"
            );
        }
    }

    /// Exactly one subscriber join, while the row was committed and neither
    /// sealed nor invalidated: the drain joins before that decision.
    pub(super) fn assert_joined_before_the_seal_decision(&self) {
        let state = self.state.lock().unwrap();
        assert_eq!(
            state.joins,
            [Ok(JoinSnapshot {
                phase: RestartPhase::Committed,
                seal_revision: None,
                seal_digest: None,
            })]
        );
    }

    fn observe(&self, fields: Fields) {
        // Read outside the state lock: storage may emit tracing of its own.
        let join = (fields.phase == "subscriber_join_end").then(|| match self.probe.get() {
            Some(probe) => probe.read(),
            None => Err("subscriber joined before the probe was set".into()),
        });
        let (block, fail) = {
            let mut state = self.state.lock().unwrap();
            state.joins.extend(join);
            if fields.phase == "queue_pending" || fields.phase == "persist_end" {
                state.pending = fields.pending;
                if fields.capacity != 0 {
                    state.capacity = fields.capacity;
                }
            } else if fields.phase != "persist_begin" {
                if fields.phase == "backpressure" {
                    state.capacity = fields.capacity;
                }
                state.events.push(fields.phase.clone());
            }
            let index = state.blocks.iter().position(|block| {
                block.phase == fields.phase
                    && block
                        .monotonic_ns
                        .is_none_or(|id| id == fields.monotonic_ns)
            });
            let fail = state.panic_on == Some(fields.phase.as_str());
            if fail {
                state.panic_on = None;
            }
            (index.map(|index| state.blocks.remove(index)), fail)
        };
        self.changed.notify_one();
        assert!(!fail, "injected recorder thread failure");
        if let Some(block) = block {
            block.entered.send(()).unwrap();
            // Only independently owned blocking threads reach these probes.
            block.release.recv().unwrap();
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Observer(Arc<Mutex<Arc<Trace>>>);

impl Observer {
    /// Install the process-wide subscriber; call once, in the worker subprocess.
    pub(super) fn install() -> Self {
        let observer = Self::default();
        tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(observer.clone()),
        )
        .unwrap();
        observer
    }

    /// A fresh trace for the next cell.
    pub(super) fn cell(&self) -> Arc<Trace> {
        let trace = Arc::new(Trace::default());
        *self.0.lock().unwrap() = trace.clone();
        trace
    }
}

impl<S: tracing::Subscriber> Layer<S> for Observer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != "restart_drain" {
            return;
        }
        let trace = self.0.lock().unwrap().clone();
        let mut fields = Fields::default();
        event.record(&mut fields);
        trace.observe(fields);
    }
}
