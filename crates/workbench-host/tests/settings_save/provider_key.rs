//! An API key provider that is asked for its models before it is saved, and saved together
//! with its key: the key goes only where the command says, the core names its account, and a
//! failure at any step leaves no half-saved provider behind.
use super::*;
use sandbox::{CredentialError, CredentialStore, FileCredentialStore, Secret};
use std::{sync::atomic::AtomicBool, time::Duration};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use workbench_host::areas::settings::provider_models::{FetchFuture, ModelFetch};
use workbench_protocol::namespaces::auth::SecretValue;

const KEY: &str = "test-draft-key-1";
const FIXED_ACCOUNT: &str = "evorch-00000000000000000000000000000000";

#[derive(Clone, Copy, PartialEq)]
enum SetFault {
    None,
    /// `set` fails and writes nothing.
    BeforeWrite,
    /// `set` writes and then reports a failure, as a store that timed out would.
    AfterWrite,
}

/// A real file store that records every call and can be made to fail.
struct Spy {
    inner: FileCredentialStore,
    _dir: tempfile::TempDir,
    calls: Mutex<Vec<String>>,
    set_fault: Mutex<SetFault>,
    delete_fails: AtomicBool,
}

impl Spy {
    fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        Arc::new(Self {
            inner: FileCredentialStore::open(dir.path()).unwrap(),
            _dir: dir,
            calls: Mutex::default(),
            set_fault: Mutex::new(SetFault::None),
            delete_fails: AtomicBool::new(false),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, verb: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.starts_with(verb))
            .count()
    }

    /// What the store holds, read without being recorded.
    fn stored(&self, account: &str) -> Option<String> {
        self.inner
            .get(account)
            .unwrap()
            .map(|secret| secret.expose().to_owned())
    }

    fn preset(&self, account: &str, value: &str) {
        self.inner
            .set(account, &Secret::from(value.to_owned()))
            .unwrap();
    }
}

fn io() -> CredentialError {
    CredentialError::Io {
        detail: "injected".into(),
    }
}

impl CredentialStore for Spy {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.calls.lock().unwrap().push(format!("get {key}"));
        self.inner.get(key)
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.calls.lock().unwrap().push(format!("set {key}"));
        match *self.set_fault.lock().unwrap() {
            SetFault::None => self.inner.set(key, value),
            SetFault::BeforeWrite => Err(io()),
            SetFault::AfterWrite => {
                self.inner.set(key, value)?;
                Err(io())
            }
        }
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.calls.lock().unwrap().push(format!("delete {key}"));
        if self.delete_fails.load(Ordering::SeqCst) {
            return Err(io());
        }
        self.inner.delete(key)
    }
}

fn keyring_unset() -> CredentialRef {
    CredentialRef::Keyring {
        service: "evorch".into(),
        account: String::new(),
    }
}

fn custom(name: &str, base_url: &str) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: name.into(),
        kind: OpenaiCompatibleKind::OpenaiCompatible,
        base_url: base_url.into(),
        credential: keyring_unset(),
        models: vec![],
        excluded_models: vec![],
        default_model: String::new(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        supports_fast: false,
    }
}

fn anthropic_compat(name: &str, base_url: &str) -> ProviderInput {
    ProviderInput::Anthropic {
        name: name.into(),
        base_url: base_url.into(),
        credential: keyring_unset(),
        models: vec![],
        excluded_models: vec![],
        default_model: String::new(),
        max_concurrent_requests: None,
    }
}

fn openai(name: &str, base_url: &str) -> ProviderInput {
    ProviderInput::Openai {
        name: name.into(),
        base_url: base_url.into(),
        credential: keyring_unset(),
        models: vec![model("gpt-test", true)],
        excluded_models: vec![],
        default_model: "gpt-test".into(),
        max_concurrent_requests: None,
    }
}

fn fetch_draft(f: &Fixture, id: &str, input: ProviderInput, key: &str) -> SettingsCommand {
    SettingsCommand::FetchProviderModels(FetchProviderModels {
        sign_in: None,
        operation_id: op(id),
        expected_revision: f.snapshot().revision,
        provider: input.name().to_owned(),
        draft: Some(ProviderDraft {
            input,
            api_key: SecretValue::new(key),
        }),
    })
}

