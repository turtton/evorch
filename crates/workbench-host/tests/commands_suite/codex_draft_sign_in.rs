//! A Codex provider added with a sign-in made before it is saved, through the production command
//! path: the real Codex login and its loopback listener, a stand-in authorization server, and a
//! credential store that counts what reaches it. Until the save nothing may.
//!
//! Every test binds the Codex callback ports, so they run one at a time (here and, across
//! processes, by the test group of `.config/nextest.toml`).
use crate::codex_issuer::{CLIENT, Endpoint, Issuer, NEVER, PLAN_SCOPES};
use crate::common;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use routing::factory::FactoryOptions;
use sandbox::{CredentialError, CredentialStore, Secret};
use tokio::sync::mpsc;
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        auth::{
            AuthArea, AuthParts, CODEX_DRAFT_LOG_TARGET, DRAFT_LIFETIME, DraftSignIns,
            ProviderLogins, RearmPause,
        },
        settings::{SettingsArea, SettingsParts, provider_models::ModelFetch},
    },
    commands::CommandService,
};
use workbench_protocol::{
    commands::{Command, CommandDisposition},
    errors::ErrorCode,
    events::{Subscribe, SubscriptionScope, UiEvent},
    ids::{OperationId, SessionId},
    namespaces::{auth::*, settings::*},
    operation::{CancelReason, OperationState},
    queries::{Query, QueryReply},
};

/// The callback ports are two and shared by the whole process.
static CALLBACK_PORTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const NOT_SAVED: &str = "Saved. The sign-in could not be kept; sign in again.";
const EMPTY: &str = "version = 3\n";
const WITH_CODEX: &str = "version = 3\n\
[providers.sub]\n\
type = 'openai-codex'\n\
credential = { type = 'keyring', service = 'evorch', account = 'sub-acct' }\n\
models = ['gpt-5']\n\
default_model = 'gpt-5'\n";

const CANCELLED: OperationState = OperationState::Cancelled {
    reason: CancelReason::Requested,
};

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

/// How a write of a saved sign-in goes wrong.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    /// The entry cannot be read, so nothing is written.
    Read,
    /// The value is stored and the write then reports an error.
    WriteThenFail,
}

/// The credential store of the core: every call is counted.
#[derive(Default)]
struct RealStore {
    values: Mutex<HashMap<String, String>>,
    calls: AtomicUsize,
    fault: Mutex<Fault>,
}

impl RealStore {
    fn entries(&self) -> HashMap<String, String> {
        self.values.lock().unwrap().clone()
    }

    fn fails(&self, key: &str, fault: Fault) -> bool {
        key.starts_with("evorch-codex-") && *self.fault.lock().unwrap() == fault
    }
}

fn broken() -> CredentialError {
    CredentialError::Io {
        detail: "broken".into(),
    }
}

impl CredentialStore for RealStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fails(key, Fault::Read) {
            return Err(broken());
        }
        Ok(self
            .values
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .map(Secret::from))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.values
            .lock()
            .unwrap()
            .insert(key.to_owned(), value.expose().to_owned());
        if self.fails(key, Fault::WriteThenFail) {
            return Err(broken());
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
}

/// The lines the draft sign-in logged on this thread (the tasks of these tests run on it).
struct Logs(mpsc::UnboundedReceiver<String>);

#[derive(Clone)]
struct Line(mpsc::UnboundedSender<String>);

impl std::io::Write for Line {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let line = String::from_utf8_lossy(bytes).into_owned();
        if line.contains(CODEX_DRAFT_LOG_TARGET) {
            let _ = self.0.send(line);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let (sender, lines) = mpsc::unbounded_channel();
        let writer = Line(sender);
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (Self(lines), tracing::subscriber::set_default(subscriber))
    }

