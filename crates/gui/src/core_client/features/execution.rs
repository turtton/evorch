//! Desktop feature of the `execution` area, the Subagents tab: the subagents of
//! the selected thread's current root (then, drilled into, the children of one
//! of them) as cards of the Subagents column.
//! A thread has one root the person converses with, so its subagents are the
//! list's first level; lanes are other threads, chosen in the thread list.
//!
//! The thread's shell jobs and the working note of its current root are read here
//! too, but drawn in tabs of their own ([`ExecutionFeature::draw_shell_jobs`],
//! [`ExecutionFeature::working_note`]): `maintain` reads them whichever tab of the
//! area is in front.
//!
//! Everything shown is read from the core with a typed query; an event only
//! says that something changed, and the answer is asked for again, so an event
//! that arrives late never moves the screen back to an older state. A run that
//! left the runtime stays listed, with what became of it. Stop goes out for one
//! run of the shown thread only; the core refuses a run it no longer holds.
//!
//! The goal and the plan of the selected thread are read in `maintain`, while
//! the tab is hidden too, because the conversation's composer band shows them
//! ([`ExecutionFeature::band`]); this tab does not draw the goal. What is
//! pressed in the band or the Plan tab is queued here and leaves in the next
//! `maintain`.
//!
//! The names of runs, from the listings and from a run read on request
//! ([`ExecutionFeature::want_name`]), title the subagent tabs the shell opens.
use std::collections::{BTreeMap, BTreeSet, HashSet};

mod card;
mod goal_presses;
mod lane_rows;
pub mod queued_input;
mod side_commands;

pub use side_commands::{BtwCardView, CardState};

use crate::core_client::subagent_panes::scope::{AgentsAction, LaneRow, ListView};

use super::diagnostics::DiagnosticsFeature;
use super::layout::{ListWindow, Tail, TailAction, following, list_area, list_tail, row_pitch};
use super::{
    Availability, Feature, FeatureAction, FeatureContext, FeatureError, FeatureId, FeatureReply,
    FeatureRequest, Visibility,
};
use crate::core_client::click_ops::{ClickOps, Settle, Stage};
use crate::core_client::run_tabs::RunPane;
use crate::model::conversation_plan::{PlanState, ReadFailure, ReadKind};
use crate::panes::conversation_plan::{PlanBand, PlanPanelAction};
use crate::panes::goal_widgets::{GoalAction, GoalPress};
use crate::panes::run_card_widgets::WorkingNote;
use crate::theme::{text::muted, tokens::SP_2, widgets::empty_state};
use workbench_protocol::{
    commands::{Command, SetGoalChecksPaused, SetGoalReview, StopRun, ThreadTarget},
    errors::{ErrorCode, RetryAdvice},
    events::UiEvent,
    handshake::Capability,
    ids::{OperationId, PageCursor, RunId, ThreadId},
    namespaces::{
        ConversationCommand, ConversationQuery, ExecutionCommand, ExecutionEvent, ExecutionQuery,
        ExecutionReply,
        execution::{
            CancelBtw, GetBtw, GoalView, LearningStage, LearningStageView, RunDetail,
            RunDetailsQuery, RunRef, RunScope, ThreadExecution,
        },
    },
    queries::{PageRequest, Query, QueryReply},
};

/// How many name reads are in flight at once. One frame may run several passes, and each
/// read is answered from the thread's whole run list, so the bound is on what is still
/// unanswered rather than on what one pass asks.
pub(crate) const NAME_READS_IN_FLIGHT: usize = 8;

/// How many times one session asks for a run's name the core refused for a while (busy,
/// draining, its storage away): a refusal that lasts leaves the tab untitled instead of
/// asking again on every frame. The next session asks again.
const NAME_READ_ATTEMPTS: u8 = 3;

/// What a request in flight was for.
#[derive(Debug, Clone)]
enum Pending {
    ShellOutput {
        generation: u64,
    },
    Runs {
        thread: ThreadId,
        root: RunId,
        path: Vec<RunId>,
    },
    Execution {
        thread: ThreadId,
    },
    /// A read of a run for its name or model. `agents` when the Agents tab asked: its reads are
    /// asked again only by a pass that draws it, so a failure of one queues nothing here.
    Name {
        target: RunRef,
        agents: bool,
    },
    /// A goal's switch, with the press that asked for it.
    Goal(Option<goal_presses::Sent>),
    /// A press that closes a side question still being answered.
    BtwCancel(side_commands::Cancel),
    /// A command; `stop` is the row whose Stop it is, with the number of that press.
    Command {
        label: &'static str,
        stop: Option<(RunId, u64)>,
    },
    Btw {
        thread: ThreadId,
        operation: OperationId,
    },
    Plan {
        kind: ReadKind,
        generation: u64,
    },
    /// The words of a queued input, for Edit or Restore.
    QueuedRead,
    /// The withdrawal that an Edit makes before its words reach the composer.
    QueuedWithdraw,
}

/// A cursor chain is read serially and published as one prefix. Keeping the old
/// prefix visible avoids losing a row (or its pointer target) between pages.
#[derive(Default)]
struct RunsRead {
    tag: Option<u64>,
    items: Vec<RunDetail>,
    ids: HashSet<RunId>,
    pages: usize,
    target_pages: usize,
    next_cursor: Option<PageCursor>,
    /// The read continues the shown prefix from its cursor, rather than rereading it.
    appending: bool,
    /// The read was started by Retry: its end is what recovers the list from the failure.
    recovers: bool,
}

/// A runs read the core failed, which is not sent again until the person asks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunsFailure {
    /// The next page of the shown prefix.
    Page,
    /// The prefix itself.
    Refresh,
}

/// The working note belongs to the thread's current root, which a new root changes. From
/// the event of a root other than the one `execution` names until the read made after
/// it is answered, the note of the old root is not shown.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum NoteHold {
    #[default]
    Settled,
    /// The event came; the read that follows it was not sent yet.
    Queued,
    /// The read with this tag follows the event.
    Sent(u64),
}

