//! The gate at the entry of a restart-summary recovery (the query and the stage that carry a
//! restart fact). It only observes: before the run's slot is taken the state of the run is
//! classified into one reason of a closed set, and after it is taken the run is looked at once
//! more. A run in one of those states is refused with a fixed word, visibly, and nothing is
//! started or sent for it. It changes none of the hub's own lifecycle (`take_as`, `try_take`, the
//! ends and the retirements are as they were); what it adds is passive counters of the owners it
//! needs to see (a live [`Reservation`], a candidate, a session still being retired) and one
//! guard that lets a single recovery of a run be under way at a time.
//!
//! Exclusion across processes relies on ADR 0045 (single instance per config dir): nothing here
//! is persisted, and a core with a different config dir never owns the same run.
//!
//! Lock order: [`table`] first; then, all leaves that nothing else is taken under, `PREPARED`
//! (then `HANDED`), `ENDED` (then `ENDING`), `DELETED`, [`RESERVED`], [`RETIRE_LIVE`] and
//! [`RECOVERING`]. `RETIRING` is held when [`RETIRE_LIVE`] is. None is held across an await or
//! while anything is dropped.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

use super::{
    END_WAIT_LIMIT, ENDING_DONE, PrepareGuard, RESTART_STOP, Refusal, Reservation, Slot, Taken,
    ended, ending, is_deleted, prepared, remember_runtime, table, try_take,
};

/// Why a run is not recovered now, as a word of a closed set. The word is what the refusal, the
/// log and the diagnostic carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum GateRefusal {
    /// The core is stopping for a restart.
    CoreStopping,
    /// The run's thread was deleted.
    Deleted,
    /// The end of the run is being carried out and did not finish within the one budget.
    Ending,
    /// The end of the run was published and is not yet carried out.
    Ended,
    /// Another recovery of the run is under way.
    Recovering,
    /// A launch is prepared for the run.
    Prepared,
    /// A staged candidate holds the run.
    Candidate,
    /// A request of the run is in flight.
    Busy,
    /// A stopped session of the run is still being retired.
    Retiring,
}

impl GateRefusal {
    /// Every reason, in the order they are looked at.
    #[cfg(test)]
    pub(in super::super) const ALL: [Self; 9] = [
        Self::CoreStopping,
        Self::Deleted,
        Self::Ending,
        Self::Ended,
        Self::Recovering,
        Self::Prepared,
        Self::Candidate,
        Self::Busy,
        Self::Retiring,
    ];

    /// The word of the reason.
    pub(in super::super) const fn word(self) -> &'static str {
        match self {
            Self::CoreStopping => "core_stopping",
            Self::Deleted => "deleted",
            Self::Ending => "ending",
            Self::Ended => "ended",
            Self::Recovering => "recovering",
            Self::Prepared => "prepared",
            Self::Candidate => "candidate",
            Self::Busy => "busy",
            Self::Retiring => "retiring",
        }
    }

    const fn state(self) -> &'static str {
        match self {
            Self::CoreStopping => "the core is stopping for a restart",
            Self::Deleted => "the run's thread was deleted",
            Self::Ending => "the end of the run is still being carried out",
            Self::Ended => "the end of the run was published and is not carried out yet",
            Self::Recovering => "another recovery of the run is under way",
            Self::Prepared => "a launch is being prepared for the run",
            Self::Candidate => "a staged session holds the run",
            Self::Busy => "a request of the run is in flight",
            Self::Retiring => "a stopped session of the run is still being retired",
        }
    }

    /// The refusal as the caller shows it.
    pub(in super::super) fn message(self, run_id: &str) -> String {
        format!(
            "{run_id} is not recovered now [recovery_gate: {}]: {}. Nothing was started or sent, and the run's record is unchanged.",
            self.word(),
            self.state()
        )
    }
}

/// Which look at the run is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Before the slot is taken. An end under way is waited for; one only published is refused.
    Before,
    /// The take was refused as busy: nothing is waited for, and an end that is seen now is the
    /// run's own end (`ended`).
    AfterRefusal,
    /// The slot was taken and the run had no session: the run is looked at once more, holding the
    /// reservation, so that its own is not counted against it.
    After,
}