    async fn code(&mut self, code: &str) {
        let line = self.0.recv().await.expect("the subscriber lives");
        assert!(line.contains(code), "{line}");
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: CommandHost,
    auth: AuthArea,
    settings: SettingsArea,
    drafts: Arc<DraftSignIns>,
    tasks: AreaTasks,
    logins: Arc<ProviderLogins>,
    real: Arc<RealStore>,
    issuer: Issuer,
    events: workbench_host::subscriptions::Subscription,
    pause: Arc<RearmPause>,
}

/// What an authorize URL asks for.
struct Authorize {
    state: String,
    nonce: String,
    redirect: String,
}

impl Authorize {
    fn of(url: &str) -> Self {
        let query: HashMap<String, String> = reqwest::Url::parse(url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        Self {
            state: query["state"].clone(),
            nonce: query["nonce"].clone(),
            redirect: query["redirect_uri"].clone(),
        }
    }

    fn port(&self) -> u16 {
        reqwest::Url::parse(&self.redirect).unwrap().port().unwrap()
    }

    fn callback(&self) -> String {
        format!(
            "{}?code=code-1&state={}&client_id={CLIENT}",
            self.redirect, self.state
        )
    }
}

impl Fixture {
    async fn new() -> Self {
        Self::with_config(EMPTY).await
    }

