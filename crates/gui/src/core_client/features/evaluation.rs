//! Desktop feature of the `evaluation` area, read side (PR 13): the evaluation
//! groups on disk, one group opened for its members, and a member's report. PR
//! 17c adds the jobs (run, report, rejudge) to this file.
//!
//! A file that is missing, one that cannot be used and one that is there are shown
//! as three different things; the core guesses none of them. Nothing here shows a
//! path.
//!
//! Where the tab is wide enough ([`layout::NARROW_BELOW`]) the groups are a column of their own
//! and the opened group or thread is beside it. A thread's page has two tabs, its Report and its
//! Trials; a trial opened from the cards takes a panel at the right of the page, or the whole
//! width, and the groups shrink to a rail of dots when the room is short ([`layout::arrange`]).
//! Narrower, the screen pages as the legacy Evaluations panel does: the groups, then one group's
//! threads, then one thread's page, then one trial, with a link back.
//!
//! Apart from that screen, [`related`] reads the evaluations that name the selected thread,
//! for the band of the Subagents tab, with a state of its own.
use std::{collections::BTreeMap, time::Duration};
use web_time::Instant;

use super::diagnostics::read::{Phase, Read, phase_label};
use super::layout::{LIST_MAX_HEIGHT, ListWindow, following, list_area};
use super::reshown::{Reshown, Shown};
use super::{Availability, Feature, FeatureContext, FeatureId, FeatureReply, Visibility};
use crate::core_client::cache::Cache;
use crate::core_client::run_tabs::RunPane;
use crate::panes::evaluation_trial_widgets::{notice_badge, notice_badge_of};
use crate::panes::evaluation_widgets::{
    MemberFilter, MemberRow, UNVERIFIED_HINT, crumb, group_badge, live_badge, member_badge,
    member_is_active, member_row, problem_line, problem_word,
};
use crate::panes::markdown_render::render_markdown;
use crate::theme::text::{h3, h4, muted};
use crate::theme::tokens::{SP_2, palette};
use crate::theme::widgets::ghost;
use egui::{FocusDirection, Key, Modifiers};
use layout::{Arrangement, Content, LIST_WIDTH, ListColumn, NARROW_BELOW, RAIL_WIDTH, arrange};
use list::DetailFacts;
use related::Related;
use trials::Chrome;
use workbench_protocol::{
    conversation::ConversationEvent,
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
    /// The groups on screen are to be read again beside the rows, which stay until the answer.
    list_outdated: bool,
    /// The person asked to read the groups again after a failure.
    list_retry_due: bool,
    /// The read of the groups under way, or the last one, was made beside the rows.
    list_in_place: bool,
    /// More than the first page of groups is held.
    list_paged: bool,
    list_asked: Option<Instant>,
    more_requested: bool,
    window: ListWindow,
    selected: Option<EvaluationGroupId>,
    group_read: Read,
    group_request: Option<GetEvaluation>,
    group: Option<EvaluationGroupDetail>,
    group_due: bool,
    /// The open group is to be read again beside what is shown of it.
    group_outdated: bool,
    /// The first group worth showing is opened once, when the groups are first read; what the
    /// person does ends it. Not kept anywhere.
    auto_select: bool,
    /// Counts the reads of the list and of the group as they are begun, so that what was read
    /// later is told from what was read earlier whichever answer comes first. Never goes back.
    read_order: u64,
    list_begun: u64,
    group_begun: u64,
    /// The order of the read the groups on screen, and the open group's detail, came from.
    list_order: u64,
    detail_order: u64,
    detail_facts: Option<DetailFacts>,
    member: Option<EvaluationMemberId>,
    report_read: Read,
    report_request: Option<GetEvaluationReport>,
    report: Option<EvaluationReportText>,
    report_due: bool,
    /// The report is to be read again beside its text.
    report_outdated: bool,
    filter: MemberFilter,
    /// How long a running group waits before it is read again. The core announces no change of a
    /// group's content, so what is shown is read again on a timer while the group runs.
    poll: Duration,
    last_group_ask: Option<Instant>,
    related: Related,
    trials: trials::Trials,
    /// The run a notice badge was pressed for; the shell opens it.
    open_run: Option<(RunPane, Option<ProjectId>)>,
    /// Which of the thread page's two tabs is in front. Not kept anywhere.
    member_tab: MemberTab,
    /// The groups, shrunk to a rail beside an opened trial, are open over the page.
    rail_open: bool,
    /// Whether a text field had the keyboard when the last drawing ended. Escape takes the
    /// focus from a field before the drawing begins, so that is the only place to learn it.
    text_focus_seen: bool,
    reshown: Reshown,
}

