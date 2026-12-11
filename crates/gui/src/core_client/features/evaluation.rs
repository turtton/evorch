//! Desktop feature of the `evaluation` area, read side (PR 13): the evaluation
//! groups on disk, one group opened for its members, and a member's report. PR
//! 17c adds the jobs (run, report, rejudge) to this file.
//!
//! A file that is missing, one that cannot be used and one that is there are shown
//! as three different things; the core guesses none of them. Nothing here shows a
//! path.
//!
//! The screen pages as the legacy Evaluations panel does: the groups, then one
//! group's threads, then one thread's report, with a breadcrumb back.
//!
//! Apart from that screen, [`related`] reads the evaluations that name the selected thread,
//! for the band of the Subagents tab, with a state of its own.
use std::{collections::BTreeMap, time::Duration};
use web_time::Instant;

use super::diagnostics::read::{Phase, Read, phase_label};
use super::layout::{ListWindow, Tail, TailAction, following, list_area, list_tail, row_pitch};
use super::{Availability, Feature, FeatureContext, FeatureId, FeatureReply, Visibility};
use crate::core_client::cache::Cache;
use crate::core_client::run_tabs::RunPane;
use crate::panes::evaluation_trial_widgets::{notice_badge, notice_badge_of};
use crate::panes::evaluation_widgets::{
    MemberCard, MemberFilter, UNVERIFIED_HINT, crumb, group_badge, live_badge, member_badge,
    member_card, member_is_active, problem_line, problem_word,
};
use crate::panes::markdown_render::render_markdown;
use crate::theme::text::{h3, h4, muted};
use crate::theme::tokens::{SP_2, palette};
use crate::theme::widgets::empty_state;
use related::Related;
use workbench_protocol::{
    events::UiEvent,
    handshake::Capability,
    ids::{EvaluationGroupId, EvaluationMemberId, PageCursor, ProjectId, RunId},
    management::{ArtifactPresence, EvaluationArtifactRef},
    namespaces::evaluation::{
        EvaluationEvent, EvaluationGroupDetail, EvaluationGroupNotice, EvaluationGroupPhase,
        EvaluationGroupSummary, EvaluationMemberPhase, EvaluationMemberSummary,
        EvaluationNoticeThread, EvaluationProblemKind, EvaluationQuery, EvaluationReply,
        EvaluationReportText, EvaluationTrialRef, GetEvaluation, GetEvaluationReport,
        ListEvaluations,
    },
    queries::{PageRequest, Query, QueryReply},
};

#[derive(Debug, Clone)]
enum Pending {
    List {
        generation: u64,
        append: bool,
    },
    Group {
        generation: u64,
    },
    Report {
        generation: u64,
    },
    /// A read of the thread's own evaluations ([`related`]), kept apart from the screen's.
    Related(related::Pending),
    /// A read of the open member's trials, one trial's summary or its conversation.
    Trials(trials::Pending),
}

pub struct EvaluationFeature {
    next_tag: u64,
    pending: BTreeMap<u64, Pending>,
    list_read: Read,
    list_request: Option<ListEvaluations>,
    groups: Vec<EvaluationGroupSummary>,
    omitted: u32,
    scan_truncated: bool,
    list_problem: Option<EvaluationProblemKind>,
    next_cursor: Option<PageCursor>,
    list_due: bool,
    more_requested: bool,
    window: ListWindow,
    selected: Option<EvaluationGroupId>,
    group_read: Read,
    group_request: Option<GetEvaluation>,
    group: Option<EvaluationGroupDetail>,
    group_due: bool,
    member: Option<EvaluationMemberId>,
    report_read: Read,
    report_request: Option<GetEvaluationReport>,
    report: Option<EvaluationReportText>,
    report_due: bool,
    filter: MemberFilter,
    /// How long a running group waits before it is read again. The core announces no change of a
    /// group's content, so what is shown is read again on a timer while the group runs.
    poll: Duration,
    last_group_ask: Option<Instant>,
    related: Related,
    trials: trials::Trials,
    /// The run a notice badge was pressed for; the shell opens it.
    open_run: Option<(RunPane, Option<ProjectId>)>,
    /// The thread's page is to bring its Report into view once: "Open the report" was pressed.
    report_scroll: bool,
}