    async fn with_config(config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let issuer = Issuer::start().await;
        let real = Arc::new(RealStore::default());
        let pause = Arc::new(RearmPause::default());
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let tasks = AreaTasks::new(tokio::runtime::Handle::current());
        let logins = Arc::new(
            ProviderLogins::new(real.clone())
                .with_config_dir(dir.path().to_path_buf())
                .with_codex_auth_base_url(issuer.url())
                .with_rearm_pause(pause.clone()),
        );
        let auth = AuthArea::with_parts(AuthParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            credentials: real.clone(),
            tasks: tasks.clone(),
            source: host.projection().source("auth").unwrap(),
            starter: logins.clone(),
            login_timeout: Duration::from_secs(3600),
            claude_sdk: workbench_host::areas::auth::ClaudeSdk::product(
                dir.path().to_path_buf(),
                sandbox::SpawnLedger::new(),
            ),
        });
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            reload_models: Arc::new(|| Ok(())),
            tasks: tasks.clone(),
            source: host.projection().source("settings").unwrap(),
            features: Arc::new(workbench_host::areas::settings::feature_options::Unwired),
            model_fetch: ModelFetch::with_options(
                real.clone(),
                FactoryOptions {
                    auth_base_url_override: Some(issuer.url()),
                    codex_base_url_override: Some(issuer.url()),
                    codex_lock_dir: Some(dir.path().join("locks")),
                    codex_catalog_cache: Some(Arc::new(providers::CodexCatalogCache::new())),
                    ..FactoryOptions::default()
                },
            ),
        });
        let areas = Areas {
            auth: auth.clone(),
            settings: settings.clone(),
            ..Default::default()
        };
        let drafts = areas
            .bind_sign_in(tasks.clone())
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
            dir,
            host,
            auth,
            settings,
            drafts,
            tasks,
            logins,
            real,
            issuer,
            events,
            pause,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    fn snapshot(&self) -> SettingsSnapshot {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => *snapshot,
            other => panic!("{other:?}"),
        }
    }

    /// The Codex provider an Add form starts from, as the core offers it.
    fn codex(&self, name: &str, account: &str) -> ProviderInput {
        let template = self
            .snapshot()
            .provider_templates
            .into_iter()
            .find(|template| template.kind == ProviderKind::OpenaiCodex)
            .expect("a Codex template");
        assert_eq!(template.base_url, "");
        ProviderInput::Codex {
            name: name.into(),
            account: account.into(),
            base_url: template.base_url,
            models: template
                .models
                .into_iter()
                .map(|id| ModelInput {
                    id,
                    enabled: true,
                    kind: None,
                    context_override: None,
                })
                .collect(),
            default_model: template.default_model,
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
        }
    }

    fn auth_command(&mut self, command: AuthCommand) -> Result<CommandDisposition, ErrorCode> {
        self.host
            .handle_command(Command::Auth(command), common::web())
            .map(|reply| reply.disposition)
            .map_err(|error| error.code)
    }

    fn start(
        &mut self,
        id: &str,
        profile: &str,
        draft: Option<ProviderInput>,
    ) -> Result<CommandDisposition, ErrorCode> {
        self.auth_command(AuthCommand::StartLogin(StartLogin {
            operation_id: op(id),
            profile: profile.into(),
            draft: draft.map(Box::new),
        }))
    }

    fn cancel(&mut self, id: &str) {
        self.auth_command(AuthCommand::CancelLogin(CancelLogin { login_id: op(id) }))
            .unwrap();
    }

    fn login(&self, id: &str) -> LoginView {
        self.auth.login(&op(id)).unwrap()
    }

    /// Waits until the login `id` offers an authorize URL other than `previous`.
    async fn waiting(&mut self, id: &str, previous: Option<&str>) -> Authorize {
        loop {
            let envelope = self.events.recv().await.expect("the subscription is open");
            if let UiEvent::Auth(AuthEvent::LoginChanged { login_id }) = envelope.event
                && login_id == op(id)
                && let view = self.login(id)
                && view.phase == LoginPhase::Waiting
                && let Some(url) = view.authorize_url
                && Some(url.as_str()) != previous
            {
                return Authorize::of(&url);
            }
        }
    }

    /// Starts the Codex draft login `id` of the provider `name`.
    async fn begin(&mut self, id: &str, name: &str) -> Authorize {
        let draft = self.codex(name, name);
        self.start(id, name, Some(draft)).unwrap();
        self.waiting(id, None).await
    }

    /// The person finishes in the browser and pastes the address it ended on.
    fn paste(&mut self, id: &str, authorize: &Authorize) {
        self.auth_command(AuthCommand::SubmitLoginInput(SubmitLoginInput {
            login_id: op(id),
            input: SecretValue::new(authorize.callback()),
        }))
        .unwrap();
    }

    async fn settled(&self, id: &str) -> OperationState {
        self.auth
            .wait_operation(&op(id))
            .await
            .unwrap()
            .operation
            .state
    }

    /// A whole draft sign-in whose token lasts `expires_in` seconds.
    async fn sign_in_for(&mut self, id: &str, name: &str, expires_in: u64) {
        let authorize = self.begin(id, name).await;
        self.issuer.grant(&authorize.nonce, expires_in, PLAN_SCOPES);
        self.paste(id, &authorize);
        assert_eq!(self.settled(id).await, OperationState::Ready);
    }

    async fn sign_in(&mut self, id: &str, name: &str) {
        self.sign_in_for(id, name, 3600).await;
    }

    fn submit_settings(&mut self, command: SettingsCommand) {
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
    }

    fn submit_fetch(&mut self, id: &str, name: &str, login: &str) {
        let expected_revision = self.snapshot().revision;
        self.submit_settings(SettingsCommand::FetchProviderModels(FetchProviderModels {
            operation_id: op(id),
            expected_revision,
            provider: name.into(),
            draft: None,
            sign_in: Some(op(login)),
        }));
    }

    async fn operation(&self, id: &str) -> SettingsOperationView {
        self.settings.wait_operation(&op(id)).await.unwrap()
    }

    fn candidates(&self, id: &str) -> Vec<String> {
        self.settings.provider_models(&op(id)).unwrap().models
    }

    async fn save(
        &mut self,
        id: &str,
        provider: ProviderInput,
        login: &str,
    ) -> SettingsOperationView {
        let expected_revision = self.snapshot().revision;
        self.submit_settings(SettingsCommand::SaveProvider(Box::new(SaveProvider {
            operation_id: op(id),
            expected_revision,
            original_name: None,
            provider,
            api_key: None,
            management_key: None,
            sign_in: Some(op(login)),
        })));
        self.operation(id).await
    }

    /// Saves the Codex provider `name` with the sign-in `login`.
    async fn save_codex(&mut self, id: &str, name: &str, login: &str) -> SettingsOperationView {
        let provider = self.codex(name, name);
        self.save(id, provider, login).await
    }

    /// The keychain account the saved provider `name` names.
    fn account_of(&self, name: &str) -> String {
        let file: toml::Table = toml::from_str(&self.file()).unwrap();
        file["providers"][name]["credential"]["account"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Reads the credential status again, as a client does, and returns the state of `name`.
    async fn refreshed_state(&mut self, id: &str, name: &str) -> CredentialState {
        self.auth_command(AuthCommand::RefreshCredentials(RefreshCredentials {
            operation_id: op(id),
        }))
        .unwrap();
        assert_eq!(self.settled(id).await, OperationState::Ready);
        self.auth
            .status()
            .unwrap()
            .slots
            .into_iter()
            .find(|slot| slot.profile == name)
            .unwrap()
            .state
    }

    /// Waits until nothing holds the memory store of any draft login. A drop has no signal of
    /// its own; each turn yields to the tasks that hold one, and a hang is the runner's to end.
    async fn stores_released(&self) {
        while self.logins.live_draft_stores() > 0 {
            tokio::task::yield_now().await;
        }
    }
}

fn is_saved_account(account: &str) -> bool {
    account
        .strip_prefix("evorch-codex-")
        .is_some_and(|hex| hex.len() == 32 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

// Given: an Add form of the production Codex template / When: it signs in / Then: the login is
// ready, the credential store was not touched and the file is unchanged
#[tokio::test]
async fn a_draft_sign_in_touches_neither_the_store_nor_the_file() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;

    f.sign_in("login-1", "codex").await;

    assert_eq!(f.real.calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.file(), EMPTY);
    assert!(f.drafts.with_held(&op("login-1"), |_| ()).is_some());
    assert_eq!(f.logins.live_draft_stores(), 1);
}

// Given: a signed-in draft whose token is about to end / When: its models are fetched / Then: the
// provider is asked with the refreshed token of the memory store, and the store of the core is
// not touched
#[tokio::test]
async fn a_draft_is_asked_for_its_models_with_its_own_sign_in() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    f.sign_in_for("login-1", "codex", 100).await;

    f.submit_fetch("fetch-1", "codex", "login-1");

    let view = f.operation("fetch-1").await;
    assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
    assert_eq!(f.candidates("fetch-1"), ["gpt-from-catalog"]);
    assert_eq!(
        f.issuer.calls(Endpoint::Models),
        ["Bearer access-refreshed"]
    );
    assert_eq!(f.issuer.calls(Endpoint::Refresh).len(), 1);
    // What the refresh rotated is what a save would write.
    assert_eq!(f.real.calls.load(Ordering::SeqCst), 0);
    let saved = f.save_codex("save-1", "codex", "login-1").await;
    assert_eq!(saved.message, None);
    assert!(f.real.entries()[&f.account_of("codex")].contains("refresh-1"));
}

// Given: a signed-in draft / When: saved / Then: the provider names an account the core chose, the
// store has the sign-in under it, memory holds nothing and the status reads it
#[tokio::test]
async fn saving_moves_the_sign_in_to_an_account_of_the_core() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    f.sign_in("login-1", "codex").await;

    let view = f.save_codex("save-1", "codex", "login-1").await;

    assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
    assert_eq!(view.message, None);
    let account = f.account_of("codex");
    assert!(is_saved_account(&account), "{account}");
    let entries = f.real.entries();
    assert_eq!(entries.len(), 1);
    assert!(entries[&account].contains("refresh-0"));
    assert_eq!(f.logins.live_draft_stores(), 0);
    assert!(matches!(
        f.refreshed_state("status-1", "codex").await,
        CredentialState::Present { .. }
    ));
    assert!(f.issuer.calls(Endpoint::Revoke).is_empty());
}

