//! Scope-bound reporting UI. This is deliberately separate from the local
//! candidate evidence and draft workflows. No render path triggers an effect
//! except a report or confirm click, and reconnects only request status.
use workbench_protocol::{
    commands::{Command, CommandResult},
    ids::{ImprovementCandidateId, OperationId, ProjectId},
    namespaces::improvement::{
        ImprovementCommand, ImprovementQuery, ImprovementReply, ImprovementResult,
        submission::{
            ConfirmIssueSubmission, GetIssueSubmission, IssuePreview, ReportImprovement,
            ReportingMode, ResolutionDecision, ResolutionTarget, ResolveIssueSubmission,
            SubmissionState, SubmissionView,
        },
    },
    queries::{Query, QueryReply},
};

use super::{
    FeatureContext, FeatureReply, ImprovementDetail, ImprovementFeature, ImprovementStatus,
    Pending, Phase, new_operation,
};

use crate::theme::{tokens::palette, widgets::surface_frame};

mod report;

pub(in crate::core_client::features) use report::{Account, Reporting};
pub use report::{ReportIntent, ReportMark};

pub(super) type CandidateKey = (ProjectId, ImprovementCandidateId);

/// What a submission is tracked for: a candidate of the selected project, or a
/// report the person wrote, whose draft lives in the reserved report scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    Candidate(CandidateKey),
    Report,
}

#[derive(Debug, Clone)]
pub(super) struct Request {
    target: Target,
    reference: OperationId,
}

pub(super) struct Tracked {
    reference: OperationId,
    state: Option<SubmissionState>,
    error: Option<String>,
    check: bool,
    show_preview: bool,
    resolution: Option<ResolutionTarget>,
    resolution_url: Option<String>,
}

impl Tracked {
    fn waiting(&self) -> bool {
        self.error.is_none() && matches!(self.state, None | Some(SubmissionState::Sending))
    }

    pub(super) fn invalidate(&mut self) {
        self.close();
        self.resolution = None;
        self.check = true;
    }

    pub(super) fn close(&mut self) {
        self.show_preview = false;
        self.resolution_url = None;
    }
}

impl ImprovementFeature {
    pub(super) fn reporting_selection(&self) -> Option<CandidateKey> {
        Some((self.project.clone()?, self.selected.clone()?))
    }

    pub(super) fn submission_changed(&mut self, reference: &OperationId) {
        if let Some(report) = self
            .reporting
            .form
            .as_mut()
            .and_then(|form| form.tracked.as_mut())
            .filter(|report| report.reference == *reference || report.waiting())
        {
            report.check = true;
        }
        for report in self
            .reports
            .values_mut()
            .filter(|report| report.reference == *reference || report.waiting())
        {
            report.check = true;
        }
    }

    pub(super) fn submission_reply(&mut self, request: Request, reply: FeatureReply) {
        let (selected, report) = match &request.target {
            Target::Candidate(candidate) => (
                self.reporting_selection().as_ref() == Some(candidate),
                self.reports.get_mut(candidate),
            ),
            Target::Report => (
                false,
                self.reporting
                    .form
                    .as_mut()
                    .and_then(|form| form.tracked.as_mut()),
            ),
        };
        let Some(report) = report.filter(|r| r.reference == request.reference) else {
            return;
        };
        // Only the answer to something the person just did re-asks `gh`; a status read that follows a
        // reconnect or an event only reads the saved state back (it never starts `gh`).
        let acted = matches!(reply, FeatureReply::Command(_));
        let result = match reply {
            FeatureReply::Command(result) => match result {
                Ok(reply) => match reply.result.as_deref() {
                    Some(CommandResult::Improvement(ImprovementResult::Submission(view))) => {
                        Ok(view.clone())
                    }
                    _ => return,
                },
                Err(error) if error.outcome_unknown => {
                    report.check = true;
                    report.close();
                    return;
                }
                Err(error) => Err(error),
            },
            FeatureReply::Query(result) => match result {
                Ok(QueryReply::Improvement(ImprovementReply::Submission(view))) => Ok(view),
                Ok(_) => return,
                Err(error) => Err(error),
            },
        };
        match result {
            Ok(SubmissionView {
                draft_ref,
                state,
                resolution,
            }) if draft_ref == report.reference => {
                report.error = None;
                if let Some(state) = state {
                    if !matches!(state, SubmissionState::AwaitingConfirmation { .. }) {
                        report.show_preview = false;
                    }
                    if report.resolution != resolution || !selected {
                        report.resolution_url = None;
                    }
                    report.resolution = resolution.filter(|_| request.target != Target::Report);
                    if state == SubmissionState::Stale && selected {
                        self.detail_due = true;
                    }
                    // The account or the settings changed under the report: show them as they are.
                    let refresh = matches!(
                        state,
                        SubmissionState::NeedsAttention { .. } | SubmissionState::Stale
                    );
                    report.state = Some(state);
                    if refresh {
                        self.reporting.due(acted);
                    }
                }
            }
            Ok(_) => {}
            Err(error) => {
                report.close();
                report.error = Some(
                    if error.code == Some(workbench_protocol::errors::ErrorCode::NotFound) {
                        "No submission is recorded for this selection. Check GitHub if the last outcome is unclear.".into()
                    } else {
                        error.message
                    },
                );
            }
        }
    }

