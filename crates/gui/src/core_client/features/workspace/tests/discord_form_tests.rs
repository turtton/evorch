//! The Discord form of Project settings, driven end to end in one harness: the real
//! workspace feature draws the real dialog, a small fake core answers what the feature sends
//! (queries, commands, operation ends), and the checks are on what the person sees and on what
//! left the feature. No real token, Discord or keyring is involved; the "token" is a marker.
use super::discord_tests::{answer, binding, capture};
use super::*;
use crate::core_client::features::{FeatureAction, FeatureRequest};
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::{
    commands::{CommandReply, CommandResult},
    errors::ErrorCode,
    ids::OperationId,
    namespaces::{
        auth::{
            AuthCommand, AuthOperationKind, AuthOperationView, AuthQuery, AuthReply, AuthResult,
            DiscordTokenState, ProjectDiscordCredential,
        },
        settings::{
            DiscordBindingSettings, DiscordBindingStatus, DiscordChannelSettings,
            DiscordConnectionState, DiscordDefinition, DiscordGuildSettings, DiscordReplyState,
            ProjectDiscordSettingsReply, ProjectDiscordSettingsView, SaveProjectDiscordSettings,
            SettingsOperationKind, SettingsOperationView, SettingsRevision,
        },
    },
    operation::{OperationState, OperationView},
};

const MARKER: &str = "SECRETMARKER-4f2a9c";

fn token_of(bot: &str) -> String {
    format!("FAKE.{bot}.{MARKER}")
}

fn bot_of(token: &str) -> String {
    token.split('.').nth(1).unwrap_or_default().to_owned()
}

fn revision(n: u8) -> SettingsRevision {
    SettingsRevision::from_bytes(&[n; 32])
}

fn operation(id: &OperationId, state: OperationState) -> OperationView {
    OperationView {
        operation_id: id.clone(),
        state,
        revision: Revision(1),
        result: None,
    }
}

fn failed(code: ErrorCode) -> OperationState {
    OperationState::Failed { code }
}

fn bound(enabled: bool, consent: bool) -> DiscordBindingSettings {
    DiscordBindingSettings {
        enabled,
        bot_user_id: "333".into(),
        intake_thread: "intake".into(),
        lead_thread: None,
        guilds: vec![DiscordGuildSettings {
            guild_id: "111".into(),
            quarantine_role_id: None,
            channels: vec![DiscordChannelSettings {
                channel_id: "222".into(),
                content_disclosure_confirmed: consent,
                auto_reply: false,
                discover_public_threads: false,
                thread_auto_reply: true,
            }],
        }],
        users: 2,
        roles: 1,
    }
}

/// The fake core: what the host would hold and decide, and a log of what reached it.
struct Core {
    rev: u8,
    definition: DiscordDefinition,
    binding: Option<DiscordBindingSettings>,
    account: String,
    /// The other bindings and providers that use the account.
    shared: Vec<String>,
    /// The lists of other users the Store and Remove commands quoted.
    quoted: Vec<Vec<String>>,
    /// The accounts the Store commands named.
    store_accounts: Vec<String>,
    settings_reads: usize,
    credential: DiscordTokenState,
    status: DiscordBindingStatus,
    status_rev: u64,
    unreadable: bool,
    saves: Vec<SaveProjectDiscordSettings>,
    stored: Vec<String>,
    removed: Vec<String>,
    enabled: Vec<bool>,
    refreshes: usize,
    fail_store: Option<&'static str>,
    /// An end event reaches the feature before the reply that names its operation.
    end_first: bool,
    /// The conversations the core judges able to take a hand-off.
    hand_off: Vec<String>,
    /// The core refuses every save with this reason (the intake or the hand-off is not accepted).
    refuse_save: Option<&'static str>,
    /// What the core shows beside the saved guilds: names, sharing, roles.
    hints: Vec<workbench_protocol::namespaces::settings::DiscordGuildHint>,
}

impl Core {
    fn new() -> Self {
        Self {
            rev: 1,
            definition: DiscordDefinition::None,
            binding: None,
            account: "discord-p1abc".into(),
            shared: Vec::new(),
            quoted: Vec::new(),
            store_accounts: Vec::new(),
            settings_reads: 0,
            credential: DiscordTokenState::Missing,
            status: DiscordBindingStatus::NotConfigured,
            status_rev: 1,
            unreadable: false,
            saves: Vec::new(),
            stored: Vec::new(),
            removed: Vec::new(),
            enabled: Vec::new(),
            refreshes: 0,
            fail_store: None,
            end_first: false,
            hand_off: Vec::new(),
            refuse_save: None,
            hints: Vec::new(),
        }
    }

    fn with_binding(enabled: bool, consent: bool) -> Self {
        let mut core = Self::new();
        core.definition = DiscordDefinition::MainFile;
        core.binding = Some(bound(enabled, consent));
        core.credential = DiscordTokenState::Present;
        core.status = binding(DiscordReplyState::Approval, false);
        core
    }

    fn view(&self) -> ProjectDiscordSettingsView {
        ProjectDiscordSettingsView {
            guild_hints: self.hints.clone(),
            revision: revision(self.rev),
            definition: self.definition.clone(),
            binding: self.binding.clone(),
            closed: None,
            account: self.account.clone(),
            shared_with: self.shared.clone(),
            hand_off_candidates: self.hand_off.clone(),
        }
    }