// Given: a signed-in draft and a store that fails before writing / When: saved / Then: the
// provider is saved signed out, nothing is stored and nothing revoked
#[tokio::test]
async fn a_write_that_did_not_happen_leaves_the_provider_signed_out() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    f.sign_in("login-1", "codex").await;
    // The store is known to be empty; reading the new entry fails.
    *f.real.fault.lock().unwrap() = Fault::Read;

    let view = f.save_codex("save-1", "codex", "login-1").await;

    assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
    assert_eq!(view.message.as_deref(), Some(NOT_SAVED));
    assert!(is_saved_account(&f.account_of("codex")));
    assert!(f.real.entries().is_empty());
    assert_eq!(f.login("login-1").phase, LoginPhase::Settled);
    f.stores_released().await;
    assert!(f.issuer.calls(Endpoint::Revoke).is_empty());
}

// Given: a signed-in draft whose memory store another holder also has, and a write that stores and
// then fails / When: saved / Then: the outcome is left to the status, nothing is revoked, and the
// other holder finds no session to refresh
#[tokio::test]
async fn a_write_of_unknown_outcome_still_ends_the_memory_session() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    f.sign_in_for("login-1", "codex", 100).await;
    let (key, store) = f
        .drafts
        .with_held(&op("login-1"), |held| held.draft_credential())
        .flatten()
        .unwrap();
    let other_holder = FactoryOptions {
        auth_base_url_override: Some(f.issuer.url()),
        ..FactoryOptions::default()
    }
    .codex_account(store, &key)
    .unwrap();
    *f.real.fault.lock().unwrap() = Fault::WriteThenFail;

    let view = f.save_codex("save-1", "codex", "login-1").await;

    assert_eq!(view.message.as_deref(), Some(NOT_SAVED));
    assert!(matches!(
        other_holder.authorize().await,
        Err(providers::provider::codex::siwc::SiwcError::ReauthRequired(
            providers::provider::codex::siwc::ReauthReason::Missing
        ))
    ));
    assert!(f.issuer.calls(Endpoint::Refresh).is_empty());
    assert!(f.issuer.calls(Endpoint::Revoke).is_empty());
    // It was written, and the status says so.
    assert!(matches!(
        f.refreshed_state("status-1", "codex").await,
        CredentialState::Present { .. }
    ));
    drop(other_holder);
    assert_eq!(f.login("login-1").phase, LoginPhase::Settled);
    f.stores_released().await;
}

