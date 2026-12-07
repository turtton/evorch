//! A setup report on the shared submission UI. Settings only asks for one
//! with a click; this side prepares the draft, tracks it by its reference and
//! shows the same confirmation as any other report. Nothing here is sent
//! without the person pressing the send button of that confirmation.
use workbench_protocol::{
    commands::Command,
    conversation::SETUP_PROJECT_ID,
    handshake::Capability,
    ids::{OperationId, ProjectId},
    namespaces::improvement::{
        ImprovementCommand, ImprovementQuery,
        submission::{
            ConfirmIssueSubmission, GetIssueSubmission, PrepareSetupIssue, SubmissionState,
        },
    },
    queries::Query,
};

use crate::theme::{tokens::palette, widgets::surface_frame};

use super::{
    Decision, FeatureContext, ImprovementFeature, Pending, Request, Target, Tracked, confirmation,
    new_operation,
};

pub const SETUP_DISABLED: &str =
    "GitHub reporting is disabled. In Config file, set [issue_submission] mode to confirm or auto.";

/// What the Settings screen asked for after its click: the summary to report
/// and the settings it showed next to the button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupReport {
    pub summary_ref: OperationId,
    pub expected_settings: String,
}

fn scope() -> ProjectId {
    ProjectId::new(SETUP_PROJECT_ID).expect("the setup project id is valid")
}

impl ImprovementFeature {
    pub(in crate::core_client) fn enqueue_setup_report(&mut self, intent: SetupReport) {
        self.setup_intents.push(intent);
    }

    pub(in super::super) fn start_setup_reports(&mut self, ctx: &mut FeatureContext<'_>) {
        let intents = std::mem::take(&mut self.setup_intents);
        if !ctx.connected() || !ctx.has(Capability::Commands) {
            return;
        }
        for intent in intents {
            if self.setup_report.as_ref().is_some_and(Tracked::waiting) {
                continue;
            }
            let reference = new_operation();
            self.setup_report = Some(Tracked {
                reference: reference.clone(),
                state: None,
                error: None,
                check: false,
                show_preview: true,
                resolution: None,
                resolution_url: None,
            });
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Setup,
                reference: reference.clone(),
            }));
            ctx.command(
                tag,
                Command::Improvement(ImprovementCommand::PrepareSetupIssue(PrepareSetupIssue {
                    operation_id: reference,
                    summary_ref: intent.summary_ref,
                    expected_settings: intent.expected_settings,
                })),
            );
        }
    }

    pub(in super::super) fn draw_setup_report(
        &mut self,
        egui_ctx: &egui::Context,
        ctx: &mut FeatureContext<'_>,
    ) {
        let Some(report) = self.setup_report.as_mut() else {
            return;
        };
        if !ctx.connected() {
            report.invalidate();
            return;
        }
        let reference = report.reference.clone();
        if !ctx.reads_held() && std::mem::take(&mut report.check) {
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Setup,
                reference: reference.clone(),
            }));
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::GetIssueSubmission(GetIssueSubmission {
                    project: scope(),
                    draft_ref: reference.clone(),
                })),
            );
        }
        let Some(report) = self.setup_report.as_mut() else {
            return;
        };
        let mut confirm = None;
        let mut close = false;
        let mut check = false;
        match &report.state {
            Some(SubmissionState::AwaitingConfirmation { preview })
                if report.show_preview && report.error.is_none() =>
            {
                match confirmation(egui_ctx, preview, true) {
                    Decision::Send => confirm = Some(preview.digest.clone()),
                    Decision::Close => report.show_preview = false,
                    Decision::Wait => {}
                }
            }
            state => {
                egui::Modal::new(egui::Id::new("setup-issue-submission-status"))
                    .backdrop_color(palette().OVERLAY)
                    .frame(surface_frame(palette().SURFACE_RAISED))
                    .show(egui_ctx, |ui| {
                        ui.heading("GitHub report");
                        if let Some(error) = &report.error {
                            ui.label(error);
                            check = ui.button("Check report status").clicked();
                        } else {
                            match state {
                                None => {
                                    ui.label("Working on the GitHub report…");
                                }
                                Some(SubmissionState::Disabled) => {
                                    ui.label(SETUP_DISABLED);
                                }
                                Some(SubmissionState::Unsupported) => {
                                    ui.label(
                                        "This setup problem is not supported for public reporting.",
                                    );
                                }
                                Some(SubmissionState::AwaitingConfirmation { .. }) => {
                                    ui.label(
                                        "A report is ready. Nothing is sent until you confirm it.",
                                    );
                                    if ui.button("Review GitHub report").clicked() {
                                        report.show_preview = true;
                                    }
                                }
                                Some(SubmissionState::Sending) => {
                                    ui.label("Sending GitHub report…");
                                    check = ui.button("Check report status").clicked();
                                }
                                Some(SubmissionState::Sent {
                                    issue_url,
                                    issue_number,
                                }) => {
                                    ui.hyperlink_to(
                                        format!("GitHub issue #{issue_number}"),
                                        issue_url,
                                    );
                                }
                                Some(SubmissionState::AlreadySent) => {
                                    ui.label("This problem was already reported. No new issue was created.");
                                }
                                Some(SubmissionState::NeedsAttention { message }) => {
                                    ui.label(message);
                                    check = ui.button("Check report status").clicked();
                                }
                                Some(SubmissionState::Stale) => {
                                    ui.label("This report is out of date. Open a fresh summary and review the report again.");
                                }
                            }
                        }
                        close = ui.button("Close").clicked();
                    },
                );
            }
        }
        if let Some(expected_digest) = confirm {
            report.close();
            report.state = None;
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Setup,
                reference: reference.clone(),
            }));
            ctx.command(
                tag,
                Command::Improvement(ImprovementCommand::ConfirmIssueSubmission(
                    ConfirmIssueSubmission {
                        operation_id: new_operation(),
                        project: scope(),
                        draft_ref: reference,
                        expected_digest,
                    },
                )),
            );
        } else if close {
            self.setup_report = None;
        } else if check {
            report.check = true;
        }
    }
}