    fn settings_end(
        &self,
        screen: &mut Screen,
        id: &OperationId,
        kind: SettingsOperationKind,
        state: OperationState,
        message: Option<&str>,
        tag: u64,
    ) {
        let view = |state| SettingsOperationView {
            route_append: None,
            operation: operation(id, state),
            kind,
            revision: matches!(state, OperationState::Ready).then(|| revision(self.rev)),
            message: message.map(str::to_owned),
        };
        let reply = |view| {
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Settings(
                SettingsResult::Operation(view),
            ))))
        };
        if self.end_first {
            screen.feature.discord_settings_ended(&view(state));
            screen
                .feature
                .on_reply(tag, reply(view(OperationState::Pending)));
        } else {
            screen
                .feature
                .on_reply(tag, reply(view(OperationState::Pending)));
            screen.feature.discord_settings_ended(&view(state));
        }
    }

    fn auth_end(
        &self,
        screen: &mut Screen,
        id: &OperationId,
        kind: AuthOperationKind,
        state: OperationState,
        message: Option<&str>,
        tag: u64,
    ) {
        let view = |state| AuthOperationView {
            operation: operation(id, state),
            kind,
            profile: None,
            message: message.map(str::to_owned),
        };
        let reply = |view| {
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Auth(
                AuthResult::Operation(view),
            ))))
        };
        screen
            .feature
            .on_reply(tag, reply(view(OperationState::Pending)));
        screen.feature.discord_auth_ended(&view(state));
    }

    fn answer(&mut self, screen: &mut Screen, action: FeatureAction) {
        let tag = action.tag;
        match action.request {
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetProjectDiscordStatus {
                project,
            })) => screen.feature.on_reply(
                tag,
                answer(project.as_str(), self.status_rev, self.status.clone()),
            ),
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetProjectDiscordSettings {
                project,
            })) => {
                self.settings_reads += 1;
                screen.feature.on_reply(
                    tag,
                    FeatureReply::Query(Ok(QueryReply::Settings(
                        SettingsReply::ProjectDiscordSettings(Box::new(
                            ProjectDiscordSettingsReply {
                                project,
                                view: (!self.unreadable).then(|| self.view()),
                            },
                        )),
                    ))),
                );
            }
            FeatureRequest::Query(Query::Auth(AuthQuery::GetProjectDiscordCredential {
                project,
            })) => screen.feature.on_reply(
                tag,
                FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::ProjectDiscordCredential(
                    ProjectDiscordCredential {
                        project,
                        account: self.account.clone(),
                        state: self.credential,
                    },
                )))),
            ),
            FeatureRequest::Command(Command::Auth(command)) => self.auth(screen, command, tag),
            FeatureRequest::Command(Command::Settings(command)) => {
                self.settings(screen, command, tag);
            }
            FeatureRequest::Query(_) => {}
            other @ FeatureRequest::Command(_) => {
                panic!("the form sent something unexpected: {other:?}")
            }
        }
    }

    fn auth(&mut self, screen: &mut Screen, command: AuthCommand, tag: u64) {
        match command {
            AuthCommand::RefreshProjectDiscordCredential(c) => {
                self.refreshes += 1;
                self.auth_end(
                    screen,
                    &c.operation_id,
                    AuthOperationKind::RefreshDiscordCredential,
                    OperationState::Ready,
                    None,
                    tag,
                );
            }
            AuthCommand::StoreProjectDiscordToken(c) => {
                self.quoted.push(c.shared_with.clone());
                self.store_accounts.push(c.account.clone());
                let token = c.value.expose().to_owned();
                self.stored.push(token.clone());
                let (state, message) = if let Some(message) = self.fail_store {
                    (failed(ErrorCode::InvalidRequest), Some(message))
                } else if self
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.bot_user_id != bot_of(&token))
                {
                    (
                        failed(ErrorCode::InvalidRequest),
                        Some(
                            "that token belongs to another bot than this project's binding; nothing was changed. To use another bot, edit the binding in the Config file",
                        ),
                    )
                } else {
                    self.credential = DiscordTokenState::Present;
                    (OperationState::Ready, None)
                };
                if matches!(state, OperationState::Failed { .. }) {
                    // A refused token is not kept.
                    self.stored.pop();
                    self.stored.push(format!("refused:{}", bot_of(&token)));
                }
                self.auth_end(
                    screen,
                    &c.operation_id,
                    AuthOperationKind::StoreDiscordToken,
                    state,
                    message,
                    tag,
                );
            }
            AuthCommand::RemoveProjectDiscordToken(c) => {
                self.quoted.push(c.shared_with.clone());
                let ok = c.account == self.account && c.shared_with == self.shared;
                if ok {
                    self.removed.push(c.account.clone());
                    self.credential = DiscordTokenState::Missing;
                }
                self.auth_end(
                    screen,
                    &c.operation_id,
                    AuthOperationKind::RemoveDiscordToken,
                    if ok {
                        OperationState::Ready
                    } else {
                        failed(ErrorCode::InvalidRequest)
                    },
                    None,
                    tag,
                );
            }
            other => panic!("unexpected auth command {other:?}"),
        }
    }

    fn settings(&mut self, screen: &mut Screen, command: SettingsCommand, tag: u64) {
        match command {
            SettingsCommand::SaveProjectDiscordSettings(c) => {
                let (state, message) = self.save(&c);
                self.saves.push(c.clone());
                self.settings_end(
                    screen,
                    &c.operation_id,
                    SettingsOperationKind::SaveProjectDiscordSettings,
                    state,
                    message,
                    tag,
                );
            }
            SettingsCommand::SetProjectDiscordEnabled(c) => {
                let (state, message) = if c.expected_revision != revision(self.rev) {
                    (failed(ErrorCode::StaleRevision), None)
                } else if matches!(self.definition, DiscordDefinition::IncludedFiles { .. }) {
                    (failed(ErrorCode::InvalidRequest), Some("read-only"))
                } else if let Some(binding) = &mut self.binding {
                    if c.enabled
                        && !binding
                            .guilds
                            .iter()
                            .flat_map(|guild| guild.channels.iter())
                            .all(|channel| channel.content_disclosure_confirmed)
                    {
                        (
                            failed(ErrorCode::InvalidRequest),
                            Some("confirm the disclosure first"),
                        )
                    } else {
                        binding.enabled = c.enabled;
                        self.enabled.push(c.enabled);
                        self.rev += 1;
                        (OperationState::Ready, None)
                    }
                } else {
                    (failed(ErrorCode::InvalidRequest), Some("no binding"))
                };
                self.settings_end(
                    screen,
                    &c.operation_id,
                    SettingsOperationKind::SetProjectDiscordEnabled,
                    state,
                    message,
                    tag,
                );
            }
            other => panic!("unexpected settings command {other:?}"),
        }
        self.follow_status(screen);
    }

    /// What the core's own status does after a save: a new binding shows as turned off, and turning
    /// it on or off moves that one fact. The notice makes the feature read the status again.
    fn follow_status(&mut self, screen: &mut Screen) {
        let Some(bound) = &self.binding else {
            return;
        };
        let moved = match &mut self.status {
            DiscordBindingStatus::NotConfigured => {
                self.status = binding(DiscordReplyState::Approval, false);
                true
            }
            DiscordBindingStatus::Binding(view) => {
                let off = view.sources[0].connection == DiscordConnectionState::Disabled;
                if bound.enabled == off {
                    view.sources[0].connection = if bound.enabled {
                        DiscordConnectionState::Connected {
                            verified_at_ms: None,
                        }
                    } else {
                        DiscordConnectionState::Disabled
                    };
                    true
                } else {
                    false
                }
            }
            DiscordBindingStatus::Unobserved { .. } | DiscordBindingStatus::Closed { .. } => false,
        };
        if let (true, DiscordBindingStatus::Binding(view)) = (moved, &mut self.status)
            && !bound.enabled
        {
            view.sources[0].connection = DiscordConnectionState::Disabled;
        }
        if moved {
            self.status_rev += 1;
            screen.feature.discord_changed("p", self.status_rev);
        }
    }

    fn save(&mut self, c: &SaveProjectDiscordSettings) -> (OperationState, Option<&'static str>) {
        if let Some(reason) = self.refuse_save {
            return (failed(ErrorCode::InvalidRequest), Some(reason));
        }
        if c.expected_revision != revision(self.rev) {
            return (failed(ErrorCode::StaleRevision), None);
        }
        if matches!(self.definition, DiscordDefinition::IncludedFiles { .. }) {
            return (failed(ErrorCode::InvalidRequest), Some("read-only"));
        }
        match &mut self.binding {
            Some(binding) => {
                binding.intake_thread = c.intake_thread.clone();
                binding.lead_thread = c.lead_thread.clone();
                binding.guilds = c.guilds.clone();
            }
            None => {
                if self.credential != DiscordTokenState::Present {
                    return (
                        failed(ErrorCode::InvalidRequest),
                        Some("store a token first"),
                    );
                }
                self.binding = Some(DiscordBindingSettings {
                    enabled: false,
                    bot_user_id: "333".into(),
                    intake_thread: c.intake_thread.clone(),
                    lead_thread: c.lead_thread.clone(),
                    guilds: c.guilds.clone(),
                    users: 0,
                    roles: 0,
                });
                self.definition = DiscordDefinition::MainFile;
            }
        }
        self.rev += 1;
        (OperationState::Ready, None)
    }
}

fn open_form(width: f32) -> egui_kittest::Harness<'static, Screen> {
    let mut cache = Cache::default();
    cache.projects.insert("p".into(), project("p", "evorch"));
    cache.projects.insert("q".into(), project("q", "dotnix"));
    let mut harness = egui_kittest::Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width, 3600.0))
        .build_ui_state(
            draw,
            Screen {
                feature: WorkspaceFeature::default(),
                cache,
                selection: showing(None),
                frame: crate::core_client::features::FeatureFrame::default(),
                data: crate::core_client::features::DataInbox::default(),
                invisible: false,
            },
        );
    give_access(harness.state_mut());
    harness.state_mut().feature.dialog = Some(Dialog::Settings(ProjectId::new("p").unwrap()));
    harness
}

/// What a new connection reads again before the settings can be drawn.
fn give_access(screen: &mut Screen) {
    use workbench_protocol::namespaces::workspace::{ProjectAccessView, TrustLevel};
    for (id, root) in [("p", "/src/evorch"), ("q", "/src/dotnix")] {
        screen.feature.model.access.insert(
            id.into(),
            ProjectAccessView {
                project: ProjectId::new(id).unwrap(),
                name: id.into(),
                root: root.into(),
                trust: TrustLevel::Approved,
                allowed_directories: Vec::new(),
                revision: Revision(1),
            },
        );
    }
}

/// Runs frames, answering what the feature sends, until it asks for nothing more.
fn serve(harness: &mut egui_kittest::Harness<'static, Screen>, core: &mut Core) {
    for _ in 0..12 {
        harness.run_steps(2);
        let actions = std::mem::take(&mut harness.state_mut().frame.actions);
        if actions.is_empty() {
            // The modal is centered by the size it had one frame ago: let it settle before a click.
            harness.run_steps(4);
            return;
        }
        for action in actions {
            core.answer(harness.state_mut(), action);
        }
    }
    panic!("the form keeps asking");
}

/// Opens the form of a project that has no binding yet, past the empty state.
fn set_up(harness: &mut egui_kittest::Harness<'static, Screen>, core: &mut Core) {
    press(harness, "Set up");
    serve(harness, core);
}

fn opened(core: &mut Core) -> egui_kittest::Harness<'static, Screen> {
    let mut harness = open_form(900.0);
    serve(&mut harness, core);
    harness
}

/// The text field named `label` (its caption is a label of the same name).
fn edit<'a>(
    harness: &'a egui_kittest::Harness<'static, Screen>,
    label: &'a str,
) -> egui_kittest::Node<'a> {
    harness
        .get_all_by_label(label)
        .find(|node| {
            matches!(
                node.accesskit_node().role(),
                egui::accesskit::Role::TextInput | egui::accesskit::Role::PasswordInput
            )
        })
        .unwrap_or_else(|| panic!("no text field {label:?}"))
}

fn type_into(harness: &mut egui_kittest::Harness<'static, Screen>, label: &str, text: &str) {
    edit(harness, label).click();
    harness.run_steps(5);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(2);
    edit(harness, label).type_text(text);
    harness.run_steps(5);
}

/// The button, check box or field whose name contains `label` (not a caption that mentions it).
fn control<'a>(
    harness: &'a egui_kittest::Harness<'static, Screen>,
    label: &'a str,
) -> egui_kittest::Node<'a> {
    use egui::accesskit::Role;
    harness
        .get_all_by_label_contains(label)
        .find(|node| {
            matches!(
                node.accesskit_node().role(),
                Role::Button | Role::CheckBox | Role::TextInput | Role::PasswordInput
            )
        })
        .unwrap_or_else(|| panic!("no control named {label:?}"))
}

fn press(harness: &mut egui_kittest::Harness<'static, Screen>, label: &str) {
    control(harness, label).click();
    // The press lands a frame late and the modal re-centers a frame after its content changed.
    harness.run_steps(5);
}

fn disabled(harness: &egui_kittest::Harness<'static, Screen>, label: &str) -> bool {
    control(harness, label).accesskit_node().is_disabled()
}

/// The state of a stored token: the word `stored` and nothing about where it is kept.
fn stored_shown(harness: &egui_kittest::Harness<'static, Screen>) -> bool {
    let label = crate::theme::icons::with_icon(crate::theme::icons::CHECK_CIRCLE, "stored");
    harness.query_all_by_label(&label).next().is_some()
}

fn shown(harness: &egui_kittest::Harness<'static, Screen>, text: &str) -> bool {
    harness.query_all_by_label_contains(text).next().is_some()
}

/// Every label and value the screen exposes to the accessibility tree.
fn screen_text(harness: &egui_kittest::Harness<'static, Screen>) -> String {
    let mut all = String::new();
    for node in harness.root().children_recursive() {
        let node = node.accesskit_node();
        all.push_str(node.label().as_deref().unwrap_or_default());
        all.push('\n');
        all.push_str(node.value().as_deref().unwrap_or_default());
        all.push('\n');
    }
    all
}

fn text_value(harness: &egui_kittest::Harness<'static, Screen>, label: &str) -> String {
    edit(harness, label)
        .accesskit_node()
        .value()
        .unwrap_or_default()
        .to_owned()
}

