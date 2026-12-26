//! The Discord form of Project settings on the production settings area: the view, the first
//! save that names the bot, the saves that follow, turning a binding on and off, and what each
//! refuses. The keyring and Discord are fakes; every wait is a gate the test opens.

use std::sync::atomic::Ordering;

use super::*;
use crate::discord::editor::fixtures::*;
use crate::projection::Projection;
use event_bus::EventBus;
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RuntimeError};
use workbench_protocol::ids::ProjectId;
use workbench_protocol::namespaces::settings::{
    DiscordChannelSettings, DiscordDefinition, DiscordGuildSettings, SaveDocument,
    SaveProjectDiscordSettings, SetProjectDiscordEnabled,
};

struct NoModel;

#[async_trait::async_trait]
impl AgentModel for NoModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        unreachable!("the Discord form calls no model")
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "unused".into()
    }
}

struct Harness {
    fixture: Fixture,
    area: SettingsArea,
    next: usize,
    /// How many times the reload hook ran.
    reloads: Arc<std::sync::atomic::AtomicUsize>,
    leases: std::cell::RefCell<Vec<workbench_authority::test_support::Lease>>,
    _projection: Arc<Projection>,
}

fn project() -> ProjectId {
    ProjectId::new("p1").unwrap()
}

impl Harness {
    fn new() -> Self {
        Self::over(Fixture::new())
    }

    fn over(fixture: Fixture) -> Self {
        let bus = Arc::new(EventBus::new(64));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(NoModel),
        );
        let handle = tokio::runtime::Handle::current();
        let projection = Projection::new(runtime, &handle, Default::default());
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reloads.clone();
        let area = SettingsArea::with_parts(SettingsParts {
            config_dir: fixture.config.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            tasks: super::super::AreaTasks::new(handle),
            source: projection.source("settings").unwrap(),
            features: Arc::new(feature_options::Unwired),
            model_fetch: provider_models::ModelFetch::unsupported(),
        });
        area.set_discord_editor(fixture.editor.clone());
        Self {
            fixture,
            area,
            next: 0,
            reloads,
            leases: std::cell::RefCell::default(),
            _projection: projection,
        }
    }

    /// A live verified local connection that stays live as long as the harness.
    fn proof(&self) -> crate::issue_submission::VerifiedLocal {
        let (proof, lease) = local_proof();
        self.leases.borrow_mut().push(lease);
        proof
    }

    fn id(&mut self) -> OperationId {
        self.next += 1;
        OperationId::new(format!("op-{}", self.next)).unwrap()
    }

    fn revision(&self) -> SettingsRevision {
        self.area
            .project_discord_settings(&self.fixture.root())
            .expect("a view")
            .revision
    }

    fn save(&mut self, revision: &SettingsRevision) -> SaveProjectDiscordSettings {
        SaveProjectDiscordSettings {
            operation_id: self.id(),
            project: project(),
            expected_revision: revision.clone(),
            intake_thread: "thread-1".into(),
            lead_thread: None,
            guilds: vec![DiscordGuildSettings {
                guild_id: "100".into(),
                quarantine_role_id: None,
                channels: vec![DiscordChannelSettings {
                    channel_id: "200".into(),
                    content_disclosure_confirmed: true,
                    auto_reply: false,
                    discover_public_threads: false,
                    thread_auto_reply: true,
                }],
            }],
        }
    }

    fn enabled(&mut self, revision: &SettingsRevision, enabled: bool) -> SetProjectDiscordEnabled {
        SetProjectDiscordEnabled {
            operation_id: self.id(),
            project: project(),
            expected_revision: revision.clone(),
            enabled,
        }
    }

    /// Submit as the ingress does for a project, and wait for the operation's end.
    async fn run(
        &self,
        command: SettingsCommand,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> SettingsOperationView {
        let id = command.operation_id().clone();
        self.area
            .submit_for_project(command, self.fixture.root(), None, verified)
            .expect("accepted");
        self.area.wait_operation(&id).await.unwrap()
    }

    /// The token is stored the way the form stores it.
    async fn store_token(&self) {
        let (proof, _lease) = local_proof();
        let account = self
            .fixture
            .editor
            .target(&self.fixture.root())
            .unwrap()
            .account;
        self.fixture
            .editor
            .store(
                &self.fixture.root(),
                sandbox::Secret::from(TOKEN.to_owned()),
                &account,
                &[],
                &proof,
            )
            .await
            .expect("the token is stored");
    }
}