/// The two tabs of a thread's page: its report, and its trials as cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MemberTab {
    #[default]
    Report,
    Trials,
}

#[cfg(test)]
impl EvaluationFeature {
    /// A screen that opens nothing by itself, for a test that does not want the first group
    /// opened.
    pub(super) fn manual() -> Self {
        Self {
            auto_select: false,
            ..Self::default()
        }
    }
}

/// How often what is on screen is read again while it runs.
const LIVE_POLL: Duration = Duration::from_millis(2500);

/// The groups are read again this many times less often than an opened group, while one of them
/// runs: a read of the list goes through every group's record.
const LIST_POLLS: u32 = 4;

/// The tool that starts a group; its committed call is the sign that there is a new one. The
/// evaluation area itself announces only the reads it was asked for.
const STARTS_GROUP: &str = "eval_start";

/// The id salt of the column an opened trial is drawn in, beside the page or over the whole
/// width.
const TRIAL_COLUMN: &str = "evaluation-trial-column";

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
            list_outdated: false,
            list_retry_due: false,
            list_in_place: false,
            list_paged: false,
            list_asked: None,
            more_requested: false,
            window: ListWindow::default(),
            selected: None,
            group_read: Read::default(),
            group_request: None,
            group: None,
            group_due: false,
            group_outdated: false,
            auto_select: true,
            read_order: 0,
            list_begun: 0,
            group_begun: 0,
            list_order: 0,
            detail_order: 0,
            detail_facts: None,
            member: None,
            report_read: Read::default(),
            report_request: None,
            report: None,
            report_due: false,
            report_outdated: false,
            filter: MemberFilter::default(),
            poll: LIVE_POLL,
            last_group_ask: None,
            related: Related::default(),
            trials: trials::Trials::default(),
            open_run: None,
            member_tab: MemberTab::Report,
            rail_open: false,
            text_focus_seen: false,
            reshown: Reshown::default(),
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

/// A row's title: the thread's name as the client lists it, else the thread id.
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
    /// A tab of the thread's page was pressed.
    Tab(MemberTab),
    /// Back from a trial's screen to its thread's page.
    MemberOnly,
    Trial(EvaluationTrialRef),
    /// The opened trial over the whole width (true), or back in its panel (false).
    Full(bool),
}

impl EvaluationFeature {
    fn tag(&mut self, pending: Pending) -> u64 {
        self.next_tag += 1;
        self.pending.insert(self.next_tag, pending);
        self.next_tag
    }

    fn begin_list(&mut self, ctx: &mut FeatureContext<'_>) {
        self.list_begun = self.next_read_order();
        self.groups.clear();
        self.window.reset();
        self.next_cursor = None;
        self.ask_first_groups(ctx);
        self.list_in_place = false;
    }

    /// Reads the groups again from the first one. The rows on screen stay until the answer.
    fn reread_list(&mut self, ctx: &mut FeatureContext<'_>) {
        self.list_begun = self.next_read_order();
        self.ask_first_groups(ctx);
        self.list_in_place = true;
    }

    fn ask_first_groups(&mut self, ctx: &mut FeatureContext<'_>) {
        self.list_outdated = false;
        self.list_retry_due = false;
        let request = ListEvaluations {
            operation_id: self.list_read.begin("evaluation-list"),
            page: PageRequest::default(),
        };
        self.ask_list(ctx, request, None);
    }

    /// Whether the groups are to be read again now: something says there is more to see, or one
    /// of them runs and its time has come. Rows past the first page would be dropped, so while
    /// the person is among them it waits until the first row is in view again.
    fn list_reread_due(&self) -> bool {
        let polled = self.listed_group_runs()
            && self
                .list_asked
                .is_none_or(|asked| asked.elapsed() >= self.poll * LIST_POLLS);
        (self.list_outdated || polled)
            && !matches!(self.list_read.phase(), Phase::Waiting | Phase::Idle)
            && (!self.list_paged || self.window.at_top())
    }

