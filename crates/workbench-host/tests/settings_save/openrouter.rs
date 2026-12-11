//! An OpenRouter provider and its Management key through the production command path: the key
//! typed with the form is stored under a core-named account and only the reference reaches the
//! file, a save of something else keeps the reference, and a key that is replaced or removed does
//! not stay behind in the keychain.
use super::*;
use sandbox::{CredentialStore, FileCredentialStore, Secret};
use workbench_protocol::namespaces::auth::SecretValue;

const API_KEY: &str = "test-openrouter-api-key";
const MANAGEMENT_KEY: &str = "test-openrouter-management-key";
const OTHER_MANAGEMENT_KEY: &str = "test-openrouter-management-key-2";
const NAMED_BY_HAND: &str = "my-own-management-entry";

struct World {
    f: Fixture,
    store: Arc<FileCredentialStore>,
    _keys: tempfile::TempDir,
}

fn world(initial: &str) -> World {
    let keys = tempfile::tempdir().unwrap();
    let store = Arc::new(FileCredentialStore::open(keys.path()).unwrap());
    let f = Fixture::new(initial);
    let counter = Arc::new(AtomicUsize::new(1));
    let _ = f
        .settings
        .clone()
        .with_credentials(store.clone())
        .with_key_accounts(Arc::new(move || {
            format!("evorch-{:032x}", counter.fetch_add(1, Ordering::SeqCst))
        }));
    World {
        f,
        store,
        _keys: keys,
    }
}

impl World {
    fn stored(&self, account: &str) -> Option<String> {
        self.store
            .get(account)
            .unwrap()
            .map(|secret| secret.expose().to_owned())
    }

    fn view(&self) -> ProviderView {
        self.f
            .snapshot()
            .providers
            .into_iter()
            .find(|p| p.name == "or")
            .unwrap()
    }

    fn management_account(&self) -> Option<String> {
        match self.view().management_credential? {
            CredentialRef::Keyring { account, .. } => Some(account),
            other => panic!("{other:?}"),
        }
    }

    async fn save(
        &mut self,
        id: &str,
        input: ProviderInput,
        original: Option<&str>,
        keys: (Option<&str>, Option<&str>),
    ) -> OperationState {
        let command = SettingsCommand::SaveProvider(Box::new(SaveProvider {
            api_key: keys.0.map(SecretValue::new),
            management_key: keys.1.map(SecretValue::new),
            operation_id: op(id),
            expected_revision: self.f.snapshot().revision,
            original_name: original.map(str::to_owned),
            provider: input,
        }));
        self.f.finish(id, command).await
    }
}

fn keyring_unset() -> CredentialRef {
    CredentialRef::Keyring {
        service: "evorch".into(),
        account: String::new(),
    }
}

fn openrouter(credential: CredentialRef, management: Option<CredentialRef>) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: "or".into(),
        kind: OpenaiCompatibleKind::Openrouter,
        base_url: "https://openrouter.ai/api/v1".into(),
        credential,
        models: vec![model("openrouter/auto", true)],
        excluded_models: vec![],
        default_model: "openrouter/auto".into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: Some(5),
        management_credential: management,
    }
}

fn env_credential() -> CredentialRef {
    CredentialRef::Env {
        var: "EVORCH_TEST_ABSENT_KEY".into(),
    }
}

// Given: a new OpenRouter provider saved with its API key and a Management key
// When: the file and the snapshot are read back
// Then: both keys are stored under two different core-named accounts, the file holds only the
//       references, and the snapshot names the Management key reference
#[tokio::test(flavor = "multi_thread")]
async fn a_new_openrouter_provider_stores_both_keys_and_writes_only_their_references() {
    let mut w = world("version = 3\n");
    let input = openrouter(keyring_unset(), Some(keyring_unset()));
    let state = w
        .save("new", input, None, (Some(API_KEY), Some(MANAGEMENT_KEY)))
        .await;
    assert_eq!(state, OperationState::Ready, "{:?}", w.f.message);

    let view = w.view();
    assert_eq!(view.kind, ProviderKind::Openrouter);
    assert_eq!(view.stop_below_balance_usd, Some(5));
    let CredentialRef::Keyring { account: api, .. } = view.credential else {
        panic!("a stored API key is a keychain reference");
    };
    let management = w.management_account().expect("the reference is written");
    assert_ne!(api, management);
    assert_eq!(w.stored(&api).as_deref(), Some(API_KEY));
    assert_eq!(w.stored(&management).as_deref(), Some(MANAGEMENT_KEY));
    let file = w.f.file();
    assert!(
        !file.contains(API_KEY) && !file.contains(MANAGEMENT_KEY),
        "{file}"
    );
}