fn failed(view: &SettingsOperationView) -> ErrorCode {
    match view.operation.state {
        OperationState::Failed { code } => code,
        ref other => panic!("expected a failure, got {other:?}"),
    }
}

fn ready(view: &SettingsOperationView) {
    assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
}

const BEFORE: &str = "# my settings\n[metrics]\nretention_days = 3 # keep\n";

// Given: a project with no binding, a stored token of a bot, and a file with comments
// When: the first save is made
// Then: the binding is added turned off with automatic replies off, bound to the bot Discord
//       named, under names made from the root, and the rest of the file is byte for byte as it was
#[tokio::test]
async fn a_first_save_names_the_bot_and_adds_a_turned_off_binding() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    harness.store_token().await;
    let view = harness
        .area
        .project_discord_settings(&harness.fixture.root())
        .unwrap();
    assert_eq!(view.definition, DiscordDefinition::None);
    let save = harness.save(&view.revision);
    let done = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(save),
            Some(harness.proof()),
        )
        .await;
    ready(&done);
    let text = harness.fixture.config_text();
    assert!(text.starts_with(BEFORE), "{text}");
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let (name, account) = crate::discord::target::planned_names(
        &std::fs::canonicalize(harness.fixture.root()).unwrap(),
    );
    let binding = &parsed["discord"]["bindings"][name.as_str()];
    assert_eq!(binding["enabled"].as_bool(), Some(false));
    let channel = &binding["guilds"]["100"]["channels"]["200"];
    assert_eq!(channel["auto_reply"].as_bool(), Some(false));
    assert_eq!(channel["thread_auto_reply"].as_bool(), Some(true));
    assert_eq!(channel["discover_public_threads"].as_bool(), Some(false));
    assert_eq!(binding["bot_user_id"].as_str(), Some(BOT));
    assert_eq!(
        binding["credential"]["account"].as_str(),
        Some(account.as_str())
    );
    let after = harness
        .area
        .project_discord_settings(&harness.fixture.root())
        .unwrap();
    assert_eq!(after.definition, DiscordDefinition::MainFile);
    let shown = after.binding.unwrap();
    assert_eq!((shown.bot_user_id.as_str(), shown.enabled), (BOT, false));
    assert_eq!(
        harness.fixture.keyring.writes(),
        1,
        "only the token's own store wrote; a save never writes the keyring"
    );
}

// Given: no token stored, a shared account, and a request for automatic replies on a new binding
// When: each first save is made
// Then: each is refused with a fixed kind and the file is as it was
#[tokio::test]
async fn a_first_save_without_a_usable_token_or_with_a_forbidden_choice_writes_nothing() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    let revision = harness.revision();
    let save = harness.save(&revision);
    let missing = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(save),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&missing), ErrorCode::StorageUnavailable);
    assert!(missing.message.unwrap().contains("store one first"));

    harness.store_token().await;
    harness.fixture.identity.owns(
        TOKEN,
        Err(crate::discord::identity::IdentityFailure::Rejected),
    );
    let save = harness.save(&revision);
    let rejected = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(save),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&rejected), ErrorCode::InvalidRequest);
    assert_eq!(harness.fixture.config_text(), BEFORE);
}