/// How often what is on screen is read again while it runs.
const LIVE_POLL: Duration = Duration::from_millis(2500);

impl Default for EvaluationFeature {
    fn default() -> Self {
        Self {
            next_tag: 0,
            pending: BTreeMap::new(),
            list_read: Read::default(),
            list_request: None,
            groups: Vec::new(),
            omitted: 0,
            scan_truncated: false,
            list_problem: None,
            next_cursor: None,
            list_due: true,
            more_requested: false,
            window: ListWindow::default(),
            selected: None,
            group_read: Read::default(),
            group_request: None,
            group: None,
            group_due: false,
            member: None,
            report_read: Read::default(),
            report_request: None,
            report: None,
            report_due: false,
            filter: MemberFilter::default(),
            poll: LIVE_POLL,
            last_group_ask: None,
            related: Related::default(),
            trials: trials::Trials::default(),
            open_run: None,
            report_scroll: false,
        }
    }
}

/// How an artifact stands: three states, never merged.
fn presence_word(artifact: &EvaluationArtifactRef) -> &'static str {
    match artifact.presence {
        ArtifactPresence::Present => "available",
        ArtifactPresence::Missing => "missing",
        ArtifactPresence::Problem => "unusable",
    }
}

fn member_title(member: &EvaluationMemberSummary) -> String {
    if member.thread_id.is_empty() {
        format!("member {}", member.index + 1)
    } else {
        member.thread_id.clone()
    }
}

fn progress_text(member: &EvaluationMemberSummary) -> String {
    let trials = &member.trials;
    let mut text = format!("{} of {} trials finished", trials.finished, trials.planned);
    if trials.failed > 0 {
        text.push_str(&format!(", {} failed", trials.failed));
    }
    if trials.running > 0 {
        text.push_str(&format!(", {} running", trials.running));
    }
    text
}

/// The least width of a member card; the grid has as many columns as fit.
const CARD_MIN_WIDTH: f32 = 260.0;

/// A card's title: the thread's name as the client lists it, else the thread id.
fn member_display_title(member: &EvaluationMemberSummary, cache: &Cache) -> String {
    cache
        .threads
        .get(&member.thread_id)
        .map(|thread| thread.title.trim())
        .filter(|title| !title.is_empty())
        .map_or_else(|| member_title(member), str::to_owned)
}

/// What the breadcrumb or a row asked the screen to show.
enum Go {
    Groups,
    Group(EvaluationGroupId),
    Member(EvaluationMemberId),
    GroupOnly,
    /// From a trial's summary to the Report of its thread's page.
    Report,
    /// Back from a trial's screen to its thread's page.
    MemberOnly,
    Trial(EvaluationTrialRef),
}

impl EvaluationFeature {
    fn tag(&mut self, pending: Pending) -> u64 {
        self.next_tag += 1;
        self.pending.insert(self.next_tag, pending);
        self.next_tag
    }

    fn begin_list(&mut self, ctx: &mut FeatureContext<'_>) {
        self.groups.clear();
        self.window.reset();
        self.next_cursor = None;
        let request = ListEvaluations {
            operation_id: self.list_read.begin("evaluation-list"),
            page: PageRequest::default(),
        };
        self.ask_list(ctx, request, None);
    }

    fn ask_list(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        mut request: ListEvaluations,
        cursor: Option<PageCursor>,
    ) {
        let append = cursor.is_some();
        request.page = PageRequest {
            cursor,
            ..PageRequest::default()
        };
        let tag = self.tag(Pending::List {
            generation: self.list_read.generation(),
            append,
        });
        ctx.query(
            tag,
            Query::Evaluation(EvaluationQuery::ListEvaluations(request.clone())),
        );
        request.page = PageRequest::default();
        self.list_request = Some(request);
    }

