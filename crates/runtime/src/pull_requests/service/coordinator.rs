//! PR producer only: reserve -> bounded logs -> revalidate -> ready/shared outbox.
//! Delivery, durable Stop/guard adoption and receipts belong to the common driver.
use super::policy::eligible_facts;
use super::{Inner, PullRequestError, PullRequestService, Target};
use crate::pull_requests::LogRequest;
use event_bus::{PullRequestAutoFixChange, PullRequestEvent};
use std::sync::Arc;
use std::time::Duration;
use storage::pull_request_auto_fix::*;
use storage::pull_requests::{CheckConclusion, CheckStatus, PullRequestFacts, PullRequestSnapshot};
use storage::{StorageError, StorageHandle};
use tokio::time::Instant;

#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, PullRequestError>;

/// What the coordinator knows about where the shown head came from. Only a head the thread's
/// own agent published (a publishing success seen here, and the checkout at that head) is
/// `Agent`; everything else, including anything this process cannot tell, is `Unknown` and is
/// never sent automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadAttribution {
    Agent,
    Unknown,
}

pub(super) async fn observe_resumes(
    inner: Arc<Inner>,
    mut resumes: tokio::sync::watch::Receiver<u64>,
) {
    let mut shutdown = inner.shutdown.subscribe();
    if *shutdown.borrow() {
        return;
    }
    loop {
        tokio::select! {
            result = resumes.changed() => {
                if result.is_err() { break; }
                // Full durable-link rescan, not a per-GUI delta or authority token.
                inner.wake.notify_one();
            }
            _ = shutdown.changed() => break,
        }
    }
}

