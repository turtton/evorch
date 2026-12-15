//! The Claude Agent SDK sign-in through the host's production command path (ADR 0048): the
//! pinned Claude Code's own `auth login --claudeai` in the product sandbox behind the restricted
//! relay, against a loopback TLS stand-in of the two official hosts. No real account: every
//! credential is made when a test runs.
//!
//! Like the SDK E2E these need the pinned bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail,
//! never skip, without it. They run under nextest (a process each).

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod common;

#[path = "../../providers/tests/claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use mock::Mock;
use profile::Profile;
use providers::provider::claude_agent_sdk::{
    LoopbackUpstream, ManagedProfile, Readiness, managed_root, set_managed_bundle_for_tests,
    sign_in_trees,
};
use sandbox::{CredentialError, CredentialStore, Secret, SpawnLedger};
use serde_json::json;
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        auth::{AuthArea, AuthParts, ClaudeSdk, DraftSignIns, ProviderLogins},
        settings::{SettingsArea, SettingsParts},
    },
    commands::CommandService,
};
use workbench_protocol::{
    commands::{Command, CommandResult},
    errors::ErrorCode,
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{OperationId, SessionId},
    namespaces::{
        auth::*,
        settings::{
            ModelInput, ProviderInput, SaveDocument, SaveProvider, SettingsCommand, SettingsQuery,
            SettingsReply, SettingsRevision, SubscriptionKind,
        },
    },
    operation::OperationState,
    queries::{Query, QueryReply},
};

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

fn bundle() -> PathBuf {
    let dir = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect(
        "EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`; these tests never skip",
    );
    PathBuf::from(dir)
}

/// A keychain that counts what is asked of it.
#[derive(Default)]
struct CountingStore {
    asked: AtomicUsize,
    token: std::sync::atomic::AtomicBool,
}

impl CredentialStore for CountingStore {
    fn get(&self, _: &str) -> Result<Option<Secret>, CredentialError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .token
            .load(Ordering::SeqCst)
            .then(|| Secret::from("a-native-token".to_owned())))
    }

    fn set(&self, _: &str, _: &Secret) -> Result<(), CredentialError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn delete(&self, _: &str) -> Result<(), CredentialError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

const SAVED: &str = "version = 3\n\
[providers.claude-personal]\n\
type = 'anthropic-subscription'\n\
credential = { type = 'keyring', service = 'evorch', account = 'claude-personal' }\n\
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n";

struct Rig {
    root: tempfile::TempDir,
    host: CommandHost,
    auth: AuthArea,
    settings: SettingsArea,
    drafts: Arc<DraftSignIns>,
    ledger: SpawnLedger,
    keyring: Arc<CountingStore>,
    events: workbench_host::subscriptions::Subscription,
    mock: Mock,
    profile: Profile,
    code: String,
    /// How often the models were reloaded (a saved settings change was applied).
    reloads: Arc<AtomicUsize>,
}

impl Rig {
    /// A host over a config directory holding `config`, signing in against a stand-in that
    /// grants `code` the tokens of one synthetic profile.
    async fn new(config: &str) -> Self {
        set_managed_bundle_for_tests(Some(bundle()));
        let mock = Mock::start().await;
        let root = tempfile::Builder::new()
            .prefix("sg")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::write(root.path().join("config.toml"), config).unwrap();
        let profile = Profile::create(root.path(), "max", false);
        let code = profile::unique("synthetic-code");
        mock.enable_oauth("not-issued-yet", "not-issued-yet");
        mock.grant_code(&code, &profile.access, &profile.refresh);
        mock.oauth_profile(profile.service_profile(json!(false)));
        Self::assemble(
            root,
            mock,
            profile,
            code,
            Arc::new(CountingStore::default()),
        )
    }

    /// The same config directory, stand-in and keychain under a new host: the core started
    /// again.
    fn restarted(self) -> Self {
        let Self {
            root,
            mock,
            profile,
            code,
            keyring,
            ..
        } = self;
        Self::assemble(root, mock, profile, code, keyring)
    }

