//! The idle timer of a conversation root that finished its turn: when its prompt cache
//! is about to expire, summarize the history from the cache's own prefix instead of
//! letting the next request pay for it in full.
//!
//! One `IdleWait` belongs to one wait for input. It is armed from what the last
//! successful request recorded (its send time, its route and its settled answer) and from
//! the moment the run began to wait. Everything here only decides *whether* and *when*;
//! the compaction itself is `compaction::compact_idle`.
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use event_bus::CompactionReason;
use tokio::sync::watch;

use super::LoopState;
use crate::btw::BtwSnapshot;
use crate::compaction;
use crate::idle_compaction::{
    IdleClock, IdleSettings, MIN_IDLE_WAIT, ThreadArchive, ThreadArchiveAuthority,
};
use crate::runtime::PublicationToken;

/// The request that ended the last turn, as the loop saw it settle. The raw history
/// length and checkpoint count tie the snapshot to the context it was taken from: any
/// later message or compaction makes them differ.
#[derive(Debug, Clone, Copy)]
pub(super) struct Settled {
    pub(super) generation: u64,
    pub(super) raw_len: usize,
    pub(super) checkpoints: usize,
}

pub(super) enum IdleEvent {
    /// The reserved deadline has passed on the monotonic clock.
    Due,
    /// The live settings changed; the reservation must be decided again.
    Settings,
    /// A saved sidebar change may have archived this thread.
    Archive,
}

struct Reservation {
    delay_minutes: u32,
    threshold_percent: u32,
    /// Wall-clock time of the planned send (Unix milliseconds), taken once when the
    /// reservation was made. It is what a client shows; the send itself is decided by the
    /// monotonic timer and the checks at the deadline.
    due_unix_ms: u64,
}

struct ArchiveWatch {
    authority: Arc<dyn ThreadArchiveAuthority>,
    changes: watch::Receiver<u64>,
    thread_id: String,
}

pub(super) struct IdleWait {
    clock: Arc<dyn IdleClock>,
    settings: watch::Receiver<Arc<IdleSettings>>,
    snapshot: Arc<BtwSnapshot>,
    settled: Settled,
    archive: ArchiveWatch,
    /// Monotonic reading when the run began to wait.
    entered: Duration,
    /// One attempt per wait, whatever its outcome; an archived thread never gets one.
    attempted: bool,
    reservation: Option<Reservation>,
    sleep: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    /// This execution's display slot and what it holds now.
    publication: PublicationToken,
    published: Option<u64>,
}

impl Drop for IdleWait {
    /// The wait ends with its execution's turn: nothing is reserved any more.
    fn drop(&mut self) {
        if self.published.take().is_some() {
            self.publication.set_idle_compact_due(None);
        }
    }
}

impl IdleWait {
    pub(super) async fn next(&mut self) -> IdleEvent {
        let sleep = &mut self.sleep;
        let settings = &mut self.settings;
        let archive = &mut self.archive.changes;
        tokio::select! {
            biased;
            () = async {
                match sleep.as_mut() {
                    Some(sleep) => sleep.await,
                    None => std::future::pending().await,
                }
            } => IdleEvent::Due,
            changed = settings.changed() => {
                if changed.is_err() {
                    std::future::pending::<()>().await;
                }
                IdleEvent::Settings
            }
            changed = archive.changed() => {
                if changed.is_err() {
                    std::future::pending::<()>().await;
                }
                IdleEvent::Archive
            }
        }
    }
}

pub(super) async fn next_event(wait: &mut Option<IdleWait>) -> IdleEvent {
    match wait {
        Some(wait) => wait.next().await,
        None => std::future::pending().await,
    }
}

