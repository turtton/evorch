//! A press of an operation button: shown on the button in the frame of the click, and kept
//! until what the core says, and then its state, settle it. Nothing here sends a command twice.
//!
//! [`ClickOps`] is the bookkeeping. The conversation's Stop and Continue, a question's answers and
//! a tool approval live in [`Shared::clicks`](super::Shared), outside the selection and the
//! connection. A button whose command a feature sends is kept by that feature, which gets the
//! replies: the Stop of a run, a goal's switches and the side question's close by the Agents
//! feature; a thread's rename, model, archive and pin by the Workspace feature. The Cancel of a
//! reminder keeps its own (`reminders/cancel.rs`) and only looks the same.
//!
//! The core publishes what a command changed after its reply, and publishes only where its state
//! ends up (#2103). So a press of a conversation settles by the state, by an event that showed it
//! moved even if a later one undid that, by a new read of the session, or, for a Stop and a
//! Continue that none of those settled in time, by one read of their run.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use egui::Ui;
use web_time::Instant;
use workbench_protocol::commands::{ApprovalDecision, Command, ObservedStop, StopChat};
use workbench_protocol::conversation::ConversationCommand;
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::{ApprovalId, QuestionGroupId, RunId, ThreadId};
use workbench_protocol::namespaces::execution::RunRef;
use workbench_protocol::namespaces::{
    ApprovalsCommand, ApprovalsEvent, ExecutionCommand, ExecutionEvent, QuestionsCommand,
    QuestionsEvent,
};
use workbench_protocol::views::{ApprovalState, RunPhase};
use workbench_protocol::wire::Revision;

use super::cache::Cache;
use super::conversation::is_active;
use super::web_shell::outbox::ACCEPTED_BUBBLE_BOUND;
use crate::theme::widgets::{status_line, status_lines_in_view};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Not sent yet.
    Queued,
    Sent,
    /// The core took it: kept until the state says so. The number is where the state was read
    /// from then; its owner knows what it counts.
    Accepted(u64),
    /// The reply was lost: kept until the state is read again.
    Unknown(u64),
}

#[derive(Debug, Clone)]
pub(crate) struct Op<D> {
    /// Tells the replies of this press from those of an earlier one on the same target.
    seq: u64,
    pub(crate) stage: Stage,
    pub(crate) data: D,
    /// An applied event showed the state the press waits for, even if a later one of the same
    /// batch undid it.
    moved: bool,
    /// When the reply took the press, for the one read of its run.
    accepted_at: Option<Instant>,
    /// That read left for the core; there is no second one.
    reread: bool,
}

/// What a settling pass says of one unsettled press.
pub(crate) enum Settle {
    Keep,
    Done,
    /// The reply was lost and the state read again shows nothing happened.
    NotConfirmed(String),
}

/// The unsettled presses, at most one for a target, and why the last one of a target did not
/// happen (until the next press there).
#[derive(Debug, Clone)]
pub(crate) struct ClickOps<K, D> {
    open: BTreeMap<K, Op<D>>,
    notes: BTreeMap<K, String>,
    /// The number of the latest press of each target: only its replies change the note.
    latest: BTreeMap<K, u64>,
    last: u64,
}

impl<K, D> Default for ClickOps<K, D> {
    fn default() -> Self {
        Self {
            open: BTreeMap::new(),
            notes: BTreeMap::new(),
            latest: BTreeMap::new(),
            last: 0,
        }
    }
}

impl<K: Ord + Clone, D> ClickOps<K, D> {
    pub(crate) fn press(&mut self, key: K, data: D) {
        self.notes.remove(&key);
        self.last += 1;
        self.latest.insert(key.clone(), self.last);
        self.open.insert(
            key,
            Op {
                seq: self.last,
                stage: Stage::Queued,
                data,
                moved: false,
                accepted_at: None,
                reread: false,
            },
        );
    }

    /// The queued press of `key` is leaving now; its replies are told by the number returned.
    pub(crate) fn send(&mut self, key: &K) -> Option<u64> {
        let op = self.open.get_mut(key)?;
        (op.stage == Stage::Queued).then(|| {
            op.stage = Stage::Sent;
            op.seq
        })
    }

