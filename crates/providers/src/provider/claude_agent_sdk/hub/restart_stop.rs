//! The stop of the resident SDK sessions for a clean stop of the core (#1763).
//!
//! The stop has three steps. [`begin_restart_stop`] raises a latch under the session table's
//! lock: nothing is taken from the table afterwards, and the runs that held a slot at that
//! moment are the stop's targets. [`RestartStopping::finish`] then replaces every slot by a
//! [`Slot::Stopping`] marker, retires the process tree of each idle session (kill-first, tree
//! observed gone) and keeps the confirmed sessions with the reservation that owns their marker.
//! [`RestartStop::release_holders`] finally records, run by run, that no core holds the
//! session any more; only after that are the sessions handed to their drop (a purge of an ended
//! run, the scratch directory) and the markers released.
//!
//! A run that is not confirmed (a request still in flight, a session that was gone, a tree that
//! could not be observed, a record that is not the one this core saved, a deadline that passed)
//! is returned as unconfirmed, and the caller leaves it out of the capture.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{
    DROP_RETIRE_DEADLINE, IN_FLIGHT, LinuxProc, RESTART_STOP, Reservation, RunSession, Slot,
    retire_source_override, table,
};
use crate::provider::claude_agent_sdk::store::Binding;

/// Whether the table holds the marker of a stop for `run_id`, that is, an owner that has not
/// handed the run's session to its drop yet.
pub(super) fn holds_stopping_marker(run_id: &str) -> bool {
    table()
        .as_ref()
        .is_some_and(|slots| matches!(slots.get(run_id), Some(Slot::Stopping)))
}

/// The targets of a stop, fixed when the latch was raised.
pub struct RestartStopping {
    targets: BTreeSet<String>,
    idle: usize,
    busy: usize,
    begun: std::time::Instant,
}

/// Raises the latch and fixes the targets, under the table's lock: from here on no request takes
/// a session, and a run that has none is never started again by this core.
pub fn begin_restart_stop() -> RestartStopping {
    let mut guard = table();
    RESTART_STOP.store(true, std::sync::atomic::Ordering::SeqCst);
    let slots = guard.get_or_insert_with(HashMap::new);
    let idle = slots
        .values()
        .filter(|slot| matches!(slot, Slot::Idle(_)))
        .count();
    RestartStopping {
        targets: slots.keys().cloned().collect(),
        idle,
        busy: slots.len() - idle,
        begun: std::time::Instant::now(),
    }
}

/// A session whose process tree was confirmed gone by this stop, with what is needed to release
/// its record. Dropped in the order the fields are declared: the session (which carries out an
/// end of the run that was published) goes before the reservation that owns the marker.
struct HolderRelease {
    session: Box<RunSession>,
    /// Only held: its drop releases the marker.
    _guard: Reservation,
    expected: Binding,
}

/// What [`RestartStopping::finish`] found. The sessions it holds are released by
/// [`Self::release_holders`], or handed to their drop when this is dropped.
pub struct RestartStop {
    unconfirmed: BTreeMap<String, String>,
    releases: Vec<HolderRelease>,
}

impl RestartStopping {
    /// Retires the process tree of each idle session of the targets, one after the other, until
    /// `deadline`. A session whose retirement was not started or not confirmed in time is
    /// returned as unconfirmed and left to its drop, which retires it again.
    pub async fn finish(self, deadline: tokio::time::Instant) -> RestartStop {
        let mut unconfirmed = BTreeMap::new();
        let mut taken = Vec::new();
        let (mut idle_at_take, mut busy_at_take) = (0_usize, 0_usize);
        {
            let mut guard = table();
            let slots = guard.get_or_insert_with(HashMap::new);
            for run in &self.targets {
                if !slots.contains_key(run) {
                    unconfirmed.insert(
                        run.clone(),
                        "the run's session was gone before it could be confirmed stopped"
                            .to_owned(),
                    );
                }
            }
            let runs: Vec<String> = slots.keys().cloned().collect();
            for run in runs {
                match slots.insert(run.clone(), Slot::Stopping) {
                    Some(Slot::Idle(session)) => {
                        idle_at_take += 1;
                        IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        taken.push((
                            session,
                            Reservation {
                                run_id: run,
                                armed: true,
                            },
                        ));
                    }
                    Some(Slot::Busy) => {
                        busy_at_take += 1;
                        unconfirmed.insert(
                            run,
                            "a request of the run still held its session when the core stopped"
                                .to_owned(),
                        );
                    }
                    Some(Slot::Stopping) | None => {
                        unconfirmed.insert(
                            run,
                            "the run's session was already being stopped".to_owned(),
                        );
                    }
                }
            }
        }
        let mut releases = Vec::new();
        for (mut session, guard) in taken {
            let run = session.identity.run_id.clone();
            if tokio::time::Instant::now() >= deadline {
                unconfirmed.insert(
                    run,
                    "the stop deadline passed before the session was retired".to_owned(),
                );
                drop(session);
                drop(guard);
                continue;
            }
            match session.retire_for_restart(deadline).await {
                Ok(()) => {
                    let expected = session.binding(std::process::id());
                    releases.push(HolderRelease {
                        session,
                        _guard: guard,
                        expected,
                    });
                }
                Err(reason) => {
                    unconfirmed.insert(run, reason);
                    drop(session);
                    drop(guard);
                }
            }
        }
        tracing::info!(
            target: "clean_stop",
            targets = self.targets.len(),
            idle_at_latch = self.idle,
            busy_at_latch = self.busy,
            idle_at_take,
            busy_at_take,
            missing = self.targets.len().saturating_sub(idle_at_take + busy_at_take),
            confirmed = releases.len(),
            unconfirmed = unconfirmed.len(),
            elapsed_ms = u64::try_from(self.begun.elapsed().as_millis()).unwrap_or(u64::MAX),
            "Claude Agent SDK sessions retired for the clean stop"
        );
        RestartStop {
            unconfirmed,
            releases,
        }
    }
}

