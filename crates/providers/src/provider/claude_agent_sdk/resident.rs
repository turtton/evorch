//! The count of resident SDK process trees and the one limit on it (ADR 0048, K18).
//!
//! What is counted is a tree that exists or may exist: from the moment a launch is admitted,
//! through its start, its inference, its waits for a tool result or for input, to the moment the
//! session that owns the tree is dropped after its stop. That is not what
//! `max_concurrent_requests` counts (requests that are inferring), and not the number of runs
//! that hold a slot in the hub's table (a slot is also held by a request whose launch is still
//! being refused).
//!
//! A [`ResidentPermit`] is the count of one tree. The session that owns the tree holds it and
//! returns it when it is dropped, so the count follows every way a session ends (a refused
//! launch, an abandoned request, the end of a run, a stop for a restart) without a path of its
//! own. Only a tree whose stop the process guard could not confirm keeps its count, so that the
//! number never says "room" for processes that may still run.
//!
//! The limit decides only whether a *new* tree may start. It never stops or evicts a tree that
//! exists. What a full table does to a request depends on the request:
//!
//! * A routed Agent request that starts a new or resumed session *queues* ([`admit_or_queue`]):
//!   first come, first served, no eviction, so a parent that waits for input or for a child keeps
//!   its place. The queue, the count and the limit are one state under one lock, and each outcome
//!   of a waiter (a place, the stall below, a withdrawal) is decided once, under that lock.
//! * A queued request that no place reaches for [`RESIDENT_STALL_LIMIT`] since it was queued or
//!   since the last place was granted in the core ends with a [`ResidentStall`]. The limit is a
//!   safety valve against a table that never frees, not a success condition: raising the limit
//!   (and reloading) is the remedy, and it wakes the waiters.
//! * A restart summary (`compact_restart`) waits in the same queue and never stalls (EX-1,
//!   [`admit_or_queue_unbounded`]): a stall would end the run in the error phase, and a restart
//!   summary cannot be resumed by hand afterwards. Its wait ends with a place, a cancel, a
//!   quiesce that withdraws it, or a clean stop that retires the run; the caller bounds it with
//!   those, so there is no clock. The requests behind it still stall by the rule above.
//! * Every other launch (a staging, a later attempt, a request after a stop) is a single try
//!   ([`ResidentPermit::admit`]) that is refused at once when the table is full, or when anyone
//!   waits.
//!
//! The limit is the core's, one value kept here beside the count, not a copy a client or a step
//! carries: a run that is restored or continued after a reload asks for its place under the
//! limit that is in force when it asks. Only the place that applies the core's configuration
//! sets it ([`set_max_resident_sessions`]: at startup, and at a reload that succeeded). Lowering
//! it cancels nothing that exists; it only refuses the places that would be new.
//!
//! The one other process tree a run can make is the short check of a rotated credential over a
//! running session's store. It has a slot of its own: one such check at a time in the whole
//! core, the others wait for it (an event, not a clock). It is not counted in the limit, so a
//! check can neither be refused by a full table nor take the place of the next session.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::Instant;

/// How long a queued request waits for a place with none granted to anyone: the clock starts when
/// it was queued, and restarts at every place the core grants. A safety valve for a table that
/// never frees, not a success condition (a grant always beats it); it could not be an event
/// because a full table has none to wait for.
pub const RESIDENT_STALL_LIMIT: Duration = Duration::from_secs(30 * 60);

/// The count, the limit and the queue of the resident trees: one state, one lock, so that a
/// count, a grant and a deadline are never decided from two views. Nothing is awaited and no
/// permit is dropped while it is locked.
struct Table {
    /// Trees that are counted now, those whose stop is unconfirmed and the places granted but
    /// not yet claimed included.
    resident: usize,
    /// The limit on `resident` that a new tree is admitted under.
    limit: usize,
    next_id: u64,
    /// Requests that wait, in the order they came. While anyone is in it, the table is full.
    waiting: VecDeque<Waiter>,
    /// Places that were granted (and are counted in `resident`) and not yet claimed by their
    /// ticket.
    granted: Vec<u64>,
    last_grant_at: Option<Instant>,
    /// Tests only: every waiter with an id below this is stalled when it next looks.
    expire_below: u64,
}

struct Waiter {
    id: u64,
    run: String,
    enqueued_at: Instant,
    /// False only for a restart summary (EX-1): it has no deadline and is never stalled.
    stalls: bool,
}

impl Table {
    const fn new() -> Self {
        Self {
            resident: 0,
            limit: config::DEFAULT_MAX_RESIDENT_SESSIONS as usize,
            next_id: 0,
            waiting: VecDeque::new(),
            granted: Vec::new(),
            last_grant_at: None,
            expire_below: 0,
        }
    }

    /// Grants the places that are free to the waiters, in order. A grant counts at once.
    fn dispatch(&mut self) {
        let mut any = false;
        while self.resident < self.limit {
            let Some(waiter) = self.waiting.pop_front() else {
                break;
            };
            self.resident += 1;
            self.granted.push(waiter.id);
            any = true;
        }
        if any {
            self.last_grant_at = Some(Instant::now());
            PROGRESS.send_modify(|version| *version += 1);
        }
    }

    fn stall(&self) -> ResidentStall {
        ResidentStall {
            limit: u32::try_from(self.limit).unwrap_or(u32::MAX),
            resident: self.resident,
            waiting: self.waiting.len(),
            unconfirmed: UNCONFIRMED.load(Ordering::SeqCst),
        }
    }
}