    fn current(&mut self, key: &K, seq: u64) -> Option<&mut Op<D>> {
        self.open.get_mut(key).filter(|op| op.seq == seq)
    }

    /// Whether a newer press was made on `key` since the one numbered `seq`.
    fn superseded(&self, key: &K, seq: u64) -> bool {
        self.latest.get(key) != Some(&seq)
    }

    pub(crate) fn accepted(&mut self, key: &K, seq: u64, mark: u64) {
        if self.superseded(key, seq) {
            return;
        }
        if let Some(op) = self.current(key, seq) {
            op.stage = Stage::Accepted(mark);
        }
        // A read may have said nothing happened before this answer came.
        self.notes.remove(key);
    }

    pub(crate) fn unknown(&mut self, key: &K, seq: u64, mark: u64) {
        if let Some(op) = self.current(key, seq) {
            op.stage = Stage::Unknown(mark);
        }
    }

    /// The core refused the press numbered `seq`. A refusal that comes late is still told,
    /// unless a newer press was made on the target.
    pub(crate) fn refused(&mut self, key: &K, seq: u64, note: Option<String>) {
        if self.superseded(key, seq) {
            return;
        }
        self.open.remove(key);
        if let Some(note) = note {
            self.notes.insert(key.clone(), note);
        }
    }

    /// The press of `key` never left this window.
    pub(crate) fn not_sent(&mut self, key: &K, note: String) {
        if self
            .open
            .get(key)
            .is_some_and(|op| op.stage == Stage::Queued)
        {
            self.open.remove(key);
            self.notes.insert(key.clone(), note);
        }
    }

    pub(crate) fn get(&self, key: &K) -> Option<&Op<D>> {
        self.open.get(key)
    }

    pub(crate) fn note(&self, key: &K) -> Option<&str> {
        self.notes.get(key).map(String::as_str)
    }

    pub(crate) fn clear_note(&mut self, key: &K) {
        self.notes.remove(key);
    }

    /// Drops the press of `key` and its line: what it was made on is gone from the screen.
    pub(crate) fn forget(&mut self, key: &K) {
        self.open.remove(key);
        self.notes.remove(key);
    }

    /// The unsettled presses.
    pub(crate) fn open(&self) -> impl Iterator<Item = (&K, &Op<D>)> {
        self.open.iter()
    }

    /// No press is waiting and no line is shown.
    pub(crate) fn is_quiet(&self) -> bool {
        self.open.is_empty() && self.notes.is_empty()
    }

    pub(crate) fn settle(&mut self, mut judge: impl FnMut(&K, &Op<D>) -> Settle) {
        let notes = &mut self.notes;
        self.open.retain(|key, op| match judge(key, op) {
            Settle::Keep => true,
            Settle::Done => false,
            Settle::NotConfirmed(note) => {
                notes.insert(key.clone(), note);
                false
            }
        });
    }
}

/// What a button of a conversation acts on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Target {
    Stop(ThreadId),
    Continue(ThreadId),
    Answer(QuestionGroupId),
    Approval(ApprovalId),
}

impl Target {
    /// The presses whose state `event` changes.
    pub(crate) fn changed_by(event: &UiEvent) -> [Option<Self>; 2] {
        match event {
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) => [
                Some(Self::Stop(run.thread.clone())),
                Some(Self::Continue(run.thread.clone())),
            ],
            UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
                [Some(Self::Answer(question.group.id.clone())), None]
            }
            UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) => {
                [Some(Self::Approval(approval.id.clone())), None]
            }
            _ => [None, None],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Stop,
    Continue,
    Answer,
    Approve,
    Reject,
}

