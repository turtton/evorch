//! The evaluations that name the selected thread, for the band of the Subagents tab.
//!
//! No query gives the evaluations of one thread, so they are looked for in what the core can
//! list: the newest few groups are listed, each present one is read in turn, and a member whose
//! `thread_id` is the thread itself (compared whole, never in part) is a match. What was and
//! was not looked at is kept with the matches, so that the band says what it could confirm
//! and never that nothing exists.
//!
//! The reading is asked for when a thread is first shown, and again when the person turns to the
//! tab, when an evaluation is started, and now and then while one of the thread runs; never by the
//! frame and never in proportion to the runs. It has its own state, apart from the
//! Evaluations screen's list, page and report: neither moves the other.
use std::collections::VecDeque;

use web_time::Instant;
use workbench_protocol::{
    ids::{EvaluationGroupId, EvaluationMemberId, ThreadId},
    management::ArtifactPresence,
    namespaces::evaluation::{
        EvaluationGroupDetail, EvaluationGroupPhase, EvaluationMemberSummary, EvaluationQuery,
        EvaluationReply, EvaluationReportText, GetEvaluation, GetEvaluationReport, ListEvaluations,
    },
    operation::OperationView,
    queries::{PageRequest, Query},
};

use super::{EvaluationFeature, LIST_POLLS, Pending as FeaturePending};
use crate::core_client::features::FeatureContext;
use crate::core_client::features::diagnostics::read::{Phase, Read};
use crate::core_client::features::reshown::{Reshown, Shown};
use crate::panes::evaluation_widgets::member_is_active;

/// How many of the newest groups are read. A group is one request, and they follow one
/// another, so this is also what reading the thread's evaluations once costs.
pub const GROUPS_READ: usize = 4;

/// One member of one group: what a match is called, and what is opened by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalKey {
    pub group: EvaluationGroupId,
    pub member: EvaluationMemberId,
}

/// A member whose thread is the selected one.
#[derive(Debug, Clone)]
pub struct Found {
    pub key: EvalKey,
    pub group_phase: EvaluationGroupPhase,
    pub member: EvaluationMemberSummary,
}

/// Which read an answer belongs to.
#[derive(Debug, Clone, Copy)]
pub enum Pending {
    List { generation: u64 },
    Group { generation: u64 },
    Report { generation: u64 },
}

/// What was and was not looked at. Every field that says "not" keeps the matches from
/// standing for all the evaluations of the thread.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Looked {
    /// The groups whose detail was read.
    pub opened: usize,
    /// Listed groups whose record is missing or unusable.
    pub unreadable: usize,
    /// Listed groups whose detail could not be read.
    pub failed: usize,
    /// Members the core did not list in the groups read.
    pub members_not_listed: u32,
    /// Older groups were not read: the page ended before them, or the core did not list them.
    pub older_groups: bool,
    /// The evaluation directory itself could not be read as a whole.
    pub root_problem: bool,
}

impl Looked {
    /// Whether everything that exists was looked at.
    fn whole(&self) -> bool {
        self.unreadable == 0
            && self.failed == 0
            && self.members_not_listed == 0
            && !self.older_groups
            && !self.root_problem
    }
}

/// What one reading of the groups came to.
#[derive(Debug, Default)]
struct Reading {
    found: Vec<Found>,
    looked: Looked,
}

#[derive(Default)]
pub struct Related {
    /// The thread the matches are those of.
    subject: Option<ThreadId>,
    /// The reading of `subject` was begun in this session.
    started: bool,
    /// The thread is to be read again beside what is shown of it.
    outdated: bool,
    /// When the thread was last read, for the time to the next while an evaluation of it runs.
    asked: Option<Instant>,
    /// The reading that is shown while the thread is read again.
    before: Option<Reading>,
    reshown: Reshown,
    list_read: Read,
    list_request: Option<ListEvaluations>,
    /// Groups still to be read, newest first.
    queue: VecDeque<EvaluationGroupId>,
    /// The next group of the queue is to be asked for.
    open_next: bool,
    group_read: Read,
    group_request: Option<GetEvaluation>,
    /// The group whose detail is being read.
    reading: Option<EvaluationGroupId>,
    found: Vec<Found>,
    looked: Looked,
    selected: Option<EvalKey>,
    report_read: Read,
    report_request: Option<GetEvaluationReport>,
    report: Option<EvaluationReportText>,
}

impl Related {
    /// A new session: what came from the core is forgotten, and the thread is read again
    /// when it is next shown. The member opened stays, to be read again with it.
    pub fn reset(&mut self) {
        self.started = false;
        self.outdated = false;
        self.before = None;
        self.clear_found();
        self.clear_report();
        self.list_read.forget();
    }