    fn assemble(
        root: tempfile::TempDir,
        mock: Mock,
        profile: Profile,
        code: String,
        keyring: Arc<CountingStore>,
    ) -> Self {
        let ca = root.path().join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let upstream = LoopbackUpstream::new(mock.addr, ca).unwrap();
        let reloads = Arc::new(AtomicUsize::new(0));
        let counted = reloads.clone();
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let tasks = AreaTasks::new(tokio::runtime::Handle::current());
        let sdk = ClaudeSdk::product_adjusted(
            root.path().to_path_buf(),
            ledger.clone(),
            Arc::new(move |config| config.redirected_to(upstream.clone())),
        );
        let auth = AuthArea::with_parts(AuthParts {
            config_dir: root.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            credentials: keyring.clone(),
            tasks: tasks.clone(),
            source: host.projection().source("auth").unwrap(),
            starter: Arc::new(
                ProviderLogins::new(keyring.clone())
                    .with_config_dir(root.path().to_path_buf())
                    .with_claude_sdk(sdk.clone()),
            ),
            login_timeout: std::time::Duration::from_secs(3600),
            claude_sdk: sdk,
        });
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: root.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            tasks: tasks.clone(),
            source: host.projection().source("settings").unwrap(),
            features: Arc::new(workbench_host::areas::settings::feature_options::Unwired),
            model_fetch: workbench_host::areas::settings::provider_models::ModelFetch::unsupported(
            ),
        });
        let areas = Areas {
            auth: auth.clone(),
            settings: settings.clone(),
            ..Default::default()
        };
        let drafts = areas
            .bind_sign_in(tasks)
            .expect("the settings area is wired");
        let host = host.with_areas(areas);
        let events = host
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        Self {
            root,
            host,
            auth,
            settings,
            drafts,
            ledger,
            keyring,
            events,
            mock,
            profile,
            code,
            reloads,
        }
    }

    fn dir(&self) -> &Path {
        self.root.path()
    }

    fn managed(&self, name: &str) -> ManagedProfile {
        ManagedProfile::locate(self.dir(), name)
    }

    fn run(&mut self, command: AuthCommand) -> CommandResult {
        *self
            .host
            .handle_command(Command::Auth(command), common::web())
            .unwrap()
            .result
            .expect("a result")
    }

    /// Starts a login and returns once it waits for the code, with its page.
    async fn start(&mut self, id: &str, profile: &str, draft: Option<ProviderInput>) -> String {
        self.run(AuthCommand::StartLogin(StartLogin {
            draft: draft.map(Box::new),
            operation_id: op(id),
            profile: profile.into(),
        }));
        loop {
            let envelope = self.events.recv().await.expect("the subscription is open");
            if let UiEvent::Auth(AuthEvent::LoginChanged { login_id }) = envelope.event
                && login_id == op(id)
            {
                break;
            }
        }
        match self.query(AuthQuery::GetLogin { login_id: op(id) }) {
            AuthReply::Login(view) => view.authorize_url.expect("a waiting login has a page"),
            other => panic!("{other:?}"),
        }
    }

    fn paste(&mut self, id: &str, text: &str) -> LoginInputOutcome {
        match self.run(AuthCommand::SubmitLoginInput(SubmitLoginInput {
            login_id: op(id),
            input: SecretValue::new(text),
        })) {
            CommandResult::Auth(AuthResult::LoginInput(outcome)) => outcome,
            other => panic!("{other:?}"),
        }
    }

    async fn settled(&self, id: &str) -> workbench_protocol::namespaces::auth::AuthOperationView {
        self.auth.wait_operation(&op(id)).await.unwrap()
    }

    fn query(&self, query: AuthQuery) -> AuthReply {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Auth(query),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Auth(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    fn slot(&self, profile: &str) -> CredentialSlot {
        match self.query(AuthQuery::GetCredentialStatus {}) {
            AuthReply::Status(status) => status
                .slots
                .into_iter()
                .find(|slot| slot.profile == profile)
                .expect("a slot"),
            other => panic!("{other:?}"),
        }
    }

    fn input_of(&self, url: &str) -> String {
        format!("{}#{}", self.code, state_of(url))
    }

    fn revision(&self) -> SettingsRevision {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => snapshot.revision,
            other => panic!("{other:?}"),
        }
    }

    async fn save_with_sign_in(&mut self, id: &str, name: &str, login: &str) -> OperationState {
        let command = SettingsCommand::SaveProvider(Box::new(SaveProvider {
            sign_in: Some(op(login)),
            api_key: None,
            operation_id: op(id),
            expected_revision: self.revision(),
            original_name: None,
            provider: subscription(name),
            management_key: None,
        }));
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        self.settings
            .wait_operation(&op(id))
            .await
            .unwrap()
            .operation
            .state
    }

    fn account_file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.managed(name).dir().join("account")).ok()
    }

    fn stored_credential(&self, name: &str) -> Option<Vec<u8>> {
        std::fs::read(self.managed(name).store().join(".credentials.json")).ok()
    }
}

fn subscription(name: &str) -> ProviderInput {
    ProviderInput::Subscription {
        name: name.into(),
        kind: SubscriptionKind::AnthropicSubscription,
        account: String::new(),
        base_url: "https://api.anthropic.com".into(),
        models: vec![ModelInput {
            id: "claude-sonnet-4-6".into(),
            enabled: true,
            kind: None,
            context_override: None,
        }],
        excluded_models: vec![],
        default_model: "claude-sonnet-4-6".into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
    }
}

fn state_of(url: &str) -> String {
    url.split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("state="))
        .unwrap()
        .to_owned()
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

