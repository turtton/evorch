//! Reports a person writes, the state of GitHub reporting around them, and the two switches that
//! turn collection and reporting on. Nothing here sends a report without the person pressing the
//! send button of the confirmation, which shows the destination and the account `gh` will use.
//!
//! What is read about reporting (the settings and whether `gh` is signed in) is read once per
//! cause: a connection, an event, or the person opening the form or pressing Check again. A frame
//! never reads. `gh` itself is only started when the read says `check_gh`.
use workbench_protocol::{
    commands::Command,
    handshake::Capability,
    ids::{OperationId, ProjectId},
    namespaces::{
        diagnostics::{DiagnosticsQuery, DiagnosticsReply, GetSetupSummary, SetupSummaryView},
        improvement::{
            ImprovementCommand, ImprovementQuery, ImprovementReply,
            submission::{
                GetIssueReporting, GetIssueSubmission, GhState, IssueReportingStatus,
                MAX_MANUAL_BODY_BYTES, MAX_MANUAL_TITLE_BYTES, PrepareManualIssue, REPORT_SCOPE_ID,
                ReportingMode, SubmissionState,
            },
        },
        settings::{
            FeatureSettingsPatch, FeatureSettingsView, SaveFeatureSettings, SettingsCommand,
            SettingsEvent, SettingsOperationView, SettingsQuery, SettingsReply, SettingsResult,
        },
    },
    operation::OperationState,
    queries::{Query, QueryReply},
};

use super::{Decision, FeatureReply, Request, Target, Tracked, confirmation};
use crate::core_client::features::{FeatureContext, settings::SettingsIntent};
use crate::theme::{
    tokens::palette,
    widgets::{primary_button, surface_frame},
};

use super::super::{ImprovementFeature, Pending, new_operation};

/// What the form was opened with: a summary to attach, or nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportIntent {
    pub summary: Option<SetupSummaryView>,
}

/// The mark at the right of the ⚙ menu entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReportMark {
    #[default]
    Help,
    Off,
    NoGh,
    OldGh,
    SignIn,
}

impl ReportMark {
    pub fn text(self) -> &'static str {
        match self {
            Self::Help => "Help",
            Self::Off => "Off",
            Self::NoGh => "No gh",
            Self::OldGh => "Old gh",
            Self::SignIn => "Sign in",
        }
    }

    /// Why a report cannot be made now, for the tooltip.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Help => None,
            Self::Off => Some("GitHub reporting is off in Config file."),
            Self::NoGh => Some("The GitHub CLI (gh) is not installed."),
            Self::OldGh => Some("The GitHub CLI (gh) is too old."),
            Self::SignIn => Some("gh is not signed in to github.com."),
        }
    }
}

/// Why a report cannot be sent yet, in the order the person can fix it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::core_client::features) enum Block {
    Off,
    NoSettings,
    Missing,
    Outdated,
    SignedOut,
    Unconfirmed,
}

enum BlockAction {
    None,
    TurnOn,
    CheckAgain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::core_client::features) enum SwitchKind {
    Collection { on: bool },
    Reporting,
}

pub(in crate::core_client::features) struct Switch {
    kind: SwitchKind,
    saving: Option<OperationId>,
    error: Option<String>,
}

pub(in crate::core_client::features) struct Form {
    title: String,
    body: String,
    include_environment: bool,
    attach_summary: bool,
    summary: Option<SetupSummaryView>,
    summary_reading: bool,
    pub(in crate::core_client::features) tracked: Option<Tracked>,
}

impl Form {
    fn new(summary: Option<SetupSummaryView>) -> Self {
        Self {
            title: String::new(),
            body: String::new(),
            include_environment: true,
            attach_summary: summary.is_some(),
            summary,
            summary_reading: false,
            tracked: None,
        }
    }
}

#[derive(Default)]
pub(in crate::core_client::features) struct Reporting {
    synced: bool,
    generation: u64,
    status: Option<IssueReportingStatus>,
    status_due: Option<bool>,
    status_flight: bool,
    features: Option<FeatureSettingsView>,
    pub(in crate::core_client::features) features_due: bool,
    features_flight: bool,
    pub(in crate::core_client::features) form: Option<Form>,
    intents: Vec<ReportIntent>,
    switch: Option<Switch>,
}

impl Reporting {
    pub(in crate::core_client::features) fn due(&mut self, check_gh: bool) {
        self.status_due = Some(self.status_due.unwrap_or(false) || check_gh);
    }

