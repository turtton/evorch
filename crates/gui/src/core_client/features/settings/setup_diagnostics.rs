//! Local-only setup summary and failure picker. An explicit query is queued by a click, never by
//! rendering, reconnecting or changing the active project. The summary is read when the Settings
//! assistant is opened (or a failure is chosen) and drawn at the top of the assistant; reading,
//! showing and copying it need neither the `SetupAssistant` capability nor a model.
use workbench_protocol::{
    handshake::Capability,
    namespaces::diagnostics::{
        DiagnosticsQuery, DiagnosticsReply, GetSetupSummary, SetupFailureList, SetupFailureScope,
        SetupFailureSelection, SetupSummaryView,
    },
    queries::{Query, QueryReply},
};

use super::{FeatureContext, Pending, SettingsFeature, SettingsTab};
use crate::core_client::features::improvement::ReportIntent;
use crate::core_client::features::{FeatureError, Selection};
use crate::theme::text::muted;
use crate::theme::{tokens::palette, widgets::surface_frame};

#[derive(Default)]
pub(super) enum DiagnosticView {
    #[default]
    Closed,
    Queued(DiagnosticsQuery),
    Waiting {
        tag: u64,
        scope: Option<SetupFailureScope>,
        /// The summary was asked for a chosen failure: its answer opens the assistant.
        from_failure: bool,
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

    fn reading(&self) -> bool {
        matches!(self, Self::Queued(_) | Self::Waiting { .. })
    }
}

fn matches(scope: &SetupFailureScope, selection: &Selection) -> bool {
    selection.project.as_ref() == Some(&scope.project)
        && selection.thread.as_ref() == Some(&scope.thread)
}

impl SettingsFeature {
    /// Opens the assistant's panel and reads the setup summary once for it.
    pub(super) fn show_setup(&mut self) {
        self.setup.open = true;
        self.setup.from_failure = false;
        self.setup.picker = false;
        self.diagnostic_view =
            DiagnosticView::Queued(DiagnosticsQuery::GetSetupSummary(GetSetupSummary {
                selection: None,
            }));
    }

    /// The summary an assistant started now would carry: only one read on this connection.
    pub(super) fn attachable_summary(&self) -> Option<workbench_protocol::ids::OperationId> {
        match &self.diagnostic_view {
            DiagnosticView::Summary {
                view,
                current: true,
            } => Some(view.summary_ref.clone()),
            _ => None,
        }
    }

    pub(super) fn summary_reading(&self) -> bool {
        self.diagnostic_view.reading()
    }