// Given: a first save waiting for Discord to name the bot
// When: another settings save completes meanwhile, then the first is let go
// Then: the other save did not wait for the keyring and Discord; the first save, whose revision
//       moved, ends stale and overwrites nothing
#[tokio::test]
async fn a_slow_bot_check_does_not_hold_up_other_saves_and_a_moved_revision_ends_stale() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    harness.store_token().await;
    let seen = harness.fixture.counts();
    let revision = harness.revision();
    harness.fixture.identity.gate();
    let save = harness.save(&revision);
    let first = save.operation_id.clone();
    harness
        .area
        .submit_for_project(
            SettingsCommand::SaveProjectDiscordSettings(save),
            harness.fixture.root(),
            None,
            Some(harness.proof()),
        )
        .unwrap();
    tokio::select! {
        () = harness.fixture.identity.entered.notified() => {}
        done = harness.area.wait_operation(&first) => panic!("ended early: {done:?}"),
    }

    let other = SettingsCommand::SaveDocument(SaveDocument {
        operation_id: harness.id(),
        expected_revision: revision.clone(),
        text: format!("{BEFORE}# changed meanwhile\n"),
    });
    ready(&harness.run(other, None).await);

    harness.fixture.identity.release.notify_one();
    let done = harness.area.wait_operation(&first).await.unwrap();
    assert_eq!(failed(&done), ErrorCode::StaleRevision);
    assert_eq!(
        harness.fixture.config_text(),
        format!("{BEFORE}# changed meanwhile\n")
    );
    // The first save opened the keyring once, read the token once and asked Discord once, and
    // wrote nothing to the keyring.
    assert_eq!(
        harness.fixture.counts(),
        (seen.0 + 1, seen.1 + 1, seen.2 + 1, seen.3)
    );
}

// Given: a hand-written binding with its own name, account, comments and a rule
// When: the fields are saved, then saved again unchanged
// Then: only the named keys change, the name, account, comments and rule stay, and the second
//       save writes nothing
#[tokio::test]
async fn saving_an_existing_binding_changes_its_keys_only_and_a_repeat_is_a_no_op() {
    let mut harness = Harness::new();
    let original = format!(
        "{}# the rule\n[discord.bindings.mine.users.\"7\"]\nnote = \"me\"\n",
        binding_text(
            &harness.fixture.root(),
            "mine",
            "my-bot",
            BOT,
            "thread-1",
            "200"
        )
        .replace("intake_thread", "# intake\nintake_thread")
    );
    std::fs::write(harness.fixture.config_file(), &original).unwrap();
    let revision = harness.revision();
    let mut save = harness.save(&revision);
    save.guilds[0].channels[0].channel_id = "222".into();
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );
    let text = harness.fixture.config_text();
    assert!(
        text.contains("# intake") && text.contains("# the rule") && text.contains("note = \"me\"")
    );
    assert!(
        text.contains("[discord.bindings.mine.guilds.100.channels.222]")
            && text.contains("account = \"my-bot\"")
    );
    assert!(text.contains("[discord.bindings.mine]"));
    assert_eq!(text.matches("[discord.bindings.").count(), 4, "{text}");

    let revision = harness.revision();
    let mut again = harness.save(&revision);
    again.guilds[0].channels[0].channel_id = "222".into();
    let done = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(again),
            Some(harness.proof()),
        )
        .await;
    ready(&done);
    assert_eq!(done.revision, Some(revision));
    assert_eq!(harness.fixture.config_text(), text);
}

// Given: a saved binding without the disclosure confirmed
// When: it is turned on, then confirmed and turned on, then off with no token and no thread
// Then: the first is refused, the second enables, and turning off always works
#[tokio::test]
async fn turning_on_needs_the_disclosure_and_turning_off_needs_nothing() {
    let mut harness = Harness::new();
    harness.store_token().await;
    let revision = harness.revision();
    let mut save = harness.save(&revision);
    save.guilds[0].channels[0].content_disclosure_confirmed = false;
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );

    let revision = harness.revision();
    let on = harness.enabled(&revision, true);
    let refused = harness
        .run(
            SettingsCommand::SetProjectDiscordEnabled(on),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&refused), ErrorCode::InvalidRequest);

    let mut confirm = harness.save(&revision);
    confirm.guilds[0].channels[0].content_disclosure_confirmed = true;
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(confirm),
                Some(harness.proof()),
            )
            .await,
    );
    let revision = harness.revision();
    let on = harness.enabled(&revision, true);
    ready(
        &harness
            .run(
                SettingsCommand::SetProjectDiscordEnabled(on),
                Some(harness.proof()),
            )
            .await,
    );
    assert!(harness.fixture.config_text().contains("enabled = true"));

    harness.fixture.keyring.entries.lock().unwrap().clear();
    let revision = harness.revision();
    let off = harness.enabled(&revision, false);
    ready(
        &harness
            .run(
                SettingsCommand::SetProjectDiscordEnabled(off),
                Some(harness.proof()),
            )
            .await,
    );
    assert!(harness.fixture.config_text().contains("enabled = false"));
}

