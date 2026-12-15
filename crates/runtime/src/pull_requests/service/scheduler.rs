//! The loop that decides when each tracked pull request is fetched.
//!
//! It plans from the database, never from a copy: the links of unarchived threads and the
//! pending inheritances of derived threads. It sleeps until the earliest due time or until
//! something it plans from changes (a link, an unlink, an archive, a settings change, a
//! refresh, the end of a command that publishes), and wakes through [`Notify`](tokio::sync::Notify) and watch
//! channels, never by polling at a fixed rate. The one exception is a link that an explicit lane
//! close holds: a close can be cleared without any signal to this loop, so while one is seen the
//! plan is read again at the pending pace.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use event_bus::PullRequestAutoFixChange;
use storage::StorageError;
use storage::pull_requests::{InheritanceResolution, PullRequestKey, PullRequestState};
use tokio::time::Instant;

use super::flight::{Flight, Interest, Target};
use super::{Inner, KeyState, Stage};

#[cfg(test)]
mod tests;

/// Rows read per page of a listing.
const PAGE: usize = 200;

/// Most pending inheritances looked at in one round.
const MAX_CHILDREN_PER_ROUND: usize = 1_000;

/// A fetch the round found a reason for, before it is registered.
#[derive(Default)]
struct Candidate {
    interests: Vec<Interest>,
    /// The tracking threads the reason is about (empty when only a child waits).
    targets: Vec<Target>,
    child_waits: bool,
}

struct Plan {
    targets: Vec<Target>,
    /// For each key with stored facts: their `success_seq`, and whether they say merged or closed.
    stored: HashMap<PullRequestKey, (u64, bool)>,
    /// Pending inheritances: the child and the pull request it waits for.
    children: Vec<(String, PullRequestKey)>,
    /// An active link was seen that an explicit lane close holds out of `targets`. The close can be
    /// cleared at any time without a signal to this loop, so a round that saw one plans a recheck.
    held_by_close: bool,
}