    /// Whether a group in the list runs that is not already read again as the open one.
    fn listed_group_runs(&self) -> bool {
        let open = self.selected.as_ref().filter(|_| self.live_group_shown());
        self.groups.iter().any(|group| {
            group.phase == Some(EvaluationGroupPhase::Running) && open != Some(&group.group)
        })
    }

    fn ask_list(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        mut request: ListEvaluations,
        cursor: Option<PageCursor>,
    ) {
        let append = cursor.is_some();
        self.list_asked = Some(Instant::now());
        self.list_in_place &= !append;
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

    /// Reads the selected group from nothing. The open member, if any, stays: a reconnect on a
    /// thread's report page reads the report too, after this.
    fn begin_group(&mut self, ctx: &mut FeatureContext<'_>, group: EvaluationGroupId) {
        self.group = None;
        self.detail_facts = None;
        self.reread_group(ctx, group);
    }

    /// Reads the group beside what is shown of it: the rows stay until the answer.
    fn reread_group(&mut self, ctx: &mut FeatureContext<'_>, group: EvaluationGroupId) {
        self.group_begun = self.next_read_order();
        self.group_outdated = false;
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
        self.reread_report(ctx, group, member);
    }

    /// Reads the report beside the text on screen, which stays until the answer.
    fn reread_report(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        group: EvaluationGroupId,
        member: EvaluationMemberId,
    ) {
        self.report_outdated = false;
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
        self.detail_facts = None;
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

    fn listens_to(&self, namespace: &str) -> bool {
        matches!(namespace, "evaluation" | "conversation")
    }

    fn event(&mut self, event: &UiEvent) {
        if let UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) = event
            && message
                .tool
                .as_ref()
                .is_some_and(|tool| tool.tool_name == STARTS_GROUP)
        {
            self.list_outdated = true;
            self.related.outdated();
        }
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
                    self.list_order = self.list_begun;
                    if append {
                        for group in list.groups.items {
                            if !self.groups.iter().any(|known| known.group == group.group) {
                                self.groups.push(group);
                            }
                        }
                    } else {
                        self.groups = list.groups.items;
                    }
                    self.list_paged = append;
                    self.next_cursor = list.groups.next_cursor;
                    if !append {
                        self.select_first_group();
                    }
                }
            }
            (Pending::Group { generation }, EvaluationReply::Group(outcome)) => {
                if let Some(group) =
                    self.group_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    self.detail_order = self.group_begun;
                    self.detail_facts = Some(DetailFacts::of(&group));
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
        let narrow = ui.available_width() < NARROW_BELOW;
        if narrow {
            self.rail_open = false;
        }
        self.keys(ui, narrow);
        // What an evaluation leaves is in files that other programs write as well, and nothing
        // announces those, so it is read again when the person turns to the tab.
        if self.reshown.observe(ui.ctx(), false) == Shown::Again {
            self.list_outdated = true;
            self.group_outdated = self.selected.is_some();
            self.report_outdated = self.member.is_some();
            self.trials.outdated();
        }
        let go = match arrange(
            ui.available_width(),
            self.trials.open.is_some(),
            self.trials.full,
        ) {
            Arrangement::Stacked => self.stacked(ui, ctx.cache()),
            Arrangement::Split { list, content } => self.split(ui, ctx.cache(), list, content),
        };
        if let Some(go) = go {
            self.go(go);
        }

        // What is due is read once the cut is replaced; the install makes it due again.
        let held = ctx.reads_held();
        if self.live_member_shown() || self.live_group_shown() {
            ui.ctx().request_repaint_after(self.poll);
        }
        if self.listed_group_runs() {
            ui.ctx().request_repaint_after(self.poll * LIST_POLLS);
        }
        let mut first_page = false;
        if !held && std::mem::take(&mut self.list_due) {
            first_page = true;
            self.begin_list(ctx);
        } else if !held && self.list_retry_due {
            first_page = true;
            self.reread_list(ctx);
        } else if !held
            && self.list_read.take_ask_again()
            && let Some(request) = self.list_request.clone()
        {
            first_page = true;
            self.ask_list(ctx, request, None);
        } else if !held && self.list_reread_due() {
            first_page = true;
            self.reread_list(ctx);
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
        // The group is read for one reason in a frame, in this order: it was chosen, the answer to
        // the last ask is to be asked for again, or it is read again because the person turned to
        // the tab or because it runs and its time has come.
        if !held {
            if std::mem::take(&mut self.group_due)
                && let Some(group) = self.selected.clone()
            {
                self.begin_group(ctx, group);
            } else if self.group_read.take_ask_again()
                && let Some(request) = self.group_request.clone()
            {
                self.ask_group(ctx, request);
            } else if (self.group_outdated
                || self.live_group_shown()
                    && self
                        .last_group_ask
                        .is_none_or(|asked| asked.elapsed() >= self.poll))
                && !matches!(self.group_read.phase(), Phase::Waiting | Phase::Idle)
                && let Some(group) = self.selected.clone()
            {
                self.reread_group(ctx, group);
            }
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
        } else if !held
            && self.report_outdated
            && !matches!(self.report_read.phase(), Phase::Waiting | Phase::Idle)
            && let (Some(group), Some(member)) = (self.selected.clone(), self.member.clone())
        {
            self.reread_report(ctx, group, member);
        }
        self.drive_trials(ctx);
        self.text_focus_seen = ui.ctx().text_edit_focused();
    }
}

impl EvaluationFeature {
    /// The run a pressed notice badge names, once, with the project of its thread when the cache
    /// knows it: the shell selects that thread, as a run tab shows only on its own thread, and
    /// opens the run as a tab.
    pub fn take_open_run(&mut self) -> Option<(RunPane, Option<ProjectId>)> {
        self.open_run.take()
    }