    pub(in crate::core_client) fn choose_setup_failure(&mut self, scope: SetupFailureScope) {
        self.setup.picker = true;
        self.diagnostic_view = DiagnosticView::Queued(DiagnosticsQuery::ListSetupFailures(scope));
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
        let from_failure = matches!(
            &query,
            DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection: Some(_) })
        );
        self.diagnostic_view = DiagnosticView::Waiting {
            tag,
            scope: scope.filter(|_| matches!(query, DiagnosticsQuery::ListSetupFailures(_))),
            from_failure,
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
            from_failure,
        } = &mut self.diagnostic_view
        else {
            return;
        };
        if tag != *expected {
            return;
        }
        let from_failure = *from_failure;
        self.diagnostic_view = match (scope.take(), result) {
            (Some(scope), Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupFailures(list)))) => {
                DiagnosticView::Pick { scope, list }
            }
            (None, Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(view)))) => {
                if from_failure {
                    self.setup.picker = false;
                    self.open_modal(SettingsTab::Providers);
                    self.setup.open = true;
                    self.setup.from_failure = true;
                }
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

    /// The "Setup summary" section at the top of the assistant. It is drawn whether or not this
    /// core can start the assistant.
    pub(super) fn setup_summary_section(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
    ) {
        let mut report = None;
        egui::CollapsingHeader::new("Setup summary")
            .id_salt("setup-summary")
            .default_open(self.setup.from_failure)
            .show(ui, |ui| match &self.diagnostic_view {
                DiagnosticView::Queued(_) | DiagnosticView::Waiting { .. } => {
                    ui.label(muted("Reading the setup summary…"));
                }
                DiagnosticView::Unavailable(message) => {
                    ui.label(message);
                }
                DiagnosticView::Summary { view, current } => {
                    summary_text(ui, view);
                    if !current {
                        ui.label("The connection changed, so this summary is not attached.");
                    }
                    if report_controls(
                        ui,
                        *current && ctx.connected() && ctx.has(Capability::Commands),
                    ) {
                        report = Some(ReportIntent {
                            summary: Some(view.clone()),
                        });
                    }
                }
                DiagnosticView::Closed | DiagnosticView::Pick { .. } => {}
            });
        if let Some(intent) = report {
            ctx.report_problem(intent);
        }
    }

    /// The failure picker and what is shown while it reads. The summary itself is drawn in the
    /// assistant, so nothing is drawn here once the assistant is open.
    pub(super) fn render_setup_diagnostics(
        &mut self,
        egui: &egui::Context,
        ctx: &mut FeatureContext<'_>,
    ) {
        if matches!(
            self.diagnostic_view,
            DiagnosticView::Closed | DiagnosticView::Summary { .. }
        ) || !self.setup.picker
            || self.setup.open
        {
            return;
        }
        let mut choose = None;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("setup-diagnostics"))
            .backdrop_color(palette().OVERLAY)
            .frame(surface_frame(palette().SURFACE_RAISED))
            .show(egui, |ui| {
            ui.set_max_width(640.0);
            ui.heading("Choose a failure");
            if !ctx.connected() {
                ui.label("Disconnected from the core. Reconnect to open a fresh summary.");
            }
            egui::ScrollArea::vertical().max_height(460.0).show(ui, |ui| {
                match &self.diagnostic_view {
                    DiagnosticView::Closed | DiagnosticView::Summary { .. } => (),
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
                }
            });
            close = ui.button("Close").clicked();
        });
        if close || modal.should_close() {
            self.setup.picker = false;
            self.diagnostic_view = DiagnosticView::Closed;
        } else if let Some(selection) = choose {
            self.diagnostic_view =
                DiagnosticView::Queued(DiagnosticsQuery::GetSetupSummary(GetSetupSummary {
                    selection: Some(selection),
                }));
        }
    }
}