    /// Re-reads the selected group. The open member, if any, stays: a Refresh or a
    /// reconnect on a thread's report page re-reads the report too, after this.
    fn begin_group(&mut self, ctx: &mut FeatureContext<'_>, group: EvaluationGroupId) {
        self.group = None;
        let request = GetEvaluation {
            operation_id: self.group_read.begin("evaluation-group"),
            group,
        };
        self.ask_group(ctx, request);
    }

    fn ask_group(&mut self, ctx: &mut FeatureContext<'_>, request: GetEvaluation) {
        self.last_group_ask = Some(Instant::now());
        let tag = self.tag(Pending::Group {
            generation: self.group_read.generation(),
        });
        ctx.query(
            tag,
            Query::Evaluation(EvaluationQuery::GetEvaluation(request.clone())),
        );
        self.group_request = Some(request);
    }

    fn begin_report(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        group: EvaluationGroupId,
        member: EvaluationMemberId,
    ) {
        self.report = None;
        let request = GetEvaluationReport {
            operation_id: self.report_read.begin("evaluation-report"),
            group,
            member,
        };
        self.ask_report(ctx, request);
    }

    fn ask_report(&mut self, ctx: &mut FeatureContext<'_>, request: GetEvaluationReport) {
        let tag = self.tag(Pending::Report {
            generation: self.report_read.generation(),
        });
        ctx.query(
            tag,
            Query::Evaluation(EvaluationQuery::GetEvaluationReport(request.clone())),
        );
        self.report_request = Some(request);
    }
}

