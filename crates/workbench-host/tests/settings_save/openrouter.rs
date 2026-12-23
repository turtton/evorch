//! An OpenRouter provider and its Management key through the production command path: the key
//! typed with the form is stored under a core-named account (a Management key under one no provider
//! credential may name) and only the reference reaches the file, a save of something else keeps
//! the reference, and a replaced or removed reference leaves the stored key where it is.
use super::*;
use sandbox::{CredentialStore, FileCredentialStore};
use workbench_protocol::namespaces::auth::SecretValue;

const API_KEY: &str = "test-openrouter-api-key";
const MANAGEMENT_KEY: &str = "test-openrouter-management-key";
const OTHER_MANAGEMENT_KEY: &str = "test-openrouter-management-key-2";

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
            sign_in: None,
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
        supports_fast: false,
    }
}

// Given: a new OpenRouter provider saved with its API key and a Management key
// When: the file and the snapshot are read back
// Then: both keys are stored under two different core-named accounts, the Management key's under the prefix only it uses, the file holds only the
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
    assert!(management.starts_with(config::types::provider::MANAGEMENT_ACCOUNT_PREFIX));
    assert!(!api.starts_with(config::types::provider::MANAGEMENT_ACCOUNT_PREFIX));
    assert_eq!(w.stored(&api).as_deref(), Some(API_KEY));
    assert_eq!(w.stored(&management).as_deref(), Some(MANAGEMENT_KEY));
    let file = w.f.file();
    assert!(
        !file.contains(API_KEY) && !file.contains(MANAGEMENT_KEY),
        "{file}"
    );
}

// Given: a saved OpenRouter provider with a stored Management key
// When: the form saves it again (a model changed) with the reference it was opened from, then
//       with the reference left out
// Then: the reference and the stored key are as they were; then the reference is gone from the
//       file and the key stays in the keychain (a save never deletes a key it did not just store)
#[tokio::test(flavor = "multi_thread")]
async fn a_save_that_names_the_reference_keeps_it_and_one_that_leaves_it_out_drops_only_the_reference()
 {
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
        w.stored(&account).as_deref(),
        Some(MANAGEMENT_KEY),
        "the key may still be in use by what the running core has applied, or by another file"
    );
}

// Given: a saved OpenRouter provider with a stored Management key
// When: another Management key is saved for it
// Then: the new key is stored under a new account and the reference follows it; the replaced key
//       is not deleted
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_management_key_is_left_in_the_keychain() {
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
    assert_eq!(w.stored(&old).as_deref(), Some(MANAGEMENT_KEY));
}

// Given: a Management key stored through the form
// When: a provider's own credential is saved naming that account
// Then: the save is refused and the file is untouched, so the key is never read as a provider key
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_credential_cannot_name_the_account_of_a_management_key() {
    let mut w = world("version = 3\n");
    let first = openrouter(keyring_unset(), Some(keyring_unset()));
    w.save("new", first, None, (Some(API_KEY), Some(MANAGEMENT_KEY)))
        .await;
    let account = w.management_account().unwrap();
    let before = w.f.file();

    let stolen = openrouter(
        CredentialRef::Keyring {
            service: "evorch".into(),
            account,
        },
        None,
    );
    let state = w.save("steal", stolen, Some("or"), (None, None)).await;
    assert_eq!(
        state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        },
        "{:?}",
        w.f.message
    );
    assert_eq!(w.f.file(), before);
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
    assert_eq!(w.stored(&format!("evorch-{:032x}", 1)), None);
    assert_eq!(w.stored(&format!("evorch-management-{:032x}", 2)), None);
}

const DEFINED_ELSEWHERE: &str = "[providers.or]\n\
type = 'openrouter'\n\
api_key_env = 'EVORCH_TEST_ABSENT_KEY'\n\
management_credential = { type = 'keyring', service = 'evorch', account = 'evorch-management-0000000000000000000000000000beef' }\n\
models = ['openrouter/auto']\n\
default_model = 'openrouter/auto'\n";

// Given: a complete OpenRouter profile with a Management key reference that an included file
//        defines, and the form showing it
// When: the profile is renamed and its reference is removed, or replaced with a new key
// Then: both are refused naming the profile and the included file; no file changes, no new name
//       appears, the old key stays, and the key stored for the replacement is taken back
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_that_leaves_an_included_management_reference_behind_is_refused() {
    use super::claude_api::{all_files, drop_in, failed_with};
    let mut w = world("version = 3\n");
    drop_in(&mut w.f, "or", DEFINED_ELSEWHERE).await;
    let view = w.view();
    assert!(
        view.management_credential.is_some(),
        "the form is opened on it"
    );
    let before = all_files(&w.f);
    let renamed = |management| {
        let mut input = openrouter(view.credential.clone(), management);
        if let ProviderInput::OpenaiCompatible { name, .. } = &mut input {
            *name = "renamed".into();
        }
        input
    };

    let removed = w
        .save("rename-remove", renamed(None), Some("or"), (None, None))
        .await;
    failed_with(
        &removed,
        &w.f,
        &["providers.or.management_credential", "included file"],
    );
    assert_eq!(all_files(&w.f), before);

    let replaced = w
        .save(
            "rename-replace",
            renamed(Some(keyring_unset())),
            Some("or"),
            (None, Some(OTHER_MANAGEMENT_KEY)),
        )
        .await;
    failed_with(
        &replaced,
        &w.f,
        &["providers.or.management_credential", "included file"],
    );
    assert_eq!(all_files(&w.f), before);
    assert!(w.f.snapshot().providers.iter().all(|p| p.name != "renamed"));
    for n in 1..=2 {
        assert_eq!(
            w.stored(&format!("evorch-management-{n:032x}")),
            None,
            "the key stored for the refused save is taken back"
        );
    }
}

// Given: an OpenRouter profile whose Management key reference only the main file defines
// When: it is renamed with the reference it has
// Then: the rename is saved and the new profile has the same reference and key
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_is_saved_when_only_the_main_file_defines_the_management_reference() {
    let mut w = world("version = 3\n");
    let first = openrouter(keyring_unset(), Some(keyring_unset()));
    w.save("new", first, None, (Some(API_KEY), Some(MANAGEMENT_KEY)))
        .await;
    let account = w.management_account().unwrap();
    let view = w.view();

    let mut input = openrouter(view.credential, view.management_credential);
    if let ProviderInput::OpenaiCompatible { name, .. } = &mut input {
        *name = "renamed".into();
    }
    let state = w.save("rename", input, Some("or"), (None, None)).await;
    assert_eq!(state, OperationState::Ready, "{:?}", w.f.message);
    let renamed =
        w.f.snapshot()
            .providers
            .into_iter()
            .find(|p| p.name == "renamed")
            .expect("the profile has its new name");
    assert_eq!(
        renamed.management_credential,
        Some(CredentialRef::Keyring {
            service: "evorch".into(),
            account: account.clone()
        })
    );
    assert_eq!(w.stored(&account).as_deref(), Some(MANAGEMENT_KEY));
}