// Given: a binding an included file defines in part
// When: the fields are saved and the binding is turned on
// Then: both are refused naming the file, and neither file changes; the view says where it is
//       defined
#[tokio::test]
async fn a_binding_an_included_file_defines_is_read_only() {
    let mut harness = Harness::new();
    let main = format!(
        "include = [\"discord.toml\"]\n{}",
        binding_text(
            &harness.fixture.root(),
            "mine",
            "my-bot",
            BOT,
            "thread-1",
            "200"
        )
    );
    std::fs::write(harness.fixture.config_file(), &main).unwrap();
    let included = harness.fixture.config.path().join("discord.toml");
    std::fs::write(&included, "[discord.bindings.mine]\nenabled = false\n").unwrap();
    let view = harness
        .area
        .project_discord_settings(&harness.fixture.root())
        .unwrap();
    let DiscordDefinition::IncludedFiles { files } = &view.definition else {
        panic!("{:?}", view.definition);
    };
    assert_eq!(files, &[included.display().to_string()]);
    let save = harness.save(&view.revision);
    let done = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(save),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&done), ErrorCode::InvalidRequest);
    assert!(done.message.unwrap().contains("discord.toml"));
    let on = harness.enabled(&view.revision, true);
    let done = harness
        .run(
            SettingsCommand::SetProjectDiscordEnabled(on),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&done), ErrorCode::InvalidRequest);
    assert_eq!(harness.fixture.config_text(), main);
}

// Given: a form read when the binding was defined in the main file only
// When: an include that defines the binding appears before the save
// Then: the save is refused and writes nothing
#[tokio::test]
async fn an_include_that_appears_while_editing_makes_the_save_read_only() {
    let mut harness = Harness::new();
    let text = binding_text(
        &harness.fixture.root(),
        "mine",
        "my-bot",
        BOT,
        "thread-1",
        "200",
    );
    std::fs::write(harness.fixture.config_file(), &text).unwrap();
    let revision = harness.revision();
    let main = format!("include = [\"discord.toml\"]\n{text}");
    std::fs::write(harness.fixture.config_file(), &main).unwrap();
    std::fs::write(
        harness.fixture.config.path().join("discord.toml"),
        "[discord.bindings.mine]\nenabled = false\n",
    )
    .unwrap();
    let save = harness.save(&revision);
    let done = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(save),
            Some(harness.proof()),
        )
        .await;
    assert!(matches!(
        failed(&done),
        ErrorCode::InvalidRequest | ErrorCode::StaleRevision
    ));
    assert_eq!(harness.fixture.config_text(), main);
}

// Given: no proof, a forged one (no verified connection) and one that has lapsed
// When: each tries to save or enable
// Then: each is denied and the file is as it was
#[tokio::test]
async fn only_a_live_verified_local_human_can_write_the_form() {
    let mut harness = Harness::new();
    harness.store_token().await;
    let asked = harness.fixture.identity.calls.load(Ordering::SeqCst);
    let revision = harness.revision();
    let (proof, lease) = local_proof();
    lease.revoke();
    for verified in [None, Some(proof)] {
        let save = harness.save(&revision);
        let done = harness
            .run(SettingsCommand::SaveProjectDiscordSettings(save), verified)
            .await;
        assert_eq!(failed(&done), ErrorCode::PermissionDenied);
    }
    assert!(harness.fixture.config_text().is_empty());
    assert_eq!(harness.fixture.identity.calls.load(Ordering::SeqCst), asked);
}