// Given: a project with no binding, an empty keyring and a window of the settings
// When: the owner presses Set up, stores a token, fills the fields, saves and turns Enabled on
// Then: the token goes to the core once and is gone from the field, the bot ID appears read-only
//       from what the core resolved, Save is disabled until the token is stored and the fields
//       are valid, the first save has automatic replies off and Enabled is a separate save
#[test]
fn a_first_setup_stores_the_token_then_saves_disabled_then_enables() {
    let mut core = Core::new();
    let mut harness = opened(&mut core);
    harness.get_by_label("Set up");
    capture(&mut harness, "discord-form-empty");
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    assert!(disabled(&harness, "Save Discord settings"));
    assert!(disabled(&harness, "Enabled"), "nothing is saved to turn on");
    assert!(disabled(&harness, "Store"), "no token typed");

    type_into(&mut harness, "Guild ID", "111");
    type_into(&mut harness, "Channel ID", "222");
    type_into(&mut harness, "Thread ID", "intake-1");
    press(&mut harness, "accept that text");
    assert!(
        disabled(&harness, "Save Discord settings"),
        "the bot's token is not stored yet"
    );
    harness.get_by_label_contains("Store the bot token first");

    type_into(&mut harness, "Bot token", &token_of("333"));
    assert!(!disabled(&harness, "Store"));
    capture(&mut harness, "discord-form-token-typed");
    press(&mut harness, "Store");
    serve(&mut harness, &mut core);
    assert_eq!(core.stored, [token_of("333")]);
    assert_eq!(harness.state().feature.discord_form.token_text(), "");
    assert!(stored_shown(&harness));
    let text = screen_text(&harness);
    assert!(!text.contains(MARKER));
    assert!(
        !text.contains("keyring") && !text.contains("discord-p1abc"),
        "the token's place is never shown"
    );
    assert!(
        !disabled(&harness, "Save Discord settings"),
        "typed fields and a stored token"
    );
    capture(&mut harness, "discord-form-token-stored");

    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    let [save] = core.saves.as_slice() else {
        panic!("{:?}", core.saves)
    };
    assert_eq!(
        (
            save.guilds[0].guild_id.as_str(),
            save.guilds[0].channels[0].channel_id.as_str(),
            save.intake_thread.as_str()
        ),
        ("111", "222", "intake-1")
    );
    let channel = &save.guilds[0].channels[0];
    // A new form shows both automatic replies on and discovery off (ADR 0049 §1).
    assert!(
        channel.content_disclosure_confirmed
            && channel.auto_reply
            && channel.thread_auto_reply
            && !channel.discover_public_threads
    );
    assert_eq!(save.expected_revision, revision(1));
    assert_eq!(text_value(&harness, "Bot user ID"), "333");
    assert!(
        edit(&harness, "Bot user ID").accesskit_node().is_disabled(),
        "the bot's ID is read-only"
    );
    assert_eq!(core.enabled, [] as [bool; 0], "saving never turns it on");
    assert!(!disabled(&harness, "Enabled"));
    assert!(
        disabled(&harness, "Save Discord settings"),
        "nothing changed"
    );
    assert!(
        harness.query_by_label_contains("Not set up").is_none(),
        "the card follows the saved binding (the core's notice made the feature read it again)"
    );
    capture(&mut harness, "discord-form-saved-disabled");

    press(&mut harness, "Enabled");
    serve(&mut harness, &mut core);
    assert_eq!(core.enabled, [true]);
    assert_eq!(core.saves.len(), 1, "Enabled is its own save");
    capture(&mut harness, "discord-form-enabled");
}

// Given: the empty form and two threads of the project in the sidebar
// When: the intake thread is chosen from the list, and then typed
// Then: both write the same field, there is no create button, and what is listed grants nothing:
//       the save carries the ID as text for the core to check
#[test]
fn the_intake_thread_is_chosen_from_the_list_or_typed() {
    let mut core = Core::new();
    let mut harness = opened(&mut core);
    for id in ["work", "chat"] {
        harness
            .state_mut()
            .cache
            .threads
            .insert(id.into(), summary(id, ThreadState::Idle));
    }
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    assert!(!shown(&harness, "New intake thread"));
    harness.get_by_label("Intake thread").click();
    harness.run_steps(3);
    harness.get_all_by_label("work").last().unwrap().click();
    harness.run_steps(3);
    assert_eq!(text_value(&harness, "Thread ID"), "work");
    type_into(&mut harness, "Thread ID", "typed-id");
    assert_eq!(text_value(&harness, "Thread ID"), "typed-id");
}

// Given: a saved binding with a stored token and an empty form of a typed bad ID
// When: an ID with letters is typed
// Then: Save stays disabled and says what an ID is; fixing it enables Save; Discard returns to
//       the saved value
#[test]
fn an_invalid_id_cannot_be_saved_and_discard_restores_the_saved_values() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    assert!(disabled(&harness, "Save Discord settings"));
    type_into(&mut harness, "Guild ID", "x");
    assert!(disabled(&harness, "Save Discord settings"));
    harness.get_by_label_contains("digits only");
    assert!(
        disabled(&harness, "Enabled"),
        "unsaved changes block Enabled"
    );
    assert!(shown(&harness, "Save or discard the changes"));
    press(&mut harness, "Discard");
    assert_eq!(text_value(&harness, "Guild ID"), "111");
    assert!(!disabled(&harness, "Enabled"));
}

// Given: a stored token of the bound bot
// When: Replace is pressed and a token of another bot is stored
// Then: the core refuses it, the old token stays, the field is empty, and the message points to
//       the Config file; a token of the same bot is accepted
#[test]
fn replacing_with_another_bots_token_fails_and_keeps_the_old_one() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    assert!(stored_shown(&harness));
    type_into(&mut harness, "Bot token", &token_of("999"));
    press(&mut harness, "Replace");
    serve(&mut harness, &mut core);
    assert_eq!(core.stored, ["refused:999"]);
    assert_eq!(core.credential, DiscordTokenState::Present);
    harness.get_by_label_contains("The token was not stored");
    harness.get_by_label_contains("edit the binding in the Config file");
    assert!(stored_shown(&harness));
    assert_eq!(harness.state().feature.discord_form.token_text(), "");
    assert!(!screen_text(&harness).contains(MARKER));
    capture(&mut harness, "discord-form-replace-refused");

    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Replace");
    serve(&mut harness, &mut core);
    assert_eq!(
        core.stored.last().map(String::as_str),
        Some(token_of("333").as_str())
    );
    harness.get_by_label_contains("The token is stored");
}

// Given: a stored token
// When: Remove is pressed and then Keep, and later Remove and Remove token
// Then: Keep sends nothing; the confirmed removal names the account the confirmation showed and
//       the form offers a new token afterwards
#[test]
fn removing_the_token_asks_first_and_names_the_account() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    press(&mut harness, "Remove");
    harness.get_by_label_contains("Remove the stored bot token");
    capture(&mut harness, "discord-form-remove-confirm");
    press(&mut harness, "Keep");
    serve(&mut harness, &mut core);
    assert!(core.removed.is_empty());
    press(&mut harness, "Remove");
    press(&mut harness, "Remove token");
    serve(&mut harness, &mut core);
    assert_eq!(core.removed, ["discord-p1abc"]);
    harness.get_by_label_contains("No bot token is stored");
    edit(&harness, "Bot token");
}

// Given: a binding an included file defines
// When: the form is drawn, and a same-bot and another bot's token are stored
// Then: the file is named, the fields, Enabled and Save are read-only or absent, a same-bot token
//       is accepted and another bot's is refused by the core
#[test]
fn an_included_binding_is_read_only_except_for_a_same_bot_token() {
    let mut core = Core::with_binding(true, true);
    core.definition = DiscordDefinition::IncludedFiles {
        files: vec!["config.d/discord.toml".into()],
    };
    let mut harness = opened(&mut core);
    harness.get_by_label_contains("Defined in config.d/discord.toml");
    capture(&mut harness, "discord-form-included");
    assert!(edit(&harness, "Guild ID").accesskit_node().is_disabled());
    assert!(edit(&harness, "Thread ID").accesskit_node().is_disabled());
    assert!(disabled(&harness, "Enabled"));
    harness.get_by_label_contains("Defined in an included file; change it there");
    assert!(!shown(&harness, "Save Discord settings"));

    type_into(&mut harness, "Bot token", &token_of("999"));
    press(&mut harness, "Replace");
    serve(&mut harness, &mut core);
    harness.get_by_label_contains("The token was not stored");
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Replace");
    serve(&mut harness, &mut core);
    harness.get_by_label_contains("The token is stored");
    assert!(core.saves.is_empty() && core.enabled.is_empty());
}

// Given: a saved binding and a field typed
// When: the form has unsaved changes
// Then: Enabled cannot be pressed and the reason is shown; discarding returns it
#[test]
fn unsaved_changes_block_enabled() {
    let mut core = Core::with_binding(true, true);
    let mut harness = opened(&mut core);
    assert!(!disabled(&harness, "Enabled"));
    type_into(&mut harness, "Channel ID", "223");
    assert!(disabled(&harness, "Enabled"));
    assert!(shown(&harness, "Save or discard the changes"));
    press(&mut harness, "Discard");
    assert!(!disabled(&harness, "Enabled"));
}

// Given: a form with a typed draft against revision 1
// When: another window saves (revision 2) and the core says the configuration changed
// Then: the form shows the new values, drops what was typed and says so; a save quoting the old
//       revision is never sent
#[test]
fn a_change_made_elsewhere_replaces_the_draft_instead_of_overwriting_it() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Channel ID", "999");
    core.rev = 2;
    core.binding.as_mut().unwrap().guilds[0].channels[0].channel_id = "444".into();
    harness.state_mut().feature.discord_settings_changed();
    serve(&mut harness, &mut core);
    assert_eq!(text_value(&harness, "Channel ID"), "444");
    harness.get_by_label_contains("changed elsewhere");
    assert!(core.saves.is_empty());
}

