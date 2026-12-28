//! The trials of the member on screen (Evaluations › group › thread): the cards, and the one
//! opened, with its summary and its conversation.
//!
//! The cards, the summary and the conversation are three reads of their own, none of which moves
//! the others. While the member runs its trial list is read again on the poll timer; the opened
//! trial that runs is followed by reading its conversation again from where it ended (a page that
//! says `more: false` only says the reader caught up). When the trial ends, what it left is read
//! once more and the screen turns to its Summary.
use std::time::Instant;

use egui::{Align, RichText, ScrollArea};
use workbench_protocol::{
    ids::{EvaluationGroupId, EvaluationMemberId},
    namespaces::evaluation::{
        EvaluationMemberTrials, EvaluationQuery, EvaluationReply, EvaluationTrialCard,
        EvaluationTrialRef, EvaluationTrialState, EvaluationTrialSummary, GetEvaluationTranscript,
        GetEvaluationTrial, ListEvaluationTrials,
    },
    queries::Query,
};

use super::transcript::{Ask, Caps, Move, Transcript, Unreadable};
use super::{EvaluationFeature, Go, Pending as FeaturePending};
use crate::core_client::features::diagnostics::read::{Phase, Read, phase_label};
use crate::core_client::features::{FeatureContext, layout::list_height};
use crate::panes::evaluation_trial_widgets::{
    SummaryAction, TrialCardView, format_tokens, state_pill, transcript_row, trial_card,
    trial_is_running, trial_state_word, trial_summary, trial_tone,
};
use crate::panes::evaluation_widgets::{member_is_active, problem_line, problem_word};
use crate::theme::icons;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::{SP_2, palette};
use crate::theme::widgets::{ghost_icon_button, icon_button};

/// Where an opened trial is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Chrome {
    /// The whole of the tab, as one page of the column.
    Stacked,
    /// A panel beside the thread's page.
    Panel,
    /// The whole width beside the groups' rail.
    Full,
}

/// One trial of one member of one group: what a read of it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialKey {
    pub group: EvaluationGroupId,
    pub member: EvaluationMemberId,
    pub trial: EvaluationTrialRef,
}

/// What an opened trial shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Summary,
    Transcript,
}

/// Which read an answer belongs to.
#[derive(Debug, Clone)]
pub enum Pending {
    List {
        generation: u64,
    },
    Summary {
        generation: u64,
        key: TrialKey,
    },
    Transcript {
        generation: u64,
        key: TrialKey,
        ask: Ask,
    },
}

const fn is_waiting(state: EvaluationTrialState) -> bool {
    matches!(
        state,
        EvaluationTrialState::Queued | EvaluationTrialState::Running
    )
}

/// The trial that is opened, and what was read of it.
pub struct Open {
    pub key: TrialKey,
    /// The trial's state as the cards last said it.
    pub state: EvaluationTrialState,
    pub shown: View,
    /// The trial ended while it was open: its conversation is read to its end once more.
    pub finishing: bool,
    /// A conversation read was out when the trial was seen to end: it may have missed the last
    /// lines, so its answer does not finish the reading.
    pub finish_after_inflight: bool,
    pub summary_read: Read,
    summary_request: Option<GetEvaluationTrial>,
    pub summary: Option<EvaluationTrialSummary>,
    pub summary_due: bool,
    pub transcript: Transcript,
}

impl Open {
    fn live(&self) -> bool {
        trial_is_running(self.state) || self.finishing
    }
}

#[derive(Default)]
pub struct Trials {
    pub list_read: Read,
    list_request: Option<ListEvaluationTrials>,
    pub list: Option<EvaluationMemberTrials>,
    pub list_due: bool,
    /// The cards are to be read again beside the ones on screen.
    list_outdated: bool,
    list_asked: Option<Instant>,
    pub open: Option<Open>,
    /// What the person last chose to look at; kept from one trial to the next.
    pub pref: View,
    /// The opened trial is shown over the whole width: kept from one trial to the next, and
    /// ended when the trial is closed.
    pub full: bool,
    pub caps: Caps,
}