#[derive(Default)]
pub struct ExecutionFeature {
    shell_jobs: crate::core_client::shell_jobs::ShellJobsPanel,
    next_tag: u64,
    /// Ties a tag to its meaning. Kept across `reset`.
    pending: BTreeMap<u64, Pending>,
    /// The thread the data below belongs to.
    thread: Option<ThreadId>,
    /// The thread's current root, whose subagents are the first level.
    root: Option<RunId>,
    /// The runs drilled into, outermost first; empty shows the root's subagents.
    path: Vec<RunId>,
    runs: Vec<RunDetail>,
    next_cursor: Option<PageCursor>,
    loaded_pages: usize,
    /// A read of the runs failed since the list was last started over: the lane rows it held
    /// back are shown and stay shown, whatever a Retry then reads.
    lanes_released: bool,
    /// Retry was pressed and has not started its read yet.
    recovering: bool,
    runs_read: Option<RunsRead>,
    /// While set, reaching the end of the list reads no further page.
    runs_failure: Option<RunsFailure>,
    execution: Option<ThreadExecution>,
    /// Whether `execution` may still be of the root before the one that just appeared.
    note_hold: NoteHold,
    /// The pressed Stops of runs, shown on their rows until the runs read after the answer
    /// settle them.
    stops: ClickOps<RunId, ()>,
    runs_stale: bool,
    execution_stale: bool,
    more_requested: bool,
    window: ListWindow,
    plan: PlanState,
    btw: side_commands::SideQuestions,
    queued: queued_input::QueuedInputs,
    /// The Plan tab was drawn since the last `maintain`.
    plan_drawn: bool,
    /// The Plan tab was drawn before the last `maintain`: its reads are due.
    plan_shown: bool,
    goal_actions: Vec<GoalAction>,
    /// The pressed switches of goals that the core has not settled.
    goals: goal_presses::GoalPresses,
    plan_actions: Vec<PlanPanelAction>,
    /// The row whose Open pane was pressed last, until the shell opens its tab.
    open_pane: Option<RunPane>,
    /// What the Agents tab's filter shows, set by the shell before the list is drawn; none
    /// lists the thread's own subagents only.
    agents: Option<ListView>,
    /// What was pressed on a lane's row, until the shell acts on it.
    agent_actions: Vec<AgentsAction>,
    /// The display name of each run read so far, kept across `reset`.
    names: BTreeMap<RunId, String>,
    /// The model (`profile/model`) the core last reported for each live run read so far.
    models: BTreeMap<RunId, String>,
    /// Root whose model the header has requested since the last thread invalidation.
    /// A new agent attempt can change it, and the children listing excludes the root.
    header_roots: BTreeMap<ThreadId, RunId>,
    /// The runs whose names the shell wants and that were not asked for yet.
    wanted_names: BTreeMap<RunId, ThreadId>,
    /// The runs whose names were asked for, so each is asked once per session unless the
    /// read went unanswered or was refused for a while.
    asked_names: BTreeSet<RunId>,
    /// The runs whose model the shell wants and that were not asked for yet, with whether
    /// each was live when wanted.
    wanted_models: BTreeMap<RunId, (ThreadId, bool)>,
    /// The runs whose model was asked for this session, with whether the run was live then:
    /// a read made while it was not does not stand in for one once it works.
    asked_models: BTreeMap<RunId, bool>,
    /// The runs the Agents tab would have named, as the last frame that followed it saw them.
    /// They are asked for by the pass that draws the tab and by no other, and are not kept
    /// beyond it: a hidden or minimized window asks nothing of them.
    agent_names: BTreeMap<RunId, ThreadId>,
    /// The model the Agents tab would have for the finished run it has open, with whether the
    /// run is live.
    agent_model: Option<(ThreadId, RunId, bool)>,
    /// How often this session's name read of a run was refused for a while.
    name_refusals: BTreeMap<RunId, u8>,
    /// The last `maintain` could ask for names: a thread was selected and the area was
    /// available. Until one can, wanted names wait without drawing the view again.
    names_askable: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ExecutionBand<'a> {
    pub thread: &'a ThreadId,
    pub goal: Option<&'a GoalView>,
    pub goal_press: GoalPress<'a>,
    pub plan: PlanBand<'a>,
}