fn save_with_key(
    f: &Fixture,
    id: &str,
    input: ProviderInput,
    key: Option<&str>,
) -> SettingsCommand {
    SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: key.map(SecretValue::new),
        operation_id: op(id),
        expected_revision: f.snapshot().revision,
        original_name: None,
        provider: input,
        management_key: None,
    }))
}

fn models_of(f: &Fixture, id: &str) -> ProviderModelCandidates {
    match f
        .host
        .handle_query(
            &SessionId::new("session").unwrap(),
            &Query::Settings(SettingsQuery::GetProviderModels {
                operation_id: op(id),
            }),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Settings(SettingsReply::ProviderModels(found)) => found,
        other => panic!("{other:?}"),
    }
}

/// A fixture whose model discovery goes through `spy` and whose saved keys are stored in it.
fn fixture(initial: &str, spy: &Arc<Spy>, account: Option<&'static str>) -> Fixture {
    let f = Fixture::with_fetch(initial, ModelFetch::production(spy.clone(), None));
    let area = f.settings.clone().with_credentials(spy.clone());
    if let Some(account) = account {
        let _ = area.with_key_accounts(Arc::new(move || account.to_owned()));
    }
    f
}

async fn models_server(key_header: (&'static str, String), body: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header(key_header.0, key_header.1.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    server
}

fn bearer(key: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {key}"))
}

fn account_of(f: &Fixture, name: &str) -> String {
    match &f
        .snapshot()
        .providers
        .iter()
        .find(|p| p.name == name)
        .unwrap()
        .credential
    {
        CredentialRef::Keyring { account, .. } => account.clone(),
        other => panic!("{other:?}"),
    }
}

// Given: a Custom provider of each API format that has no model and no default model
// When: its models are asked before it is saved, with the key typed for it
// Then: the candidates come back, the mock got the key in the header of its format, and the
//       credential store was not touched
#[tokio::test(flavor = "multi_thread")]
async fn a_draft_of_either_custom_format_is_asked_with_its_own_key_and_touches_no_store() {
    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, None);
    let openai_server = models_server(
        bearer(KEY),
        serde_json::json!({"data": [{"id": "model-b"}, {"id": "model-a"}]}),
    )
    .await;
    let anthropic_server = models_server(
        ("x-api-key", KEY.into()),
        serde_json::json!({"data": [{"id": "claude-x", "display_name": "Claude X"}], "has_more": false}),
    )
    .await;

    let url = format!("{}/v1", openai_server.uri());
    let command = fetch_draft(&f, "d-oa", custom("work", &url), KEY);
    assert_eq!(f.finish("d-oa", command).await, OperationState::Ready);
    assert_eq!(models_of(&f, "d-oa").models, ["model-a", "model-b"]);

    let url = format!("{}/v1", anthropic_server.uri());
    let command = fetch_draft(&f, "d-an", anthropic_compat("work", &url), KEY);
    assert_eq!(f.finish("d-an", command).await, OperationState::Ready);
    assert_eq!(models_of(&f, "d-an").models, ["claude-x"]);

    assert_eq!(
        spy.calls(),
        Vec::<String>::new(),
        "a draft reads no stored key"
    );
    assert_eq!(f.file(), "version = 3\n", "a draft changes no setting");
}

// Given: two drafts for two endpoints with two keys
// When: both are asked at the same time
// Then: each endpoint receives only its own key
#[tokio::test(flavor = "multi_thread")]
async fn two_drafts_asked_together_each_reach_their_own_endpoint_with_their_own_key() {
    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, None);
    let (key_a, key_b) = ("test-draft-key-a", "test-draft-key-b");
    let a = models_server(
        bearer(key_a),
        serde_json::json!({"data": [{"id": "from-a"}]}),
    )
    .await;
    let b = models_server(
        bearer(key_b),
        serde_json::json!({"data": [{"id": "from-b"}]}),
    )
    .await;
    let first = fetch_draft(&f, "d-a", custom("a", &format!("{}/v1", a.uri())), key_a);
    let second = fetch_draft(&f, "d-b", custom("b", &format!("{}/v1", b.uri())), key_b);
    f.run(first).unwrap();
    f.run(second).unwrap();
    let ready = |view: SettingsOperationView| view.operation.state;
    assert_eq!(
        ready(f.settings.wait_operation(&op("d-a")).await.unwrap()),
        OperationState::Ready
    );
    assert_eq!(
        ready(f.settings.wait_operation(&op("d-b")).await.unwrap()),
        OperationState::Ready
    );
    assert_eq!(models_of(&f, "d-a").models, ["from-a"]);
    assert_eq!(models_of(&f, "d-b").models, ["from-b"]);
}