impl Feature for EvaluationFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Evaluation
    }

    fn title(&self) -> &'static str {
        "Evaluations"
    }

    fn availability(&self) -> Availability {
        Availability::Implemented {
            required: &[Capability::Queries],
        }
    }

    fn as_evaluation(&self) -> Option<&EvaluationFeature> {
        Some(self)
    }

    fn as_evaluation_mut(&mut self) -> Option<&mut EvaluationFeature> {
        Some(self)
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.list_read.forget();
        self.group_read.forget();
        self.report_read.forget();
        self.groups.clear();
        self.window.reset();
        self.next_cursor = None;
        self.group = None;
        self.report = None;
        self.list_due = true;
        self.group_due = self.selected.is_some();
        self.report_due = self.member.is_some();
        self.trials.restart(self.member.is_some());
        self.related.reset();
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, _visibility: Visibility) {
        self.maintain_related(ctx);
    }

    fn event(&mut self, event: &UiEvent) {
        let UiEvent::Evaluation(EvaluationEvent::EvaluationOperationChanged { view }) = event
        else {
            return;
        };
        self.list_read.event(view);
        self.group_read.event(view);
        self.report_read.event(view);
        self.trials_event(view);
        self.related.event(view);
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(pending) = self.pending.remove(&tag) else {
            return;
        };
        let FeatureReply::Query(result) = reply else {
            return;
        };
        let reply = match result {
            Ok(QueryReply::Evaluation(reply)) => reply,
            Ok(_) => return,
            Err(error) => {
                match pending {
                    Pending::List { generation, .. } => {
                        self.list_read.fail(generation, error.message);
                    }
                    Pending::Group { generation } => {
                        self.group_read.fail(generation, error.message);
                    }
                    Pending::Report { generation } => {
                        self.report_read.fail(generation, error.message);
                    }
                    Pending::Related(read) => self.fail_related(read, error.message),
                    Pending::Trials(read) => self.fail_trials(read, error.message),
                }
                return;
            }
        };
        match (pending, reply) {
            (Pending::Related(read), reply) => self.accept_related(read, reply),
            (Pending::Trials(read), reply) => self.accept_trials(read, reply),
            (Pending::List { generation, append }, EvaluationReply::List(outcome)) => {
                if let Some(list) =
                    self.list_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.omitted = list.omitted;
                    self.scan_truncated = list.scan_truncated;
                    self.list_problem = list.problem;
                    if append {
                        for group in list.groups.items {
                            if !self.groups.iter().any(|known| known.group == group.group) {
                                self.groups.push(group);
                            }
                        }
                    } else {
                        self.groups = list.groups.items;
                    }
                    self.next_cursor = list.groups.next_cursor;
                }
            }
            (Pending::Group { generation }, EvaluationReply::Group(outcome)) => {
                if let Some(group) =
                    self.group_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.group = Some(group);
                }
            }
            (Pending::Report { generation }, EvaluationReply::Report(outcome)) => {
                if let Some(report) =
                    self.report_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.report = Some(report);
                }
            }
            _ => {}
        }
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        let go = self.toolbar(ui);
        ui.separator();
        let go = go.or(if self.selected.is_none() {
            self.group_list(ui)
        } else if self.member.is_none() {
            self.group_page(ui, ctx.cache())
        } else {
            self.member_page(ui)
        });
        if let Some(go) = go {
            self.go(go);
        }

        // What is due is read once the cut is replaced; the install makes it due again.
        let held = ctx.reads_held();
        if self.live_member_shown() {
            ui.ctx().request_repaint_after(self.poll);
        }
        if self.live_group_shown() {
            ui.ctx().request_repaint_after(self.poll);
            if !held
                && !matches!(self.group_read.phase(), Phase::Waiting | Phase::Idle)
                && self
                    .last_group_ask
                    .is_none_or(|asked| asked.elapsed() >= self.poll)
                && let Some(group) = self.selected.clone()
            {
                // Read again in place: the cards stay until the new answer replaces them.
                let request = GetEvaluation {
                    operation_id: self.group_read.begin("evaluation-group"),
                    group,
                };
                self.ask_group(ctx, request);
            }
        }
        let mut first_page = false;
        if !held && std::mem::take(&mut self.list_due) {
            first_page = true;
            self.begin_list(ctx);
        } else if !held
            && self.list_read.take_ask_again()
            && let Some(request) = self.list_request.clone()
        {
            first_page = true;
            self.ask_list(ctx, request, None);
        }
        // A page past the ones read is asked for with the cursor that is current, and not in
        // the frame that reads the list again from its first page.
        if !held
            && std::mem::take(&mut self.more_requested)
            && !first_page
            && let Some(request) = self.list_request.clone()
            && let Some(cursor) = self.next_cursor.clone()
        {
            self.ask_list(ctx, request, Some(cursor));
        }
        if !held
            && std::mem::take(&mut self.group_due)
            && let Some(group) = self.selected.clone()
        {
            self.begin_group(ctx, group);
        } else if !held
            && self.group_read.take_ask_again()
            && let Some(request) = self.group_request.clone()
        {
            self.ask_group(ctx, request);
        }
        if !held
            && std::mem::take(&mut self.report_due)
            && let (Some(group), Some(member)) = (self.selected.clone(), self.member.clone())
        {
            self.begin_report(ctx, group, member);
        } else if !held
            && self.report_read.take_ask_again()
            && let Some(request) = self.report_request.clone()
        {
            self.ask_report(ctx, request);
        }
        self.drive_trials(ctx);
    }
}

impl EvaluationFeature {
    /// The run a pressed notice badge names, once, with the project of its thread when the cache
    /// knows it: the shell selects that thread, as a run tab shows only on its own thread, and
    /// opens the run as a tab.
    pub fn take_open_run(&mut self) -> Option<(RunPane, Option<ProjectId>)> {
        self.open_run.take()
    }

    fn go(&mut self, go: Go) {
        match go {
            Go::Groups => {
                self.selected = None;
                self.group = None;
                self.group_read.forget();
                self.group_request = None;
                self.forget_member();
            }
            Go::Group(group) => {
                self.forget_member();
                self.filter = MemberFilter::default();
                self.selected = Some(group);
                self.group_due = true;
            }
            Go::GroupOnly => self.forget_member(),
            Go::Member(member) => {
                self.member = Some(member);
                self.report_due = true;
                self.trials.list_due = true;
            }
            Go::MemberOnly => self.close_trial(),
            Go::Report => {
                self.close_trial();
                self.report_scroll = true;
            }
            Go::Trial(trial) => self.open_trial(trial),
        }
    }