impl ExecutionFeature {
    pub fn band(&self) -> Option<ExecutionBand<'_>> {
        let thread = self.thread.as_ref()?;
        let goal = self
            .execution
            .as_ref()
            .filter(|execution| &execution.thread == thread)
            .and_then(|execution| execution.goal.as_ref());
        Some(ExecutionBand {
            thread,
            goal,
            goal_press: goal.map_or_else(Default::default, |goal| {
                self.goals.view(thread.as_str(), goal.goal.as_str())
            }),
            plan: PlanBand {
                summary: self
                    .plan
                    .summary()
                    .filter(|summary| &summary.thread == thread),
            },
        })
    }

    /// The learning jobs the core named for `thread`; another thread's are never shown.
    pub fn learning_stages(&self, thread: &ThreadId) -> &[LearningStageView] {
        self.execution
            .as_ref()
            .filter(|execution| &execution.thread == thread)
            .map_or(&[], |execution| execution.learning.as_slice())
    }

    /// The composer sent a side question as `operation`.
    pub fn ask_btw(&mut self, thread: ThreadId, operation: OperationId, question: String) {
        self.btw.ask(thread, operation, question);
    }

    /// The side question's card was closed.
    pub fn close_btw(&mut self, thread: &ThreadId) {
        self.btw.close(thread);
    }

    /// What the queue of follow-ups shows of the Edit or Restore in progress.
    pub fn queue_view(&self) -> queued_input::QueueView {
        self.queued.view()
    }

    /// Edit or Restore pressed in the queue, or its failure dismissed.
    pub fn queue_intent(&mut self, intent: queued_input::Intent) {
        self.queued.intent(intent);
    }

    /// The frame compares the composer with what the operation started from.
    pub fn queue_poll(
        &mut self,
        selected: Option<&ThreadId>,
        current: impl Fn(&ThreadId) -> queued_input::Guard,
    ) -> queued_input::Polled {
        let poll = self.queued.poll(selected, current);
        queued_input::Polled {
            poll,
            wants_pass: self.queued.wants_pass(),
            receipts: self.queued.take_receipts_wanted(),
        }
    }

    pub fn queue_selected(&mut self, selected: Option<&ThreadId>) {
        self.queued.observe(selected);
    }

    pub fn queue_withdrawal(
        &mut self,
        can_read: bool,
        selected: Option<&ThreadId>,
        current: impl Fn(&ThreadId) -> queued_input::Guard,
    ) -> Option<FeatureAction> {
        let withdraw = self.queued.next_withdrawal(can_read, selected, current)?;
        let tag = self.tag(Pending::QueuedWithdraw);
        self.queued.sent(tag);
        Some(FeatureAction {
            feature: FeatureId::Execution,
            tag,
            request: FeatureRequest::Command(Command::Conversation(
                ConversationCommand::WithdrawFollowUp(withdraw),
            )),
        })
    }

    pub fn btw_card(&self, thread: &ThreadId) -> Option<BtwCardView<'_>> {
        self.btw.card(thread)
    }

    /// The shell jobs of `thread` in the Shell jobs tab. The jobs are the client's, the
    /// output of the selected one is read in `maintain`; nothing here waits for the
    /// thread's runs.
    pub fn draw_shell_jobs(
        &mut self,
        ui: &mut egui::Ui,
        thread: Option<&ThreadId>,
        catalog: &crate::core_client::shell_jobs::JobCatalog,
    ) {
        egui::ScrollArea::vertical()
            .id_salt("core-shell-jobs-tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin::same(SP_2 as i8))
                    .show(ui, |ui| self.shell_jobs.render(ui, thread, catalog));
            });
    }

    /// What the Working note tab shows for `selected`: the latest note of the thread's
    /// current root. A note read for another thread or root is never shown for this one,
    /// whatever the order the selection and the reads arrive in.
    pub fn working_note(&self, selected: Option<&ThreadId>) -> WorkingNote<'_> {
        let Some(selected) = selected else {
            return WorkingNote::NoThread;
        };
        let Some(execution) = self.execution.as_ref().filter(|execution| {
            self.thread.as_ref() == Some(selected)
                && &execution.thread == selected
                && self.note_hold == NoteHold::Settled
        }) else {
            return WorkingNote::Reading;
        };
        match &execution.ledger {
            Some(ledger) if execution.root_run.as_ref() == Some(&ledger.run) => {
                let (run, seq) = (ledger.run.as_str(), ledger.seq.get());
                if ledger.body.is_empty() {
                    WorkingNote::Cleared { run, seq }
                } else {
                    WorkingNote::Note {
                        run,
                        seq,
                        body: &ledger.body,
                        truncated: ledger.truncated,
                    }
                }
            }
            _ => WorkingNote::Empty,
        }
    }

    pub fn plan_state(&self) -> &PlanState {
        &self.plan
    }

    /// The Plan tab was drawn this frame. Returns whether it was hidden
    /// before, so its reads wait for one more frame.
    pub fn plan_drawn(&mut self) -> bool {
        self.plan_drawn = true;
        !self.plan_shown
    }

    pub fn take_open_pane(&mut self) -> Option<RunPane> {
        self.open_pane.take()
    }

    /// What the Agents tab's filter shows of the lanes, for the list drawn next.
    pub fn set_agents(&mut self, view: &ListView) {
        match &mut self.agents {
            Some(held) => held.clone_from(view),
            None => self.agents = Some(view.clone()),
        }
    }

    /// What was pressed on a lane's row in the list drawn last.
    pub fn take_agent_actions(&mut self) -> Vec<AgentsAction> {
        std::mem::take(&mut self.agent_actions)
    }

    /// The display name of `run`, once a listing or a run read named it.
    pub fn run_name(&self, run: &RunId) -> Option<&str> {
        self.names.get(run).map(String::as_str)
    }

    /// The model of `run` as the last listing or run read of it said; a run that only
    /// history remains of has none, and keeps what was read while it lived.
    pub fn run_model(&self, run: &RunId) -> Option<&str> {
        self.models.get(run).map(String::as_str)
    }

    /// Keep the previous label visible while refreshing. An older read still in
    /// flight cannot satisfy an invalidation that followed it.
    pub fn root_model(&mut self, thread: &ThreadId, root: &RunId, live: bool) -> Option<&str> {
        if self.header_roots.get(thread) != Some(root) {
            if !self
                .pending
                .values()
                .any(|read| matches!(read, Pending::Name { target, .. } if &target.run == root))
            {
                self.header_roots.insert(thread.clone(), root.clone());
                self.asked_models.remove(root);
                self.wanted_models
                    .insert(root.clone(), (thread.clone(), live));
            }
        } else if !self.models.contains_key(root) {
            self.want_model(thread.clone(), root.clone(), live);
        }
        self.run_model(root)
    }

    /// Ask the core for `run`'s name in a later `maintain`, once.
    pub fn want_name(&mut self, thread: ThreadId, run: RunId) {
        if !self.names.contains_key(&run) && !self.asked_names.contains(&run) {
            self.wanted_names.insert(run, thread);
        }
    }

    /// Ask the core for `run`'s model in a later `maintain`, whether its name is known or
    /// not. Once per session while the run is not live, and once more when it is live: a
    /// run history only remained of gets a model when it works again.
    /// Wait for any outstanding run read first; its reply may already carry the model.
    pub fn want_model(&mut self, thread: ThreadId, run: RunId, live: bool) {
        if !self.models.contains_key(&run)
            && !self.model_asked(&run, live)
            && !self
                .pending
                .values()
                .any(|read| matches!(read, Pending::Name { target, .. } if target.run == run))
        {
            self.wanted_models.insert(run, (thread, live));
        }
    }

    /// What the Agents tab shows without a name or a model, in place of what it showed before.
    /// Nothing is asked here: [`Self::send_agent_reads`] asks, from the pass that draws the tab.
    pub fn set_agent_wants(
        &mut self,
        names: impl IntoIterator<Item = (ThreadId, RunId)>,
        model: Option<(ThreadId, RunId, bool)>,
    ) {
        self.agent_names = names
            .into_iter()
            .filter(|(_, run)| !self.names.contains_key(run) && !self.asked_names.contains(run))
            .map(|(thread, run)| (run, thread))
            .collect();
        self.agent_model = model.filter(|(_, run, live)| {
            !self.models.contains_key(run)
                && !self.model_asked(run, *live)
                && !self
                    .pending
                    .values()
                    .any(|read| matches!(read, Pending::Name { target, .. } if &target.run == run))
        });
    }

    fn model_asked(&self, run: &RunId, live: bool) -> bool {
        self.asked_models
            .get(run)
            .is_some_and(|asked_live| *asked_live || !live)
    }

    /// Names are wanted that the next `maintain` may ask for: the view draws again. While
    /// [`NAME_READS_IN_FLIGHT`] are unanswered, their answers draw it; while no thread is
    /// selected or the area is unavailable, the `maintain` that can ask is drawn by the
    /// selection or the connection that makes it so.
    pub fn names_waiting(&self) -> bool {
        self.names_askable
            && !(self.wanted_names.is_empty() && self.wanted_models.is_empty())
            && self.name_reads_in_flight() < NAME_READS_IN_FLIGHT
    }

    fn name_reads_in_flight(&self) -> usize {
        self.pending
            .values()
            .filter(|pending| matches!(pending, Pending::Name { .. }))
            .count()
    }

    /// The read of a run's name is also the read of its model: the reply carries both. A run
    /// the core names no model for, as one only history remains of, is not asked again for
    /// one while it is not live; one that works later is asked once more.
    fn mark_model_asked_with_name(&mut self, run: &RunId) {
        let live = self
            .wanted_models
            .remove(run)
            .map(|(_, live)| live)
            .or_else(|| {
                self.agent_model
                    .take_if(|(_, wanted, _)| wanted == run)
                    .map(|(_, _, live)| live)
            })
            .unwrap_or(false);
        *self.asked_models.entry(run.clone()).or_insert(live) |= live;
    }

    /// Asks for wanted names while fewer than [`NAME_READS_IN_FLIGHT`] are unanswered, so
    /// a thread opened on many subagents leaves room in the client's queue (and the
    /// core's) for everything else. A name a listing taught meanwhile is not asked for.
    fn send_name_reads(&mut self, ctx: &mut FeatureContext<'_>) {
        self.send_reads(ctx, false);
    }

    /// Asks for what the Agents tab shows without a name or model. Called only by a pass that
    /// has just drawn the tab, so a hidden tab, a tab behind another and a minimized window
    /// ask nothing. What the window of reads in flight leaves unasked is dropped: the next
    /// pass that draws the tab works it out again from what is still missing.
    pub(super) fn send_agent_reads(&mut self, ctx: &mut FeatureContext<'_>) {
        if self.thread.is_some() && self.names_askable && !ctx.reads_held() {
            self.send_reads(ctx, true);
        }
        self.agent_names.clear();
        self.agent_model = None;
    }

    fn send_reads(&mut self, ctx: &mut FeatureContext<'_>, agents: bool) {
        let mut in_flight = self.name_reads_in_flight();
        while in_flight < NAME_READS_IN_FLIGHT {
            let target = if let Some((run, thread)) = self.wanted_names.pop_first() {
                if self.names.contains_key(&run) || !self.asked_names.insert(run.clone()) {
                    continue;
                }
                self.mark_model_asked_with_name(&run);
                RunRef { thread, run }
            } else if agents && let Some((run, thread)) = self.agent_names.pop_first() {
                if self.names.contains_key(&run) || !self.asked_names.insert(run.clone()) {
                    continue;
                }
                self.mark_model_asked_with_name(&run);
                RunRef { thread, run }
            } else if let Some((run, (thread, live))) = self.wanted_models.pop_first() {
                // The header can ask again even when the old model is still displayed.
                if (self.header_roots.get(&thread) != Some(&run) && self.models.contains_key(&run))
                    || self.model_asked(&run, live)
                {
                    continue;
                }
                self.asked_models.insert(run.clone(), live);
                RunRef { thread, run }
            } else if agents && let Some((thread, run, live)) = self.agent_model.take() {
                if self.models.contains_key(&run) || self.model_asked(&run, live) {
                    continue;
                }
                self.asked_models.insert(run.clone(), live);
                RunRef { thread, run }
            } else {
                break;
            };
            let tag = self.tag(Pending::Name {
                target: target.clone(),
                agents,
            });
            ctx.query(tag, Query::Execution(ExecutionQuery::GetRun(target)));
            in_flight += 1;
        }
    }

    fn learn_names<'r>(&mut self, runs: impl IntoIterator<Item = &'r RunDetail>) {
        for run in runs {
            if !run.name.is_empty() {
                self.names.insert(run.summary.id.clone(), run.name.clone());
            }
            if let Some(model) = run.model.as_ref().filter(|model| !model.is_empty()) {
                self.models.insert(run.summary.id.clone(), model.clone());
            }
        }
    }

    /// The thread's current root as the core's thread execution names it, else the
    /// thread's only run without a parent. `None` while neither is known yet, so a
    /// root shown stays until the core says otherwise.
    fn resolve_root(&self, ctx: &FeatureContext<'_>) -> Option<Option<RunId>> {
        let thread = self.thread.as_ref()?;
        let fallback = || {
            crate::core_client::conversation::current_root(ctx.cache(), thread, None)
                .map(|run| run.id.clone())
        };
        match self.execution.as_ref().filter(|e| &e.thread == thread) {
            Some(execution) => Some(execution.root_run.clone().or_else(fallback)),
            None => fallback().map(Some),
        }
    }

    pub fn enqueue_goal(&mut self, action: GoalAction) {
        self.goals.press(&action);
        self.goal_actions.push(action);
    }

    /// The presses not yet sent have nothing to be sent on.
    fn drop_goal_actions(&mut self) {
        for action in std::mem::take(&mut self.goal_actions) {
            self.goals.not_sent(&action);
        }
    }

    pub fn enqueue_plan(&mut self, action: PlanPanelAction) {
        self.plan_actions.push(action);
    }

    fn send_goal_actions(&mut self, ctx: &mut FeatureContext<'_>, thread: &ThreadId) {
        for action in std::mem::take(&mut self.goal_actions) {
            let goal = self.execution.as_ref().and_then(|e| e.goal.as_ref());
            let command = goal.and_then(|goal| match &action {
                GoalAction::Review {
                    thread_id,
                    goal_id,
                    enabled,
                } if thread_id == thread.as_str() && goal_id == goal.goal.as_str() => {
                    Some(goal_review(thread, goal, *enabled))
                }
                GoalAction::ChecksPaused {
                    thread_id,
                    goal_id,
                    paused,
                } if thread_id == thread.as_str() && goal_id == goal.goal.as_str() => {
                    Some(goal_checks_paused(thread, goal, *paused))
                }
                _ => None,
            });
            let Some(command) = command else {
                self.goals.not_sent(&action);
                continue;
            };
            let sent = self.goals.send(&action);
            let tag = self.tag(Pending::Goal(sent));
            ctx.command(tag, command);
        }
    }

    fn send_queued(&mut self, ctx: &mut FeatureContext<'_>) {
        if let Some(query) = self.queued.next_read(ctx.has(Capability::InputReceipts)) {
            let tag = self.tag(Pending::QueuedRead);
            ctx.query(
                tag,
                Query::Conversation(ConversationQuery::GetInputDraft(query)),
            );
            self.queued.sent(tag);
        }
    }

    fn send_btw(&mut self, ctx: &mut FeatureContext<'_>) {
        let outgoing = self.btw.take_outgoing();
        for (thread, operation) in outgoing.reads {
            let tag = self.tag(Pending::Btw {
                thread,
                operation: operation.clone(),
            });
            ctx.query(
                tag,
                Query::Execution(ExecutionQuery::GetBtw(GetBtw {
                    operation_id: operation,
                })),
            );
        }
        for cancel in outgoing.cancels {
            let operation_id = cancel.operation.clone();
            let tag = self.tag(Pending::BtwCancel(cancel));
            ctx.command(
                tag,
                Command::Execution(ExecutionCommand::CancelBtw(CancelBtw { operation_id })),
            );
        }
    }

    /// The read with `tag` was answered: the note is the new root's, if there is one.
    fn release_note(&mut self, tag: u64) {
        if self.note_hold == NoteHold::Sent(tag) {
            self.note_hold = NoteHold::Settled;
        }
    }

    fn tag(&mut self, pending: Pending) -> u64 {
        self.next_tag += 1;
        self.pending.insert(self.next_tag, pending);
        self.next_tag
    }

    fn switch_thread(&mut self, thread: Option<ThreadId>) {
        self.thread = thread;
        self.root = None;
        self.path.clear();
        self.clear_runs();
        self.execution = None;
        self.note_hold = NoteHold::Settled;
        self.execution_stale = self.thread.is_some();
        self.plan.set_thread(self.thread.clone());
        self.plan_actions.clear();
        self.drop_goal_actions();
        self.open_pane = None;
    }

    /// Show the children of `run`: a new level below the current one.
    fn drill_into(&mut self, run: RunId) {
        self.path.push(run);
        self.clear_runs();
    }

    fn clear_runs(&mut self) {
        self.runs.clear();
        self.window.reset();
        self.next_cursor = None;
        self.loaded_pages = 0;
        self.lanes_released = false;
        self.recovering = false;
        self.runs_read = None;
        self.runs_failure = None;
        self.more_requested = false;
        self.runs_stale = self.thread.is_some();
    }

    fn parent(&self) -> Option<&RunId> {
        self.path.last().or(self.root.as_ref())
    }

    fn request_runs(&mut self, ctx: &mut FeatureContext<'_>) {
        // The runs of the Agents tab, and their next page, are asked for once the cut is replaced;
        // the install clears them and the next draw asks from the first page.
        if ctx.reads_held() {
            return;
        }
        let (Some(thread), Some(root), Some(parent)) = (
            self.thread.clone(),
            self.root.clone(),
            self.parent().cloned(),
        ) else {
            return;
        };
        if self.runs_read.is_none() {
            let more =
                self.more_requested && self.next_cursor.is_some() && self.runs_failure.is_none();
            self.more_requested = false;
            if self.runs_stale {
                self.runs_stale = false;
                self.runs_read = Some(RunsRead {
                    target_pages: self.loaded_pages.max(1) + usize::from(more),
                    recovers: std::mem::take(&mut self.recovering),
                    ..Default::default()
                });
            } else if more {
                self.runs_read = Some(RunsRead {
                    items: self.runs.clone(),
                    ids: self.runs.iter().map(|run| run.summary.id.clone()).collect(),
                    pages: self.loaded_pages,
                    target_pages: self.loaded_pages + 1,
                    next_cursor: self.next_cursor.clone(),
                    recovers: std::mem::take(&mut self.recovering),
                    appending: true,
                    ..Default::default()
                });
            }
        }
        let Some(read) = &self.runs_read else {
            return;
        };
        if read.tag.is_some() {
            return;
        }
        let cursor = read.next_cursor.clone();
        let tag = self.tag(Pending::Runs {
            thread: thread.clone(),
            root,
            path: self.path.clone(),
        });
        self.runs_read.as_mut().unwrap().tag = Some(tag);
        ctx.query(
            tag,
            Query::Execution(ExecutionQuery::ListRunDetails(RunDetailsQuery {
                thread,
                scope: RunScope::Children { parent },
                page: PageRequest {
                    cursor,
                    ..PageRequest::default()
                },
            })),
        );
    }

    fn command(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        label: &'static str,
        stop: Option<(RunId, u64)>,
        command: Command,
    ) {
        let tag = self.tag(Pending::Command { label, stop });
        ctx.command(tag, command);
    }

    /// The runs were just read: a Stop of a run that can no longer be stopped is done.
    fn settle_stops(&mut self) {
        let runs = &self.runs;
        // A read finished while the list is still stale was begun before what made it so, which
        // may be the lost reply: only one begun after can say that nothing happened.
        let fresh = !self.runs_stale;
        self.stops.settle(
            |id, op| match runs.iter().find(|run| &run.summary.id == id) {
                Some(run) if !card::is_stoppable(run) => Settle::Done,
                Some(_) if fresh && matches!(op.stage, Stage::Unknown(_)) => {
                    Settle::NotConfirmed("Stop not confirmed: the run is still running".to_owned())
                }
                _ => Settle::Keep,
            },
        );
    }

    fn draw_path(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Root").clicked() {
                self.path.clear();
                self.clear_runs();
                return;
            }
            for index in 0..self.path.len() {
                let id = self.path[index].clone();
                ui.label("›");
                if ui.button(id.as_str()).clicked() && index + 1 < self.path.len() {
                    self.path.truncate(index + 1);
                    self.clear_runs();
                    break;
                }
            }
        });
    }

    fn draw_runs(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        thread: &ThreadId,
        diagnostics: Option<&DiagnosticsFeature>,
        visible: &mut BTreeSet<RunId>,
        view: &ListView,
    ) {
        if !self.path.is_empty() {
            self.draw_path(ui);
        }
        if self.path.is_empty() {
            let learning = self.learning_stages(thread);
            if learning
                .iter()
                .any(|job| job.stage != LearningStage::Failed)
            {
                draw_learning(ui, learning);
            }
        }
        let read_once = self.loaded_pages > 0;
        if self.runs.is_empty() && (read_once || (!self.runs_stale && self.runs_read.is_none())) {
            ui.label(muted("No subagents of this run"));
        }
        let mut drill = None;
        let mut stop = None;
        let mut open = None;
        let mut retry = false;
        let now = diagnostics.map_or_else(web_time::Instant::now, DiagnosticsFeature::now);
        let pitch = row_pitch(ui, 3);
        let failure = self.runs_failure;
        self.lanes_released |= failure.is_some();
        let lane_rows: &[LaneRow] = if view.lanes { &view.rows } else { &[] };
        // The lane rows older than the last local run read wait for the pages that may still
        // come, so that a page arriving later only appends to what is shown. Once a read has
        // failed they are shown, and a Retry does not take them away again while it is read.
        let holds_lanes =
            !self.lanes_released && (self.loaded_pages == 0 || self.next_cursor.is_some());
        let merged = merge_rows(&self.runs, lane_rows, holds_lanes);
        let shown = self.window.visible(merged.len(), pitch);
        let tail = Tail {
            unshown: shown < merged.len(),
            more: self.next_cursor.is_some() && failure.is_none(),
            reading: self.runs_read.is_some() || self.runs_stale || self.more_requested,
            // Told by the retry icon above the list, not here.
            failure: None,
            // The list pages itself in as it is scrolled; it does not announce its end.
            finished: false,
            end_note: None,
            retry: "",
        };
        let earlier = if self.path.is_empty() {
            self.earlier_roots(ctx.cache(), thread)
        } else {
            Vec::new()
        };
        let follows: &[&str] = if earlier.is_empty() {
            &[]
        } else {
            &["execution-earlier"]
        };
        let rows = &merged[..shown];
        let mut tail_action = TailAction::None;
        let mut lane_action = None;
        let show_lanes = view.lanes;
        let (retry_runs, retry_lanes) =
            lane_rows::draw_failures(ui, failure.is_some(), view.lanes.then_some(view));
        retry |= retry_runs;
        self.agent_actions.extend(retry_lanes);
        list_area(
            ui,
            "execution-runs",
            follows,
            Some(&mut self.window),
            |ui| {
                for item in rows {
                    let run = match item {
                        Merged::Lane(row) => {
                            if let Some(pressed) = lane_rows::draw_row(ui, row, &self.names) {
                                lane_action = Some(pressed);
                            }
                            continue;
                        }
                        Merged::Local(run) => *run,
                    };
                    let id = &run.summary.id;
                    let context = ctx
                        .cache()
                        .runs
                        .get(id.as_str())
                        .and_then(|run| run.context);
                    let usage =
                        diagnostics.and_then(|diagnostics| diagnostics.run_usage(thread, id));
                    let wall = diagnostics.and_then(|diagnostics| diagnostics.run_wall(thread, id));
                    let (action, in_view) = card::run_card(
                        ui,
                        run,
                        card::shown(run, ctx.cache()),
                        card::CardMetrics {
                            usage,
                            wall,
                            now,
                            context,
                            notice: ctx.cache().cache_notices.get(id.as_str()),
                            idle_compact_due_at: ctx
                                .cache()
                                .runs
                                .get(id.as_str())
                                .and_then(|run| run.idle_compact_due_at),
                        },
                        &self.stops,
                    );
                    if in_view {
                        visible.insert(id.clone());
                    }
                    match action {
                        Some(card::CardAction::Drill) => drill = Some(run.summary.id.clone()),
                        Some(card::CardAction::Stop) => stop = Some(run.summary.id.clone()),
                        Some(card::CardAction::Open) => {
                            open = Some(RunPane {
                                thread: thread.clone(),
                                run: run.summary.id.clone(),
                                name: run.name.clone(),
                                child: run.summary.parent_run.is_some(),
                            });
                        }
                        None => {}
                    }
                }
                if show_lanes {
                    lane_rows::draw_status(ui, view);
                }
                tail_action = list_tail(ui, &tail);
            },
        );
        if !earlier.is_empty() {
            drill = drill.or_else(|| {
                following(ui, "execution-earlier", |ui| {
                    Self::draw_earlier_roots(ui, &earlier)
                })
            });
        }
        if let Some(run) = drill {
            visible.clear();
            self.drill_into(run);
        }
        if open.is_some() {
            self.open_pane = open;
        }
        self.agent_actions.extend(lane_action);
        if let Some(run) = stop {
            self.stops.press(run.clone(), ());
            let press = self.stops.send(&run).map(|seq| (run.clone(), seq));
            self.command(ctx, "Stop run", press, stop_run(thread, run));
            // This frame is drawn again, so that it shows the button as waiting.
            ui.ctx().request_discard("show the run as stopping");
        }
        match tail_action {
            TailAction::Reveal => self.window.reveal(pitch),
            TailAction::Next => self.more_requested = true,
            TailAction::Retry => retry = true,
            TailAction::None => {}
        }
        if retry {
            self.recovering = self.runs_failure.is_some();
            match self.runs_failure.take() {
                Some(RunsFailure::Page) => self.more_requested = true,
                Some(RunsFailure::Refresh) => self.runs_stale = true,
                None => {}
            }
            ui.ctx().request_repaint();
        }
    }

    /// The thread's other roots that have subagents, as a root stopped before the
    /// person wrote again leaves them, whose subagents may still run: each drills into
    /// its subagents, so every subagent the tab's title counts can be reached.
    fn earlier_roots(
        &self,
        cache: &crate::core_client::cache::Cache,
        thread: &ThreadId,
    ) -> Vec<(RunId, usize)> {
        let mut children = BTreeMap::<&RunId, usize>::new();
        for run in cache.runs.values().filter(|run| &run.thread == thread) {
            if let Some(parent) = &run.parent_run {
                *children.entry(parent).or_default() += 1;
            }
        }
        let mut earlier: Vec<_> = cache
            .runs
            .values()
            .filter(|run| {
                &run.thread == thread
                    && run.parent_run.is_none()
                    && Some(&run.id) != self.root.as_ref()
            })
            .filter_map(|root| Some((root.id.clone(), *children.get(&root.id)?)))
            .collect();
        earlier.sort_by(|a, b| a.0.cmp_newest_first(&b.0));
        earlier
    }

    fn draw_earlier_roots(ui: &mut egui::Ui, earlier: &[(RunId, usize)]) -> Option<RunId> {
        ui.label(muted("Earlier roots"));
        let mut drill = None;
        for (root, count) in earlier {
            if ui
                .button(format!("{} · Subagents ({count})", root.as_str()))
                .clicked()
            {
                drill = Some(root.clone());
            }
        }
        drill
    }
}

