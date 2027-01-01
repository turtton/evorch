//! What the process knows about the use of each environment: the leases held on it, when it
//! was last used and what its gate last said.
//!
//! The book outlives the actor, so a new actor of the same process starts from it. A lease is
//! granted only by the actor; dropping one and noting a gate need no actor and no mailbox.
//! Nothing does I/O or waits while the book is locked.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

use super::clock::Clock;
use super::gate::{GateRead, HoldCause, Verdict, verdict};
use crate::cap::ThreadKey;

/// How long after an answer a gate that holds or could not be read is asked again.
const REPROBE_AFTER: Duration = Duration::from_secs(5 * 60);

/// One incarnation of a lane.
pub(super) type Key = (ThreadKey, u32);

/// `at` plus `wait`; a time too far to be represented is never reached.
pub(super) fn after(at: Duration, wait: Duration) -> Duration {
    at.checked_add(wait).unwrap_or(Duration::MAX)
}

#[derive(Debug, Clone, Default)]
pub(super) struct KeyState {
    /// The leases that are held.
    pub(super) live: u32,
    /// Moves with every grant and drop.
    generation: u64,
    pub(super) last_real_use: Option<Duration>,
    /// To be removed when the last lease is dropped.
    retired: bool,
    pub(super) gate: GateState,
}

impl KeyState {
    pub(super) fn fence(&self) -> Fence {
        Fence {
            generation: self.generation,
            hold_generation: self.gate.hold_generation,
        }
    }
}

/// What the reads and notes of a gate left. With a hold or a failing read there is always a
/// time to ask again.
#[derive(Debug, Clone, Default)]
pub(super) struct GateState {
    pub(super) hold: Option<HoldRecord>,
    /// Moves with every hold and clear that is applied.
    hold_generation: u64,
    /// Since when the gate could not be read.
    pub(super) retry_since: Option<Duration>,
    pub(super) reprobe_at: Option<Duration>,
}

#[derive(Debug, Clone)]
pub(super) struct HoldRecord {
    pub(super) cause: HoldCause,
    /// Since when this cause holds.
    pub(super) since: Duration,
}

/// What must not have changed for a clear read to be believed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Fence {
    generation: u64,
    hold_generation: u64,
}

/// Which deadline started a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeKind {
    /// The environment was unused long enough.
    Idle,
    /// A hold or a failed read is to be looked at again.
    Reprobe,
}

pub(super) enum GateInput {
    /// Seen by someone who uses the environment. Only a hold is taken from it.
    Note(GateRead),
    /// The answer of a read of the actor.
    Probe {
        verdict: Verdict,
        /// As of the start of the read.
        fence: Fence,
        kind: ProbeKind,
    },
    /// A clear answer about an environment that changed since the read started.
    StaleClear { kind: ProbeKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Applied {
    Held,
    Retrying,
    Cleared,
    /// A clear answer that proves nothing any more.
    Stale,
    /// The key is unknown or retired, or a note says nothing to keep.
    Ignored,
}

#[derive(Default)]
struct Book {
    next_lease: u64,
    live: BTreeMap<u64, Key>,
    keys: BTreeMap<Key, KeyState>,
}

/// The leases and gates of one process. It keeps the clock every time in it is measured with.
pub struct LeaseBook {
    clock: Arc<dyn Clock>,
    book: Mutex<Book>,
    /// Wakes the actor to compute its next deadline again.
    changed: Notify,
}

impl LeaseBook {
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            book: Mutex::default(),
            changed: Notify::new(),
        }
    }

    pub(super) fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Notes what a user of an environment saw of its gate. A hold is kept until a read of
    /// the actor finds the gate clear; anything else, and an environment the actor does not
    /// track, is ignored.
    pub fn note_gate(&self, thread_id: &str, incarnation: u32, read: GateRead) {
        let key = (ThreadKey(thread_id.to_owned()), incarnation);
        let at = self.clock.instant();
        if self.apply_gate(&key, GateInput::Note(read), at) != Applied::Ignored {
            self.changed.notify_one();
        }
    }