impl Kind {
    /// The name of the spinner that stands in for the button's label.
    pub(crate) fn progress(self) -> &'static str {
        match self {
            Self::Stop => STOPPING,
            Self::Continue => "Continuing…",
            Self::Answer => "Sending answer…",
            Self::Approve => "Approving…",
            Self::Reject => "Rejecting…",
        }
    }

    fn refused(self, reason: &str) -> String {
        let what = match self {
            Self::Stop => "Not stopped",
            Self::Continue => "Not continued",
            Self::Answer => "Answer not sent",
            Self::Approve => "Not approved",
            Self::Reject => "Not rejected",
        };
        format!("{what}: {reason}")
    }

    fn unconfirmed(self) -> &'static str {
        match self {
            Self::Stop => STOP_UNCONFIRMED,
            Self::Continue => "Continue unconfirmed… Reading the latest state.",
            Self::Answer => "Answer unconfirmed… Reading the latest state.",
            Self::Approve => "Approval unconfirmed… Reading the latest state.",
            Self::Reject => "Rejection unconfirmed… Reading the latest state.",
        }
    }
}

pub(crate) const STOPPING: &str = "Stopping…";
pub(crate) const STOP_UNCONFIRMED: &str = "Stop unconfirmed… Reading the latest state.";
pub(crate) const NOT_LEFT: &str = "the request was not sent";

/// What a press was made on, so that the state can say whether it has happened.
#[derive(Debug, Clone)]
pub(crate) enum Watch {
    Stop(StopChat),
    Continue {
        thread: ThreadId,
        /// The thread's root runs and their revisions when the button was pressed.
        roots: Vec<(RunId, Revision)>,
        /// The run the reply named.
        run: Option<RunId>,
    },
    Answer(QuestionGroupId),
    Approval(ApprovalId, ApprovalDecision),
}

fn roots(cache: &Cache, thread: &ThreadId) -> Vec<(RunId, Revision)> {
    cache
        .runs
        .values()
        .filter(|run| &run.thread == thread && run.parent_run.is_none())
        .map(|run| (run.id.clone(), run.revision))
        .collect()
}

/// The button a command is the press of, when it is one of these.
fn button_of(command: &Command) -> Option<(Target, Kind)> {
    Some(match command {
        Command::Execution(ExecutionCommand::StopChat(stop)) => {
            (Target::Stop(stop.thread.clone()), Kind::Stop)
        }
        Command::Conversation(ConversationCommand::ContinueChat(chat)) => {
            (Target::Continue(chat.thread.clone()), Kind::Continue)
        }
        Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(answer)) => {
            (Target::Answer(answer.group_id.clone()), Kind::Answer)
        }
        Command::Approvals(ApprovalsCommand::DecideToolApproval(decide)) => {
            let kind = match decide.decision {
                ApprovalDecision::Approve => Kind::Approve,
                ApprovalDecision::Deny => Kind::Reject,
            };
            (Target::Approval(decide.approval_id.clone()), kind)
        }
        _ => return None,
    })
}