static TABLE: Mutex<Table> = Mutex::new(Table::new());
/// Bumped at every grant and at every limit change, so that a waiter looks again (its deadline
/// moves with a grant).
static PROGRESS: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

fn table() -> MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Of the trees that are counted, those whose stop the guard could not confirm. They stay counted
/// until the core restarts.
static UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);
/// The slot of the credential check: at most one such tree runs in the whole core.
static CHECK_SLOT: Semaphore = Semaphore::const_new(1);
/// How many auxiliary trees (title, routing, escalation review) may run at once, apart from the
/// resident limit and from the credential check.
pub const AUXILIARY_SLOTS: usize = 2;
/// The auxiliary slots. Waiting is first come, first served, and a slot whose tree could not be
/// confirmed stopped is never returned: it stays occupied until the core restarts.
static AUX_SLOT: Semaphore = Semaphore::const_new(AUXILIARY_SLOTS);
/// The slot of the sign-in (`sign_in.rs`): at most one sign-in in the whole core, over its login
/// tree and then its probe tree, one after the other. It is never waited for, and a slot whose
/// tree could not be confirmed stopped is never returned: it stays occupied until the core
/// restarts.
static SIGN_IN_SLOT: Semaphore = Semaphore::const_new(1);
static SIGN_IN_RUNNING: AtomicUsize = AtomicUsize::new(0);
static SIGN_IN_PEAK: AtomicUsize = AtomicUsize::new(0);
static SIGN_IN_UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);
/// Auxiliary trees that are counted now (the unconfirmed ones included), and the most at once.
static AUX_RUNNING: AtomicUsize = AtomicUsize::new(0);
static AUX_PEAK: AtomicUsize = AtomicUsize::new(0);
/// Of [`AUX_RUNNING`], the trees whose stop could not be confirmed.
static AUX_UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);
/// How many requests wait for an auxiliary slot now.
static AUX_WAITING: std::sync::LazyLock<tokio::sync::watch::Sender<usize>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// A request waiting for an auxiliary slot; it stops waiting when it is dropped.
struct Waiting;

impl Waiting {
    fn begin() -> Self {
        AUX_WAITING.send_modify(|waiting| *waiting += 1);
        Self
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        AUX_WAITING.send_modify(|waiting| *waiting -= 1);
    }
}

/// How many requests wait for an auxiliary slot, as an event a caller can await.
pub fn auxiliary_waiting() -> tokio::sync::watch::Receiver<usize> {
    AUX_WAITING.subscribe()
}
/// Check trees that run now, and the most that ever ran at once.
static CHECKS_RUNNING: AtomicUsize = AtomicUsize::new(0);
static CHECKS_PEAK: AtomicUsize = AtomicUsize::new(0);

/// The count of one process tree: a place of the limit for a resident one, the slot of the
/// credential check for the other kind. Held by whoever owns the tree.
#[derive(Debug)]
pub struct ResidentPermit(Place);

#[derive(Debug)]
enum Place {
    Resident,
    Check(
        #[cfg_attr(unix, expect(dead_code, reason = "holding the slot is its only use"))]
        SemaphorePermit<'static>,
    ),
    Auxiliary(
        #[cfg_attr(unix, expect(dead_code, reason = "holding the slot is its only use"))]
        SemaphorePermit<'static>,
    ),
    SignIn(
        #[cfg_attr(unix, expect(dead_code, reason = "holding the slot is its only use"))]
        SemaphorePermit<'static>,
    ),
}

/// Why the sign-in slot was not given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInSlotRefused {
    /// A sign-in is in progress.
    Busy,
    /// A tree of an earlier sign-in could not be confirmed stopped: no sign-in starts until the
    /// core restarts.
    NeedsRestart,
}

/// Why a new tree was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidentFull {
    pub limit: u32,
    pub resident: usize,
    pub unconfirmed: usize,
}

impl ResidentPermit {
    /// Admits a new tree if fewer than the limit in force are counted and nobody waits. The
    /// limit is read and the count made in one locked step, so concurrent launches never admit
    /// more than the limit between them, and a single try never takes the place of a waiter.
    ///
    /// # Errors
    /// [`ResidentFull`] when the limit's number of trees are already counted, or a request waits.
    pub fn admit() -> Result<Self, ResidentFull> {
        let mut table = table();
        if table.waiting.is_empty() && table.resident < table.limit {
            table.resident += 1;
            return Ok(Self(Place::Resident));
        }
        Err(ResidentFull {
            limit: u32::try_from(table.limit).unwrap_or(u32::MAX),
            resident: table.resident,
            unconfirmed: UNCONFIRMED.load(Ordering::SeqCst),
        })
    }

    /// Counts a tree without asking whether there is room: one that a launch outside the product
    /// client starts (a measurement, a test). It frees nothing, so it dispatches nothing.
    pub fn counted() -> Self {
        table().resident += 1;
        Self(Place::Resident)
    }

    /// The slot of the credential check over a running session's store. Waits, without a clock,
    /// until no other check tree of the core runs. Not part of the limit: it is neither
    /// refused by a full table nor counted against the next session.
    pub(super) async fn check() -> Self {
        let slot = CHECK_SLOT
            .acquire()
            .await
            .expect("the slot of the credential check is never closed");
        let running = CHECKS_RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
        CHECKS_PEAK.fetch_max(running, Ordering::SeqCst);
        Self(Place::Check(slot))
    }