// Given: a save that finds the revision moved (two windows)
// When: the core refuses it as stale
// Then: the form says so, shows the current values and the typed draft is gone
#[test]
fn a_stale_save_is_refused_and_the_form_shows_what_is_saved() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Channel ID", "999");
    core.rev = 2;
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    harness.get_by_label_contains("changed elsewhere");
    assert_eq!(text_value(&harness, "Channel ID"), "222");
    assert_eq!(
        core.binding.as_ref().unwrap().guilds[0].channels[0].channel_id,
        "222"
    );
}

// Given: a save whose end arrives before the reply that names its operation
// When: both arrive
// Then: the form settles once and the saved values are shown
#[test]
fn an_end_that_arrives_before_its_reply_still_settles_the_form() {
    let mut core = Core::with_binding(false, true);
    core.end_first = true;
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Channel ID", "999");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(text_value(&harness, "Channel ID"), "999");
    assert!(!harness.state().feature.discord_busy("p"));
    harness.get_by_label_contains("Saved.");
}

// Given: an account that another binding and a provider also use, and no token stored
// When: a token is typed and Store is pressed, cancelled, then pressed again and confirmed
// Then: nothing is sent until the confirmation, which names who is affected; the command quotes
//       exactly that list
#[test]
fn a_shared_account_is_stored_only_after_the_affected_users_are_confirmed() {
    let mut core = Core::new();
    core.shared = vec!["binding other".into(), "provider work".into()];
    let mut harness = opened(&mut core);
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    harness.get_by_label_contains("also used by binding other, provider work");
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Store");
    serve(&mut harness, &mut core);
    assert!(core.stored.is_empty(), "asked first");
    harness.get_by_label_contains("Replace the token that binding other, provider work also use");
    capture(&mut harness, "discord-form-shared-confirm");
    press(&mut harness, "Cancel");
    serve(&mut harness, &mut core);
    assert!(core.stored.is_empty());
    assert!(!shown(&harness, "Store for all"));

    press(&mut harness, "Store");
    press(&mut harness, "Store for all");
    serve(&mut harness, &mut core);
    assert_eq!(core.stored, [token_of("333")]);
    assert_eq!(core.quoted, [core.shared.clone()]);
    assert_eq!(
        core.store_accounts,
        ["discord-p1abc"],
        "the confirmed account is quoted"
    );
    assert_eq!(harness.state().feature.discord_form.token_text(), "");
    assert!(!screen_text(&harness).contains(MARKER));
}

// Given: an account that no other binding or provider uses
// When: a token is typed and Store is pressed
// Then: it is sent at once, with no list, and no confirmation is shown
#[test]
fn an_account_nobody_shares_is_stored_without_a_confirmation() {
    let mut core = Core::new();
    let mut harness = opened(&mut core);
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Store");
    serve(&mut harness, &mut core);
    assert_eq!(core.stored, [token_of("333")]);
    assert_eq!(core.quoted, [Vec::<String>::new()]);
    assert!(!shown(&harness, "Store for all"));
}

// Given: a stored token whose account another binding also uses
// When: Remove is pressed
// Then: the confirmation names the other user, nothing is removed until Remove token, and the
//       command quotes the list
#[test]
fn removing_a_shared_token_names_the_affected_users_first() {
    let mut core = Core::with_binding(false, true);
    core.shared = vec!["binding other".into()];
    let mut harness = opened(&mut core);
    press(&mut harness, "Remove");
    serve(&mut harness, &mut core);
    assert!(core.removed.is_empty());
    harness.get_by_label_contains("also removes it for binding other");
    press(&mut harness, "Remove token");
    serve(&mut harness, &mut core);
    assert_eq!(core.removed, ["discord-p1abc"]);
    assert_eq!(core.quoted, [vec!["binding other".to_owned()]]);
}

// Given: a token that was typed for a shared account and a Store waiting for confirmation
// When: the list of other users changes (read again after an operation)
// Then: the confirmation is dropped, so the person confirms the list that is true now
#[test]
fn a_confirmation_does_not_outlive_the_list_it_named() {
    let mut core = Core::new();
    core.shared = vec!["binding other".into()];
    let mut harness = opened(&mut core);
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Store");
    serve(&mut harness, &mut core);
    harness.get_by_label("Store for all");
    core.shared = vec!["binding other".into(), "provider work".into()];
    core.rev += 1;
    harness.state_mut().feature.discord_settings_changed();
    serve(&mut harness, &mut core);
    assert!(!shown(&harness, "Store for all"));
    assert!(core.stored.is_empty());
    harness.get_by_label_contains("binding other, provider work");
}

// Given: a form that has just opened
// When: Check keyring is pressed
// Then: both the keyring state and the settings are read again
#[test]
fn checking_the_keyring_reads_the_settings_and_the_credential_again() {
    let mut core = Core::new();
    let mut harness = opened(&mut core);
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    let before = core.settings_reads;
    press(&mut harness, "Check again");
    serve(&mut harness, &mut core);
    assert_eq!(core.refreshes, 1);
    assert!(
        core.settings_reads > before,
        "{before} -> {}",
        core.settings_reads
    );
}

// Given: a core whose user configuration cannot be read
// When: the form is drawn and the Config file link is pressed
// Then: it says the settings cannot be edited here, offers no field, and the link opens the
//       Config file screen
#[test]
fn unreadable_settings_offer_no_form_and_a_way_to_the_config_file() {
    let mut core = Core::new();
    core.unreadable = true;
    let mut harness = opened(&mut core);
    harness.get_by_label_contains("cannot be edited here");
    assert!(!shown(&harness, "Set up"));
    press(&mut harness, "Open Config file");
    assert!(matches!(
        harness.state().frame.settings.as_slice(),
        [crate::core_client::features::settings::SettingsIntent::ConfigFile]
    ));
}

// Given: the settings of a project and a typed token that was never sent
// When: the dialog closes, the connection goes, a new connection starts, or another project's
//       dialog opens
// Then: the token field is empty each time
#[test]
fn a_typed_token_does_not_outlive_the_dialog_the_connection_or_the_project() {
    let mut core = Core::with_binding(false, true);
    core.credential = DiscordTokenState::Missing;
    let mut harness = opened(&mut core);
    let typed = |harness: &mut egui_kittest::Harness<'static, Screen>| {
        type_into(harness, "Bot token", &token_of("333"));
        assert_eq!(
            harness.state().feature.discord_form.token_text(),
            token_of("333")
        );
    };
    typed(&mut harness);
    harness.key_press(egui::Key::Escape);
    harness.run_steps(3);
    assert_eq!(harness.state().feature.discord_form.token_text(), "");

    harness.state_mut().feature.dialog = Some(Dialog::Settings(ProjectId::new("p").unwrap()));
    serve(&mut harness, &mut core);
    typed(&mut harness);
    harness.state_mut().feature.disconnected();
    assert_eq!(harness.state().feature.discord_form.token_text(), "");

    serve(&mut harness, &mut core);
    typed(&mut harness);
    harness.state_mut().feature.reset();
    assert_eq!(harness.state().feature.discord_form.token_text(), "");
    give_access(harness.state_mut());

    serve(&mut harness, &mut core);
    typed(&mut harness);
    harness.state_mut().feature.dialog = Some(Dialog::Settings(ProjectId::new("q").unwrap()));
    harness.run_steps(2);
    assert_eq!(harness.state().feature.discord_form.token_text(), "");
    assert!(!screen_text(&harness).contains(MARKER));
}

// Given: a token stored through the form
// When: every place the client keeps or shows something is looked at
// Then: the marker is in the one command that carried it and nowhere else: not in the debug text
//       of the request, in a note, in the draft, nor in anything the screen exposes
#[test]
fn the_token_is_in_the_store_command_only() {
    let mut core = Core::new();
    let mut harness = opened(&mut core);
    set_up(&mut harness, &mut core);
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Store");
    harness.run_steps(2);
    let actions = std::mem::take(&mut harness.state_mut().frame.actions);
    let carried: Vec<_> = actions
        .iter()
        .filter(|a| match &a.request {
            FeatureRequest::Command(Command::Auth(AuthCommand::StoreProjectDiscordToken(c))) => {
                c.value.expose() == token_of("333")
            }
            _ => false,
        })
        .collect();
    assert_eq!(carried.len(), 1, "the token leaves once");
    assert!(
        !format!("{actions:?}").contains(MARKER),
        "the debug text of a request does not carry it"
    );
    for action in actions {
        core.answer(harness.state_mut(), action);
    }
    serve(&mut harness, &mut core);
    let screen = harness.state();
    assert!(!format!("{:?}", screen.feature.discord_form.token_text()).contains(MARKER));
    assert!(!format!("{:?}", screen.feature.notice).contains(MARKER));
    assert!(!format!("{:?}", screen.feature.confirmation).contains(MARKER));
    assert!(!screen_text(&harness).contains(MARKER));
    assert_eq!(core.stored, [token_of("333")], "stored exactly once");
}