// Given: a held sign-in and a provider that cannot confirm a revocation / When: cancelled / Then:
// the answer comes at once, the refresh token is sent for revocation, the store of the core is
// not touched and the failure is logged
#[tokio::test]
async fn cancelling_a_held_sign_in_revokes_it() {
    let _ports = CALLBACK_PORTS.lock().await;
    let (mut logs, _logging) = Logs::capture();
    let mut f = Fixture::new().await;
    f.sign_in("login-1", "codex").await;
    f.issuer.script.revoke_status.store(503, Ordering::SeqCst);

    f.cancel("login-1");

    assert!(f.drafts.with_held(&op("login-1"), |_| ()).is_none());
    logs.code("revocation_unconfirmed").await;
    assert!(
        f.issuer
            .calls(Endpoint::Revoke)
            .iter()
            .all(|form| form.contains("refresh-0"))
    );
    f.stores_released().await;
    assert_eq!(f.real.calls.load(Ordering::SeqCst), 0);
    // The login itself had succeeded, and a second cancel changes nothing.
    f.cancel("login-1");
    assert_eq!(f.login("login-1").phase, LoginPhase::Settled);
}

// Given: a cancel while the login is being prepared / Then: it ends cancelled, holding nothing
#[tokio::test]
async fn a_cancel_while_starting_ends_the_login() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    let draft = f.codex("codex", "codex");
    // The runtime is single-threaded: the login task has not run since the command.
    f.start("login-1", "codex", Some(draft)).unwrap();
    f.cancel("login-1");

    assert_eq!(f.settled("login-1").await, CANCELLED);
    f.stores_released().await;
    assert!(f.issuer.calls(Endpoint::Exchange).is_empty());
}

// Given: a cancel while the login waits for the person / Then: it ends cancelled
#[tokio::test]
async fn a_cancel_while_waiting_ends_the_login() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    f.begin("login-1", "codex").await;

    f.cancel("login-1");

    assert_eq!(f.settled("login-1").await, CANCELLED);
    f.stores_released().await;
    assert!(f.issuer.calls(Endpoint::Exchange).is_empty());
}

// Given: a cancel while the code is being exchanged / When: the exchange then succeeds / Then:
// nothing is held, the new token is revoked and the login ends cancelled
#[tokio::test]
async fn a_cancel_during_the_exchange_drops_what_it_returns() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    let authorize = f.begin("login-1", "codex").await;
    f.issuer.grant(&authorize.nonce, 3600, PLAN_SCOPES);
    let answer = f.issuer.gate_exchange();
    f.paste("login-1", &authorize);
    f.issuer.arrived(Endpoint::Exchange, 1).await;

    f.cancel("login-1");
    answer.send(()).unwrap();

    assert_eq!(f.settled("login-1").await, CANCELLED);
    assert!(f.drafts.with_held(&op("login-1"), |_| ()).is_none());
    f.issuer.arrived(Endpoint::Revoke, 1).await;
    f.stores_released().await;
    assert_eq!(f.real.calls.load(Ordering::SeqCst), 0);
}