    /// There may be more to see than what was read.
    pub(super) fn outdated(&mut self) {
        self.outdated = true;
    }

    pub fn event(&mut self, view: &OperationView) {
        self.list_read.event(view);
        self.group_read.event(view);
        self.report_read.event(view);
    }

    fn clear_found(&mut self) {
        self.queue.clear();
        self.open_next = false;
        self.reading = None;
        self.found.clear();
        self.looked = Looked::default();
        self.group_read.forget();
        self.group_request = None;
    }

    fn clear_report(&mut self) {
        self.report = None;
        self.report_read.forget();
        self.report_request = None;
    }

    pub fn subject(&self) -> Option<&ThreadId> {
        self.subject.as_ref()
    }

    /// What is shown while the thread is read again: the reading before it.
    fn before(&self) -> Option<&Reading> {
        self.before.as_ref().filter(|_| self.reading())
    }

    pub fn found(&self) -> &[Found] {
        self.before().map_or(&self.found, |before| &before.found)
    }

    /// What was looked at for the matches shown, and whether the first reading still goes on.
    fn extent(&self) -> (&Looked, bool) {
        match self.before() {
            Some(before) => (&before.looked, false),
            None => (&self.looked, self.reading()),
        }
    }

    /// Whether the last reading left something out because a read failed.
    pub fn failed(&self) -> bool {
        !self.reading() && (self.list_failure().is_some() || self.looked.failed > 0)
    }

    fn runs(&self) -> bool {
        self.found
            .iter()
            .any(|found| member_is_active(found.member.phase))
    }

    pub fn selected(&self) -> Option<&EvalKey> {
        self.selected.as_ref()
    }

    pub fn report(&self) -> Option<&EvaluationReportText> {
        self.report.as_ref()
    }

    pub(crate) fn report_phase(&self) -> &Phase {
        self.report_read.phase()
    }

    /// The member `key` as the reading found it; none when it was not found, or not yet.
    pub fn member(&self, key: &EvalKey) -> Option<&EvaluationMemberSummary> {
        self.found()
            .iter()
            .find(|found| &found.key == key)
            .map(|found| &found.member)
    }

    /// Whether the reading goes on: the list or a group is asked for or still to be.
    pub fn reading(&self) -> bool {
        self.started
            && (self.list_read.phase() == &Phase::Waiting
                || self.reading.is_some()
                || self.open_next
                || !self.queue.is_empty())
    }

    /// Why the list could not be read, if that is so.
    fn list_failure(&self) -> Option<&str> {
        match self.list_read.phase() {
            Phase::Failed(text) => Some(text),
            _ => None,
        }
    }

    /// The few words that say how far the reading came, to stand beside the matches.
    pub fn summary(&self) -> String {
        if !self.started {
            return String::new();
        }
        if self.list_failure().is_some() {
            return "not checked".to_owned();
        }
        let (looked, reading) = self.extent();
        if reading {
            return "checking…".to_owned();
        }
        let opened = looked.opened;
        if looked.whole() {
            format!("checked {opened} group(s)")
        } else {
            format!("partial: {opened} group(s) checked")
        }
    }

    /// What the matches stand for: what was looked at, and what was not.
    pub fn note(&self) -> String {
        if !self.started {
            return String::new();
        }
        if let Some(failure) = self.list_failure() {
            return format!(
                "The evaluations could not be listed ({failure}); none of this thread's could be confirmed."
            );
        }
        let (looked, reading) = self.extent();
        let groups = |count: usize| {
            if count == 1 {
                "1 group".to_owned()
            } else {
                format!("{count} groups")
            }
        };
        let mut note = if reading {
            format!(
                "Checking the evaluations… {} read so far.",
                groups(looked.opened)
            )
        } else {
            format!("Checked {}.", groups(looked.opened))
        };
        if reading {
            return note;
        }
        let mut gaps = Vec::new();
        if looked.older_groups {
            gaps.push("older groups were not checked".to_owned());
        }
        if looked.unreadable > 0 {
            gaps.push(format!(
                "{} group record(s) could not be read",
                looked.unreadable
            ));
        }
        if looked.failed > 0 {
            gaps.push(format!("{} failed to load", groups(looked.failed)));
        }
        if looked.members_not_listed > 0 {
            gaps.push(format!(
                "{} member(s) were not listed",
                looked.members_not_listed
            ));
        }
        if looked.root_problem {
            gaps.push("the evaluation directory could not be read as a whole".to_owned());
        }
        if looked.whole() {
            if self.found().is_empty() {
                note.push_str(" None of their members is this thread.");
            }
        } else {
            note.push_str(&format!(" Not confirmed: {}.", gaps.join("; ")));
            note.push_str(" Others of this thread may exist.");
        }
        note
    }
}