// Given: a Store whose reply was lost with the connection
// When: the feature learns the outcome is unknown
// Then: the command is not sent again; the operation is looked up by its id; the answer settles
//       the form, and an operation the core no longer knows is shown as not confirmed
#[test]
fn a_lost_store_is_looked_up_and_never_sent_again() {
    let mut core = Core::new();
    let mut harness = opened(&mut core);
    set_up(&mut harness, &mut core);
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Store");
    harness.run_steps(2);
    let actions = std::mem::take(&mut harness.state_mut().frame.actions);
    let (tag, id) = actions
        .iter()
        .find_map(|a| match &a.request {
            FeatureRequest::Command(Command::Auth(AuthCommand::StoreProjectDiscordToken(c))) => {
                Some((a.tag, c.operation_id.clone()))
            }
            _ => None,
        })
        .expect("the store was sent");
    assert!(harness.state().feature.discord_busy("p"));
    harness.state_mut().feature.on_reply(
        tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("the connection went"))),
    );
    harness.run_steps(2);
    let after = std::mem::take(&mut harness.state_mut().frame.actions);
    assert!(
        !after.iter().any(|a| matches!(
            &a.request,
            FeatureRequest::Command(Command::Auth(AuthCommand::StoreProjectDiscordToken(_)))
        )),
        "never sent again"
    );
    let lookup =
        after
            .iter()
            .find_map(|a| match &a.request {
                FeatureRequest::Query(Query::Auth(AuthQuery::GetAuthOperation {
                    operation_id,
                })) if *operation_id == id => Some(a.tag),
                _ => None,
            })
            .expect("the operation is looked up by its id");
    harness.state_mut().feature.on_reply(
        lookup,
        FeatureReply::Query(Err(FeatureError {
            code: Some(ErrorCode::NotFound),
            ..FeatureError::new("unknown operation")
        })),
    );
    serve(&mut harness, &mut core);
    assert!(!harness.state().feature.discord_busy("p"));
    harness.get_by_label_contains("result is not known");
    assert_eq!(harness.state().feature.discord_form.token_text(), "");
    assert!(!screen_text(&harness).contains(MARKER));
}

// Given: the workspace feature inside the feature set, as the window has it
// When: a Store was accepted and the core's events arrive through the feature set
// Then: the auth operation end and the credential change reach the form: it stops waiting and
//       asks for the keyring state again
#[test]
fn auth_events_reach_the_form_through_the_feature_set() {
    use workbench_protocol::namespaces::auth::AuthEvent;
    let mut features = crate::core_client::features::Features::default();
    let project = ProjectId::new("p").unwrap();
    let workspace = features.workspace_mut().unwrap();
    workspace.dialog = Some(Dialog::Settings(project.clone()));
    workspace.ensure_discord_form(&crate::core_client::cache::Cache::default());
    let first = workspace.take_outbox();
    let credential_tag = first
        .iter()
        .find_map(|o| match o {
            Outgoing::Query(tag, Query::Auth(AuthQuery::GetProjectDiscordCredential { .. })) => {
                Some(*tag)
            }
            _ => None,
        })
        .expect("the keyring state is read");
    let settings_tag = first
        .iter()
        .find_map(|o| match o {
            Outgoing::Query(
                tag,
                Query::Settings(SettingsQuery::GetProjectDiscordSettings { .. }),
            ) => Some(*tag),
            _ => None,
        })
        .expect("the settings are read");
    workspace.on_reply(
        settings_tag,
        FeatureReply::Query(Ok(QueryReply::Settings(
            SettingsReply::ProjectDiscordSettings(Box::new(ProjectDiscordSettingsReply {
                project: project.clone(),
                view: Some(Core::new().view()),
            })),
        ))),
    );
    workspace.on_reply(
        credential_tag,
        FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::ProjectDiscordCredential(
            ProjectDiscordCredential {
                project: project.clone(),
                account: "discord-p1abc".into(),
                state: DiscordTokenState::Missing,
            },
        )))),
    );
    workspace.discord_action(discord_form::Action::Refresh);
    let sent = workspace.take_outbox();
    let [Outgoing::Command(tag, Command::Auth(AuthCommand::RefreshProjectDiscordCredential(c)))] =
        sent.as_slice()
    else {
        panic!("a refresh is sent")
    };
    let id = c.operation_id.clone();
    let tag = *tag;
    assert!(workspace.discord_busy("p"));
    workspace.on_reply(
        tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Auth(
            AuthResult::Operation(AuthOperationView {
                operation: operation(&id, OperationState::Pending),
                kind: AuthOperationKind::RefreshDiscordCredential,
                profile: None,
                message: None,
            }),
        )))),
    );
    assert!(workspace.discord_busy("p"), "waiting for the end");
    features.event(&UiEvent::Auth(AuthEvent::AuthOperationCompleted {
        operation: AuthOperationView {
            operation: operation(&id, OperationState::Ready),
            kind: AuthOperationKind::RefreshDiscordCredential,
            profile: None,
            message: None,
        },
    }));
    let workspace = features.workspace_mut().unwrap();
    assert!(!workspace.discord_busy("p"));
    workspace.ensure_discord_form(&crate::core_client::cache::Cache::default());
    let tag = workspace
        .take_outbox()
        .iter()
        .find_map(|o| match o {
            Outgoing::Query(tag, Query::Auth(AuthQuery::GetProjectDiscordCredential { .. })) => {
                Some(*tag)
            }
            _ => None,
        })
        .expect("the keyring state is read again");
    workspace.on_reply(
        tag,
        FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::ProjectDiscordCredential(
            ProjectDiscordCredential {
                project: project.clone(),
                account: "discord-p1abc".into(),
                state: DiscordTokenState::Present,
            },
        )))),
    );
    features.event(&UiEvent::Auth(AuthEvent::ProjectDiscordCredentialChanged {
        project,
    }));
    let workspace = features.workspace_mut().unwrap();
    workspace.ensure_discord_form(&crate::core_client::cache::Cache::default());
    assert!(
        workspace.take_outbox().iter().any(|o| matches!(
            o,
            Outgoing::Query(
                _,
                Query::Auth(AuthQuery::GetProjectDiscordCredential { .. })
            )
        )),
        "a credential notice reads the keyring state again"
    );
}

// Given: a narrow window
// When: the empty form, the set-up form and the stored-token form are drawn
// Then: the buttons that matter stay inside the window and can be pressed
#[test]
fn the_form_stays_inside_a_narrow_window() {
    let width = 560.0;
    let mut core = Core::new();
    let mut harness = open_form(width);
    serve(&mut harness, &mut core);
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    for label in [
        "Store",
        "Save Discord settings",
        "Discard",
        "Edit in Config file",
    ] {
        let rect = control(&harness, label).rect();
        assert!(
            rect.left() >= 0.0 && rect.right() <= width + 0.5,
            "{label} reaches past the window: {rect:?}"
        );
    }
    capture(&mut harness, "discord-form-narrow");
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Store");
    serve(&mut harness, &mut core);
    for label in ["Replace", "Remove"] {
        let rect = control(&harness, label).rect();
        assert!(rect.right() <= width + 0.5, "{label}: {rect:?}");
    }
}

// Given: two projects, only the first with a binding
// When: the dialog of the second project is opened after the first
// Then: it shows its own empty state and nothing of the first project's binding or draft
#[test]
fn another_projects_dialog_shows_its_own_form() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Channel ID", "999");
    let mut other = Core::new();
    harness.state_mut().feature.dialog = Some(Dialog::Settings(ProjectId::new("q").unwrap()));
    serve(&mut harness, &mut other);
    harness.get_by_label("Set up");
    assert!(!shown(&harness, "Channel ID"));
    harness.state_mut().feature.dialog = Some(Dialog::Settings(ProjectId::new("p").unwrap()));
    serve(&mut harness, &mut core);
    assert_eq!(
        text_value(&harness, "Channel ID"),
        "222",
        "the draft did not come back"
    );
}

/// Focuses the token field and asks for an undo, then for a redo, the way a person who sees an
/// empty field after a reconnect might; the field is checked after each.
fn undo_and_redo_leave_the_token_field_empty(
    harness: &mut egui_kittest::Harness<'static, Screen>,
    how: &str,
) {
    edit(harness, "Bot token").click();
    harness.run_steps(5);
    let gone = |harness: &egui_kittest::Harness<'static, Screen>, step: &str| {
        assert_eq!(
            harness.state().feature.discord_form.token_text(),
            "",
            "{how}: after {step}"
        );
        assert_eq!(text_value(harness, "Bot token"), "", "{how}: after {step}");
        assert!(
            !screen_text(harness).contains(MARKER),
            "{how}: after {step}"
        );
    };
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
    harness.run_steps(3);
    gone(harness, "undo");
    harness.key_press_modifiers(
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::Z,
    );
    harness.run_steps(3);
    gone(harness, "redo");
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Y);
    harness.run_steps(3);
    gone(harness, "redo (ctrl-y)");
}

// Given: a token typed into the field, which the text field keeps an undo history of
// When: the connection goes, a new connection starts, or the dialog is left for another project
//       and come back, and then undo and redo are asked for in the field
// Then: the field stays empty and the token is nowhere on the screen or in the draft
#[test]
fn undo_cannot_bring_a_typed_token_back_after_a_reconnect_or_a_project_switch() {
    for how in ["disconnected", "reset", "other project"] {
        let mut core = Core::with_binding(false, true);
        core.credential = DiscordTokenState::Missing;
        let mut harness = opened(&mut core);
        type_into(&mut harness, "Bot token", &token_of("333"));
        // The text field keeps an undo point only once its text has been still for a while.
        harness.run_steps(200);
        // A second edit, so that the history holds more than the first state.
        type_into(&mut harness, "Bot token", &token_of("444"));
        harness.run_steps(200);
        match how {
            "disconnected" => harness.state_mut().feature.disconnected(),
            "reset" => {
                harness.state_mut().feature.reset();
                give_access(harness.state_mut());
            }
            _ => {
                harness.state_mut().feature.dialog =
                    Some(Dialog::Settings(ProjectId::new("q").unwrap()));
                harness.run_steps(3);
                harness.state_mut().feature.dialog =
                    Some(Dialog::Settings(ProjectId::new("p").unwrap()));
            }
        }
        serve(&mut harness, &mut core);
        assert_eq!(
            text_value(&harness, "Bot token"),
            "",
            "{how}: empty after it"
        );
        undo_and_redo_leave_the_token_field_empty(&mut harness, how);
    }
}