// Given: a refused code and a new authorize prepared, not yet waited on / When: cancelled / Then:
// the login does not wait again, and its new port is free once it reads cancelled
#[tokio::test]
async fn a_cancel_before_the_new_authorize_is_waited_on_frees_its_port_first() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    let authorize = f.begin("login-1", "codex").await;
    f.issuer.refuse_code();
    f.paste("login-1", &authorize);
    f.pause.reached.notified().await;
    let second = Authorize::of(f.login("login-1").authorize_url.as_deref().unwrap());

    f.cancel("login-1");
    f.pause.resume.notify_one();

    assert_eq!(f.settled("login-1").await, CANCELLED);
    std::net::TcpListener::bind(("127.0.0.1", second.port())).expect("the port is free");
    assert_eq!(f.login("login-1").phase, LoginPhase::Settled);
    f.stores_released().await;
}

// Given: a login that waits on its new authorize after a refused code / When: cancelled / Then: it
// ends cancelled
#[tokio::test]
async fn a_cancel_while_waiting_on_the_new_authorize_ends_the_login() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    let first = f.begin("login-1", "codex").await;
    let first_url = f.login("login-1").authorize_url.unwrap();
    f.issuer.refuse_code();
    f.paste("login-1", &first);
    f.pause.reached.notified().await;
    f.pause.resume.notify_one();
    f.waiting("login-1", Some(&first_url)).await;

    f.cancel("login-1");

    assert_eq!(f.settled("login-1").await, CANCELLED);
    f.stores_released().await;
}

// Given: a sign-in held / When: the producers are closed and its time runs out / Then: no
// revocation is sent and the store is released
#[tokio::test]
async fn an_expiry_after_the_close_sends_nothing() {
    let _ports = CALLBACK_PORTS.lock().await;
    let (mut logs, _logging) = Logs::capture();
    let mut f = Fixture::new().await;
    f.sign_in("login-1", "codex").await;

    f.tasks.producer_gate().close();
    tokio::time::pause();
    tokio::time::advance(DRAFT_LIFETIME + Duration::from_secs(1)).await;

    logs.code("revoke_skipped").await;
    f.stores_released().await;
    assert!(f.issuer.calls(Endpoint::Revoke).is_empty());
}

// Given: a revocation, a model fetch and a code exchange of drafts all waiting for answers that
// do not come / When: the producers are closed / Then: each ends without its answer, as stopped
#[tokio::test]
async fn closing_the_producers_ends_every_draft_request() {
    let _ports = CALLBACK_PORTS.lock().await;
    let (mut logs, _logging) = Logs::capture();
    let mut f = Fixture::new().await;
    f.sign_in("login-1", "codex").await;
    *f.issuer.script.models_delay.lock().unwrap() = NEVER;
    f.submit_fetch("fetch-1", "codex", "login-1");
    f.issuer.arrived(Endpoint::Models, 1).await;
    *f.issuer.script.revoke_delay.lock().unwrap() = NEVER;
    f.cancel("login-1");
    f.issuer.arrived(Endpoint::Revoke, 1).await;
    let authorize = f.begin("login-2", "other").await;
    f.issuer.grant(&authorize.nonce, 3600, PLAN_SCOPES);
    *f.issuer.script.exchange_delay.lock().unwrap() = NEVER;
    f.paste("login-2", &authorize);
    f.issuer.arrived(Endpoint::Exchange, 2).await;

    f.tasks.producer_gate().close();

    // The codes below are those of an abandoned request: a request that was waited for would
    // end as answered late or not at all.
    logs.code("revoke_abandoned").await;
    assert_eq!(
        f.operation("fetch-1").await.operation.state,
        OperationState::Failed {
            code: ErrorCode::Draining
        }
    );
    assert_eq!(
        f.settled("login-2").await,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );
    f.stores_released().await;
    assert_eq!(f.issuer.calls(Endpoint::Models).len(), 1);
    assert_eq!(f.issuer.calls(Endpoint::Revoke).len(), 1);
    assert_eq!(f.issuer.calls(Endpoint::Exchange).len(), 2);
}

// Given: producers that are only paused / Then: a draft is asked for its models and revoked as
// usual
#[tokio::test]
async fn a_pause_is_not_a_stop() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    f.sign_in("login-1", "codex").await;

    f.tasks.producer_gate().pause();
    f.submit_fetch("fetch-1", "codex", "login-1");
    assert_eq!(
        f.operation("fetch-1").await.operation.state,
        OperationState::Ready
    );
    f.cancel("login-1");

    f.issuer.arrived(Endpoint::Revoke, 1).await;
    f.stores_released().await;
}

