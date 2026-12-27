//! The presses of a goal's two switches: independent review and goal checks.
//!
//! The bookkeeping is [`ClickOps`]; a press is settled by the thread's execution as the core
//! answers it. Nothing is sent twice.
use workbench_protocol::namespaces::execution::{GoalView, ThreadExecution};

use crate::core_client::click_ops::{ClickOps, NOT_LEFT, Settle, Stage};
use crate::panes::goal_widgets::{GoalAction, GoalPress};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Switch {
    Review,
    Checks,
}

impl Switch {
    /// The goal's value of the switch: review enabled, or checks paused.
    fn of(self, goal: &GoalView) -> bool {
        match self {
            Self::Review => goal.review_enabled,
            Self::Checks => goal.checks_paused,
        }
    }

    fn progress(self, wanted: bool) -> &'static str {
        match (self, wanted) {
            (Self::Review, true) => "Enabling review…",
            (Self::Review, false) => "Disabling review…",
            (Self::Checks, true) => "Pausing goal checks…",
            (Self::Checks, false) => "Resuming goal checks…",
        }
    }

    fn refused(self, wanted: bool, reason: &str) -> String {
        let what = match (self, wanted) {
            (Self::Review, true) => "Review not enabled",
            (Self::Review, false) => "Review not disabled",
            (Self::Checks, true) => "Goal checks not paused",
            (Self::Checks, false) => "Goal checks not resumed",
        };
        format!("{what}: {reason}")
    }

    fn unconfirmed(self, wanted: bool) -> &'static str {
        match (self, wanted) {
            (Self::Review, true) => "Enabling review unconfirmed… Reading the latest state.",
            (Self::Review, false) => "Disabling review unconfirmed… Reading the latest state.",
            (Self::Checks, true) => "Pausing goal checks unconfirmed… Reading the latest state.",
            (Self::Checks, false) => "Resuming goal checks unconfirmed… Reading the latest state.",
        }
    }

    fn not_confirmed(self, wanted: bool) -> &'static str {
        match (self, wanted) {
            (Self::Review, true) => "Review not confirmed: independent review is still disabled",
            (Self::Review, false) => "Review not confirmed: independent review is still enabled",
            (Self::Checks, true) => "Pause not confirmed: goal checks are still running",
            (Self::Checks, false) => "Resume not confirmed: goal checks are still paused",
        }
    }
}

/// The thread, its goal and which of the goal's switches.
type Key = (String, String, Switch);

fn target(action: &GoalAction) -> (Key, bool) {
    let (thread, goal, switch, wanted) = match action {
        GoalAction::Review {
            thread_id,
            goal_id,
            enabled,
        } => (thread_id, goal_id, Switch::Review, *enabled),
        GoalAction::ChecksPaused {
            thread_id,
            goal_id,
            paused,
        } => (thread_id, goal_id, Switch::Checks, *paused),
    };
    ((thread.clone(), goal.clone(), switch), wanted)
}

/// One press on its way to the core, as the feature carries it to the reply.
#[derive(Debug, Clone)]
pub(super) struct Sent {
    key: Key,
    seq: u64,
    wanted: bool,
}

#[derive(Debug, Default)]
pub(super) struct GoalPresses(ClickOps<Key, bool>);

impl GoalPresses {
    pub(super) fn press(&mut self, action: &GoalAction) {
        let (key, wanted) = target(action);
        self.0.press(key, wanted);
    }

    /// The command of the queued press of `action` is leaving now.
    pub(super) fn send(&mut self, action: &GoalAction) -> Option<Sent> {
        let (key, wanted) = target(action);
        let seq = self.0.send(&key)?;
        Some(Sent { key, seq, wanted })
    }

    /// The press of `action` will never leave this window.
    pub(super) fn not_sent(&mut self, action: &GoalAction) {
        let (key, wanted) = target(action);
        let note = key.2.refused(wanted, NOT_LEFT);
        self.0.not_sent(&key, note);
    }

    pub(super) fn applied(&mut self, sent: &Sent) {
        self.0.accepted(&sent.key, sent.seq, 0);
    }

    pub(super) fn refused(&mut self, sent: &Sent, reason: &str) {
        let note = sent.key.2.refused(sent.wanted, reason);
        self.0.refused(&sent.key, sent.seq, Some(note));
    }

    pub(super) fn lost(&mut self, sent: &Sent) {
        self.0.unknown(&sent.key, sent.seq, 0);
    }

    /// The thread's execution was just read. `fresh`: the read was begun after every reply
    /// handled so far, so what it shows says whether a press did anything.
    pub(super) fn read(&mut self, execution: &ThreadExecution, fresh: bool) {
        self.0.settle(|(thread, goal, switch), op| {
            let answered = matches!(op.stage, Stage::Accepted(_) | Stage::Unknown(_));
            if thread != execution.thread.as_str() || !answered {
                return Settle::Keep;
            }
            let shown = execution
                .goal
                .as_ref()
                .filter(|view| view.goal.as_str() == goal);
            match shown {
                // Another goal, or none: the switch that was pressed is gone.
                None if fresh => Settle::Done,
                Some(view) if switch.of(view) == op.data => Settle::Done,
                Some(_) if fresh && matches!(op.stage, Stage::Unknown(_)) => {
                    Settle::NotConfirmed(switch.not_confirmed(op.data).to_owned())
                }
                // Accepted, and changed since by someone else.
                Some(_) if fresh => Settle::Done,
                _ => Settle::Keep,
            }
        });
    }

    /// The state is read again from a new connection: an accepted press has nothing left to
    /// wait for.
    pub(super) fn reset(&mut self) {
        self.0.settle(|_, op| match op.stage {
            Stage::Accepted(_) => Settle::Done,
            _ => Settle::Keep,
        });
    }

    /// What the switches of `goal` show of their presses.
    pub(super) fn view(&self, thread: &str, goal: &str) -> GoalPress<'_> {
        let [review, checks] = [Switch::Review, Switch::Checks].map(|switch| {
            let key = (thread.to_owned(), goal.to_owned(), switch);
            let op = self.0.get(&key);
            let progress = op.map(|op| switch.progress(op.data));
            let lost = op
                .filter(|op| matches!(op.stage, Stage::Unknown(_)))
                .map(|op| switch.unconfirmed(op.data));
            (progress, lost, self.0.note(&key))
        });
        GoalPress {
            review: review.0,
            checks: checks.0,
            lines: [review.1, review.2, checks.1, checks.2],
        }
    }
}