impl EvaluationFeature {
    pub fn related(&self) -> &Related {
        &self.related
    }

    /// The band is drawn: whether the person has just turned to it, which counts as a change of
    /// the files the evaluations are read from. Asks for its next drawing while one runs.
    pub fn related_drawn(&mut self, egui: &egui::Context) {
        if self.related.reshown.observe(egui, false) == Shown::Again {
            self.related.outdated();
        }
        if self.related.runs() {
            egui.request_repaint_after(self.poll * LIST_POLLS);
        }
    }

    /// The thread the band is drawn for is shown: it is read when this is the first time for it
    /// in this session, and again once there may be more to see. One reading ends before the
    /// next begins.
    pub fn related_observe(&mut self, thread: &ThreadId, ctx: &mut FeatureContext<'_>) {
        if self.related.subject.as_ref() != Some(thread) {
            self.related.subject = Some(thread.clone());
            self.related.started = false;
            self.related.before = None;
            self.related.selected = None;
            self.related.clear_found();
            self.related.clear_report();
            self.related.list_read.forget();
        }
        let polled = self.related.runs()
            && self
                .related
                .asked
                .is_none_or(|asked| asked.elapsed() >= self.poll * LIST_POLLS);
        let again = (self.related.outdated || polled) && !self.related.reading();
        if (!self.related.started || again) && !ctx.reads_held() {
            self.begin_related(ctx);
        }
    }

    /// The person asked to read again what failed.
    pub fn related_refresh(&mut self, ctx: &mut FeatureContext<'_>) {
        if self.related.subject.is_some() {
            self.begin_related(ctx);
        }
    }

    /// The member opened in the band, or none. Its report is read now, once.
    pub fn related_select(&mut self, key: Option<EvalKey>, ctx: &mut FeatureContext<'_>) {
        self.related.clear_report();
        self.related.selected = key;
        self.begin_related_report(ctx);
    }

    fn begin_related(&mut self, ctx: &mut FeatureContext<'_>) {
        let related = &mut self.related;
        if related.started && !related.reading() {
            related.before = Some(Reading {
                found: std::mem::take(&mut related.found),
                looked: std::mem::take(&mut related.looked),
            });
        }
        related.started = true;
        related.outdated = false;
        related.asked = Some(Instant::now());
        related.clear_found();
        let request = ListEvaluations {
            operation_id: related.list_read.begin("evaluation-thread-list"),
            page: PageRequest {
                cursor: None,
                limit: GROUPS_READ as u32,
            },
        };
        self.ask_related_list(ctx, request);
        self.begin_related_report(ctx);
    }

    fn ask_related_list(&mut self, ctx: &mut FeatureContext<'_>, request: ListEvaluations) {
        let tag = self.tag(FeaturePending::Related(Pending::List {
            generation: self.related.list_read.generation(),
        }));
        ctx.query(
            tag,
            Query::Evaluation(EvaluationQuery::ListEvaluations(request.clone())),
        );
        self.related.list_request = Some(request);
    }

    fn begin_related_group(&mut self, ctx: &mut FeatureContext<'_>, group: EvaluationGroupId) {
        let related = &mut self.related;
        related.reading = Some(group.clone());
        let request = GetEvaluation {
            operation_id: related.group_read.begin("evaluation-thread-group"),
            group,
        };
        self.ask_related_group(ctx, request);
    }

    fn ask_related_group(&mut self, ctx: &mut FeatureContext<'_>, request: GetEvaluation) {
        let tag = self.tag(FeaturePending::Related(Pending::Group {
            generation: self.related.group_read.generation(),
        }));
        ctx.query(
            tag,
            Query::Evaluation(EvaluationQuery::GetEvaluation(request.clone())),
        );
        self.related.group_request = Some(request);
    }

    fn begin_related_report(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(key) = self.related.selected.clone() else {
            return;
        };
        let request = GetEvaluationReport {
            operation_id: self.related.report_read.begin("evaluation-thread-report"),
            group: key.group,
            member: key.member,
        };
        self.ask_related_report(ctx, request);
    }