    /// Whether the group page reads itself again: the group runs, or it has finished and its
    /// notice is still on its way. Refresh is left off exactly when a page reads itself.
    fn live_group_shown(&self) -> bool {
        self.member.is_none()
            && self.group.as_ref().is_some_and(|group| {
                group.phase == EvaluationGroupPhase::Running || group.notice_pending
            })
    }

    fn forget_member(&mut self) {
        self.member = None;
        self.report = None;
        self.report_read.forget();
        self.report_request = None;
        self.report_due = false;
        self.trials.reset();
    }

    /// The member as the screen last read it: its trial list is the newer read, its group's
    /// detail the older.
    fn shown_member(&self) -> Option<&EvaluationMemberSummary> {
        let member = self.member.as_ref()?;
        self.trials
            .list
            .as_ref()
            .map(|list| &list.member)
            .filter(|shown| &shown.member == member)
            .or_else(|| {
                self.group
                    .as_ref()?
                    .members
                    .iter()
                    .find(|shown| &shown.member == member)
            })
    }

    /// Refresh, the breadcrumb, and what the page in front is waiting for. A page that reads
    /// itself again has no Refresh; every other page keeps it.
    fn toolbar(&mut self, ui: &mut egui::Ui) -> Option<Go> {
        let mut go = None;
        let cards_shown = self.selected.is_some() && self.member.is_none() && self.group.is_some();
        let live = self.live_group_shown() || self.live_member_shown();
        ui.horizontal_wrapped(|ui| {
            if !live && ui.button("Refresh").clicked() {
                self.list_due = true;
                self.group_due = self.selected.is_some();
                self.report_due = self.member.is_some();
                if self.member.is_some() {
                    self.trials.refresh();
                }
            }
            if let Some(group) = &self.selected {
                crumb(ui);
                if ui.link("Groups").clicked() {
                    go = Some(Go::Groups);
                }
                crumb(ui);
                if self.member.is_some() {
                    if ui.link(group.as_str()).clicked() {
                        go = Some(Go::GroupOnly);
                    }
                } else {
                    ui.label(group.as_str());
                }
            }
            if let Some(member) = &self.member {
                crumb(ui);
                let name = self
                    .shown_member()
                    .map_or_else(|| member.as_str().to_owned(), member_title);
                if let Some(open) = &self.trials.open {
                    if ui.link(name).clicked() {
                        go = Some(Go::MemberOnly);
                    }
                    crumb(ui);
                    ui.label(format!(
                        "{} #{}",
                        open.key.trial.label, open.key.trial.index
                    ));
                } else {
                    ui.label(name);
                }
            }
            let read = if self.member.is_some() && self.trials.open.is_some() {
                &self.trials.list_read
            } else if self.member.is_some() && self.group.is_some() {
                &self.report_read
            } else if self.selected.is_some() {
                &self.group_read
            } else {
                &self.list_read
            };
            // A group read again in place keeps its cards, and no "Loading…" flashes over them.
            if !(cards_shown && read.phase() == &Phase::Waiting) {
                phase_label(ui, read.phase());
            }
        });
        go
    }