// Given: a saved OpenRouter provider with a stored Management key
// When: the form saves it again (a model changed) with the reference it was opened from
// Then: the reference and the stored key are as they were; a reference left out of the input
//       removes the reference and the key the core named
#[tokio::test(flavor = "multi_thread")]
async fn a_save_that_names_the_reference_keeps_it_and_one_that_leaves_it_out_removes_the_key() {
    let mut w = world("version = 3\n");
    let first = openrouter(keyring_unset(), Some(keyring_unset()));
    w.save("new", first, None, (Some(API_KEY), Some(MANAGEMENT_KEY)))
        .await;
    let account = w.management_account().unwrap();
    let view = w.view();

    let mut kept = openrouter(view.credential.clone(), view.management_credential.clone());
    if let ProviderInput::OpenaiCompatible { models, .. } = &mut kept {
        models.push(model("openrouter/other", true));
    }
    let state = w.save("keep", kept, Some("or"), (None, None)).await;
    assert_eq!(state, OperationState::Ready, "{:?}", w.f.message);
    assert_eq!(w.management_account().as_deref(), Some(account.as_str()));
    assert_eq!(w.stored(&account).as_deref(), Some(MANAGEMENT_KEY));

    let removed = openrouter(view.credential, None);
    let state = w.save("remove", removed, Some("or"), (None, None)).await;
    assert_eq!(state, OperationState::Ready, "{:?}", w.f.message);
    assert_eq!(w.management_account(), None);
    assert!(!w.f.file().contains("management_credential"));
    assert_eq!(
        w.stored(&account),
        None,
        "a key the core named is removed with its reference"
    );
}

// Given: a saved OpenRouter provider with a stored Management key
// When: another Management key is saved for it
// Then: the new key is stored under a new account, the reference follows it, and the replaced
//       key is removed
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_management_key_does_not_stay_in_the_keychain() {
    let mut w = world("version = 3\n");
    let first = openrouter(keyring_unset(), Some(keyring_unset()));
    w.save("new", first, None, (Some(API_KEY), Some(MANAGEMENT_KEY)))
        .await;
    let old = w.management_account().unwrap();
    let credential = w.view().credential;

    let replace = openrouter(credential, Some(keyring_unset()));
    let state = w
        .save(
            "replace",
            replace,
            Some("or"),
            (None, Some(OTHER_MANAGEMENT_KEY)),
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{:?}", w.f.message);
    let new = w.management_account().unwrap();
    assert_ne!(old, new);
    assert_eq!(w.stored(&new).as_deref(), Some(OTHER_MANAGEMENT_KEY));
    assert_eq!(w.stored(&old), None);
}

// Given: an OpenRouter provider whose Management key is an entry a person named, and one that
//        another provider also refers to
// When: the reference is removed from the first
// Then: the entry stays in the keychain: the core removes only the accounts it named itself and
//       only when nothing refers to them
#[tokio::test(flavor = "multi_thread")]
async fn a_management_key_the_core_did_not_name_or_another_provider_uses_is_left_alone() {
    let shared = "evorch-0000000000000000000000000000beef";
    let initial = format!(
        "version = 3\n\
[providers.or]\n\
type = 'openrouter'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
management_credential = {{ type = 'keyring', service = 'evorch', account = '{NAMED_BY_HAND}' }}\n\
models = ['openrouter/auto']\n\
default_model = 'openrouter/auto'\n\
[providers.or2]\n\
type = 'openrouter'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
management_credential = {{ type = 'keyring', service = 'evorch', account = '{shared}' }}\n\
models = ['openrouter/auto']\n\
default_model = 'openrouter/auto'\n"
    );
    let mut w = world(&initial);
    w.store
        .set(NAMED_BY_HAND, &Secret::from(MANAGEMENT_KEY.to_owned()))
        .unwrap();
    w.store
        .set(shared, &Secret::from(OTHER_MANAGEMENT_KEY.to_owned()))
        .unwrap();

    let state = w
        .save(
            "by-hand",
            openrouter(env_credential(), None),
            Some("or"),
            (None, None),
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{:?}", w.f.message);
    assert_eq!(w.management_account(), None);
    assert_eq!(w.stored(NAMED_BY_HAND).as_deref(), Some(MANAGEMENT_KEY));

    // `or2` is renamed away from its reference; `or` is made to refer to the same account.
    let both = openrouter(
        env_credential(),
        Some(CredentialRef::Keyring {
            service: "evorch".into(),
            account: shared.into(),
        }),
    );
    w.save("share", both, Some("or"), (None, None)).await;
    let state = w
        .save(
            "unshare",
            openrouter(env_credential(), None),
            Some("or"),
            (None, None),
        )
        .await;
    assert_eq!(state, OperationState::Ready, "{:?}", w.f.message);
    assert_eq!(
        w.stored(shared).as_deref(),
        Some(OTHER_MANAGEMENT_KEY),
        "or2 still refers to it"
    );
}

// Given: a save with a Management key whose file write is refused (the name is taken)
// When: the save fails
// Then: neither key stays in the keychain
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_save_leaves_neither_key_in_the_keychain() {
    let mut w = world(&format!("version = 3\n{PROVIDER}"));
    let mut input = openrouter(keyring_unset(), Some(keyring_unset()));
    if let ProviderInput::OpenaiCompatible { name, .. } = &mut input {
        *name = "local".into();
    }
    let state = w
        .save("clash", input, None, (Some(API_KEY), Some(MANAGEMENT_KEY)))
        .await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    for n in 1..=2 {
        assert_eq!(w.stored(&format!("evorch-{n:032x}")), None);
    }
}