/// Opens the report form with this summary attached. The form shows where the report goes and
/// which account sends it; nothing is sent from here.
fn report_controls(ui: &mut egui::Ui, enabled: bool) -> bool {
    ui.add_enabled(enabled, egui::Button::new("Report a problem…"))
        .on_hover_text(
            "Opens a report with this summary attached. You review it before anything is sent.",
        )
        .clicked()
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
        commands::Command,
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

    type TestScreen =
        egui_kittest::Harness<'static, crate::core_client::features::execution::tests::Screen>;

    /// Saves the frame to `EVORCH_CORE_CLIENT_CAPTURE` for a person to look at, when it is set.
    fn capture_themed(screen: &mut TestScreen, name: &str) {
        if std::env::var_os("EVORCH_CORE_CLIENT_CAPTURE").is_none() {
            return;
        }
        screen.set_size(egui::vec2(1100.0, 900.0));
        crate::theme::install(&screen.ctx);
        screen.run_steps(4);
        crate::core_client::features::execution::tests::capture(screen, name);
    }

    fn expand_summary(screen: &mut TestScreen) {
        screen.get_by_label("Setup summary").click();
        screen.run_steps(2);
    }

    fn summary_queries(sent: &[crate::core_client::features::FeatureAction]) -> Vec<u64> {
        sent.iter()
            .filter(|a| {
                matches!(
                    &a.request,
                    FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(
                        GetSetupSummary { selection: None }
                    )))
                )
            })
            .map(|a| a.tag)
            .collect()
    }

    #[test]
    fn the_assistant_reads_the_summary_once_and_shows_and_copies_it_without_a_project_a_model_or_the_capability()
     {
        let mut feature = SettingsFeature::file_read();
        feature.open_setup();
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[Capability::Commands, Capability::Queries],
        );
        screen.state_mut().selection.project = None;
        let sent = asked(&mut screen);
        let tags = summary_queries(&sent);
        assert_eq!(tags.len(), 1, "opening the assistant reads one summary");
        let tag = tags[0];
        let view = sample();
        answer(
            &mut screen,
            tag,
            FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(
                view.clone(),
            )))),
        );
        expand_summary(&mut screen);
        screen.get_by_label(&view.text);
        screen.get_by_label(
            "This core can't start the Settings assistant: its support workspace is unavailable. The setup summary still works.",
        );
        assert!(screen.query_by_label("Start with this model").is_none());
        capture_themed(&mut screen, "settings-assistant-no-workspace");
        copy(&mut screen, &view);
        for action in asked(&mut screen) {
            assert!(
                !matches!(
                    &action.request,
                    FeatureRequest::Query(Query::Conversation(_))
                        | FeatureRequest::Command(Command::Conversation(_))
                ),
                "without the capability no assistant request is made: {:?}",
                action.request
            );
        }
        screen.state_mut().feature.reset();
        assert!(asked(&mut screen).iter().all(|a| !matches!(
            &a.request,
            FeatureRequest::Query(Query::Diagnostics(_)) | FeatureRequest::Command(_)
        )));
        copy(&mut screen, &view);
    }

    #[test]
    fn a_chosen_failure_opens_the_assistant_with_its_summary_and_keeps_it_when_starting_is_rejected()
     {
        let mut feature = SettingsFeature::file_read();
        let scope = SetupFailureScope {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            run: RunId::new("run").unwrap(),
        };
        feature.choose_setup_failure(scope.clone());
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
        // The answer opens the assistant on that summary; nothing else was asked for it.
        screen.get_by_label_contains("Selected failure: Timeout");
        copy(&mut screen, &view);
        drive_to_rejected_starts(&mut screen, &view);
        // Closing the assistant closes the summary with it; no picker comes back.
        screen
            .state_mut()
            .feature
            .as_settings_mut()
            .unwrap()
            .close_modal();
        screen.run_steps(2);
        assert!(screen.query_by_label("Copy summary").is_none());
        assert!(screen.query_by_label("Choose a failure").is_none());
    }

    use crate::core_client::features::settings::tests::{
        feature_view, provider, revision, snapshot,
    };
    use workbench_protocol::{
        commands::{CommandReply, CommandResult},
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

    use workbench_protocol::namespaces::auth::{LoginMethod, SdkSlotSource, SdkSlotView};
    use workbench_protocol::namespaces::settings::{ProviderKind, SettingsReply, SettingsSnapshot};

    /// What the credential status and the settings of a test say of the providers.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Providers {
        /// One provider, `local`, with a stored credential.
        Plain,
        /// `local` is a managed Agent SDK provider that is not signed in.
        LocalSignedOut,
        /// `local` is an Agent SDK provider set up in the config file.
        LocalInConfigFile,
        /// `local` with a stored credential, and `claude`, a managed provider not signed in.
        WithClaudeSignedOut,
    }

    thread_local! {
        static PROVIDERS: std::cell::Cell<Providers> = const { std::cell::Cell::new(Providers::Plain) };
    }

    fn providers_are(providers: Providers) {
        PROVIDERS.with(|cell| cell.set(providers));
    }

    fn claude() -> workbench_protocol::namespaces::settings::ProviderView {
        workbench_protocol::namespaces::settings::ProviderView {
            kind: ProviderKind::AnthropicSubscription,
            ..provider("claude")
        }
    }

    fn settings_snapshot() -> FeatureReply {
        if PROVIDERS.with(std::cell::Cell::get) != Providers::WithClaudeSignedOut {
            return snapshot('a', 'a');
        }
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
            SettingsSnapshot {
                include_notices: Vec::new(),
                resident_sessions: None,
                revision: revision('a'),
                applied_revision: Some(revision('a')),
                apply_failure: None,
                document: "version = 3\n".into(),
                providers: vec![provider("local"), claude()],
                problem: None,
                provider_templates:
                    crate::core_client::features::settings::tests::provider_templates(),
            },
        )))))
    }

    fn credential_status() -> FeatureReply {
        let mode = PROVIDERS.with(std::cell::Cell::get);
        let model = provider("local");
        let local = CredentialSlot {
            sdk: match mode {
                Providers::LocalSignedOut => Some(SdkSlotView {
                    source: SdkSlotSource::Managed,
                    problem: None,
                }),
                Providers::LocalInConfigFile => Some(SdkSlotView {
                    source: SdkSlotSource::ConfigFile,
                    problem: None,
                }),
                Providers::Plain | Providers::WithClaudeSignedOut => None,
            },
            profile: model.name,
            kind: model.kind,
            storage: model.credential,
            state: match mode {
                Providers::LocalSignedOut => CredentialState::Missing,
                Providers::LocalInConfigFile => CredentialState::Unknown,
                Providers::Plain | Providers::WithClaudeSignedOut => CredentialState::Present {
                    expires_at_unix: None,
                },
            },
            login: (mode == Providers::LocalSignedOut).then_some(LoginMethod::ClaudeAgentSdk),
            fingerprint: Some(CredentialFingerprint(7)),
        };
        let mut slots = vec![local];
        if mode == Providers::WithClaudeSignedOut {
            let claude = claude();
            slots.push(CredentialSlot {
                sdk: Some(SdkSlotView {
                    source: SdkSlotSource::Managed,
                    problem: None,
                }),
                profile: claude.name,
                kind: claude.kind,
                storage: claude.credential,
                state: CredentialState::Missing,
                login: Some(LoginMethod::ClaudeAgentSdk),
                fingerprint: None,
            });
        }
        FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::Status(AuthStatus {
            revision: Revision(1),
            slots,
        }))))
    }

    /// Answers what an open assistant reads: the summary, the settings, the availability and the
    /// credential status. Anything else is a failure of the test.
    fn answer_reads(
        screen: &mut TestScreen,
        sent: Vec<crate::core_client::features::FeatureAction>,
        view: &SetupSummaryView,
    ) {
        for action in sent {
            let reply = match action.request {
                FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(_))) => {
                    FeatureReply::Query(Ok(QueryReply::Diagnostics(
                        DiagnosticsReply::SetupSummary(view.clone()),
                    )))
                }
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})) => {
                    settings_snapshot()
                }
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {})) => {
                    feature_view('a', true)
                }
                FeatureRequest::Query(Query::Conversation(
                    ConversationQuery::GetSetupAvailability {},
                )) => FeatureReply::Query(Ok(QueryReply::Conversation(
                    ConversationReply::SetupAvailability {
                        started_without_providers: false,
                    },
                ))),
                FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) => {
                    credential_status()
                }
                FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(cmd))) => {
                    refresh_done(cmd.operation_id)
                }
                other => panic!("unexpected request while showing the local summary: {other:?}"),
            };
            answer(screen, action.tag, reply);
        }
    }

    fn refresh_done(operation_id: OperationId) -> FeatureReply {
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Auth(
            AuthResult::Operation(AuthOperationView {
                operation: OperationView {
                    operation_id,
                    state: OperationState::Ready,
                    revision: Revision(1),
                    result: None,
                },
                kind: AuthOperationKind::RefreshStatus,
                profile: None,
                message: None,
            }),
        ))))
    }

    /// Answers reads until the screen asks for nothing more.
    fn settle(screen: &mut TestScreen, view: &SetupSummaryView) {
        loop {
            screen.run_steps(2);
            let sent = asked(screen);
            if sent.is_empty() {
                return;
            }
            answer_reads(screen, sent, view);
        }
    }

    /// Checks the credential of the one provider by an explicit click, as the assistant needs.
    fn verify_credentials(screen: &mut TestScreen, view: &SetupSummaryView) {
        screen.get_by_label("Refresh credentials").click_accesskit();
        let mut refresh = None;
        for action in asked(screen) {
            match action.request {
                FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(cmd))) => {
                    assert!(refresh.replace((action.tag, cmd.operation_id)).is_none());
                }
                FeatureRequest::Query(Query::Auth(AuthQuery::GetCredentialStatus {})) => {
                    answer(screen, action.tag, credential_status());
                }
                other => panic!("unexpected request from the credential check: {other:?}"),
            }
        }
        let (tag, refresh_id) = refresh.expect("explicit credential check");
        answer(
            screen,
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
        let sent = asked(screen);
        answer_reads(screen, sent, view);
    }

    /// Clicks Start and returns the command it sent.
    fn click_start(screen: &mut TestScreen) -> (u64, workbench_protocol::conversation::StartSetup) {
        screen
            .get_by_label("Start with this model")
            .click_accesskit();
        let sent = asked(screen);
        assert_eq!(sent.len(), 1);
        let FeatureRequest::Command(Command::Conversation(ConversationCommand::StartSetup(cmd))) =
            &sent[0].request
        else {
            panic!(
                "expected explicit setup consultation, got {:?}",
                sent[0].request
            );
        };
        assert_eq!(cmd.expected_revision, revision('a'));
        (sent[0].tag, cmd.clone())
    }

    fn drive_to_rejected_starts(screen: &mut TestScreen, view: &SetupSummaryView) {
        let sent = asked(screen);
        answer_reads(screen, sent, view);
        capture_themed(screen, "settings-assistant-failure");
        assert!(
            screen
                .get_by_label("Start with this model")
                .accesskit_node()
                .is_disabled()
        );
        // A credential check is separately explicit; opening or copying the
        // summary and opening the picker did not trigger one.
        verify_credentials(screen, view);
        for reason in ["Provider rejected the request", "Provider timed out"] {
            let (tag, cmd) = click_start(screen);
            assert_eq!(cmd.summary_ref.as_ref(), Some(&view.summary_ref));
            answer(
                screen,
                tag,
                FeatureReply::Command(Err(FeatureError::new(reason))),
            );
            copy(screen, view);
            assert!(asked(screen).is_empty());
        }
    }

    // Given: the Settings assistant over a Claude provider that is not signed in
    // When: the assistant is opened and Sign in is pressed
    // Then: no error is shown; it says to sign in, Start waits, and Sign in takes the person to
    //       Providers with that provider selected, sending nothing
    #[test]
    fn a_provider_that_is_not_signed_in_offers_sign_in_in_the_assistant() {
        providers_are(Providers::LocalSignedOut);
        let mut feature = SettingsFeature::file_read();
        feature.open_setup();
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[
                Capability::Commands,
                Capability::Queries,
                Capability::SetupAssistant,
            ],
        );
        let view = sample();
        let sent = asked(&mut screen);
        answer_reads(&mut screen, sent, &view);
        settle(&mut screen, &view);
        screen.get_by_label("Sign in to local to start the Settings assistant");
        capture_themed(&mut screen, "settings-assistant-sign-in");
        assert!(
            screen
                .get_by_label("Start with this model")
                .accesskit_node()
                .is_disabled()
        );
        screen
            .get_by_label("Sign in to start the Settings assistant")
            .click_accesskit();
        screen.run_steps(2);
        let feature = screen.state_mut().feature.as_settings_mut().unwrap();
        assert_eq!(
            feature.modal_tab(),
            Some(crate::panes::settings::SettingsTab::Providers)
        );
        assert!(asked(&mut screen).iter().all(|a| !matches!(
            &a.request,
            FeatureRequest::Command(
                Command::Conversation(_) | Command::Auth(AuthCommand::StartLogin(_))
            )
        )));
    }

    // Given: the Settings assistant offering a signed-out Claude provider while the form of
    //        another provider is open
    // When: Sign in is pressed
    // Then: the card of the provider the assistant named is open (the same switch as the list
    //       makes); with unsaved edits in the open form nothing is dropped and it says why
    #[test]
    fn sign_in_in_the_assistant_opens_the_card_of_the_provider_it_names() {
        for dirty in [false, true] {
            providers_are(Providers::WithClaudeSignedOut);
            let (mut screen, view) = open_assistant();
            settle(&mut screen, &view);
            let feature = screen.state_mut().feature.as_settings_mut().unwrap();
            assert_eq!(feature.selected.as_deref(), Some("local"));
            feature.setup.chosen = Some(("claude".into(), "m".into()));
            if dirty {
                feature.form.as_mut().unwrap().name.push('x');
            }
            screen.run_steps(2);
            screen.get_by_label("Sign in to claude to start the Settings assistant");
            screen
                .get_by_label("Sign in to start the Settings assistant")
                .click_accesskit();
            screen.run_steps(4);
            let feature = screen.state_mut().feature.as_settings_mut().unwrap();
            if dirty {
                assert_eq!(feature.form.as_ref().unwrap().name, "localx");
                assert!(feature.setup.open, "the assistant stays where it is");
                assert!(feature.status.contains("Save or discard"));
                assert!(screen.query_by_label("Sign in to Claude").is_none());
            } else {
                assert_eq!(feature.selected.as_deref(), Some("claude"));
                assert!(!feature.setup.open);
                screen.get_by_label("Sign in to Claude");
            }
        }
    }

    // Given: the Settings assistant over a provider set up in the config file (sdk_live)
    // When: the core has read its slot
    // Then: Start is available and sends the start; the host judges whether it can run
    #[test]
    fn a_config_file_provider_can_start_the_assistant_without_a_keychain() {
        providers_are(Providers::LocalInConfigFile);
        let (mut screen, view) = open_assistant();
        settle(&mut screen, &view);
        assert!(
            !screen
                .get_by_label("Start with this model")
                .accesskit_node()
                .is_disabled()
        );
        let (_, cmd) = click_start(&mut screen);
        assert_eq!(cmd.provider, "local");
    }

    /// The assistant open over the providers `providers_are` names, with its first reads answered.
    fn open_assistant() -> (TestScreen, SetupSummaryView) {
        let mut feature = SettingsFeature::file_read();
        feature.open_setup();
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[
                Capability::Commands,
                Capability::Queries,
                Capability::SetupAssistant,
            ],
        );
        let view = sample();
        let sent = asked(&mut screen);
        answer_reads(&mut screen, sent, &view);
        (screen, view)
    }

    #[test]
    fn start_with_this_model_always_attaches_the_summary_that_is_shown() {
        let mut feature = SettingsFeature::file_read();
        feature.open_setup();
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[
                Capability::Commands,
                Capability::Queries,
                Capability::SetupAssistant,
            ],
        );
        let view = sample();
        let sent = asked(&mut screen);
        assert_eq!(summary_queries(&sent).len(), 1);
        answer_reads(&mut screen, sent, &view);
        // Not a failure: the credential check runs by itself, and the one button starts with
        // what is shown.
        settle(&mut screen, &view);
        expand_summary(&mut screen);
        capture_themed(&mut screen, "settings-assistant");
        let (_, cmd) = click_start(&mut screen);
        assert_eq!(cmd.summary_ref.as_ref(), Some(&view.summary_ref));
    }

    #[test]
    fn a_summary_that_is_gone_after_a_reconnect_is_not_attached_and_start_still_works() {
        let mut feature = SettingsFeature::file_read();
        feature.open_setup();
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[
                Capability::Commands,
                Capability::Queries,
                Capability::SetupAssistant,
            ],
        );
        let view = sample();
        let sent = asked(&mut screen);
        answer_reads(&mut screen, sent, &view);
        settle(&mut screen, &view);
        screen.state_mut().feature.reset();
        // Reading again after the reconnect asks for no new summary.
        loop {
            screen.run_steps(2);
            let sent = asked(&mut screen);
            if sent.is_empty() {
                break;
            }
            assert!(summary_queries(&sent).is_empty());
            answer_reads(&mut screen, sent, &view);
        }
        let (_, cmd) = click_start(&mut screen);
        assert_eq!(cmd.summary_ref, None);
    }

    #[test]
    fn with_a_provider_but_no_chat_model_the_summary_still_shows_and_copies() {
        let mut feature = SettingsFeature::file_read();
        feature.open_setup();
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[
                Capability::Commands,
                Capability::Queries,
                Capability::SetupAssistant,
            ],
        );
        let view = sample();
        for action in asked(&mut screen) {
            let reply = match action.request {
                FeatureRequest::Query(Query::Diagnostics(_)) => FeatureReply::Query(Ok(
                    QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(view.clone())),
                )),
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {})) => {
                    let FeatureReply::Query(Ok(QueryReply::Settings(
                        workbench_protocol::namespaces::settings::SettingsReply::Settings(mut s),
                    ))) = snapshot('a', 'a')
                    else {
                        unreachable!()
                    };
                    s.providers[0].models[0].enabled = false;
                    FeatureReply::Query(Ok(QueryReply::Settings(
                        workbench_protocol::namespaces::settings::SettingsReply::Settings(s),
                    )))
                }
                _ => continue,
            };
            answer(&mut screen, action.tag, reply);
        }
        screen.run_steps(2);
        screen.get_by_label("Enable a chat model to start the Settings assistant.");
        expand_summary(&mut screen);
        copy(&mut screen, &view);
    }

    fn open_summary(
        issue_reporting: Option<
            workbench_protocol::namespaces::improvement::submission::IssueReporting,
        >,
    ) -> egui_kittest::Harness<'static, crate::core_client::features::execution::tests::Screen>
    {
        let mut feature = SettingsFeature::file_read();
        feature.open_setup();
        let mut screen = screen_with_capabilities(
            Box::new(feature),
            None,
            &[
                Capability::Commands,
                Capability::Queries,
                Capability::SetupAssistant,
            ],
        );
        let sent = asked(&mut screen);
        let tag = summary_queries(&sent)[0];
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
        expand_summary(&mut screen);
        screen
    }

    #[test]
    fn a_click_on_report_a_problem_hands_the_shown_summary_to_the_form_and_viewing_never_does() {
        let mut screen = open_summary(None);
        copy(&mut screen, &sample());
        screen.run_steps(3);
        assert!(screen.state().frame.report_problem.is_empty());
        assert!(asked(&mut screen).is_empty());
        screen.get_by_label("Report a problem…").click();
        screen.run_steps(2);
        let asked_for = std::mem::take(&mut screen.state_mut().frame.report_problem);
        assert_eq!(
            asked_for,
            vec![ReportIntent {
                summary: Some(sample()),
            }],
            "the same summary, by reference and text"
        );
        assert!(
            asked(&mut screen).is_empty(),
            "the improvement feature reads and sends, not Settings"
        );
    }

    #[test]
    fn report_a_problem_needs_no_assistant_and_waits_for_the_connection_that_read_the_summary() {
        let mut screen = open_summary(None);
        screen.state_mut().feature.reset();
        screen.run_steps(2);
        assert!(
            screen
                .get_by_label("Report a problem…")
                .accesskit_node()
                .is_disabled()
        );
    }
}