impl Watch {
    fn of(command: &Command, cache: &Cache) -> Option<Self> {
        Some(match command {
            Command::Execution(ExecutionCommand::StopChat(stop)) => Self::Stop(stop.clone()),
            Command::Conversation(ConversationCommand::ContinueChat(chat)) => Self::Continue {
                thread: chat.thread.clone(),
                roots: roots(cache, &chat.thread),
                run: None,
            },
            Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(answer)) => {
                Self::Answer(answer.group_id.clone())
            }
            Command::Approvals(ApprovalsCommand::DecideToolApproval(decide)) => {
                Self::Approval(decide.approval_id.clone(), decide.decision)
            }
            _ => return None,
        })
    }

    pub(crate) fn kind(&self) -> Kind {
        match self {
            Self::Stop(_) => Kind::Stop,
            Self::Continue { .. } => Kind::Continue,
            Self::Answer(_) => Kind::Answer,
            Self::Approval(_, ApprovalDecision::Approve) => Kind::Approve,
            Self::Approval(_, ApprovalDecision::Deny) => Kind::Reject,
        }
    }

    /// Whether what the button was to change is still as it was.
    fn standing(&self, cache: &Cache) -> bool {
        let active = |id: &RunId| {
            cache
                .runs
                .get(id.as_str())
                .is_some_and(|run| is_active(run.phase))
        };
        match self {
            Self::Stop(stop) => match &stop.expected {
                ObservedStop::RootOnly => active(&stop.expected_root),
                ObservedStop::AutomaticWakeFailure { execution } => cache
                    .runs
                    .get(stop.expected_root.as_str())
                    .is_some_and(|run| {
                        run.phase == RunPhase::Failed
                            && run.automatic_wake_failure.as_ref() == Some(execution)
                    }),
                ObservedStop::Subagents { live_descendants } => live_descendants.iter().any(active),
            },
            Self::Continue { thread, .. } => !cache.runs.values().any(|run| {
                &run.thread == thread && run.parent_run.is_none() && is_active(run.phase)
            }),
            Self::Answer(group) => cache
                .questions
                .values()
                .any(|question| &question.group.id == group && question.is_pending()),
            Self::Approval(id, _) => cache
                .approvals
                .get(id.as_str())
                .is_some_and(|approval| approval.state == ApprovalState::Pending),
        }
    }

    /// Whether the state shows that the accepted press took effect.
    fn moved(&self, cache: &Cache) -> bool {
        match self {
            // A run that could not go on may be stopped again before a frame sees it run.
            Self::Continue {
                thread,
                roots: before,
                ..
            } => &roots(cache, thread) != before,
            _ => !self.standing(cache),
        }
    }

    /// The run whose read can settle an accepted press that no state settled.
    fn run_to_read(&self) -> Option<RunRef> {
        match self {
            Self::Stop(stop) => {
                (!matches!(stop.expected, ObservedStop::Subagents { .. })).then(|| RunRef {
                    thread: stop.thread.clone(),
                    run: stop.expected_root.clone(),
                })
            }
            Self::Continue { thread, run, .. } => run.as_ref().map(|run| RunRef {
                thread: thread.clone(),
                run: run.clone(),
            }),
            Self::Answer(_) | Self::Approval(..) => None,
        }
    }

    fn not_confirmed(&self) -> String {
        match self {
            Self::Stop(stop) if matches!(stop.expected, ObservedStop::Subagents { .. }) => {
                "Stop not confirmed: subagents are still running".to_owned()
            }
            Self::Stop(_) => "Stop not confirmed: the run is still running".to_owned(),
            Self::Continue { .. } => "Continue not confirmed: the run is still stopped".to_owned(),
            Self::Answer(_) => "Answer not confirmed: the question is still open".to_owned(),
            Self::Approval(..) => match self.kind() {
                Kind::Approve => "Approval not confirmed: the request is still pending",
                _ => "Rejection not confirmed: the request is still pending",
            }
            .to_owned(),
        }
    }
}

/// One command on its way, as the connection carries it to the reply.
#[derive(Debug, Clone)]
pub(crate) struct Click {
    target: Target,
    kind: Kind,
    seq: u64,
}

pub(crate) type Clicks = ClickOps<Target, Watch>;

/// How long an accepted Stop or Continue waits for the state before its run is read.
const REREAD_AFTER: Duration = ACCEPTED_BUBBLE_BOUND;

/// The one read of the run an accepted press was made on.
#[derive(Debug)]
pub struct Reread {
    pub(crate) target: Target,
    pub(crate) seq: u64,
    pub(crate) run: RunRef,
}

/// What that read answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// The run was read, in whatever phase it is.
    Read,
    NotFound,
    Failed,
}

/// The reads that are due, and how long until the next one is.
#[derive(Debug, Default)]
pub(crate) struct Due {
    pub(crate) reads: Vec<Reread>,
    pub(crate) wait: Option<Duration>,
}

impl Clicks {
    /// `command` was asked for by a press, which may be one of these buttons.
    pub(crate) fn pressed(&mut self, command: &Command, cache: &Cache) {
        // A new message or run control of a thread settles the lines of its earlier ones.
        let thread = match command {
            Command::Conversation(ConversationCommand::SendChat(chat)) => Some(&chat.thread),
            Command::Conversation(ConversationCommand::ContinueChat(chat)) => Some(&chat.thread),
            Command::Execution(ExecutionCommand::StopChat(stop)) => Some(&stop.thread),
            _ => None,
        };
        if let Some(thread) = thread {
            self.clear_note(&Target::Stop(thread.clone()));
            self.clear_note(&Target::Continue(thread.clone()));
        }
        if let Some(((target, _), watch)) = button_of(command).zip(Watch::of(command, cache)) {
            self.press(target, watch);
        }
    }

