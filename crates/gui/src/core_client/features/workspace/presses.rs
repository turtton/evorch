//! The presses of a thread's controls: rename, the model picker, archive or restore, and pin.
//!
//! The bookkeeping is [`ClickOps`]. A press is settled by the core's thread row, which the
//! sidebar draws from, or by a detail of the thread read after its reply: the only place the
//! model choice is read, and what says that a lost reply changed nothing. Nothing is sent twice.
use std::collections::BTreeMap;

use workbench_protocol::{
    commands::ModelChoice, namespaces::workspace::ThreadDetail, views::ThreadSummary,
};

use super::Intent;
use crate::core_client::cache::Cache;
use crate::core_client::click_ops::{ClickOps, NOT_LEFT, Op, Settle, Stage};

/// Which control of a thread was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Control {
    Rename,
    Model,
    Archive,
    Pin,
}

/// What a press asked the thread to be.
#[derive(Debug, Clone)]
pub(super) enum Wanted {
    Title(String),
    Model(ModelChoice),
    Archived(bool),
    Pinned(bool),
}

impl Wanted {
    /// The sandbox review has a dialog of its own and is not one of these controls.
    fn of(intent: &Intent) -> Option<Self> {
        Some(match intent {
            Intent::Rename(title) => Self::Title(title.clone()),
            Intent::ModelChoice(choice) => Self::Model(choice.clone()),
            Intent::Archive(archived) => Self::Archived(*archived),
            Intent::Pin(pinned) => Self::Pinned(*pinned),
            Intent::SandboxReview { .. } => return None,
        })
    }

    fn control(&self) -> Control {
        match self {
            Self::Title(_) => Control::Rename,
            Self::Model(_) => Control::Model,
            Self::Archived(_) => Control::Archive,
            Self::Pinned(_) => Control::Pin,
        }
    }

    /// The name of the spinner that stands in for the control's content.
    fn progress(&self) -> &'static str {
        match self {
            Self::Title(_) => "Renaming…",
            Self::Model(_) => "Changing model…",
            Self::Archived(true) => "Archiving…",
            Self::Archived(false) => "Restoring…",
            Self::Pinned(true) => "Pinning…",
            Self::Pinned(false) => "Unpinning…",
        }
    }

    fn refused(&self, reason: &str) -> String {
        let what = match self {
            Self::Title(_) => "Not renamed",
            Self::Model(_) => "Model not changed",
            Self::Archived(true) => "Not archived",
            Self::Archived(false) => "Not restored",
            Self::Pinned(true) => "Not pinned",
            Self::Pinned(false) => "Not unpinned",
        };
        format!("{what}: {reason}")
    }

    fn unconfirmed(&self) -> &'static str {
        match self {
            Self::Title(_) => "Rename unconfirmed… Reading the latest state.",
            Self::Model(_) => "Model change unconfirmed… Reading the latest state.",
            Self::Archived(true) => "Archive unconfirmed… Reading the latest state.",
            Self::Archived(false) => "Restore unconfirmed… Reading the latest state.",
            Self::Pinned(true) => "Pin unconfirmed… Reading the latest state.",
            Self::Pinned(false) => "Unpin unconfirmed… Reading the latest state.",
        }
    }

    fn not_confirmed(&self) -> &'static str {
        match self {
            Self::Title(_) => "Rename not confirmed: the title is not the new one",
            Self::Model(_) => "Model change not confirmed: the model is not the chosen one",
            Self::Archived(true) => "Archive not confirmed: the thread is not archived",
            Self::Archived(false) => "Restore not confirmed: the thread is still archived",
            Self::Pinned(true) => "Pin not confirmed: the thread is not pinned",
            Self::Pinned(false) => "Unpin not confirmed: the thread is still pinned",
        }
    }

    fn in_detail(&self, detail: &ThreadDetail) -> bool {
        match self {
            Self::Title(title) => &detail.title == title,
            Self::Model(choice) => &detail.model_choice == choice,
            Self::Archived(archived) => detail.archived == *archived,
            Self::Pinned(pinned) => detail.pinned == *pinned,
        }
    }

    /// The thread row does not say the model.
    fn in_row(&self, row: &ThreadSummary) -> bool {
        match self {
            Self::Title(title) => &row.title == title,
            Self::Model(_) => false,
            Self::Archived(archived) => row.archived == *archived,
            Self::Pinned(pinned) => row.pinned == *pinned,
        }
    }
}

type Key = (String, Control);

/// One press on its way to the core, as the feature carries it to the reply.
#[derive(Debug, Clone)]
pub(super) struct Sent {
    key: Key,
    seq: u64,
    wanted: Wanted,
}

impl Sent {
    pub(super) fn thread(&self) -> &str {
        &self.key.0
    }

    pub(super) fn is_model(&self) -> bool {
        self.key.1 == Control::Model
    }
}

/// What a control shows of its press.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::core_client) struct PressView {
    /// The control waits: the name of its spinner.
    pub(in crate::core_client) progress: Option<&'static str>,
    /// Why nothing happened, or that the outcome is not known.
    pub(in crate::core_client) lines: Vec<String>,
}

#[derive(Debug, Default)]
pub(super) struct Presses {
    ops: ClickOps<Key, Wanted>,
    /// The commands whose reply was lost, by tag: what the resolved reply is about.
    lost: BTreeMap<u64, Sent>,
}

fn key(thread: &str, control: Control) -> Key {
    (thread.to_owned(), control)
}

/// The reply was taken or lost: the state is what settles the press now.
fn answered(op: &Op<Wanted>) -> bool {
    matches!(op.stage, Stage::Accepted(_) | Stage::Unknown(_))
}