// Given: an Add form of a Claude provider and nothing saved
// When: it signs in (a draft), the code of the page is pasted, the form lists the models and then
//       saves the provider with the sign-in
// Then: the sign-in is kept only until the save, nothing is in the managed root before it,
//       the provider is bound to the account the sign-in showed with its credential in place,
//       no keychain was asked, and no process or sign-in slot is left
#[tokio::test(flavor = "multi_thread")]
async fn an_add_form_signs_in_and_the_save_makes_the_sign_in_the_providers() {
    let mut rig = Rig::new("version = 3\n").await;
    let url = rig
        .start(
            "login-1",
            "claude-personal",
            Some(subscription("claude-personal")),
        )
        .await;
    assert!(
        url.starts_with("https://claude.com/cai/oauth/authorize?"),
        "{url}"
    );
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-1", &input), LoginInputOutcome::Accepted);
    assert_eq!(
        rig.settled("login-1").await.operation.state,
        OperationState::Ready
    );

    assert!(
        rig.drafts.models(&op("login-1")).is_some(),
        "kept for the save"
    );
    assert!(
        !rig.managed("claude-personal").dir().exists(),
        "no provider has the sign-in yet"
    );

    assert_eq!(
        rig.save_with_sign_in("save-1", "claude-personal", "login-1")
            .await,
        OperationState::Ready
    );
    assert!(rig.drafts.models(&op("login-1")).is_none());
    assert_eq!(
        rig.managed("claude-personal").readiness(None),
        Readiness::Ready(rig.profile.account())
    );
    assert!(rig.account_file("claude-personal").is_some());
    assert!(rig.stored_credential("claude-personal").is_some());
    assert_eq!(
        names(&managed_root(rig.dir())).len(),
        1,
        "only the profile is there"
    );
    assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), 0);
    assert_eq!(rig.ledger.child_stats().unconfirmed, 0);
    assert!(rig.ledger.children().is_empty());
    assert_eq!(sign_in_trees().0, 0);
}

// Given: a saved Claude provider that is signed in as one account
// When: another account signs in for the same provider
// Then: the sign-in fails as another account, and the stored credential is as it was
#[tokio::test(flavor = "multi_thread")]
async fn another_account_never_replaces_a_saved_providers_sign_in() {
    let mut rig = Rig::new(SAVED).await;
    let url = rig.start("login-1", "claude-personal", None).await;
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-1", &input), LoginInputOutcome::Accepted);
    assert_eq!(
        rig.settled("login-1").await.operation.state,
        OperationState::Ready
    );
    assert_eq!(
        rig.managed("claude-personal").readiness(None),
        Readiness::Ready(rig.profile.account())
    );
    let before = rig.stored_credential("claude-personal").unwrap();
    let account = rig.account_file("claude-personal").unwrap();

    let stranger = Profile::create(&rig.dir().join("other"), "max", false);
    rig.mock
        .grant_code(&rig.code, &stranger.access, &stranger.refresh);
    rig.mock
        .oauth_profile(stranger.service_profile(json!(false)));
    let url = rig.start("login-2", "claude-personal", None).await;
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-2", &input), LoginInputOutcome::Accepted);
    assert_eq!(
        rig.settled("login-2").await.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert_eq!(rig.stored_credential("claude-personal").unwrap(), before);
    assert_eq!(rig.account_file("claude-personal").unwrap(), account);
    assert_eq!(rig.ledger.child_stats().unconfirmed, 0);
    assert!(rig.ledger.children().is_empty());
}

// Given: a login that waits for the code, for a draft and for a saved provider
// When: each is cancelled
// Then: both end as cancelled with nothing written in the managed root, no process left and the
//       sign-in slot free again (the next sign-in starts)
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_sign_in_leaves_nothing_and_frees_the_slot() {
    let mut rig = Rig::new(SAVED).await;
    rig.start("login-1", "claude-personal", None).await;
    rig.run(AuthCommand::CancelLogin(CancelLogin {
        login_id: op("login-1"),
    }));
    assert!(matches!(
        rig.settled("login-1").await.operation.state,
        OperationState::Cancelled { .. }
    ));
    assert!(names(&managed_root(rig.dir())).is_empty());
    assert!(rig.ledger.children().is_empty());
    assert_eq!(sign_in_trees().0, 0);

    rig.start(
        "login-2",
        "claude-personal",
        Some(subscription("claude-personal")),
    )
    .await;
    rig.run(AuthCommand::CancelLogin(CancelLogin {
        login_id: op("login-2"),
    }));
    assert!(matches!(
        rig.settled("login-2").await.operation.state,
        OperationState::Cancelled { .. }
    ));
    assert!(rig.drafts.models(&op("login-2")).is_none());
    assert!(names(&managed_root(rig.dir())).is_empty());
    assert!(rig.ledger.children().is_empty());
    assert_eq!(sign_in_trees().0, 0);
    assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), 0);
}