    pub(in crate::core_client::features) fn enqueue(&mut self, intent: ReportIntent) {
        self.intents.push(intent);
    }

    /// A new cut replaced what was read: it is read again, and answers still on their way are
    /// not taken for it.
    pub(in crate::core_client::features) fn reset(&mut self) {
        self.generation += 1;
        self.synced = false;
        self.status_flight = false;
        self.features_flight = false;
        self.drop_summary();
        if let Some(tracked) = self.form.as_mut().and_then(|form| form.tracked.as_mut()) {
            tracked.invalidate();
        }
    }

    pub(in crate::core_client::features) fn disconnected(&mut self) {
        self.reset();
        self.status = None;
        self.status_due = None;
        self.features = None;
        self.features_due = false;
        self.intents.clear();
    }

    fn drop_summary(&mut self) {
        if let Some(form) = &mut self.form {
            form.summary = None;
            form.attach_summary = false;
            form.summary_reading = false;
        }
    }

    pub(in crate::core_client::features) fn gh(&self) -> &GhState {
        self.status
            .as_ref()
            .map_or(&GhState::NotChecked, |status| &status.gh)
    }

    pub(in crate::core_client::features) fn mark(&self) -> ReportMark {
        let Some(status) = &self.status else {
            return ReportMark::Help;
        };
        match (&status.reporting, &status.gh) {
            (Some(reporting), _) if reporting.mode == ReportingMode::Disabled => ReportMark::Off,
            (_, GhState::Missing) => ReportMark::NoGh,
            (_, GhState::Outdated) => ReportMark::OldGh,
            (_, GhState::SignedOut) => ReportMark::SignIn,
            _ => ReportMark::Help,
        }
    }

    /// Why a report cannot be sent now. Nothing is known before the first read.
    pub(in crate::core_client::features) fn block(&self) -> Option<Block> {
        let status = self.status.as_ref()?;
        match &status.reporting {
            None => return Some(Block::NoSettings),
            Some(reporting) if reporting.mode == ReportingMode::Disabled => {
                return Some(Block::Off);
            }
            Some(_) => {}
        }
        match status.gh {
            GhState::Missing => Some(Block::Missing),
            GhState::Outdated => Some(Block::Outdated),
            GhState::SignedOut => Some(Block::SignedOut),
            GhState::Unconfirmed => Some(Block::Unconfirmed),
            GhState::NotChecked | GhState::Checking | GhState::SignedIn { .. } => None,
        }
    }

    fn repository(&self) -> Option<&str> {
        self.status
            .as_ref()?
            .reporting
            .as_ref()
            .map(|reporting| reporting.repository.as_str())
    }

    fn open(&mut self, summary: Option<SetupSummaryView>) {
        self.form = Some(Form::new(summary));
        self.due(true);
        self.features_due = true;
    }
}

/// What the confirmation shows next to the destination, and what a send is conditioned on.
pub(in crate::core_client::features) struct Account {
    pub(in crate::core_client::features) connected: bool,
    pub(in crate::core_client::features) gh: GhState,
}

impl Account {
    pub(in crate::core_client::features) fn line(&self) -> String {
        if !self.connected {
            return "Reconnect to check gh".into();
        }
        match &self.gh {
            GhState::NotChecked => "gh's signed-in account (not checked yet)".into(),
            GhState::Checking => "Checking gh…".into(),
            GhState::Missing => "gh is not installed".into(),
            GhState::Outdated => "gh is too old".into(),
            GhState::SignedOut => "gh is not signed in".into(),
            GhState::Unconfirmed => "gh could not confirm the sign-in".into(),
            GhState::SignedIn {
                account: Some(login),
            } => login.clone(),
            GhState::SignedIn { account: None } => "gh's signed-in account".into(),
        }
    }

    pub(in crate::core_client::features) fn can_send(&self) -> bool {
        self.connected && matches!(self.gh, GhState::SignedIn { .. })
    }

    pub(in crate::core_client::features) fn expected(&self) -> Option<String> {
        match &self.gh {
            GhState::SignedIn { account } => account.clone(),
            _ => None,
        }
    }
}