// Given: a sign-in held / When: the area tasks are stopped and joined / Then: no revocation is
// sent and no task of one is left
#[tokio::test]
async fn a_stop_drops_a_held_sign_in_without_a_request() {
    let _ports = CALLBACK_PORTS.lock().await;
    let (mut logs, _logging) = Logs::capture();
    let mut f = Fixture::new().await;
    f.sign_in("login-1", "codex").await;

    f.tasks.request_stop();
    f.tasks.shutdown().await.unwrap();

    logs.code("revoke_skipped").await;
    assert_eq!(f.tasks.active(), 0);
    assert_eq!(f.logins.live_draft_stores(), 0);
    assert!(f.issuer.calls(Endpoint::Revoke).is_empty());
}

// Given: a Codex draft login / When: its operation id comes again / Then: the same request joins
// it, another kind of request conflicts, and the code is exchanged once
#[tokio::test]
async fn an_operation_id_means_one_login_request() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::with_config(WITH_CODEX).await;
    let claude = ProviderInput::Subscription {
        name: "sub".into(),
        kind: SubscriptionKind::AnthropicSubscription,
        account: String::new(),
        base_url: "https://api.anthropic.com".into(),
        models: vec![],
        excluded_models: vec![],
        default_model: String::new(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
    };
    let codex = f.codex("sub", "sub");
    f.start("login-1", "sub", Some(codex.clone())).unwrap();
    let authorize = f.waiting("login-1", None).await;

    assert_eq!(
        f.start("login-1", "sub", Some(codex.clone())),
        Ok(CommandDisposition::AlreadyApplied)
    );
    assert_eq!(f.start("login-1", "sub", None), Err(ErrorCode::Conflict));
    assert_eq!(
        f.start("login-1", "sub", Some(claude)),
        Err(ErrorCode::Conflict)
    );

    f.issuer.grant(&authorize.nonce, 3600, PLAN_SCOPES);
    f.paste("login-1", &authorize);
    assert_eq!(f.settled("login-1").await, OperationState::Ready);
    assert_eq!(f.issuer.calls(Endpoint::Exchange).len(), 1);

    // And a saved provider's login keeps its id from a draft of the same name.
    f.start("login-2", "sub", None).unwrap();
    f.waiting("login-2", None).await;
    assert_eq!(
        f.start("login-2", "sub", Some(codex)),
        Err(ErrorCode::Conflict)
    );
    f.cancel("login-2");
    assert_eq!(f.settled("login-2").await, CANCELLED);
}

// Given: a sign-in without the plan scope / Then: the login fails, nothing is held, its token is
// sent for revocation and the store of the core is not touched
#[tokio::test]
async fn a_sign_in_without_plan_usage_is_not_held() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::new().await;
    let authorize = f.begin("login-1", "codex").await;
    f.issuer.grant(&authorize.nonce, 3600, "openid profile");
    f.paste("login-1", &authorize);

    assert_eq!(
        f.settled("login-1").await,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(f.drafts.with_held(&op("login-1"), |_| ()).is_none());
    f.issuer.arrived(Endpoint::Revoke, 1).await;
    f.stores_released().await;
    assert_eq!(f.real.calls.load(Ordering::SeqCst), 0);
}

// Given: a form that names the account of a saved provider / When: saved with a sign-in / Then:
// the new provider gets its own account and the existing entry is unchanged
#[tokio::test]
async fn an_account_typed_into_the_form_is_never_written() {
    let _ports = CALLBACK_PORTS.lock().await;
    let mut f = Fixture::with_config(WITH_CODEX).await;
    f.real
        .set("sub-acct", &Secret::from("existing-record".to_owned()))
        .unwrap();
    f.sign_in("login-1", "codex-new").await;
    let provider = f.codex("codex-new", "sub-acct");

    let view = f.save("save-1", provider, "login-1").await;

    assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
    assert_eq!(view.message, None);
    assert!(is_saved_account(&f.account_of("codex-new")));
    assert_eq!(f.account_of("sub"), "sub-acct");
    assert_eq!(f.real.entries()["sub-acct"], "existing-record");
}