// Given: a saved Claude provider that uses the Agent SDK
// When: its credential status is refreshed, a key is saved for it, its credential is deleted and a
//       login is started and cancelled
// Then: the slot is the SDK's (Missing, no keychain), the key and the delete are refused, and the
//       keychain was never asked
#[tokio::test(flavor = "multi_thread")]
async fn the_sdk_operations_of_a_managed_provider_never_reach_the_keychain() {
    let mut rig = Rig::new(SAVED).await;
    rig.run(AuthCommand::RefreshCredentials(RefreshCredentials {
        operation_id: op("refresh-1"),
    }));
    rig.settled("refresh-1").await;
    let slot = rig.slot("claude-personal");
    assert!(slot.sdk.is_some(), "{slot:?}");
    assert_eq!(slot.state, CredentialState::Missing);

    rig.run(AuthCommand::SaveApiKey(SaveApiKey {
        operation_id: op("key-1"),
        profile: "claude-personal".into(),
        value: SecretValue::new("a-key"),
    }));
    assert!(matches!(
        rig.settled("key-1").await.operation.state,
        OperationState::Failed { .. }
    ));
    rig.run(AuthCommand::DeleteCredential(DeleteCredential {
        operation_id: op("delete-1"),
        profile: "claude-personal".into(),
        account: "claude-personal".into(),
        shared_with: vec![],
    }));
    assert!(matches!(
        rig.settled("delete-1").await.operation.state,
        OperationState::Failed { .. }
    ));
    rig.start("login-1", "claude-personal", None).await;
    rig.run(AuthCommand::CancelLogin(CancelLogin {
        login_id: op("login-1"),
    }));
    rig.settled("login-1").await;
    assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), 0);
}

// Given: a signed-in saved provider
// When: its credential status is refreshed after the sign-in
// Then: the slot is Present from what the disk says now, still without the keychain
#[tokio::test(flavor = "multi_thread")]
async fn the_status_of_a_managed_provider_follows_its_sign_in_on_disk() {
    let mut rig = Rig::new(SAVED).await;
    let url = rig.start("login-1", "claude-personal", None).await;
    let input = rig.input_of(&url);
    rig.paste("login-1", &input);
    assert_eq!(
        rig.settled("login-1").await.operation.state,
        OperationState::Ready
    );
    rig.run(AuthCommand::RefreshCredentials(RefreshCredentials {
        operation_id: op("refresh-1"),
    }));
    rig.settled("refresh-1").await;
    assert!(matches!(
        rig.slot("claude-personal").state,
        CredentialState::Present { .. }
    ));
    assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), 0);
}

impl Rig {
    async fn change_config(&mut self, id: &str, text: &str) -> OperationState {
        let command = SettingsCommand::SaveDocument(SaveDocument {
            operation_id: op(id),
            expected_revision: self.revision(),
            text: text.to_owned(),
        });
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        self.settings
            .wait_operation(&op(id))
            .await
            .unwrap()
            .operation
            .state
    }

    fn assert_nothing_left(&self) {
        assert!(
            names(&managed_root(self.dir()))
                .iter()
                .all(|name| name.starts_with("p-")),
            "{:?}",
            names(&managed_root(self.dir()))
        );
        assert!(
            self.ledger.children().is_empty(),
            "{:?}",
            self.ledger.children()
        );
        assert_eq!(sign_in_trees().0, 0);
    }

    /// A sign-in of the Add form (a draft) that is complete and kept for the save.
    async fn sign_in_draft(&mut self, id: &str, name: &str) {
        let url = self.start(id, name, Some(subscription(name))).await;
        let input = self.input_of(&url);
        assert_eq!(self.paste(id, &input), LoginInputOutcome::Accepted);
        assert_eq!(
            self.settled(id).await.operation.state,
            OperationState::Ready
        );
    }

    async fn sign_in(&mut self, id: &str, profile: &str) {
        let url = self.start(id, profile, None).await;
        let input = self.input_of(&url);
        assert_eq!(self.paste(id, &input), LoginInputOutcome::Accepted);
        assert_eq!(
            self.settled(id).await.operation.state,
            OperationState::Ready
        );
    }
}

fn failed(code: ErrorCode) -> OperationState {
    OperationState::Failed { code }
}

// Given: a login of a saved provider that waits for the code, and an unrelated settings change that
//        is saved but not applied
// When: the provider is renamed, removed, set to native or given an `sdk_live`, and the code is pasted
// Then: each ends the login as refused, nothing is written for the provider, nothing is left, and
//       the unrelated change is neither applied nor lost
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_changed_during_the_sign_in_ends_it_and_writes_nothing() {
    let other = "[providers.other]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
models = ['m']\n\
default_model = 'm'\n";
    let sdk_live = format!(
        "[providers.claude-personal.sdk_live]\nbundle = '{}'\nstore = '/tmp'\nexpected_account = 'acct-{}'\n",
        bundle().display(),
        "0".repeat(32)
    );
    let changes: [(&str, String); 4] = [
        (
            "renamed",
            SAVED.replace("claude-personal", "claude-renamed") + other,
        ),
        ("removed", format!("version = 3\n{other}")),
        (
            "native",
            format!("{SAVED}backend = {{ type = 'native' }}\n{other}"),
        ),
        ("sdk_live", format!("{SAVED}{sdk_live}{other}")),
    ];
    for (name, text) in changes {
        let mut rig = Rig::new(SAVED).await;
        let url = rig.start("login-1", "claude-personal", None).await;
        assert_eq!(
            rig.change_config("change-1", &text).await,
            OperationState::Ready,
            "{name}"
        );
        let input = rig.input_of(&url);
        assert_eq!(
            rig.paste("login-1", &input),
            LoginInputOutcome::Accepted,
            "{name}"
        );
        assert_eq!(
            rig.settled("login-1").await.operation.state,
            failed(ErrorCode::InvalidRequest),
            "{name}"
        );
        assert!(!rig.managed("claude-personal").dir().exists(), "{name}");
        assert!(
            std::fs::read_to_string(rig.dir().join("config.toml"))
                .unwrap()
                .contains("[providers.other]"),
            "{name}: the unrelated change is kept"
        );
        assert_eq!(
            rig.reloads.load(Ordering::SeqCst),
            0,
            "{name}: nothing was applied"
        );
        rig.assert_nothing_left();
        assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), 0, "{name}");
    }
}