impl Trials {
    pub fn reset(&mut self) {
        self.list_read.forget();
        self.list = None;
        self.list_request = None;
        self.list_due = false;
        self.list_outdated = false;
        self.open = None;
        self.full = false;
    }

    /// The member's trial cards in the order they are shown: the configurations in plan order
    /// and the repeats of one by number.
    pub fn ordered(&self) -> Vec<&EvaluationTrialCard> {
        let Some(list) = &self.list else {
            return Vec::new();
        };
        let mut labels: Vec<&str> = Vec::new();
        for card in &list.trials {
            if !labels.contains(&card.trial.label.as_str()) {
                labels.push(card.trial.label.as_str());
            }
        }
        let mut order = Vec::with_capacity(list.trials.len());
        for label in labels {
            let start = order.len();
            order.extend(list.trials.iter().filter(|card| card.trial.label == label));
            order[start..].sort_by_key(|card| card.trial.index);
        }
        order
    }

    /// A session began again: the reads are made again, the opened trial from its start.
    pub fn restart(&mut self, wanted: bool) {
        self.list_read.forget();
        self.list = None;
        self.list_request = None;
        self.list_due = wanted;
        if let Some(open) = &mut self.open {
            open.summary_read.forget();
            open.summary_request = None;
            open.summary = None;
            open.summary_due = !is_waiting(open.state);
            open.finishing = false;
            open.finish_after_inflight = false;
            open.transcript = Transcript::with_caps(self.caps);
        }
    }

    pub fn member_active(&self) -> bool {
        self.list
            .as_ref()
            .is_some_and(|list| member_is_active(list.member.phase))
    }

    fn card(&self, trial: &EvaluationTrialRef) -> Option<&EvaluationTrialCard> {
        self.list
            .as_ref()?
            .trials
            .iter()
            .find(|card| &card.trial == trial)
    }

    /// The member's list as it was just read: whether its trial that is open ended, and whether
    /// the member did. Returns whether the member stopped running.
    fn apply(&mut self, list: EvaluationMemberTrials) -> bool {
        let was_active = self.member_active();
        let phase_before = self.list.as_ref().map(|list| list.member.phase);
        let now_active = member_is_active(list.member.phase);
        let phase_changed = phase_before.is_some_and(|before| before != list.member.phase);
        let seen = self
            .open
            .as_ref()
            .and_then(|open| list.trials.iter().find(|card| card.trial == open.key.trial))
            .map(|card| card.state);
        if let (Some(open), Some(new)) = (&mut self.open, seen) {
            let old = open.state;
            open.state = new;
            if is_waiting(old) && !is_waiting(new) {
                open.finishing = true;
                open.finish_after_inflight = open.transcript.inflight.is_some();
                open.summary_due = true;
                open.shown = View::Summary;
            } else if old != new || phase_changed {
                open.summary_due = open.summary_due || !is_waiting(new);
            }
        }
        self.list = Some(list);
        was_active && !now_active
    }

    pub fn open_trial(&mut self, key: TrialKey) {
        let state = self
            .card(&key.trial)
            .map_or(EvaluationTrialState::Unverified, |card| card.state);
        let shown = if is_waiting(state) {
            View::Transcript
        } else {
            self.pref
        };
        self.open = Some(Open {
            key,
            state,
            shown,
            finishing: false,
            finish_after_inflight: false,
            summary_read: Read::default(),
            summary_request: None,
            summary: None,
            summary_due: !is_waiting(state),
            transcript: Transcript::with_caps(self.caps),
        });
    }