    /// The only transitions of the state of a gate. `at` is when the input arrived.
    pub(super) fn apply_gate(&self, key: &Key, input: GateInput, at: Duration) -> Applied {
        let mut book = self.lock();
        let Some(state) = book.keys.get_mut(key).filter(|state| !state.retired) else {
            return Applied::Ignored;
        };
        match input {
            GateInput::Note(read) => {
                let Verdict::Hold(cause) = verdict(&read) else {
                    return Applied::Ignored;
                };
                state.gate.hold(cause, at);
                // Never put off and never brought forward by a note.
                state
                    .gate
                    .reprobe_at
                    .get_or_insert(after(at, REPROBE_AFTER));
                Applied::Held
            }
            GateInput::Probe {
                verdict: Verdict::Hold(cause),
                ..
            } => {
                state.gate.hold(cause, at);
                state.gate.retry_since = None;
                state.gate.reprobe_at = Some(after(at, REPROBE_AFTER));
                Applied::Held
            }
            GateInput::Probe {
                verdict: Verdict::Retry,
                ..
            } => {
                state.gate.retry_since.get_or_insert(at);
                state.gate.reprobe_at = Some(after(at, REPROBE_AFTER));
                Applied::Retrying
            }
            GateInput::Probe {
                verdict: Verdict::Clear,
                fence,
                kind,
            } => {
                if fence != state.fence() {
                    state.gate.stale_clear(kind, at);
                    return Applied::Stale;
                }
                // The end of a hold is a use: what held it has only just finished.
                if state.gate.hold.take().is_some() {
                    state.last_real_use = Some(at);
                }
                state.gate.retry_since = None;
                state.gate.reprobe_at = None;
                state.gate.hold_generation += 1;
                Applied::Cleared
            }
            GateInput::StaleClear { kind } => {
                state.gate.stale_clear(kind, at);
                Applied::Stale
            }
        }
    }

    /// Every key, as of one moment.
    pub(super) fn snapshot(&self) -> BTreeMap<Key, KeyState> {
        self.lock().keys.clone()
    }

    pub(super) fn fence(&self, key: &Key) -> Option<Fence> {
        self.lock().keys.get(key).map(KeyState::fence)
    }

    /// Starts to keep a key, or keeps one that was to be removed.
    pub(super) fn track(&self, key: &Key) {
        self.lock().keys.entry(key.clone()).or_default().retired = false;
    }

    /// Removes a key once no lease is held on it.
    pub(super) fn retire(&self, key: &Key) {
        let mut book = self.lock();
        if let Some(state) = book.keys.get_mut(key) {
            if state.live == 0 {
                book.keys.remove(key);
            } else {
                state.retired = true;
            }
        }
    }

    /// Records a use that is not a lease. Here as at a grant and a drop the time is read under
    /// the lock, so that the last use never moves backwards.
    pub(super) fn touch(&self, key: &Key) {
        let mut book = self.lock();
        if let Some(state) = book.keys.get_mut(key) {
            state.last_real_use = Some(self.clock.instant());
        }
    }

    pub(super) fn grant(self: &Arc<Self>, key: Key) -> UseLease {
        let mut book = self.lock();
        let at = self.clock.instant();
        book.next_lease += 1;
        let id = book.next_lease;
        book.live.insert(id, key.clone());
        let state = book.keys.entry(key).or_default();
        state.live += 1;
        state.generation += 1;
        state.last_real_use = Some(at);
        drop(book);
        UseLease {
            book: Arc::clone(self),
            id,
        }
    }

    /// Completes when a drop or a note happened since the last completion.
    pub(super) async fn notified(&self) {
        self.changed.notified().await;
    }

    #[cfg(test)]
    pub(super) fn state(&self, thread_id: &str, incarnation: u32) -> Option<KeyState> {
        let key = (ThreadKey(thread_id.to_owned()), incarnation);
        self.lock().keys.get(&key).cloned()
    }

    fn release(&self, id: u64) {
        let mut book = self.lock();
        let at = self.clock.instant();
        let Some(key) = book.live.remove(&id) else {
            return;
        };
        if let Some(state) = book.keys.get_mut(&key) {
            state.live = state.live.saturating_sub(1);
            state.generation += 1;
            state.last_real_use = Some(at);
            if state.retired && state.live == 0 {
                book.keys.remove(&key);
            }
        }
        drop(book);
        self.changed.notify_one();
    }

    fn lock(&self) -> MutexGuard<'_, Book> {
        // Every change under the lock is complete on its own.
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl GateState {
    /// Since when a cause holds stays while the same cause is seen again.
    fn hold(&mut self, cause: HoldCause, at: Duration) {
        if self.hold.as_ref().is_none_or(|held| held.cause != cause) {
            self.hold = Some(HoldRecord { cause, since: at });
        }
        self.hold_generation += 1;
    }

    /// A read that answered too late to be believed still used up its deadline: without a new
    /// one the same read would be due again at once.
    fn stale_clear(&mut self, kind: ProbeKind, at: Duration) {
        if kind == ProbeKind::Reprobe
            && (self.hold.is_some() || self.retry_since.is_some())
            && self.reprobe_at.is_some_and(|due| due <= at)
        {
            self.reprobe_at = Some(after(at, REPROBE_AFTER));
        }
    }
}

/// The use of an environment: it is not put to sleep by itself while this is held, and counts
/// as used until it is dropped.
pub struct UseLease {
    book: Arc<LeaseBook>,
    id: u64,
}

impl fmt::Debug for UseLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UseLease")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for UseLease {
    fn drop(&mut self) {
        self.book.release(self.id);
    }
}