// Given: a provider that answers with the key as a model id
// When: its models are asked and the provider is saved with the key
// Then: the key is in no result, operation, snapshot or log line
#[tokio::test(flavor = "multi_thread")]
async fn a_key_the_provider_reflects_and_the_key_of_a_save_appear_nowhere_the_core_publishes() {
    let log = Arc::new(Mutex::new(Vec::<u8>::new()));
    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink(log.clone());
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish(),
    )
    .unwrap();

    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, Some(FIXED_ACCOUNT));
    let server = models_server(
        bearer(KEY),
        serde_json::json!({"data": [{"id": KEY}, {"id": "model-ok"}]}),
    )
    .await;
    let url = format!("{}/v1", server.uri());
    let command = fetch_draft(&f, "reflect", custom("work", &url), KEY);
    assert_eq!(f.finish("reflect", command).await, OperationState::Ready);
    let mut saved = custom("work", &url);
    if let ProviderInput::OpenaiCompatible {
        models,
        default_model,
        ..
    } = &mut saved
    {
        *models = vec![model("model-ok", true)];
        *default_model = "model-ok".into();
    }
    let command = save_with_key(&f, "save", saved, Some(KEY));
    assert_eq!(f.finish("save", command).await, OperationState::Ready);

    let candidates = models_of(&f, "reflect");
    assert_eq!(candidates.models, ["model-ok"]);
    let published = [
        serde_json::to_string(&candidates).unwrap(),
        serde_json::to_string(&f.settings.operations().unwrap()).unwrap(),
        serde_json::to_string(&f.snapshot()).unwrap(),
        f.file(),
        String::from_utf8(log.lock().unwrap().clone()).unwrap(),
    ];
    for text in published {
        assert!(!text.contains(KEY), "the key was published");
    }
}

// Given: a key typed with spaces around it, and a provider that answers with the key as a model id
// When: the models are asked
// Then: no candidate holds the key, with or without the spaces
#[tokio::test(flavor = "multi_thread")]
async fn a_key_typed_with_spaces_is_not_offered_back_as_a_model_id() {
    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, Some(FIXED_ACCOUNT));
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": KEY}, {"id": format!("  {KEY} ")}, {"id": "model-ok"}]
        })))
        .mount(&server)
        .await;
    let url = format!("{}/v1", server.uri());
    let typed = format!("  {KEY} ");
    let command = fetch_draft(&f, "spaced", custom("work", &url), &typed);
    assert_eq!(f.finish("spaced", command).await, OperationState::Ready);
    let candidates = models_of(&f, "spaced");
    assert_eq!(candidates.models, ["model-ok"]);
    let published = serde_json::to_string(&f.settings.operations().unwrap()).unwrap();
    assert!(!published.contains(KEY), "the key was published");
}

// Given: draft addresses that have no host, as written
// When: the models are asked
// Then: each is refused as an invalid request and nothing is sent anywhere
#[tokio::test(flavor = "multi_thread")]
async fn a_draft_address_without_a_host_is_refused_before_any_request() {
    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, Some(FIXED_ACCOUNT));
    for (n, address) in ["http://", "https://", "http:///v1", "http://:80"]
        .into_iter()
        .enumerate()
    {
        let id = format!("no-host-{n}");
        let command = fetch_draft(&f, &id, custom("work", address), KEY);
        assert_eq!(
            f.finish(&id, command).await,
            OperationState::Failed {
                code: ErrorCode::InvalidRequest
            },
            "{address}"
        );
    }
    assert!(spy.calls().is_empty());
}

