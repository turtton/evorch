//! Evaluation groups a run started, as sources of that run's targetless `wait`.
//!
//! The host that launches the evaluation processes decides when a group starts
//! and ends; this module only remembers, in process memory, which groups a run is
//! waiting for and which finished ones it has not been told about. Nothing here
//! is persisted: a restarted core begins with no sources, so an old group alone
//! never extends a wait.

use std::collections::HashMap;
use std::sync::Mutex;

use tokio::sync::watch;

use super::{AgentRuntime, RunId, RuntimeError, WeakAgentRuntime};

/// Finished groups one `wait` result reports.
pub(crate) const MAX_REPORTED: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    /// Finished and not yet shown to the run that started it.
    Unpresented,
}

struct Entry {
    group: String,
    phase: Phase,
    /// The internal input that carried the finished notice to the starter; the
    /// group is acknowledged when that input enters its context.
    input: Option<String>,
}

pub(crate) struct EvaluationWaits {
    groups: Mutex<HashMap<RunId, Vec<Entry>>>,
    version: watch::Sender<u64>,
}

impl Default for EvaluationWaits {
    fn default() -> Self {
        Self {
            groups: Mutex::default(),
            version: watch::channel(0).0,
        }
    }
}

/// What a run's `wait` sees of its evaluation groups.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct EvaluationSources {
    /// A group is still running, or a finished one is not yet shown.
    pub(crate) active: bool,
    /// Finished groups not yet shown, oldest first, at most [`MAX_REPORTED`].
    pub(crate) unpresented: Vec<String>,
}

impl EvaluationWaits {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<RunId, Vec<Entry>>) -> T) -> T {
        let mut groups = self
            .groups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut groups)
    }

    fn changed(&self) {
        self.version.send_modify(|version| *version += 1);
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    pub(crate) fn sources(&self, run: RunId) -> EvaluationSources {
        self.with(|groups| {
            let entries = groups.get(&run).map(Vec::as_slice).unwrap_or_default();
            EvaluationSources {
                active: !entries.is_empty(),
                unpresented: entries
                    .iter()
                    .filter(|entry| entry.phase == Phase::Unpresented)
                    .take(MAX_REPORTED)
                    .map(|entry| entry.group.clone())
                    .collect(),
            }
        })
    }

    fn begin(&self, run: RunId, group: &str) {
        self.with(|groups| {
            groups.entry(run).or_default().push(Entry {
                group: group.to_owned(),
                phase: Phase::Running,
                input: None,
            });
        });
        self.changed();
    }

    /// Mark a running group finished, remembering the input that carries its
    /// notice. A group already finished or released is left as it is.
    pub(crate) fn finish(&self, run: RunId, group: &str, input: Option<&str>) {
        let finished = self.with(|groups| {
            groups
                .get_mut(&run)
                .and_then(|entries| {
                    entries
                        .iter_mut()
                        .find(|entry| entry.group == group && entry.phase == Phase::Running)
                })
                .map(|entry| {
                    entry.phase = Phase::Unpresented;
                    entry.input = input.map(str::to_owned);
                })
                .is_some()
        });
        if finished {
            self.changed();
        }
    }

    /// Drop a group without finishing it: its watcher went away. Wakes a
    /// waiting run so it re-evaluates its sources.
    fn release(&self, run: RunId, group: &str) {
        self.with(|groups| {
            if let Some(entries) = groups.get_mut(&run) {
                entries.retain(|entry| entry.group != group);
                if entries.is_empty() {
                    groups.remove(&run);
                }
            }
        });
        self.changed();
    }

    /// The groups in `ids` were shown to `run` in a tool result.
    pub(crate) fn presented(&self, run: RunId, ids: &[String]) {
        self.with(|groups| {
            if let Some(entries) = groups.get_mut(&run) {
                entries.retain(|entry| {
                    entry.phase != Phase::Unpresented || !ids.contains(&entry.group)
                });
                if entries.is_empty() {
                    groups.remove(&run);
                }
            }
        });
    }

    /// The internal input `input` entered `run`'s context: the notice it carried
    /// is read, so its group needs no further mention.
    pub(crate) fn input_entered(&self, run: RunId, input: &str) {
        self.with(|groups| {
            if let Some(entries) = groups.get_mut(&run) {
                entries.retain(|entry| {
                    entry.phase != Phase::Unpresented || entry.input.as_deref() != Some(input)
                });
                if entries.is_empty() {
                    groups.remove(&run);
                }
            }
        });
    }

    /// Forget every run `live` rejects, so a run that is gone leaves nothing behind.
    pub(crate) fn retain_runs(&self, live: impl Fn(RunId) -> bool) {
        self.with(|groups| groups.retain(|run, _| live(*run)));
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.with(|groups| groups.is_empty())
    }
}