    fn group_list(&mut self, ui: &mut egui::Ui) -> Option<Go> {
        if let Some(problem) = self.list_problem {
            problem_line(ui, problem_word(problem));
        }
        if self.list_read.phase() == &Phase::Ready
            && self.groups.is_empty()
            && self.list_problem.is_none()
        {
            empty_state(
                ui,
                "No evaluations yet",
                "Evaluations the Evaluator starts appear here with their progress and reports.",
                None,
            );
            return None;
        }
        let mut open = None;
        let pitch = row_pitch(ui, 1);
        let shown = self.window.visible(self.groups.len(), pitch);
        let ready = self.list_read.phase() == &Phase::Ready;
        let reading = self.list_read.phase() == &Phase::Waiting
            || self.more_requested
            || self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::List { .. }));
        let tail = Tail {
            unshown: shown < self.groups.len(),
            more: self.next_cursor.is_some() && ready,
            reading: reading && !self.groups.is_empty(),
            finished: ready && !self.groups.is_empty(),
            ..Tail::default()
        };
        let followed = self.omitted > 0 || self.scan_truncated;
        let follows: &[&str] = if followed {
            &["evaluation-groups"]
        } else {
            &[]
        };
        let groups = &self.groups[..shown];
        let mut action = TailAction::None;
        list_area(
            ui,
            "evaluation-groups",
            follows,
            Some(&mut self.window),
            |ui| {
                for group in groups {
                    ui.push_id(group.group.as_str(), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let id = egui::RichText::new(group.group.as_str()).strong();
                            if ui.add(egui::Button::new(id).frame(false)).clicked() {
                                open = Some(group.group.clone());
                            }
                            match group.presence {
                                ArtifactPresence::Present => {
                                    if let Some(phase) = group.phase {
                                        group_badge(ui, phase);
                                    }
                                    ui.label(muted(format!(
                                        "{} · {} threads",
                                        group.started_at.as_deref().unwrap_or("—"),
                                        group.members_total.unwrap_or(0)
                                    )));
                                }
                                ArtifactPresence::Missing => {
                                    ui.label(muted("record missing"));
                                }
                                ArtifactPresence::Problem => {
                                    problem_line(
                                        ui,
                                        group.problem.map_or("unusable", problem_word),
                                    );
                                }
                            }
                        });
                    });
                }
                action = list_tail(ui, &tail);
            },
        );
        match action {
            TailAction::Reveal => self.window.reveal(pitch),
            TailAction::Next => self.more_requested = true,
            TailAction::Retry | TailAction::None => {}
        }
        if followed {
            following(ui, "evaluation-groups", |ui| {
                if self.omitted > 0 {
                    ui.label(muted(format!("{} older groups not listed", self.omitted)));
                }
                if self.scan_truncated {
                    ui.label(muted(
                        "The groups directory is larger than what was scanned.",
                    ));
                }
            });
        }
        open.map(Go::Group)
    }

    fn group_page(&mut self, ui: &mut egui::Ui, cache: &Cache) -> Option<Go> {
        let group = self.group.as_ref()?;
        let mut open_run = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(h3(group.group.as_str()));
            group_badge(ui, group.phase);
            if group.phase == EvaluationGroupPhase::Running {
                live_badge(ui);
            }
            if let Some(notice) = &group.notice {
                let name = match notice {
                    EvaluationGroupNotice::Delivered {
                        thread: EvaluationNoticeThread::Found { thread },
                        ..
                    } => cache
                        .threads
                        .get(thread.as_str())
                        .map(|thread| thread.title.trim())
                        .filter(|title| !title.is_empty()),
                    _ => None,
                };
                let thread_loaded = matches!(
                    notice,
                    EvaluationGroupNotice::Delivered {
                        thread: EvaluationNoticeThread::Found { thread },
                        ..
                    } if cache.threads.contains_key(thread.as_str())
                );
                let badge = notice_badge_of(notice, name, thread_loaded);
                if notice_badge(ui, &badge).clicked()
                    && let EvaluationGroupNotice::Delivered {
                        run,
                        thread: EvaluationNoticeThread::Found { thread },
                    } = notice
                    && let Ok(run) = RunId::new(run.as_str())
                {
                    open_run = Some((
                        RunPane {
                            thread: thread.clone(),
                            run,
                            name: name.unwrap_or("Evaluator").to_owned(),
                            child: false,
                        },
                        cache
                            .threads
                            .get(thread.as_str())
                            .map(|summary| summary.project.clone()),
                    ));
                }
            }
        });
        if open_run.is_some() {
            self.open_run = open_run;
        }
        let group = self.group.as_ref()?;
        ui.label(muted(format!(
            "Started {}{} · {} threads",
            group.started_at,
            group
                .finished_at
                .as_ref()
                .map_or_else(String::new, |at| format!(" · finished {at}")),
            group.members_total
        )));
        if group.phase == EvaluationGroupPhase::Unverified {
            ui.colored_label(palette().WARNING_FG, UNVERIFIED_HINT);
        }
        if let Some(candidate) = &group.candidate {
            ui.collapsing("Candidate configuration", |ui| {
                ui.monospace(&candidate.text);
                if candidate.truncated {
                    ui.label(muted(format!(
                        "Showing the start of {} bytes.",
                        candidate.total_bytes
                    )));
                }
            });
        }
        ui.add_space(SP_2);
        ui.label(h4("Threads"));
        ui.horizontal_wrapped(|ui| {
            for chip in MemberFilter::CHIPS {
                let count = group
                    .members
                    .iter()
                    .filter(|member| chip.admits(member.phase))
                    .count();
                let label = format!("{} {count}", chip.label());
                if ui.selectable_label(self.filter == chip, label).clicked() {
                    self.filter = chip;
                }
            }
        });
        let mut open = None;
        let omitted = group.members_omitted > 0;
        let follows: &[&str] = if omitted {
            &["evaluation-members"]
        } else {
            &[]
        };
        let mut shown: Vec<&EvaluationMemberSummary> = group
            .members
            .iter()
            .filter(|member| self.filter.admits(member.phase))
            .collect();
        shown.sort_by_key(|member| (MemberFilter::rank(member.phase), member.index));
        list_area(ui, "evaluation-members", follows, None, |ui| {
            if shown.is_empty() {
                ui.label(muted("No threads in this state."));
            }
            let gap = SP_2;
            let columns =
                (((ui.available_width() + gap) / (CARD_MIN_WIDTH + gap)).floor() as usize).max(1);
            let width = (ui.available_width() - gap * (columns - 1) as f32) / columns as f32;
            for row in shown.chunks(columns) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for member in row {
                        let title = member_display_title(member, cache);
                        let card = MemberCard {
                            title: &title,
                            index: member.index,
                            phase: member.phase,
                            trials: &member.trials,
                            failure: member.failure.as_deref(),
                            problems: member.problems,
                            artifacts: format!(
                                "Report: {} · Replay: {}",
                                presence_word(&member.report),
                                presence_word(&member.replay)
                            ),
                            ids: if member.thread_id.is_empty() {
                                format!("member {}", member.member.as_str())
                            } else {
                                format!(
                                    "thread {}\nmember {}",
                                    member.thread_id,
                                    member.member.as_str()
                                )
                            },
                        };
                        if member_card(ui, width, &card).clicked() {
                            open = Some(member.member.clone());
                        }
                    }
                });
            }
        });
        if omitted {
            following(ui, "evaluation-members", |ui| {
                ui.label(muted(format!(
                    "{} more threads not shown",
                    group.members_omitted
                )));
            });
        }
        open.map(Go::Member)
    }

    /// The member's page. While its group is re-read (Refresh, a reconnect) the
    /// summary is gone for a moment: the page keeps its place under the member id.
    fn member_page(&mut self, ui: &mut egui::Ui) -> Option<Go> {
        let (Some(group), Some(member)) = (self.selected.clone(), self.member.clone()) else {
            return None;
        };
        if self.trials.open.is_some() {
            return self.trial_page(ui);
        }
        let scroll_to_report = std::mem::take(&mut self.report_scroll);
        let view = MemberView {
            group: &group,
            member: &member,
            shown: self.shown_member(),
            report: self.report.as_ref(),
            id_prefix: "core-evaluation-report",
            scroll_to_report,
        };
        member_head(ui, &view, self.live_member_shown());
        let open = self.trial_columns(ui);
        member_report(ui, &view);
        member_replay(ui, view.shown, false);
        open.map(Go::Trial)
    }
}