fn block_text(block: Block) -> &'static str {
    match block {
        Block::Off => "GitHub reporting is off.",
        Block::NoSettings => "GitHub reporting settings can't be read. Check Config file.",
        Block::Missing => {
            "The GitHub CLI (gh) is not installed. Install it from https://cli.github.com, then Check again."
        }
        Block::Outdated => {
            "Your gh is too old (2.57 or newer is needed). Update the GitHub CLI, then Check again."
        }
        Block::SignedOut => {
            "gh is not signed in. Run `gh auth login --hostname github.com`, then Check again."
        }
        Block::Unconfirmed => {
            "gh could not confirm the sign-in (token may be invalid, GitHub unreachable, or gh too old). Run gh auth status, then Check again."
        }
    }
}

fn draw_block(ui: &mut egui::Ui, block: Block, connected: bool, check: bool) -> BlockAction {
    let mut action = BlockAction::None;
    ui.horizontal_wrapped(|ui| {
        ui.label(block_text(block));
        match block {
            Block::Off => {
                if ui
                    .add_enabled(connected, egui::Button::new("Turn on…"))
                    .clicked()
                {
                    action = BlockAction::TurnOn;
                }
            }
            Block::NoSettings => {}
            _ if !check => {}
            _ => {
                if ui
                    .add_enabled(connected, egui::Button::new("Check again"))
                    .clicked()
                {
                    action = BlockAction::CheckAgain;
                }
            }
        }
    });
    action
}

fn scope() -> ProjectId {
    ProjectId::new(REPORT_SCOPE_ID).expect("the report scope id is valid")
}

impl ImprovementFeature {
    pub(in crate::core_client) fn enqueue_report(&mut self, intent: ReportIntent) {
        self.reporting.enqueue(intent);
    }

    pub(in crate::core_client) fn report_mark(&self) -> ReportMark {
        self.reporting.mark()
    }

    /// Opens the form (also from the ⚙ menu), with the summary to attach when there is one.
    pub fn open_report(&mut self, summary: Option<SetupSummaryView>) {
        self.reporting.open(summary);
    }

    pub(in crate::core_client::features) fn open_switch(&mut self, kind: SwitchKind) {
        self.reporting.switch = Some(Switch {
            kind,
            saving: None,
            error: None,
        });
        self.reporting.features_due = true;
        if kind == SwitchKind::Reporting {
            self.reporting.due(true);
        }
    }