impl Presses {
    /// `intent` was asked for on `thread`. The lines of its earlier presses are settled by it.
    pub(super) fn press(&mut self, thread: &str, intent: &Intent) {
        let Some(wanted) = Wanted::of(intent) else {
            return;
        };
        for control in [
            Control::Rename,
            Control::Model,
            Control::Archive,
            Control::Pin,
        ] {
            self.ops.clear_note(&key(thread, control));
        }
        self.ops.press(key(thread, wanted.control()), wanted);
    }

    pub(super) fn control(intent: &Intent) -> Option<Control> {
        Wanted::of(intent).map(|wanted| wanted.control())
    }

    /// The press of `control` will never leave this window.
    pub(super) fn not_sent(&mut self, thread: &str, control: Control, reason: Option<&str>) {
        let key = key(thread, control);
        let Some(note) = self
            .ops
            .get(&key)
            .map(|op| op.data.refused(reason.unwrap_or(NOT_LEFT)))
        else {
            return;
        };
        self.ops.not_sent(&key, note);
    }

    /// The queued press is leaving now.
    pub(super) fn send(&mut self, thread: &str, control: Control) -> Option<Sent> {
        let key = key(thread, control);
        let wanted = self.ops.get(&key)?.data.clone();
        let seq = self.ops.send(&key)?;
        Some(Sent { key, seq, wanted })
    }

    pub(super) fn applied(&mut self, sent: &Sent) {
        self.ops.accepted(&sent.key, sent.seq, 0);
    }

    pub(super) fn refused(&mut self, sent: &Sent, reason: &str) {
        self.ops
            .refused(&sent.key, sent.seq, Some(sent.wanted.refused(reason)));
    }

    pub(super) fn lost(&mut self, tag: u64, sent: Sent) {
        self.ops.unknown(&sent.key, sent.seq, 0);
        self.lost.insert(tag, sent);
    }

    /// The command of `tag`, whose reply was lost, now has its answer.
    pub(super) fn resolved(&mut self, tag: u64) -> Option<Sent> {
        self.lost.remove(&tag)
    }

    /// A detail read after every reply handled so far.
    pub(super) fn read(&mut self, detail: &ThreadDetail) {
        let thread = detail.thread.as_str();
        self.ops.settle(|(pressed, _), op| {
            if pressed != thread || !answered(op) {
                return Settle::Keep;
            }
            let shown = op.data.in_detail(detail);
            match (op.stage, &op.data) {
                // A row that shows it is what ends the wait, so the row never flickers back.
                _ if shown && !matches!(op.data, Wanted::Model(_)) => Settle::Keep,
                (Stage::Unknown(_), wanted) if !shown => {
                    Settle::NotConfirmed(wanted.not_confirmed().to_owned())
                }
                // Read again: the model as asked, or a state changed since by someone else.
                _ => Settle::Done,
            }
        });
    }

    /// The thread rows as they are now.
    pub(super) fn observe(&mut self, cache: &Cache) {
        self.ops.settle(|(thread, _), op| {
            let shown = cache
                .threads
                .get(thread)
                .is_some_and(|row| op.data.in_row(row));
            if shown && answered(op) {
                Settle::Done
            } else {
                Settle::Keep
            }
        });
    }

    /// The detail of `thread` could not be read, for the reason the core gave.
    pub(super) fn unreadable(&mut self, thread: &str, reason: &str) {
        self.ops.settle(|(pressed, _), op| {
            if pressed != thread {
                return Settle::Keep;
            }
            match op.stage {
                Stage::Unknown(_) => Settle::NotConfirmed(format!(
                    "{}; the latest state could not be read: {reason}",
                    op.data.not_confirmed()
                )),
                Stage::Accepted(_) => Settle::Done,
                Stage::Queued | Stage::Sent => Settle::Keep,
            }
        });
    }

    /// The state is read again from a new connection: an accepted press has nothing left to
    /// wait for.
    pub(super) fn reset(&mut self) {
        self.ops.settle(|_, op| match op.stage {
            Stage::Accepted(_) => Settle::Done,
            _ => Settle::Keep,
        });
    }

    /// The threads whose detail decides a press.
    pub(super) fn to_read(&self) -> Vec<String> {
        self.ops
            .open()
            .filter(|(_, op)| answered(op))
            .map(|((thread, _), _)| thread.clone())
            .collect()
    }

    pub(super) fn is_quiet(&self) -> bool {
        self.ops.is_quiet()
    }

    /// The press of `control` that waits. Every row asks every frame, so nothing is built
    /// while no press is open.
    fn waiting(&self, thread: &str, control: Control) -> Option<&Op<Wanted>> {
        if self.ops.is_quiet() {
            return None;
        }
        self.ops.get(&key(thread, control))
    }

    pub(super) fn progress(&self, thread: &str, control: Control) -> Option<&'static str> {
        self.waiting(thread, control).map(|op| op.data.progress())
    }

    /// The title a waiting rename asked for.
    pub(super) fn renaming(&self, thread: &str) -> Option<(&str, &'static str)> {
        match &self.waiting(thread, Control::Rename)?.data {
            wanted @ Wanted::Title(title) => Some((title, wanted.progress())),
            _ => None,
        }
    }

    pub(super) fn lines(&self, thread: &str, control: Control) -> impl Iterator<Item = &str> {
        let key = key(thread, control);
        let lost = self
            .ops
            .get(&key)
            .filter(|op| matches!(op.stage, Stage::Unknown(_)))
            .map(|op| op.data.unconfirmed());
        lost.into_iter().chain(self.ops.note(&key))
    }

    pub(super) fn view(&self, thread: &str, control: Control) -> PressView {
        PressView {
            progress: self.progress(thread, control),
            lines: self.lines(thread, control).map(str::to_owned).collect(),
        }
    }
}