/// The live [`Reservation`]s of each run, and how many of them are of a staged candidate.
type Reserved = Option<HashMap<String, (usize, usize)>>;
static RESERVED: Mutex<Reserved> = Mutex::new(None);

fn reserved() -> MutexGuard<'static, Reserved> {
    RESERVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A reservation of `run_id` came to life.
pub(super) fn reserve(run_id: &str) {
    reserved()
        .get_or_insert_with(HashMap::new)
        .entry(run_id.to_owned())
        .or_default()
        .0 += 1;
}

/// The reservation of `run_id` is a staged candidate's, once.
pub(super) fn mark_candidate(run_id: &str) {
    reserved()
        .get_or_insert_with(HashMap::new)
        .entry(run_id.to_owned())
        .or_default()
        .1 += 1;
}

/// A reservation of `run_id` (a candidate's if `candidate`) is gone. A run with none left has no
/// entry.
pub(super) fn unreserve(run_id: &str, candidate: bool) {
    let mut table = reserved();
    if let Some(runs) = table.as_mut()
        && let Some(counts) = runs.get_mut(run_id)
    {
        counts.0 = counts.0.saturating_sub(1);
        if candidate {
            counts.1 = counts.1.saturating_sub(1);
        }
        if *counts == (0, 0) {
            runs.remove(run_id);
        }
    }
}

/// The sessions of each run whose drop task has not finished letting go of what the session held.
static RETIRE_LIVE: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

fn retire_live() -> MutexGuard<'static, Option<HashMap<String, usize>>> {
    RETIRE_LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One session of a run whose drop task is retiring it, counted from before the task exists until
/// it has let go of everything the session held. Dropping it (the task finished or was aborted)
/// removes the count once.
pub(super) struct RetireMark(String);

impl RetireMark {
    pub(super) fn begin(run_id: &str) -> Self {
        *retire_live()
            .get_or_insert_with(HashMap::new)
            .entry(run_id.to_owned())
            .or_default() += 1;
        Self(run_id.to_owned())
    }
}

impl Drop for RetireMark {
    fn drop(&mut self) {
        if let Some(runs) = retire_live().as_mut()
            && let Some(count) = runs.get_mut(&self.0)
        {
            *count -= 1;
            if *count == 0 {
                runs.remove(&self.0);
            }
        }
    }
}

/// The recovery that is under way for each run, by the ID of its guard.
static RECOVERING: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
static NEXT_RECOVERY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn recovering() -> MutexGuard<'static, Option<HashMap<String, u64>>> {
    RECOVERING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The mark of the one recovery that is under way for a run. Dropping it removes the mark if it
/// is still this guard's, so a refused, failed or abandoned recovery never leaves one, and a
/// stale guard never removes a later one's.
pub(in super::super) struct RecoveryGuard {
    run: String,
    id: u64,
}

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        if let Some(marks) = recovering().as_mut()
            && marks.get(&self.run) == Some(&self.id)
        {
            marks.remove(&self.run);
        }
    }
}