    /// Shows `member` of `group` on `tab`, for a link from another pane (the Subagents band). It
    /// goes through [`Self::show`] like every other change of the selection, so a different
    /// thread drops what was read and asked for the old one, and asking for the member already
    /// shown reads nothing. The page opens with no trial beside it, and the groups are left
    /// alone: a person who was sent here has chosen already.
    pub(crate) fn open_member(
        &mut self,
        group: EvaluationGroupId,
        member: EvaluationMemberId,
        tab: MemberTab,
    ) {
        self.auto_select = false;
        self.show(Some(group), Some(member));
        self.close_trial();
        self.member_tab = tab;
    }

    fn go(&mut self, go: Go) {
        self.auto_select = false;
        match go {
            Go::Groups => self.show(None, None),
            Go::Group(group) => self.show(Some(group), None),
            Go::GroupOnly => self.show(self.selected.clone(), None),
            Go::Member(member) => self.show(self.selected.clone(), Some(member)),
            Go::MemberOnly => self.close_trial(),
            Go::Report => self.show_tab(MemberTab::Report),
            Go::Tab(tab) => self.show_tab(tab),
            Go::Trial(trial) => self.open_trial(trial),
            Go::Full(full) => self.trials.full = full,
        }
    }

    /// Brings a tab of the thread's page to the front. The Report has no trial beside it, so
    /// the opened trial is closed.
    fn show_tab(&mut self, tab: MemberTab) {
        self.member_tab = tab;
        if tab == MemberTab::Report {
            self.close_trial();
        }
    }

