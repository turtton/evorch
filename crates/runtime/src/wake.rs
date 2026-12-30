//! What woke a conversation or lane root since its last real turn end. `ask_user` attaches it
//! to the group it creates; nothing here reaches the model. The record lives in memory, so a
//! restart in mid-period makes it incomplete.

use storage::question_refs::{AskRef, MAX_WAKE_ID_BYTES, MAX_WAKE_REFS, WakeAttachment, WakeRef};

use crate::RunId;
use crate::mailbox::QueuedMessage;
use crate::mailbox::completion::MessageOrigin;

/// The most distinct sources of one work period that are kept exactly. Above it the record
/// only knows a lower bound.
pub(crate) const WAKE_ID_CAP: usize = 256;

/// One source that woke the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WakeTarget {
    LaneReport { lane_id: String, seq: u64 },
    Run(RunId),
    Reminder(String),
}

/// An explicit ref of `ask_user` that may name a wake source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExplicitKey {
    LaneReport {
        lane_id: String,
        seq: u64,
    },
    /// Only from the canonical spelling of a run ID: refs are stored and deduplicated as
    /// text, so another spelling stays a ref of its own.
    Run(RunId),
}

impl ExplicitKey {
    /// The wake source an explicit ref may be.
    pub(crate) fn of(named: &AskRef) -> Option<Self> {
        match named {
            AskRef::LaneReport { lane_id, seq } => Some(Self::LaneReport {
                lane_id: lane_id.clone(),
                seq: *seq,
            }),
            AskRef::Run { run_id } => run_id
                .parse::<RunId>()
                .ok()
                .filter(|run| run.to_string() == *run_id)
                .map(Self::Run),
            AskRef::Artifact { .. } | AskRef::PullRequest { .. } | AskRef::PlanTask { .. } => None,
        }
    }

    fn names(&self, target: &WakeTarget) -> bool {
        match (self, target) {
            (
                Self::LaneReport { lane_id, seq },
                WakeTarget::LaneReport {
                    lane_id: other,
                    seq: other_seq,
                },
            ) => lane_id == other && seq == other_seq,
            (Self::Run(run), WakeTarget::Run(other)) => run == other,
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct WakeRecord {
    enabled: bool,
    cap: usize,
    incomplete: bool,
    overflow: bool,
    /// Distinct sources in first-seen order.
    seen: Vec<WakeTarget>,
}

impl WakeRecord {
    pub(crate) fn start(enabled: bool, cap: usize, incomplete: bool) -> Self {
        Self {
            enabled,
            cap,
            incomplete,
            overflow: false,
            seen: Vec::new(),
        }
    }

    /// A Ready or Failed report of a lane that entered the context.
    pub(crate) fn note_lane_report(&mut self, lane_id: &str, seq: Option<u64>) {
        if !self.enabled {
            return;
        }
        let Some(seq) = seq.filter(|seq| *seq >= 1).filter(|_| storable(lane_id)) else {
            self.overflow = true;
            return;
        };
        let known = self.seen.iter().any(|target| {
            matches!(target, WakeTarget::LaneReport { lane_id: other, seq: other_seq }
                if other == lane_id && *other_seq == seq)
        });
        if !known {
            self.push(|| WakeTarget::LaneReport {
                lane_id: lane_id.to_owned(),
                seq,
            });
        }
    }

    /// A message that reached the context. Only one an agent sent explicitly is a source;
    /// all messages of one run are the same source.
    pub(crate) fn note_message(&mut self, queued: &QueuedMessage) {
        if !self.enabled || !matches!(queued.origin, MessageOrigin::Explicit) {
            return;
        }
        let Ok(sender) = queued.message.sender_run_id.parse::<RunId>() else {
            return;
        };
        let target = WakeTarget::Run(sender);
        if !self.seen.contains(&target) {
            self.push(|| target);
        }
    }

    /// A reminder delivery that entered the context.
    pub(crate) fn note_reminder(&mut self, id: &str) {
        if !self.enabled {
            return;
        }
        if !storable(id) {
            self.overflow = true;
            return;
        }
        let known = self
            .seen
            .iter()
            .any(|target| matches!(target, WakeTarget::Reminder(other) if other == id));
        if !known {
            self.push(|| WakeTarget::Reminder(id.to_owned()));
        }
    }

    fn push(&mut self, target: impl FnOnce() -> WakeTarget) {
        if self.seen.len() < self.cap {
            self.seen.push(target());
        } else {
            self.overflow = true;
        }
    }

    /// The work period ended: the next one starts empty and complete.
    pub(crate) fn end_period(&mut self) {
        self.seen.clear();
        self.overflow = false;
        self.incomplete = false;
    }

    /// Which explicit refs, given in ref order, also woke the run, and what to store beside
    /// them. Nothing is cleared: a later question of the same period attaches it again.
    pub(crate) fn attach(
        &self,
        explicit: &[Option<ExplicitKey>],
    ) -> (Vec<bool>, Option<WakeAttachment>) {
        let also_woke = explicit
            .iter()
            .map(|key| {
                key.as_ref()
                    .is_some_and(|key| self.seen.iter().any(|target| key.names(target)))
            })
            .collect();
        if !self.enabled || (self.seen.is_empty() && !self.overflow && !self.incomplete) {
            return (also_woke, None);
        }
        let mut rest = self
            .seen
            .iter()
            .filter(|target| !explicit.iter().flatten().any(|key| key.names(target)));
        let refs = rest
            .by_ref()
            .take(MAX_WAKE_REFS)
            .map(|target| match target.clone() {
                WakeTarget::LaneReport { lane_id, seq } => WakeRef::LaneReport { lane_id, seq },
                WakeTarget::Run(run) => WakeRef::Run {
                    run_id: run.to_string(),
                },
                WakeTarget::Reminder(id) => WakeRef::Reminder { id },
            })
            .collect();
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let attachment = WakeAttachment {
            refs,
            omitted: count(rest.count()),
            total: count(self.seen.len()).saturating_add(u32::from(self.overflow)),
            overflow: self.overflow,
            incomplete: self.incomplete,
        };
        (also_woke, Some(attachment))
    }
}

/// Whether a lane or reminder ID can be stored as a wake source.
fn storable(id: &str) -> bool {
    (1..=MAX_WAKE_ID_BYTES).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_graphic())
}

impl crate::agent_loop::LoopState {
    /// Starts the wake record of a conversation or lane root. `same_run` is what a saved record
    /// of this very run says: whether its turn was complete, and how long its history was.
    pub(crate) fn start_wake_record(&mut self, same_run: Option<(bool, usize)>) {
        if !crate::conversation_plan::conversation_root(self) {
            return;
        }
        let Some(runtime) = self.runtime() else {
            return;
        };
        let (enabled, cap) = runtime.wake_capture();
        // A seed starts its history anew; only a restored period can have lost sources.
        let incomplete = enabled
            && self.task.handoff.is_none()
            && match same_run {
                Some((completed, len)) => {
                    !completed
                        || runtime.restored_questions_open(
                            self.task.run_id,
                            self.context
                                .messages
                                .get(..len)
                                .unwrap_or(&self.context.messages),
                        )
                }
                None => false,
            };
        self.wake = WakeRecord::start(enabled, cap, incomplete);
    }
}

/// A work period ends only at a real turn end where no blocking question is pending.
pub(crate) fn period_ends(real_turn: bool, reconciled: bool) -> bool {
    real_turn && reconciled
}

#[cfg(test)]
pub(crate) mod harness;
#[cfg(test)]
mod tests;
