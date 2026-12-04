//! Local-only diagnostic picker and summary. An explicit query is queued by
//! a click, never by rendering, reconnecting or changing the active project.
use workbench_protocol::{
    handshake::Capability,
    namespaces::diagnostics::{
        DiagnosticsQuery, DiagnosticsReply, GetSetupSummary, SetupFailureList, SetupFailureScope,
        SetupFailureSelection, SetupSummaryView,
    },
    queries::{Query, QueryReply},
};

use super::{FeatureContext, Pending, SettingsFeature};
use crate::core_client::features::improvement::{SETUP_DISABLED, SetupReport};
use crate::core_client::features::{FeatureError, Selection};
use crate::theme::{tokens::palette, widgets::surface_frame};
use workbench_protocol::namespaces::improvement::submission::ReportingMode;

#[derive(Default)]
pub(super) enum DiagnosticView {
    #[default]
    Closed,
    Queued(DiagnosticsQuery),
    Waiting {
        tag: u64,
        scope: Option<SetupFailureScope>,
    },
    Pick {
        scope: SetupFailureScope,
        list: SetupFailureList,
    },
    Summary {
        view: SetupSummaryView,
        current: bool,
    },
    Unavailable(String),
}

impl DiagnosticView {
    pub(super) fn connection_reset(&mut self) {
        match self {
            Self::Closed => (),
            Self::Summary { current, .. } => *current = false,
            _ => *self = Self::Unavailable("Reconnect to the core and open a new summary.".into()),
        }
    }
}

fn matches(scope: &SetupFailureScope, selection: &Selection) -> bool {
    selection.project.as_ref() == Some(&scope.project)
        && selection.thread.as_ref() == Some(&scope.thread)
}

