//! Features: the modal for the features of the Features screen (PR view, Agent web tools,
//! run_js, Agent browser, Thread cleanup and the rest).
//!
//! The switches and numbers edit a draft. Nothing is sent until Save, and one Save sends
//! every changed section in one `save_feature_settings`. The core writes the file, and
//! follows the PR view, Agent web tools and run_js at once; what it cannot follow (the
//! browser and thread cleanup) is listed by the view as waiting for a restart, which stopping
//! and starting the core, or an Update, applies. The band at the top shows that list. The screen
//! keeps no state of its own about that: the band is the view's `restart_pending`, so it goes
//! away when a value is put back.
use super::*;
use crate::core_client::features::{FeatureError, pull_requests::PullRequestIntent};
use crate::theme::{
    text::h3,
    widgets::{badge, copy_id_button, icon_button, info_mark, radio, surface_frame, switch},
};
use workbench_protocol::handshake::ToolSandbox;
use workbench_protocol::namespaces::settings::{
    BrowserFeature, FeatureSection, FeatureSettingsPatch, FeatureSettingsView, FeatureValues,
    IdleCompactionPatch, PullRequestFeature, SandboxEscalationFeature, SandboxEscalationMode,
    SandboxEscalationPatch, SaveFeatureSettings, ThreadCleanupFeature, WebAccessFeature,
    WebAccessPatch, WebAccessStatus,
};

mod cloud_card;
mod run_js;
use crate::core_client::features::auth::cloud_token::{CloudAction, CloudToken};
use cloud_card::cloud_card;
use run_js::{RunJsDraft, run_js_card};

/// Days a step starts with when it is turned on after being off.
const DEFAULT_DAYS: u32 = 7;
/// Room kept at the right of a card for its switch.
const SWITCH_GUTTER: f32 = 56.0;
/// Room a polling number and its suffix take, for keeping a label with it.
const POLL_NUMBER_WIDTH: f32 = 72.0;
const MODAL_WIDTH: f32 = 720.0;
const MODAL_MAX_HEIGHT: f32 = 760.0;
const MODAL_MARGIN: f32 = SP_4 * 1.5;
const HEADER_HEIGHT: f32 = TOPBAR;
const FOOTER_HEIGHT: f32 = TOPBAR - SP_2;

/// A cleanup step as the screen edits it: a switch and a number of days.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Step {
    on: bool,
    days: u32,
}

impl Step {
    fn of(days: u32) -> Self {
        Self::of_or(days, DEFAULT_DAYS)
    }

    /// The same with the number of days a switched-off step shows when it is turned on.
    fn of_or(days: u32, default: u32) -> Self {
        Self {
            on: days > 0,
            days: if days > 0 { days } else { default },
        }
    }