    fn ask_related_report(&mut self, ctx: &mut FeatureContext<'_>, request: GetEvaluationReport) {
        let tag = self.tag(FeaturePending::Related(Pending::Report {
            generation: self.related.report_read.generation(),
        }));
        ctx.query(
            tag,
            Query::Evaluation(EvaluationQuery::GetEvaluationReport(request.clone())),
        );
        self.related.report_request = Some(request);
    }

    /// Once a pass: a read the core settled is asked again, and the next group is asked for
    /// after the one before it was answered.
    pub(super) fn maintain_related(&mut self, ctx: &mut FeatureContext<'_>) {
        if !ctx.connected() || !self.related.started || ctx.reads_held() {
            return;
        }
        if self.related.list_read.take_ask_again()
            && let Some(request) = self.related.list_request.clone()
        {
            self.ask_related_list(ctx, request);
        }
        if self.related.group_read.take_ask_again()
            && let Some(request) = self.related.group_request.clone()
        {
            self.ask_related_group(ctx, request);
        }
        if self.related.report_read.take_ask_again()
            && let Some(request) = self.related.report_request.clone()
        {
            self.ask_related_report(ctx, request);
        }
        if self.related.open_next {
            self.related.open_next = false;
            if let Some(group) = self.related.queue.pop_front() {
                self.begin_related_group(ctx, group);
            }
        }
    }

    pub(super) fn accept_related(&mut self, read: Pending, reply: EvaluationReply) {
        match (read, reply) {
            (Pending::List { generation }, EvaluationReply::List(outcome)) => {
                let related = &mut self.related;
                if related.list_read.is_applied(generation) {
                    return;
                }
                if let Some(list) =
                    related
                        .list_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    related.list_read.take_ask_again();
                    let items = list.groups.items;
                    related.looked.older_groups = list.omitted > 0
                        || list.scan_truncated
                        || list.groups.next_cursor.is_some()
                        || items.len() > GROUPS_READ;
                    related.looked.root_problem = list.problem.is_some();
                    for group in items.into_iter().take(GROUPS_READ) {
                        if group.presence == ArtifactPresence::Present {
                            related.queue.push_back(group.group);
                        } else {
                            related.looked.unreadable += 1;
                        }
                    }
                    related.open_next = !related.queue.is_empty();
                }
            }
            (Pending::Group { generation }, EvaluationReply::Group(outcome)) => {
                let related = &mut self.related;
                if related.group_read.is_applied(generation) {
                    return;
                }
                if let Some(detail) =
                    related
                        .group_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    related.group_read.take_ask_again();
                    related.take_group(detail);
                } else if matches!(related.group_read.phase(), Phase::Failed(_)) {
                    related.group_failed();
                }
            }
            (Pending::Report { generation }, EvaluationReply::Report(outcome)) => {
                let related = &mut self.related;
                if related.report_read.is_applied(generation) {
                    return;
                }
                if let Some(report) =
                    related
                        .report_read
                        .accept(generation, &outcome.operation, outcome.data)
                {
                    related.report_read.take_ask_again();
                    related.report = Some(report);
                }
            }
            _ => {}
        }
    }

    pub(super) fn fail_related(&mut self, read: Pending, message: String) {
        let related = &mut self.related;
        match read {
            Pending::List { generation } => related.list_read.fail(generation, message),
            Pending::Group { generation } => {
                related.group_read.fail(generation, message);
                if matches!(related.group_read.phase(), Phase::Failed(_)) {
                    related.group_failed();
                }
            }
            Pending::Report { generation } => related.report_read.fail(generation, message),
        }
    }
}

impl Related {
    /// The detail of the group being read: its members that are this thread's are matches.
    fn take_group(&mut self, detail: EvaluationGroupDetail) {
        if self.reading.take().as_ref() != Some(&detail.group) {
            // Not the group that was asked for: counted as one that could not be read.
            self.looked.failed += 1;
            self.open_next = !self.queue.is_empty();
            return;
        }
        self.looked.opened += 1;
        self.looked.members_not_listed += detail.members_omitted;
        if let Some(subject) = &self.subject {
            for member in detail.members {
                if !member.thread_id.is_empty() && member.thread_id == subject.as_str() {
                    self.found.push(Found {
                        key: EvalKey {
                            group: detail.group.clone(),
                            member: member.member.clone(),
                        },
                        group_phase: detail.phase,
                        member,
                    });
                }
            }
        }
        self.open_next = !self.queue.is_empty();
    }

    /// The group being read could not be read: the next one goes on.
    fn group_failed(&mut self) {
        if self.reading.take().is_some() {
            self.looked.failed += 1;
            self.open_next = !self.queue.is_empty();
        }
    }
}