pub(super) async fn run(inner: Arc<Inner>) {
    let mut settings = inner.settings.subscribe();
    let mut shutdown = inner.shutdown.subscribe();
    let mut applied = *settings.borrow();
    let mut announced = 0;
    let mut producer_changes = inner.producers.subscribe_admission();
    loop {
        if *shutdown.borrow() {
            break;
        }
        let Some(producer) = inner.producers.try_enter() else {
            tokio::select! { _ = producer_changes.changed() => (), _ = shutdown.changed() => () }
            continue;
        };
        let config = *settings.borrow_and_update();
        // Whatever woke the loop, new settings are applied once: judged by the value, not by
        // which branch of the select won.
        if config != applied {
            inner.apply_new_settings();
            applied = config;
        }
        let changes = inner.auto_fix_switch_changes.load(Ordering::SeqCst);
        if changes != announced {
            announced = changes;
            inner.announce_global_auto_fix().await;
        }
        let due = if config.enabled {
            inner.round().await
        } else {
            None
        };
        drop(producer);
        tokio::select! {
            _ = producer_changes.changed() => {}
            () = inner.wake.notified() => {}
            changed = settings.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = sleep_until(due) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

fn earlier(current: Option<Instant>, candidate: Instant) -> Option<Instant> {
    Some(current.map_or(candidate, |current| current.min(candidate)))
}

fn plan_blocking(inner: &Inner) -> Result<Plan, StorageError> {
    let mut targets = Vec::new();
    let mut held_by_close = false;
    let mut after = 0;
    loop {
        let page = inner.storage.classified_pull_request_links(after, PAGE)?;
        held_by_close |= page.held;
        for link in page.monitored {
            targets.push(Target {
                thread_id: link.thread_id,
                key: link.key,
                link_id: link.link_id,
                link_revision: link.link_revision,
            });
        }
        match page.last_link_id {
            Some(last) if page.full => after = last,
            _ => break,
        }
    }
    let mut stored = HashMap::new();
    for target in &targets {
        if stored.contains_key(&target.key) {
            continue;
        }
        if let Some(snapshot) = inner.storage.pull_request_snapshot(&target.key)?
            && let Some(facts) = snapshot.facts
        {
            stored.insert(
                target.key.clone(),
                (snapshot.success_seq, facts.state != PullRequestState::Open),
            );
        }
    }
    let mut children = Vec::new();
    let mut cursor = None;
    loop {
        let page = inner
            .storage
            .pending_pull_request_inheritances(cursor.take(), PAGE)?;
        let full = page.len() == PAGE;
        for record in &page {
            children.push((record.child_thread_id.clone(), record.key.clone()));
        }
        if !full || children.len() >= MAX_CHILDREN_PER_ROUND {
            break;
        }
        cursor = page
            .last()
            .map(storage::pull_requests::InheritanceRecord::cursor);
    }
    Ok(Plan {
        targets,
        stored,
        children,
        held_by_close,
    })
}

impl Inner {
    /// New intervals apply to what is waiting: every pull request that was waiting for its next
    /// poll is fetched again now (failures keep counting), and from then on at the new pace.
    fn apply_new_settings(&self) {
        let now = Instant::now();
        let mut state = self.lock();
        for entry in state.keys.values_mut() {
            if entry.next_due.is_some() {
                entry.next_due = Some(now);
            }
        }
    }

    /// The `[pull_requests] auto_fix_enabled` switch changed: every thread with an active link
    /// shows it (the bar's "Off by settings"), so each one is told to read its state again.
    /// The scheduler runs this, not `update_settings`, which is synchronous and may be called
    /// from outside the runtime; `update_settings` only counts the change, so none is lost.
    /// Archived and deleted threads show nothing and read it on restore.
    async fn announce_global_auto_fix(&self) {
        let mut after = 0;
        loop {
            let storage = self.storage.clone();
            let page = match self
                .blocking(move || storage.active_pull_request_links(after, PAGE))
                .await
            {
                Ok(Ok(page)) => page,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "auto fix switch change could not be announced");
                    return;
                }
                Err(error) => {
                    tracing::warn!(%error, "auto fix switch change could not be announced");
                    return;
                }
            };
            let full = page.len() == PAGE;
            for link in page {
                after = link.link_id;
                self.announce_auto_fix(
                    &link.thread_id,
                    link.link_revision,
                    PullRequestAutoFixChange::Settings,
                )
                .await;
            }
            if !full {
                return;
            }
        }
    }

    /// One planning round: starts what is due and returns when the next thing is.
    async fn round(self: &Arc<Self>) -> Option<Instant> {
        let config = self.config();
        // The boundary is fixed before the database is read: what is registered after it may
        // belong to a link the plan below predates, and is kept.
        let boundary = self.lock().tick();
        let planner = Arc::clone(self);
        let plan = match self.blocking(move || plan_blocking(&planner)).await {
            Ok(Ok(plan)) => plan,
            Ok(Err(error)) => {
                tracing::warn!(%error, "pull request tracking could not be planned");
                return Some(Instant::now() + Duration::from_secs(config.pending_poll_seconds));
            }
            Err(error) => {
                tracing::warn!(%error, "pull request tracking could not be planned");
                return Some(Instant::now() + Duration::from_secs(config.pending_poll_seconds));
            }
        };
        self.run_stage_hook(Stage::Planned);
        #[cfg(test)]
        self.wait_at_stage(Stage::Planned).await;
        // Planning waited on the database: tracking may have been switched off meanwhile, and then nothing is started from this plan.
        if !self.config().enabled {
            return None;
        }
        let now = Instant::now();
        let held_by_close = plan.held_by_close;
        let live: HashSet<Target> = plan.targets.iter().cloned().collect();
        let mut earliest = self.coordinate(&plan.targets).await;
        let mut groups: HashMap<PullRequestKey, Vec<Target>> = HashMap::new();
        for target in plan.targets {
            groups.entry(target.key.clone()).or_default().push(target);
        }
        let mut start = Vec::new();
        let mut resolve = Vec::new();
        {
            let mut state = self.lock();
            state.settle_plan(boundary, &live);
            // A key stays while a thread tracks it, a fetch of it is under way, or a child waits
            // for it: the failure state of a pull request is one, whoever asks.
            let mut needed: HashSet<PullRequestKey> = state.flights.keys().cloned().collect();
            needed.extend(groups.keys().cloned());
            needed.extend(plan.children.iter().map(|(_, key)| key.clone()));
            state.keys.retain(|key, _| needed.contains(key));
            for (key, targets) in groups {
                let forced = targets
                    .iter()
                    .any(|target| state.forced.contains(&target.thread_id));
                // A request counts only when this plan holds the very link it was made for; a
                // plan read before a relink says nothing about the new one.
                let requested = state.requested(&targets);
                let (stored_seq, terminal) = plan.stored.get(&key).copied().unwrap_or((0, false));
                let entry = state
                    .keys
                    .entry(key.clone())
                    .or_insert_with(|| KeyState::new(now, terminal, stored_seq));
                // The stored snapshot is the word of every fetch: a merge or a reopening stored
                // meanwhile is honoured when it is newer than what this entry has adopted. An older
                // read (the plan is older than a fetch this process finished meanwhile) is not.
                if stored_seq > entry.adopted_seq {
                    entry.adopted_seq = stored_seq;
                    if entry.terminal != terminal {
                        entry.terminal = terminal;
                        entry.next_due = if terminal { None } else { Some(now) };
                    }
                }
                // A push that finished does not wake a pull request that is done: only one still
                // open is fetched again for it.
                if forced && !entry.terminal {
                    entry.next_due = Some(now);
                }
                let next_due = entry.next_due;
                let interests: Vec<Interest> =
                    targets.iter().cloned().map(Interest::Thread).collect();
                if let Some(flight) = state.flights.get(&key).cloned() {
                    state.join_flight(&key, &flight, interests);
                    continue;
                }
                match next_due {
                    _ if requested => start.push((key, interests, targets)),
                    Some(due) if due <= now => start.push((key, interests, targets)),
                    Some(due) => earliest = earlier(earliest, due),
                    None => {}
                }
            }
            state.forced.clear();
            let pending = Duration::from_secs(config.pending_poll_seconds);
            let live_children: HashSet<&String> =
                plan.children.iter().map(|(child, _)| child).collect();
            state
                .inheritance_due
                .retain(|child, _| live_children.contains(child));
            for (child, key) in plan.children {
                if state.resolving.contains(&child) {
                    continue;
                }
                if let Some(due) = state.inheritance_due.get(&child)
                    && *due > now
                {
                    earliest = earlier(earliest, *due);
                    continue;
                }
                // A pull request that failed to be fetched is tried again when its backoff
                // ends, for the children that wait for it as for the threads that track it.
                if let Some(entry) = state.keys.get(&key)
                    && entry.failures > 0
                    && let Some(due) = entry.backoff_until
                    && due > now
                {
                    earliest = earlier(earliest, due);
                    continue;
                }
                state.resolving.insert(child.clone());
                state.inheritance_due.insert(child.clone(), now + pending);
                resolve.push((child, key));
            }
        }
        // One fetch per pull request, started with every party that waits for it.
        let mut fetches: HashMap<PullRequestKey, Candidate> = HashMap::new();
        for (key, interests, targets) in start {
            fetches.insert(
                key,
                Candidate {
                    interests,
                    targets,
                    child_waits: false,
                },
            );
        }
        for (child, key) in &resolve {
            let candidate = fetches.entry(key.clone()).or_default();
            candidate.child_waits = true;
            candidate.interests.push(Interest::Child {
                child: child.clone(),
            });
        }
        #[cfg(test)]
        self.wait_at_stage(Stage::StartPlanned).await;
        // The state lock was released since the reasons above were found. The reason of the
        // threads is looked at again where the flight is registered, so a fetch that served them
        // meanwhile is not repeated; a waiting child needs a fetch whatever happened.
        let flights: HashMap<PullRequestKey, Arc<Flight>> = fetches
            .into_iter()
            .filter_map(|(key, candidate)| {
                let Candidate {
                    interests,
                    targets,
                    child_waits,
                } = candidate;
                let flight = self.start_if(key.clone(), interests, |state| {
                    child_waits
                        || (!targets.is_empty()
                            && (state.requested(&targets)
                                || state
                                    .keys
                                    .get(&key)
                                    .and_then(|entry| entry.next_due)
                                    .is_some_and(|due| due <= now)))
                })?;
                Some((key, flight))
            })
            .collect();
        for (child, key) in resolve {
            if let Some(flight) = flights.get(&key) {
                self.spawn_resolution(child, Arc::clone(flight));
            }
        }
        // A lane's close pauses its link without ending it: look again at the pending pace, so a
        // close cleared meanwhile brings the link back with no signal of its own.
        if held_by_close {
            earliest = earlier(
                earliest,
                Instant::now() + Duration::from_secs(config.pending_poll_seconds),
            );
        }
        #[cfg(test)]
        self.run_stage_hook(Stage::RoundDecided);
        earliest
    }

    fn spawn_resolution(self: &Arc<Self>, child: String, flight: Arc<Flight>) {
        let inner = Arc::clone(self);
        self.tasks.spawn(async move {
            let result = inner.resolve_child_in(child.clone(), flight).await;
            let pending = Duration::from_secs(inner.config().pending_poll_seconds);
            {
                let mut state = inner.lock();
                state.resolving.remove(&child);
                match &result {
                    Ok(InheritanceResolution::Pending(_)) | Err(_) => {
                        state
                            .inheritance_due
                            .insert(child, Instant::now() + pending);
                    }
                    Ok(_) => {
                        state.inheritance_due.remove(&child);
                    }
                }
            }
            if let Err(error) = &result {
                tracing::debug!(%error, "a pending pull request inheritance stays pending");
            }
            inner.wake.notify_one();
        });
    }
}