// Given: a provider signed in as one account whose record is then removed
// When: another account signs in, as a new login and as one that was waiting when the record went,
//       and then the core is started again over the same directory
// Then: both are refused, the store is never replaced, and the restarted core refuses the same way
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_record_is_never_replaced_by_another_accounts_sign_in() {
    let mut rig = Rig::new(SAVED).await;
    rig.sign_in("login-1", "claude-personal").await;
    let before = rig.stored_credential("claude-personal").unwrap();
    let record = rig.managed("claude-personal").dir().join("account");

    let stranger = Profile::create(&rig.dir().join("other"), "max", false);
    rig.mock
        .grant_code(&rig.code, &stranger.access, &stranger.refresh);
    rig.mock
        .oauth_profile(stranger.service_profile(json!(false)));

    // The record goes while a login of the other account waits for its code.
    let url = rig.start("login-2", "claude-personal", None).await;
    std::fs::remove_file(&record).unwrap();
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-2", &input), LoginInputOutcome::Accepted);
    assert_eq!(
        rig.settled("login-2").await.operation.state,
        failed(ErrorCode::InvalidRequest)
    );
    assert_eq!(rig.stored_credential("claude-personal").unwrap(), before);
    assert!(!record.exists(), "nothing wrote a record back");

    // A login begun after the record went is refused when it starts.
    rig.run(AuthCommand::StartLogin(StartLogin {
        draft: None,
        operation_id: op("login-3"),
        profile: "claude-personal".into(),
    }));
    assert_eq!(
        rig.settled("login-3").await.operation.state,
        failed(ErrorCode::InvalidRequest)
    );
    rig.assert_nothing_left();

    let mut rig = rig.restarted();
    rig.run(AuthCommand::StartLogin(StartLogin {
        draft: None,
        operation_id: op("login-4"),
        profile: "claude-personal".into(),
    }));
    assert_eq!(
        rig.settled("login-4").await.operation.state,
        failed(ErrorCode::InvalidRequest)
    );
    assert_eq!(rig.stored_credential("claude-personal").unwrap(), before);
    assert_eq!(
        rig.managed("claude-personal").readiness(None),
        Readiness::BindingLost
    );
    rig.assert_nothing_left();
}

// Given: a profile that was on the native backend with a token in the keychain
// When: its native row is removed from the file, the status is refreshed and the person signs in
// Then: the slot is the SDK's and Missing without a keychain read, the sign-in makes it Present,
//       and the keychain was never asked
#[tokio::test(flavor = "multi_thread")]
async fn moving_a_native_profile_to_the_sdk_reads_no_keychain_and_signs_in() {
    let native = SAVED.to_owned() + "backend = { type = 'native' }\n";
    let mut rig = Rig::new(&native).await;
    rig.keyring.token.store(true, Ordering::SeqCst);
    rig.run(AuthCommand::RefreshCredentials(RefreshCredentials {
        operation_id: op("refresh-0"),
    }));
    rig.settled("refresh-0").await;
    let native_slot = rig.slot("claude-personal");
    assert!(native_slot.sdk.is_none(), "native stays a keychain slot");
    assert!(matches!(native_slot.state, CredentialState::Present { .. }));
    assert!(rig.keyring.asked.load(Ordering::SeqCst) > 0);
    assert_eq!(
        rig.change_config("move-1", SAVED).await,
        OperationState::Ready
    );
    let asked = rig.keyring.asked.load(Ordering::SeqCst);
    rig.run(AuthCommand::RefreshCredentials(RefreshCredentials {
        operation_id: op("refresh-1"),
    }));
    rig.settled("refresh-1").await;
    let slot = rig.slot("claude-personal");
    assert!(slot.sdk.is_some(), "{slot:?}");
    assert_eq!(slot.state, CredentialState::Missing);
    assert_eq!(
        rig.keyring.asked.load(Ordering::SeqCst),
        asked,
        "no keychain read"
    );
    rig.sign_in("login-1", "claude-personal").await;
    rig.run(AuthCommand::RefreshCredentials(RefreshCredentials {
        operation_id: op("refresh-2"),
    }));
    rig.settled("refresh-2").await;
    assert!(matches!(
        rig.slot("claude-personal").state,
        CredentialState::Present { .. }
    ));
    assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), asked);
}