// Given: a draft fetch that is still waiting for its provider
// When: a provider is saved and then the answer arrives
// Then: the saved file is as that save left it, and the result is only model ids
#[tokio::test(flavor = "multi_thread")]
async fn a_late_draft_answer_changes_nothing_that_was_saved_meanwhile() {
    let spy = Spy::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let (held, open) = (entered.clone(), gate.clone());
    let fetcher: Arc<
        dyn Fn(String, config::ProviderProfileConfig, _) -> FetchFuture + Send + Sync,
    > = Arc::new(move |_, _, _| {
        let (held, open) = (held.clone(), open.clone());
        Box::pin(async move {
            held.notify_one();
            open.notified().await;
            Ok(vec!["late-model".to_owned()].into())
        })
    });
    let mut f = Fixture::with_fetch(
        "version = 3\n",
        ModelFetch {
            fetcher,
            timeout: Duration::from_secs(30),
        },
    );
    let _ = f.settings.clone().with_credentials(spy.clone());
    let command = fetch_draft(&f, "late", custom("work", "http://127.0.0.1:9/v1"), KEY);
    f.run(command).unwrap();
    entered.notified().await;

    let save = SettingsCommand::SaveProvider(Box::new(SaveProvider {
        sign_in: None,
        api_key: None,
        operation_id: op("meanwhile"),
        expected_revision: f.snapshot().revision,
        original_name: None,
        provider: provider("other", "m"),
        management_key: None,
    }));
    assert_eq!(f.finish("meanwhile", save).await, OperationState::Ready);
    let saved = f.file();

    gate.notify_one();
    let view = f.settings.wait_operation(&op("late")).await.unwrap();
    assert_eq!(view.operation.state, OperationState::Ready);
    assert_eq!(models_of(&f, "late").models, ["late-model"]);
    assert_eq!(f.file(), saved);
    assert_eq!(spy.calls(), Vec::<String>::new());
}

// Given: an Openai draft whose address has /v1
// When: it is asked, saved with its key and reloaded
// Then: the models came back before the save, the key is stored under a core-named account and
//       the file holds only the reference; an address without /v1 fails before the save
#[tokio::test(flavor = "multi_thread")]
async fn an_openai_provider_is_asked_then_saved_with_a_key_the_core_stores_under_its_own_name() {
    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, None);
    let server = models_server(
        bearer(KEY),
        serde_json::json!({"data": [{"id": "gpt-test"}]}),
    )
    .await;
    let url = format!("{}/v1", server.uri());

    let command = fetch_draft(&f, "ask", openai("oa", &url), KEY);
    assert_eq!(f.finish("ask", command).await, OperationState::Ready);
    assert_eq!(models_of(&f, "ask").models, ["gpt-test"]);

    let no_v1 = fetch_draft(&f, "no-v1", openai("oa", &server.uri()), KEY);
    assert_eq!(
        f.finish("no-v1", no_v1).await,
        OperationState::Failed {
            code: ErrorCode::Internal
        }
    );

    let command = save_with_key(&f, "save", openai("oa", &url), Some(KEY));
    assert_eq!(
        f.finish("save", command).await,
        OperationState::Ready,
        "{:?}",
        f.message
    );
    let account = account_of(&f, "oa");
    assert!(account.starts_with("evorch-"), "{account}");
    assert_eq!(account.len(), 39);
    assert!(
        account["evorch-".len()..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{account}"
    );
    assert_eq!(spy.stored(&account).as_deref(), Some(KEY));
    let file = f.file();
    assert!(!file.contains(KEY), "{file}");
    let reloaded = reload(&file);
    assert_eq!(
        reloaded.providers["oa"].provider_type,
        config::ProviderTypeConfig::OpenAi
    );
    assert_eq!(reloaded.providers["oa"].base_url, url);
}

fn reload(text: &str) -> config::Config {
    config::Config::load_unresolved_with_file_text(
        &config::LoadOptions {
            user_config_dir: Some("/nonexistent/evorch-settings-test".into()),
            read_env: false,
            ..Default::default()
        },
        std::path::Path::new("/nonexistent/evorch-settings-test/config.toml"),
        text,
    )
    .unwrap()
}