    /// The pressed command is leaving: what its reply is to be told.
    pub(crate) fn dispatch(&mut self, command: &Command) -> Option<Click> {
        let (target, kind) = button_of(command)?;
        let seq = self.send(&target)?;
        Some(Click { target, kind, seq })
    }

    /// `run` is the run the reply names, if it names one.
    pub(crate) fn answered(
        &mut self,
        click: &Click,
        projection: u64,
        now: Instant,
        run: Option<RunId>,
    ) {
        self.accepted(&click.target, click.seq, projection);
        if let Some(op) = self.current(&click.target, click.seq) {
            op.accepted_at = Some(now);
            if let Watch::Continue { run: named, .. } = &mut op.data {
                *named = run;
            }
        }
    }

    /// An applied event changed what `targets` were made on: a press that shows moved now stays
    /// so, whatever later events of the same batch say.
    pub(crate) fn witness(&mut self, targets: &[Option<Target>], cache: &Cache) {
        for target in targets.iter().flatten() {
            if let Some(op) = self.open.get_mut(target)
                && matches!(op.stage, Stage::Sent | Stage::Accepted(_))
                && op.data.moved(cache)
            {
                op.moved = true;
            }
        }
    }

    /// The read asked for by [`Self::observe`] left for the core.
    pub(crate) fn reread_queued(&mut self, target: &Target, seq: u64) {
        if let Some(op) = self.current(target, seq) {
            op.reread = true;
        }
    }

    /// The answer of that read. A run that was read settles the press whatever its phase: the
    /// state may have come back to what it was without any event. Nothing is said of it, and the
    /// cache stays as the events left it. After a failure the press waits for the state.
    pub(crate) fn reread(&mut self, target: &Target, seq: u64, reading: Reading) {
        if reading != Reading::Failed
            && self
                .current(target, seq)
                .is_some_and(|op| matches!(op.stage, Stage::Accepted(_)))
        {
            self.open.remove(target);
        }
    }

    pub(crate) fn lost(&mut self, click: &Click, projection: u64) {
        self.unknown(&click.target, click.seq, projection);
    }

    pub(crate) fn rejected(&mut self, click: &Click, reason: &str) {
        // The conversation's header already says why a Continue was refused.
        let note = (click.kind != Kind::Continue).then(|| click.kind.refused(reason));
        self.refused(&click.target, click.seq, note);
    }

    pub(crate) fn unsent(&mut self, command: &Command) {
        if let Some((target, kind)) = button_of(command) {
            self.not_sent(&target, kind.refused(NOT_LEFT));
        }
    }

    /// Settles what the state, or a new read of it, has decided, and says which runs are due to
    /// be read. A read counts as made only once [`Self::reread_queued`] is told.
    pub(crate) fn observe(&mut self, cache: &Cache, projection: u64, now: Instant) -> Due {
        self.settle(|_, op| match op.stage {
            Stage::Accepted(at) if projection > at || op.moved || op.data.moved(cache) => {
                Settle::Done
            }
            Stage::Unknown(at) if projection > at => {
                if op.data.standing(cache) {
                    Settle::NotConfirmed(op.data.not_confirmed())
                } else {
                    Settle::Done
                }
            }
            _ => Settle::Keep,
        });
        let mut due = Due::default();
        for (target, op) in &self.open {
            if op.reread || !matches!(op.stage, Stage::Accepted(_)) {
                continue;
            }
            let Some((at, run)) = op.accepted_at.zip(op.data.run_to_read()) else {
                continue;
            };
            let left = (at + REREAD_AFTER).saturating_duration_since(now);
            if left.is_zero() {
                due.reads.push(Reread {
                    target: target.clone(),
                    seq: op.seq,
                    run,
                });
            } else {
                due.wait = Some(due.wait.map_or(left, |wait| wait.min(left)));
            }
        }
        due
    }