/// When the idle summary is sent, or `None` for "not at all".
///
/// `sent` is when the last successful request was handed over and `delay` the effective
/// idle delay of its route, so the cache is warm until `sent + delay`. The summary waits
/// until the run has been idle for [`MIN_IDLE_WAIT`] but is never sent more than the late
/// tolerance after the cache's end, and nothing is reserved once the cache ended.
pub(super) fn fire_at(
    sent: Duration,
    delay: Duration,
    entered: Duration,
    now: Duration,
) -> Option<Duration> {
    let cache_due = sent + delay;
    if now >= cache_due {
        return None;
    }
    let latest = cache_due + Duration::from_secs(config::IDLE_LATE_TOLERANCE_SECS);
    let fire_at = cache_due.max(entered + MIN_IDLE_WAIT);
    (fire_at <= latest).then_some(fire_at)
}

impl LoopState {
    /// Which runs may idle-compact: a live conversation root. Background children and
    /// lanes working elsewhere do not matter; whether the thread is archived is asked
    /// separately, from the host.
    fn idle_root_eligible(&self) -> bool {
        self.task.config.conversation
            && self.task.config.interactive
            && self.task.parent.is_none()
            && self.benchmark.is_none()
    }

    /// Starts the idle wait of a turn that just completed, when this run can have one.
    pub(super) fn begin_idle_wait(&self) -> Option<IdleWait> {
        if !self.idle_root_eligible() {
            return None;
        }
        let settled = self.idle_settled?;
        let runtime = self.runtime()?;
        let authority = runtime.shared.idle_compaction.archive()?;
        let thread_id = runtime.thread_of_live_run(self.task.run_id)?;
        let snapshot = runtime.btw_snapshot(self.task.run_id).ok()?;
        if snapshot.generation() != settled.generation
            || snapshot.final_assistant().is_none()
            || !self.idle_settled_matches(settled)
        {
            return None;
        }
        // Subscribe before the first read: a change in between would otherwise be lost.
        let changes = authority.changes();
        let clock = runtime.idle_clock();
        let mut wait = IdleWait {
            entered: clock.monotonic(),
            settings: runtime.shared.idle_compaction.settings(),
            clock,
            snapshot,
            settled,
            archive: ArchiveWatch {
                authority,
                changes,
                thread_id,
            },
            attempted: false,
            reservation: None,
            sleep: None,
            publication: self.task.publication.clone(),
            published: None,
        };
        self.idle_evaluate(&mut wait);
        Some(wait)
    }

    /// Shows what the wait holds: the planned send time of its reservation, or nothing.
    /// Called once the reservation has been decided, never on a timer, so a client is
    /// told only when the plan changes.
    pub(super) fn idle_publish(&self, wait: &mut IdleWait) {
        let due = wait
            .reservation
            .as_ref()
            .map(|reservation| reservation.due_unix_ms);
        if wait.published == due {
            return;
        }
        wait.published = due;
        wait.publication.set_idle_compact_due(due);
        // The run's summary is read again on any non-fragment event; this one carries
        // the activity the run already has, so it moves nothing else.
        self.shared.bus.emit(event_bus::Event::new(
            event_bus::LifecycleEvent::RunProgress {
                compaction_operation_id: None,
                run_id: self.task.run_id.to_string(),
                activity: self.current_activity(),
                context: None,
            },
        ));
    }

    fn idle_settled_matches(&self, settled: Settled) -> bool {
        settled.raw_len == self.context.messages.len()
            && settled.checkpoints == self.context.checkpoints().len()
    }

    /// Decides again whether to wait for a deadline, from the live settings and the
    /// request that was sent. A reservation the settings still agree with is kept as it
    /// is, so a re-evaluation never moves or revives a deadline.
    pub(super) fn idle_evaluate(&self, wait: &mut IdleWait) {
        self.idle_reserve(wait);
        self.idle_publish(wait);
    }