    /// What the file holds: `0` is off.
    fn wire(self) -> u32 {
        if self.on { self.days.max(1) } else { 0 }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct BrowserDraft {
    enabled: bool,
    executable: String,
    max_pages: u32,
    max_tabs: u32,
    coordinate_actions: bool,
}

impl BrowserDraft {
    fn of(browser: &BrowserFeature) -> Self {
        Self {
            enabled: browser.enabled,
            executable: browser.executable.clone().unwrap_or_default(),
            max_pages: browser.max_pages,
            max_tabs: browser.max_tabs,
            coordinate_actions: browser.coordinate_actions,
        }
    }

    fn wire(&self) -> BrowserFeature {
        let executable = self.executable.trim();
        BrowserFeature {
            enabled: self.enabled,
            executable: (!executable.is_empty()).then(|| executable.to_owned()),
            max_pages: self.max_pages.max(1),
            max_tabs: self.max_tabs.max(1),
            coordinate_actions: self.coordinate_actions,
        }
    }
}

/// The Web access card as it is edited. `hosts` is what the text box holds (comma-separated);
/// it is never sent when the view did not carry the saved list.
#[derive(Clone, PartialEq, Eq)]
struct WebDraft {
    enabled: bool,
    port: u16,
    hosts: String,
}

impl WebDraft {
    fn of(web: &WebAccessFeature) -> Self {
        Self {
            enabled: web.enabled,
            port: web.port,
            hosts: web
                .allowed_hosts
                .as_ref()
                .map_or_else(String::new, |hosts| hosts.join(", ")),
        }
    }

    /// The names the text box holds: split at commas, trimmed, the empty ones dropped.
    fn host_list(&self) -> Vec<String> {
        self.hosts
            .split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Only the keys that differ from `saved`; the hosts only when the view carried them.
    fn patch(&self, saved: &WebAccessFeature) -> Option<WebAccessPatch> {
        let hosts = self.host_list();
        let patch = WebAccessPatch {
            enabled: (self.enabled != saved.enabled).then_some(self.enabled),
            port: (self.port != saved.port).then_some(self.port),
            allowed_hosts: saved
                .allowed_hosts
                .as_ref()
                .is_some_and(|held| *held != hosts)
                .then_some(hosts),
            retry: false,
        };
        (!patch.is_empty()).then_some(patch)
    }

    fn changes(&self, saved: &WebAccessFeature) -> usize {
        self.patch(saved).map_or(0, |patch| {
            usize::from(patch.enabled.is_some())
                + usize::from(patch.port.is_some())
                + usize::from(patch.allowed_hosts.is_some())
        })
    }
}

/// What is being edited, and the revision of the file it was made from.
#[derive(Clone, PartialEq, Eq)]
struct Draft {
    based_on: SettingsRevision,
    pull_requests: PullRequestFeature,
    web_tools: bool,
    browser: BrowserDraft,
    archive: Step,
    closed_lanes: Step,
    delete: Step,
    /// The switch of idle compaction. Its thresholds and delays are edited in Model Settings.
    idle_enabled: bool,
    /// The global sandbox review: the default of every thread that has no setting of its own.
    escalation: SandboxEscalationFeature,
    web: WebDraft,
    /// `None` where the core never runs run_js: there is nothing to edit or send.
    run_js: Option<RunJsDraft>,
}

impl Draft {
    fn of(view: &FeatureSettingsView) -> Self {
        let saved = &view.saved;
        Self {
            based_on: view.revision.clone(),
            pull_requests: saved.pull_requests,
            web_tools: saved.agent_web_tools,
            browser: BrowserDraft::of(&saved.browser),
            archive: Step::of(saved.thread_cleanup.auto_archive_after_days),
            closed_lanes: Step::of_or(saved.thread_cleanup.closed_lane_archive_after_days, 1),
            delete: Step::of(saved.thread_cleanup.archived_delete_after_days),
            idle_enabled: saved.idle_compaction.enabled,
            escalation: saved.sandbox_escalation,
            web: WebDraft::of(&saved.web_access),
            run_js: RunJsDraft::of(&saved.run_js, &view.run_js),
        }
    }

    fn cleanup(&self) -> ThreadCleanupFeature {
        ThreadCleanupFeature {
            auto_archive_after_days: self.archive.wire(),
            closed_lane_archive_after_days: self.closed_lanes.wire(),
            archived_delete_after_days: self.delete.wire(),
        }
    }

    /// Only the keys that differ, so a save never writes a value the person did not change.
    fn escalation_patch(&self, saved: &SandboxEscalationFeature) -> Option<SandboxEscalationPatch> {
        let patch = SandboxEscalationPatch {
            mode: (self.escalation.mode != saved.mode).then_some(self.escalation.mode),
            escalate_to_user_on_deny: (self.escalation.escalate_to_user_on_deny
                != saved.escalate_to_user_on_deny)
                .then_some(self.escalation.escalate_to_user_on_deny),
        };
        (!patch.is_empty()).then_some(patch)
    }

    /// The sections that differ from `saved`, as one patch.
    fn patch(&self, saved: &FeatureValues) -> FeatureSettingsPatch {
        FeatureSettingsPatch {
            pull_requests: (self.pull_requests != saved.pull_requests)
                .then_some(self.pull_requests),
            agent_web_tools: (self.web_tools != saved.agent_web_tools).then_some(self.web_tools),
            sandbox_escalation: self.escalation_patch(&saved.sandbox_escalation),
            browser: (self.browser.wire() != saved.browser).then(|| self.browser.wire()),
            thread_cleanup: (self.cleanup() != saved.thread_cleanup).then(|| self.cleanup()),
            idle_compaction: (self.idle_enabled != saved.idle_compaction.enabled).then(|| {
                IdleCompactionPatch {
                    enabled: Some(self.idle_enabled),
                    ..IdleCompactionPatch::default()
                }
            }),
            self_improvement: None,
            issue_reporting: None,
            web_access: self.web.patch(&saved.web_access),
            run_js: self
                .run_js
                .as_ref()
                .and_then(|draft| draft.patch(&saved.run_js)),
        }
    }

    /// How many values differ from `saved`.
    fn changes(&self, saved: &FeatureValues) -> usize {
        let (pr, was) = (&self.pull_requests, &saved.pull_requests);
        let (browser, was_browser) = (self.browser.wire(), &saved.browser);
        let cleanup = self.cleanup();
        [
            pr.enabled != was.enabled,
            pr.auto_fix_enabled != was.auto_fix_enabled,
            pr.include_in_review != was.include_in_review,
            pr.pending_poll_seconds != was.pending_poll_seconds,
            pr.stable_poll_seconds != was.stable_poll_seconds,
            pr.timeout_seconds != was.timeout_seconds,
            self.web_tools != saved.agent_web_tools,
            browser.enabled != was_browser.enabled,
            browser.executable != was_browser.executable,
            browser.max_pages != was_browser.max_pages,
            browser.max_tabs != was_browser.max_tabs,
            browser.coordinate_actions != was_browser.coordinate_actions,
            cleanup.auto_archive_after_days != saved.thread_cleanup.auto_archive_after_days,
            cleanup.closed_lane_archive_after_days
                != saved.thread_cleanup.closed_lane_archive_after_days,
            cleanup.archived_delete_after_days != saved.thread_cleanup.archived_delete_after_days,
            self.idle_enabled != saved.idle_compaction.enabled,
            self.escalation.mode != saved.sandbox_escalation.mode,
            self.escalation.escalate_to_user_on_deny
                != saved.sandbox_escalation.escalate_to_user_on_deny,
        ]
        .into_iter()
        .filter(|changed| *changed)
        .count()
            + self.web.changes(&saved.web_access)
            + self
                .run_js
                .as_ref()
                .map_or(0, |draft| draft.changes(&saved.run_js))
    }
}

/// The running global review setting, which the shield compares a thread with. Never kept in
/// a conversation or draft.
#[derive(Default)]
pub(in crate::core_client) struct EscalationView {
    pub running: Option<SandboxEscalationFeature>,
    pub status: String,
    pub tool_sandbox: Option<ToolSandbox>,
}

/// Where the user documentation describes the macOS sandbox and its gaps.
const MACOS_SANDBOX_DOC: &str = "https://github.com/turtton/evorch/blob/main/docs/config/evorch-core.md#the-macos-sandbox-seatbelt";

/// The macOS sandbox is an explicitly weaker guarantee level, so wherever the
/// sandbox or its escalation is shown it is named as such (ADR 0052).
pub(in crate::core_client) fn sandbox_level_note(
    ui: &mut egui::Ui,
    tool_sandbox: Option<ToolSandbox>,
) {
    if tool_sandbox != Some(ToolSandbox::Seatbelt) {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(
            palette().WARNING_FG,
            "macOS sandbox (Seatbelt), weaker than the Linux sandbox.",
        );
        if ui.link("What it does not cover").clicked() {
            crate::panes::web_link::open_web_url(
                ui.ctx(),
                egui::OpenUrl::new_tab(MACOS_SANDBOX_DOC),
            );
        }
    });
}

/// The Features settings shared by the modal and the global shield.
pub(super) struct FeatureOptions {
    open: bool,
    /// The running settings could not be read.
    read_failed: bool,
    stale: bool,
    in_flight: bool,
    pub(super) view: Option<FeatureSettingsView>,
    draft: Option<Draft>,
    /// The running save: the draft is not edited and not saved again meanwhile.
    saving: Option<OperationId>,
    status: String,
    polling_open: bool,
    confirm_close: bool,
    /// The discard question was asked by "Open Config file": a confirmed discard goes there, not just away.
    config_file_after_discard: bool,
    /// The PR tab is to read its threads again (what tracking is on changed).
    refresh_pull_requests: bool,
    /// The run_js "Offered to" list is open. Closed each time the modal opens.
    run_js_expanded: bool,
}

impl Default for FeatureOptions {
    fn default() -> Self {
        Self {
            open: false,
            read_failed: false,
            stale: true,
            in_flight: false,
            view: None,
            draft: None,
            saving: None,
            status: String::new(),
            polling_open: false,
            confirm_close: false,
            config_file_after_discard: false,
            refresh_pull_requests: false,
            run_js_expanded: false,
        }
    }
}

impl FeatureOptions {
    fn dirty(&self) -> bool {
        match (&self.draft, &self.view) {
            (Some(draft), Some(view)) => !draft.patch(&view.saved).is_empty(),
            _ => false,
        }
    }

    /// A reconnect: what was read is read again; a save in flight is asked for by the
    /// feature's operation check, not sent again.
    pub(super) fn reset(&mut self) {
        self.stale = true;
        self.in_flight = false;
    }

    pub(super) fn changed_elsewhere(&mut self) {
        self.stale = true;
    }

    fn view_arrived(&mut self, result: Result<QueryReply, FeatureError>) {
        self.in_flight = false;
        self.read_failed = true;
        let view = match result {
            Ok(QueryReply::Settings(SettingsReply::FeatureSettings(view))) => *view,
            Ok(_) => return,
            Err(error) => {
                self.status = error.message;
                return;
            }
        };
        self.read_failed = false;
        // What tracking is now on in the running core decides what the PR tab shows.
        if self.view.as_ref().is_some_and(|old| {
            old.running.pull_requests.enabled != view.running.pull_requests.enabled
        }) {
            self.refresh_pull_requests = true;
        }
        let reseed = match &self.draft {
            None => true,
            Some(draft) => {
                self.saving.is_none()
                    && draft.based_on != view.revision
                    && self
                        .view
                        .as_ref()
                        .is_some_and(|old| draft.patch(&old.saved).is_empty())
            }
        };
        if reseed {
            self.draft = Some(Draft::of(&view));
        } else if self
            .draft
            .as_ref()
            .is_some_and(|d| d.based_on != view.revision)
        {
            self.status =
                "The settings were changed elsewhere. Discard your edits to see them; saving them is refused."
                    .into();
        }
        self.view = Some(view);
    }
}

impl SettingsFeature {
    pub(in crate::core_client) fn escalation_view(&self) -> EscalationView {
        let features = &self.features;
        let ready = !features.stale && !features.in_flight && !features.read_failed;
        let view = features.view.as_ref().filter(|_| ready);
        EscalationView {
            running: view
                .filter(|view| view.problem.is_none())
                .map(|view| view.running.sandbox_escalation),
            status: if features.read_failed {
                "Could not read the running sandbox review setting."
            } else if view.is_some_and(|view| view.problem.is_some()) {
                "The configuration could not be read."
            } else {
                ""
            }
            .to_owned(),
            tool_sandbox: None,
        }
    }

    /// Opens the Features modal, with what the core holds read again.
    pub fn open_features(&mut self) {
        let features = &mut self.features;
        features.open = true;
        features.stale = true;
        features.confirm_close = false;
        features.config_file_after_discard = false;
        features.status.clear();
        features.draft = None;
        features.run_js_expanded = false;
    }

    pub fn features_open(&self) -> bool {
        self.features.open
    }

    fn close_features(&mut self) {
        self.features.open = false;
        self.features.confirm_close = false;
        self.features.config_file_after_discard = false;
        self.features.draft = None;
        self.auth.cloud.closed();
    }

    /// The ends of a save that did not reach the core, or whose outcome was lost.
    pub(super) fn feature_save_dropped(&mut self, id: &OperationId, note: Option<String>) {
        if self.compaction_save_dropped(id, note.clone()) {
            return;
        }
        if self.features.saving.as_ref() == Some(id) {
            self.features.saving = None;
            self.features.stale = true;
            if let Some(note) = note {
                self.features.status = note;
            }
        }
    }

    /// A save of the Features sections ended.
    pub(super) fn feature_save_ended(
        &mut self,
        id: &OperationId,
        state: OperationState,
        message: Option<String>,
    ) {
        if self.compaction_save_ended(id, state, message.clone()) {
            return;
        }
        if self.features.saving.as_ref() != Some(id) {
            return;
        }
        self.features.saving = None;
        self.features.stale = true;
        match state {
            OperationState::Ready => {
                self.features.draft = None;
                self.features.refresh_pull_requests = true;
                self.features.status = message.unwrap_or_default();
            }
            OperationState::Failed { code } => {
                self.features.status = match message {
                    Some(message) if code != ErrorCode::StaleRevision => {
                        format!("{} {message}", failure_label(code))
                    }
                    _ => failure_label(code).to_owned(),
                };
            }
            OperationState::Cancelled { .. } => {
                self.features.status =
                    "The save did not run because of a restart or shutdown.".into();
            }
            OperationState::Pending => {}
        }
    }

    pub(super) fn features_reply(&mut self, result: Result<QueryReply, FeatureError>) {
        self.features.view_arrived(result);
    }

    pub(super) fn features_maintain(&mut self, ctx: &mut FeatureContext<'_>) {
        if std::mem::take(&mut self.features.refresh_pull_requests) {
            ctx.pull_request(PullRequestIntent::Refresh);
        }
        // The workbench also needs this projection for PR tracking invalidation, even in
        // Compact without a composer shield or an open settings modal.
        if (self.composer_shield || self.features.open || self.modal.is_some())
            && self.features.stale
            && !self.features.in_flight
        {
            self.features.stale = false;
            self.features.in_flight = true;
            let tag = self.tag(Pending::FeatureView);
            ctx.query(tag, Query::Settings(SettingsQuery::GetFeatureSettings {}));
        }
    }

    pub(super) fn render_features(
        &mut self,
        egui_ctx: &egui::Context,
        ctx: &mut FeatureContext<'_>,
    ) {
        // Also with the modal closed, and before the field is drawn: a reconnect asks for this
        // while nothing of the card is on screen.
        self.auth.cloud.scrub(egui_ctx);
        if !self.features.open {
            return;
        }
        let busy = self.features.saving.is_some();
        let action = draw_modal(
            egui_ctx,
            &mut self.features,
            &mut self.auth.cloud,
            busy,
            ctx.cache().tool_sandbox,
        );
        match action {
            Some(Action::Cloud(action)) => self.auth.cloud_action(ctx, action),
            Some(Action::Close) => {
                if self.features.confirm_close {
                    self.features.confirm_close = false;
                    self.features.config_file_after_discard = false;
                } else if self.features.dirty() {
                    self.features.confirm_close = true;
                } else {
                    self.close_features();
                }
            }
            Some(Action::DiscardAndClose) => {
                let config_file = self.features.config_file_after_discard;
                self.close_features();
                if config_file {
                    ctx.settings(SettingsIntent::ConfigFile);
                }
            }
            Some(Action::KeepEditing) => {
                self.features.confirm_close = false;
                self.features.config_file_after_discard = false;
            }
            Some(Action::Discard) => {
                self.features.draft = self.features.view.as_ref().map(Draft::of);
                self.features.status.clear();
            }
            Some(Action::OpenConfigFile) => {
                if self.features.dirty() {
                    self.features.confirm_close = true;
                    self.features.config_file_after_discard = true;
                } else {
                    self.close_features();
                    ctx.settings(SettingsIntent::ConfigFile);
                }
            }
            Some(Action::RetryWeb) => self.retry_web(ctx),
            Some(Action::Save) => self.save_features(ctx),
            None => {}
        }
    }

    /// Asks the core to apply the saved Web access again; the file is not changed.
    fn retry_web(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(view) = &self.features.view else {
            return;
        };
        if self.features.dirty() || self.features.saving.is_some() {
            return;
        }
        let operation_id = new_operation();
        let expected_revision = view.revision.clone();
        let changes = FeatureSettingsPatch {
            web_access: Some(WebAccessPatch {
                enabled: Some(view.saved.web_access.enabled),
                retry: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        self.features.saving = Some(operation_id.clone());
        self.features.status.clear();
        self.send(
            ctx,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id,
                expected_revision,
                changes,
            }),
        );
    }

    fn save_features(&mut self, ctx: &mut FeatureContext<'_>) {
        let (Some(draft), Some(view)) = (&self.features.draft, &self.features.view) else {
            return;
        };
        let changes = draft.patch(&view.saved);
        if changes.is_empty() || self.features.saving.is_some() {
            return;
        }
        let operation_id = new_operation();
        let expected_revision = draft.based_on.clone();
        self.features.saving = Some(operation_id.clone());
        self.features.status.clear();
        self.send(
            ctx,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id,
                expected_revision,
                changes,
            }),
        );
    }
}

enum Action {
    Close,
    DiscardAndClose,
    KeepEditing,
    Discard,
    Save,
    OpenConfigFile,
    RetryWeb,
    Cloud(CloudAction),
}

/// The sections the band names, in the words of the cards.
fn section_name(section: FeatureSection) -> &'static str {
    match section {
        FeatureSection::PullRequests => "PR view",
        FeatureSection::AgentWebTools => "Agent web tools",
        FeatureSection::SandboxEscalation => "Sandbox escalation",
        FeatureSection::Browser => "Agent browser",
        FeatureSection::ThreadCleanup => "Thread cleanup",
        FeatureSection::IdleCompaction => "Idle compaction",
        FeatureSection::SelfImprovement => "Automatic collection",
        FeatureSection::IssueReporting => "GitHub reporting",
        FeatureSection::WebAccess => "Web access",
        FeatureSection::RunJs => "run_js",
    }
}