/// One row of the Agents list: a subagent of the thread's current parent, or one under a lane.
enum Merged<'a> {
    Local(&'a RunDetail),
    Lane(&'a LaneRow),
}

/// The thread's own subagents `local` and the lane rows `lanes`, each newest first, as one list
/// newest first. Every local row is kept in the order the core gave it, whatever that is.
/// While `hold` is set (more local pages may come), the lane rows older than the last local row
/// read, or all of them while none is read, are left out: the pages still to come are older than
/// that row and can only append to what is listed.
fn merge_rows<'a>(local: &'a [RunDetail], lanes: &'a [LaneRow], hold: bool) -> Vec<Merged<'a>> {
    let mut merged = Vec::with_capacity(local.len() + lanes.len());
    let mut lanes = lanes.iter().peekable();
    for run in local {
        while let Some(row) = lanes
            .next_if(|row| row.run.cmp_newest_first(&run.summary.id) == std::cmp::Ordering::Less)
        {
            merged.push(Merged::Lane(row));
        }
        merged.push(Merged::Local(run));
    }
    if !hold {
        merged.extend(lanes.map(Merged::Lane));
    }
    merged
}

fn no_runs(ui: &mut egui::Ui) {
    empty_state(
        ui,
        "No runs in this thread",
        "Start a conversation to see its agent runs.",
        None,
    );
}

fn stop_run(thread: &ThreadId, run: RunId) -> Command {
    Command::Execution(ExecutionCommand::StopRun(StopRun {
        thread: thread.clone(),
        run,
    }))
}

fn goal_review(thread: &ThreadId, goal: &GoalView, enabled: bool) -> Command {
    Command::Execution(ExecutionCommand::SetGoalReview(SetGoalReview {
        thread: thread.clone(),
        goal: goal.goal.clone(),
        enabled,
    }))
}

fn goal_checks_paused(thread: &ThreadId, goal: &GoalView, paused: bool) -> Command {
    Command::Execution(ExecutionCommand::SetGoalChecksPaused(SetGoalChecksPaused {
        thread: thread.clone(),
        goal: goal.goal.clone(),
        paused,
    }))
}

impl Feature for ExecutionFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Execution
    }

    fn title(&self) -> &'static str {
        "Subagents"
    }

    fn availability(&self) -> Availability {
        Availability::Implemented {
            required: &[Capability::Queries, Capability::Commands],
        }
    }

    fn disconnected(&mut self) {
        self.shell_jobs.reset();
    }

    fn reset(&mut self) {
        self.shell_jobs.reset();
        self.btw.reset();
        self.queued.reset();
        // What came from the core is dropped and asked for again; `pending`
        // stays, because a tag may still be answered.
        let loaded_pages = self.loaded_pages;
        self.clear_runs();
        self.loaded_pages = loaded_pages;
        self.execution = None;
        self.note_hold = NoteHold::Settled;
        self.execution_stale = self.thread.is_some();
        self.plan.restart_reads();
        self.open_pane = None;
        // The state is read again: an accepted Stop has nothing left to wait for.
        self.stops.settle(|_, op| match op.stage {
            Stage::Accepted(_) => Settle::Done,
            _ => Settle::Keep,
        });
        self.goals.reset();
        // A name not read yet is asked for again from the new session.
        let names = &self.names;
        self.asked_names.retain(|run| names.contains_key(run));
        self.asked_models.clear();
        self.header_roots.clear();
        self.name_refusals.clear();
    }

    fn event(&mut self, event: &UiEvent) {
        let UiEvent::Execution(event) = event else {
            return;
        };
        self.shell_jobs.event(event);
        self.btw.event(event);
        let changed = match event {
            ExecutionEvent::ShellJobChanged { .. } | ExecutionEvent::ShellJobOutput { .. } => None,
            ExecutionEvent::ToolStarted { .. } | ExecutionEvent::ToolFinished { .. } => None,
            ExecutionEvent::BtwChanged { .. } => None,
            ExecutionEvent::CacheMissChanged { .. } => None,
            ExecutionEvent::RunChanged { run } => Some(&run.thread),
            ExecutionEvent::ThreadExecutionChanged { thread, .. } => {
                self.header_roots.remove(thread);
                Some(thread)
            }
            ExecutionEvent::ConversationPlanChanged { thread, .. } => Some(thread),
        };
        if changed == self.thread.as_ref() {
            // Ask again instead of patching: the core's answer is current.
            match event {
                ExecutionEvent::ShellJobChanged { .. } | ExecutionEvent::ShellJobOutput { .. } => {}
                ExecutionEvent::ToolStarted { .. } | ExecutionEvent::ToolFinished { .. } => (),
                ExecutionEvent::BtwChanged { .. } => {}
                ExecutionEvent::CacheMissChanged { .. } => {}
                ExecutionEvent::RunChanged { run } => {
                    self.runs_stale = true;
                    // The ledger and goal shown belong to the thread's current root:
                    // a root that appears or ends may have changed which one that is.
                    if run.parent_run.is_none() {
                        self.execution_stale = true;
                        if self
                            .execution
                            .as_ref()
                            .is_some_and(|execution| execution.root_run.as_ref() != Some(&run.id))
                        {
                            self.note_hold = NoteHold::Queued;
                        }
                    }
                }
                ExecutionEvent::ThreadExecutionChanged { .. } => {
                    self.execution_stale = true;
                    self.runs_stale = true;
                }
                ExecutionEvent::ConversationPlanChanged { thread, revision } => {
                    self.plan.invalidate(thread, *revision);
                }
            }
        }
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(pending) = self.pending.remove(&tag) else {
            return;
        };
        if let Pending::ShellOutput { generation } = pending {
            let output = match reply {
                FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::ShellOutput(
                    output,
                )))) => Ok(output),
                FeatureReply::Query(Err(error)) => Err(error.message),
                _ => Err("Unexpected shell output reply".into()),
            };
            self.shell_jobs.reply(generation, output);
            return;
        }
        if let Pending::Runs { thread, root, path } = &pending {
            // A navigation or reset invalidates the read, even when the user has
            // since returned to the same thread and breadcrumb.
            if self.thread.as_ref() != Some(thread)
                || self.root.as_ref() != Some(root)
                || self.path != *path
                || self.runs_read.as_ref().and_then(|read| read.tag) != Some(tag)
            {
                return;
            }
        }
        match (pending, reply) {
            (
                Pending::Runs { .. },
                FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::RunDetails(page)))),
            ) => {
                self.learn_names(&page.items);
                let read = self.runs_read.as_mut().unwrap();
                read.tag = None;
                for run in page.items {
                    if read.ids.insert(run.summary.id.clone()) {
                        read.items.push(run);
                    }
                }
                read.pages += 1;
                read.next_cursor = page.next_cursor;
                if read.pages >= read.target_pages || read.next_cursor.is_none() {
                    let read = self.runs_read.take().unwrap();
                    self.runs = read.items;
                    self.loaded_pages = read.pages;
                    self.next_cursor = read.next_cursor;
                    // The read Retry started is what recovers the list: the lane rows a failure
                    // released are held back again for the pages that may still come.
                    if read.recovers {
                        self.lanes_released = false;
                    }
                    // Rereading the shown pages says nothing about the next page that
                    // failed: only Retry (or a list with no next page) ends that failure.
                    if read.appending
                        || self.next_cursor.is_none()
                        || self.runs_failure == Some(RunsFailure::Refresh)
                    {
                        self.runs_failure = None;
                    }
                    self.settle_stops();
                }
            }
            (
                Pending::Execution { thread },
                FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::ThreadExecution(
                    execution,
                )))),
            ) => {
                if self.thread.as_ref() == Some(&thread) {
                    self.goals.read(&execution, !self.execution_stale);
                    self.execution = Some(*execution);
                }
                self.release_note(tag);
            }
            (Pending::Runs { .. }, FeatureReply::Query(Err(error))) => {
                let read = self.runs_read.take().unwrap();
                if error.code == Some(ErrorCode::Conflict) && read.next_cursor.is_some() {
                    // Checkpoints can invalidate a cursor without a RunChanged.
                    // Preserve the display and requested depth, but read a fresh
                    // snapshot from the start instead of resending that cursor.
                    self.runs_read = Some(RunsRead {
                        target_pages: read.target_pages,
                        recovers: read.recovers,
                        ..Default::default()
                    });
                } else {
                    // A reservation made before the failure must not outlive it: the next
                    // page is asked again only by Retry.
                    self.more_requested = false;
                    self.runs_failure = Some(if read.appending {
                        RunsFailure::Page
                    } else {
                        RunsFailure::Refresh
                    });
                    tracing::warn!(error = %error.message, "reading the runs failed");
                }
            }
            (Pending::Plan { kind, generation }, reply) => {
                let answer = match reply {
                    FeatureReply::Query(Ok(QueryReply::Execution(reply))) => Ok(reply),
                    FeatureReply::Query(Err(error)) => Err(read_failure(&error)),
                    _ => Err(ReadFailure::Other("unexpected reply".into())),
                };
                self.plan.apply(kind, generation, answer);
            }
            (Pending::Execution { .. }, FeatureReply::Query(Err(error))) => {
                // Nothing in the list says what was being read, so the core's words stay in the log.
                tracing::warn!(error = %error.message, "reading the thread's goal and ledger failed");
                // The ledger held is the old root's: when this read was to name the new
                // root, none is shown until a read of the thread succeeds.
                if self.note_hold == NoteHold::Sent(tag) {
                    self.execution = None;
                }
                self.release_note(tag);
            }
            (
                Pending::Name { .. },
                FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::Run(run)))),
            ) => self.learn_names([run.as_ref()]),
            // A read the core never answered (the client's queue refused it, or the
            // connection failed) is asked again, and so, a few times, is one the core
            // refused for a while; one it refused for good is not.
            (Pending::Name { target, agents }, FeatureReply::Query(Err(error))) => {
                let again = if error.code.is_none() {
                    true
                } else if refused_for_a_while(&error) {
                    let refusals = self.name_refusals.entry(target.run.clone()).or_default();
                    *refusals += 1;
                    *refusals < NAME_READ_ATTEMPTS
                } else {
                    false
                };
                if again {
                    self.asked_names.remove(&target.run);
                    self.asked_models.remove(&target.run);
                    if self.header_roots.get(&target.thread) == Some(&target.run) {
                        self.header_roots.remove(&target.thread);
                    }
                    if !agents {
                        self.want_name(target.thread, target.run);
                    }
                }
            }
            (Pending::Btw { thread, operation }, FeatureReply::Query(reply)) => {
                self.btw.read(&thread, &operation, reply);
            }
            (Pending::QueuedRead, FeatureReply::Query(reply)) => {
                self.queued.read_reply(tag, reply);
            }
            (Pending::QueuedRead, FeatureReply::Command(_)) => {}
            (Pending::QueuedWithdraw, reply) => {
                // The resolved reply for this tag follows after the reconnect.
                if self
                    .queued
                    .withdraw_reply(tag, queued_input::withdraw_result(reply))
                {
                    self.pending.insert(tag, Pending::QueuedWithdraw);
                }
            }
            (Pending::Goal(sent), FeatureReply::Command(reply)) => {
                match reply {
                    Ok(_) => {
                        if let Some(sent) = &sent {
                            self.goals.applied(sent);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(error = %error.message, "a goal switch failed");
                        if let Some(sent) = &sent {
                            if error.outcome_unknown {
                                self.goals.lost(sent);
                            } else {
                                self.goals.refused(sent, &error.message);
                            }
                        }
                        if error.outcome_unknown {
                            // The resolved reply for this tag follows after the reconnect.
                            self.pending.insert(tag, Pending::Goal(sent));
                        }
                    }
                }
                self.runs_stale = true;
                self.execution_stale = true;
            }
            (Pending::BtwCancel(cancel), FeatureReply::Command(reply)) => {
                let lost = reply.as_ref().is_err_and(|error| error.outcome_unknown);
                self.btw.cancelled(&cancel, reply.map(|_| ()));
                if lost {
                    self.pending.insert(tag, Pending::BtwCancel(cancel));
                }
            }
            (Pending::Command { stop, .. }, FeatureReply::Command(Ok(_))) => {
                if let Some((run, seq)) = stop {
                    self.stops.accepted(&run, seq, 0);
                }
                self.runs_stale = true;
                self.execution_stale = true;
            }
            (Pending::Command { label, stop }, FeatureReply::Command(Err(error))) => {
                let why = command_failure(label, &error);
                tracing::warn!(%why, "a command of the Agents tab failed");
                // A Stop says why on its row; a failure without a row is only logged.
                if let Some((run, seq)) = &stop {
                    if error.outcome_unknown {
                        self.stops.unknown(run, *seq, 0);
                    } else {
                        let note = format!("Not stopped: {}", error.message);
                        self.stops.refused(run, *seq, Some(note));
                    }
                }
                if error.outcome_unknown {
                    // The resolved reply for this tag follows after the reconnect.
                    self.pending.insert(tag, Pending::Command { label, stop });
                }
                self.runs_stale = true;
                self.execution_stale = true;
            }
            _ => {}
        }
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        let held = ctx.reads_held();
        if visibility.available
            && !held
            && let Some((generation, request)) = self
                .shell_jobs
                .request(ctx.selection().thread.as_ref(), &ctx.cache().shell_jobs)
        {
            let tag = self.tag(Pending::ShellOutput { generation });
            ctx.query(
                tag,
                Query::Execution(ExecutionQuery::ReadShellOutput(request)),
            );
        }
        self.queued
            .maintain(ctx.selection().thread.as_ref(), ctx.cache());
        if visibility.available {
            self.send_btw(ctx);
            self.send_queued(ctx);
        }
        let selected = ctx.selection().thread.clone();
        if selected != self.thread {
            self.switch_thread(selected);
        }
        if let Some(root) = self.resolve_root(ctx)
            && root != self.root
        {
            self.root = root;
            self.path.clear();
            self.clear_runs();
        }
        let drawn = std::mem::take(&mut self.plan_drawn);
        if drawn && !self.plan_shown {
            // A tab shown again may have missed changes while it was hidden.
            self.plan.refresh();
        }
        self.plan_shown = drawn;
        for action in std::mem::take(&mut self.plan_actions) {
            match action {
                PlanPanelAction::Select(task) => self.plan.select(&task),
                PlanPanelAction::HistoryPage(page) => self.plan.set_history_page(page),
            }
        }
        self.names_askable = self.thread.is_some() && visibility.available;
        let Some(thread) = self.thread.clone().filter(|_| visibility.available) else {
            self.drop_goal_actions();
            return;
        };
        if self.execution_stale && !held {
            self.execution_stale = false;
            let tag = self.tag(Pending::Execution {
                thread: thread.clone(),
            });
            if self.note_hold == NoteHold::Queued {
                self.note_hold = NoteHold::Sent(tag);
            }
            ctx.query(
                tag,
                Query::Execution(ExecutionQuery::GetThreadExecution(ThreadTarget {
                    thread: thread.clone(),
                })),
            );
        }
        if !held {
            for request in self.plan.requests(self.plan_shown) {
                let tag = self.tag(Pending::Plan {
                    kind: request.kind,
                    generation: request.generation,
                });
                ctx.query(tag, Query::Execution(request.query));
            }
        }
        self.send_goal_actions(ctx, &thread);
        // After the feature's own reads, so those come first in the client's queue.
        if !held {
            self.send_name_reads(ctx);
        }
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.render_agents(ui, ctx, None, &mut BTreeSet::new());
    }

    fn as_execution(&self) -> Option<&ExecutionFeature> {
        Some(self)
    }

    fn as_execution_mut(&mut self) -> Option<&mut ExecutionFeature> {
        Some(self)
    }
}