/// The finished-notice link between a delivered input and its group, handed to
/// the send so both become visible to the starter's `wait` as one step.
pub(crate) struct NoticeLink<'a> {
    pub(crate) waits: &'a EvaluationWaits,
    pub(crate) run: RunId,
    pub(crate) group: &'a str,
}

impl NoticeLink<'_> {
    /// Called under the send's enqueue step, before the input is queued, so a
    /// waiter woken by the input already sees the finished group.
    pub(crate) fn enqueue(&self, input: &str) {
        self.waits.finish(self.run, self.group, Some(input));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchState {
    Prepared,
    Active,
    Finished,
}

/// One evaluation group registered for the run that started it, until the group
/// finishes. Created inactive; [`Self::activate`] makes the group a wait source.
/// Dropping an active watch without finishing it releases the source and does
/// not fabricate a completion.
pub struct EvaluationGroupWatch {
    runtime: WeakAgentRuntime,
    starter: RunId,
    group: String,
    state: WatchState,
}

impl EvaluationGroupWatch {
    /// Make the group a source of the starting run's targetless `wait`.
    pub fn activate(&mut self) {
        if self.state == WatchState::Prepared
            && let Some(runtime) = self.runtime.upgrade()
        {
            runtime
                .shared
                .evaluation_waits
                .begin(self.starter, &self.group);
            self.state = WatchState::Active;
        }
    }

    /// The group's result is known and no notice is delivered: report it to the
    /// starting run's `wait` as finished.
    pub fn complete(mut self) {
        self.finish(None);
    }

    fn finish(&mut self, input: Option<&str>) {
        if self.state == WatchState::Active
            && let Some(runtime) = self.runtime.upgrade()
        {
            runtime
                .shared
                .evaluation_waits
                .finish(self.starter, &self.group, input);
        }
        self.state = WatchState::Finished;
    }
}

impl Drop for EvaluationGroupWatch {
    fn drop(&mut self) {
        if self.state == WatchState::Active
            && let Some(runtime) = self.runtime.upgrade()
        {
            runtime
                .shared
                .evaluation_waits
                .release(self.starter, &self.group);
        }
    }
}

impl AgentRuntime {
    /// Register an evaluation group, not yet a wait source, for `run`, the run
    /// that started it. Fallible preparation belongs here, before any process
    /// of the group starts.
    ///
    /// # Errors
    /// [`RuntimeError::UnknownRun`] for an unregistered run, or the deleted-run refusal.
    pub fn watch_evaluation_group(
        &self,
        run: RunId,
        group: &str,
    ) -> Result<EvaluationGroupWatch, RuntimeError> {
        let _retention_admission = self.retention_run_admission(run);
        self.deny_deleted_run(&run.to_string())?;
        {
            let runs = super::lock_runs(&self.shared.runs);
            if !runs.contains_key(&run) {
                return Err(super::unknown_run(run));
            }
            self.shared
                .evaluation_waits
                .retain_runs(|other| runs.contains_key(&other));
        }
        Ok(EvaluationGroupWatch {
            runtime: self.downgrade(),
            starter: run,
            group: group.to_owned(),
            state: WatchState::Prepared,
        })
    }

    /// Deliver the finished notice of `watch`'s group the way
    /// [`Self::deliver_notice`] delivers any host notice, and report the group
    /// to the starting run's `wait` as finished whether or not a run received
    /// the notice. When the starter itself receives it, the group is reported
    /// no later than the notice is queued.
    ///
    /// # Errors
    /// As [`Self::deliver_notice`]; the group is reported finished regardless.
    pub fn deliver_evaluation_notice(
        &self,
        mut watch: EvaluationGroupWatch,
        text: &str,
    ) -> Result<RunId, RuntimeError> {
        let link = NoticeLink {
            waits: &self.shared.evaluation_waits,
            run: watch.starter,
            group: &watch.group,
        };
        let delivered = self.deliver_notice_linked(watch.starter, text, Some(&link));
        watch.finish(None);
        delivered
    }
}

/// What a `wait` result tells the model once evaluation groups have finished.
pub(crate) fn evaluation_note(groups: &[String]) -> String {
    let calls: Vec<String> = groups
        .iter()
        .map(|group| format!("eval_report {{\"group\": \"{group}\"}}"))
        .collect();
    format!(
        "Evaluation finished: {}. Read each result once with {} and summarise it for the user. Do not poll eval_report; wait for anything still running.",
        groups.join(", "),
        calls.join(" and ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(n: u64) -> RunId {
        RunId::new(n)
    }

    #[test]
    fn a_group_is_active_until_its_finished_notice_is_shown() {
        let waits = EvaluationWaits::default();
        let starter = run(1);
        assert_eq!(waits.sources(starter), EvaluationSources::default());

        waits.begin(starter, "g");
        let running = waits.sources(starter);
        assert!(running.active && running.unpresented.is_empty());
        assert_eq!(waits.sources(run(2)), EvaluationSources::default());

        waits.finish(starter, "g", None);
        assert_eq!(waits.sources(starter).unpresented, ["g"]);
        // A second finish, or one for another run, changes nothing.
        waits.finish(starter, "g", Some("late"));
        waits.finish(run(2), "g", None);
        assert_eq!(waits.sources(starter).unpresented, ["g"]);

        waits.presented(starter, &["g".to_owned()]);
        assert_eq!(waits.sources(starter), EvaluationSources::default());
        assert!(waits.is_empty());
    }

    #[test]
    fn the_input_that_carried_the_notice_acknowledges_only_its_own_group() {
        let waits = EvaluationWaits::default();
        let starter = run(1);
        waits.begin(starter, "a");
        waits.begin(starter, "b");
        waits.finish(starter, "a", Some("input-a"));
        waits.finish(starter, "b", Some("input-b"));

        waits.input_entered(starter, "unrelated");
        assert_eq!(waits.sources(starter).unpresented, ["a", "b"]);
        waits.input_entered(starter, "input-a");
        assert_eq!(waits.sources(starter).unpresented, ["b"]);
        waits.input_entered(run(2), "input-b");
        assert_eq!(waits.sources(starter).unpresented, ["b"]);
    }

    #[test]
    fn a_running_group_is_not_acknowledged_and_a_released_one_leaves_nothing() {
        let waits = EvaluationWaits::default();
        let starter = run(1);
        waits.begin(starter, "g");
        waits.presented(starter, &["g".to_owned()]);
        waits.input_entered(starter, "any");
        assert!(waits.sources(starter).active);

        waits.release(starter, "g");
        assert!(waits.is_empty());
    }

    #[test]
    fn runs_that_are_gone_leave_no_state_behind_and_the_listing_is_bounded() {
        let waits = EvaluationWaits::default();
        let gone = run(1);
        let alive = run(2);
        for n in 0..MAX_REPORTED + 3 {
            waits.begin(alive, &format!("g{n}"));
            waits.finish(alive, &format!("g{n}"), None);
        }
        waits.begin(gone, "orphan");
        waits.retain_runs(|id| id == alive);
        assert_eq!(waits.sources(gone), EvaluationSources::default());
        assert_eq!(waits.sources(alive).unpresented.len(), MAX_REPORTED);
        assert_eq!(waits.sources(alive).unpresented[0], "g0");
    }
}