fn joined(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// What the badge next to a card's title says about the card.
#[derive(Clone, Copy)]
enum Chip<'a> {
    Applies,
    Restart,
    /// The card cannot be used on this core; the text says where.
    Unavailable(&'a str),
}

fn chip(ui: &mut egui::Ui, chip: Chip<'_>) {
    let p = palette();
    match chip {
        Chip::Restart => badge(
            ui,
            icons::with_icon(icons::ARROWS_CLOCKWISE, "Restart to apply"),
            p.WARNING_FG,
            p.WARNING_SURFACE,
        ),
        // A fainter tint than the other chips: on a stronger one the text selection highlight of
        // Graphite and High Contrast is below 3:1.
        Chip::Applies => badge(
            ui,
            icons::with_icon(icons::CHECK, "Applies now"),
            p.SUCCESS,
            p.SUCCESS.gamma_multiply(0.14),
        ),
        Chip::Unavailable(text) => badge(
            ui,
            icons::with_icon(icons::PROHIBIT, text),
            p.TEXT_MUTED,
            p.TEXT_MUTED.gamma_multiply(0.18),
        ),
    };
}

/// One card: the icon, the title with its chip, the switch at the right, a one-line summary
/// with an ⓘ that holds the rest, and what the card shows under them.
fn card(
    ui: &mut egui::Ui,
    head: (&str, &str),
    restart: bool,
    text: (&str, &str),
    on: Option<&mut bool>,
    editable: bool,
    body: impl FnOnce(&mut egui::Ui),
) {
    card_with(
        ui,
        head,
        if restart {
            Chip::Restart
        } else {
            Chip::Applies
        },
        text,
        on.map(|on| (on, None)),
        editable,
        body,
    );
}

/// [`card`] with a chip of its own and a switch that may be unavailable: with a reason, the
/// switch is disabled and says why on hover.
fn card_with(
    ui: &mut egui::Ui,
    (icon, title): (&str, &str),
    chip_kind: Chip<'_>,
    (summary, about): (&str, &str),
    on: Option<(&mut bool, Option<&str>)>,
    editable: bool,
    body: impl FnOnce(&mut egui::Ui),
) {
    soft_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(icon)
                    .size(FONT_ICON + 2.0)
                    .color(palette().INFO),
            );
            ui.vertical(|ui| {
                ui.set_max_width(ui.available_width() - SWITCH_GUTTER);
                ui.horizontal(|ui| {
                    ui.label(medium(title).size(FONT_H4));
                    chip(ui, chip_kind);
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(muted(summary));
                    info_mark(ui, &format!("About {title}"), about);
                });
            });
            if let Some((on, unavailable)) = on {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let response = ui
                        .add_enabled_ui(editable && unavailable.is_none(), |ui| {
                            switch(ui, on, title)
                        })
                        .inner;
                    if let Some(reason) = unavailable {
                        response.on_disabled_hover_text(reason);
                    }
                });
            }
        });
        ui.add_enabled_ui(editable, body);
    });
}