impl ExecutionFeature {
    pub(super) fn render_agents(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        diagnostics: Option<&DiagnosticsFeature>,
        visible: &mut BTreeSet<RunId>,
    ) {
        let view = self.agents.take().unwrap_or_else(ListView::local_only);
        self.draw_agents(ui, ctx, diagnostics, visible, &view);
        self.agents = Some(view);
    }

    fn draw_agents(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        diagnostics: Option<&DiagnosticsFeature>,
        visible: &mut BTreeSet<RunId>,
        view: &ListView,
    ) {
        let local = self
            .thread
            .clone()
            .filter(|_| self.root.is_some() && view.local);
        match local {
            Some(thread) => {
                self.request_runs(ctx);
                self.draw_runs(ui, ctx, &thread, diagnostics, visible, view);
            }
            None if view.lanes => {
                if let (_, Some(action)) = lane_rows::draw_failures(ui, false, Some(view)) {
                    self.agent_actions.push(action);
                }
                list_area(ui, "execution-lanes", &[], None, |ui| {
                    if let Some(action) = lane_rows::draw(ui, view, &self.names) {
                        self.agent_actions.push(action);
                    }
                });
            }
            None => no_runs(ui),
        }
    }
}

/// The core refused a read for a while rather than for good: its advice allows asking
/// again, or, without advice, the refusal names a passing state (busy, draining, its
/// storage or session away, a fault). A run it does not hold or does not show is final.
fn refused_for_a_while(error: &FeatureError) -> bool {
    match (error.code, error.retry) {
        (Some(ErrorCode::NotFound | ErrorCode::PermissionDenied), _) => false,
        (_, Some(RetryAdvice::Never | RetryAdvice::UserActionRequired)) => false,
        (
            _,
            Some(RetryAdvice::SameRequest | RetryAdvice::AfterResync | RetryAdvice::AfterReconnect),
        ) => true,
        (code, None) => matches!(
            code,
            Some(
                ErrorCode::Busy
                    | ErrorCode::Draining
                    | ErrorCode::LimitExceeded
                    | ErrorCode::StorageUnavailable
                    | ErrorCode::ResyncRequired
                    | ErrorCode::StaleEpoch
                    | ErrorCode::Internal
            )
        ),
    }
}