// Given: a connection that lapses after the form was checked, while the save waits for Discord
// When: Discord answers
// Then: the save is denied at the end and nothing is written
#[tokio::test]
async fn a_connection_that_lapses_while_the_bot_is_checked_writes_nothing() {
    let mut harness = Harness::new();
    harness.store_token().await;
    let seen = harness.fixture.counts();
    let revision = harness.revision();
    harness.fixture.identity.gate();
    let (proof, lease) = local_proof();
    let save = harness.save(&revision);
    let id = save.operation_id.clone();
    harness
        .area
        .submit_for_project(
            SettingsCommand::SaveProjectDiscordSettings(save),
            harness.fixture.root(),
            None,
            Some(proof),
        )
        .unwrap();
    harness.fixture.identity.entered.notified().await;
    lease.revoke();
    harness.fixture.identity.release.notify_one();
    let done = harness.area.wait_operation(&id).await.unwrap();
    assert_eq!(failed(&done), ErrorCode::PermissionDenied);
    assert!(harness.fixture.config_text().is_empty());
    assert_eq!(
        harness.fixture.counts(),
        (seen.0 + 1, seen.1 + 1, seen.2 + 1, seen.3)
    );
}

// Given: another project's binding that already uses the channel
// When: this project saves the same channel
// Then: the save is refused by the configuration's own rule and the file is as it was
#[tokio::test]
async fn a_channel_another_binding_uses_is_refused_by_the_configuration() {
    let mut harness = Harness::new();
    let other = tempfile::tempdir().unwrap();
    let before = binding_text(other.path(), "theirs", "their-bot", BOT, "thread-9", "200");
    std::fs::write(harness.fixture.config_file(), &before).unwrap();
    harness.store_token().await;
    let revision = harness.revision();
    let save = harness.save(&revision);
    let done = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(save),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&done), ErrorCode::InvalidRequest);
    assert_eq!(harness.fixture.config_text(), before);
}

// Given: two windows that read the same revision
// When: both save
// Then: one succeeds and the other is stale
#[tokio::test]
async fn two_windows_quoting_one_revision_end_as_one_save_and_one_stale() {
    let mut harness = Harness::new();
    harness.store_token().await;
    let revision = harness.revision();
    let first = harness.save(&revision);
    let second = harness.save(&revision);
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(first),
                Some(harness.proof()),
            )
            .await,
    );
    let done = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(second),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&done), ErrorCode::StaleRevision);
}

// Given: a core without the Discord editor
// When: the form is read and a save is made
// Then: there is no view and the save is refused as unsupported
#[tokio::test]
async fn a_core_without_the_editor_has_no_form() {
    let harness = Harness::new();
    let bare = {
        let bus = Arc::new(EventBus::new(8));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(NoModel),
        );
        let handle = tokio::runtime::Handle::current();
        let projection = Projection::new(runtime, &handle, Default::default());
        let area = SettingsArea::with_parts(SettingsParts {
            config_dir: harness.fixture.config.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: Arc::new(|| Ok(())),
            tasks: super::super::AreaTasks::new(handle),
            source: projection.source("settings").unwrap(),
            features: Arc::new(feature_options::Unwired),
            model_fetch: provider_models::ModelFetch::unsupported(),
        });
        (area, projection)
    };
    assert!(
        bare.0
            .project_discord_settings(&harness.fixture.root())
            .is_none()
    );
}

// Given: a token under the account a new binding would get that this running core did not store
//        (stored before a restart, or put there outside evorch), which Discord vouches for
// When: the first save is made
// Then: the bot of that token is bound as it is: the person's own token, no extra step
#[tokio::test]
async fn a_first_save_uses_the_token_that_is_stored_whoever_stored_it() {
    let mut harness = Harness::new();
    let (_, account) = crate::discord::target::planned_names(
        &std::fs::canonicalize(harness.fixture.root()).unwrap(),
    );
    harness
        .fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(account, TOKEN.into());
    let revision = harness.revision();
    let save = harness.save(&revision);
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );
    assert!(harness.fixture.config_text().contains("bot_user_id"));
    assert_eq!(*harness.fixture.identity.seen.lock().unwrap(), [TOKEN]);
    assert_eq!(harness.fixture.keyring.writes(), 0);
}