// Given: the settings of a project with a typed token and the form
// When: the Config file link of the form is pressed
// Then: the modal closes by its one close branch (the token and its field state are gone), the
//       Config file screen is asked for, and the screen behind the modal can be used at once
#[test]
fn the_config_file_link_closes_the_modal_and_leaves_the_screen_usable() {
    let mut core = Core::with_binding(false, true);
    core.credential = DiscordTokenState::Missing;
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Edit in Config file");
    assert!(matches!(
        harness.state().frame.settings.as_slice(),
        [crate::core_client::features::settings::SettingsIntent::ConfigFile]
    ));
    assert!(
        harness.state().feature.dialog.is_none(),
        "the modal is closed"
    );
    serve(&mut harness, &mut core);
    assert_eq!(harness.state().feature.discord_form.token_text(), "");
    assert!(!screen_text(&harness).contains(MARKER));
    // The modal's backdrop no longer takes the click: the sidebar behind it answers.
    harness
        .get_all_by_label("Project settings")
        .next()
        .expect("the sidebar's settings button")
        .click();
    harness.run_steps(5);
    assert!(
        matches!(&harness.state().feature.dialog, Some(Dialog::Settings(_))),
        "the screen behind the modal is operable"
    );
    serve(&mut harness, &mut core);
    assert_eq!(
        text_value(&harness, "Bot token"),
        "",
        "and the reopened form starts empty"
    );
}

// Given: a Store waiting for the confirmation of a shared account
// When: the account changes while the other users stay the same (read again after an operation)
// Then: the confirmation is closed and nothing is sent; the next confirmation names the new account
#[test]
fn a_confirmation_does_not_outlive_the_account_it_named() {
    let mut core = Core::new();
    core.shared = vec!["binding other".into()];
    let mut harness = opened(&mut core);
    press(&mut harness, "Set up");
    serve(&mut harness, &mut core);
    type_into(&mut harness, "Bot token", &token_of("333"));
    press(&mut harness, "Store");
    serve(&mut harness, &mut core);
    harness.get_by_label("Store for all");
    core.account = "discord-moved".into();
    core.rev += 1;
    harness.state_mut().feature.discord_settings_changed();
    serve(&mut harness, &mut core);
    assert!(!shown(&harness, "Store for all"));
    assert!(core.stored.is_empty());
    press(&mut harness, "Store");
    press(&mut harness, "Store for all");
    serve(&mut harness, &mut core);
    assert_eq!(core.store_accounts, ["discord-moved"]);
}

fn with_threads(harness: &mut egui_kittest::Harness<'static, Screen>, ids: &[&str]) {
    for id in ids {
        harness
            .state_mut()
            .cache
            .threads
            .insert((*id).into(), summary(id, ThreadState::Idle));
    }
}

fn pick(harness: &mut egui_kittest::Harness<'static, Screen>, combo: &str, item: &str) {
    harness.get_by_label(combo).click();
    harness.run_steps(3);
    harness
        .get_all_by_label_contains(item)
        // Only the list entries: other text may also hold the word.
        .rfind(|node| node.accesskit_node().role() == egui::accesskit::Role::Button)
        .unwrap()
        .click();
    harness.run_steps(4);
}

// Given: a saved binding with no conversation to hand off to and three threads of the project
// When: a conversation is chosen from the list, saved, and later ended (Off)
// Then: the save carries it, the form says what that conversation may see and what the intake may
//       send back, the intake thread is not offered as a destination, and ending it asks first
//       (what is waiting does not move) and sends nothing until it is confirmed
#[test]
fn the_conversation_work_is_handed_to_is_chosen_and_ending_it_asks_first() {
    let mut core = Core::with_binding(false, true);
    core.hand_off = vec!["work".into(), "chat".into()];
    let mut harness = opened(&mut core);
    with_threads(&mut harness, &["intake", "work", "chat"]);
    serve(&mut harness, &mut core);
    harness.get_by_label("Hand off to").click();
    harness.run_steps(3);
    assert!(
        harness.get_all_by_label("intake").count() <= 1,
        "the intake thread is not a destination"
    );
    harness.key_press(egui::Key::Escape);
    harness.run_steps(3);
    pick(&mut harness, "Hand off to", "work");
    harness.get_by_label_contains("can open what the intake has read");
    harness.get_by_label_contains("may reply once to the original post");
    capture(&mut harness, "discord-form-hand-off");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(core.saves.len(), 1, "choosing needs no confirmation");
    assert_eq!(core.saves[0].lead_thread.as_deref(), Some("work"));

    pick(&mut harness, "Hand off to", "Off");
    press(&mut harness, "Save Discord settings");
    harness.get_by_label_contains("won’t be handed to anyone");
    assert_eq!(
        core.saves.len(),
        1,
        "nothing is sent before the confirmation"
    );
    capture(&mut harness, "discord-form-hand-off-confirm");
    press(&mut harness, "Cancel");
    serve(&mut harness, &mut core);
    assert_eq!(core.saves.len(), 1);
    press(&mut harness, "Save Discord settings");
    press(&mut harness, "Change");
    serve(&mut harness, &mut core);
    assert_eq!(core.saves.len(), 2);
    assert_eq!(core.saves[1].lead_thread, None);
}

// Given: a saved binding with one guild and one channel
// When: a quarantine role is typed, a channel and a guild with its channel are added, one of them
//       removed again, and the form saved
// Then: the save carries exactly what is on screen; a new channel starts with both automatic
//       replies on, discovery off and no disclosure confirmed; a thread's automatic reply can be
//       on while the channel's is off and the other way round; nothing but the typed role is
//       taken for a role
#[test]
fn guilds_channels_and_the_quarantine_role_are_edited_as_typed() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Quarantine role ID", "777");
    press(&mut harness, "Add channel");
    type_into(&mut harness, "Channel ID (2)", "223");
    press(&mut harness, "Add guild");
    type_into(&mut harness, "Guild ID (2)", "333");
    type_into(&mut harness, "Channel ID (3)", "444");
    capture(&mut harness, "discord-form-multi");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    let [save] = core.saves.as_slice() else {
        panic!("{:?}", core.saves)
    };
    let guilds: Vec<_> = save
        .guilds
        .iter()
        .map(|guild| {
            (
                guild.guild_id.as_str(),
                guild.quarantine_role_id.as_deref(),
                guild
                    .channels
                    .iter()
                    .map(|channel| channel.channel_id.as_str())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        guilds,
        [
            ("111", Some("777"), vec!["222", "223"]),
            ("333", None, vec!["444"]),
        ]
    );
    let added = &save.guilds[0].channels[1];
    assert!(
        added.auto_reply
            && added.thread_auto_reply
            && !added.discover_public_threads
            && !added.content_disclosure_confirmed
    );
    assert!(
        !save.guilds[0].channels[0].auto_reply,
        "an explicit off is kept, not turned back on"
    );

    harness
        .get_all_by_label("Remove guild")
        .last()
        .unwrap()
        .click();
    harness.run_steps(4);
    assert!(!shown(&harness, "Guild ID (2)"));
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(core.saves.last().unwrap().guilds.len(), 1);
}

fn confirmed_and_discovering() -> Core {
    let mut core = Core::with_binding(true, true);
    let binding = core.binding.as_mut().unwrap();
    binding.guilds[0].channels[0].discover_public_threads = true;
    core
}

fn saved_channel(core: &Core) -> &DiscordChannelSettings {
    &core.saves.last().expect("a save").guilds[0].channels[0]
}

// Given: an enabled binding whose channel has its disclosure confirmed and thread discovery on
// When: only the quarantine role is edited and saved, and then the channel ID, or the guild ID,
//       is replaced and saved
// Then: an edit that leaves the place alone keeps both; a new channel ID or guild ID takes both
//       back (the owner confirms again for the new place) and keeps what the owner turned off
#[test]
fn the_disclosure_and_discovery_given_for_a_place_are_taken_back_when_its_id_changes() {
    let mut core = confirmed_and_discovering();
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Quarantine role ID", "777");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    let kept = saved_channel(&core);
    assert!(kept.content_disclosure_confirmed && kept.discover_public_threads);
    assert!(
        !kept.auto_reply && kept.thread_auto_reply,
        "an explicit off stays off"
    );

    let mut core = confirmed_and_discovering();
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Channel ID", "999");
    capture(&mut harness, "discord-form-id-changed");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    let moved = saved_channel(&core);
    assert_eq!(moved.channel_id, "999");
    assert!(!moved.content_disclosure_confirmed && !moved.discover_public_threads);
    assert!(!moved.auto_reply && moved.thread_auto_reply);

    let mut core = confirmed_and_discovering();
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Guild ID", "888");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    let other = saved_channel(&core);
    assert_eq!(core.saves.last().unwrap().guilds[0].guild_id, "888");
    assert!(!other.content_disclosure_confirmed && !other.discover_public_threads);
    assert_eq!(
        other.channel_id, "222",
        "the channel row itself is not rewritten"
    );
}

// Given: a saved binding, two conversations the core calls able to take a hand-off and one it does
//        not (a Worker conversation)
// When: the hand-off list is opened
// Then: only the two are offered
#[test]
fn a_conversation_the_core_does_not_accept_is_not_offered_to_hand_off_to() {
    let mut core = Core::with_binding(false, true);
    core.hand_off = vec!["work".into(), "chat".into()];
    let mut harness = opened(&mut core);
    with_threads(&mut harness, &["intake", "work", "chat", "worker"]);
    serve(&mut harness, &mut core);
    let count = |harness: &egui_kittest::Harness<'static, Screen>, label: &str| {
        harness.get_all_by_label(label).count()
    };
    let before = [
        count(&harness, "work"),
        count(&harness, "chat"),
        count(&harness, "worker"),
    ];
    harness.get_by_label("Hand off to").click();
    harness.run_steps(3);
    assert_eq!(count(&harness, "work"), before[0] + 1);
    assert_eq!(count(&harness, "chat"), before[1] + 1);
    assert_eq!(
        count(&harness, "worker"),
        before[2],
        "a Worker conversation is not offered"
    );
}