// Given: a login that waits for its code
// When: it is cancelled before its page is known (still being prepared), and another is cancelled
//       while it waits
// Then: both end as cancelled with nothing left, and a login begun right after each cancel works
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_preparing_or_waiting_works_and_the_next_login_starts_at_once() {
    let mut rig = Rig::new(SAVED).await;
    rig.run(AuthCommand::StartLogin(StartLogin {
        draft: None,
        operation_id: op("login-1"),
        profile: "claude-personal".into(),
    }));
    rig.run(AuthCommand::CancelLogin(CancelLogin {
        login_id: op("login-1"),
    }));
    assert!(matches!(
        rig.settled("login-1").await.operation.state,
        OperationState::Cancelled { .. }
    ));
    rig.assert_nothing_left();
    rig.start("login-2", "claude-personal", None).await;
    rig.run(AuthCommand::CancelLogin(CancelLogin {
        login_id: op("login-2"),
    }));
    assert!(matches!(
        rig.settled("login-2").await.operation.state,
        OperationState::Cancelled { .. }
    ));
    rig.assert_nothing_left();
    rig.sign_in("login-3", "claude-personal").await;
    rig.assert_nothing_left();
}

// Given: a login whose code was accepted and whose account check is held at the service
// When: a cancel arrives
// Then: it is not accepted, the login completes and signs in, and nothing is left
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_after_the_code_was_accepted_is_not_taken() {
    let mut rig = Rig::new(SAVED).await;
    rig.mock.oauth_hold_profile();
    let url = rig.start("login-1", "claude-personal", None).await;
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-1", &input), LoginInputOutcome::Accepted);
    rig.mock.wait_profile_received(1).await;
    let _ = rig.host.handle_command(
        Command::Auth(AuthCommand::CancelLogin(CancelLogin {
            login_id: op("login-1"),
        })),
        common::web(),
    );
    assert_ne!(
        match rig.query(AuthQuery::GetLogin {
            login_id: op("login-1")
        }) {
            AuthReply::Login(view) => view.phase,
            other => panic!("{other:?}"),
        },
        LoginPhase::Waiting
    );
    rig.mock.oauth_release_profile();
    assert_eq!(
        rig.settled("login-1").await.operation.state,
        OperationState::Ready
    );
    assert_eq!(
        rig.managed("claude-personal").readiness(None),
        Readiness::Ready(rig.profile.account())
    );
    rig.assert_nothing_left();
}

// Given: a login that waits for its code
// When: its sign-in process ends on its own (the stream closes)
// Then: the login fails, nothing is left, and a login begun right after it signs in
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_process_that_ends_while_waiting_fails_the_login_and_the_next_one_works() {
    let mut rig = Rig::new(SAVED).await;
    rig.start("login-1", "claude-personal", None).await;
    let leaders: Vec<i32> = rig
        .ledger
        .children()
        .iter()
        .filter_map(|child| child.leader)
        .collect();
    assert!(!leaders.is_empty());
    for leader in leaders {
        let status = std::process::Command::new("kill")
            .args(["-KILL", &leader.to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }
    assert!(matches!(
        rig.settled("login-1").await.operation.state,
        OperationState::Failed { .. }
    ));
    rig.assert_nothing_left();
    rig.sign_in("login-2", "claude-personal").await;
}

// Given: a login whose code was pasted just as a restart began (the gate refuses the exchange)
// When: the login settles
// Then: it is cancelled for the restart, with no process, no staging area and a free slot
#[tokio::test]
async fn an_exchange_the_restart_gate_refuses_is_given_back() {
    let mut rig = Rig::new(SAVED).await;
    let url = rig.start("login-1", "claude-personal", None).await;
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-1", &input), LoginInputOutcome::Accepted);
    assert!(rig.host.service().restart_gate().transition(
        1,
        workbench_host::bootstrap::restart::HostRestartPhase::Preparing
    ));
    assert!(matches!(
        rig.settled("login-1").await.operation.state,
        OperationState::Cancelled { .. }
    ));
    rig.assert_nothing_left();
    assert!(!rig.managed("claude-personal").dir().exists());
}

// Given: a stop of the login tree that cannot be confirmed
// When: the code is pasted, and then another login is started
// Then: the first fails, the slot stays held, and the next is refused at once with the restart
//       sentence, whatever its profile
#[tokio::test]
async fn a_tree_that_cannot_be_confirmed_gone_keeps_the_slot_and_the_next_login_is_refused() {
    let mut rig = Rig::new(SAVED).await;
    let url = rig.start("login-1", "claude-personal", None).await;
    let input = rig.input_of(&url);
    providers::provider::claude_agent_sdk::fail_next_stop_for_tests();
    assert_eq!(rig.paste("login-1", &input), LoginInputOutcome::Accepted);
    assert!(matches!(
        rig.settled("login-1").await.operation.state,
        OperationState::Failed { .. }
    ));
    assert_eq!(sign_in_trees().0, 1, "the slot is kept");
    rig.run(AuthCommand::StartLogin(StartLogin {
        draft: None,
        operation_id: op("login-2"),
        profile: "claude-personal".into(),
    }));
    let view = rig.settled("login-2").await;
    assert!(matches!(
        view.operation.state,
        OperationState::Failed { .. }
    ));
    assert!(
        view.message
            .as_deref()
            .is_some_and(|message| message.contains("Restart evorch to sign in again.")),
        "{view:?}"
    );
    assert!(!rig.managed("claude-personal").dir().exists());
}

const MIXED: &str = "version = 3\n\
[providers.claude-personal]\n\
type = 'anthropic-subscription'\n\
credential = { type = 'keyring', service = 'evorch', account = 'claude-personal' }\n\
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n\
[providers.other]\n\
type = 'openai-compatible'\n\
base_url = 'https://llm.example.invalid/v1'\n\
credential = { type = 'keyring', service = 'evorch', account = 'other-acct' }\n\
models = ['m']\n\
default_model = 'm'\n";

impl Rig {
    /// Returns once the core has finished everything it does after a login settled (it holds a
    /// restart permit until then).
    async fn drained(&self) {
        self.host.service().restart_gate().drained().await;
    }

    fn explicit_refresh(&mut self, id: &str) {
        self.run(AuthCommand::RefreshCredentials(RefreshCredentials {
            operation_id: op(id),
        }));
    }
}

// Given: a core with a Claude provider and another provider that uses the keychain
// When: a saved Claude provider signs in, and an Add form signs in as a draft, and only then the
//       status is refreshed by a command
// Then: nothing asked the keychain until the refresh command did; the saved provider's own slot
//       became Present by the sign-in itself
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_of_the_sdk_never_reads_another_providers_keychain_entry() {
    let mut rig = Rig::new(MIXED).await;
    assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), 0);
    rig.sign_in("login-1", "claude-personal").await;
    rig.drained().await;
    assert_eq!(
        rig.keyring.asked.load(Ordering::SeqCst),
        0,
        "a saved provider's sign-in"
    );
    assert!(
        matches!(
            rig.slot("claude-personal").state,
            CredentialState::Present { .. }
        ),
        "its own slot is refreshed without a command"
    );

    let url = rig
        .start(
            "login-2",
            "claude-draft",
            Some(subscription("claude-draft")),
        )
        .await;
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-2", &input), LoginInputOutcome::Accepted);
    assert_eq!(
        rig.settled("login-2").await.operation.state,
        OperationState::Ready
    );
    rig.drained().await;
    assert_eq!(
        rig.keyring.asked.load(Ordering::SeqCst),
        0,
        "a draft's sign-in"
    );

    rig.explicit_refresh("refresh-1");
    rig.settled("refresh-1").await;
    assert!(
        rig.keyring.asked.load(Ordering::SeqCst) > 0,
        "the refresh command does read it"
    );
}