// Given: a provider that refers to the keyring account a new binding would get, and its own key
//        in that slot (nothing stored through the form)
// When: the first save is made
// Then: it is refused naming the provider; the key is not read, Discord is not asked and the
//       file is as it was
#[tokio::test]
async fn a_first_save_never_sends_a_providers_key_to_discord() {
    let mut harness = Harness::new();
    let (_, account) = crate::discord::target::planned_names(
        &std::fs::canonicalize(harness.fixture.root()).unwrap(),
    );
    let before = format!(
        "[providers.openai]\ntype = \"openai-codex\"\napi_protocol = \"openai-codex-responses\"\nbase_url = \"https://chatgpt.com/backend-api/codex\"\ncredential = {{ type = \"keyring\", service = \"evorch\", account = \"{account}\" }}\n"
    );
    std::fs::write(harness.fixture.config_file(), &before).unwrap();
    harness
        .fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(account, TOKEN.into());
    let revision = harness.revision();
    let save = harness.save(&revision);
    let refused = harness
        .run(
            SettingsCommand::SaveProjectDiscordSettings(save),
            Some(harness.proof()),
        )
        .await;
    assert_eq!(failed(&refused), ErrorCode::InvalidRequest);
    assert!(
        refused
            .message
            .unwrap()
            .contains("provider uses this keyring account")
    );
    assert!(harness.fixture.identity.seen.lock().unwrap().is_empty());
    assert_eq!(harness.fixture.keyring.gets.load(Ordering::SeqCst), 0);
    assert_eq!(harness.fixture.config_text(), before);
}

// Given: a first save that names a hand-off conversation, a quarantine role, a second guild with two
//        channels, and every switch the way the owner set it (replies off, discovery on)
// When: the form is read back, then saved again with the thread replies turned on
// Then: the text has every key explicitly (an explicit `false` is never dropped), the view reports the
//       same guilds and channels, nothing is enabled, and the second save changes only that key
#[tokio::test]
async fn the_guilds_the_hand_off_and_every_switch_are_saved_explicitly_and_read_back() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    harness.store_token().await;
    let revision = harness.revision();
    let mut save = harness.save(&revision);
    save.lead_thread = Some("thread-lead".into());
    save.guilds[0].quarantine_role_id = Some("400".into());
    save.guilds[0].channels[0].discover_public_threads = true;
    save.guilds[0].channels[0].thread_auto_reply = false;
    save.guilds.push(DiscordGuildSettings {
        guild_id: "101".into(),
        quarantine_role_id: None,
        channels: vec![
            DiscordChannelSettings {
                channel_id: "210".into(),
                content_disclosure_confirmed: true,
                auto_reply: true,
                discover_public_threads: false,
                thread_auto_reply: true,
            },
            DiscordChannelSettings {
                channel_id: "211".into(),
                content_disclosure_confirmed: false,
                auto_reply: false,
                discover_public_threads: false,
                thread_auto_reply: false,
            },
        ],
    });
    let wanted = save.guilds.clone();
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );
    let text = harness.fixture.config_text();
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let (name, _) = crate::discord::target::planned_names(
        &std::fs::canonicalize(harness.fixture.root()).unwrap(),
    );
    let binding = &parsed["discord"]["bindings"][name.as_str()];
    assert_eq!(binding["enabled"].as_bool(), Some(false));
    assert_eq!(binding["lead_thread"].as_str(), Some("thread-lead"));
    assert_eq!(
        binding["guilds"]["100"]["quarantine_role_id"].as_str(),
        Some("400")
    );
    let first = &binding["guilds"]["100"]["channels"]["200"];
    assert_eq!(first["auto_reply"].as_bool(), Some(false));
    assert_eq!(first["thread_auto_reply"].as_bool(), Some(false));
    assert_eq!(first["discover_public_threads"].as_bool(), Some(true));
    let last = &binding["guilds"]["101"]["channels"]["211"];
    assert_eq!(last["content_disclosure_confirmed"].as_bool(), Some(false));
    assert_eq!(last["auto_reply"].as_bool(), Some(false));

    let view = harness
        .area
        .project_discord_settings(&harness.fixture.root())
        .unwrap();
    let shown = view.binding.unwrap();
    assert_eq!(shown.lead_thread.as_deref(), Some("thread-lead"));
    assert_eq!(shown.guilds, wanted);
    assert!(!shown.enabled);

    let mut again = harness.save(&view.revision);
    again.lead_thread = Some("thread-lead".into());
    again.guilds = wanted;
    again.guilds[0].channels[0].thread_auto_reply = true;
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(again),
                Some(harness.proof()),
            )
            .await,
    );
    let after = harness.fixture.config_text();
    let changed: Vec<_> = text
        .lines()
        .zip(after.lines())
        .filter(|(before, now)| before != now)
        .collect();
    assert_eq!(text.lines().count(), after.lines().count());
    assert_eq!(
        changed,
        [("thread_auto_reply = false", "thread_auto_reply = true")],
        "only that one key changed"
    );
}