    /// The button of `target` that is waiting, if one is.
    pub(crate) fn pending(&self, target: &Target) -> Option<Kind> {
        self.get(target).map(|op| op.data.kind())
    }

    /// Whether the Stop of exactly this target is waiting.
    pub(crate) fn stopping(&self, stop: &StopChat) -> bool {
        self.get(&Target::Stop(stop.thread.clone()))
            .is_some_and(|op| matches!(&op.data, Watch::Stop(pressed) if pressed == stop))
    }
}

const SHOWN: &str = "core-client-click-ops";

/// Makes the presses known to what this frame draws. The Web draws none of it: its composer's
/// buttons are the page's own.
pub(crate) fn publish(ctx: &egui::Context, clicks: &Clicks) {
    let clicks = Arc::new(if crate::core_client::web_shell::is_web(ctx) {
        Clicks::default()
    } else {
        clicks.clone()
    });
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(SHOWN), clicks));
}

/// The presses as the frame being drawn has them.
pub(crate) fn shown(ctx: &egui::Context) -> Arc<Clicks> {
    ctx.data(|data| data.get_temp::<Arc<Clicks>>(egui::Id::unique(SHOWN)))
        .unwrap_or_default()
}

/// What the lines of `target` say: that a reply was lost, or why nothing happened.
fn said<'a>(clicks: &'a Clicks, target: &Target) -> impl Iterator<Item = &'a str> {
    let lost = clicks
        .get(target)
        .filter(|op| matches!(op.stage, Stage::Unknown(_)))
        .map(|op| op.data.kind().unconfirmed());
    lost.into_iter().chain(clicks.note(target))
}

pub(crate) fn lines(ui: &mut Ui, targets: &[Target]) {
    let clicks = shown(ui.ctx());
    for text in targets.iter().flat_map(|target| said(&clicks, target)) {
        status_line(ui, text);
    }
}

/// [`lines`] under a button inside a scroll area (see [`status_lines_in_view`]).
pub(crate) fn lines_in_view(ui: &mut Ui, target: &Target) {
    let clicks = shown(ui.ctx());
    let id = ui.scope_id().with("click-lines");
    let lines: Vec<&str> = said(&clicks, target).collect();
    status_lines_in_view(ui, id, &lines);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A press of the one target whose reply was lost, settled by a read as not confirmed.
    fn unconfirmed(ops: &mut ClickOps<(), ()>) -> u64 {
        ops.press((), ());
        let seq = ops.send(&()).unwrap();
        ops.unknown(&(), seq, 0);
        ops.settle(|_, _| Settle::NotConfirmed("not confirmed".to_owned()));
        seq
    }

    // Given: a press whose reply is still to come, and no newer press on its target
    // When: the refusal arrives late
    // Then: it is told
    #[test]
    fn a_late_refusal_is_told_until_the_target_is_pressed_again() {
        let mut ops = ClickOps::default();
        let older = unconfirmed(&mut ops);

        ops.refused(&(), older, Some("older".to_owned()));

        assert_eq!(ops.note(&()), Some("older"));
    }

    // Given: a newer press on the same target, waiting and then refused
    // When: the older press is answered late, either way
    // Then: the newer press and its line stay as they are
    #[test]
    fn a_late_reply_does_not_touch_a_newer_press_or_its_line() {
        let mut ops = ClickOps::default();
        let older = unconfirmed(&mut ops);
        ops.press((), ());
        let newer = ops.send(&()).unwrap();

        ops.refused(&(), older, Some("older".to_owned()));
        ops.accepted(&(), older, 1);
        assert_eq!(ops.get(&()).map(|op| op.stage), Some(Stage::Sent));
        assert_eq!(ops.note(&()), None);

        ops.refused(&(), newer, Some("newer".to_owned()));
        ops.refused(&(), older, Some("older".to_owned()));
        assert_eq!(ops.note(&()), Some("newer"));
        ops.accepted(&(), older, 1);
        assert_eq!(ops.note(&()), Some("newer"));
    }
}
