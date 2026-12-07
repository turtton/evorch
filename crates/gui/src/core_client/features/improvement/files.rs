//! Review of instruction files in the self-improvement pane: ask for a review, read what the
//! independent reviewer approved, and confirm or close it.
//!
//! The pane sends no path, patch or text. A confirmation names the proposal and the digest of
//! the diff the person is looking at; the core refuses it if the proposal is not exactly that.
//! An observation about a whole skill can be read and closed, and has no apply button.
//! Nothing here is read until the section is opened.
use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::{
    commands::{Command, CommandResult},
    errors::ErrorCode,
    ids::{FileProposalId, ProjectId},
    namespaces::improvement::{
        ImprovementCommand, ImprovementQuery, ImprovementReply, ImprovementResult,
        files::{
            DecideFileProposal, DiffHunk, DiffLineKind, FileDecision, FileProposalDetail,
            FileProposalSummary, FileScope, GetFileProposal, GetReviewJob, ListFileProposals,
            ListReviewTargets, ProposalKind, ProposalState, ReviewFileRef, ReviewJobState,
            ReviewJobStatus, ReviewSkip, ReviewStart, ReviewTargetList, StartInstructionReview,
        },
    },
    queries::{Query, QueryReply},
};

use super::{FeatureContext, FeatureReply, ImprovementFeature, Pending, new_operation};
use crate::theme::text::muted;

pub const SECTION: &str = "Instructions and memory";
pub const START: &str = "Review instructions and memory";
pub const APPLY: &str = "Apply this change…";
pub const CONFIRM: &str = "Confirm and write";
pub const CANCEL: &str = "Cancel";
pub const CLOSE: &str = "Close";
pub const MEMORY: &str = "Lessons (memory)";
pub const PROJECT_INSTRUCTIONS: &str = "This project's AGENTS.md";
pub const PROJECT_SKILLS: &str = "This project's skills";
pub const AFFECTS_ALL: &str = "affects every project";
pub const OBSERVATION: &str = "Observation only: nothing here can be applied.";
pub const UNCOMMITTED: &str =
    "The change is written to the file in your working tree; it is not committed.";
pub const READ_AGAIN: &str = "Read again";
pub const NO_PLACE: &str =
    "This change cannot be shown in its place in the file right now, so it cannot be applied.";
pub const TOO_LARGE: &str = "This change is too large to review in full and cannot be applied.";

#[derive(Debug, Clone)]
pub(super) enum Ask {
    List,
    Detail,
    Targets,
    Start,
    Job(String),
    Decide,
}

#[derive(Default)]
pub(super) struct Review {
    project: Option<ProjectId>,
    was_open: bool,
    list_due: bool,
    detail_due: bool,
    targets_due: bool,
    /// The review each project's person started and has not seen end. It outlives the
    /// project being shown: coming back asks for its result.
    jobs: BTreeMap<ProjectId, String>,
    job_due: bool,
    proposals: Vec<FileProposalSummary>,
    selected: Option<FileProposalId>,
    detail: Option<FileProposalDetail>,
    targets: Option<ReviewTargetList>,
    memory: bool,
    instructions: bool,
    skills: bool,
    user_files: BTreeSet<String>,
    /// The proposal and digest a person is being asked to confirm.
    confirming: Option<(FileProposalId, String)>,
    busy: bool,
    line: String,
    failed: bool,
}

impl Review {
    pub(super) fn switch_project(&mut self, project: Option<ProjectId>) {
        let jobs = std::mem::take(&mut self.jobs);
        let job_due = project
            .as_ref()
            .is_some_and(|project| jobs.contains_key(project));
        *self = Self {
            project,
            jobs,
            job_due,
            memory: true,
            instructions: true,
            skills: true,
            ..Self::default()
        };
    }

    pub(super) fn changed(&mut self) {
        self.list_due = true;
        self.detail_due = self.selected.is_some();
        self.job_due = self.job().is_some();
    }

    /// The review started for the project being shown.
    fn job(&self) -> Option<&String> {
        self.project
            .as_ref()
            .and_then(|project| self.jobs.get(project))
    }