fn read_failure(error: &FeatureError) -> ReadFailure {
    match error.code {
        Some(ErrorCode::Conflict) => ReadFailure::Conflict,
        Some(ErrorCode::NotFound) => ReadFailure::NotFound,
        _ => ReadFailure::Other(error.message.clone()),
    }
}

fn command_failure(label: &str, error: &FeatureError) -> String {
    if error.outcome_unknown {
        format!("{label}: outcome unknown (not resent) — {}", error.message)
    } else {
        format!("{label}: {}", error.message)
    }
}

#[cfg(test)]
pub(crate) mod tests;

/// What a learning job shows for its stage.
pub fn learning_stage_label(stage: LearningStage) -> &'static str {
    match stage {
        LearningStage::Waiting => "waiting",
        LearningStage::Extracting => "extracting",
        LearningStage::Reviewing => "reviewing",
        LearningStage::Done => "done",
        LearningStage::Failed => "failed or interrupted",
    }
}

/// One line per learning job above the subagents. A stage only: there is nothing to open or stop.
/// A job that failed or was interrupted has no line here: the sidebar marks the Done row of the
/// thread whose root it learned from instead.
fn draw_learning(ui: &mut egui::Ui, learning: &[LearningStageView]) {
    for job in learning
        .iter()
        .filter(|job| job.stage != LearningStage::Failed)
    {
        ui.label(muted(format!(
            "Learning from {}: {}",
            job.source_run.as_str(),
            learning_stage_label(job.stage)
        )));
    }
}