    pub(super) fn draw_reporting(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        project: &ProjectId,
    ) {
        let Some(candidate) = self.reporting_selection() else {
            return;
        };
        if !ctx.connected() {
            if let Some(report) = self.reports.get_mut(&candidate) {
                report.invalidate();
                ui.label("Reconnect to check the GitHub report.");
            }
            return;
        }
        let selectable = self.detail_read.phase() == &Phase::Ready
            && self.detail.as_ref().is_some_and(|detail| {
                candidate.1 == detail.summary.state.id
                    && detail.summary.state.status != ImprovementStatus::Dismissed
            });
        let busy = self.reports.get(&candidate).is_some_and(Tracked::waiting);
        let account = self.account_of(ctx);
        let usable = selectable && self.draw_candidate_blocks(ui, ctx.connected());
        if selectable
            && let Some(detail) = &self.detail
            && report_button(ui, detail, !busy && usable)
        {
            // The sign-in is read when the person starts a report, so the confirmation shows it.
            self.reporting.due(true);
            let settings = detail
                .issue_reporting
                .as_ref()
                .expect("report button quotes settings");
            let reference = new_operation();
            let report = ReportImprovement {
                operation_id: reference.clone(),
                project: project.clone(),
                candidate: candidate.1.clone(),
                expected_revision: detail.summary.state.revision,
                expected_settings: settings.settings_digest.clone(),
            };
            self.reports.insert(
                candidate.clone(),
                Tracked {
                    reference: reference.clone(),
                    state: None,
                    error: None,
                    check: false,
                    show_preview: true,
                    resolution: None,
                    resolution_url: None,
                },
            );
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Candidate(candidate.clone()),
                reference,
            }));
            ctx.command(
                tag,
                Command::Improvement(ImprovementCommand::ReportImprovement(report)),
            );
        }
        let Some(report) = self.reports.get_mut(&candidate) else {
            return;
        };
        let mut confirm = None;
        let mut resolve = None;
        if let Some(error) = &report.error {
            ui.label(error);
        } else {
            match report.state.as_ref() {
                None => {
                    ui.label("Preparing GitHub report…");
                }
                Some(SubmissionState::Disabled) => {
                    ui.label(DISABLED);
                }
                Some(SubmissionState::Unsupported) => {
                    ui.label("This observation type is not supported for public reporting.");
                }
                Some(SubmissionState::AwaitingConfirmation { preview }) => {
                    if ui.button("Review GitHub report").clicked() {
                        report.show_preview = true;
                    }
                    if report.show_preview {
                        match confirmation(ui.ctx(), preview, false, &account) {
                            Decision::Send(expected) => {
                                confirm = Some((preview.digest.clone(), expected));
                            }
                            Decision::Close => report.show_preview = false,
                            Decision::Wait => {}
                        }
                    }
                }
                Some(SubmissionState::Sending) => {
                    ui.label("Sending GitHub report…");
                }
                Some(SubmissionState::Sent {
                    issue_url,
                    issue_number,
                }) => {
                    ui.hyperlink_to(format!("GitHub issue #{issue_number}"), issue_url);
                }
                Some(SubmissionState::AlreadySent) => {
                    ui.label("This problem was already reported. No new issue was created.");
                }
                Some(SubmissionState::NeedsAttention { message }) => {
                    ui.label(message);
                    if let Some(target) = &report.resolution {
                        if ui.button("Resolve GitHub submission…").clicked() {
                            report.resolution_url = Some(String::new());
                        }
                        if let Some(url) = &mut report.resolution_url {
                            match resolution_dialog(ui.ctx(), target, url) {
                                ResolutionDialog::Apply(decision) => {
                                    resolve = Some((target.attempt_id.clone(), decision))
                                }
                                ResolutionDialog::Close => report.resolution_url = None,
                                ResolutionDialog::Wait => {}
                            }
                        }
                    }
                }
                Some(SubmissionState::Stale) => {
                    ui.label("This report preview has expired or changed. Review the candidate and create a new preview.");
                }
            }
        }
        let reference = report.reference.clone();
        if let Some((expected_attempt_id, decision)) = resolve {
            report.close();
            report.state = None;
            report.resolution = None;
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Candidate(candidate),
                reference: reference.clone(),
            }));
            ctx.command(
                tag,
                Command::Improvement(ImprovementCommand::ResolveIssueSubmission(
                    ResolveIssueSubmission {
                        operation_id: new_operation(),
                        project: project.clone(),
                        draft_ref: reference,
                        expected_attempt_id,
                        decision,
                    },
                )),
            );
        } else if let Some((expected_digest, expected_account)) = confirm {
            report.close();
            report.state = None;
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Candidate(candidate),
                reference: reference.clone(),
            }));
            ctx.command(
                tag,
                Command::Improvement(ImprovementCommand::ConfirmIssueSubmission(
                    ConfirmIssueSubmission {
                        operation_id: new_operation(),
                        project: project.clone(),
                        draft_ref: reference,
                        expected_digest,
                        expected_account,
                    },
                )),
            );
        } else if (!ctx.reads_held() && std::mem::take(&mut report.check))
            || ui.button("Check report status").clicked()
        {
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Candidate(candidate),
                reference: reference.clone(),
            }));
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::GetIssueSubmission(GetIssueSubmission {
                    project: project.clone(),
                    draft_ref: reference,
                })),
            );
        }
    }
}