    pub(super) fn reset(&mut self) {
        self.busy = false;
        self.confirming = None;
        self.was_open = false;
    }
}

impl ImprovementFeature {
    pub(super) fn draw_files(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        project: &ProjectId,
    ) {
        if self.files.project.as_ref() != Some(project) {
            self.files.switch_project(Some(project.clone()));
        }
        let header = egui::CollapsingHeader::new(SECTION)
            .id_salt("improvement-files")
            .default_open(false)
            .show(ui, |ui| self.files_body(ui, ctx, project));
        let open = header.body_returned.is_some();
        if open && !self.files.was_open {
            self.files.list_due = true;
            self.files.targets_due = true;
            self.files.detail_due = self.files.selected.is_some();
        }
        self.files.was_open = open;
        if open && !ctx.reads_held() {
            self.ask_files(ctx, project);
        }
    }

    fn ask_files(&mut self, ctx: &mut FeatureContext<'_>, project: &ProjectId) {
        if std::mem::take(&mut self.files.list_due) {
            let tag = self.tag(Pending::Files(Ask::List, project.clone()));
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::ListFileProposals(ListFileProposals {
                    project: project.clone(),
                })),
            );
        }
        if std::mem::take(&mut self.files.job_due)
            && let Some(job) = self.files.job().cloned()
        {
            let tag = self.tag(Pending::Files(Ask::Job(job.clone()), project.clone()));
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::GetReviewJob(GetReviewJob {
                    project: project.clone(),
                    job,
                })),
            );
        }
        if std::mem::take(&mut self.files.targets_due) {
            let tag = self.tag(Pending::Files(Ask::Targets, project.clone()));
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::ListReviewTargets(ListReviewTargets {
                    project: project.clone(),
                })),
            );
        }
        if std::mem::take(&mut self.files.detail_due)
            && let Some(proposal) = self.files.selected.clone()
        {
            let tag = self.tag(Pending::Files(Ask::Detail, project.clone()));
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::GetFileProposal(GetFileProposal {
                    project: project.clone(),
                    proposal,
                })),
            );
        }
    }

    fn files_body(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>, project: &ProjectId) {
        let mut start = false;
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.files.memory, MEMORY);
            ui.checkbox(&mut self.files.instructions, PROJECT_INSTRUCTIONS);
            ui.checkbox(&mut self.files.skills, PROJECT_SKILLS);
        });
        let user_targets: Vec<_> = self
            .files
            .targets
            .iter()
            .flat_map(|list| list.targets.iter())
            .filter(|target| target.scope == FileScope::User)
            .cloned()
            .collect();
        for target in &user_targets {
            let mut chosen = self.files.user_files.contains(&target.key);
            let label = format!("{} ({}, {AFFECTS_ALL})", target.label, target.location);
            if ui.checkbox(&mut chosen, label).changed() {
                if chosen {
                    self.files.user_files.insert(target.key.clone());
                } else {
                    self.files.user_files.remove(&target.key);
                }
            }
        }
        let enabled = self.files.targets.as_ref().is_none_or(|list| list.enabled);
        let nothing = !self.files.memory
            && !self.files.instructions
            && !self.files.skills
            && self.files.user_files.is_empty();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    enabled && !self.files.busy && !nothing,
                    egui::Button::new(START),
                )
                .clicked()
            {
                start = true;
            }
            if !enabled {
                ui.label(muted("Self-improvement is switched off in the settings."));
            }
        });
        if start {
            self.start_review(ctx, project);
        }
        if !self.files.line.is_empty() {
            let text = egui::RichText::new(&self.files.line);
            ui.label(if self.files.failed {
                text.color(ui.visuals().error_fg_color)
            } else {
                text
            });
        }
        ui.separator();
        let mut open = None;
        for proposal in &self.files.proposals {
            ui.push_id(proposal.proposal.as_str(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(muted(state_word(proposal.state)));
                    if proposal.kind == ProposalKind::Advisory {
                        ui.label(muted("observation"));
                    }
                    if ui
                        .add(egui::Button::new(proposal.target.as_str()).frame(false))
                        .clicked()
                    {
                        open = Some(proposal.proposal.clone());
                    }
                    if proposal.scope == FileScope::User {
                        ui.label(muted(AFFECTS_ALL));
                    }
                });
                if !proposal.headline.is_empty() {
                    ui.label(muted(&proposal.headline));
                }
            });
        }
        if self.files.proposals.is_empty() {
            ui.label(muted("No proposals for instruction files."));
        }
        if let Some(id) = open
            && self.files.selected.as_ref() != Some(&id)
        {
            self.files.selected = Some(id);
            self.files.detail = None;
            self.files.confirming = None;
            self.files.detail_due = true;
        }
        self.proposal_detail(ui, ctx, project);
    }

    fn proposal_detail(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        project: &ProjectId,
    ) {
        let Some(detail) = self.files.detail.clone() else {
            return;
        };
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.monospace(&detail.summary.target);
            ui.label(muted(&detail.location));
            if detail.summary.scope == FileScope::User {
                ui.label(muted(AFFECTS_ALL));
            }
        });
        ui.label(&detail.reason);
        if !detail.review_rationale.is_empty() {
            ui.label(muted(&detail.review_rationale));
        }
        for hunk in &detail.hunks {
            ui.label(muted(hunk_place(hunk)));
            for line in &hunk.lines {
                let (mark, color) = match line.kind {
                    DiffLineKind::Context => ("  ", ui.visuals().weak_text_color()),
                    DiffLineKind::Removed => ("- ", ui.visuals().error_fg_color),
                    DiffLineKind::Added => ("+ ", ui.visuals().hyperlink_color),
                };
                ui.label(
                    egui::RichText::new(format!("{mark}{}", line.text))
                        .monospace()
                        .color(color),
                );
            }
            ui.add_space(4.0);
        }
        if let Some(message) = &detail.message {
            ui.label(muted(message));
        }
        let proposal = detail.summary.proposal.clone();
        let digest = detail.summary.digest.clone();
        let pending = detail.summary.state == ProposalState::Pending;
        let closable = matches!(
            detail.summary.state,
            ProposalState::Pending | ProposalState::Stale
        );
        let mut decide = None;
        match detail.summary.kind {
            ProposalKind::Advisory => {
                ui.label(muted(OBSERVATION));
            }
            ProposalKind::FileEdit if pending && detail.truncated => {
                ui.label(muted(TOO_LARGE));
            }
            ProposalKind::FileEdit if pending && detail.preview_digest.is_none() => {
                ui.label(muted(NO_PLACE));
                if ui
                    .add_enabled(!self.files.busy, egui::Button::new(READ_AGAIN))
                    .clicked()
                {
                    self.files.detail_due = true;
                }
            }
            ProposalKind::FileEdit if pending => {
                if self.files.confirming.as_ref() == Some(&(proposal.clone(), digest.clone())) {
                    ui.label(format!("Write the change above to {}?", detail.location));
                    if detail.summary.scope == FileScope::Project {
                        ui.label(muted(UNCOMMITTED));
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!self.files.busy, egui::Button::new(CONFIRM))
                            .clicked()
                        {
                            decide = Some(true);
                        }
                        if ui.button(CANCEL).clicked() {
                            self.files.confirming = None;
                        }
                    });
                } else if ui
                    .add_enabled(!self.files.busy, egui::Button::new(APPLY))
                    .clicked()
                {
                    self.files.confirming = Some((proposal.clone(), digest.clone()));
                }
            }
            ProposalKind::FileEdit => {}
        }
        if closable
            && ui
                .add_enabled(!self.files.busy, egui::Button::new(CLOSE))
                .clicked()
        {
            decide = Some(false);
        }
        if let Some(confirm) = decide {
            self.files.confirming = None;
            let preview = confirm.then(|| detail.preview_digest.clone()).flatten();
            self.decide(ctx, project, proposal, digest, preview, confirm);
        }
    }

    fn start_review(&mut self, ctx: &mut FeatureContext<'_>, project: &ProjectId) {
        let command = StartInstructionReview {
            operation_id: new_operation(),
            project: project.clone(),
            memory: self.files.memory,
            project_instructions: self.files.instructions,
            project_skills: self.files.skills,
            user_files: self
                .files
                .user_files
                .iter()
                .map(|key| ReviewFileRef { key: key.clone() })
                .collect(),
        };
        self.files.busy = true;
        self.files.failed = false;
        "Starting the review…".clone_into(&mut self.files.line);
        let tag = self.tag(Pending::Files(Ask::Start, project.clone()));
        ctx.command(
            tag,
            Command::Improvement(ImprovementCommand::StartInstructionReview(command)),
        );
    }

    fn decide(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        project: &ProjectId,
        proposal: FileProposalId,
        digest: String,
        preview_digest: Option<String>,
        confirm: bool,
    ) {
        let decide = DecideFileProposal {
            operation_id: new_operation(),
            project: project.clone(),
            proposal,
            expected_digest: digest,
            preview_digest,
        };
        self.files.busy = true;
        self.files.failed = false;
        (if confirm {
            "Writing the change…"
        } else {
            "Closing…"
        })
        .clone_into(&mut self.files.line);
        let command = if confirm {
            ImprovementCommand::ConfirmFileProposal(decide)
        } else {
            ImprovementCommand::DismissFileProposal(decide)
        };
        let tag = self.tag(Pending::Files(Ask::Decide, project.clone()));
        ctx.command(tag, Command::Improvement(command));
    }

    pub(super) fn files_reply(&mut self, ask: Ask, project: ProjectId, reply: FeatureReply) {
        let shown = self.files.project.as_ref() == Some(&project);
        // A started review is remembered for the project it was started in, wherever the person
        // is now; everything else is only for the project that asked.
        if let (Ask::Start, FeatureReply::Command(Ok(started))) = (&ask, &reply)
            && let Some(CommandResult::Improvement(ImprovementResult::ReviewStart(
                ReviewStart::Started { job },
            ))) = started.result.as_deref()
        {
            self.files.jobs.insert(project.clone(), job.clone());
            self.files.job_due |= shown;
        }
        if !shown {
            return;
        }
        match (ask, reply) {
            (Ask::Start, FeatureReply::Command(result)) => {
                self.files.busy = false;
                match result {
                    Ok(reply) => {
                        if let Some(CommandResult::Improvement(ImprovementResult::ReviewStart(
                            start,
                        ))) = reply.result.map(|boxed| *boxed)
                        {
                            self.files.line = start_line(&start);
                            self.files.failed = matches!(start, ReviewStart::Skipped { .. });
                        }
                    }
                    Err(error) if error.outcome_unknown => {
                        "The review may have started; the proposals appear here when it ends."
                            .clone_into(&mut self.files.line);
                    }
                    Err(error) => {
                        self.files.line = format!("Could not start the review: {}", error.message);
                        self.files.failed = true;
                    }
                }
            }
            (
                Ask::Job(job),
                FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::ReviewJob(
                    status,
                )))),
            ) if self.files.job() == Some(&job) => {
                self.files.line = job_line(&status);
                self.files.failed = matches!(
                    status.state,
                    ReviewJobState::Failed | ReviewJobState::Stopped
                );
                if status.state != ReviewJobState::Running {
                    self.files.jobs.remove(&project);
                    self.files.list_due = true;
                }
            }
            (Ask::Decide, FeatureReply::Command(result)) => {
                self.files.busy = false;
                match result {
                    Ok(reply) => {
                        if let Some(CommandResult::Improvement(ImprovementResult::FileDecision(
                            decision,
                        ))) = reply.result.map(|boxed| *boxed)
                        {
                            self.files.line = decision_line(&decision);
                            self.files.failed = decision.state == ProposalState::Stale;
                        }
                    }
                    Err(error) if error.outcome_unknown => {
                        "The outcome is not known; it is read again."
                            .clone_into(&mut self.files.line);
                        self.files.failed = true;
                    }
                    Err(error) => {
                        self.files.line = if error.code == Some(ErrorCode::StaleRevision) {
                            "The proposal changed since you read it; read it again.".into()
                        } else {
                            format!("Could not decide: {}", error.message)
                        };
                        self.files.failed = true;
                    }
                }
                self.files.changed();
            }
            (
                Ask::List,
                FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::FileProposals(
                    list,
                )))),
            ) => {
                self.files.proposals = list.proposals;
                if let Some(selected) = &self.files.selected
                    && !self
                        .files
                        .proposals
                        .iter()
                        .any(|proposal| &proposal.proposal == selected)
                {
                    self.files.selected = None;
                    self.files.detail = None;
                    self.files.confirming = None;
                }
            }
            (Ask::Detail, FeatureReply::Query(Ok(QueryReply::Improvement(reply)))) => {
                if let ImprovementReply::FileProposal(detail) = reply
                    && self.files.selected.as_ref() == Some(&detail.summary.proposal)
                {
                    self.files.detail = Some(*detail);
                }
            }
            (
                Ask::Targets,
                FeatureReply::Query(Ok(QueryReply::Improvement(ImprovementReply::ReviewTargets(
                    list,
                )))),
            ) => {
                self.files.targets = Some(list);
            }
            (_, FeatureReply::Query(Err(error))) => {
                self.files.line = format!("Could not read the proposals: {}", error.message);
                self.files.failed = true;
            }
            _ => {}
        }
    }
}