impl RestartStop {
    /// The runs that are not confirmed stopped, with why.
    pub fn unconfirmed(&self) -> &BTreeMap<String, String> {
        &self.unconfirmed
    }

    /// The runs whose process tree this stop confirmed gone and whose record is not released yet.
    pub fn confirmed_runs(&self) -> Vec<String> {
        self.releases
            .iter()
            .map(|release| release.session.identity.run_id.clone())
            .collect()
    }

    /// Records, for each confirmed session, that no core holds it: the record is read, and only
    /// when it is the one this core saved after the session's last step is it rewritten with no
    /// holder. A record that is missing, unreadable, different or not writable leaves the run
    /// unconfirmed, and nothing is written for it. Synchronous file work: for a blocking worker.
    ///
    /// No write starts once `deadline` has passed; what was already written stays. Each session is
    /// then handed to its drop, and its marker released, after its record was written.
    ///
    /// # Errors
    /// The deadline passed before every record was released.
    pub fn release_holders(
        self,
        deadline: std::time::Instant,
    ) -> Result<BTreeMap<String, String>, String> {
        const EXPIRED: &str = "the stop deadline passed before the session records were released";
        let Self {
            mut unconfirmed,
            releases,
        } = self;
        let mut releases = releases.into_iter();
        while let Some(release) = releases.next() {
            if std::time::Instant::now() >= deadline {
                drop(release);
                drop(releases);
                return Err(EXPIRED.to_owned());
            }
            let run = release.session.identity.run_id.clone();
            let dir = release.session.record_dir().clone();
            match dir.read() {
                Ok(Some(found)) if found == release.expected => {
                    if std::time::Instant::now() >= deadline {
                        drop(release);
                        drop(releases);
                        return Err(EXPIRED.to_owned());
                    }
                    if let Err(error) = dir.write(&Binding { holder: 0, ..found }) {
                        tracing::warn!(%error, run, "the Claude Agent SDK session record could not be released");
                        unconfirmed
                            .insert(run, "the session record could not be released".to_owned());
                    }
                }
                _ => {
                    unconfirmed.insert(
                        run,
                        "the session record is missing, unreadable or not the one this core last saved"
                            .to_owned(),
                    );
                }
            }
            drop(release);
        }
        Ok(unconfirmed)
    }
}

impl RunSession {
    /// Kill-first retirement of the session for a stop of the core: its tree is taken, killed and
    /// observed gone, within `deadline`. The same retirement as a dropped session's, so the drop
    /// that follows finds the outcome kept and goes on to the scratch directory and the end of
    /// the run.
    ///
    /// # Errors
    /// The tree was not confirmed gone (it could not be observed, the kill failed, or `deadline`
    /// passed).
    async fn retire_for_restart(&mut self, deadline: tokio::time::Instant) -> Result<(), String> {
        const EXPIRED: &str = "the stop deadline passed before the session was retired";
        let run_id = self.identity.run_id.clone();
        let Some(bridge) = self.bridge.as_mut() else {
            return Err("the session's bridge was already taken".to_owned());
        };
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(EXPIRED.to_owned());
        }
        let budget = (deadline - now).min(DROP_RETIRE_DEADLINE);
        let retire = async {
            match retire_source_override(&run_id) {
                Some(source) => bridge.retire_with(&*source, budget).await,
                None => bridge.retire_with(&LinuxProc, budget).await,
            }
        };
        match tokio::time::timeout_at(deadline, retire).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err(EXPIRED.to_owned()),
        }
    }
}