fn current(storage: &StorageHandle, target: &Target) -> Result<PullRequestSnapshot> {
    let thread = storage.pull_request_thread_state(&target.thread_id)?;
    let Some(link) = thread.link_at(target.link_revision) else {
        return Err(if thread.active_links.is_empty() {
            PullRequestError::NotLinked
        } else {
            PullRequestError::StaleRevision
        });
    };
    if link.key != target.key {
        return Err(PullRequestError::StaleRevision);
    }
    storage
        .pull_request_snapshot(&target.key)?
        .ok_or(PullRequestError::Ineligible)
}
fn allowed(storage: &StorageHandle, target: &Target) -> Result<bool> {
    Ok(!storage
        .lane_delivery_destination(target.thread_id.clone())?
        .is_some_and(|d| d.stopped)
        && !storage.pr_wake_guard(target.key.clone())?.suppressed)
}
fn valid_notice(
    inner: &Inner,
    target: &Target,
    notice: &PrNotice,
) -> Result<Option<(PullRequestFacts, Option<i64>)>> {
    let config = inner.config();
    if !config.enabled {
        return Ok(None);
    }
    let snapshot = match current(&inner.storage, target) {
        Ok(snapshot) => snapshot,
        Err(
            PullRequestError::NotLinked
            | PullRequestError::StaleRevision
            | PullRequestError::Deleted,
        ) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(facts) = snapshot.facts else {
        return Ok(None);
    };
    let auto = notice.mode == PrNoticeMode::Auto;
    if facts.head_sha != notice.head_sha || !eligible_facts(&facts, auto) {
        return Ok(None);
    }
    if auto {
        let policy = inner.storage.pr_auto_fix_state(target.key.clone())?;
        if !config.auto_fix_enabled
            || !policy.enabled
            || policy.policy_revision != notice.policy_revision
            || policy.budget_epoch != notice.budget_epoch
            || policy.destination_thread_id.as_deref() != Some(&target.thread_id)
            || policy.link_revision != Some(target.link_revision)
            || policy.used >= PR_AUTO_FIX_LIMIT
            || policy
                .cooldown_until_ns
                .is_some_and(|t| inner.clock.now_ns() < t)
        {
            return Ok(None);
        }
    }
    Ok(Some((facts, snapshot.fetched_at_ns)))
}

impl PullRequestService {
    /// Read the primary linked PR's durable policy, budget and cooldown without granting
    /// authority.
    ///
    /// # Errors
    /// No active link, or a storage error.
    pub async fn auto_fix_state(&self, thread: &str) -> Result<PrAutoFixState> {
        let storage = self.inner.storage.clone();
        let thread = thread.to_owned();
        self.inner
            .blocking(move || -> Result<_> {
                let link = storage
                    .pull_request_thread_state(&thread)?
                    .primary()
                    .cloned()
                    .ok_or(PullRequestError::NotLinked)?;
                Ok(storage.pr_auto_fix_state(link.key)?)
            })
            .await?
    }

    /// The coordinator's own classification of a head of link `link_revision`, for display. It
    /// reads what auto eligibility reads and decides nothing, and reads no database: the caller
    /// names the `success_seq` and `head_sha` of the facts it shows, so what is classified is what
    /// is shown. Attribution lives in this process only, so a restart that lost it and a head not
    /// yet classified both read `Unknown`.
    #[must_use]
    pub fn head_attribution_at(
        &self,
        thread: &str,
        link_revision: u64,
        success_seq: u64,
        head_sha: &str,
    ) -> HeadAttribution {
        if self
            .inner
            .lock()
            .attribution
            .agent(thread, link_revision, success_seq, head_sha)
        {
            HeadAttribution::Agent
        } else {
            HeadAttribution::Unknown
        }
    }

    /// Opt in/out without changing another thread's confirmed destination.
    /// Link and policy revisions are independent CAS values.
    ///
    /// # Errors
    /// Stale revisions, a missing link, or destination confirmation is required.
    pub async fn set_auto_fix(
        &self,
        thread: &str,
        link_revision: u64,
        policy_revision: u64,
        enabled: bool,
    ) -> Result<PrAutoFixState> {
        self.policy_change(
            thread,
            link_revision,
            policy_revision,
            None,
            PrPolicyAction::SetEnabled(enabled),
        )
        .await
    }
    /// Explicitly reset the budget and re-enable. Does not shorten cooldown or resume Stop.
    ///
    /// Like [`Self::change_auto_fix_destination`], a reset from a thread other than the one
    /// that has auto fix moves the destination here, so the UI confirms the exact previous
    /// destination first and names it in `confirmed_previous`; it is compared with the stored
    /// one and a mismatch is refused. `None` means no confirmation was given: only the thread
    /// that already is the destination (or a pull request with none) may reset then.
    ///
    /// # Errors
    /// As set_auto_fix. A changed previous destination is never silently overwritten.
    pub async fn reset_auto_fix_budget(
        &self,
        thread: &str,
        link_revision: u64,
        policy_revision: u64,
        confirmed_previous: Option<String>,
    ) -> Result<PrAutoFixState> {
        self.policy_change(
            thread,
            link_revision,
            policy_revision,
            confirmed_previous.map(Some),
            PrPolicyAction::ResetBudget,
        )
        .await
    }
    /// Move the destination after the UI confirms the exact previous destination.
    ///
    /// # Errors
    /// As set_auto_fix. A changed previous destination is never silently overwritten.
    pub async fn change_auto_fix_destination(
        &self,
        thread: &str,
        link_revision: u64,
        policy_revision: u64,
        confirmed_previous: Option<String>,
    ) -> Result<PrAutoFixState> {
        self.policy_change(
            thread,
            link_revision,
            policy_revision,
            Some(confirmed_previous),
            PrPolicyAction::SetEnabled(true),
        )
        .await
    }
    async fn policy_change(
        &self,
        thread: &str,
        revision: u64,
        expected: u64,
        confirmed: Option<Option<String>>,
        action: PrPolicyAction,
    ) -> Result<PrAutoFixState> {
        let inner = &self.inner;
        inner.enabled()?;
        let storage = inner.storage.clone();
        let thread_for_event = thread;
        let thread = thread.to_owned();
        let (result, target) = inner
            .write(move || -> Result<_> {
                let state = storage.pull_request_thread_state(&thread)?;
                let link = state
                    .link_at(revision)
                    .cloned()
                    .ok_or(PullRequestError::StaleRevision)?;
                if state.active_links.is_empty() {
                    return Err(PullRequestError::NotLinked);
                }
                let target = Target {
                    thread_id: thread.clone(),
                    key: link.key.clone(),
                    link_id: link.link_id,
                    link_revision: link.link_revision,
                };
                let previous = storage.pr_auto_fix_state(link.key.clone())?;
                let destination = match confirmed {
                    Some(destination) => destination,
                    None => {
                        if previous
                            .destination_thread_id
                            .as_ref()
                            .is_some_and(|d| d != &thread)
                            && !matches!(action, PrPolicyAction::SetEnabled(false))
                        {
                            return Err(StorageError::PrAutoFix(
                                PrAutoFixRejection::DestinationConfirmationRequired,
                            )
                            .into());
                        }
                        previous.destination_thread_id
                    }
                };
                let result = storage.update_pr_auto_fix_policy(PrPolicyUpdate {
                    key: link.key,
                    expected_policy_revision: expected,
                    expected_destination_thread_id: destination,
                    destination_thread_id: thread,
                    link_revision: revision,
                    action,
                })?;
                Ok((result, target))
            })
            .await??;
        // An explicit policy action completes its evaluation even when no GUI delta exists.
        let _ = inner.coordinate(&[target]).await;
        inner.wake.notify_one();
        inner
            .announce_auto_fix(thread_for_event, revision, PullRequestAutoFixChange::Policy)
            .await;
        Ok(result)
    }
    /// Reserve a manual notice now, including while other checks are pending. The returned
    /// ID is durable; preparation is driven independently of GUI diff events. No user authority
    /// or Resume is conferred by this API.
    ///
    /// # Errors
    /// Stale link/head, no known failure, stopped destination, or SHA conflict.
    pub async fn request_manual_notice(
        &self,
        thread: &str,
        revision: u64,
        expected_head: &str,
    ) -> Result<PrNotice> {
        let inner = &self.inner;
        inner.enabled()?;
        let state = inner.thread_state(thread).await?;
        if state.active_links.is_empty() {
            return Err(PullRequestError::NotLinked);
        }
        let link = state
            .link_at(revision)
            .cloned()
            .ok_or(PullRequestError::StaleRevision)?;
        let target = Target {
            thread_id: thread.to_owned(),
            key: link.key,
            link_id: link.link_id,
            link_revision: revision,
        };
        let head = expected_head.to_owned();
        let owner = Arc::clone(inner);
        let t = target.clone();
        let notice = inner
            .write(move || owner.reserve_notice(&t, PrNoticeMode::Manual, Some(&head)))
            .await??;
        // An explicit manual retry is an operator decision, not an automatic retry loop.
        inner.lock().attempted.remove(&(
            notice.notice_id.clone(),
            notice.policy_revision,
            notice.reservation_revision,
        ));
        inner.spawn_preparation(target, notice.clone());
        inner.wake.notify_one();
        inner
            .announce_auto_fix(thread, revision, PullRequestAutoFixChange::Requested)
            .await;
        Ok(notice)
    }

    /// Takes the one notification of each of the thread's pull requests having stopped at its
    /// limit.
    ///
    /// The decision and the claim are the service's, so any number of hosts and clients that
    /// ask for the same stop get it once: the stop must still stand for this budget epoch, the
    /// thread must still be the destination and its link the one the stop was told for, and
    /// the claim is a compare-and-set in storage. A link with nothing to tell (no stop, another
    /// destination, or the stop was already claimed) adds nothing. A link whose state cannot be
    /// decoded is skipped and counted in the second value, so the others are still told.
    ///
    /// Blocks on storage: call it from a blocking context.
    ///
    /// # Errors
    /// Storage failures other than a stored value that cannot be decoded.
    pub fn take_limit_notifications(&self, thread: &str) -> Result<(Vec<LimitNotice>, u32)> {
        let storage = &self.inner.storage;
        let mut notices = Vec::new();
        let mut skipped = 0_u32;
        for link in storage.pull_request_thread_state(thread)?.active_links {
            match self.take_limit_notification_of(thread, &link) {
                Ok(Some(notice)) => notices.push(notice),
                Ok(None) => {}
                Err(PullRequestError::Storage(error)) if error.is_data_decode_error() => {
                    skipped = skipped.saturating_add(1);
                }
                Err(error) => return Err(error),
            }
        }
        Ok((notices, skipped))
    }

    fn take_limit_notification_of(
        &self,
        thread: &str,
        link: &storage::pull_requests::PullRequestLink,
    ) -> Result<Option<LimitNotice>> {
        let storage = &self.inner.storage;
        let state = storage.pr_auto_fix_state(link.key.clone())?;
        let stopped = state.stop_reason.as_deref() == Some("limit_reached")
            && state.limit_reached_epoch == Some(state.budget_epoch)
            && state.destination_thread_id.as_deref() == Some(thread)
            && state.link_revision == Some(link.link_revision);
        if !stopped {
            return Ok(None);
        }
        let notice = LimitNotice {
            key: link.key.clone(),
            link_revision: link.link_revision,
            budget_epoch: state.budget_epoch,
        };
        let claim = PrLimitClaim {
            key: notice.key.clone(),
            thread_id: thread.to_owned(),
            link_revision: notice.link_revision,
            budget_epoch: notice.budget_epoch,
        };
        let claimed = storage.claim_pr_limit_notification(claim, self.inner.clock.now_ns())?;
        Ok(claimed.then_some(notice))
    }
}

/// A limit stop whose one notification this caller took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitNotice {
    pub key: storage::pull_requests::PullRequestKey,
    pub link_revision: u64,
    pub budget_epoch: u64,
}