    fn idle_reserve(&self, wait: &mut IdleWait) {
        let settings = Arc::clone(&wait.settings.borrow_and_update());
        if wait.attempted {
            wait.sleep = None;
            wait.reservation = None;
            return;
        }
        let Some(delay_minutes) = settings.delay_minutes(wait.snapshot.origin()) else {
            wait.sleep = None;
            wait.reservation = None;
            return;
        };
        let threshold_percent = settings.idle.threshold_percent;
        if wait.reservation.as_ref().is_some_and(|reservation| {
            reservation.delay_minutes == delay_minutes
                && reservation.threshold_percent == threshold_percent
        }) {
            return;
        }
        wait.sleep = None;
        wait.reservation = None;
        let delay = Duration::from_secs(u64::from(delay_minutes) * 60);
        let Some(fire_at) = fire_at(
            wait.snapshot.sent().monotonic,
            delay,
            wait.entered,
            wait.clock.monotonic(),
        ) else {
            return;
        };
        if !wall_elapsed_within(wait, delay)
            || !self.idle_context_ready(wait, threshold_percent)
            || !archive_active(wait)
        {
            return;
        }
        wait.sleep = Some(wait.clock.sleep_until(fire_at));
        let until_fire = fire_at.saturating_sub(wait.clock.monotonic());
        let due_unix_ms = wait
            .clock
            .wall()
            .checked_add(until_fire)
            .and_then(|due| due.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |due| u64::try_from(due.as_millis()).unwrap_or(u64::MAX));
        wait.reservation = Some(Reservation {
            delay_minutes,
            threshold_percent,
            due_unix_ms,
        });
    }

    /// Everything about the conversation itself that must hold, at reservation and again
    /// at the deadline.
    fn idle_context_ready(&self, wait: &IdleWait, threshold_percent: u32) -> bool {
        if !self.idle_settled_matches(wait.settled) || !self.idle_snapshot_matches_context(wait) {
            return false;
        }
        let origin = wait.snapshot.origin();
        // The next request must go where the frozen one went: same member, same speed and
        // Daybreak, and a profile that still resolves to the same connection and credential.
        if compaction::selected_model(self) != format!("{}/{}", origin.profile, origin.model_id)
            || compaction::selected_attributes(self, None) != origin.attributes
            || origin.connection.is_none()
            || self.shared.model.idle_connection(&origin.profile) != origin.connection
        {
            return false;
        }
        if compaction::policy::guard_decision(&self.compaction, &self.shared.compaction).is_some() {
            return false;
        }
        // A summary the SDK backend takes (the host's own, 6b-I) reads the typed data of its own
        // earlier checkpoints, never a text it would have to trust, and is made only once the
        // request that follows the previous one has been answered.
        let checkpoints_readable = if origin.resident_sdk {
            !self.compaction.restart_b_pending
                && compaction::idle::sdk_checkpoints_are_readable(&self.context)
        } else {
            compaction::idle::checkpoints_are_ordinary_text(&self.context)
        };
        // The SDK's own cut keeps no recent tail (a new session is given user input only), so
        // the retention target does not decide whether there is something to replace.
        let keep_recent_tokens = if origin.resident_sdk {
            0
        } else {
            self.shared.compaction.keep_recent_tokens
        };
        if !checkpoints_readable
            || !compaction::idle::has_safe_cut(&self.context, keep_recent_tokens)
        {
            return false;
        }
        let visible = self.context.visible_messages();
        let estimated = self.estimated_context_tokens(&visible);
        let (window, _) = self.resolved_context_window();
        u128::from(estimated) * 100 >= u128::from(window) * u128::from(threshold_percent)
    }

    /// The snapshot froze the request whose answer ends this context: what it sent plus
    /// its final answer is exactly the history the run now holds.
    fn idle_snapshot_matches_context(&self, wait: &IdleWait) -> bool {
        let visible = self.context.visible_messages();
        let sent = wait.snapshot.request_messages();
        visible.len() == sent.len() + 1
            && wait
                .snapshot
                .final_assistant()
                .is_some_and(|answer| visible.last() == Some(answer))
    }

