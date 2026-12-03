//! The live state of compaction operations, from the bus to the conversation's cards.
//!
//! A run's compaction announces itself with `RunProgress { activity: Compaction }`, may
//! stream the summary text of a model-written summary as `Progress`, and ends with
//! `Compacted` (the context was replaced) or `Aborted` (it failed or was cut short). The
//! operation id joins the events, and the run and the operation together are the identity.
//!
//! Everything here lives in this process's memory only: not stored, checkpointed or sent to
//! the provider, and not masked (ADR 0045 §5); the committed row of a successful compaction
//! goes through the history queries and their masking instead. `CompactionFailed`
//! diagnostics end nothing here: a failed official attempt can be followed by a fallback that
//! succeeds, and only `Aborted` says the operation is over without success.
use super::*;
use event_bus::{CompactionEvent, CompactionMode, LifecycleEvent as BusLifecycle, RunActivity};
use workbench_protocol::limits::{MAX_INLINE_MESSAGE_BYTES, MAX_NAME_BYTES};
use workbench_protocol::namespaces::conversation::{
    CompactionLiveState, CompactionLiveView, CompactionPath,
};

/// Operations shown at once. One run compacts one operation at a time, so this is the number
/// of runs compacting together; a start past it is not displayed (the history is unaffected).
pub(super) const MAX_LIVE_COMPACTIONS: usize = 16;

enum Change<'a> {
    Started,
    Progress {
        mode: CompactionMode,
        attempt: u64,
        revision: u64,
        delta: &'a str,
    },
    Completed,
    Aborted,
}

fn classify(kind: &EventKind) -> Option<(&str, &str, Change<'_>)> {
    Some(match kind {
        EventKind::Lifecycle(BusLifecycle::RunProgress {
            run_id,
            activity: RunActivity::Compaction,
            compaction_operation_id: Some(operation),
            ..
        }) => (run_id, operation, Change::Started),
        EventKind::Compaction(CompactionEvent::Progress {
            run_id,
            operation_id,
            mode,
            attempt,
            revision,
            delta,
        }) => (
            run_id,
            operation_id,
            Change::Progress {
                mode: *mode,
                attempt: *attempt,
                revision: *revision,
                delta,
            },
        ),
        EventKind::Compaction(CompactionEvent::Compacted {
            run_id,
            operation_id,
            ..
        }) => (run_id, operation_id, Change::Completed),
        EventKind::Compaction(CompactionEvent::Aborted {
            run_id,
            operation_id,
        }) => (run_id, operation_id, Change::Aborted),
        _ => return None,
    })
}

fn path(mode: CompactionMode) -> CompactionPath {
    match mode {
        CompactionMode::Official => CompactionPath::Official,
        CompactionMode::ModelSummary => CompactionPath::ModelSummary,
        CompactionMode::Structural => CompactionPath::Structural,
    }
}

struct Live {
    thread: ThreadId,
    run: RunId,
    mode: Option<CompactionPath>,
    attempt: u64,
    revision: u64,
    /// A revision was skipped: text after the gap is not appended, so the preview never reads
    /// as continuous across missing text. A new attempt starts over.
    gap: bool,
    /// The end of the summary text of the attempt, at most the preview limit.
    text: String,
    truncated: bool,
    shown: Option<CompactionLiveState>,
}

impl Live {
    fn state(&self) -> CompactionLiveState {
        CompactionLiveState::Running {
            mode: self.mode,
            preview: self.text.clone(),
            preview_truncated: self.truncated,
        }
    }

    fn append(&mut self, delta: &str) {
        self.text.push_str(delta);
        if self.text.len() > MAX_INLINE_MESSAGE_BYTES {
            let from = self
                .text
                .ceil_char_boundary(self.text.len() - MAX_INLINE_MESSAGE_BYTES);
            self.text.drain(..from);
            self.truncated = true;
        }
    }

    /// Applies one progress event. False when it changes nothing shown.
    fn progress(&mut self, mode: CompactionMode, attempt: u64, revision: u64, delta: &str) -> bool {
        if attempt < self.attempt {
            return false;
        }
        if attempt > self.attempt {
            self.attempt = attempt;
            self.revision = 0;
            self.gap = false;
            self.text.clear();
            self.truncated = false;
        } else if revision <= self.revision {
            return false;
        }
        self.gap |= revision != self.revision + 1;
        self.revision = revision;
        self.mode = Some(path(mode));
        if mode == CompactionMode::ModelSummary && !self.gap {
            self.append(delta);
        }
        true
    }
}

#[derive(Default)]
pub(super) struct Compactions {
    live: BTreeMap<(String, String), Live>,
}

impl Compactions {
    pub(super) fn clear(&mut self) {
        self.live.clear();
    }

    /// The running operations, as a snapshot holds them.
    pub(super) fn views(&self) -> impl Iterator<Item = CompactionLiveView> + '_ {
        self.live
            .iter()
            .map(|((_, operation), live)| CompactionLiveView {
                thread: live.thread.clone(),
                run: live.run.clone(),
                operation: operation.clone(),
                state: live.state(),
            })
    }
}

impl Projection {
    pub(super) fn observe_compaction(&self, event: &event_bus::Event) {
        let Some((run, operation, change)) = classify(&event.kind) else {
            return;
        };
        if operation.is_empty() || operation.len() > MAX_NAME_BYTES {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let State {
            compactions,
            models,
            ..
        } = &mut *state;
        let Some(summary) = models.runs.get(run) else {
            return;
        };
        let key = (run.to_owned(), operation.to_owned());
        let view = |state| CompactionLiveView {
            thread: summary.thread.clone(),
            run: summary.id.clone(),
            operation: operation.to_owned(),
            state,
        };
        let update = match change {
            Change::Completed | Change::Aborted => {
                compactions.live.remove(&key);
                view(if matches!(change, Change::Completed) {
                    CompactionLiveState::Completed
                } else {
                    CompactionLiveState::DidNotComplete
                })
            }
            Change::Started | Change::Progress { .. } => {
                if !compactions.live.contains_key(&key)
                    && compactions.live.len() >= MAX_LIVE_COMPACTIONS
                {
                    return;
                }
                let live = compactions.live.entry(key).or_insert_with(|| Live {
                    thread: summary.thread.clone(),
                    run: summary.id.clone(),
                    mode: None,
                    attempt: 0,
                    revision: 0,
                    gap: false,
                    text: String::new(),
                    truncated: false,
                    shown: None,
                });
                if let Change::Progress {
                    mode,
                    attempt,
                    revision,
                    delta,
                } = change
                    && !live.progress(mode, attempt, revision, delta)
                {
                    return;
                }
                let now = live.state();
                if live.shown.as_ref() == Some(&now) {
                    return;
                }
                live.shown = Some(now.clone());
                view(now)
            }
        };
        let update = ConversationEvent::CompactionChanged(update);
        if update.validate().is_ok() {
            state.publish(UiEvent::Conversation(update), self.limits);
        }
    }
}