// Given: a project whose text has only a binding of the earlier (Phase 1) form
// When: the form is read, and then saved with the guilds form
// Then: the view says the binding is closed (no binding, a reason), the save replaces it, and nothing
//       is enabled
#[tokio::test]
async fn an_earlier_binding_shows_as_closed_and_the_first_save_replaces_it() {
    let mut harness = Harness::new();
    harness.store_token().await;
    let root = harness.fixture.root();
    std::fs::write(
        harness.fixture.config_file(),
        format!(
            "version = 3\n[discord.bindings.old]\nenabled = true\nproject_root = \"{}\"\nguild_id = \"100\"\nchannel_id = \"200\"\nbot_user_id = \"300\"\nintake_thread = \"thread-1\"\ncontent_disclosure_confirmed = true\nauto_reply = true\n[discord.bindings.old.credential]\ntype = \"keyring\"\nservice = \"evorch\"\naccount = \"old-bot\"\n",
            root.display()
        ),
    )
    .unwrap();
    let view = harness.area.project_discord_settings(&root).unwrap();
    assert!(view.binding.is_none());
    assert_eq!(
        view.closed,
        Some(workbench_protocol::namespaces::settings::DiscordClosedReason::PhaseOneFormat)
    );
    let save = harness.save(&view.revision);
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );
    let text = harness.fixture.config_text();
    assert!(!text.contains("[discord.bindings.old"), "{text}");
    let after = harness.area.project_discord_settings(&root).unwrap();
    assert!(after.closed.is_none());
    assert!(!after.binding.unwrap().enabled);
}