/// A switch with a label, inside a card. `label` is what is painted, `name` is the switch's
/// accessible name, and `help` shows when the label is hovered.
fn option_row(ui: &mut egui::Ui, (label, name): (&str, &str), help: &str, on: &mut bool) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_max_width(ui.available_width() - SWITCH_GUTTER);
            ui.add(egui::Label::new(label).sense(egui::Sense::hover()))
                .on_hover_text(help);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            switch(ui, on, name);
        });
    });
}

fn number<T: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
    label: &str,
    suffix: &str,
) {
    let response = ui.add(egui::DragValue::new(value).range(range).suffix(suffix));
    accessible(&response, label);
}

/// A polling label with its number. The pair moves to the next row together when it does not
/// fit, so a number never ends up alone under the wrong label.
fn poll_pair(ui: &mut egui::Ui, label: &str, hover: &str, number: impl FnOnce(&mut egui::Ui)) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let label_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, egui::Color32::WHITE)
        .size()
        .x;
    let needed = label_width + POLL_NUMBER_WIDTH + ui.spacing().item_spacing.x * 3.0;
    if ui.available_width() < needed && ui.cursor().min.x > ui.max_rect().left() + 0.5 {
        ui.end_row();
    }
    ui.horizontal(|ui| {
        ui.add(egui::Label::new(label).sense(egui::Sense::hover()))
            .on_hover_text(hover);
        number(ui);
    });
}

fn step_row(ui: &mut egui::Ui, step: &mut Step, before: &str, after: &str, label: &str) {
    ui.horizontal(|ui| {
        switch(ui, &mut step.on, label);
        ui.label(before);
        ui.add_enabled_ui(step.on, |ui| {
            number(ui, &mut step.days, 1..=36_500, label, "")
        });
        ui.label(after);
    });
}