    /// The files the page was read from may have changed: the cards and the summary are read again
    /// beside what is on screen. The conversation of a trial that ended does not change, so only
    /// one that has nothing to show is read again.
    pub fn outdated(&mut self) {
        self.list_outdated = true;
        if let Some(open) = &mut self.open {
            open.summary_due = !is_waiting(open.state);
            if !open.live() && open.transcript.is_empty() && open.transcript.inflight.is_none() {
                open.transcript.restart_window();
            }
        }
    }

    /// Whether a read of the cards, or of the open trial, failed.
    pub fn failed(&self) -> bool {
        let failed = |read: &Read| matches!(read.phase(), Phase::Failed(_));
        failed(&self.list_read)
            || self
                .open
                .as_ref()
                .is_some_and(|open| failed(&open.summary_read) || failed(&open.transcript.read))
    }

    /// Reads again what failed, the conversation from the start of its window.
    pub fn retry(&mut self) {
        let failed = |read: &Read| matches!(read.phase(), Phase::Failed(_));
        self.list_outdated |= failed(&self.list_read);
        if let Some(open) = &mut self.open {
            open.summary_due |= failed(&open.summary_read);
            if failed(&open.transcript.read) {
                open.transcript.restart_window();
            }
        }
    }
}

impl EvaluationFeature {
    fn trial_key(&self, trial: EvaluationTrialRef) -> Option<TrialKey> {
        Some(TrialKey {
            group: self.selected.clone()?,
            member: self.member.clone()?,
            trial,
        })
    }

    /// Opens `trial`, in place of the one open: the asks out for that one are let go of first
    /// ([`Self::drop_open_trial`]), so that a trial opened again after another one does not meet
    /// the answers of its earlier opening. The one already open stays as it is.
    pub(super) fn open_trial(&mut self, trial: EvaluationTrialRef) {
        let Some(key) = self.trial_key(trial) else {
            return;
        };
        if self
            .trials
            .open
            .as_ref()
            .is_some_and(|open| open.key == key)
        {
            return;
        }
        self.drop_open_trial();
        self.trials.open_trial(key);
    }

    pub(super) fn close_trial(&mut self) {
        self.drop_open_trial();
        self.trials.full = false;
    }

    /// Opens the trial `step` places on in the order the cards are shown; at an end nothing
    /// happens.
    pub(super) fn step_trial(&mut self, step: isize) {
        let Some(open) = &self.trials.open else {
            return;
        };
        let order = self.trials.ordered();
        let Some(at) = order.iter().position(|card| card.trial == open.key.trial) else {
            return;
        };
        if let Some(next) = at
            .checked_add_signed(step)
            .and_then(|next| order.get(next))
            .map(|card| card.trial.clone())
        {
            self.open_trial(next);
        }
    }

    /// Lets go of the opened trial and of the asks out for its summary and its conversation. Only
    /// one trial is open at a time, so every such ask still out belongs to the one let go of; its
    /// answer, or its failure, finds nothing it waits for and is dropped, and cannot end a read
    /// of a trial opened after it. The reads of the member's trial list are guarded by the
    /// generation of their own read, which is kept.
    pub(super) fn drop_open_trial(&mut self) {
        self.trials.open = None;
        self.pending.retain(|_, pending| {
            !matches!(
                pending,
                FeaturePending::Trials(Pending::Summary { .. } | Pending::Transcript { .. })
            )
        });
    }

    fn ask_trial_list(&mut self, ctx: &mut FeatureContext<'_>, request: ListEvaluationTrials) {
        self.trials.list_asked = Some(Instant::now());
        let tag = self.tag(FeaturePending::Trials(Pending::List {
            generation: self.trials.list_read.generation(),
        }));
        ctx.query(
            tag,
            Query::Evaluation(EvaluationQuery::ListEvaluationTrials(request.clone())),
        );
        self.trials.list_request = Some(request);
    }