/// Where a change stands in its file, so the same sentence under two headings can be told
/// apart.
pub(super) fn hunk_place(hunk: &DiffHunk) -> String {
    match (hunk.start_line, hunk.heading.as_deref()) {
        (Some(line), Some(heading)) => format!("line {line}, under {heading}"),
        (Some(line), None) => format!("line {line}, before any heading"),
        (None, _) => "position unknown: the file is no longer the one reviewed".to_owned(),
    }
}

fn state_word(state: ProposalState) -> &'static str {
    match state {
        ProposalState::Pending => "pending",
        ProposalState::Applying => "applying",
        ProposalState::Applied => "applied",
        ProposalState::Dismissed => "closed",
        ProposalState::Stale => "out of date",
    }
}

fn start_line(start: &ReviewStart) -> String {
    match start {
        ReviewStart::Started { .. } => {
            "The review is running; its result appears here when it ends.".into()
        }
        ReviewStart::Skipped { reason } => match reason {
            ReviewSkip::Disabled => "Self-improvement is switched off in the settings.".into(),
            ReviewSkip::NoRoute => "No model is set up for learning.".into(),
            ReviewSkip::NothingToReview => "There is nothing to review in what you chose.".into(),
            ReviewSkip::Duplicate => "This review was already started.".into(),
            ReviewSkip::Quota => "Today's learning quota is spent.".into(),
            ReviewSkip::Failed => "The review could not be started.".into(),
        },
    }
}

/// What a person is told of a review they started: running, or how it ended. Ending with no
/// proposal is not a failure and not still running.
pub(super) fn job_line(status: &ReviewJobStatus) -> String {
    let proposals = match status.proposals {
        0 => "no proposal for instruction files".to_owned(),
        1 => "1 proposal for instruction files".to_owned(),
        count => format!("{count} proposals for instruction files"),
    };
    match status.state {
        ReviewJobState::Running => "The review is running…".into(),
        ReviewJobState::Finished => format!("The review finished with {proposals}."),
        ReviewJobState::Failed => format!("The review failed; it made {proposals}."),
        ReviewJobState::Stopped => format!("The review was stopped; it made {proposals}."),
    }
}

fn decision_line(decision: &FileDecision) -> String {
    if let Some(message) = &decision.message {
        return message.clone();
    }
    match decision.state {
        ProposalState::Applied => "The change was written to the file.".into(),
        ProposalState::Dismissed => "Closed.".into(),
        ProposalState::Stale => {
            "The file is no longer what this was made from; nothing was written.".into()
        }
        ProposalState::Pending => "Nothing was written; you can confirm again.".into(),
        ProposalState::Applying => "The change is being written.".into(),
    }
}