// Given: a chosen account that a profile already names (another service, no value) or that
//        already holds a value
// When: a provider is saved with a key
// Then: it is refused with a conflict, nothing is written and the value stays
#[tokio::test(flavor = "multi_thread")]
async fn a_chosen_account_that_is_in_use_is_refused_before_anything_is_written() {
    let initial = format!(
        "version = 3\n[providers.sub]\ntype = 'anthropic-subscription'\n\
credential = {{ type = 'keyring', service = 'other', account = '{FIXED_ACCOUNT}' }}\n\
models = ['claude-sonnet-4-6']\ndefault_model = 'claude-sonnet-4-6'\n"
    );
    let spy = Spy::new();
    let mut f = fixture(&initial, &spy, Some(FIXED_ACCOUNT));
    let command = save_with_key(
        &f,
        "named",
        custom("work", "https://x.example.invalid/v1"),
        Some(KEY),
    );
    assert_eq!(
        f.finish("named", command).await,
        OperationState::Failed {
            code: ErrorCode::Conflict
        }
    );
    assert_eq!(spy.count("set"), 0);
    assert_eq!(f.file(), initial);

    let spy = Spy::new();
    spy.preset(FIXED_ACCOUNT, "someone-elses-value");
    let mut f = fixture("version = 3\n", &spy, Some(FIXED_ACCOUNT));
    let command = save_with_key(
        &f,
        "held",
        custom("work", "https://x.example.invalid/v1"),
        Some(KEY),
    );
    assert_eq!(
        f.finish("held", command).await,
        OperationState::Failed {
            code: ErrorCode::Conflict
        }
    );
    assert_eq!(spy.count("set"), 0);
    assert_eq!(
        spy.stored(FIXED_ACCOUNT).as_deref(),
        Some("someone-elses-value")
    );
    assert_eq!(f.file(), "version = 3\n");
}

// Given: a save whose key is blank, has a control character, or comes with an account the
//        person typed
// When: it is sent
// Then: it is refused as invalid with no store call and no change
#[tokio::test(flavor = "multi_thread")]
async fn an_unusable_key_or_an_explicit_account_is_refused_with_no_effect() {
    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, None);
    let explicit = ProviderInput::OpenaiCompatible {
        name: "work".into(),
        kind: OpenaiCompatibleKind::OpenaiCompatible,
        base_url: "https://x.example.invalid/v1".into(),
        credential: CredentialRef::Keyring {
            service: "evorch".into(),
            account: "mine".into(),
        },
        models: vec![],
        excluded_models: vec![],
        default_model: String::new(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        supports_fast: false,
    };
    let cases = [
        save_with_key(
            &f,
            "blank",
            custom("work", "https://x.example.invalid/v1"),
            Some("   "),
        ),
        save_with_key(
            &f,
            "control",
            custom("work", "https://x.example.invalid/v1"),
            Some("test-draft\nkey"),
        ),
        save_with_key(&f, "explicit", explicit, Some(KEY)),
    ];
    for command in cases {
        assert_eq!(f.run(command).unwrap_err().code, ErrorCode::InvalidRequest);
    }
    assert_eq!(spy.calls(), Vec::<String>::new());
    assert_eq!(f.file(), "version = 3\n");
}

// Given: a store whose set fails, before or after it wrote
// When: a provider is saved with a key
// Then: the file is unchanged and nothing is deleted; a key that may have been written stays
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_could_not_be_stored_leaves_the_file_alone_and_deletes_nothing() {
    for (fault, left_behind) in [(SetFault::BeforeWrite, false), (SetFault::AfterWrite, true)] {
        let spy = Spy::new();
        *spy.set_fault.lock().unwrap() = fault;
        let mut f = fixture("version = 3\n", &spy, Some(FIXED_ACCOUNT));
        let command = save_with_key(
            &f,
            "unstored",
            custom("work", "https://x.example.invalid/v1"),
            Some(KEY),
        );
        assert_eq!(
            f.finish("unstored", command).await,
            OperationState::Failed {
                code: ErrorCode::StorageUnavailable
            }
        );
        assert_eq!(f.file(), "version = 3\n");
        assert_eq!(spy.count("delete"), 0);
        assert_eq!(spy.stored(FIXED_ACCOUNT).is_some(), left_behind);
    }
}