// Given: a binding that hands work to a conversation the core no longer accepts
// When: the form opens
// Then: it says so and asks for another, instead of showing the conversation as the destination
#[test]
fn a_saved_hand_off_the_core_does_not_accept_says_why_and_asks_to_choose_another() {
    let mut core = Core::with_binding(false, true);
    core.binding.as_mut().unwrap().lead_thread = Some("worker".into());
    core.hand_off = vec!["work".into()];
    let mut harness = opened(&mut core);
    with_threads(&mut harness, &["intake", "work", "worker"]);
    serve(&mut harness, &mut core);
    harness.get_by_label_contains("can’t take handed-off work");
    harness.get_by_label_contains("Choose another");
    assert!(!shown(&harness, "can open what the intake has read"));
}

// Given: two conversations that can be handed work and are called the same
// When: the list is opened, one is chosen and its change is confirmed
// Then: both are listed with their IDs, the choice shows the ID, the question names the same
//       label; a conversation whose name is its own shows no ID
#[test]
fn conversations_with_the_same_name_are_told_apart_by_id_everywhere() {
    let mut core = Core::with_binding(false, true);
    core.binding.as_mut().unwrap().lead_thread = Some("one".into());
    core.hand_off = vec!["one".into(), "two".into(), "solo".into()];
    let mut harness = opened(&mut core);
    with_threads(&mut harness, &["intake", "one", "two", "solo"]);
    for id in ["one", "two"] {
        harness.state_mut().cache.threads.get_mut(id).unwrap().title = "Release".into();
    }
    serve(&mut harness, &mut core);
    harness.get_by_label_contains("Release (one)");
    harness.get_by_label("Hand off to").click();
    harness.run_steps(3);
    assert!(shown(&harness, "Release (two)"));
    capture(&mut harness, "discord-form-hand-off-same-name");
    assert!(shown(&harness, "solo") && !shown(&harness, "solo ("));
    harness
        .get_all_by_label_contains("Release (two)")
        .last()
        .unwrap()
        .click();
    harness.run_steps(4);
    press(&mut harness, "Save Discord settings");
    harness.get_by_label_contains("won’t move to Release (two)");
}

// Given: a core that refuses the intake thread a save names (a conversation with work history)
// When: the intake is changed to it and saved
// Then: the form says why, and what is saved is still the old intake
#[test]
fn an_intake_thread_the_core_refuses_leaves_the_saved_binding_as_it_was() {
    let mut core = Core::with_binding(false, true);
    core.refuse_save = Some("that cannot be the intake thread: it has work history");
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Thread ID", "busy");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    harness.get_by_label_contains("it has work history");
    assert_eq!(core.saves.len(), 1);
    assert_eq!(core.binding.as_ref().unwrap().intake_thread, "intake");
}

// Given: a saved channel whose replies in subscribed threads are on
// When: they are turned off and the form saved, and a second channel is added and removed again
// Then: the save carries the explicit off for the threads and still the saved value of the channel's
//       own switch, and the removed channel is not saved
#[test]
fn an_explicit_off_for_subscribed_threads_is_saved_and_a_channel_can_be_removed_alone() {
    let mut core = Core::with_binding(false, true);
    let mut harness = opened(&mut core);
    press(&mut harness, "Reply automatically in subscribed threads");
    press(&mut harness, "Add channel");
    type_into(&mut harness, "Channel ID (2)", "223");
    harness
        .get_all_by_label("Remove channel")
        .last()
        .unwrap()
        .click();
    harness.run_steps(4);
    assert!(!shown(&harness, "Channel ID (2)"));
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    let channels = &core.saves.last().unwrap().guilds[0].channels;
    assert_eq!(channels.len(), 1);
    assert!(!channels[0].thread_auto_reply, "the explicit off is saved");
    assert!(
        !channels[0].auto_reply,
        "the channel's own switch is as it was"
    );

    assert!(
        !core.binding.as_ref().unwrap().guilds[0].channels[0].thread_auto_reply,
        "the core holds it as saved"
    );
}

const CONSENT: &str = "The channel is dedicated and announced";
const DISCOVER: &str = "Find new public threads";

/// The `n`th check box (in screen order) whose name contains `label`.
fn tick(harness: &mut egui_kittest::Harness<'static, Screen>, label: &str, n: usize) {
    use egui::accesskit::Role;
    harness
        .get_all_by_label_contains(label)
        .filter(|node| node.accesskit_node().role() == Role::CheckBox)
        .nth(n)
        .unwrap_or_else(|| panic!("no check box {n} of {label:?}"))
        .click();
    harness.run_steps(5);
}

/// A binding of two guilds: `111` with channels `222` and `223`, `333` with `444`; every channel has
/// its disclosure confirmed and discovery on, and the channel's own reply switch off.
fn two_guilds_confirmed() -> Core {
    let mut core = Core::with_binding(false, true);
    let channel = |id: &str| DiscordChannelSettings {
        channel_id: id.into(),
        content_disclosure_confirmed: true,
        auto_reply: false,
        discover_public_threads: true,
        thread_auto_reply: true,
    };
    core.binding.as_mut().unwrap().guilds = vec![
        DiscordGuildSettings {
            guild_id: "111".into(),
            quarantine_role_id: None,
            channels: vec![channel("222"), channel("223")],
        },
        DiscordGuildSettings {
            guild_id: "333".into(),
            quarantine_role_id: None,
            channels: vec![channel("444")],
        },
    ];
    core
}

fn flags(core: &Core) -> Vec<(String, String, bool, bool)> {
    core.saves
        .last()
        .expect("a save")
        .guilds
        .iter()
        .flat_map(|guild| {
            guild.channels.iter().map(|channel| {
                (
                    guild.guild_id.clone(),
                    channel.channel_id.clone(),
                    channel.content_disclosure_confirmed,
                    channel.discover_public_threads,
                )
            })
        })
        .collect()
}

// Given: a saved channel A with its disclosure confirmed and discovery on, and another unsaved edit
// When: its ID is replaced by B (one select-all replacement), both are confirmed again for B, and
//       the ID is replaced by A again, and the form is saved
// Then: the save carries A with both off: coming back to the saved ID does not bring back what was
//       given for it, and the other unsaved edit is kept
#[test]
fn going_back_to_a_saved_channel_id_does_not_bring_its_confirmation_back() {
    let mut core = two_guilds_confirmed();
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Quarantine role ID (1)", "777");
    type_into(&mut harness, "Channel ID (1)", "999");
    tick(&mut harness, CONSENT, 0);
    tick(&mut harness, DISCOVER, 0);
    type_into(&mut harness, "Channel ID (1)", "222");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(
        flags(&core),
        [
            ("111".into(), "222".into(), false, false),
            ("111".into(), "223".into(), true, true),
            ("333".into(), "444".into(), true, true),
        ],
        "only the edited row is taken back"
    );
    let saved = core.saves.last().unwrap();
    assert_eq!(saved.guilds[0].quarantine_role_id.as_deref(), Some("777"));
    assert!(
        !saved.guilds[0].channels[0].auto_reply,
        "an explicit off stays off"
    );
}

// Given: two guilds with confirmed channels
// When: the first guild's ID is replaced by another and confirmed again for every channel of it,
//       then replaced by the saved one again, and the form is saved
// Then: every channel of that guild is back to unconfirmed, and the other guild is untouched
#[test]
fn going_back_to_a_saved_guild_id_takes_back_every_channel_of_it_and_only_those() {
    let mut core = two_guilds_confirmed();
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Guild ID (1)", "999");
    for n in 0..2 {
        tick(&mut harness, CONSENT, n);
        tick(&mut harness, DISCOVER, n);
    }
    type_into(&mut harness, "Guild ID (1)", "111");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(
        flags(&core),
        [
            ("111".into(), "222".into(), false, false),
            ("111".into(), "223".into(), false, false),
            ("333".into(), "444".into(), true, true),
        ]
    );
}

// Given: confirmed channels
// When: the same ID is typed again, only its surrounding spaces change, and the first row is removed
//       and added again with the same ID
// Then: the same ID and spaces keep the confirmation; the new row is unconfirmed and the row that
//       stayed is unchanged
#[test]
fn the_same_id_keeps_its_confirmation_and_a_new_row_starts_unconfirmed() {
    let mut core = two_guilds_confirmed();
    let mut harness = opened(&mut core);
    type_into(&mut harness, "Channel ID (1)", "222");
    type_into(&mut harness, "Channel ID (2)", " 223 ");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(
        flags(&core),
        [
            ("111".into(), "222".into(), true, true),
            ("111".into(), "223".into(), true, true),
            ("333".into(), "444".into(), true, true),
        ]
    );

    let mut core = two_guilds_confirmed();
    let mut harness = opened(&mut core);
    harness
        .get_all_by_label("Remove channel")
        .next()
        .unwrap()
        .click();
    harness.run_steps(4);
    press(&mut harness, "Add channel");
    type_into(&mut harness, "Channel ID (2)", "222");
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(
        flags(&core),
        [
            ("111".into(), "223".into(), true, true),
            ("111".into(), "222".into(), false, false),
            ("333".into(), "444".into(), true, true),
        ],
        "the row added again is unconfirmed; the one that stayed is as it was"
    );
}

fn hinted() -> Core {
    use workbench_protocol::namespaces::settings::{
        DiscordChannelHint, DiscordGuildHint, DiscordRoleChoice,
    };
    let mut core = Core::with_binding(false, true);
    core.hints = vec![DiscordGuildHint {
        guild_id: "111".into(),
        guild_name: Some("Acme Community".into()),
        shared: true,
        channels: vec![DiscordChannelHint {
            channel_id: "222".into(),
            name: Some("support".into()),
        }],
        roles: vec![
            DiscordRoleChoice {
                role_id: "901".into(),
                name: "Admins".into(),
                color: 0xff0000,
                powerful: true,
            },
            DiscordRoleChoice {
                role_id: "902".into(),
                name: "Quiet".into(),
                color: 0,
                powerful: false,
            },
        ],
    }];
    core
}

