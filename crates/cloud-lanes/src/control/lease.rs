//! What the process knows about the use of each environment: the leases held on it, when it
//! was last used and what its gate last said.
//!
//! The book outlives the actor, so a new actor of the same process starts from it. A lease is
//! granted only by the actor; dropping one and noting a gate need no actor and no mailbox.
//! Nothing does I/O or waits while the book is locked.
//!
//! Every time in the book is monotonic. The ledger keeps wall times, so the book also fixes
//! once for the process which wall time its origin had; see [`LeaseBook::eff`].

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

fn nanos(duration: Duration) -> i128 {
    i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)
}

fn saturated(ns: i128) -> i64 {
    i64::try_from(ns).unwrap_or(if ns < 0 { i64::MIN } else { i64::MAX })
}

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
    /// How long it had held before `since`: a hold restored from the ledger may be older than
    /// the clock of this process reaches back.
    pub(super) carried: Duration,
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
    /// The environment was unused so long that it is to be destroyed.
    Destroy,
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
    /// The wall time and the monotonic time when the book was made.
    origin_wall: i64,
    origin: Duration,
    book: Mutex<Book>,
    /// Wakes the actor to compute its next deadline again.
    changed: Notify,
}

impl LeaseBook {
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            origin_wall: clock.now_ns(),
            origin: clock.instant(),
            clock,
            book: Mutex::default(),
            changed: Notify::new(),
        }
    }

    pub(super) fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The wall time of a monotonic time, by the wall time the process started with. A later
    /// change of the wall clock does not move it.
    pub(super) fn eff(&self, at: Duration) -> i64 {
        saturated(i128::from(self.origin_wall) + nanos(at) - nanos(self.origin))
    }

    /// The time saved for something that happened at `at`: [`eff`](Self::eff), moved on by as
    /// much as the wall clock runs ahead of it now. A saved time is never earlier than either.
    pub(super) fn stamp(&self, at: Duration) -> i64 {
        let now = self.clock.instant();
        let ahead = i128::from(self.clock.now_ns()) - i128::from(self.eff(now));
        saturated(i128::from(self.eff(at)) + ahead.max(0))
    }

    /// The monotonic time at which [`eff`](Self::eff) reaches `wall_ns`: zero when it did
    /// already, `None` when it is too far ahead to be represented.
    pub(super) fn instant_of(&self, wall_ns: i128) -> Option<Duration> {
        let at = nanos(self.origin).saturating_add(wall_ns - i128::from(self.origin_wall));
        let Ok(at) = u128::try_from(at) else {
            return Some(Duration::ZERO);
        };
        let secs = u64::try_from(at / 1_000_000_000).ok()?;
        let rest = u32::try_from(at % 1_000_000_000).ok()?;
        Some(Duration::new(secs, rest))
    }

    /// Whether the book holds something about the key.
    pub(super) fn knows(&self, key: &Key) -> bool {
        self.lock().keys.contains_key(key)
    }

    /// Takes up a hold the ledger kept for a tracked key, `age` old at `restored`. It is read
    /// again like any other hold.
    pub(super) fn restore_hold(
        &self,
        key: &Key,
        cause: HoldCause,
        restored: Duration,
        age: Duration,
    ) {
        let mut book = self.lock();
        let Some(state) = book.keys.get_mut(key) else {
            return;
        };
        let since = restored.saturating_sub(age);
        state.gate.hold = Some(HoldRecord {
            cause,
            since,
            carried: age.saturating_sub(restored - since),
        });
        state.gate.hold_generation += 1;
        state.gate.reprobe_at = Some(after(restored, REPROBE_AFTER));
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

    /// One key, as of now.
    pub(super) fn state_of(&self, key: &Key) -> Option<KeyState> {
        self.lock().keys.get(key).cloned()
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
            self.hold = Some(HoldRecord {
                cause,
                since: at,
                carried: Duration::ZERO,
            });
        }
        self.hold_generation += 1;
    }

    /// A read that answered too late to be believed still used up its deadline: without a new
    /// one the same read would be due again at once.
    fn stale_clear(&mut self, kind: ProbeKind, at: Duration) {
        if kind != ProbeKind::Idle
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
