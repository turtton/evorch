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
            ModelInput, ProviderInput, SaveProvider, SettingsCommand, SettingsQuery, SettingsReply,
            SettingsRevision, SubscriptionKind,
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
}

impl CredentialStore for CountingStore {
    fn get(&self, _: &str) -> Result<Option<Secret>, CredentialError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(None)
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
        let ca = root.path().join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let code = profile::unique("synthetic-code");
        mock.enable_oauth("not-issued-yet", "not-issued-yet");
        mock.grant_code(&code, &profile.access, &profile.refresh);
        mock.oauth_profile(profile.service_profile(json!(false)));
        let ledger = SpawnLedger::new();
        let upstream = LoopbackUpstream::new(mock.addr, ca).unwrap();
        let keyring = Arc::new(CountingStore::default());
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
            reload_models: Arc::new(|| Ok(())),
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