/// The four modes with the words both the Features card and the thread dialog show.
pub(in crate::core_client) const REVIEW_MODES: [(SandboxEscalationMode, &str, &str); 4] = [
    (
        SandboxEscalationMode::Auto,
        "Auto",
        "Review purpose and safety",
    ),
    (SandboxEscalationMode::User, "Ask me", "Confirm every time"),
    (
        SandboxEscalationMode::Off,
        "Deny",
        "Block calls that need escalation",
    ),
    (
        SandboxEscalationMode::Yolo,
        "Yolo",
        "No review or confirmation",
    ),
];

pub(in crate::core_client) const REVIEW_FALLBACK: &str =
    "Ask me when automatic review denies a call";
pub(in crate::core_client) const REVIEW_FALLBACK_HELP: &str =
    "Only used in Auto mode. Your choice is kept when you switch modes.";
pub(in crate::core_client) const YOLO_WARNING: &str = "Yolo runs shell commands without the sandbox, and web_fetch and web_search without NetworkGuard's HTTPS and address checks, with no review. Tool policy Deny, size limits and credential checks still apply.";

/// The short name of a mode, as the composer shows it.
pub(in crate::core_client) fn review_mode_name(mode: SandboxEscalationMode) -> &'static str {
    REVIEW_MODES
        .iter()
        .find(|(candidate, ..)| *candidate == mode)
        .map_or("", |(_, name, _)| name)
}

/// The four modes and the fallback box over `value`; says whether the person clicked one, a
/// mode already in force included (it still pins a thread to it).
pub(in crate::core_client) fn review_choices(
    ui: &mut egui::Ui,
    value: &mut SandboxEscalationFeature,
) -> bool {
    let mut changed = false;
    for (mode, name, help) in REVIEW_MODES {
        let text = format!("{name} \u{2014} {help}");
        let text = if mode == SandboxEscalationMode::Yolo {
            egui::RichText::new(text).color(palette().WARNING_FG)
        } else {
            egui::RichText::new(text)
        };
        if ui.add(radio(value.mode == mode, text)).clicked() {
            value.mode = mode;
            changed = true;
        }
    }
    if value.mode == SandboxEscalationMode::Yolo {
        ui.label(muted(YOLO_WARNING));
    }
    let auto = value.mode == SandboxEscalationMode::Auto;
    let mut fallback = value.escalate_to_user_on_deny;
    let response = ui
        .add_enabled(auto, egui::Checkbox::new(&mut fallback, REVIEW_FALLBACK))
        .on_disabled_hover_text(REVIEW_FALLBACK_HELP);
    if response.changed() {
        value.escalate_to_user_on_deny = fallback;
        changed = true;
    }
    changed
}

fn sandbox_review_card(
    ui: &mut egui::Ui,
    options: &mut FeatureOptions,
    editable: bool,
    tool_sandbox: Option<ToolSandbox>,
) {
    let Some(draft) = &mut options.draft else {
        return;
    };
    let escalation = &mut draft.escalation;
    card(
        ui,
        (icons::SHIELD, "Sandbox review"),
        false,
        (
            "Default for every thread",
            "How a call that needs to leave the sandbox is reviewed. A thread can set its own from the shield in its composer.",
        ),
        None,
        editable,
        |ui| {
            sandbox_level_note(ui, tool_sandbox);
            review_choices(ui, escalation);
        },
    );
}

fn pull_request_card(
    ui: &mut egui::Ui,
    options: &mut FeatureOptions,
    restart: bool,
    editable: bool,
) {
    let Some(draft) = &mut options.draft else {
        return;
    };
    let polling_open = &mut options.polling_open;
    let pr = &mut draft.pull_requests;
    let mut enabled = pr.enabled;
    card(
        ui,
        (icons::LINK, "Pull request view"),
        restart,
        (
            "CI and review state above the conversation",
            "Track the CI and review state of the pull request linked to a thread. Uses the GitHub CLI (gh).",
        ),
        Some(&mut enabled),
        editable,
        |ui| {
            if !pr.enabled {
                return;
            }
            ui.add_space(SP_1);
            option_row(
                ui,
                ("Auto-fix notifications", "Auto-fix notifications"),
                "The global switch for automatic fix notifications. Each pull request still needs its own opt-in.",
                &mut pr.auto_fix_enabled,
            );
            option_row(
                ui,
                (
                    "Use PR state in escalation review",
                    "Use PR state in escalation review",
                ),
                "Include the fetched pull request state when a permission escalation is reviewed.",
                &mut pr.include_in_review,
            );
            let summary = format!(
                "pending {}s \u{b7} stable {}s \u{b7} timeout {}s",
                pr.pending_poll_seconds, pr.stable_poll_seconds, pr.timeout_seconds
            );
            let arrow = if *polling_open {
                icons::CARET_DOWN
            } else {
                icons::CARET_RIGHT
            };
            let heading = if *polling_open {
                format!("{arrow} Polling")
            } else {
                format!("{arrow} Polling   {summary}")
            };
            let header = ui.add(egui::Button::new(heading).frame(false));
            accessible(&header, "Polling");
            if header.clicked() {
                *polling_open = !*polling_open;
            }
            if *polling_open {
                ui.horizontal_wrapped(|ui| {
                    poll_pair(ui, "Pending", "Check pending pull requests every", |ui| {
                        number(
                            ui,
                            &mut pr.pending_poll_seconds,
                            5..=3_600,
                            "Pending poll seconds",
                            " s",
                        );
                    });
                    poll_pair(ui, "Stable", "Check stable pull requests every", |ui| {
                        number(
                            ui,
                            &mut pr.stable_poll_seconds,
                            30..=86_400,
                            "Stable poll seconds",
                            " s",
                        );
                    });
                    poll_pair(ui, "Timeout", "Give up one fetch after", |ui| {
                        number(
                            ui,
                            &mut pr.timeout_seconds,
                            1..=300,
                            "Fetch timeout seconds",
                            " s",
                        );
                    });
                });
            }
        },
    );
    pr.enabled = enabled;
}

fn web_tools_card(ui: &mut egui::Ui, options: &mut FeatureOptions, restart: bool, editable: bool) {
    // Only a running value that differs from the saved one is worth a line; the draft being
    // edited is not compared.
    let now = options
        .view
        .as_ref()
        .filter(|view| view.running.agent_web_tools != view.saved.agent_web_tools)
        .map(|view| view.running.agent_web_tools);
    let Some(draft) = &mut options.draft else {
        return;
    };
    card(
        ui,
        (icons::GLOBE, "Agent web tools"),
        restart,
        (
            "Web search and fetch for allowed roles",
            "Each call still follows the tool policy. A run that already started keeps the tools it was sent.",
        ),
        Some(&mut draft.web_tools),
        editable,
        |ui| {
            if let Some(now) = now {
                ui.label(muted(format!("Now: {}", if now { "on" } else { "off" })));
            }
        },
    );
}