    /// Whether anything that needs this run's attention is already waiting. When it is
    /// unclear, the answer is yes: an idle summary never starts on a doubtful state.
    pub(super) fn idle_attention_pending(
        &self,
        quiesce: &watch::Receiver<u64>,
        deliveries: &watch::Receiver<u64>,
        answers: &watch::Receiver<u64>,
    ) -> bool {
        let input = self.channels.user_inbox.status();
        let unseen = |changed: Result<bool, watch::error::RecvError>| changed.unwrap_or(true);
        input.pending != 0
            || input.next_turn_requested
            || input.closed
            || self.channels.user_inbox.sealed()
            || self.has_pending_user_messages()
            || self.interrupted().is_some()
            || !self.task.mailbox.is_empty()
            || *self.channels.compact_rx.borrow() > self.compaction.last_handled_gen
            || unseen(quiesce.has_changed())
            || unseen(deliveries.has_changed())
            || unseen(answers.has_changed())
            || unseen(self.channels.mailbox_version_rx.has_changed())
            || unseen(self.channels.cancel_rx.has_changed())
            || self.runtime().is_none_or(|runtime| {
                let run = self.task.run_id;
                runtime.has_unanswered_questions(run)
                    || runtime
                        .pending_approvals()
                        .iter()
                        .any(|approval| approval.run_id == run.to_string())
            })
    }

    /// A saved sidebar change may have archived the thread: an archived thread's
    /// reservation is dropped for good, whatever happens to the archive afterwards.
    pub(super) fn idle_archive_changed(&self, wait: &mut IdleWait) {
        let archived =
            wait.archive.authority.state(&wait.archive.thread_id) == ThreadArchive::Archived;
        if archived {
            wait.attempted = true;
            wait.sleep = None;
            wait.reservation = None;
        }
        self.idle_publish(wait);
    }

    /// Everything that is decided without waiting, evaluated right before a send.
    fn idle_dispatch_ready(&self, wait: &IdleWait, reservation: &Reservation) -> bool {
        // A suspend can wake the timer long after the cache expired. Sending then would
        // pay the full price for nothing.
        let delay = Duration::from_secs(u64::from(reservation.delay_minutes) * 60);
        if wait.clock.monotonic() < wait.entered + MIN_IDLE_WAIT
            || !wall_elapsed_within(wait, delay)
        {
            return false;
        }
        let still_valid = {
            let settings = Arc::clone(&wait.settings.borrow());
            settings.delay_minutes(wait.snapshot.origin()) == Some(reservation.delay_minutes)
                && settings.idle.threshold_percent == reservation.threshold_percent
        };
        still_valid
            && self.idle_context_ready(wait, reservation.threshold_percent)
            && archive_active(wait)
    }

    /// The deadline passed: compact, unless the run must attend to something instead.
    pub(super) async fn idle_due(
        &mut self,
        wait: &mut IdleWait,
        quiesce: &watch::Receiver<u64>,
        deliveries: &watch::Receiver<u64>,
        answers: &watch::Receiver<u64>,
    ) {
        wait.sleep = None;
        let Some(reservation) = wait.reservation.take() else {
            return;
        };
        wait.attempted = true;
        // Whatever follows, the planned time is spent: a client stops counting down.
        self.idle_publish(wait);
        if !self.idle_dispatch_ready(wait, &reservation) {
            return;
        }
        // The frozen client must still resolve the scope the request carried (which also
        // finishes any token refresh before the fence exists), and the profile must still
        // resolve, now, to the same connection and the same scope: a re-login under an
        // unchanged credential reference changes only the latter. A model that cannot say
        // is a no. These awaits come before the fence, so dropping them loses nothing.
        let origin = wait.snapshot.origin();
        let current = match &origin.connection {
            Some(connection) => {
                self.shared
                    .model
                    .idle_connection_unchanged(
                        &origin.profile,
                        connection,
                        wait.snapshot.frozen_request(),
                    )
                    .await
            }
            None => false,
        };
        if !current || !wait.snapshot.scope_unchanged().await {
            return;
        }
        // Time, settings, archive and the conversation may have moved while awaiting.
        if !self.idle_dispatch_ready(wait, &reservation) {
            return;
        }
        let Some(runtime) = self.runtime() else {
            return;
        };
        let fence = runtime.shared.idle_compaction.new_fence();
        let inbox = Arc::clone(&self.channels.user_inbox);
        // The fence is published before the last look at the inputs, so an input that
        // starts later cancels it and one that already started is seen here.
        if !inbox.begin_idle(&fence, || {
            self.idle_attention_pending(quiesce, deliveries, answers)
        }) {
            return;
        }
        let reason = CompactionReason::Idle {
            delay_minutes: reservation.delay_minutes,
            threshold_percent: reservation.threshold_percent,
        };
        let snapshot = Arc::clone(&wait.snapshot);
        let result = compaction::compact_idle(
            self,
            reason,
            compaction::IdleRun {
                snapshot: &snapshot,
                fence,
            },
        )
        .await;
        inbox.end_idle();
        self.activity(event_bus::RunActivity::User);
        match result {
            Ok(outcome) => {
                self.idle_settled = None;
                tracing::info!(
                    estimated_tokens_before = outcome.estimated_tokens_before,
                    estimated_tokens_after = outcome.estimated_tokens_after,
                    "idle compaction committed"
                );
            }
            Err(error) => tracing::info!(%error, "idle compaction did not commit"),
        }
    }
}