/// What a member's page is drawn from: the screen's own state and the band's both give it.
pub(crate) struct MemberView<'a> {
    pub group: &'a EvaluationGroupId,
    pub member: &'a EvaluationMemberId,
    /// The member as its group lists it; none while the group is read again.
    pub shown: Option<&'a EvaluationMemberSummary>,
    pub report: Option<&'a EvaluationReportText>,
    /// What starts the id of the report's text, so that two views of one report do not share it.
    pub id_prefix: &'a str,
    /// Brings the Report heading into view when it is drawn.
    pub scroll_to_report: bool,
}

/// A member's page: its progress, its report as it stands, and its replay. While its group
/// is read again the summary is gone for a moment: the page keeps its place under the member id.
pub(crate) fn member_view(ui: &mut egui::Ui, view: &MemberView<'_>) {
    member_head(ui, view, false);
    member_report(ui, view);
    member_replay(ui, view.shown, true);
}

/// The member's heading: its name and phase, what Unverified means, how far it is and why it failed.
fn member_head(ui: &mut egui::Ui, view: &MemberView<'_>, live: bool) {
    let MemberView {
        member: member_id,
        shown,
        ..
    } = *view;
    ui.horizontal_wrapped(|ui| {
        ui.label(h3(
            shown.map_or_else(|| member_id.as_str().to_owned(), member_title)
        ));
        if let Some(member) = shown {
            member_badge(ui, member.phase);
        }
        if live {
            live_badge(ui);
        }
    });
    if let Some(member) = shown {
        if member.phase == EvaluationMemberPhase::Unverified {
            ui.colored_label(palette().WARNING_FG, UNVERIFIED_HINT);
        }
        ui.label(progress_text(member));
        if let Some(failure) = &member.failure {
            ui.colored_label(palette().ERROR_FG, format!("Failed: {failure}"));
        }
    }
}