impl Inner {
    /// Tells displays that the PR-wide auto fix state changed, after the change committed.
    /// Carries identities only; a display reads the stored state.
    pub(super) async fn announce_auto_fix(
        &self,
        thread: &str,
        link_revision: u64,
        reason: PullRequestAutoFixChange,
    ) {
        if let Ok(state) = self.thread_state(thread).await
            && let Some(link) = state.link_at(link_revision)
        {
            self.emit(PullRequestEvent::AutoFixChanged {
                thread_id: thread.to_owned(),
                link_revision: link.link_revision,
                transition_seq: state.transition_seq,
                pull_request: Self::reference(&link.key),
                reason,
            });
        }
    }
    fn reserve_notice(
        &self,
        target: &Target,
        mode: PrNoticeMode,
        expected: Option<&str>,
    ) -> Result<PrNotice> {
        let config = self.enabled()?;
        let snapshot = current(&self.storage, target)?;
        let facts = snapshot.facts.ok_or(PullRequestError::Ineligible)?;
        let auto = mode == PrNoticeMode::Auto;
        if expected.is_some_and(|sha| sha != facts.head_sha)
            || !eligible_facts(&facts, auto)
            || !allowed(&self.storage, target)?
        {
            return Err(PullRequestError::Ineligible);
        }
        if auto
            && !self.lock().attribution.agent(
                &target.thread_id,
                target.link_revision,
                snapshot.success_seq,
                &facts.head_sha,
            )
        {
            return Err(PullRequestError::Ineligible);
        }
        let policy = self.storage.pr_auto_fix_state(target.key.clone())?;
        Ok(self.storage.reserve_pr_notice(PrNoticeReservation {
            key: target.key.clone(),
            head_sha: facts.head_sha,
            mode,
            destination_thread_id: target.thread_id.clone(),
            link_revision: target.link_revision,
            expected_policy_revision: policy.policy_revision,
            success_seq: snapshot.success_seq,
            auto_fix_enabled: config.auto_fix_enabled,
            now_ns: self.clock.now_ns(),
        })?)
    }
    /// Run on every scheduler round: startup, Resume, new seq, policy/manual
    /// requests, and cooldown all reach this path, even when the GUI emitted no transition.
    pub(super) async fn coordinate(self: &Arc<Self>, targets: &[Target]) -> Option<Instant> {
        let mut next = None;
        for target in targets {
            let (storage, key) = (self.storage.clone(), target.key.clone());
            if let Ok(Ok(Some(snapshot))) = self
                .blocking(move || storage.pull_request_snapshot(&key))
                .await
                && let Some(facts) = snapshot.facts
            {
                let mut state = self.lock();
                if !state.flights.contains_key(&target.key) {
                    state.attribution.seed(
                        &target.thread_id,
                        target.link_revision,
                        snapshot.success_seq,
                        &facts.head_sha,
                    );
                }
            }
            let inner = Arc::clone(self);
            let t = target.clone();
            let scanned = self
                .write(move || -> Result<_> {
                    let policy = inner.storage.pr_auto_fix_state(t.key.clone())?;
                    let mut cursor = String::new();
                    let mut reserved = Vec::new();
                    loop {
                        let page = inner.storage.pr_notices(t.key.clone(), cursor.clone())?;
                        if page.is_empty() {
                            break;
                        }
                        cursor = page.last().unwrap().notice_id.clone();
                        for notice in page {
                            if notice.destination_thread_id.as_deref() != Some(&t.thread_id)
                                || !matches!(
                                    notice.phase,
                                    PrNoticePhase::Reserved | PrNoticePhase::Ready
                                )
                            {
                                continue;
                            }
                            if notice.link_revision != t.link_revision
                                || valid_notice(&inner, &t, &notice)?.is_none()
                            {
                                inner.storage.cancel_pr_notice_if_current(notice)?;
                            } else if notice.phase == PrNoticePhase::Reserved
                                && allowed(&inner.storage, &t)?
                            {
                                reserved.push(notice);
                            }
                        }
                    }
                    if policy.enabled
                        && inner.config().auto_fix_enabled
                        && policy.destination_thread_id.as_deref() == Some(&t.thread_id)
                        && policy.link_revision == Some(t.link_revision)
                        && let Ok(notice) = inner.reserve_notice(&t, PrNoticeMode::Auto, None)
                    {
                        reserved.push(notice);
                    }
                    Ok((policy, reserved))
                })
                .await;
            if let Ok(Ok((policy, reserved))) = scanned {
                if policy.enabled
                    && self.config().auto_fix_enabled
                    && let Some(until) = policy.cooldown_until_ns
                    && until > self.clock.now_ns()
                {
                    let wait = Duration::from_nanos(
                        until.saturating_sub(self.clock.now_ns()).max(0) as u64,
                    );
                    let due = Instant::now() + wait;
                    next = Some(next.map_or(due, |old: Instant| old.min(due)));
                }
                for notice in reserved {
                    self.spawn_preparation(target.clone(), notice);
                }
            }
        }
        next
    }
    fn spawn_preparation(self: &Arc<Self>, target: Target, notice: PrNotice) {
        if notice.phase != PrNoticePhase::Reserved {
            return;
        }
        {
            let mut state = self.lock();
            if state.preparing.contains(&notice.notice_id)
                || state.attempted.contains(&(
                    notice.notice_id.clone(),
                    notice.policy_revision,
                    notice.reservation_revision,
                ))
            {
                return;
            }
            state.preparing.insert(notice.notice_id.clone());
        }
        let inner = Arc::clone(self);
        self.tasks.spawn(async move {
            if let Err(error) = inner.prepare_notice(&target, &notice).await {
                tracing::warn!(%error, notice_id = %notice.notice_id, "PR notice preparation stopped");
            }
            inner.lock().preparing.remove(&notice.notice_id);
            #[cfg(test)]
            inner.run_stage_hook(super::Stage::PrPreparationFinished);
            inner.wake.notify_one();
        });
    }
    async fn prepare_notice(self: &Arc<Self>, target: &Target, notice: &PrNotice) -> Result<()> {
        let mut stopping = self.shutdown.subscribe();
        let _producer = tokio::select! { biased; _ = stopping.wait_for(|stop| *stop) => return Ok(()), permit = self.producers.enter() => { let Some(permit) = permit else { return Ok(()); }; permit } };
        let inner = Arc::clone(self);
        let (t, n) = (target.clone(), notice.clone());
        let facts = self.write(move || valid_notice(&inner, &t, &n)).await??;
        let Some((facts, observed_at_ns)) = facts else {
            return Ok(());
        };
        let (storage, t) = (self.storage.clone(), target.clone());
        if !self.blocking(move || allowed(&storage, &t)).await?? {
            return Ok(());
        }
        // No async wait between the final global check and starting the source.
        if !self.may_launch()
            || (notice.mode == PrNoticeMode::Auto && !self.config().auto_fix_enabled)
        {
            return Ok(());
        }
        self.lock().attempted.insert((
            notice.notice_id.clone(),
            notice.policy_revision,
            notice.reservation_revision,
        ));
        let failed_checks: Vec<_> = facts
            .checks
            .into_iter()
            .filter(|check| {
                check.status == CheckStatus::Completed
                    && matches!(
                        check.conclusion,
                        Some(
                            CheckConclusion::Failure
                                | CheckConclusion::TimedOut
                                | CheckConclusion::StartupFailure
                        )
                    )
            })
            .collect();
        let names = failed_checks
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>();
        let request = LogRequest::new(notice.key.clone(), &notice.head_sha, failed_checks);
        let mut shutdown = self.shutdown.subscribe();
        let bundle = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => return Ok(()),
            bundle = self.logs.fetch_failed_logs(&request) => bundle,
        };
        let payload = crate::lane_delivery::prepare_pr_notice_payload(
            notice,
            &names,
            &observed_at_ns.unwrap_or_default().to_string(),
            Some(&bundle),
        );
        let inner = Arc::clone(self);
        let (t, n) = (target.clone(), notice.clone());
        self.write(move || -> Result<()> {
            if valid_notice(&inner, &t, &n)?.is_some() {
                if inner
                    .storage
                    .ready_pr_notice_if_current(n, payload)?
                    .is_some()
                {
                    inner.delivery.schedule(&t.thread_id);
                }
            } else {
                inner.storage.cancel_pr_notice_if_current(n)?;
            }
            Ok(())
        })
        .await??;
        Ok(())
    }
}