fn idle_compaction_card(
    ui: &mut egui::Ui,
    options: &mut FeatureOptions,
    restart: bool,
    editable: bool,
) {
    let compaction_enabled = options
        .view
        .as_ref()
        .is_none_or(|view| view.saved.idle_compaction.compaction_enabled);
    let Some(draft) = &mut options.draft else {
        return;
    };
    card(
        ui,
        (icons::MOON, "Idle compaction"),
        restart,
        (
            "Compact idle threads before the cache expires",
            "Starts only after a minute idle, counted from the last request. Set the delay per provider and model in Model Settings › Compaction.",
        ),
        Some(&mut draft.idle_enabled),
        editable,
        |ui| {
            if !compaction_enabled {
                ui.label(muted(icons::with_icon(
                    icons::INFO,
                    "Compaction is off in Config file",
                )));
            }
        },
    );
}

/// The address the core serves on, for a person to open or copy.
fn local_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// A muted line with a button at its end.
fn line_with_button(
    ui: &mut egui::Ui,
    text: egui::RichText,
    button: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> egui::Response {
    ui.horizontal_wrapped(|ui| {
        ui.label(text);
        button(ui)
    })
    .inner
}

/// Web access: the switch, the port and host names the core listens for, and what it serves now.
/// Origins are edited in the Config file only; the card shows how many there are.
fn web_access_card(
    ui: &mut egui::Ui,
    view: &FeatureSettingsView,
    options: &mut FeatureOptions,
    (restart, editable, dirty): (bool, bool, bool),
    action: &mut Option<Action>,
) {
    let status = view.web_access.clone();
    let saved = &view.saved.web_access;
    let Some(draft) = &mut options.draft else {
        return;
    };
    let web = &mut draft.web;
    let mut enabled = web.enabled;
    let forced = status.as_ref().is_some_and(|status| status.forced);
    card(
        ui,
        (icons::BROADCAST, "Web access"),
        restart,
        (
            "Use evorch from a browser",
            "Serves the Web UI on this machine (127.0.0.1). Other devices reach it through Tailscale Serve. Allowed origins are set in Config file.",
        ),
        Some(&mut enabled),
        editable,
        |ui| {
            if web.enabled {
                ui.horizontal(|ui| {
                    let label = ui.label(muted("Port"));
                    let port = ui.add(
                        egui::DragValue::new(&mut web.port)
                            .range(1024..=65_535)
                            .clamp_existing_to_range(false),
                    );
                    accessible(&port, "Port");
                    port.labelled_by(label.id);
                    ui.label(muted("1024\u{2013}65535"));
                });
                if saved.allowed_hosts.is_some() {
                    let label = ui.label(muted("Allowed host names"));
                    ui.add(
                        egui::TextEdit::singleline(&mut web.hosts)
                            .hint_text("localhost only")
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(label.id);
                    ui.label(muted("Comma-separated. Empty allows localhost only."));
                } else if line_with_button(
                    ui,
                    muted(format!(
                        "Allowed host names: {} in Config file",
                        saved.allowed_hosts_count
                    )),
                    open_config_button,
                )
                .clicked()
                {
                    *action = Some(Action::OpenConfigFile);
                }
                if saved.allowed_origins_count > 0
                    && line_with_button(
                        ui,
                        muted(format!(
                            "Allowed origins: {} in Config file",
                            saved.allowed_origins_count
                        )),
                        open_config_button,
                    )
                    .clicked()
                {
                    *action = Some(Action::OpenConfigFile);
                }
            }
            if web.enabled || forced {
                web_status_lines(ui, status.as_ref(), web.enabled, dirty, action);
            }
            if forced {
                ui.label(muted("Forced on by --web."));
            }
        },
    );
    web.enabled = enabled;
}

fn open_config_button(ui: &mut egui::Ui) -> egui::Response {
    let open = ui.add(egui::Button::new(icons::with_icon(
        icons::FILE_TEXT,
        "Open Config file",
    )));
    accessible(&open, "Open Config file");
    open
}

/// What the core serves now, and why it does not serve what was saved.
fn web_status_lines(
    ui: &mut egui::Ui,
    status: Option<&WebAccessStatus>,
    switch_on: bool,
    dirty: bool,
    action: &mut Option<Action>,
) {
    let Some(status) = status else {
        return;
    };
    let warning = |text: String| {
        egui::RichText::new(icons::with_icon(icons::WARNING, text)).color(palette().WARNING_FG)
    };
    if let Some(failure) = &status.failure {
        let text = match status.listening_port {
            Some(port) => format!("Still on {port}: {failure}"),
            None => format!("Not serving: {failure}"),
        };
        let retry = line_with_button(ui, warning(text), |ui| {
            let retry = ui.add_enabled(
                !dirty,
                egui::Button::new(icons::with_icon(icons::ARROW_CLOCKWISE, "Retry")),
            );
            accessible(&retry, "Retry");
            if dirty {
                retry.on_disabled_hover_text("Save or discard your changes first")
            } else {
                retry
            }
        });
        if retry.clicked() {
            *action = Some(Action::RetryWeb);
        }
    }
    match status.listening_port {
        Some(port) => {
            let url = local_url(port);
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Serving at {url}"));
                copy_id_button(ui, "Copy address", &url);
            });
        }
        None if status.failure.is_none() && switch_on && dirty => {
            ui.label(muted(icons::with_icon(
                icons::CIRCLE,
                "Not serving \u{b7} Save to start",
            )));
        }
        None => {}
    }
}