/// The member's report as it stands.
fn member_report(ui: &mut egui::Ui, view: &MemberView<'_>) {
    let MemberView {
        group,
        member: member_id,
        shown,
        report,
        id_prefix,
        scroll_to_report,
    } = *view;
    ui.add_space(SP_2);
    let heading = ui.label(h4("Report"));
    if scroll_to_report {
        heading.scroll_to_me(Some(egui::Align::TOP));
    }
    if let Some(report) = report {
        match (report.artifact.presence, &report.text) {
            (ArtifactPresence::Present, Some(text)) => {
                if text.truncated {
                    ui.label(muted(format!(
                        "Showing the start of report.md ({} of {} bytes).",
                        text.text.len(),
                        text.total_bytes
                    )));
                }
                let id = format!("{id_prefix}-{}-{}", group.as_str(), member_id.as_str());
                render_markdown(ui, &text.text, &id);
            }
            (ArtifactPresence::Problem, _) => {
                problem_line(ui, report.problem.map_or("unusable", problem_word));
            }
            _ if shown.is_some_and(|member| member_is_active(member.phase)) => {
                ui.label(muted(
                    "The report is not there yet; the evaluation still runs.",
                ));
            }
            _ => {
                ui.label(muted("No report was produced."));
            }
        }
    }
}

/// The member's replay, which the trial cards stand in for on the page that has them: `hint`
/// says that it is available and where to open it.
fn member_replay(ui: &mut egui::Ui, shown: Option<&EvaluationMemberSummary>, hint: bool) {
    match shown.map(|member| member.replay.presence) {
        Some(ArtifactPresence::Present) if hint => {
            ui.label(muted(
                "Replay: available (opening it needs the core client's replay view)",
            ));
        }
        Some(ArtifactPresence::Problem) => {
            ui.label(muted("Replay: unusable"));
        }
        Some(ArtifactPresence::Present | ArtifactPresence::Missing) | None => {}
    }
}

pub mod related;
#[cfg(test)]
mod related_tests;
#[cfg(test)]
mod tests;
mod transcript;
#[cfg(test)]
mod transcript_tests;
mod trials;
#[cfg(test)]
mod trials_tests;