const DISABLED: &str = "GitHub reporting is off.";

fn report_button(ui: &mut egui::Ui, detail: &ImprovementDetail, enabled: bool) -> bool {
    let Some(settings) = &detail.issue_reporting else {
        ui.label("GitHub reporting settings are unavailable. Check Config file.");
        return false;
    };
    if settings.mode == ReportingMode::Disabled {
        ui.label(DISABLED);
        return false;
    }
    ui.add_enabled(enabled, egui::Button::new("Report to GitHub…"))
        .clicked()
}

pub(super) enum Decision {
    Send(Option<String>),
    Close,
    Wait,
}

/// Producer-independent confirmation: only the server-provided preview and
/// its bounded bytes are displayed here; this widget cannot edit the draft.
pub(super) fn confirmation(
    ctx: &egui::Context,
    preview: &IssuePreview,
    setup: bool,
    account: &Account,
) -> Decision {
    let id = if setup {
        "report-issue-submission-confirm"
    } else {
        "core-issue-submission-confirm"
    };
    let modal = egui::Modal::new(egui::Id::unique(id))
        .backdrop_color(palette().OVERLAY)
        .frame(surface_frame(palette().SURFACE_RAISED))
        .show(ctx, |ui| {
            ui.set_width((ctx.viewport_rect().width() - 48.0).clamp(180.0, 720.0));
            ui.heading("Confirm GitHub issue");
            ui.label(format!("To: {}", preview.repository));
            ui.label(format!("As: {}", account.line()));
            ui.label(if setup {
                "This sends the full title and body below. Nothing else is included. Review it before sending."
            } else {
                "This sends the full title and body below. The excerpt may contain local names or paths. Review it before sending."
            });
            ui.label("Title");
            ui.monospace(&preview.title);
            ui.label("Body");
            egui::ScrollArea::vertical().max_height((ctx.viewport_rect().height() * 0.5).max(80.0)).show(ui, |ui| {
                let mut body = preview.body.as_str();
                ui.add(egui::TextEdit::multiline(&mut body).code_editor().desired_width(f32::INFINITY).desired_rows(1));
            });
            ui.horizontal(|ui| {
                let cancel = ui.button("Cancel").clicked();
                let send = ui
                    .add_enabled(account.can_send(), egui::Button::new("Send this content"))
                    .on_disabled_hover_text(
                        "Sending needs gh to be signed in; the account is shown above.",
                    )
                    .clicked();
                if cancel {
                    Decision::Close
                } else if send {
                    Decision::Send(account.expected())
                } else {
                    Decision::Wait
                }
            }).inner
        });
    if modal.should_close() {
        Decision::Close
    } else {
        modal.inner
    }
}

enum ResolutionDialog {
    Apply(ResolutionDecision),
    Close,
    Wait,
}

fn resolution_dialog(
    ctx: &egui::Context,
    target: &ResolutionTarget,
    url: &mut String,
) -> ResolutionDialog {
    let modal = egui::Modal::new(egui::Id::unique("core-issue-submission-resolution"))
        .backdrop_color(palette().OVERLAY)
        .frame(surface_frame(palette().SURFACE_RAISED))
        .show(ctx, |ui| {
            ui.heading("Resolve GitHub submission");
            ui.label(format!("Original destination: {}", target.repository));
            ui.label(
                "Check the original repository before choosing. Neither choice sends a report.",
            );
            let url_label = ui.label("GitHub issue URL (if created)");
            ui.add(egui::TextEdit::singleline(url).char_limit(200))
                .labelled_by(url_label.id);
            if ui
                .add_enabled(
                    !url.is_empty() && url.len() <= 200,
                    egui::Button::new("Confirmed created — record URL"),
                )
                .clicked()
            {
                ResolutionDialog::Apply(ResolutionDecision::Created {
                    issue_url: url.clone(),
                })
            } else if ui.button("Confirmed not created").clicked() {
                ResolutionDialog::Apply(ResolutionDecision::NotCreated)
            } else if ui.button("Cancel").clicked() {
                ResolutionDialog::Close
            } else {
                ResolutionDialog::Wait
            }
        });
    if modal.should_close() {
        ResolutionDialog::Close
    } else {
        modal.inner
    }
}