const TWO: &str = "version = 3\n\
[providers.claude-personal]\n\
type = 'anthropic-subscription'\n\
credential = { type = 'keyring', service = 'evorch', account = 'claude-personal' }\n\
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n\
[providers.claude-work]\n\
type = 'anthropic-subscription'\n\
credential = { type = 'keyring', service = 'evorch', account = 'claude-work' }\n\
models = ['claude-sonnet-4-6']\n\
default_model = 'claude-sonnet-4-6'\n";

impl Rig {
    async fn settings_op(
        &mut self,
        id: &str,
        command: SettingsCommand,
    ) -> (OperationState, Option<String>) {
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        let view = self.settings.wait_operation(&op(id)).await.unwrap();
        (view.operation.state, view.message)
    }

    async fn rename(&mut self, id: &str, from: &str, to: &str) -> (OperationState, Option<String>) {
        let mut provider = subscription(to);
        if let ProviderInput::Subscription { account, .. } = &mut provider {
            *account = from.to_string();
        }
        let command = SettingsCommand::SaveProvider(Box::new(SaveProvider {
            sign_in: None,
            api_key: None,
            operation_id: op(id),
            expected_revision: self.revision(),
            original_name: Some(from.to_owned()),
            provider,
            management_key: None,
        }));
        self.settings_op(id, command).await
    }
}

// Given: a provider signed in as one account, and another provider whose own sign-in was deleted
//        with it (its directory stays)
// When: the signed-in provider is renamed, a provider is renamed onto the name that still holds a
//       sign-in, and a provider with no sign-in is renamed to a free name
// Then: the first two are refused before anything is written, with the reason; the third is saved
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_never_separates_a_provider_from_its_sign_in_or_joins_it_to_another() {
    let mut rig = Rig::new(TWO).await;
    rig.sign_in("login-1", "claude-personal").await;
    let before = rig.stored_credential("claude-personal").unwrap();
    let text = std::fs::read_to_string(rig.dir().join("config.toml")).unwrap();

    let (state, message) = rig
        .rename("rename-1", "claude-personal", "claude-renamed")
        .await;
    assert_eq!(state, failed(ErrorCode::Conflict));
    assert_eq!(
        message.as_deref(),
        Some(
            "A Claude sign-in stays with the provider's name. To use another name, add a new provider."
        )
    );
    assert_eq!(
        std::fs::read_to_string(rig.dir().join("config.toml")).unwrap(),
        text
    );

    // claude-personal's sign-in stays in its directory when the provider is deleted; another
    // provider must not be renamed onto that name.
    let revision = rig.revision();
    let (state, _) = rig
        .settings_op(
            "delete-1",
            SettingsCommand::DeleteProvider(
                workbench_protocol::namespaces::settings::DeleteProvider {
                    operation_id: op("delete-1"),
                    expected_revision: revision,
                    name: "claude-personal".into(),
                },
            ),
        )
        .await;
    assert_eq!(state, OperationState::Ready);
    let after_delete = std::fs::read_to_string(rig.dir().join("config.toml")).unwrap();
    let (state, message) = rig
        .rename("rename-2", "claude-work", "claude-personal")
        .await;
    assert_eq!(state, failed(ErrorCode::Conflict));
    assert!(message.is_some());
    assert_eq!(
        std::fs::read_to_string(rig.dir().join("config.toml")).unwrap(),
        after_delete
    );
    assert_eq!(rig.stored_credential("claude-personal").unwrap(), before);
    assert!(!rig.managed("claude-work").dir().exists());

    let (state, _) = rig.rename("rename-3", "claude-work", "claude-free").await;
    assert_eq!(state, OperationState::Ready);
    assert!(
        std::fs::read_to_string(rig.dir().join("config.toml"))
            .unwrap()
            .contains("[providers.claude-free]")
    );
}