fn browser_card(ui: &mut egui::Ui, options: &mut FeatureOptions, restart: bool, editable: bool) {
    let Some(draft) = &mut options.draft else {
        return;
    };
    let browser = &mut draft.browser;
    let mut enabled = browser.enabled;
    card(
        ui,
        (icons::EYE, "Agent browser"),
        restart,
        (
            "Let agents operate a browser",
            "Registered when a Chromium or Chrome executable is found.",
        ),
        Some(&mut enabled),
        editable,
        |ui| {
            let browser_on = browser.enabled;
            ui.add_enabled_ui(browser_on, |ui| {
                let label = ui.label(muted("Browser executable"));
                let executable = ui.add(
                    egui::TextEdit::singleline(&mut browser.executable)
                        .hint_text("Auto-detect")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(label.id);
                // Off because the browser is, or only because a save is under way.
                let reason = if browser_on {
                    "Saving…"
                } else {
                    "Turn on the browser to set this"
                };
                executable
                    .on_hover_text("CHROME \u{2192} PATH")
                    .on_disabled_hover_text(reason);
                ui.horizontal(|ui| {
                    ui.label("Open tabs, all runs");
                    number(ui, &mut browser.max_pages, 1..=1024, "Open tabs, all runs", "");
                    ui.label("Tabs per run");
                    number(ui, &mut browser.max_tabs, 1..=1024, "Tabs per run", "");
                });
                option_row(
                    ui,
                    ("Click by screenshot position", "Coordinate clicks"),
                    "Also register browser_click_at, which clicks at coordinates read from a screenshot.",
                    &mut browser.coordinate_actions,
                );
            });
        },
    );
    browser.enabled = enabled;
}

fn cleanup_card(ui: &mut egui::Ui, options: &mut FeatureOptions, restart: bool, editable: bool) {
    let Some(draft) = &mut options.draft else {
        return;
    };
    let (archive, closed_lanes, delete) = (
        &mut draft.archive,
        &mut draft.closed_lanes,
        &mut draft.delete,
    );
    card(
        ui,
        (icons::ARCHIVE, "Thread cleanup"),
        restart,
        (
            "Pinned, eval and running threads are kept; when enabled, closed lanes are archived regardless",
            "Deletion is confirmed when the core starts, and while it runs when nothing else is working on the thread.",
        ),
        None,
        editable,
        |ui| {
            step_row(
                ui,
                archive,
                "Archive threads inactive for",
                "days",
                "Archive inactive threads",
            );
            step_row(
                ui,
                closed_lanes,
                "Archive closed lanes after",
                "days",
                "Archive closed lanes",
            );
            step_row(
                ui,
                delete,
                "Delete archived threads after",
                "days",
                "Delete archived threads",
            );
        },
    );
}

fn band(ui: &mut egui::Ui, view: &FeatureSettingsView) {
    if view.restart_pending.is_empty() {
        return;
    }
    let names: Vec<_> = view
        .restart_pending
        .iter()
        .map(|s| section_name(*s))
        .collect();
    soft_frame(palette().WARNING_SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(icons::ARROWS_CLOCKWISE).color(palette().WARNING_FG));
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("{}: restart to apply", joined(&names)))
                        .color(palette().WARNING_FG),
                )
                .sense(egui::Sense::hover()),
            )
            .on_hover_text(
                "A core restart applies the saved values; work in progress stops at a safe point and continues in the new core.",
            );
        });
    });
}

fn draw_modal(
    egui_ctx: &egui::Context,
    options: &mut FeatureOptions,
    cloud: &mut CloudToken,
    busy: bool,
    tool_sandbox: Option<ToolSandbox>,
) -> Option<Action> {
    let mut action = None;
    let window = egui_ctx.viewport_rect().size();
    let size = egui::vec2(
        (window.x - MODAL_MARGIN * 2.0).clamp(0.0, MODAL_WIDTH),
        (window.y - MODAL_MARGIN * 2.0).clamp(0.0, MODAL_MAX_HEIGHT),
    );
    let modal = egui::Modal::new(egui::Id::unique("feature-options"))
        .backdrop_color(palette().OVERLAY)
        .frame(surface_frame(palette().SURFACE_RAISED).inner_margin(egui::Margin::ZERO))
        .show(egui_ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
            let (frame, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            let header = egui::Rect::from_min_size(frame.min, egui::vec2(size.x, HEADER_HEIGHT));
            let footer = egui::Rect::from_min_max(
                egui::pos2(frame.min.x, (frame.max.y - FOOTER_HEIGHT).max(header.max.y)),
                frame.max,
            );
            let body = egui::Rect::from_min_max(
                egui::pos2(frame.min.x, header.max.y),
                egui::pos2(frame.max.x, footer.min.y),
            );
            let line = egui::Stroke::new(1.0, palette().BORDER);
            ui.painter().hline(frame.x_range(), header.max.y, line);
            ui.painter().hline(frame.x_range(), footer.min.y, line);
            draw_header(ui, header, busy, &mut action);
            draw_body(ui, body, options, cloud, busy, &mut action, tool_sandbox);
            draw_footer(ui, footer, options, busy, &mut action);
        });
    if !busy && modal.should_close() && action.is_none() {
        action = Some(Action::Close);
    }
    action
}

fn region(ui: &mut egui::Ui, rect: egui::Rect, layout: egui::Layout) -> egui::Ui {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
    child
}

fn draw_header(ui: &mut egui::Ui, rect: egui::Rect, busy: bool, action: &mut Option<Action>) {
    let mut header = region(
        ui,
        rect.shrink2(egui::vec2(SP_4, 0.0)),
        egui::Layout::right_to_left(egui::Align::Center),
    );
    header.add_enabled_ui(!busy, |ui| {
        if icon_button(ui, icons::X, "Close").clicked() {
            *action = Some(Action::Close);
        }
    });
    header.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.label(egui::RichText::new(icons::SLIDERS_HORIZONTAL).size(FONT_ICON));
        ui.label(h3("Features"));
    });
}

fn draw_body(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    options: &mut FeatureOptions,
    cloud: &mut CloudToken,
    busy: bool,
    action: &mut Option<Action>,
    tool_sandbox: Option<ToolSandbox>,
) {
    let mut body = region(
        ui,
        rect.shrink2(egui::vec2(SP_4, SP_3)),
        egui::Layout::top_down(egui::Align::Min),
    );
    let Some(view) = options.view.clone() else {
        body.label("Loading settings\u{2026}");
        if !options.status.is_empty() {
            body.label(&options.status);
        }
        return;
    };
    if let Some(problem) = view.problem {
        body.colored_label(palette().WARNING_FG, problem_label(problem));
        body.label(muted(
            "Fix the settings file in the Config file tab, then open Features again.",
        ));
        return;
    }
    let dirty = options.dirty();
    egui::ScrollArea::vertical()
        .id_salt("feature-options-body")
        .auto_shrink([false, false])
        .show(&mut body, |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                band(ui, &view);
                let pending = |section| view.restart_pending.contains(&section);
                sandbox_review_card(ui, options, !busy, tool_sandbox);
                pull_request_card(ui, options, pending(FeatureSection::PullRequests), !busy);
                web_tools_card(ui, options, pending(FeatureSection::AgentWebTools), !busy);
                run_js_card(
                    ui,
                    &view,
                    options,
                    (pending(FeatureSection::RunJs), !busy),
                    action,
                );
                browser_card(ui, options, true, !busy);
                cleanup_card(ui, options, true, !busy);
                idle_compaction_card(ui, options, pending(FeatureSection::IdleCompaction), !busy);
                web_access_card(
                    ui,
                    &view,
                    options,
                    (pending(FeatureSection::WebAccess), !busy, dirty),
                    action,
                );
                if let Some(asked) = cloud_card(ui, cloud) {
                    *action = Some(Action::Cloud(asked));
                }
            });
        });
}