// Given: a saved binding whose guild, channel and roles the core has names for
// When: the form is opened, a role with powerful permissions is chosen and the form is saved
// Then: the guild and channel are named beside their IDs, the role is chosen by name instead of by
//       typing its ID, a warning mark follows the powerful role, and the warning stops nothing: the
//       save carries that role's ID
#[test]
fn a_role_is_chosen_by_name_and_a_powerful_one_only_warns() {
    let mut core = hinted();
    let mut harness = opened(&mut core);
    assert!(shown(&harness, "Acme Community"));
    assert!(shown(&harness, "support"));
    capture(&mut harness, "discord-form-names");
    assert!(
        harness
            .query_all_by_label("Quarantine role ID")
            .next()
            .is_none(),
        "no ID to type when the roles are known"
    );
    harness
        .get_all_by_label("Quarantine role")
        .find(|node| node.accesskit_node().role() == egui::accesskit::Role::ComboBox)
        .expect("the role picker")
        .click();
    harness.run_steps(5);
    harness.get_by_label_contains("Quiet");
    harness.get_by_label_contains("Admins").click();
    harness.run_steps(5);
    assert!(shown(&harness, "powerful permissions"));
    capture(&mut harness, "discord-form-role-warning");
    assert!(
        !disabled(&harness, "Save Discord settings"),
        "a warning does not block"
    );
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(
        core.saves.last().unwrap().guilds[0]
            .quarantine_role_id
            .as_deref(),
        Some("901")
    );
}

// Given: a guild with two roles of the same name and colour
// When: the picker is opened and the second of them is chosen
// Then: both are offered with their IDs so that they can be told apart, the choice still says which
//       one it is, and the save carries the ID of the one chosen
#[test]
fn roles_that_share_a_name_are_told_apart_by_their_ids() {
    use workbench_protocol::namespaces::settings::DiscordRoleChoice;
    let mut core = hinted();
    let twin = |role_id: &str| DiscordRoleChoice {
        role_id: role_id.into(),
        name: "Muted".into(),
        color: 0x00ff00,
        powerful: false,
    };
    core.hints[0].roles = vec![twin("911"), twin("912"), core.hints[0].roles[1].clone()];
    let mut harness = opened(&mut core);
    harness
        .get_all_by_label("Quarantine role")
        .find(|node| node.accesskit_node().role() == egui::accesskit::Role::ComboBox)
        .expect("the role picker")
        .click();
    harness.run_steps(5);
    harness.get_by_label_contains("Muted · 911");
    capture(&mut harness, "discord-form-role-twins");
    harness.get_by_label_contains("Quiet");
    assert!(
        harness.query_by_label_contains("Quiet ·").is_none(),
        "a name of its own needs no ID"
    );
    harness.get_by_label_contains("Muted · 912").click();
    harness.run_steps(5);
    assert!(screen_text(&harness).contains("Muted · 912"));
    press(&mut harness, "Save Discord settings");
    serve(&mut harness, &mut core);
    assert_eq!(
        core.saves.last().unwrap().guilds[0]
            .quarantine_role_id
            .as_deref(),
        Some("912")
    );
}

// Given: a form that is open on a guild the core is connected to, with the quarantine role chosen
//        from the picker and not saved
// When: the core says, through the status the form already follows, that the guild is no longer
//       connected (or that another source of it is, or that only another guild is)
// Then: without opening the form again the picker gives way to the role's ID, still holding what
//       was chosen and leaving the rest of the draft as it was; another source of the same guild
//       keeps the picker, and a connection of another guild does not
#[test]
fn the_picker_follows_the_connection_of_the_guild_while_the_form_stays_open() {
    use workbench_protocol::namespaces::settings::{
        DiscordBindingStatus, DiscordConnectionState, DiscordSourceView, DiscordWriteState,
    };
    let source = |guild: &str, channel: &str, connected: bool| DiscordSourceView {
        guild_name: None,
        channel_name: None,
        guild_id: guild.into(),
        channel_id: channel.into(),
        connection: if connected {
            DiscordConnectionState::Connected {
                verified_at_ms: None,
            }
        } else {
            DiscordConnectionState::Retrying {
                reason: workbench_protocol::namespaces::settings::DiscordProblem::Network,
                next_attempt_at_ms: None,
            }
        },
        replies: DiscordReplyState::Approval,
        deletes: DiscordWriteState::Ready,
        roles: DiscordWriteState::Ready,
        sync_incomplete: false,
    };
    let picker = |harness: &egui_kittest::Harness<'static, Screen>| {
        harness
            .query_all_by_label("Quarantine role")
            .any(|node| node.accesskit_node().role() == egui::accesskit::Role::ComboBox)
    };
    let mut core = hinted();
    let mut harness = opened(&mut core);
    assert!(picker(&harness), "connected: the roles are offered");
    harness
        .get_all_by_label("Quarantine role")
        .find(|node| node.accesskit_node().role() == egui::accesskit::Role::ComboBox)
        .expect("the role picker")
        .click();
    harness.run_steps(5);
    harness.get_by_label_contains("Admins").click();
    harness.run_steps(5);

    let follow = |harness: &mut egui_kittest::Harness<'static, Screen>,
                  core: &mut Core,
                  sources: Vec<DiscordSourceView>| {
        let DiscordBindingStatus::Binding(view) = &mut core.status else {
            unreachable!()
        };
        view.sources = sources;
        core.status_rev += 1;
        harness
            .state_mut()
            .feature
            .discord_changed("p", core.status_rev);
        serve(harness, core);
    };
    follow(&mut harness, &mut core, vec![source("111", "222", false)]);
    assert!(!picker(&harness), "not connected: the ID is typed");
    assert_eq!(
        edit(&harness, "Quarantine role ID")
            .accesskit_node()
            .value()
            .as_deref(),
        Some("901"),
        "what was chosen is still the draft"
    );
    assert!(
        !disabled(&harness, "Save Discord settings"),
        "the unsaved choice is still there to save"
    );

    follow(
        &mut harness,
        &mut core,
        vec![source("111", "222", false), source("111", "333", true)],
    );
    assert!(picker(&harness), "another source of the guild is connected");
    follow(&mut harness, &mut core, vec![source("999", "444", true)]);
    assert!(!picker(&harness), "only another guild is connected");
    follow(&mut harness, &mut core, vec![source("111", "222", true)]);
    assert!(picker(&harness), "connected again");
}

// Given: a saved binding whose guild the core has seen no roles of
// When: the form is opened
// Then: the role's ID can be typed and the form says the names come once the bot is connected
#[test]
fn without_known_roles_the_role_id_is_typed() {
    let mut core = Core::with_binding(false, true);
    let harness = opened(&mut core);
    edit(&harness, "Quarantine role ID");
    assert!(shown(&harness, "once the bot is connected"));
}

// Given: a form opened while the bot was not connected to the guild, whose hints (read then) carry
//        role names, and a role ID typed into it
// When: the bot connects to the guild, and later the read the form makes of it answers with
//       other roles
// Then: until that answer the role's ID is still typed (the stale names are not offered) and what
//       was typed stays; once it is here, the picker lists the new roles
#[test]
fn a_guild_that_connects_after_the_form_opened_offers_its_roles_only_from_a_new_read() {
    use workbench_protocol::namespaces::settings::{
        DiscordBindingStatus, DiscordConnectionState, DiscordProblem, DiscordRoleChoice,
    };
    let picker = |harness: &egui_kittest::Harness<'static, Screen>| {
        harness
            .query_all_by_label("Quarantine role")
            .any(|node| node.accesskit_node().role() == egui::accesskit::Role::ComboBox)
    };
    let set_connection = |core: &mut Core, connection: DiscordConnectionState| {
        let DiscordBindingStatus::Binding(view) = &mut core.status else {
            unreachable!()
        };
        view.sources[0].connection = connection;
        core.status_rev += 1;
    };
    let mut core = hinted();
    set_connection(
        &mut core,
        DiscordConnectionState::Retrying {
            reason: DiscordProblem::Network,
            next_attempt_at_ms: None,
        },
    );
    let mut harness = opened(&mut core);
    assert!(!picker(&harness), "not connected: the ID is typed");
    type_into(&mut harness, "Quarantine role ID", "905");

    set_connection(
        &mut core,
        DiscordConnectionState::Connected {
            verified_at_ms: None,
        },
    );
    harness
        .state_mut()
        .feature
        .discord_changed("p", core.status_rev);
    let reads_before = core.settings_reads;
    let mut held = Vec::new();
    for _ in 0..12 {
        harness.run_steps(2);
        let actions = std::mem::take(&mut harness.state_mut().frame.actions);
        if actions.is_empty() {
            break;
        }
        for action in actions {
            if matches!(
                action.request,
                FeatureRequest::Query(Query::Settings(
                    SettingsQuery::GetProjectDiscordSettings { .. }
                ))
            ) {
                held.push(action);
            } else {
                core.answer(harness.state_mut(), action);
            }
        }
    }
    harness.run_steps(4);
    assert_eq!(held.len(), 1, "the connection makes the form read again");
    assert_eq!(
        core.settings_reads, reads_before,
        "and it is not answered yet"
    );
    assert!(
        !picker(&harness),
        "the names read before the connection are not offered"
    );
    assert_eq!(
        edit(&harness, "Quarantine role ID")
            .accesskit_node()
            .value()
            .as_deref(),
        Some("905"),
        "what was typed stays"
    );

    core.hints[0].roles = vec![DiscordRoleChoice {
        role_id: "903".into(),
        name: "Moderators".into(),
        color: 0,
        powerful: false,
    }];
    for action in held {
        core.answer(harness.state_mut(), action);
    }
    serve(&mut harness, &mut core);
    assert!(picker(&harness), "the new read brings the picker");
    harness
        .get_all_by_label("Quarantine role")
        .find(|node| node.accesskit_node().role() == egui::accesskit::Role::ComboBox)
        .expect("the role picker")
        .click();
    harness.run_steps(5);
    assert!(shown(&harness, "Moderators"), "the new roles are listed");
    assert!(!shown(&harness, "Admins"), "the old ones are gone");
}