// Given: an Add form of a Claude provider whose sign-in is complete and kept for the save
// When: the kept sign-in is cancelled, and then another is completed and the form is saved
// Then: after the cancel the config is as it was, the managed root is empty, no process is in the
//       ledger and the slot is free (the next sign-in starts); after the save the root holds
//       only the saved provider's own directory, and no keychain was asked
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_and_a_saved_kept_sign_in_leave_no_residue_slot_or_ledger_entry() {
    let mut rig = Rig::new("version = 3\n").await;
    let config_path = rig_config(&rig);
    let before = std::fs::read(&config_path).unwrap();

    rig.sign_in_draft("login-1", "claude-personal").await;
    assert!(rig.drafts.models(&op("login-1")).is_some());
    assert!(
        !names(&managed_root(rig.dir())).is_empty(),
        "a kept sign-in holds its staging area until it ends"
    );
    rig.run(AuthCommand::CancelLogin(CancelLogin {
        login_id: op("login-1"),
    }));
    assert!(rig.drafts.models(&op("login-1")).is_none(), "cancelled");
    assert_eq!(std::fs::read(&config_path).unwrap(), before);
    assert!(names(&managed_root(rig.dir())).is_empty());
    rig.assert_nothing_left();

    rig.sign_in_draft("login-2", "claude-personal").await;
    assert_eq!(
        rig.save_with_sign_in("save-1", "claude-personal", "login-2")
            .await,
        OperationState::Ready
    );
    assert_ne!(
        std::fs::read(&config_path).unwrap(),
        before,
        "the provider is saved"
    );
    assert_eq!(
        names(&managed_root(rig.dir())),
        vec![managed_root_name(&rig.managed("claude-personal"))]
    );
    rig.assert_nothing_left();
    assert_eq!(rig.keyring.asked.load(Ordering::SeqCst), 0);
}

// Given: an Add form's login whose code was accepted and whose account check is held at the
//        service (the exchange is in Completing)
// When: a cancel arrives and the check is released
// Then: the cancel is not taken as a stop (a code in exchange cannot be taken back): the login
//       still completes as Ready, but the sign-in is not kept for a save (the cancel dropped it
//       as soon as it was kept), and nothing is left: the config is as it was, the managed root
//       is empty, no process is in the ledger, and the slot is free (the next sign-in starts)
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_a_draft_sign_in_completes_keeps_nothing() {
    let mut rig = Rig::new("version = 3\n").await;
    let config_path = rig_config(&rig);
    let before = std::fs::read(&config_path).unwrap();
    rig.mock.oauth_hold_profile();
    let url = rig
        .start(
            "login-1",
            "claude-personal",
            Some(subscription("claude-personal")),
        )
        .await;
    let input = rig.input_of(&url);
    assert_eq!(rig.paste("login-1", &input), LoginInputOutcome::Accepted);
    rig.mock.wait_profile_received(1).await;
    assert!(
        !names(&managed_root(rig.dir())).is_empty(),
        "the exchange holds its staging area"
    );
    let _ = rig.host.handle_command(
        Command::Auth(AuthCommand::CancelLogin(CancelLogin {
            login_id: op("login-1"),
        })),
        common::web(),
    );
    rig.mock.oauth_release_profile();
    assert_eq!(
        rig.settled("login-1").await.operation.state,
        OperationState::Ready
    );
    assert!(rig.drafts.models(&op("login-1")).is_none(), "not kept");
    assert_eq!(std::fs::read(&config_path).unwrap(), before);
    assert!(names(&managed_root(rig.dir())).is_empty());
    rig.assert_nothing_left();

    rig.sign_in_draft("login-2", "claude-personal").await;
    assert!(rig.drafts.models(&op("login-2")).is_some());
}

fn rig_config(rig: &Rig) -> PathBuf {
    rig.dir().join("config.toml")
}

fn managed_root_name(profile: &ManagedProfile) -> String {
    profile
        .dir()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}