// Given: a key that was stored and a file save that then fails
// When: the failure is reported
// Then: the account this save named is deleted, and a delete that fails is said in a fixed
//       sentence
#[tokio::test(flavor = "multi_thread")]
async fn a_file_save_that_fails_removes_the_key_it_stored() {
    let spy = Spy::new();
    let mut f = fixture(
        &format!("version = 3\n{PROVIDER}"),
        &spy,
        Some(FIXED_ACCOUNT),
    );
    // `local` exists, so the file save is refused after the key was stored.
    let command = save_with_key(
        &f,
        "clash",
        custom("local", "https://x.example.invalid/v1"),
        Some(KEY),
    );
    assert_eq!(
        f.finish("clash", command).await,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert_eq!(
        spy.calls(),
        [
            format!("get {FIXED_ACCOUNT}"),
            format!("set {FIXED_ACCOUNT}"),
            format!("delete {FIXED_ACCOUNT}")
        ]
    );
    assert_eq!(spy.stored(FIXED_ACCOUNT), None);

    spy.delete_fails.store(true, Ordering::SeqCst);
    let command = save_with_key(
        &f,
        "clash-2",
        custom("local", "https://x.example.invalid/v1"),
        Some(KEY),
    );
    assert_eq!(
        f.finish("clash-2", command).await,
        OperationState::Failed {
            code: ErrorCode::StorageUnavailable
        }
    );
    assert!(
        f.message
            .as_deref()
            .unwrap()
            .contains("could not be removed"),
        "{:?}",
        f.message
    );
    assert!(!f.message.as_deref().unwrap().contains(KEY));
    assert_eq!(spy.stored(FIXED_ACCOUNT).as_deref(), Some(KEY));
}

// Given: an Openai provider saved with its key, the file reloaded and composed as the core does
// When: the endpoint is checked as a new run is admitted
// Then: the composed provider carries the stored key, and the endpoint accepts it
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_saved_with_its_key_composes_with_that_key_and_passes_the_catalog_check() {
    let spy = Spy::new();
    let mut f = fixture("version = 3\n", &spy, None);
    let server = models_server(
        bearer(KEY),
        serde_json::json!({"data": [{"id": "gpt-test"}]}),
    )
    .await;
    let url = format!("{}/v1", server.uri());
    let command = save_with_key(&f, "save", openai("oa", &url), Some(KEY));
    assert_eq!(
        f.finish("save", command).await,
        OperationState::Ready,
        "{:?}",
        f.message
    );

    let reloaded = reload(&f.file());
    let composed = routing::compose_providers(
        &reloaded,
        routing::ComposeDeps {
            credential_store: spy.clone(),
            event_bus: None,
            env: Arc::new(routing::MapEnv::default()),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
    )
    .unwrap();
    let provider = &composed.providers["oa"];
    assert_eq!(provider.auth, providers::ProviderAuth::new(KEY));
    // The OpenAI client has no catalog of its own, so admission falls back to `{base_url}/models`.
    assert!(
        provider
            .client
            .list_models(&provider.auth)
            .await
            .unwrap()
            .is_none()
    );
    let listed = providers::list_models(&provider.profile.base_url, &provider.auth)
        .await
        .unwrap();
    assert_eq!(listed, ["gpt-test"]);
}

// Given: a route a role uses, and a new provider typed with its key that serves the same model
// When: the provider is saved together with the key
// Then: its model is added last to the route, as for a save without a key
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_saved_with_its_key_is_added_to_the_routes_too() {
    let spy = Spy::new();
    let mut f = fixture(
        &format!(
            "version = 3\n{PROVIDER}\n[agents.roles.planner]\nmodels = [{{ route = 'pool' }}]\n\
             [routing.routes]\npool = [{{ profile = 'local' }}]\n"
        ),
        &spy,
        Some(FIXED_ACCOUNT),
    );
    let catalog = f.dir.path().join("catalog");
    std::fs::create_dir(&catalog).unwrap();
    std::fs::write(
        catalog.join("models-dev.json"),
        r#"{"fetched_at":1800000000,"api":{"vendor":{"models":{"m":{"id":"m","canonical_model_id":"maker/m"}}}}}"#,
    )
    .unwrap();
    let mut input = custom("added", "https://x.example.invalid/v1");
    let ProviderInput::OpenaiCompatible {
        models,
        default_model,
        ..
    } = &mut input
    else {
        unreachable!()
    };
    *models = vec![model("m", true)];
    *default_model = "m".into();

    let command = save_with_key(&f, "keyed", input, Some(KEY));
    assert_eq!(f.finish("keyed", command).await, OperationState::Ready);

    let done = f.settings.operation(&op("keyed")).unwrap();
    assert_eq!(done.route_append.map(|routes| routes.added), Some(1));
    let report = f.settings.route_append_report(&op("keyed")).unwrap();
    assert_eq!(report.added[0].provider.as_deref(), Some("added"));
    assert!(
        f.file()
            .contains(r#"{ profile = "added", model = "m", auto = true }"#)
    );
}