    /// What the keyboard does while the pointer is on this tab and no text field has it, now or
    /// had it when the last drawing ended: Escape ends the innermost of the groups laid over the
    /// page, the whole-width trial and the trial; the arrows move to the trial before or after
    /// the open one, and the focus of no widget moves with them. A key is used up only when it
    /// does something.
    fn keys(&mut self, ui: &egui::Ui, narrow: bool) {
        let ctx = ui.ctx();
        // The tab's own scroll area moves the content's rect up with the scrolling, so only the
        // clip, which stays where the tab is on screen, tells where the tab is.
        let over = ctx
            .input(|input| input.pointer.hover_pos())
            .is_some_and(|pos| ui.clip_rect().contains(pos));
        if !over || ctx.text_edit_focused() || self.text_focus_seen {
            return;
        }
        if (self.rail_open || self.trials.open.is_some())
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            if self.rail_open {
                self.rail_open = false;
            } else if self.trials.full && !narrow {
                self.trials.full = false;
            } else {
                self.close_trial();
            }
        }
        if self.trials.open.is_none() {
            return;
        }
        for (key, step) in [(Key::ArrowDown, 1), (Key::ArrowUp, -1)] {
            if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, key)) {
                ctx.memory_mut(|memory| memory.move_focus(FocusDirection::None));
                self.step_trial(step);
            }
        }
    }

    /// Shows `group` and `member`: the one place the screen's selection is set. Moving to
    /// another group or thread drops what was read of the old one and every ask still out for
    /// it, and makes what the new one needs due; asking for what is shown already changes
    /// nothing and reads nothing.
    fn show(&mut self, group: Option<EvaluationGroupId>, member: Option<EvaluationMemberId>) {
        let group_changed = self.selected != group;
        let member_changed = group_changed || self.member != member;
        if group_changed {
            self.group = None;
            self.detail_facts = None;
            self.group_read.forget();
            self.group_request = None;
            self.filter = MemberFilter::default();
            self.group_due = group.is_some();
            self.group_outdated = false;
            self.selected = group;
        }
        if member_changed {
            self.forget_member();
            self.report_due = member.is_some();
            self.trials.list_due = member.is_some();
            self.member = member;
        }
    }

    /// Opens the first group worth showing, once, when the groups are first read: the first that
    /// runs, else the first that was read at all. Nothing is chosen for a person who chose.
    fn select_first_group(&mut self) {
        if !self.auto_select || self.selected.is_some() {
            return;
        }
        let readable = || {
            self.groups
                .iter()
                .filter(|group| group.presence == ArtifactPresence::Present)
        };
        let first = readable()
            .find(|group| group.phase == Some(EvaluationGroupPhase::Running))
            .or_else(|| readable().next())
            .map(|group| group.group.clone());
        if let Some(group) = first {
            self.auto_select = false;
            self.show(Some(group), None);
        }
    }

    /// Whether the group page reads itself again: the group runs, or it has finished and its
    /// notice is still on its way.
    fn live_group_shown(&self) -> bool {
        self.member.is_none()
            && self.group.as_ref().is_some_and(|group| {
                group.phase == EvaluationGroupPhase::Running || group.notice_pending
            })
    }

    fn forget_member(&mut self) {
        self.report = None;
        self.report_read.forget();
        self.report_request = None;
        self.report_due = false;
        self.report_outdated = false;
        self.trials.reset();
        self.drop_open_trial();
        self.member_tab = MemberTab::Report;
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

    /// Whether a read of the page in front failed and nothing reads it again by itself: a group
    /// and a thread that run are.
    fn page_failed(&self) -> bool {
        let failed = |read: &Read| matches!(read.phase(), Phase::Failed(_));
        if self.member.is_some() {
            failed(&self.report_read)
                || failed(&self.group_read)
                || !self.live_member_shown() && self.trials.failed()
        } else {
            self.selected.is_some() && failed(&self.group_read) && !self.live_group_shown()
        }
    }

    /// Reads again what failed of the page in front, and only that.
    fn retry_page(&mut self) {
        let failed = |read: &Read| matches!(read.phase(), Phase::Failed(_));
        self.group_outdated |= failed(&self.group_read);
        self.report_outdated |= failed(&self.report_read);
        self.trials.retry();
    }

    /// The breadcrumb, and what the page in front is waiting for, with a Retry while a read of it
    /// failed. In one column it begins with the link back to the groups; beside the groups it
    /// names the open group and thread only.
    fn crumbs(&mut self, ui: &mut egui::Ui, stacked: bool) -> Option<Go> {
        let mut go = None;
        let cards_shown = self.selected.is_some() && self.member.is_none() && self.group.is_some();
        let mut retry = false;
        ui.horizontal_wrapped(|ui| {
            if stacked && self.selected.is_some() {
                if ui.link("‹ Groups").clicked() {
                    go = Some(Go::Groups);
                }
                crumb(ui);
            }
            if let Some(group) = &self.selected {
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
            // What is read again in place stays, and no "Loading…" flashes over it.
            let in_place = if self.member.is_some() {
                self.trials.open.is_none() && self.report.is_some()
            } else {
                cards_shown || self.selected.is_none() && self.list_in_place
            };
            if !(in_place && read.phase() == &Phase::Waiting) {
                phase_label(ui, read.phase());
            }
            if self.selected.is_none() {
                if stacked {
                    self.list_retry(ui);
                }
            } else if self.page_failed() {
                retry = ui.button("Retry").clicked();
            }
        });
        if retry {
            self.retry_page();
        }
        go
    }

    /// One column: each page replaces the one before.
    fn stacked(&mut self, ui: &mut egui::Ui, cache: &Cache) -> Option<Go> {
        let go = self.crumbs(ui, true);
        ui.separator();
        let page = if self.selected.is_none() {
            self.group_list(ui, false)
        } else if self.member.is_none() {
            self.group_page(ui, cache)
        } else {
            self.member_page(ui, true)
        };
        go.or(page)
    }

    /// The groups in a column of their own, and what is opened beside it: the open group or
    /// thread, with an opened trial in a panel at its right, or the trial over the whole width.
    /// Each column has the height the tab has and scrolls inside it.
    fn split(
        &mut self,
        ui: &mut egui::Ui,
        cache: &Cache,
        list: ListColumn,
        content: Content,
    ) -> Option<Go> {
        let full = ui.available_rect_before_wrap();
        let height = if full.height().is_finite() {
            full.height()
        } else {
            LIST_MAX_HEIGHT
        };
        let list_width = match list {
            ListColumn::Full => LIST_WIDTH,
            ListColumn::Rail => RAIL_WIDTH,
        };
        let list_rect = egui::Rect::from_min_size(full.min, egui::vec2(list_width, height));
        let rule_x = list_rect.max.x + SP_2;
        let content_left = rule_x + SP_2;
        let bottom = full.min.y + height;
        let (page_rect, panel_rect) = match content {
            Content::Page | Content::FullView => (
                egui::Rect::from_min_max(
                    egui::pos2(content_left, full.min.y),
                    egui::pos2(full.max.x, bottom),
                ),
                None,
            ),
            Content::Panel { width } => {
                let panel_left = full.max.x - width;
                (
                    egui::Rect::from_min_max(
                        egui::pos2(content_left, full.min.y),
                        egui::pos2(panel_left - 2.0 * SP_2, bottom),
                    ),
                    Some(egui::Rect::from_min_max(
                        egui::pos2(panel_left, full.min.y),
                        egui::pos2(full.max.x, bottom),
                    )),
                )
            }
        };
        let column = |id: &'static str, rect: egui::Rect| {
            egui::UiBuilder::new()
                .id_salt(id)
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min))
        };
        let mut list_ui = ui.new_child(column("evaluation-list-column", list_rect));
        let from_list = match list {
            ListColumn::Full => {
                self.rail_open = false;
                self.list_column(&mut list_ui)
            }
            ListColumn::Rail => self.rail_column(&mut list_ui),
        };
        // The opened trial's scroll states hang from its column's id, so the panel and the
        // whole-width view share that id: a reader above the end of a conversation stays there
        // when the trial changes places. The two are never drawn together.
        let content_id = if content == Content::FullView {
            TRIAL_COLUMN
        } else {
            "evaluation-content-column"
        };
        let mut content_ui = ui.new_child(column(content_id, page_rect));
        let from_content = if content == Content::FullView {
            self.trial_page(&mut content_ui, Chrome::Full)
        } else {
            self.content_column(&mut content_ui, cache)
        };
        let mut used = list_ui.min_rect().union(content_ui.min_rect());
        let mut from_panel = None;
        let stroke = egui::Stroke::new(1.0, palette().BORDER);
        ui.painter().vline(rule_x, full.min.y..=bottom, stroke);
        if let Some(rect) = panel_rect {
            let mut panel_ui = ui.new_child(column(TRIAL_COLUMN, rect));
            from_panel = self.trial_page(&mut panel_ui, Chrome::Panel);
            used = used.union(panel_ui.min_rect());
            ui.painter()
                .vline(rect.min.x - SP_2, full.min.y..=bottom, stroke);
        }
        ui.advance_cursor_after_rect(used);
        let from_overlay = if list == ListColumn::Rail && self.rail_open {
            self.groups_overlay(ui, list_rect, height)
        } else {
            None
        };
        from_list.or(from_content).or(from_panel).or(from_overlay)
    }

    /// The open group or thread beside the groups.
    fn content_column(&mut self, ui: &mut egui::Ui, cache: &Cache) -> Option<Go> {
        egui::ScrollArea::vertical()
            .id_salt("evaluation-content")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.selected.is_none() {
                    ui.label(muted("Select an evaluation group to see its threads."));
                    return None;
                }
                let go = self.crumbs(ui, false);
                ui.separator();
                let page = if self.member.is_none() {
                    self.group_page(ui, cache)
                } else {
                    self.member_page(ui, false)
                };
                go.or(page)
            })
            .inner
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
            for member in &shown {
                let title = member_display_title(member, cache);
                let row = MemberRow {
                    title: &title,
                    index: member.index,
                    phase: member.phase,
                    trials: &member.trials,
                    failure: member.failure.as_deref(),
                    problems: member.problems,
                    report: format!("Report: {}", presence_word(&member.report)),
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
                let width = ui.available_width();
                if member_row(ui, width, &row).clicked() {
                    open = Some(member.member.clone());
                }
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

    /// The member's page: its heading, then the Report or the Trials tab. In one column (`stacked`)
    /// an opened trial is a page of its own, in place of this one. While its group is re-read
    /// (a reconnect) the summary is gone for a moment: the page keeps its place under the member
    /// id.
    fn member_page(&mut self, ui: &mut egui::Ui, stacked: bool) -> Option<Go> {
        let (Some(group), Some(member)) = (self.selected.clone(), self.member.clone()) else {
            return None;
        };
        if stacked && self.trials.open.is_some() {
            return self.trial_page(ui, Chrome::Stacked);
        }
        let view = MemberView {
            group: &group,
            member: &member,
            shown: self.shown_member(),
            report: self.report.as_ref(),
            id_prefix: "core-evaluation-report",
            trials_link: false,
        };
        member_head(ui, &view, self.live_member_shown());
        let tab = self.member_tabs(ui, view.shown);
        ui.separator();
        let open = match self.member_tab {
            MemberTab::Report => {
                member_report(ui, &view);
                None
            }
            MemberTab::Trials => {
                let open = self.trial_list(ui);
                member_replay(ui, view.shown);
                open
            }
        };
        tab.map(Go::Tab).or(open.map(Go::Trial))
    }

    /// The tabs of the member's page: Report, and Trials with how many are planned and how many
    /// run. Returns the tab pressed.
    fn member_tabs(
        &self,
        ui: &mut egui::Ui,
        shown: Option<&EvaluationMemberSummary>,
    ) -> Option<MemberTab> {
        let trials = shown.map_or_else(
            || "Trials".to_owned(),
            |member| {
                let counts = &member.trials;
                let mut text = format!("Trials {}", counts.planned);
                if counts.running > 0 {
                    text.push_str(&format!(" · {} running", counts.running));
                }
                text
            },
        );
        let mut pressed = None;
        ui.horizontal(|ui| {
            for (tab, name) in [
                (MemberTab::Report, "Report".to_owned()),
                (MemberTab::Trials, trials),
            ] {
                if ui
                    .add(egui::Button::selectable(self.member_tab == tab, name))
                    .clicked()
                    && self.member_tab != tab
                {
                    pressed = Some(tab);
                }
            }
        });
        pressed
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
    /// Offers a link to the member's trials, for a view that has no cards of its own.
    pub trials_link: bool,
}

/// A member's page as another pane shows it: its progress and its report as it stands, and
/// the link to its trials when `trials_link` is set; returns the tab the link asks for. While
/// its group is read again the summary is gone for a moment: the page keeps its place under the
/// member id.
pub(crate) fn member_view(ui: &mut egui::Ui, view: &MemberView<'_>) -> Option<MemberTab> {
    member_head(ui, view, false);
    // Under the progress, where it is seen before a long report is scrolled past.
    let link = (view.trials_link && ui.add(ghost("View trials \u{2197}")).clicked())
        .then_some(MemberTab::Trials);
    member_report(ui, view);
    link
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
        ..
    } = *view;
    ui.add_space(SP_2);
    ui.label(h4("Report"));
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

/// The member's replay, which the trial cards stand in for: only a replay that cannot be used
/// is said.
fn member_replay(ui: &mut egui::Ui, shown: Option<&EvaluationMemberSummary>) {
    match shown.map(|member| member.replay.presence) {
        Some(ArtifactPresence::Problem) => {
            ui.label(muted("Replay: unusable"));
        }
        Some(ArtifactPresence::Present | ArtifactPresence::Missing) | None => {}
    }
}

mod layout;
mod list;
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