    /// The reads this screen has due, made once the cut is replaced. `held` is a cut being
    /// replaced; the reads are left undone then and made once the install made them due again.
    pub(super) fn drive_trials(&mut self, ctx: &mut FeatureContext<'_>) {
        let held = ctx.reads_held();
        let (Some(group), Some(member)) = (self.selected.clone(), self.member.clone()) else {
            return;
        };
        if held {
            return;
        }
        let poll = self.poll;
        // The cards: first, and in place when they may have changed and while the member runs.
        if std::mem::take(&mut self.trials.list_due) {
            self.trials.list_outdated = false;
            let request = ListEvaluationTrials {
                operation_id: self.trials.list_read.begin("evaluation-trials"),
                group: group.clone(),
                member: member.clone(),
            };
            self.ask_trial_list(ctx, request);
        } else if self.trials.list_read.take_ask_again()
            && let Some(request) = self.trials.list_request.clone()
        {
            self.ask_trial_list(ctx, request);
        } else if (self.trials.list_outdated
            || self.trials.member_active()
                && self
                    .trials
                    .list_asked
                    .is_none_or(|asked| asked.elapsed() >= poll))
            && !matches!(self.trials.list_read.phase(), Phase::Waiting | Phase::Idle)
        {
            self.trials.list_outdated = false;
            let request = ListEvaluationTrials {
                operation_id: self.trials.list_read.begin("evaluation-trials"),
                group: group.clone(),
                member: member.clone(),
            };
            self.ask_trial_list(ctx, request);
        }
        self.drive_open_trial(ctx);
    }

    fn drive_open_trial(&mut self, ctx: &mut FeatureContext<'_>) {
        let poll = self.poll;
        let Some(open) = &mut self.trials.open else {
            return;
        };
        let key = open.key.clone();
        // The summary: once the trial has ended, and again when what it left may have changed.
        let mut summary_ask = None;
        if open.summary_read.take_ask_again()
            && let Some(request) = open.summary_request.clone()
        {
            summary_ask = Some(request);
        } else if open.summary_due
            && !is_waiting(open.state)
            && open.summary_read.phase() != &Phase::Waiting
        {
            open.summary_due = false;
            summary_ask = Some(GetEvaluationTrial {
                operation_id: open.summary_read.begin("evaluation-trial"),
                group: key.group.clone(),
                member: key.member.clone(),
                trial: key.trial.clone(),
            });
        }
        // The conversation, not before the trial has started.
        let live = open.live();
        let mut transcript_ask = None;
        let again = open.transcript.read.take_ask_again();
        if again
            && let (Some(request), Some(ask)) = (
                open.transcript.request().cloned(),
                open.transcript.inflight.clone(),
            )
        {
            transcript_ask = Some((request, ask, true));
        } else if open.state != EvaluationTrialState::Queued {
            let due = open
                .transcript
                .last_ask
                .is_none_or(|asked| asked.elapsed() >= poll);
            if let Some(ask) = open.transcript.next_ask(live, due) {
                let request = GetEvaluationTranscript {
                    operation_id: open.transcript.read.begin("evaluation-transcript"),
                    group: key.group.clone(),
                    member: key.member.clone(),
                    trial: key.trial.clone(),
                    after: ask.after.clone(),
                };
                open.transcript.last_ask = Some(Instant::now());
                transcript_ask = Some((request, ask, false));
            }
        }
        if let Some(request) = summary_ask {
            let generation = self
                .trials
                .open
                .as_ref()
                .map_or(0, |open| open.summary_read.generation());
            if let Some(open) = &mut self.trials.open {
                open.summary_request = Some(request.clone());
            }
            let tag = self.tag(FeaturePending::Trials(Pending::Summary {
                generation,
                key: key.clone(),
            }));
            ctx.query(
                tag,
                Query::Evaluation(EvaluationQuery::GetEvaluationTrial(request)),
            );
        }
        if let Some((request, ask, repeat)) = transcript_ask {
            let generation = self.trials.open.as_mut().map_or(0, |open| {
                if !repeat {
                    open.transcript.set_request(request.clone(), ask.clone());
                }
                open.transcript.read.generation()
            });
            let tag = self.tag(FeaturePending::Trials(Pending::Transcript {
                generation,
                key,
                ask,
            }));
            ctx.query(
                tag,
                Query::Evaluation(EvaluationQuery::GetEvaluationTranscript(request)),
            );
        }
    }