    /// The reads that are due, and the forms the clicks asked for. Runs every pass, even when the
    /// tab is not shown.
    pub(in crate::core_client::features) fn maintain_reporting(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        shown: bool,
    ) {
        for intent in std::mem::take(&mut self.reporting.intents) {
            self.reporting.open(intent.summary);
        }
        if !ctx.connected() {
            return;
        }
        let held = ctx.reads_held();
        if held || !ctx.has(Capability::Queries) {
            return;
        }
        if !self.reporting.synced {
            self.reporting.synced = true;
            let open = self.reporting.form.is_some();
            self.reporting.due(open);
            self.reporting.features_due |= shown || open || self.reporting.switch.is_some();
        }
        let reporting_needed = !self.chrome_reads_hidden
            || shown
            || self.reporting.form.is_some()
            || self.reporting.switch.is_some();
        if reporting_needed
            && !self.reporting.status_flight
            && let Some(check_gh) = self.reporting.status_due.take()
        {
            self.reporting.status_flight = true;
            let tag = self.tag(Pending::Status {
                generation: self.reporting.generation,
            });
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::GetIssueReporting(GetIssueReporting {
                    check_gh,
                })),
            );
        }
        if reporting_needed
            && !self.reporting.features_flight
            && std::mem::take(&mut self.reporting.features_due)
        {
            self.reporting.features_flight = true;
            let tag = self.tag(Pending::Features {
                generation: self.reporting.generation,
            });
            ctx.query(tag, Query::Settings(SettingsQuery::GetFeatureSettings {}));
        }
    }

    pub(in crate::core_client::features) fn reporting_event(&mut self, event: &SettingsEvent) {
        match event {
            SettingsEvent::SettingsSnapshotChanged { .. } => {
                self.reporting.due(false);
                self.reporting.features_due |=
                    self.shown || self.reporting.form.is_some() || self.reporting.switch.is_some();
            }
            SettingsEvent::SettingsOperationCompleted { operation } => {
                self.switch_operation(operation);
            }
            _ => {}
        }
    }

    pub(in crate::core_client::features::improvement) fn reporting_reply(
        &mut self,
        pending: Pending,
        reply: FeatureReply,
    ) {
        match pending {
            Pending::Status { generation } if generation == self.reporting.generation => {
                self.reporting.status_flight = false;
                if let FeatureReply::Query(Ok(QueryReply::Improvement(
                    ImprovementReply::IssueReporting(status),
                ))) = reply
                {
                    self.reporting.status = Some(status);
                }
            }
            Pending::Features { generation } if generation == self.reporting.generation => {
                self.reporting.features_flight = false;
                if let FeatureReply::Query(Ok(QueryReply::Settings(
                    SettingsReply::FeatureSettings(view),
                ))) = reply
                {
                    self.reporting.features = Some(*view);
                }
            }
            Pending::Summary { generation } if generation == self.reporting.generation => {
                if let Some(form) = &mut self.reporting.form {
                    form.summary_reading = false;
                    match reply {
                        FeatureReply::Query(Ok(QueryReply::Diagnostics(
                            DiagnosticsReply::SetupSummary(view),
                        ))) => form.summary = Some(view),
                        _ => form.attach_summary = false,
                    }
                }
            }
            Pending::Switch(id) => self.switch_reply(&id, reply),
            _ => {}
        }
    }

    fn switch_reply(&mut self, id: &OperationId, reply: FeatureReply) {
        let FeatureReply::Command(result) = reply else {
            return;
        };
        match result {
            Ok(reply) => {
                if let Some(workbench_protocol::commands::CommandResult::Settings(
                    SettingsResult::Operation(view),
                )) = reply.result.map(|boxed| *boxed)
                {
                    self.switch_operation(&view);
                }
            }
            Err(error) if error.outcome_unknown => {
                self.switch_failed(
                    id,
                    "The core did not confirm the change. It is read again below; nothing was sent twice."
                        .into(),
                );
            }
            Err(error) => self.switch_failed(id, error.message),
        }
    }

    fn switch_failed(&mut self, id: &OperationId, message: String) {
        if let Some(switch) = self
            .reporting
            .switch
            .as_mut()
            .filter(|switch| switch.saving.as_ref() == Some(id))
        {
            switch.saving = None;
            switch.error = Some(message);
        }
        self.reporting.features_due = true;
    }

    fn switch_operation(&mut self, view: &SettingsOperationView) {
        let id = &view.operation.operation_id;
        if self
            .reporting
            .switch
            .as_ref()
            .is_none_or(|switch| switch.saving.as_ref() != Some(id))
        {
            return;
        }
        match view.operation.state {
            OperationState::Pending => {}
            OperationState::Ready => {
                self.reporting.switch = None;
                self.reporting.features_due = true;
                self.reporting.due(false);
                // The selected candidate quotes the reporting settings it was read with.
                self.detail_due = true;
            }
            _ => self.switch_failed(
                id,
                view.message
                    .clone()
                    .unwrap_or_else(|| "The change was not saved.".into()),
            ),
        }
    }

    pub(in crate::core_client::features) fn account_of(&self, ctx: &FeatureContext<'_>) -> Account {
        Account {
            connected: ctx.connected(),
            gh: self.reporting.gh().clone(),
        }
    }

    /// The primary button and the collection band at the top of the Problems tab.
    pub(in crate::core_client::features) fn draw_report_header(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
    ) {
        let connected = ctx.connected();
        if ui
            .add_enabled_ui(connected && ctx.has(Capability::Commands), |ui| {
                primary_button(ui, "Report a problem…")
            })
            .inner
            .on_hover_text("Write a report about evorch and review it before anything is sent.")
            .clicked()
        {
            self.open_report(None);
        }
        if let Some(reason) = self.reporting.mark().reason()
            && connected
        {
            ui.label(egui::RichText::new(reason).weak());
        }
        let Some(view) = &self.reporting.features else {
            ui.separator();
            return;
        };
        let saved = view.saved.self_improvement.enabled;
        let running = view.running.self_improvement.enabled;
        let mut turn = None;
        let mut restart = false;
        ui.horizontal_wrapped(|ui| {
            if view.problem.is_some() {
                ui.label("Automatic collection can't be read. Check Config file.");
            } else if saved != running {
                ui.label(format!(
                    "Restart the core to apply: automatic collection is {} in Config file.",
                    if saved { "on" } else { "off" }
                ));
                restart = ui.button("Restart core…").clicked();
            } else if running {
                ui.label("Collecting automatically");
                if ui
                    .add_enabled(connected, egui::Button::new("Turn off"))
                    .clicked()
                {
                    turn = Some(SwitchKind::Collection { on: false });
                }
            } else {
                ui.label("Automatic collection is off.");
                if ui
                    .add_enabled(connected, egui::Button::new("Turn on…"))
                    .clicked()
                {
                    turn = Some(SwitchKind::Collection { on: true });
                }
            }
        });
        ui.separator();
        if let Some(kind) = turn {
            self.open_switch(kind);
        }
        if restart {
            ctx.settings(SettingsIntent::RestartCore);
        }
    }

    /// The reasons a candidate cannot be reported, before the button is pressed. Returns whether
    /// the button may be used.
    pub(in crate::core_client::features) fn draw_candidate_blocks(
        &mut self,
        ui: &mut egui::Ui,
        connected: bool,
    ) -> bool {
        let mut usable = true;
        if self.enabled == Some(false) {
            usable = false;
            ui.horizontal_wrapped(|ui| {
                ui.label("Turn on automatic collection to report candidates.");
                if ui
                    .add_enabled(connected, egui::Button::new("Turn on…"))
                    .clicked()
                {
                    self.open_switch(SwitchKind::Collection { on: true });
                }
            });
        }
        if let Some(block) = self.reporting.block() {
            usable = false;
            match draw_block(ui, block, connected, true) {
                BlockAction::TurnOn => self.open_switch(SwitchKind::Reporting),
                BlockAction::CheckAgain => self.reporting.due(true),
                BlockAction::None => {}
            }
        }
        usable
    }

    /// The form, the confirmation over it, and what follows a send.
    pub(in crate::core_client::features) fn draw_report_form(
        &mut self,
        egui_ctx: &egui::Context,
        ctx: &mut FeatureContext<'_>,
    ) {
        if self.reporting.form.is_none() {
            return;
        }
        let account = self.account_of(ctx);
        self.reference_check(ctx);
        let Some(form) = self.reporting.form.as_mut() else {
            return;
        };
        let tracked_state = form.tracked.as_ref().map(|tracked| {
            (
                tracked.show_preview && tracked.error.is_none(),
                tracked.state.clone(),
            )
        });
        let mut prepare = false;
        let mut cancel = false;
        let mut check_again = false;
        let mut turn_on = false;
        let mut wants_summary = false;
        let block = self.reporting.block();
        let repository = self.reporting.repository().map(str::to_owned);
        let status_known = self.reporting.status.is_some();
        let Some(form) = self.reporting.form.as_mut() else {
            return;
        };
        if form.tracked.is_none() {
            let modal = egui::Modal::new(egui::Id::unique("report-problem-form"))
                .backdrop_color(palette().OVERLAY)
                .frame(surface_frame(palette().SURFACE_RAISED))
                .show(egui_ctx, |ui| {
                    ui.set_width((egui_ctx.viewport_rect().width() - 48.0).clamp(180.0, 640.0));
                    ui.heading("Report a problem");
                    // The fields scroll when they are taller than the window; the buttons stay.
                    let height = (egui_ctx.viewport_rect().height() * 0.6).max(120.0);
                    let ready = egui::ScrollArea::vertical()
                        .max_height(height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!(
                            "To: {}",
                            repository.as_deref().unwrap_or("—")
                        ));
                        ui.label(format!("As: {}", account.line()));
                        if ui
                            .add_enabled(account.connected, egui::Button::new("Check again"))
                            .clicked()
                        {
                            check_again = true;
                        }
                    });
                    if let Some(block) = block {
                        match draw_block(ui, block, account.connected, false) {
                            BlockAction::TurnOn => turn_on = true,
                            BlockAction::CheckAgain => check_again = true,
                            BlockAction::None => {}
                        }
                    } else if !account.connected {
                        ui.label("Reconnect to the core to report a problem.");
                    }
                    let title_label = ui.label("Title");
                    ui.add(
                        egui::TextEdit::singleline(&mut form.title)
                            .desired_width(f32::INFINITY)
                            .hint_text("A short summary"),
                    )
                    .labelled_by(title_label.id);
                    let body_label = ui.label("What happened");
                    ui.add(
                        egui::TextEdit::multiline(&mut form.body)
                            .desired_width(f32::INFINITY)
                            .desired_rows(6),
                    )
                    .labelled_by(body_label.id);
                    let title_bytes = form.title.len();
                    let body_bytes = form.body.len();
                    let too_long =
                        title_bytes > MAX_MANUAL_TITLE_BYTES || body_bytes > MAX_MANUAL_BODY_BYTES;
                    if too_long {
                        ui.label(format!(
                            "Too long: the title is at most {MAX_MANUAL_TITLE_BYTES} bytes and the text at most {MAX_MANUAL_BODY_BYTES} ({title_bytes} / {body_bytes} now)."
                        ));
                    }
                    ui.checkbox(&mut form.include_environment, "Include evorch version and OS");
                    let before = form.attach_summary;
                    ui.checkbox(&mut form.attach_summary, "Attach setup summary")
                        .on_hover_text(
                            "The same text the Settings assistant shows. You see the whole report before it is sent.",
                        );
                    if form.attach_summary && !before && form.summary.is_none() {
                        wants_summary = true;
                    }
                    if form.attach_summary && form.summary.is_none() {
                        ui.label(egui::RichText::new("Reading the setup summary…").weak());
                    }
                    account.connected
                        && status_known
                        && block.is_none()
                        && !form.title.trim().is_empty()
                        && !form.title.contains(['\n', '\r'])
                        && !form.body.trim().is_empty()
                        && !too_long
                        && (!form.attach_summary || form.summary.is_some())
                        })
                        .inner;
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                        if ui
                            .add_enabled_ui(ready, |ui| {
                                primary_button(ui, "Review GitHub report…")
                            })
                            .inner
                            .clicked()
                        {
                            prepare = true;
                        }
                    });
                });
            // A click beside the form or Escape closes an empty form; one with text in it stays,
            // so that what was typed is not lost by a stray click.
            if modal.should_close() && form.title.is_empty() && form.body.is_empty() {
                cancel = true;
            }
        }
        if wants_summary {
            self.read_summary(ctx);
        }
        if check_again {
            self.reporting.due(true);
        }
        if turn_on {
            self.open_switch(SwitchKind::Reporting);
        }
        if cancel {
            self.reporting.form = None;
            return;
        }
        if prepare {
            self.prepare_manual(ctx);
        }
        if tracked_state.is_some() {
            self.draw_form_tracked(egui_ctx, ctx, &account);
        }
    }

    fn read_summary(&mut self, ctx: &mut FeatureContext<'_>) {
        if !ctx.has(Capability::Queries) {
            if let Some(form) = &mut self.reporting.form {
                form.attach_summary = false;
            }
            return;
        }
        if let Some(form) = &mut self.reporting.form {
            form.summary_reading = true;
        }
        let tag = self.tag(Pending::Summary {
            generation: self.reporting.generation,
        });
        ctx.query(
            tag,
            Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(GetSetupSummary {
                selection: None,
            })),
        );
    }

    fn prepare_manual(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(settings) = self
            .reporting
            .status
            .as_ref()
            .and_then(|status| status.reporting.clone())
        else {
            return;
        };
        let Some(form) = self.reporting.form.as_mut() else {
            return;
        };
        let reference = new_operation();
        let request = PrepareManualIssue {
            operation_id: reference.clone(),
            title: form.title.clone(),
            body: form.body.clone(),
            include_environment: form.include_environment,
            setup_summary: form
                .summary
                .as_ref()
                .filter(|_| form.attach_summary)
                .map(|summary| summary.summary_ref.clone()),
            expected_settings: settings.settings_digest,
        };
        form.tracked = Some(Tracked {
            reference: reference.clone(),
            state: None,
            error: None,
            check: false,
            show_preview: true,
            resolution: None,
            resolution_url: None,
        });
        let tag = self.tag(Pending::Submission(Request {
            target: Target::Report,
            reference,
        }));
        ctx.command(
            tag,
            Command::Improvement(ImprovementCommand::PrepareManualIssue(request)),
        );
    }

    fn reference_check(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(tracked) = self
            .reporting
            .form
            .as_mut()
            .and_then(|form| form.tracked.as_mut())
        else {
            return;
        };
        if !ctx.connected() {
            tracked.invalidate();
            return;
        }
        if !ctx.reads_held() && std::mem::take(&mut tracked.check) {
            let reference = tracked.reference.clone();
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Report,
                reference: reference.clone(),
            }));
            ctx.query(
                tag,
                Query::Improvement(ImprovementQuery::GetIssueSubmission(GetIssueSubmission {
                    project: scope(),
                    draft_ref: reference,
                })),
            );
        }
    }

    /// The confirmation over the form, and the status of the report after it.
    fn draw_form_tracked(
        &mut self,
        egui_ctx: &egui::Context,
        ctx: &mut FeatureContext<'_>,
        account: &Account,
    ) {
        let Some(tracked) = self
            .reporting
            .form
            .as_mut()
            .and_then(|form| form.tracked.as_mut())
        else {
            return;
        };
        let reference = tracked.reference.clone();
        let mut confirm = None;
        let mut back = false;
        let mut close_form = false;
        let mut check = false;
        match &tracked.state {
            Some(SubmissionState::AwaitingConfirmation { preview })
                if tracked.show_preview && tracked.error.is_none() =>
            {
                match confirmation(egui_ctx, preview, true, account) {
                    Decision::Send(expected) => confirm = Some((preview.digest.clone(), expected)),
                    Decision::Close => back = true,
                    Decision::Wait => {}
                }
            }
            state => {
                egui::Modal::new(egui::Id::unique("report-problem-status"))
                    .backdrop_color(palette().OVERLAY)
                    .frame(surface_frame(palette().SURFACE_RAISED))
                    .show(egui_ctx, |ui| {
                        ui.heading("GitHub report");
                        if let Some(error) = &tracked.error {
                            ui.label(error);
                            check = ui.button("Check report status").clicked();
                        } else {
                            match state {
                                None => {
                                    ui.label("Working on the GitHub report…");
                                }
                                Some(SubmissionState::Disabled) => {
                                    ui.label(block_text(Block::Off));
                                }
                                Some(SubmissionState::Unsupported) => {
                                    ui.label("This report is not supported for public reporting.");
                                }
                                Some(SubmissionState::AwaitingConfirmation { .. }) => {
                                    ui.label(
                                        "A report is ready. Nothing is sent until you confirm it.",
                                    );
                                    if ui.button("Review GitHub report").clicked() {
                                        tracked.show_preview = true;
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
                                    ui.label("This report was already sent. No new issue was created.");
                                }
                                Some(SubmissionState::NeedsAttention { message }) => {
                                    ui.label(message);
                                    check = ui.button("Check report status").clicked();
                                }
                                Some(SubmissionState::Stale) => {
                                    ui.label("The settings changed after this report was prepared. Review the report again.");
                                }
                            }
                        }
                        // While the send may be under way the same ID has to stay tracked: closing
                        // would let the next Review start a second report.
                        let settling = tracked.error.is_none()
                            && matches!(state, None | Some(SubmissionState::Sending));
                        if ui
                            .add_enabled(!settling, egui::Button::new("Close"))
                            .on_disabled_hover_text(
                                "Wait for the result: closing now could hide a report that is being sent.",
                            )
                            .clicked()
                        {
                            if matches!(state, Some(SubmissionState::Sent { .. })) {
                                close_form = true;
                            } else {
                                back = true;
                            }
                        }
                    });
            }
        }
        if let Some((expected_digest, expected_account)) = confirm {
            let tracked = self
                .reporting
                .form
                .as_mut()
                .and_then(|form| form.tracked.as_mut())
                .expect("the tracked report is shown");
            tracked.close();
            tracked.state = None;
            let tag = self.tag(Pending::Submission(Request {
                target: Target::Report,
                reference: reference.clone(),
            }));
            ctx.command(
                tag,
                Command::Improvement(ImprovementCommand::ConfirmIssueSubmission(
                    workbench_protocol::namespaces::improvement::submission::ConfirmIssueSubmission {
                        operation_id: new_operation(),
                        project: scope(),
                        draft_ref: reference,
                        expected_digest,
                        expected_account,
                    },
                )),
            );
        } else if close_form {
            self.reporting.form = None;
        } else if back {
            if let Some(form) = &mut self.reporting.form {
                form.tracked = None;
            }
        } else if check
            && let Some(form) = &mut self.reporting.form
            && let Some(tracked) = &mut form.tracked
        {
            tracked.check = true;
        }
    }

    /// The dialog that turns collection or reporting on (or collection off).
    pub(in crate::core_client::features) fn draw_switch(
        &mut self,
        egui_ctx: &egui::Context,
        ctx: &mut FeatureContext<'_>,
    ) {
        let Some(switch) = &self.reporting.switch else {
            return;
        };
        let kind = switch.kind;
        let saving = switch.saving.is_some();
        let error = switch.error.clone();
        let account = self.account_of(ctx);
        let repository = self.reporting.repository().map(str::to_owned);
        let features = self.reporting.features.clone();
        let readable = features.as_ref().is_some_and(|view| view.problem.is_none());
        let mut apply = false;
        let mut cancel = false;
        let mut check_again = false;
        let title = match kind {
            SwitchKind::Collection { on: true } => "Turn on automatic collection",
            SwitchKind::Collection { on: false } => "Turn off automatic collection",
            SwitchKind::Reporting => "Turn on GitHub reporting",
        };
        let modal = egui::Modal::new(egui::Id::unique("report-switch"))
            .backdrop_color(palette().OVERLAY)
            .frame(surface_frame(palette().SURFACE_RAISED))
            .show(egui_ctx, |ui| {
                ui.set_width((egui_ctx.viewport_rect().width() - 48.0).clamp(180.0, 560.0));
                ui.heading(title);
                match kind {
                    SwitchKind::Collection { on: true } => {
                        ui.label("evorch collects signs of problems in itself (a fixed list of diagnostic events), failed agent runs, and approved lessons meant for the harness.");
                        ui.label("Collecting uses fixed rules. The collection itself does not use a model or tokens.");
                        if let Some(view) = &features {
                            let values = &view.saved.self_improvement;
                            ui.label(format!(
                                "Candidates stay on this machine, in evorch's data. Your Config file currently allows up to {} per project and {} new ones per day.",
                                values.max_candidates, values.daily_limit
                            ));
                        }
                        ui.label("Nothing is sent to GitHub unless you click Report and confirm it.");
                        ui.label("Takes effect after a core restart. Turn on changes only `[self_improvement] enabled`.");
                        if features
                            .as_ref()
                            .is_some_and(|view| view.saved.self_improvement.boundary_learning)
                        {
                            ui.label("With your current settings, another feature also starts after the restart: automatic learning when a lane closes or a conversation stays idle. It uses your learning model route and spends tokens. It is controlled by `collect_lessons` and `auto_on_boundaries` in Config file; Turn on does not change them.");
                        }
                    }
                    SwitchKind::Collection { on: false } => {
                        ui.label("Stops collecting new candidates after the next core restart. Candidates already collected stay.");
                        ui.label("Turn off changes only `[self_improvement] enabled`.");
                    }
                    SwitchKind::Reporting => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(format!("To: {}", repository.as_deref().unwrap_or("—")));
                            ui.label(format!("As: {}", account.line()));
                            if ui
                                .add_enabled(account.connected, egui::Button::new("Check again"))
                                .clicked()
                            {
                                check_again = true;
                            }
                        });
                        ui.label("A confirmation screen always comes before anything is sent.");
                        ui.label("Turning this on sends nothing.");
                        ui.label("This writes `mode = \"confirm\"` under `[issue_submission]` in Config file.");
                        ui.label("No restart is needed.");
                    }
                }
                if !readable {
                    ui.label("The settings are being read, or Config file can't be read.");
                }
                if let Some(error) = &error {
                    ui.label(error);
                }
                ui.horizontal(|ui| {
                    let label = match kind {
                        SwitchKind::Collection { on: false } => "Turn off",
                        _ => "Turn on",
                    };
                    if ui
                        .add_enabled(
                            readable && !saving && account.connected,
                            egui::Button::new(label),
                        )
                        .clicked()
                    {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if check_again {
            self.reporting.due(true);
        }
        if cancel || (modal.should_close() && !saving) {
            self.reporting.switch = None;
        } else if apply && let Some(view) = features {
            let operation_id = new_operation();
            let changes = match kind {
                SwitchKind::Collection { on } => FeatureSettingsPatch {
                    self_improvement: Some(on),
                    ..FeatureSettingsPatch::default()
                },
                SwitchKind::Reporting => FeatureSettingsPatch {
                    issue_reporting: Some(ReportingMode::Confirm),
                    ..FeatureSettingsPatch::default()
                },
            };
            if let Some(switch) = &mut self.reporting.switch {
                switch.saving = Some(operation_id.clone());
                switch.error = None;
            }
            let tag = self.tag(Pending::Switch(operation_id.clone()));
            ctx.command(
                tag,
                Command::Settings(SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                    operation_id,
                    expected_revision: view.revision,
                    changes,
                })),
            );
        }
    }
}