/// Whether the host confirms the thread is not archived. Anything else, including an
/// answer that cannot be read, is a no.
fn archive_active(wait: &IdleWait) -> bool {
    wait.archive.authority.state(&wait.archive.thread_id) == ThreadArchive::Active
}

/// Whether the suspend-inclusive clock agrees that the request is still younger than its
/// delay plus the tolerance. A clock that went backwards proves nothing, so it fails.
fn wall_elapsed_within(wait: &IdleWait, delay: Duration) -> bool {
    let tolerance = Duration::from_secs(config::IDLE_LATE_TOLERANCE_SECS);
    wait.clock
        .wall()
        .duration_since(wait.snapshot.sent().wall)
        .is_ok_and(|elapsed| elapsed <= delay + tolerance)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(value: u64) -> Duration {
        Duration::from_secs(value)
    }

    // Given: a 4 minute delay and a request sent one minute before the run went idle
    // When: the fire time is planned
    // Then: it is the end of the cache, three minutes after the run went idle
    #[test]
    fn fires_at_the_end_of_the_cache_when_it_is_far_enough_away() {
        let fire = fire_at(secs(0), secs(240), secs(60), secs(60));

        assert_eq!(fire, Some(secs(240)));
    }

    // Given: the cache ends 45 seconds after the run went idle
    // When: the fire time is planned
    // Then: the summary waits for the minimum idle time, 15 seconds after the cache end
    #[test]
    fn waits_for_the_minimum_idle_time_inside_the_tolerance() {
        let fire = fire_at(secs(0), secs(240), secs(195), secs(195));

        assert_eq!(fire, Some(secs(255)));
    }

    // Given: the cache ends 20 seconds after the run went idle
    // When: the fire time is planned
    // Then: waiting a minute would pass the tolerance, so nothing is reserved
    #[test]
    fn skips_when_the_minimum_idle_time_passes_the_tolerance() {
        assert_eq!(fire_at(secs(0), secs(240), secs(220), secs(220)), None);
    }

    // Given: the cache ends exactly 30 seconds after the run went idle
    // When: the fire time is planned
    // Then: the minimum idle time ends at the tolerance limit, which is still allowed;
    // one second less cache is not
    #[test]
    fn the_tolerance_limit_itself_is_allowed() {
        assert_eq!(
            fire_at(secs(0), secs(240), secs(210), secs(210)),
            Some(secs(270))
        );
        assert_eq!(fire_at(secs(0), secs(240), secs(211), secs(211)), None);
    }

    // Given: the run goes idle at or after the end of the cache
    // When: the fire time is planned
    // Then: nothing is reserved
    #[test]
    fn an_expired_cache_is_never_revived() {
        assert_eq!(fire_at(secs(0), secs(240), secs(240), secs(240)), None);
        assert_eq!(fire_at(secs(0), secs(240), secs(100), secs(241)), None);
    }
}