    pub(super) fn accept_trials(&mut self, pending: Pending, reply: EvaluationReply) {
        match (pending, reply) {
            (Pending::List { generation }, EvaluationReply::Trials(outcome)) => {
                if let Some(list) =
                    self.trials
                        .list_read
                        .accept(generation, &outcome.operation, outcome.data)
                    && self.trials.apply(list)
                {
                    // The member stopped running: what it left is read once more.
                    self.report_due = true;
                }
            }
            (Pending::Summary { generation, key }, EvaluationReply::Trial(outcome)) => {
                if let Some(open) = self.trials.open.as_mut().filter(|open| open.key == key)
                    && let Some(summary) =
                        open.summary_read
                            .accept(generation, &outcome.operation, outcome.data)
                {
                    open.summary = Some(summary);
                }
            }
            (
                Pending::Transcript {
                    generation,
                    key,
                    ask,
                },
                EvaluationReply::Transcript(outcome),
            ) => {
                if let Some(open) = self.trials.open.as_mut().filter(|open| open.key == key) {
                    let live = open.live();
                    let transcript = &mut open.transcript;
                    if transcript.inflight.as_ref() != Some(&ask) {
                        return;
                    }
                    match transcript
                        .read
                        .accept(generation, &outcome.operation, outcome.data)
                    {
                        Some(page) => {
                            transcript.accept(&ask, page, live);
                            let predates_the_end = std::mem::take(&mut open.finish_after_inflight);
                            if !trial_is_running(open.state)
                                && open.transcript.caught_up
                                && !predates_the_end
                            {
                                open.finishing = false;
                            }
                        }
                        None if matches!(transcript.read.phase(), Phase::Failed(_)) => {
                            transcript.failed();
                            open.finish_after_inflight = false;
                        }
                        None => {}
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn fail_trials(&mut self, pending: Pending, message: String) {
        match pending {
            Pending::List { generation } => self.trials.list_read.fail(generation, message),
            Pending::Summary { generation, key } => {
                if let Some(open) = self.trials.open.as_mut().filter(|open| open.key == key) {
                    open.summary_read.fail(generation, message);
                }
            }
            Pending::Transcript {
                generation,
                key,
                ask,
            } => {
                if let Some(open) = self.trials.open.as_mut().filter(|open| open.key == key)
                    && open.transcript.inflight.as_ref() == Some(&ask)
                    && open.transcript.read.is_current(generation)
                {
                    open.transcript.read.fail(generation, message);
                    open.transcript.failed();
                    open.finish_after_inflight = false;
                }
            }
        }
    }

    pub(super) fn trials_event(&mut self, view: &workbench_protocol::operation::OperationView) {
        self.trials.list_read.event(view);
        if let Some(open) = &mut self.trials.open {
            open.summary_read.event(view);
            open.transcript.read.event(view);
        }
    }

    /// Whether the page shows a member whose trials are read again by the screen itself.
    pub(super) fn live_member_shown(&self) -> bool {
        self.member.is_some() && self.trials.member_active()
    }

    // ---- drawing --------------------------------------------------------------------------

    fn card_view<'a>(
        label_index: &'a str,
        card: &'a EvaluationTrialCard,
        selected: bool,
    ) -> TrialCardView<'a> {
        TrialCardView {
            title: label_index,
            state: card.state,
            outcome: card.outcome.as_ref(),
            tokens: card.tokens,
            started_at: card.started_at.as_deref(),
            problems: card.problems.len(),
            selected,
        }
    }

    /// The trials of the member as cards in one column: a heading for each configuration in plan
    /// order and, under it, its repeats by number, the open one marked. What the list leaves out
    /// and a replay that cannot be used end it. Returns the trial pressed.
    pub(super) fn trial_list(&self, ui: &mut egui::Ui) -> Option<EvaluationTrialRef> {
        ui.add_space(SP_2);
        let Some(list) = &self.trials.list else {
            match self.trials.list_read.phase() {
                Phase::Idle | Phase::Waiting => {
                    ui.label(muted("Loading trials…"));
                }
                other => phase_label(ui, other),
            }
            return None;
        };
        if !matches!(self.trials.list_read.phase(), Phase::Ready | Phase::Waiting) {
            phase_label(ui, self.trials.list_read.phase());
        }
        let cards = self.trials.ordered();
        let opened = self.trials.open.as_ref().map(|open| &open.key.trial);
        let mut open = None;
        if cards.is_empty() {
            ui.label(muted("No trials are planned or recorded yet."));
        }
        let width = ui.available_width();
        let mut heading: Option<&str> = None;
        for card in cards {
            if heading != Some(card.trial.label.as_str()) {
                heading = Some(card.trial.label.as_str());
                ui.label(muted(card.trial.label.as_str()).strong());
            }
            let title = format!("{} #{}", card.trial.label, card.trial.index);
            let view = Self::card_view(&title, card, opened == Some(&card.trial));
            if trial_card(ui, width, &view).clicked() {
                open = Some(card.trial.clone());
            }
        }
        if list.trials_omitted > 0 {
            ui.label(muted(format!(
                "{} more trials not shown",
                list.trials_omitted
            )));
        }
        if list.trials_unlisted > 0 {
            ui.label(muted(format!(
                "{} trials cannot be shown",
                list.trials_unlisted
            )));
        }
        open
    }

    /// The screen of one opened trial: its heading, then its Summary or its conversation.
    /// `chrome` is where it is shown; beside the thread's page and over the whole width it
    /// carries the buttons that change that.
    pub(super) fn trial_page(&mut self, ui: &mut egui::Ui, chrome: Chrome) -> Option<Go> {
        let live_member = self.live_member_shown();
        let card = {
            let open = self.trials.open.as_ref()?;
            self.trials.card(&open.key.trial).cloned()
        };
        let pref = &mut self.trials.pref;
        let open = self.trials.open.as_mut()?;
        let state = open.state;
        let status = card
            .as_ref()
            .and_then(|card| card.outcome.as_ref())
            .map(|line| line.status);
        let word = trial_state_word(state, status);
        let tone = trial_tone(state, status);
        let running = trial_is_running(state);
        let mut go = None;
        if chrome != Chrome::Stacked {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if icon_button(ui, icons::X, "Close trial").clicked() {
                        go = Some(Go::MemberOnly);
                    }
                    let (icon, name) = if chrome == Chrome::Full {
                        (icons::ARROWS_IN_SIMPLE, "Back to panel")
                    } else {
                        (icons::ARROWS_OUT_SIMPLE, "Full view")
                    };
                    if ghost_icon_button(ui, icon, name).clicked() {
                        go = Some(Go::Full(chrome == Chrome::Panel));
                    }
                });
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(h3(format!(
                "{} #{}",
                open.key.trial.label, open.key.trial.index
            )));
            state_pill(ui, word, tone);
            if running && live_member {
                crate::panes::evaluation_widgets::live_badge(ui);
            }
            if let Some(tokens) = card.as_ref().and_then(|card| card.tokens) {
                ui.label(muted(format!(
                    "{} tokens{}",
                    format_tokens(tokens),
                    if running { " so far" } else { "" }
                )));
            }
        });
        if let Some(card) = &card {
            let started = card.started_at.as_deref();
            let ended = card.finished_at.as_deref();
            let text = match (started, ended) {
                (Some(started), Some(ended)) => format!("Started {started} · ended {ended}"),
                (Some(started), None) => format!("Started {started}"),
                _ => String::new(),
            };
            if !text.is_empty() {
                ui.label(muted(text));
            }
            for problem in &card.problems {
                problem_line(
                    ui,
                    &format!("{:?} {}", problem.artifact, problem_word(problem.kind))
                        .to_lowercase(),
                );
            }
        }
        ui.horizontal(|ui| {
            let summary_ready = !is_waiting(state);
            for (view, name) in [(View::Summary, "Summary"), (View::Transcript, "Transcript")] {
                let enabled = view == View::Transcript || summary_ready;
                let response = ui
                    .add_enabled(enabled, egui::Button::selectable(open.shown == view, name))
                    .on_disabled_hover_text("Summary appears when this run ends");
                if response.clicked() && open.shown != view {
                    open.shown = view;
                    *pref = view;
                }
            }
        });
        ui.separator();
        match open.shown {
            View::Summary => {
                let summary = |ui: &mut egui::Ui| {
                    if let Some(summary) = &open.summary {
                        if let Some(SummaryAction::OpenReport) = trial_summary(ui, summary, running)
                        {
                            return Some(Go::Report);
                        }
                    } else {
                        match open.summary_read.phase() {
                            Phase::Failed(text) => {
                                ui.colored_label(palette().ERROR_FG, text);
                            }
                            _ if is_waiting(state) => {
                                ui.label(muted("The summary appears when this run ends."));
                            }
                            _ => {
                                ui.label(muted("Loading the summary…"));
                            }
                        }
                    }
                    None
                };
                // Beside the page the trial has the height of the tab, and the summary scrolls in it.
                let report = if chrome == Chrome::Stacked {
                    summary(ui)
                } else {
                    ScrollArea::vertical()
                        .id_salt("evaluation-trial-summary")
                        .auto_shrink([false, false])
                        .show(ui, summary)
                        .inner
                };
                go = go.or(report);
            }
            View::Transcript => draw_transcript(ui, open),
        }
        go
    }
}