    /// The tree's stop could not be confirmed: a resident tree stays counted, as a process that
    /// may run. A check tree frees its slot regardless: it is short-lived and killed with its
    /// session's guard, and a slot that never came back would hold every later check forever.
    /// An auxiliary tree keeps its slot like a resident one keeps its place: two such trees that
    /// may still run are all that the slots allow.
    pub(super) fn keep_counted(self) {
        match self.0 {
            Place::Resident => {
                UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
                std::mem::forget(self);
            }
            Place::Auxiliary(_) => {
                AUX_UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
                std::mem::forget(self);
            }
            Place::SignIn(_) => {
                SIGN_IN_UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
                std::mem::forget(self);
            }
            Place::Check(_) => {}
        }
    }

    /// The slot of the one sign-in of the core.
    ///
    /// # Errors
    /// [`SignInSlotRefused`]: another sign-in holds it, or one of its trees could not be
    /// confirmed stopped and the core has to restart first.
    pub(super) fn sign_in() -> Result<Self, SignInSlotRefused> {
        if SIGN_IN_UNCONFIRMED.load(Ordering::SeqCst) > 0 {
            return Err(SignInSlotRefused::NeedsRestart);
        }
        let slot = SIGN_IN_SLOT
            .try_acquire()
            .map_err(|_| SignInSlotRefused::Busy)?;
        let running = SIGN_IN_RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
        SIGN_IN_PEAK.fetch_max(running, Ordering::SeqCst);
        Ok(Self(Place::SignIn(slot)))
    }

    /// A slot for one auxiliary tree. Waits, first come first served, until one of the
    /// [`AUXILIARY_SLOTS`] is free; the caller bounds the wait (a deadline and a cancel) by
    /// dropping this future, which takes nothing.
    pub(super) async fn auxiliary() -> Self {
        let waiting = Waiting::begin();
        let slot = AUX_SLOT
            .acquire()
            .await
            .expect("the auxiliary slots are never closed");
        drop(waiting);
        let running = AUX_RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
        AUX_PEAK.fetch_max(running, Ordering::SeqCst);
        Self(Place::Auxiliary(slot))
    }
}