fn draw_footer(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    options: &FeatureOptions,
    busy: bool,
    action: &mut Option<Action>,
) {
    let mut footer = region(
        ui,
        rect.shrink2(egui::vec2(SP_4, 0.0)),
        egui::Layout::right_to_left(egui::Align::Center),
    );
    if options.confirm_close {
        if footer.button("Keep editing").clicked() {
            *action = Some(Action::KeepEditing);
        }
        if footer.button("Discard and close").clicked() {
            *action = Some(Action::DiscardAndClose);
        }
        footer.colored_label(palette().WARNING_FG, "Discard unsaved changes and close?");
        return;
    }
    let changes = match (&options.draft, &options.view) {
        (Some(draft), Some(view)) => draft.changes(&view.saved),
        _ => 0,
    };
    footer.add_enabled_ui(changes > 0 && !busy, |ui| {
        let save = primary_button(ui, icons::with_icon(icons::FLOPPY_DISK, "Save"));
        accessible(&save, "Save");
        if save.clicked() {
            *action = Some(Action::Save);
        }
        let discard = ui.button(icons::with_icon(icons::ARROW_COUNTER_CLOCKWISE, "Discard"));
        accessible(&discard, "Discard");
        if discard.clicked() {
            *action = Some(Action::Discard);
        }
    });
    footer.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        if busy {
            ui.label(muted("Saving\u{2026}"));
        } else if !options.status.is_empty() {
            let warning = options.status.starts_with("Saved, but")
                || options.status.starts_with("Web access could not");
            let status = egui::RichText::new(options.status.as_str());
            let status = if warning {
                status.color(palette().WARNING_FG)
            } else {
                status
            };
            ui.add(egui::Label::new(status).truncate())
                .on_hover_text(&options.status);
        } else if changes > 0 {
            ui.label(
                egui::RichText::new(icons::with_icon(
                    icons::INFO,
                    format!(
                        "{changes} unsaved change{}",
                        if changes == 1 { "" } else { "s" }
                    ),
                ))
                .color(palette().WARNING_FG),
            );
        }
    });
}

#[cfg(test)]
mod web_draft_tests {
    use super::*;

    fn saved(port: u16, hosts: Option<&[&str]>) -> WebAccessFeature {
        WebAccessFeature {
            enabled: true,
            port,
            allowed_hosts: hosts.map(|hosts| hosts.iter().map(|h| (*h).to_owned()).collect()),
            allowed_hosts_count: 0,
            allowed_origins_count: 0,
        }
    }

    // Given: a saved port 0 (any port), which the port field's range does not hold
    // When: a draft is made from it and nothing is touched
    // Then: the draft is not an edit
    #[test]
    fn a_draft_of_what_is_saved_changes_nothing_even_for_port_zero() {
        for web in [
            saved(0, Some(&[])),
            saved(7878, Some(&["a.test", "b.test"])),
        ] {
            let draft = WebDraft::of(&web);
            assert_eq!(draft.patch(&web), None);
            assert_eq!(draft.changes(&web), 0);
        }
    }

    // Given: a host box typed with spaces, empty items and the saved names
    // When: it is compared with the saved list
    // Then: only a real difference makes a patch, and a patch names only the keys that differ
    #[test]
    fn hosts_are_compared_as_names_and_only_changed_keys_are_named() {
        let web = saved(7878, Some(&["a.test", "b.test"]));
        let mut draft = WebDraft::of(&web);
        draft.hosts = " a.test ,, b.test ,".into();
        assert_eq!(draft.patch(&web), None);
        draft.hosts = "a.test".into();
        draft.port = 9000;
        let patch = draft.patch(&web).unwrap();
        assert_eq!(patch.enabled, None);
        assert_eq!(patch.port, Some(9000));
        assert_eq!(patch.allowed_hosts, Some(vec!["a.test".to_owned()]));
        assert!(!patch.retry);
        assert_eq!(draft.changes(&web), 2);
    }

    // Given: a saved list the view did not carry
    // When: the draft's text box is whatever
    // Then: the hosts are never sent
    #[test]
    fn an_omitted_host_list_is_never_sent() {
        let web = saved(7878, None);
        let mut draft = WebDraft::of(&web);
        draft.hosts = "typed.test".into();
        assert_eq!(draft.patch(&web), None);
        draft.enabled = false;
        assert_eq!(draft.patch(&web).unwrap().allowed_hosts, None);
    }
}

#[cfg(test)]
mod applies_chip_tests {
    use super::*;
    use crate::theme::style::{
        ThemePreset, install_preset,
        tests::{contrast_ratio, drawn_colors},
        visuals_for,
    };

    // Given: every preset
    // When: the "Applies now" chip is drawn on a card
    // Then: its text reads at 4.5:1 on the chip, and in Graphite and High Contrast the text
    // selection highlight shows at 3:1 on it
    #[test]
    fn the_applies_now_chip_keeps_its_text_and_the_selection_visible() {
        for preset in ThemePreset::ALL {
            let mut harness = egui_kittest::Harness::builder()
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    install_preset(ui.ctx(), preset);
                    soft_frame(palette().SURFACE).show(ui, |ui| chip(ui, Chip::Applies));
                });
            harness.run_steps(3);
            let (text, under) = drawn_colors(&harness, "Applies now", preset.palette().CANVAS);
            let ratio = contrast_ratio(text, under);
            assert!(ratio >= 4.5, "{preset:?} text: {ratio}");
            // Tokyo Night and Catppuccin Mocha select with a quiet row colour.
            if matches!(preset, ThemePreset::Graphite | ThemePreset::HighContrast) {
                let ratio = contrast_ratio(visuals_for(preset).selection.bg_fill, under);
                assert!(ratio >= 3.0, "{preset:?} highlight: {ratio}");
            }
        }
    }
}

#[cfg(test)]
mod closed_lane_step_tests {
    use super::*;

    // Given: closed-lane archiving saved as off (0)
    // When: the step is made for the screen and then switched on
    // Then: it is off with 1 day shown, and switching it on writes 1 day, not the 7 of the others
    #[test]
    fn turning_closed_lane_archiving_on_from_off_writes_one_day() {
        let mut step = Step::of_or(0, 1);
        assert!(!step.on);
        assert_eq!(step.wire(), 0);
        step.on = true;
        assert_eq!(step.wire(), 1);
        assert_eq!(Step::of_or(3, 1).wire(), 3);
        assert_eq!(Step::of(0).days, DEFAULT_DAYS);
    }
}