/// Looks at `run_id` once, under the table's lock, and says why it is not recovered now, if it
/// is not. A run that passes the look [`Phase::Before`] is marked as recovering in the same
/// step (when `guard` holds none yet), so that of any number of concurrent looks one passes.
/// The caller's own preparation marker, recovery guard and reservation are never counted against
/// it.
fn classify(
    phase: Phase,
    run_id: &str,
    prepared_by: Option<&PrepareGuard>,
    guard: &mut Option<RecoveryGuard>,
) -> Result<(), GateRefusal> {
    let slots = table();
    let slot = slots.as_ref().and_then(|slots| slots.get(run_id));
    if RESTART_STOP.load(std::sync::atomic::Ordering::SeqCst)
        || matches!(slot, Some(Slot::Stopping))
    {
        return Err(GateRefusal::CoreStopping);
    }
    if is_deleted(run_id) {
        return Err(GateRefusal::Deleted);
    }
    {
        // As `run_end_pending` reads them: the notice, then the mark, under the notice's lock.
        let published = ended();
        let published_now = published
            .as_ref()
            .is_some_and(|ended| ended.contains_key(run_id));
        let under_way = ending()
            .as_ref()
            .is_some_and(|runs| runs.contains_key(run_id));
        match phase {
            Phase::Before if under_way => return Err(GateRefusal::Ending),
            _ if under_way || published_now => return Err(GateRefusal::Ended),
            _ => {}
        }
    }
    let own = guard.as_ref().map(|guard| guard.id);
    if recovering()
        .as_ref()
        .and_then(|marks| marks.get(run_id))
        .is_some_and(|mark| Some(*mark) != own)
    {
        return Err(GateRefusal::Recovering);
    }
    let owner = prepared_by
        .filter(|owner| owner.run == run_id)
        .map(|owner| owner.id);
    if prepared()
        .as_ref()
        .and_then(|marks| marks.get(run_id))
        .is_some_and(|mark| Some(*mark) != owner)
    {
        return Err(GateRefusal::Prepared);
    }
    let (live, candidates) = reserved()
        .as_ref()
        .and_then(|runs| runs.get(run_id))
        .copied()
        .unwrap_or_default();
    if candidates > 0 {
        return Err(GateRefusal::Candidate);
    }
    let busy = match phase {
        Phase::Before | Phase::AfterRefusal => matches!(slot, Some(Slot::Busy)) || live > 0,
        // The reservation just taken is the caller's own.
        Phase::After => live > 1,
    };
    if busy {
        return Err(GateRefusal::Busy);
    }
    if retire_live()
        .as_ref()
        .and_then(|runs| runs.get(run_id))
        .is_some_and(|count| *count > 0)
    {
        return Err(GateRefusal::Retiring);
    }
    if phase == Phase::Before && guard.is_none() {
        let id = NEXT_RECOVERY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        recovering()
            .get_or_insert_with(HashMap::new)
            .insert(run_id.to_owned(), id);
        *guard = Some(RecoveryGuard {
            run: run_id.to_owned(),
            id,
        });
    }
    Ok(())
}

/// The reason for a take that was refused: the fixed word of a stop or a deletion, and for a
/// busy slot the more specific state the second look found, or else `busy` (whatever refused it
/// is gone by now, and the take is refused all the same). Never the refusal's text.
pub(super) fn after_take_refusal(refusal: &Refusal, found: Option<GateRefusal>) -> GateRefusal {
    match refusal {
        Refusal::Stopping(_) => GateRefusal::CoreStopping,
        Refusal::Deleted(_) => GateRefusal::Deleted,
        Refusal::Busy(_) => found.unwrap_or(GateRefusal::Busy),
        Refusal::Ending => found.unwrap_or(GateRefusal::Ending),
    }
}