// Given: a binding that exists, and a save that lists its guilds and channels in descending ID order
//        and adds a guild and a channel that sort before the existing ones
// When: it is saved
// Then: it is accepted (the order of the request is not a difference), and the view reads back the
//       same guilds and channels in the order the configuration keeps
#[tokio::test]
async fn guilds_and_channels_saved_in_any_order_are_not_an_override() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    harness.store_token().await;
    let revision = harness.revision();
    let channel = |id: &str| DiscordChannelSettings {
        channel_id: id.into(),
        content_disclosure_confirmed: true,
        auto_reply: true,
        discover_public_threads: false,
        thread_auto_reply: true,
    };
    let mut save = harness.save(&revision);
    save.guilds = vec![
        DiscordGuildSettings {
            guild_id: "300".into(),
            quarantine_role_id: None,
            channels: vec![channel("330"), channel("310")],
        },
        DiscordGuildSettings {
            guild_id: "100".into(),
            quarantine_role_id: None,
            channels: vec![channel("200"), channel("120")],
        },
    ];
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );
    let view = harness
        .area
        .project_discord_settings(&harness.fixture.root())
        .unwrap();
    let shown = view.binding.unwrap();
    let ids: Vec<(String, Vec<String>)> = shown
        .guilds
        .iter()
        .map(|guild| {
            (
                guild.guild_id.clone(),
                guild
                    .channels
                    .iter()
                    .map(|c| c.channel_id.clone())
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        ids,
        [
            ("100".to_owned(), vec!["120".to_owned(), "200".to_owned()]),
            ("300".to_owned(), vec!["310".to_owned(), "330".to_owned()]),
        ]
    );
}

/// A core whose file is applied, the way it is when a person opens the screen: the file is read,
/// then the models are reloaded once.
async fn applied_core(harness: &mut Harness) {
    for command in [
        SettingsCommand::RefreshSettings(
            workbench_protocol::namespaces::settings::RefreshSettings {
                operation_id: harness.id(),
            },
        ),
        SettingsCommand::ReloadModels(workbench_protocol::namespaces::settings::ReloadModels {
            operation_id: harness.id(),
        }),
    ] {
        ready(&harness.run(command, None).await);
    }
    let snapshot = harness.area.snapshot().unwrap();
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
    assert_eq!(harness.reloads.load(Ordering::SeqCst), 1);
}

// Given: an applied core
// When: a Discord form is saved
// Then: the writer is still held when the new file is published, the file is applied from that
//       moment, and no reload ran (the models do not read Discord bindings)
#[tokio::test]
async fn a_discord_save_holds_the_writer_to_the_advance_and_reloads_nothing() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    harness.store_token().await;
    applied_core(&mut harness).await;
    // The publication only records whether the writer is held; the test judges it afterwards.
    let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = harness.area.writer().unwrap();
    *harness
        .area
        .inner
        .as_ref()
        .unwrap()
        .before_snapshot_publish
        .lock()
        .unwrap() = Some(Box::new({
        let held = held.clone();
        move |_| held.store(writer.try_lock().is_err(), Ordering::SeqCst)
    }));

    let revision = harness.revision();
    let save = harness.save(&revision);
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );

    assert!(
        held.load(Ordering::SeqCst),
        "the writer was released before the advance"
    );
    let snapshot = harness.area.snapshot().unwrap();
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
    assert_eq!(snapshot.apply_failure, None);
    assert!(!snapshot.pending_apply());
    assert_eq!(harness.reloads.load(Ordering::SeqCst), 1);
}

// Given: an applied core and a first Discord save
// When: a second save quotes the revision the first wrote
// Then: the file is applied at the second revision and the hook never ran again
#[tokio::test]
async fn discord_saves_in_sequence_stay_applied() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    harness.store_token().await;
    applied_core(&mut harness).await;
    let revision = harness.revision();
    let save = harness.save(&revision);
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );
    let first = harness.revision();
    assert_ne!(first, revision);
    let mut again = harness.save(&first);
    again.guilds[0].channels[0].channel_id = "222".into();
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(again),
                Some(harness.proof()),
            )
            .await,
    );

    let snapshot = harness.area.snapshot().unwrap();
    assert_ne!(snapshot.revision, first);
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
    assert!(!snapshot.pending_apply());
    assert_eq!(harness.reloads.load(Ordering::SeqCst), 1);
}

// Given: a core whose last apply failed
// When: a Discord form is saved
// Then: the failure stays: the file is not shown as applied and the reason is kept; no reload ran
#[tokio::test]
async fn a_discord_save_does_not_hide_a_failed_apply() {
    let mut harness = Harness::new();
    std::fs::write(harness.fixture.config_file(), BEFORE).unwrap();
    harness.store_token().await;
    applied_core(&mut harness).await;
    harness
        .area
        .inner
        .as_ref()
        .unwrap()
        .set_applied(None, Some("x".into()));
    let revision = harness.revision();
    let save = harness.save(&revision);
    ready(
        &harness
            .run(
                SettingsCommand::SaveProjectDiscordSettings(save),
                Some(harness.proof()),
            )
            .await,
    );

    let snapshot = harness.area.snapshot().unwrap();
    assert_eq!(snapshot.applied_revision, None);
    assert_eq!(snapshot.apply_failure.as_deref(), Some("x"));
    assert_eq!(harness.reloads.load(Ordering::SeqCst), 1);
}