impl Drop for ResidentPermit {
    fn drop(&mut self) {
        match self.0 {
            Place::Resident => {
                let mut table = table();
                table.resident -= 1;
                table.dispatch();
            }
            Place::Check(_) => {
                CHECKS_RUNNING.fetch_sub(1, Ordering::SeqCst);
            }
            Place::Auxiliary(_) => {
                AUX_RUNNING.fetch_sub(1, Ordering::SeqCst);
            }
            Place::SignIn(_) => {
                SIGN_IN_RUNNING.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

/// Sets the limit that new trees are admitted under, for the whole core. Only the place that
/// applies the core's configuration calls this (startup, and a reload that succeeded). A raised
/// limit grants the places it frees to the waiters, in order; a lowered one cancels nothing.
pub fn set_max_resident_sessions(limit: u32) {
    let mut table = table();
    table.limit = usize::try_from(limit).unwrap_or(usize::MAX);
    table.dispatch();
    PROGRESS.send_modify(|version| *version += 1);
}

/// The limit in force.
pub fn max_resident_sessions() -> u32 {
    u32::try_from(table().limit).unwrap_or(u32::MAX)
}

/// How many resident trees are counted now (the unconfirmed ones and the places granted to a
/// waiter included).
pub fn resident_trees() -> usize {
    table().resident
}

/// Whether `run_id` is queued for a place now: an entry that was granted, withdrawn or stalled
/// no longer counts. What the status of the run shows.
pub fn resident_waiting(run_id: &str) -> bool {
    table().waiting.iter().any(|waiter| waiter.run == run_id)
}

/// Why a queued request got no place for [`RESIDENT_STALL_LIMIT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidentStall {
    pub limit: u32,
    pub resident: usize,
    /// The requests that waited, this one included.
    pub waiting: usize,
    pub unconfirmed: usize,
}

/// What [`admit_or_queue`] decided.
#[derive(Debug)]
pub enum Admission {
    /// A place was free and nobody waited.
    Admitted(ResidentPermit),
    /// The table is full: the request is in the queue.
    Queued(Ticket),
}

/// Takes a place for `run_id` if one is free and nobody waits, else queues it, in one locked
/// step. A run has at most one entry: the caller holds the preparation marker of the run.
pub fn admit_or_queue(run_id: &str) -> Admission {
    admit_or_queue_with(run_id, true)
}

/// [`admit_or_queue`] for a restart summary (EX-1): the entry never stalls. It leaves the queue
/// only with a place, or when its [`Ticket`] is dropped or withdrawn (a cancel, a quiesce that
/// withdraws it, a clean stop that retires the run). The caller bounds the wait with those.
pub fn admit_or_queue_unbounded(run_id: &str) -> Admission {
    admit_or_queue_with(run_id, false)
}

fn admit_or_queue_with(run_id: &str, stalls: bool) -> Admission {
    let mut table = table();
    if table.waiting.is_empty() && table.resident < table.limit {
        table.resident += 1;
        return Admission::Admitted(ResidentPermit(Place::Resident));
    }
    let id = table.next_id;
    table.next_id += 1;
    table.waiting.push_back(Waiter {
        id,
        run: run_id.to_owned(),
        enqueued_at: Instant::now(),
        stalls,
    });
    Admission::Queued(Ticket {
        id,
        finished: false,
    })
}

/// A place in the queue. Dropping it leaves the queue: a queued entry is removed, and a place
/// that was granted and not claimed is returned once.
#[derive(Debug)]
pub struct Ticket {
    id: u64,
    /// The ticket's outcome was taken (a place, a stall or a withdrawal): dropping does nothing.
    finished: bool,
}

enum Look {
    Granted,
    Stalled(ResidentStall),
    /// Still queued; `None` for an entry that never stalls (no clock is waited on).
    Pending(Option<Instant>),
}

impl Ticket {
    /// Waits for the place, or for the stall. A place granted wins over a deadline that has
    /// passed, and both are decided under the table's lock.
    ///
    /// # Errors
    /// [`ResidentStall`] when no place came within [`RESIDENT_STALL_LIMIT`].
    pub async fn wait(&mut self) -> Result<ResidentPermit, ResidentStall> {
        // Subscribed before the first look, so that a grant in between wakes the wait.
        let mut progress = PROGRESS.subscribe();
        loop {
            let deadline = match self.look() {
                Look::Granted => return Ok(ResidentPermit(Place::Resident)),
                Look::Stalled(stall) => return Err(stall),
                Look::Pending(deadline) => deadline,
            };
            match deadline {
                Some(deadline) => tokio::select! {
                    _ = progress.changed() => {}
                    () = tokio::time::sleep_until(deadline) => {}
                },
                // An entry that never stalls (EX-1) waits for a grant only: an event, not a clock.
                None => {
                    let _ = progress.changed().await;
                }
            }
        }
    }

    /// Leaves the queue while the place was not granted: true, with nothing dispatched and nothing
    /// counted. A place that was granted stays the ticket's and gives false: the next
    /// [`Ticket::wait`] returns it. Decided under the table's lock, so it never races a grant.
    pub fn withdraw(&mut self) -> bool {
        if self.finished {
            return false;
        }
        let mut table = table();
        let Some(position) = table.waiting.iter().position(|waiter| waiter.id == self.id) else {
            return false;
        };
        table.waiting.remove(position);
        self.finished = true;
        true
    }

    fn look(&mut self) -> Look {
        let mut table = table();
        if let Some(position) = table.granted.iter().position(|id| *id == self.id) {
            table.granted.swap_remove(position);
            self.finished = true;
            return Look::Granted;
        }
        let Some(position) = table.waiting.iter().position(|waiter| waiter.id == self.id) else {
            self.finished = true;
            return Look::Stalled(table.stall());
        };
        if !table.waiting[position].stalls {
            return Look::Pending(None);
        }
        let enqueued_at = table.waiting[position].enqueued_at;
        let since = table
            .last_grant_at
            .map_or(enqueued_at, |granted| granted.max(enqueued_at));
        let deadline = since + RESIDENT_STALL_LIMIT;
        if self.id >= table.expire_below && Instant::now() < deadline {
            return Look::Pending(Some(deadline));
        }
        let stall = table.stall();
        table.waiting.remove(position);
        self.finished = true;
        drop(table);
        observe_stall();
        Look::Stalled(stall)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut table = table();
        if let Some(position) = table.waiting.iter().position(|waiter| waiter.id == self.id) {
            table.waiting.remove(position);
        } else if let Some(position) = table.granted.iter().position(|id| *id == self.id) {
            table.granted.swap_remove(position);
            table.resident -= 1;
            table.dispatch();
        }
    }
}

#[cfg(feature = "live-test-endpoints")]
type StallObserver = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(feature = "live-test-endpoints")]
static STALL_OBSERVER: Mutex<Option<StallObserver>> = Mutex::new(None);

/// Runs `observer` (once per stall, with no lock held) after a stalled entry left the queue and
/// before its wait returns the stall: the moment a test compares the run's stored state. Tests
/// only.
#[cfg(feature = "live-test-endpoints")]
pub fn set_resident_stall_observer_for_tests(observer: Option<StallObserver>) {
    *STALL_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = observer;
}

#[cfg(feature = "live-test-endpoints")]
fn observe_stall() {
    let observer = STALL_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(observer) = observer {
        observer();
    }
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn observe_stall() {}

/// Makes every request that is queued now stall the next time it looks, as if the stall limit had
/// passed. Tests only: a test calls it after it has seen the wait, so that no clock is waited on.
#[cfg(feature = "live-test-endpoints")]
pub fn expire_resident_waits_for_tests() {
    let mut table = table();
    table.expire_below = table.next_id;
    PROGRESS.send_modify(|version| *version += 1);
}

/// The sign-in trees that run now, the most that ever ran at once (never above 1), and how many
/// could not be confirmed stopped and keep the slot until the core restarts.
pub fn sign_in_trees() -> (usize, usize, usize) {
    (
        SIGN_IN_RUNNING.load(Ordering::SeqCst),
        SIGN_IN_PEAK.load(Ordering::SeqCst),
        SIGN_IN_UNCONFIRMED.load(Ordering::SeqCst),
    )
}

/// The most credential-check trees that ever ran at once in this process (never above 1).
pub fn credential_check_peak() -> usize {
    CHECKS_PEAK.load(Ordering::SeqCst)
}

/// How many auxiliary trees are counted now (the unconfirmed ones included), the most that ever
/// were at once (never above [`AUXILIARY_SLOTS`]), and how many of them could not be confirmed
/// stopped and keep their slot until the core restarts.
pub fn auxiliary_trees() -> (usize, usize, usize) {
    (
        AUX_RUNNING.load(Ordering::SeqCst),
        AUX_PEAK.load(Ordering::SeqCst),
        AUX_UNCONFIRMED.load(Ordering::SeqCst),
    )
}

impl std::fmt::Display for ResidentStall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SDK session table full {} min ({}/{}, {} waiting): raise max_resident_sessions or end a run",
            RESIDENT_STALL_LIMIT.as_secs() / 60,
            self.resident,
            self.limit,
            self.waiting
        )?;
        write!(
            f,
            ". No SDK session was started for this request and no running session was stopped; a session that waits for input or for a tool result keeps its place. After raising max_resident_sessions, reload the configuration: the waiting requests are then granted in order"
        )?;
        if self.unconfirmed > 0 {
            write!(
                f,
                "; {} of the counted sessions could not be confirmed stopped and stay counted until the core restarts",
                self.unconfirmed
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for ResidentStall {}

impl std::fmt::Display for ResidentFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} of {} resident SDK sessions are in use (a session waiting for input or for a tool result counts, and none is evicted)",
            self.resident, self.limit
        )?;
        if self.unconfirmed > 0 {
            write!(
                f,
                "; {} of them could not be confirmed stopped and stay counted until the core restarts",
                self.unconfirmed
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The counters are process-wide: each test runs in a process of its own (nextest), so that it
    // can assert exact values.

    fn admit_under(limit: u32) -> Result<ResidentPermit, ResidentFull> {
        set_max_resident_sessions(limit);
        ResidentPermit::admit()
    }

    // Given: two trees admitted under a limit of 2
    // When: the limit is lowered to 1, a third tree asks, and the limit is raised again
    // Then: the two trees are not cancelled and keep their count, the new one is refused under
    //       the limit in force when it asks (not the one in force when the others were
    //       admitted), and it is admitted once the limit allows
    #[test]
    fn a_lowered_limit_refuses_only_a_new_tree_and_cancels_none() {
        let base = resident_trees();
        let two = u32::try_from(base).unwrap() + 2;
        let first = admit_under(two).unwrap();
        let second = ResidentPermit::admit().unwrap();
        set_max_resident_sessions(two - 1);
        assert_eq!(max_resident_sessions(), two - 1);
        let refused = ResidentPermit::admit().unwrap_err();
        assert_eq!((refused.limit, refused.resident), (two - 1, base + 2));
        assert_eq!(resident_trees(), base + 2, "no tree is cancelled");
        set_max_resident_sessions(two + 1);
        let third = ResidentPermit::admit().unwrap();
        drop((first, second, third));
        assert_eq!(resident_trees(), base);
    }

    // Given: a limit of 2, one counted tree and one admitted
    // When: a third is asked for, one is dropped, and one is kept as unconfirmed
    // Then: the third is refused with the numbers, the dropped one frees its place, and the
    //       unconfirmed one does not
    #[test]
    fn the_count_follows_admission_return_and_unconfirmed_trees() {
        let base = resident_trees();
        let limit = u32::try_from(base).unwrap() + 2;
        let first = admit_under(limit).unwrap();
        let second = admit_under(limit).unwrap();
        let refused = admit_under(limit).unwrap_err();
        assert_eq!(refused.resident, base + 2);
        assert_eq!(refused.limit, limit);
        let counted = ResidentPermit::counted();
        assert_eq!(
            resident_trees(),
            base + 3,
            "a launch outside the product client is never refused"
        );
        drop(counted);
        drop(first);
        assert_eq!(resident_trees(), base + 1);
        let third = admit_under(limit).unwrap();
        third.keep_counted();
        drop(second);
        assert_eq!(
            resident_trees(),
            base + 1,
            "an unconfirmed tree keeps its count"
        );
        let refused = admit_under(u32::try_from(base).unwrap() + 1).unwrap_err();
        assert!(refused.unconfirmed >= 1);
        assert!(
            refused
                .to_string()
                .contains("could not be confirmed stopped")
        );
    }

    fn poll_once<F: std::future::Future>(
        future: &mut std::pin::Pin<&mut F>,
    ) -> std::task::Poll<F::Output> {
        future
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    // Given: a limit that is full, and then one place short of full
    // When: the credential check asks for its slot, a second check asks while the first runs, and
    //      the next session asks for the last place while a check runs
    // Then: a check is not refused by the full table, only one runs at a time and the second one
    //      waits until the first returns the slot (no clock), and a running check takes no place:
    //      the next session is admitted
    #[tokio::test]
    async fn the_credential_check_has_a_slot_of_its_own_apart_from_the_limit() {
        let base = resident_trees();
        let full = u32::try_from(base).unwrap() + 2;
        let first = admit_under(full).unwrap();
        let second = admit_under(full).unwrap();
        admit_under(full).unwrap_err();

        let check = ResidentPermit::check().await;
        assert_eq!(
            resident_trees(),
            base + 2,
            "a check is not counted in the limit"
        );
        let mut waiting = std::pin::pin!(ResidentPermit::check());
        assert!(
            poll_once(&mut waiting).is_pending(),
            "a second check waits for the first"
        );
        assert_eq!(credential_check_peak(), 1, "the second check did not start");
        drop(check);
        let std::task::Poll::Ready(next) = poll_once(&mut waiting) else {
            panic!("the waiting check runs once the first returned the slot");
        };

        assert_eq!(credential_check_peak(), 1);
        drop(second);

        let one_short = u32::try_from(resident_trees()).unwrap() + 1;
        let admitted = admit_under(one_short)
            .expect("a running check does not take the place of the next session");
        assert_eq!(resident_trees(), base + 2);
        assert_eq!(credential_check_peak(), 1);
        next.keep_counted();
        let mut again = std::pin::pin!(ResidentPermit::check());
        assert!(
            poll_once(&mut again).is_ready(),
            "an unconfirmed check frees its slot"
        );
        drop((first, admitted));
        assert_eq!(resident_trees(), base);
    }

    fn now<F: std::future::Future>(future: F) -> std::task::Poll<F::Output> {
        let mut future = std::pin::pin!(future);
        poll_once(&mut future)
    }

    fn admitted(admission: Admission) -> ResidentPermit {
        match admission {
            Admission::Admitted(permit) => permit,
            Admission::Queued(_) => panic!("a place was free, so the run is admitted"),
        }
    }

    fn queued(admission: Admission) -> Ticket {
        match admission {
            Admission::Queued(ticket) => ticket,
            Admission::Admitted(_) => panic!("the table is full, so the run is queued"),
        }
    }

    fn granted(ticket: &mut Ticket) -> ResidentPermit {
        match now(ticket.wait()) {
            std::task::Poll::Ready(Ok(permit)) => permit,
            other => panic!("the place was granted, got {other:?}"),
        }
    }

    fn pending(ticket: &mut Ticket) -> bool {
        now(ticket.wait()).is_pending()
    }

    // Given: a limit of 1 held by one run, and two runs queued behind it
    // When: the holder returns its place, and then the first waiter does
    // Then: the places go to the waiters in the order they came, each counted at once (the count
    //       never says "room" in between), and a waiter that is not first stays queued
    #[tokio::test(start_paused = true)]
    async fn u1_waiters_are_granted_in_the_order_they_queued() {
        set_max_resident_sessions(1);
        let holder = admitted(admit_or_queue("a"));
        let mut b = queued(admit_or_queue("b"));
        let mut c = queued(admit_or_queue("c"));
        assert!(resident_waiting("b") && resident_waiting("c"));
        assert_eq!(resident_trees(), 1);

        drop(holder);
        assert_eq!(resident_trees(), 1, "the freed place went to b at once");
        assert!(!resident_waiting("b") && resident_waiting("c"));
        assert!(pending(&mut c), "c is not first");
        let place = granted(&mut b);
        drop(place);
        assert_eq!(resident_trees(), 1, "the place went on to c");
        let place = granted(&mut c);
        drop(place);
        assert_eq!(resident_trees(), 0);
    }

    // Given: a full table with one run queued
    // When: a single try asks, the waiter leaves, and the holder returns its place
    // Then: the single try is refused with the numbers while anyone waits, and admitted when the
    //       queue is empty and there is room
    #[tokio::test(start_paused = true)]
    async fn u2_a_single_try_never_takes_the_place_of_a_waiter() {
        set_max_resident_sessions(1);
        let holder = admitted(admit_or_queue("a"));
        let mut waiter = queued(admit_or_queue("b"));
        let refused = ResidentPermit::admit().unwrap_err();
        assert_eq!((refused.limit, refused.resident), (1, 1));
        assert!(waiter.withdraw());
        drop(holder);
        let single = ResidentPermit::admit().expect("nobody waits and there is room");
        drop(single);
    }

    // Given: a queued entry, and a granted place that was not claimed
    // When: each ticket is dropped
    // Then: the queued entry leaves with no change of the count, and the unclaimed place is
    //       returned exactly once and goes to the next waiter
    #[tokio::test(start_paused = true)]
    async fn u3_a_dropped_ticket_leaves_the_queue_and_returns_an_unclaimed_place() {
        set_max_resident_sessions(1);
        let holder = admitted(admit_or_queue("a"));
        let b = queued(admit_or_queue("b"));
        let mut c = queued(admit_or_queue("c"));
        let d = queued(admit_or_queue("d"));
        drop(d);
        assert!(!resident_waiting("d"));
        assert_eq!(resident_trees(), 1);
        drop(holder);
        assert!(!resident_waiting("b"), "granted to b");
        assert_eq!(resident_trees(), 1);
        drop(b);
        assert!(!resident_waiting("c"), "b's unclaimed place went to c");
        assert_eq!(resident_trees(), 1, "returned once, not twice");
        drop(granted(&mut c));
        assert_eq!(resident_trees(), 0);
    }

    // Given: a limit of 1 with three waiters
    // When: the limit is raised to 3, and then lowered to 1
    // Then: the first two waiters are granted in order and the third still waits; lowering
    //       cancels nothing and a place that is freed afterwards goes to the third only when the
    //       count is below the new limit
    #[tokio::test(start_paused = true)]
    async fn u4_a_raised_limit_grants_in_order_and_a_lowered_one_cancels_nothing() {
        set_max_resident_sessions(1);
        let holder = admitted(admit_or_queue("a"));
        let mut one = queued(admit_or_queue("w1"));
        let mut two = queued(admit_or_queue("w2"));
        let mut three = queued(admit_or_queue("w3"));
        set_max_resident_sessions(3);
        assert!(!resident_waiting("w1") && !resident_waiting("w2") && resident_waiting("w3"));
        assert_eq!(resident_trees(), 3);
        set_max_resident_sessions(1);
        assert_eq!(resident_trees(), 3, "nothing is cancelled");
        let (first, second) = (granted(&mut one), granted(&mut two));
        drop(holder);
        drop(first);
        assert!(pending(&mut three), "the count is still above the limit");
        drop(second);
        assert!(
            !pending(&mut three),
            "a place came free under the lowered limit"
        );
    }

    // Given: a limit of 1, one holder and one waiter
    // When: the holder's tree is kept as unconfirmed, a counted tree is added and dropped
    // Then: nothing frees a place, so the waiter is never granted by them
    #[tokio::test(start_paused = true)]
    async fn u5_keeping_a_count_dispatches_nothing() {
        set_max_resident_sessions(1);
        let holder = admitted(admit_or_queue("a"));
        let mut waiter = queued(admit_or_queue("b"));
        let counted = ResidentPermit::counted();
        assert!(pending(&mut waiter));
        holder.keep_counted();
        assert!(pending(&mut waiter), "an unconfirmed tree keeps its place");
        drop(counted);
        assert!(pending(&mut waiter));
        assert_eq!(resident_trees(), 1);
    }

    // Given: a run queued behind a holder
    // When: it is granted, and other runs are withdrawn, dropped and stalled
    // Then: `resident_waiting` is true only while the run is in the queue
    #[tokio::test(start_paused = true)]
    async fn u6_the_waiting_state_follows_every_way_out_of_the_queue() {
        set_max_resident_sessions(1);
        let holder = admitted(admit_or_queue("a"));
        assert!(!resident_waiting("b"));
        let mut granted_one = queued(admit_or_queue("b"));
        let mut withdrawn = queued(admit_or_queue("c"));
        let dropped = queued(admit_or_queue("d"));
        let mut stalled = queued(admit_or_queue("e"));
        assert!(["b", "c", "d", "e"].iter().all(|run| resident_waiting(run)));
        assert!(withdrawn.withdraw());
        assert!(!resident_waiting("c"));
        drop(dropped);
        assert!(!resident_waiting("d"));
        tokio::time::advance(RESIDENT_STALL_LIMIT).await;
        assert!(matches!(
            now(stalled.wait()),
            std::task::Poll::Ready(Err(_))
        ));
        assert!(!resident_waiting("e"));
        drop(holder);
        assert!(!resident_waiting("b"), "granted");
        drop(granted(&mut granted_one));
    }

    // Given: a run queued, and another that was granted
    // When: each is withdrawn
    // Then: the queued one leaves with no dispatch and no count, and dropping its ticket changes
    //       nothing; the granted one answers false and its next wait returns the place
    #[tokio::test(start_paused = true)]
    async fn u7_a_withdrawal_takes_only_a_queued_entry() {
        set_max_resident_sessions(1);
        let holder = admitted(admit_or_queue("a"));
        let mut queued_one = queued(admit_or_queue("b"));
        let mut other = queued(admit_or_queue("c"));
        assert!(queued_one.withdraw());
        assert!(!resident_waiting("b"));
        assert_eq!(resident_trees(), 1, "withdrawing counts nothing");
        assert!(!queued_one.withdraw(), "once");
        drop(queued_one);
        assert_eq!(
            resident_trees(),
            1,
            "dropping after a withdrawal does nothing"
        );
        drop(holder);
        assert!(!other.withdraw(), "granted: the ticket keeps the place");
        drop(granted(&mut other));
        assert_eq!(resident_trees(), 0);
    }

    // Given: a limit of 1 held by `counted()`, and W queued at t0
    // When: time reaches 30 minutes minus 1 ms, and then 30 minutes
    // Then: W is still waiting just before the deadline and stalled at it, with the numbers
    #[tokio::test(start_paused = true)]
    async fn u9a_the_stall_comes_at_the_exact_deadline() {
        set_max_resident_sessions(1);
        let _holder = ResidentPermit::counted();
        let mut waiter = queued(admit_or_queue("w"));
        assert!(pending(&mut waiter));
        tokio::time::advance(RESIDENT_STALL_LIMIT - Duration::from_millis(1)).await;
        assert!(pending(&mut waiter));
        tokio::time::advance(Duration::from_millis(1)).await;
        let std::task::Poll::Ready(Err(stall)) = now(waiter.wait()) else {
            panic!("the deadline has come");
        };
        let text = stall.to_string();
        assert!(text.contains("1/1") && text.contains("1 waiting"), "{text}");
        assert!(!resident_waiting("w"));
    }

    // Given: A queued at t0, B at t0+10 min, and a holder
    // When: a release grants A at t0+20 min
    // Then: B's deadline moved to t0+50 min (the last grant + 30 min): still waiting at B's old
    //       deadline t0+40 min and just before t0+50 min, stalled at t0+50 min
    #[tokio::test(start_paused = true)]
    async fn u9b_a_grant_in_the_core_moves_the_deadline_of_the_others() {
        set_max_resident_sessions(1);
        let holder = ResidentPermit::counted();
        let mut a = queued(admit_or_queue("a"));
        let minute = Duration::from_secs(60);
        tokio::time::advance(10 * minute).await;
        let mut b = queued(admit_or_queue("b"));
        tokio::time::advance(10 * minute).await;
        drop(holder);
        let place = granted(&mut a);
        tokio::time::advance(20 * minute).await;
        assert!(pending(&mut b), "b's old deadline passed (t0+40 min)");
        tokio::time::advance(10 * minute - Duration::from_millis(1)).await;
        assert!(pending(&mut b));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(now(b.wait()), std::task::Poll::Ready(Err(_))));
        drop(place);
    }

    // Given: a waiter whose deadline is about to pass
    // When: its place is granted just before the deadline, and the clock passes the deadline
    //       before it looks (U10); the place is granted at the instant of the deadline, before
    //       it looks (U11)
    // Then: the grant wins: the place is kept, nothing stalls
    #[tokio::test(start_paused = true)]
    async fn u10_u11_a_grant_beats_a_deadline_that_passed_before_the_look() {
        set_max_resident_sessions(2);
        let first = ResidentPermit::counted();
        let second = ResidentPermit::counted();
        let mut early = queued(admit_or_queue("early"));
        let mut at = queued(admit_or_queue("at"));
        tokio::time::advance(RESIDENT_STALL_LIMIT - Duration::from_millis(1)).await;
        drop(first);
        tokio::time::advance(Duration::from_secs(1)).await;
        let early_place = granted(&mut early);
        tokio::time::advance(RESIDENT_STALL_LIMIT - Duration::from_secs(1)).await;
        drop(second);
        let at_place = granted(&mut at);
        drop((early_place, at_place));
        assert_eq!(resident_trees(), 0);
    }

    // Given: a stall with 10 of 10 places in use and 3 waiting, and an unconfirmed tree
    // When: it is shown
    // Then: a headline of at most 90 characters comes first, with the numbers and the remedy,
    //       followed by the details
    #[test]
    fn u12_the_stall_text_has_a_short_headline_with_the_numbers_and_the_remedy() {
        let stall = ResidentStall {
            limit: 10,
            resident: 10,
            waiting: 3,
            unconfirmed: 1,
        };
        let text = stall.to_string();
        let (headline, details) = text.split_once(". ").unwrap();
        assert!(headline.chars().count() <= 90, "{headline}");
        assert!(headline.contains("10/10") && headline.contains("3 waiting"));
        assert!(headline.contains("max_resident_sessions"));
        assert!(details.contains("no running session was stopped"));
        assert!(details.contains("could not be confirmed stopped"));
    }

    // Given: two tasks that await their places behind a holder (the real wake-up path)
    // When: the holder returns its place, and then the clock passes the stall limit
    // Then: the first task is woken by the grant (no clock), and the second one, still queued,
    //       is woken by its deadline, which the grant moved
    #[tokio::test(start_paused = true)]
    async fn a_waiting_task_is_woken_by_a_grant_and_by_its_deadline() {
        set_max_resident_sessions(1);
        let holder = ResidentPermit::counted();
        let mut first = queued(admit_or_queue("first"));
        let mut second = queued(admit_or_queue("second"));
        let first = tokio::spawn(async move { first.wait().await });
        let second = tokio::spawn(async move { second.wait().await.map(|_| ()) });
        tokio::task::yield_now().await;
        drop(holder);
        let place = first.await.unwrap().expect("granted");
        tokio::time::advance(RESIDENT_STALL_LIMIT).await;
        let stall = second.await.unwrap().expect_err("the second one stalls");
        assert_eq!((stall.resident, stall.waiting), (1, 1));
        drop(place);
    }

    // Given: a queued request and a stall observer
    // When: the test expires the waits
    // Then: the observer runs once, after the entry left the queue and before the wait returns
    #[tokio::test(start_paused = true)]
    async fn the_test_hooks_expire_a_wait_and_observe_the_stall() {
        set_max_resident_sessions(1);
        let _holder = ResidentPermit::counted();
        let mut waiter = queued(admit_or_queue("w"));
        assert!(pending(&mut waiter));
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe = seen.clone();
        set_resident_stall_observer_for_tests(Some(std::sync::Arc::new(move || {
            assert!(!resident_waiting("w"), "the entry left before the observer");
            probe.fetch_add(1, Ordering::SeqCst);
        })));
        expire_resident_waits_for_tests();
        assert!(matches!(now(waiter.wait()), std::task::Poll::Ready(Err(_))));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    // Given: a limit of 1 held by `counted()`, a restart summary U queued first (EX-1: it never
    //        stalls) and an ordinary request B queued behind it
    // When: the clock passes the stall limit twice over and the waits are forced to expire
    // Then: B stalls and U stays queued (no deadline, no clock to wait on); U leaves the queue by
    //       the drop of its ticket or by a withdrawal and never by a stall, and a place granted to
    //       it and not claimed is returned exactly once
    #[tokio::test(start_paused = true)]
    async fn r1_a_restart_summary_never_stalls_and_leaves_only_with_a_place_or_its_ticket() {
        set_max_resident_sessions(1);
        let holder = ResidentPermit::counted();
        let mut unbounded = queued(admit_or_queue_unbounded("u"));
        let mut bounded = queued(admit_or_queue("b"));
        tokio::time::advance(RESIDENT_STALL_LIMIT * 2).await;
        expire_resident_waits_for_tests();
        assert!(matches!(
            now(bounded.wait()),
            std::task::Poll::Ready(Err(_))
        ));
        assert!(!resident_waiting("b"), "the ordinary request stalled");
        assert!(pending(&mut unbounded), "the restart summary did not stall");
        assert!(resident_waiting("u"));

        drop(unbounded);
        assert!(
            !resident_waiting("u"),
            "dropping the ticket leaves the line"
        );

        let mut withdrawn = queued(admit_or_queue_unbounded("w"));
        tokio::time::advance(RESIDENT_STALL_LIMIT * 2).await;
        assert!(pending(&mut withdrawn));
        assert!(withdrawn.withdraw(), "a withdrawal takes a queued entry");
        assert!(!resident_waiting("w"));

        let unclaimed = queued(admit_or_queue_unbounded("g"));
        drop(holder);
        assert!(!resident_waiting("g"), "granted");
        assert_eq!(resident_trees(), 1);
        drop(unclaimed);
        assert_eq!(resident_trees(), 0, "an unclaimed place goes back once");
    }
}