/// The conversation of the opened trial in its own scroll area. It follows the end of a trial
/// that runs while the reader is there; a reader above the end keeps what they read where it is.
fn draw_transcript(ui: &mut egui::Ui, open: &mut Open) {
    let live = open.live();
    let running = trial_is_running(open.state);
    let state = open.state;
    let transcript = &mut open.transcript;
    if state == EvaluationTrialState::Queued {
        ui.label(muted("This run has not started yet."));
        return;
    }
    match transcript.read.phase() {
        Phase::Failed(text) if running => {
            ui.colored_label(
                palette().WARNING_FG,
                format!("Could not read the transcript this time; it is read again. ({text})"),
            );
        }
        Phase::Failed(text) => {
            ui.colored_label(palette().ERROR_FG, text);
        }
        _ => {}
    }
    match transcript.unreadable {
        Some(Unreadable::Missing) if running || transcript.rows.is_empty() && live => {
            ui.label(muted(
                "Could not read the transcript this time; it is read again.",
            ));
        }
        Some(Unreadable::Missing) => {
            ui.label(muted("No conversation is recorded for this run."));
        }
        Some(Unreadable::Problem(kind)) => {
            problem_line(ui, problem_word(kind));
        }
        None => {}
    }
    if transcript.has_earlier() && ui.button("Show earlier lines").clicked() {
        transcript.wanted = Some(Move::Earlier);
    }
    let follow = running && transcript.at_newest();
    let want = transcript.scroll.to_row.take();
    let bottom_once = std::mem::take(&mut transcript.scroll.bottom_once);
    let height = list_height(ui, &[]);
    let empty = transcript.is_empty();
    // `at_bottom` is the reader's wish to follow the end, so only the reader's own scrolling
    // changes it. It is read here before it changes: the egui area keeps the end sticky by
    // itself whenever a layout change (the panel and the whole width wrap lines differently)
    // clamps the offset to a new, smaller end, and that is not the reader coming back.
    let was_at_bottom = transcript.scroll.at_bottom;
    let width = ui.available_width();
    let resized = transcript
        .scroll
        .width
        .is_some_and(|before| (before - width).abs() > 0.5);
    transcript.scroll.width = Some(width);
    let sticks = follow && was_at_bottom;
    let anchor = transcript.scroll.anchor;
    let mut area = ScrollArea::vertical()
        .id_salt("evaluation-trial-transcript")
        .max_height(height)
        .auto_shrink([false, true])
        .stick_to_bottom(sticks);
    if let Some(offset) = transcript.scroll.restore.take() {
        area = area.vertical_scroll_offset(offset);
    }
    let rows = transcript.rows();
    let mut started_at = 0.0_f32;
    // The row at the top of the view and how far down it the view starts (as a part of its
    // height, which the width changes), or, after the width changed, where that row is now.
    let mut seen: Option<(u64, f32)> = None;
    let mut moved_to = None;
    let output = area.show_viewport(ui, |ui, viewport| {
        started_at = viewport.min.y;
        let origin = ui.cursor().min.y;
        for row in rows {
            let response = transcript_row(ui, row);
            if let Some((wanted, top)) = want
                && wanted == row.row
            {
                response.scroll_to_me(Some(if top { Align::TOP } else { Align::BOTTOM }));
            }
            let (top, bottom) = (response.rect.min.y - origin, response.rect.max.y - origin);
            if resized {
                if let Some((kept, inside)) = anchor
                    && kept == row.row
                {
                    moved_to = Some(top + inside * (bottom - top).max(1.0));
                }
            } else if seen.is_none() && bottom > viewport.min.y {
                seen = Some((row.row, (viewport.min.y - top) / (bottom - top).max(1.0)));
            }
        }
        if bottom_once {
            ui.scroll_to_cursor(Some(Align::BOTTOM));
        }
    });
    let ends_at = |offset: f32| offset + output.inner_rect.height() >= output.content_size.y - 2.0;
    let now_at_end = ends_at(output.state.unclamped_offset().y);
    let at_bottom = if was_at_bottom {
        now_at_end
    } else {
        // The reader above the end comes back only by getting there: the area was not already
        // at the end of the content as it is now when the frame began (that is the clamp of a
        // shorter content), or they asked for the end.
        now_at_end && (bottom_once || !ends_at(started_at))
    };
    transcript.scroll.at_bottom = at_bottom;
    if resized {
        // What the reader reads stays at the top of the view once the lines wrap as they do now.
        if !sticks
            && want.is_none()
            && !bottom_once
            && let Some(offset) = moved_to
        {
            transcript.scroll.restore = Some(offset);
            ui.ctx().request_repaint();
        }
    } else {
        transcript.scroll.anchor = seen;
    }
    if empty && transcript.unreadable.is_none() && transcript.requested {
        let text = if live {
            "Nothing has been said yet."
        } else {
            "This conversation is empty."
        };
        if transcript.inflight.is_none() {
            ui.label(muted(text));
        }
    }
    if transcript.has_later(live) {
        ui.horizontal(|ui| {
            if ui.button("Show later lines").clicked() {
                transcript.wanted = Some(Move::Later);
            }
            if !transcript.at_newest() && ui.button("Back to latest").clicked() {
                transcript.wanted = Some(Move::Latest);
            }
        });
    } else if transcript.paused(live) {
        ui.horizontal(|ui| {
            ui.label(muted("New lines wait while you read above the end."));
            if ui.button("Back to latest").clicked() {
                transcript.scroll.bottom_once = true;
            }
        });
    } else if live && !at_bottom && ui.button("Back to latest").clicked() {
        transcript.scroll.bottom_once = true;
    }
    if running && transcript.at_newest() {
        ui.label(RichText::new("Running…").color(palette().TEXT_MUTED));
    }
}