impl SettingsFeature {
    pub(in crate::core_client) fn diagnose_setup(&mut self, scope: Option<SetupFailureScope>) {
        self.setup.with_diagnostics = false;
        self.diagnostic_view = DiagnosticView::Queued(scope.map_or(
            DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection: None }),
            DiagnosticsQuery::ListSetupFailures,
        ));
    }

    pub(super) fn maintain_setup_diagnostics(&mut self, ctx: &mut FeatureContext<'_>) {
        if !matches!(self.diagnostic_view, DiagnosticView::Queued(_)) {
            return;
        }
        let DiagnosticView::Queued(query) = std::mem::take(&mut self.diagnostic_view) else {
            unreachable!()
        };
        if !ctx.connected() {
            self.diagnostic_view =
                DiagnosticView::Unavailable("Reconnect to the core and open a new summary.".into());
            return;
        }
        let scope = match &query {
            DiagnosticsQuery::ListSetupFailures(scope) => Some(scope.clone()),
            DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection }) => {
                selection.as_ref().map(|s| s.scope.clone())
            }
            _ => unreachable!(),
        };
        if scope
            .as_ref()
            .is_some_and(|scope| !matches(scope, ctx.selection()))
        {
            self.diagnostic_view = DiagnosticView::Unavailable(
                "Return to the original conversation and select a failure again.".into(),
            );
            return;
        }
        let tag = self.tag(Pending::SetupDiagnostics);
        self.diagnostic_view = DiagnosticView::Waiting {
            tag,
            scope: scope.filter(|_| matches!(query, DiagnosticsQuery::ListSetupFailures(_))),
        };
        ctx.query(tag, Query::Diagnostics(query));
    }

    pub(super) fn setup_diagnostic_reply(
        &mut self,
        tag: u64,
        result: Result<QueryReply, FeatureError>,
    ) {
        let DiagnosticView::Waiting {
            tag: expected,
            scope,
        } = &mut self.diagnostic_view
        else {
            return;
        };
        if tag != *expected {
            return;
        }
        self.diagnostic_view = match (scope.take(), result) {
            (Some(scope), Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupFailures(list)))) => {
                DiagnosticView::Pick { scope, list }
            }
            (None, Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(view)))) => {
                DiagnosticView::Summary {
                    view,
                    current: true,
                }
            }
            (_, Err(error)) => DiagnosticView::Unavailable(error.message),
            _ => DiagnosticView::Unavailable(
                "The core did not return a setup diagnostic result.".into(),
            ),
        };
    }

    pub(super) fn render_setup_diagnostics(
        &mut self,
        egui: &egui::Context,
        ctx: &mut FeatureContext<'_>,
    ) {
        if matches!(self.diagnostic_view, DiagnosticView::Closed)
            || self.setup.open && self.setup.with_diagnostics && self.modal.is_some()
        {
            return;
        }
        let mut choose = None;
        let mut ask = false;
        let mut report = None;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("setup-diagnostics"))
            .backdrop_color(palette().OVERLAY)
            .frame(surface_frame(palette().SURFACE_RAISED))
            .show(egui, |ui| {
            ui.set_max_width(640.0);
            ui.heading("Setup diagnostics");
            if !ctx.connected() {
                ui.label("Disconnected from the core. Reconnect to open a fresh summary.");
            }
            egui::ScrollArea::vertical().max_height(460.0).show(ui, |ui| {
                match &self.diagnostic_view {
                    DiagnosticView::Closed => (),
                    DiagnosticView::Queued(_) | DiagnosticView::Waiting { .. } => { ui.label("Reading setup diagnostics…"); }
                    DiagnosticView::Unavailable(message) => { ui.label(message); }
                    DiagnosticView::Pick { scope, list } => {
                        if !matches(scope, ctx.selection()) {
                            ui.label("Return to the original conversation and select a failure again.");
                        } else if list.candidates.is_empty() {
                            ui.label("No recorded provider failures for this run.");
                        } else {
                            ui.label("Choose one provider failure. No conversation content is included.");
                            for candidate in &list.candidates {
                                ui.push_id(candidate.failure_ref.as_str(), |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(format!("{} — {}", candidate.class.label(), candidate.at_utc.as_deref().unwrap_or("Time unknown")));
                                        if ui.add_enabled(ctx.connected(), egui::Button::new("Use this failure")).clicked() {
                                            choose = Some(SetupFailureSelection { scope: scope.clone(), list_ref: list.list_ref.clone(), failure_ref: candidate.failure_ref.clone() });
                                        }
                                    });
                                });
                            }
                        }
                    }
                    DiagnosticView::Summary { view, current } => {
                        summary_text(ui, view);
                        if !current {
                            ui.label("The connection changed. Open a fresh summary to consult the setup assistant.");
                        }
                        ask = ui.add_enabled(*current && ctx.connected() && ctx.has(Capability::SetupAssistant), egui::Button::new("Ask setup assistant with this summary…")).clicked();
                        report = report_controls(ui, view, *current && ctx.connected() && ctx.has(Capability::Commands) && ctx.has(Capability::Queries));
                    }
                }
            });
            close = ui.button("Close").clicked();
        });
        if close || modal.should_close() {
            self.diagnostic_view = DiagnosticView::Closed;
        } else if let Some(selection) = choose {
            self.diagnostic_view =
                DiagnosticView::Queued(DiagnosticsQuery::GetSetupSummary(GetSetupSummary {
                    selection: Some(selection),
                }));
        } else if let Some(intent) = report {
            ctx.setup_report(intent);
        } else if ask {
            self.open_setup();
            self.setup.with_diagnostics = true;
        }
    }
}

fn report_controls(
    ui: &mut egui::Ui,
    view: &SetupSummaryView,
    enabled: bool,
) -> Option<SetupReport> {
    let Some(settings) = &view.issue_reporting else {
        ui.label("GitHub reporting settings are unavailable. Check Config file.");
        return None;
    };
    if settings.mode == ReportingMode::Disabled {
        ui.label(SETUP_DISABLED);
        return None;
    }
    ui.label(format!(
        "Destination: {}. Nothing is sent until you confirm the exact report.",
        settings.repository
    ));
    if settings.mode == ReportingMode::Auto {
        ui.label("Your settings allow automatic reports, but a setup report is always shown for confirmation first.");
    }
    ui.add_enabled(enabled, egui::Button::new("Review GitHub report…"))
        .clicked()
        .then(|| SetupReport {
            summary_ref: view.summary_ref.clone(),
            expected_settings: settings.settings_digest.clone(),
        })
}