/// Takes the run's slot for a recovery of a restart summary: the run is classified first (see
/// [`GateRefusal`]), the slot is taken by [`try_take`] exactly as [`super::take`] takes it, and a
/// run that had no session is classified once more while the reservation is held.
///
/// An end that is under way is waited for as a take waits for it (the same wake-up, one budget of
/// [`END_WAIT_LIMIT`] for all of it); an end that was only published is not waited for.
///
/// On success the guard (one recovery of the run at a time) is the caller's to keep for as long
/// as the recovery lasts, and to let go of last.
///
/// # Errors
/// The run is in one of the states of [`GateRefusal`]. Nothing was taken.
pub(in super::super) async fn take_for_recovery(
    run_id: &str,
    prepared_by: Option<&PrepareGuard>,
) -> Result<(RecoveryGuard, Reservation, Taken), GateRefusal> {
    remember_runtime();
    let deadline = tokio::time::Instant::now() + END_WAIT_LIMIT;
    let mut guard = None;
    loop {
        // Registered before the look, so that an end finishing in between wakes this wait.
        let done = ENDING_DONE.notified();
        tokio::pin!(done);
        done.as_mut().enable();
        match classify(Phase::Before, run_id, prepared_by, &mut guard) {
            Ok(()) => {}
            Err(GateRefusal::Ending) => {
                if tokio::time::timeout_at(deadline, done).await.is_ok() {
                    continue;
                }
                return Err(GateRefusal::Ending);
            }
            Err(refusal) => return Err(refusal),
        }
        match try_take(run_id, prepared_by) {
            Ok((reservation, taken)) => {
                if matches!(taken, Taken::Absent)
                    && let Err(refusal) = classify(Phase::After, run_id, None, &mut guard)
                {
                    // The reservation is let go of (and an end seen now carried out) on the way
                    // out, before the guard.
                    return Err(refusal);
                }
                // A look that passed left the guard; failing closed here means nothing is lost.
                return guard
                    .take()
                    .map(|recovery| (recovery, reservation, taken))
                    .ok_or(GateRefusal::Busy);
            }
            Err(Refusal::Ending) => {
                if tokio::time::timeout_at(deadline, done).await.is_ok() {
                    continue;
                }
                return Err(after_take_refusal(&Refusal::Ending, None));
            }
            Err(refusal @ Refusal::Busy(_)) => {
                let found = classify(Phase::AfterRefusal, run_id, prepared_by, &mut guard).err();
                return Err(after_take_refusal(&refusal, found));
            }
            Err(refusal) => return Err(after_take_refusal(&refusal, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin, task::Poll, time::Duration};

    use super::super::tests::{LatchReset, ONE_AT_A_TIME, install_base};
    use super::super::{
        EndingMark, begin_restart_stop, forget_run, prepare_launch, release_run,
        release_runs_confirmed, run_end_pending, take, wait_retired,
    };
    use super::*;
    use crate::provider::claude_agent_sdk::resident::{self, ResidentPermit};

    async fn refused(run: &str) -> GateRefusal {
        match take_for_recovery(run, None).await {
            Err(refusal) => refusal,
            Ok(_) => panic!("{run} was let in"),
        }
    }

    /// Polls `future` once: whether it is waiting for something.
    async fn poll_once<F: Future + ?Sized>(future: &mut Pin<Box<F>>) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
    }

    fn count(run: &str, table: &Mutex<Option<HashMap<String, usize>>>) -> usize {
        table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|runs| runs.get(run))
            .copied()
            .unwrap_or(0)
    }

    // Given: each state of a run that the gate names, one run each, and the states that can be
    //        together
    // When: the run is asked to be recovered
    // Then: each is refused by its own word (the nine words are a closed set), in the order the
    //       words are looked at; a run in none of them is let in
    #[tokio::test(start_paused = true)]
    async fn every_state_is_refused_by_its_own_word_in_the_fixed_order() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let words: Vec<_> = GateRefusal::ALL
            .iter()
            .map(|reason| reason.word())
            .collect();
        assert_eq!(
            words,
            [
                "core_stopping",
                "deleted",
                "ending",
                "ended",
                "recovering",
                "prepared",
                "candidate",
                "busy",
                "retiring"
            ]
        );
        for reason in GateRefusal::ALL {
            let said = reason.message("run-x");
            assert!(
                said.starts_with("run-x is not recovered now [recovery_gate: ")
                    && said.contains(&format!("[recovery_gate: {}]", reason.word()))
                    && said.ends_with(
                        "Nothing was started or sent, and the run's record is unchanged."
                    ),
                "{said}"
            );
        }

        forget_run("u1-deleted");
        assert_eq!(refused("u1-deleted").await, GateRefusal::Deleted);

        // An end under way outranks one that is only published, which is refused as it is.
        let (held, _) = take("u1-ending").await.unwrap();
        release_run("u1-ending");
        let mark = EndingMark::begin("u1-ending");
        assert_eq!(refused("u1-ending").await, GateRefusal::Ending);
        drop(mark);
        assert_eq!(refused("u1-ending").await, GateRefusal::Ended);
        drop(held);
        wait_retired().await;

        // One recovery of a run at a time, whatever else holds the run.
        let (recovery, slot, _) = take_for_recovery("u1-recovering", None).await.ok().unwrap();
        assert_eq!(refused("u1-recovering").await, GateRefusal::Recovering);
        drop(slot);
        assert_eq!(refused("u1-recovering").await, GateRefusal::Recovering);
        drop(recovery);
        assert!(take_for_recovery("u1-recovering", None).await.is_ok());

        let marker = prepare_launch("u1-prepared").unwrap();
        assert_eq!(refused("u1-prepared").await, GateRefusal::Prepared);
        drop(marker);

        // A candidate outranks the busy slot it holds, which outranks a session being retired.
        let (mut candidate, _) = take("u1-candidate").await.unwrap();
        candidate.mark_candidate();
        let retiring = RetireMark::begin("u1-candidate");
        assert_eq!(refused("u1-candidate").await, GateRefusal::Candidate);
        drop(candidate);
        assert_eq!(refused("u1-candidate").await, GateRefusal::Retiring);
        drop(retiring);

        let (busy, _) = take("u1-busy").await.unwrap();
        let retiring = RetireMark::begin("u1-busy");
        assert_eq!(refused("u1-busy").await, GateRefusal::Busy);
        drop(busy);
        assert_eq!(refused("u1-busy").await, GateRefusal::Retiring);
        drop(retiring);
        assert!(take_for_recovery("u1-busy", None).await.is_ok());

        // A stopping core outranks everything, a deleted run included.
        let _reset = LatchReset;
        let stopping = begin_restart_stop();
        assert_eq!(refused("u1-new").await, GateRefusal::CoreStopping);
        assert_eq!(refused("u1-deleted").await, GateRefusal::CoreStopping);
        drop(stopping);
    }

    // Given: a run whose launch the caller prepared, and a run the caller recovers
    // When: the caller takes with its own marker, and looks again holding what it took
    // Then: its own marker, recovery guard and reservation are never counted against it, and
    //       another caller is refused by the guard
    #[tokio::test]
    async fn the_callers_own_marker_reservation_and_guard_are_never_counted_against_it() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let marker = prepare_launch("u2-prepared").unwrap();
        let (recovery, slot, taken) = take_for_recovery("u2-prepared", Some(&marker))
            .await
            .ok()
            .expect("the owner of the marker is let by");
        assert!(matches!(taken, Taken::Absent));
        assert!(
            !prepared()
                .as_ref()
                .is_some_and(|marks| marks.contains_key("u2-prepared")),
            "its take removed the marker"
        );
        let mut own = Some(recovery);
        assert_eq!(
            classify(Phase::After, "u2-prepared", None, &mut own),
            Ok(())
        );
        let mut none = None;
        assert_eq!(
            classify(Phase::Before, "u2-prepared", None, &mut none),
            Err(GateRefusal::Recovering),
            "another caller is not let in"
        );
        drop((slot, own, marker));
    }

    // Given: eight entries of one run at once, many times over
    // When: they all ask to be recovered, the winner keeping what it got until every other
    //       attempt returned
    // Then: exactly one is let in and the rest are refused as recovering
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_entries_of_one_run_let_exactly_one_through() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        for round in 0..200 {
            let run: &'static str = Box::leak(format!("u3-run-{round}").into_boxed_str());
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(8));
            let attempts: Vec<_> = (0..8)
                .map(|_| {
                    let barrier = barrier.clone();
                    tokio::spawn(async move {
                        barrier.wait().await;
                        take_for_recovery(run, None).await
                    })
                })
                .collect();
            let mut results = Vec::new();
            for attempt in attempts {
                results.push(attempt.await.unwrap());
            }
            let through = results.iter().filter(|result| result.is_ok()).count();
            assert_eq!(through, 1, "round {round}");
            assert!(
                results
                    .iter()
                    .filter_map(|result| result.as_ref().err())
                    .all(|refusal| *refusal == GateRefusal::Recovering),
                "round {round}"
            );
        }
    }

    // Given: a run whose end is under way, one whose end was only published (its request still
    //        holds its reservation), and the places a launch of the run holds
    // When: a recovery asks for each
    // Then: the end under way is waited for and the recovery goes on once it is done; the one
    //       only published is refused at once, with no time passing, and the caller's marker
    //       and place are returned when it drops them; an end seen after the take is refused
    //       and its reservation let go of
    #[tokio::test(start_paused = true)]
    async fn an_end_under_way_is_waited_for_and_an_end_only_published_is_refused_at_once() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let mark = EndingMark::begin("u4-waits");
        let mut waiting = Box::pin(take_for_recovery("u4-waits", None));
        assert!(poll_once(&mut waiting).await.is_pending());
        drop(mark);
        assert!(waiting.await.is_ok());

        let before = resident::resident_trees();
        let (held, _) = take("u4-published").await.unwrap();
        release_run("u4-published");
        let marker = prepare_launch("u4-published").expect("the slot is gone, the run not deleted");
        let place = ResidentPermit::counted();
        assert_eq!(resident::resident_trees(), before + 1);
        let began = tokio::time::Instant::now();
        let refusal = match take_for_recovery("u4-published", Some(&marker)).await {
            Err(refusal) => refusal,
            Ok(_) => panic!("an end that was published is not recovered over"),
        };
        assert_eq!(refusal, GateRefusal::Ended);
        assert_eq!(tokio::time::Instant::now() - began, Duration::ZERO);
        drop((marker, place));
        assert_eq!(resident::resident_trees(), before, "the place is returned");
        assert!(prepare_launch("u4-published").is_some());
        drop(held);
        wait_retired().await;

        // The end is published after the slot was taken: seen by the second look.
        let (slot, _) = try_take("u4-after", None).ok().unwrap();
        release_run("u4-after");
        let mut own = None;
        assert_eq!(
            classify(Phase::After, "u4-after", None, &mut own),
            Err(GateRefusal::Ended)
        );
        drop(slot);
        wait_retired().await;
        assert!(!run_end_pending("u4-after"));
    }

    // Given: runs whose take was refused as busy (and then met an end), a take that found its
    //        competitor gone, and an end that does not finish
    // When: the refused take is classified again, and the one budget of the wait runs out,
    //       counting an end that began while another was being waited for
    // Then: an end seen after the refusal is `ended`, never `ending`; a competitor that is
    //       gone leaves `busy`; the fixed words of a stop and a deletion stay; and `ending`
    //       comes only when the one budget is spent
    #[tokio::test(start_paused = true)]
    async fn an_end_still_pending_when_the_one_budget_runs_out_is_refused_as_ending() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let began = tokio::time::Instant::now();
        let mut own = None;

        let mark = EndingMark::begin("u5-under-way");
        assert_eq!(
            classify(Phase::AfterRefusal, "u5-under-way", None, &mut own),
            Err(GateRefusal::Ended)
        );
        drop(mark);
        let (held, _) = take("u5-published").await.unwrap();
        release_run("u5-published");
        assert_eq!(
            classify(Phase::AfterRefusal, "u5-published", None, &mut own),
            Err(GateRefusal::Ended)
        );
        drop(held);
        wait_retired().await;
        assert_eq!(tokio::time::Instant::now() - began, Duration::ZERO);

        let text = || String::new();
        assert_eq!(
            after_take_refusal(&Refusal::Busy(text()), None),
            GateRefusal::Busy
        );
        assert_eq!(
            after_take_refusal(&Refusal::Busy(text()), Some(GateRefusal::Prepared)),
            GateRefusal::Prepared
        );
        assert_eq!(
            after_take_refusal(&Refusal::Busy(text()), Some(GateRefusal::Ended)),
            GateRefusal::Ended
        );
        assert_eq!(
            after_take_refusal(&Refusal::Stopping(text()), None),
            GateRefusal::CoreStopping
        );
        assert_eq!(
            after_take_refusal(&Refusal::Deleted(text()), None),
            GateRefusal::Deleted
        );

        // 10 s into the wait the end that was waited for finishes and another begins at once;
        // the 30 s of the one budget are spent in all, not 30 s for each.
        let first = EndingMark::begin("u5-budget");
        let mut waiting = Box::pin(take_for_recovery("u5-budget", None));
        assert!(poll_once(&mut waiting).await.is_pending());
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(poll_once(&mut waiting).await.is_pending());
        let second = EndingMark::begin("u5-budget");
        drop(first);
        assert!(poll_once(&mut waiting).await.is_pending());
        tokio::time::advance(END_WAIT_LIMIT - Duration::from_secs(10)).await;
        let refusal = match poll_once(&mut waiting).await {
            Poll::Ready(Err(refusal)) => refusal,
            _ => panic!("the budget was spent"),
        };
        assert_eq!(refusal, GateRefusal::Ending);
        assert_eq!(tokio::time::Instant::now() - began, END_WAIT_LIMIT);
        drop((waiting, second));
    }

    // Given: a run whose retirement ended with a session that could not be confirmed gone
    // When: the gate lets a run in, and refuses one, around it
    // Then: the outcome is as it was, and is what the end of the run reports
    #[tokio::test]
    async fn a_refused_or_passed_entry_leaves_every_retirement_outcome_as_it_was() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let run = "u6-run";
        super::super::note_launch_retirement(run, Err("a process may still run".to_owned()));
        let outcomes = || {
            super::super::retirements()
                .as_ref()
                .and_then(|found| found.get(run).cloned())
        };
        let before = outcomes();
        let (held, _) = take(run).await.unwrap();
        assert_eq!(refused(run).await, GateRefusal::Busy);
        assert_eq!(outcomes(), before);
        drop(held);
        drop(take_for_recovery(run, None).await.ok().unwrap());
        assert_eq!(outcomes(), before);
        let ended = release_runs_confirmed(&[run.to_owned()]).await;
        assert_eq!(
            ended[0].1,
            super::super::RunEnd::NotConfirmed("a process may still run".to_owned())
        );
    }

    // Given: each mark the gate keeps, with its owner
    // When: the owner is dropped (a reservation, a candidate's, a retiring task that finished
    //       and one that was aborted, a guard of its own and one that another replaced)
    // Then: every mark leaves exactly once with its owner, the table keeps no entry of zero,
    //       and a guard never removes a mark that is not its own
    #[tokio::test]
    async fn every_mark_leaves_exactly_once_with_its_owner() {
        let _turn = ONE_AT_A_TIME.lock().await;
        install_base();
        let run = "u7-run";
        let present = || {
            reserved()
                .as_ref()
                .is_some_and(|runs| runs.contains_key(run))
        };
        let (slot, _) = take(run).await.unwrap();
        assert!(present());
        drop(slot);
        assert!(!present());
        let (mut candidate, _) = take(run).await.unwrap();
        candidate.mark_candidate();
        candidate.mark_candidate();
        assert_eq!(
            reserved().as_ref().and_then(|runs| runs.get(run)).copied(),
            Some((1, 1)),
            "a candidate is counted once"
        );
        drop(candidate);
        assert!(!present());

        let mark = RetireMark::begin(run);
        let second = RetireMark::begin(run);
        assert_eq!(count(run, &RETIRE_LIVE), 2);
        drop(mark);
        assert_eq!(count(run, &RETIRE_LIVE), 1);
        let task = tokio::spawn(async move {
            let _mark = second;
            std::future::pending::<()>().await;
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(count(run, &RETIRE_LIVE), 0);
        assert!(
            !retire_live()
                .as_ref()
                .is_some_and(|runs| runs.contains_key(run))
        );

        let (first, slot, _) = take_for_recovery(run, None).await.ok().unwrap();
        drop(slot);
        recovering()
            .as_mut()
            .unwrap()
            .insert(run.to_owned(), first.id + 1_000_000);
        drop(first);
        assert!(
            recovering()
                .as_ref()
                .is_some_and(|marks| marks.contains_key(run)),
            "another recovery's mark stays"
        );
        recovering().as_mut().unwrap().remove(run);
    }
}