pub(super) fn summary_text(ui: &mut egui::Ui, view: &SetupSummaryView) {
    ui.label(view.text.as_str());
    if ui.button("Copy summary").clicked() {
        ui.ctx().copy_text(view.text.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::features::{
        FeatureReply, FeatureRequest,
        execution::tests::{answer, asked, screen_with_capabilities},
    };
    use egui_kittest::kittest::{NodeT, Queryable};
    use workbench_protocol::{
        ids::{OperationId, ProjectId, RunId, ThreadId},
        namespaces::diagnostics::{SetupFailureCandidate, SetupFailureClass},
    };

    fn sample() -> SetupSummaryView {
        SetupSummaryView { summary_ref: OperationId::new("summary-1").unwrap(), issue_reporting: None, text: "Settings read: Loaded\nSettings application: Not yet applied\nSelected failure: Timeout\nTime (UTC): 2023-11-14T22:13:20Z".into() }
    }

    fn copy(
        screen: &mut egui_kittest::Harness<
            '_,
            crate::core_client::features::execution::tests::Screen,
        >,
        expected: &SetupSummaryView,
    ) {
        screen.get_by_label("Copy summary").click_accesskit();
        screen.step();
        assert!(
            screen.output().platform_output.commands.iter().any(
                |c| matches!(c, egui::OutputCommand::CopyText(text) if text == &expected.text)
            )
        );
    }

    #[test]
    fn setup_diagnostics_without_a_project_or_model_can_be_copied_and_does_not_requery() {
        let mut feature = SettingsFeature::default();
        feature.diagnose_setup(None);
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[Capability::Commands, Capability::Queries],
        );
        screen.state_mut().selection.project = None;
        let sent = asked(&mut screen);
        let tag = sent
            .iter()
            .find(|a| {
                matches!(
                    &a.request,
                    FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(
                        GetSetupSummary { selection: None }
                    )))
                )
            })
            .unwrap()
            .tag;
        let view = sample();
        answer(
            &mut screen,
            tag,
            FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(
                view.clone(),
            )))),
        );
        screen.get_by_label(&view.text);
        crate::core_client::features::execution::tests::capture(&mut screen, "setup-diagnostics");
        crate::theme::widgets::assert_standard_modal(screen.output(), screen.ctx.content_rect());
        assert!(
            screen
                .get_by_label("Ask setup assistant with this summary…")
                .accesskit_node()
                .is_disabled()
        );
        copy(&mut screen, &view);
        assert!(asked(&mut screen).is_empty());
        screen.state_mut().feature.reset();
        assert!(asked(&mut screen).iter().all(|a| !matches!(
            &a.request,
            FeatureRequest::Query(Query::Diagnostics(_)) | FeatureRequest::Command(_)
        )));
        copy(&mut screen, &view);
    }

    #[test]
    fn setup_diagnostics_selects_exactly_one_failure_and_keeps_summary_when_setup_is_rejected() {
        let mut feature = SettingsFeature::default();
        let scope = SetupFailureScope {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            run: RunId::new("run").unwrap(),
        };
        feature.diagnose_setup(Some(scope.clone()));
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            Some("t1"),
            &[
                Capability::Commands,
                Capability::Queries,
                Capability::SetupAssistant,
            ],
        );
        let sent = asked(&mut screen);
        let settings_tag = sent
            .iter()
            .find(|action| {
                matches!(
                    action.request,
                    FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
                )
            })
            .unwrap()
            .tag;
        answer(&mut screen, settings_tag, snapshot('a', 'a'));
        let tag = sent.iter().find(|a| matches!(&a.request, FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::ListSetupFailures(asked))) if asked == &scope)).unwrap().tag;
        let list_ref = OperationId::new("host-list").unwrap();
        let failure_ref = OperationId::new("host-row").unwrap();
        answer(
            &mut screen,
            tag,
            FeatureReply::Query(Ok(QueryReply::Diagnostics(
                DiagnosticsReply::SetupFailures(SetupFailureList {
                    list_ref: list_ref.clone(),
                    candidates: vec![SetupFailureCandidate {
                        failure_ref: failure_ref.clone(),
                        class: SetupFailureClass::Timeout,
                        at_utc: Some("2023-11-14T22:13:20Z".into()),
                    }],
                }),
            ))),
        );
        screen.get_by_label("Use this failure").click();
        let sent = asked(&mut screen);
        assert_eq!(sent.len(), 1);
        let FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(request))) =
            &sent[0].request
        else {
            panic!("expected selected summary query");
        };
        assert_eq!(
            request.selection.as_ref().unwrap(),
            &SetupFailureSelection {
                scope,
                list_ref,
                failure_ref
            }
        );
        let view = sample();
        answer(
            &mut screen,
            sent[0].tag,
            FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(
                view.clone(),
            )))),
        );
        copy(&mut screen, &view);
        screen
            .get_by_label("Ask setup assistant with this summary…")
            .click_accesskit();
        use crate::core_client::features::settings::tests::{
            feature_view, provider, revision, snapshot,
        };
        use workbench_protocol::{
            commands::{Command, CommandReply, CommandResult},
            conversation::{ConversationCommand, ConversationQuery, ConversationReply},
            namespaces::{
                auth::{
                    AuthCommand, AuthOperationKind, AuthOperationView, AuthQuery, AuthReply,
                    AuthResult, AuthStatus, CredentialFingerprint, CredentialSlot, CredentialState,
                },
                settings::SettingsQuery,
            },
            operation::{OperationState, OperationView},
            wire::Revision,
        };
        let model = provider("local");
        let status = FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::Status(AuthStatus {
            revision: Revision(1),
            slots: vec![CredentialSlot {
                profile: model.name,
                kind: model.kind,
                storage: model.credential,
                state: CredentialState::Present {
                    expires_at_unix: None,
                },
                login: None,
                fingerprint: Some(CredentialFingerprint(7)),
            }],
        }))));
        let answer_reads = |screen: &mut egui_kittest::Harness<
            '_,
            crate::core_client::features::execution::tests::Screen,
        >| {
            for action in asked(screen) {
                let reply = match action.request {
                    FeatureRequest::Query(Query::Settings(
                        SettingsQuery::GetSettingsSnapshot {},
                    )) => snapshot('a', 'a'),
                    FeatureRequest::Query(Query::Settings(
                        SettingsQuery::GetFeatureSettings {},
                    )) => feature_view('a', true),
                    FeatureRequest::Query(Query::Conversation(
                        ConversationQuery::GetSetupAvailability {},
                    )) => FeatureReply::Query(Ok(QueryReply::Conversation(
                        ConversationReply::SetupAvailability {
                            started_without_providers: false,
                        },
                    ))),
                    FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) => {
                        status.clone()
                    }
                    other => {
                        panic!("unexpected request while showing the local summary: {other:?}")
                    }
                };
                answer(screen, action.tag, reply);
            }
        };
        answer_reads(&mut screen);
        assert!(
            screen
                .get_by_label("Start setup with this summary")
                .accesskit_node()
                .is_disabled()
        );
        // A credential check is separately explicit; opening or copying the
        // summary and opening the picker did not trigger one.
        screen.get_by_label("Refresh credentials").click_accesskit();
        let mut refresh = None;
        for action in asked(&mut screen) {
            match action.request {
                FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(cmd))) => {
                    assert!(refresh.replace((action.tag, cmd.operation_id)).is_none());
                }
                FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) => {
                    answer(&mut screen, action.tag, status.clone());
                }
                other => panic!("unexpected request from the credential check: {other:?}"),
            }
        }
        let (tag, refresh_id) = refresh.expect("explicit credential check");
        answer(
            &mut screen,
            tag,
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Auth(
                AuthResult::Operation(AuthOperationView {
                    operation: OperationView {
                        operation_id: refresh_id,
                        state: OperationState::Ready,
                        revision: Revision(1),
                        result: None,
                    },
                    kind: AuthOperationKind::RefreshStatus,
                    profile: None,
                    message: None,
                }),
            )))),
        );
        answer_reads(&mut screen);
        for reason in ["Provider rejected the request", "Provider timed out"] {
            screen
                .get_by_label("Start setup with this summary")
                .click_accesskit();
            let sent = asked(&mut screen);
            assert_eq!(sent.len(), 1);
            let FeatureRequest::Command(Command::Conversation(ConversationCommand::StartSetup(
                cmd,
            ))) = &sent[0].request
            else {
                panic!(
                    "expected explicit setup consultation, got {:?}",
                    sent[0].request
                );
            };
            assert_eq!(cmd.summary_ref.as_ref(), Some(&view.summary_ref));
            assert_eq!(cmd.expected_revision, revision('a'));
            answer(
                &mut screen,
                sent[0].tag,
                FeatureReply::Command(Err(FeatureError::new(reason))),
            );
            copy(&mut screen, &view);
            assert!(asked(&mut screen).is_empty());
        }
        // The local overlay reappears when leaving the model picker, with the same bytes.
        screen
            .state_mut()
            .feature
            .as_settings_mut()
            .unwrap()
            .close_modal();
        screen.run_steps(2);
        copy(&mut screen, &view);
    }

    fn open_summary(
        issue_reporting: Option<
            workbench_protocol::namespaces::improvement::submission::IssueReporting,
        >,
    ) -> egui_kittest::Harness<'static, crate::core_client::features::execution::tests::Screen>
    {
        let mut feature = SettingsFeature::default();
        feature.diagnose_setup(None);
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[Capability::Commands, Capability::Queries],
        );
        let sent = asked(&mut screen);
        let tag = sent
            .iter()
            .find(|a| matches!(&a.request, FeatureRequest::Query(Query::Diagnostics(_))))
            .unwrap()
            .tag;
        let view = SetupSummaryView {
            issue_reporting,
            ..sample()
        };
        answer(
            &mut screen,
            tag,
            FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(
                view,
            )))),
        );
        screen
    }

    fn reporting(
        mode: ReportingMode,
    ) -> Option<workbench_protocol::namespaces::improvement::submission::IssueReporting> {
        Some(
            workbench_protocol::namespaces::improvement::submission::IssueReporting {
                mode,
                repository: "github.com/owner/repo".into(),
                settings_digest: "c".repeat(64),
            },
        )
    }

    #[test]
    fn a_click_on_review_asks_for_one_report_and_viewing_or_copying_never_does() {
        for mode in [ReportingMode::Confirm, ReportingMode::Auto] {
            let mut screen = open_summary(reporting(mode));
            screen.get_by_label("Destination: github.com/owner/repo. Nothing is sent until you confirm the exact report.");
            assert_eq!(
                screen
                    .query_by_label("Your settings allow automatic reports, but a setup report is always shown for confirmation first.")
                    .is_some(),
                mode == ReportingMode::Auto
            );
            copy(&mut screen, &sample());
            screen.run_steps(3);
            assert!(screen.state().frame.setup_reports.is_empty());
            assert!(asked(&mut screen).is_empty());
            screen.get_by_label("Review GitHub report…").click();
            screen.run_steps(2);
            let asked_for = std::mem::take(&mut screen.state_mut().frame.setup_reports);
            assert_eq!(
                asked_for,
                vec![SetupReport {
                    summary_ref: OperationId::new("summary-1").unwrap(),
                    expected_settings: "c".repeat(64),
                }]
            );
            assert!(
                asked(&mut screen).is_empty(),
                "the improvement feature sends, not Settings"
            );
        }
    }

    #[test]
    fn review_is_absent_when_reporting_is_disabled_unreadable_or_the_connection_changed() {
        let screen = open_summary(reporting(ReportingMode::Disabled));
        screen.get_by_label(SETUP_DISABLED);
        assert!(screen.query_by_label("Review GitHub report…").is_none());
        let screen = open_summary(None);
        screen.get_by_label("GitHub reporting settings are unavailable. Check Config file.");
        assert!(screen.query_by_label("Review GitHub report…").is_none());
        let mut screen = open_summary(reporting(ReportingMode::Confirm));
        screen.state_mut().feature.reset();
        screen.run_steps(2);
        assert!(
            screen
                .get_by_label("Review GitHub report…")
                .accesskit_node()
                .is_disabled()
        );
    }
}
