use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use config::{Config, CredentialRefConfig, ProviderProfileConfig, ProviderTypeConfig};
use routing::{ComposeDeps, MapEnv, compose_providers};
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};

#[derive(Default)]
struct MemoryStore {
    values: Mutex<BTreeMap<String, Secret>>,
    /// The accounts `get` was asked for, in order.
    reads: Mutex<Vec<String>>,
}

impl CredentialStore for MemoryStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.reads.lock().unwrap().push(key.to_owned());
        Ok(self.values.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.values
            .lock()
            .unwrap()
            .insert(key.into(), value.clone());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
}

fn config() -> Config {
    Config {
        providers: BTreeMap::from([(
            "x".into(),
            ProviderProfileConfig {
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
                management_credential: None,
                provider_type: ProviderTypeConfig::OpenAiCompatible,
                api_protocol: config::ApiProtocolConfig::OpenAiCompletions,
                base_url: "https://example.test/v1".into(),
                credential: CredentialRefConfig::Keyring {
                    service: "evorch".into(),
                    account: "x".into(),
                },
                models: vec![config::types::provider::ModelEntryConfig::enabled(
                    "test-model",
                )],
                excluded_models: vec![],
                default_model: "test-model".into(),
                edit_tool: None,
                show_quota: None,
                backend: None,
                sdk_live: None,
                sdk_fallback: None,
                max_concurrent_requests: None,
                supports_fast: false,
            },
        )]),
        ..Config::default()
    }
}

fn deps(store: Arc<dyn CredentialStore>) -> ComposeDeps {
    ComposeDeps {
        credential_store: store,
        event_bus: None,
        env: Arc::new(MapEnv::default()),
        catalog: model::ModelCatalog::new(),
        factory: routing::factory::FactoryOptions::default(),
    }
}

#[test]
fn compose_providers_resolves_keyring_secret_into_auth() {
    // Given: the GUI stores the secret under input.name, not service/account.
    let store = Arc::new(MemoryStore::default());
    store
        .set("x", &Secret::from("gui-secret".to_owned()))
        .unwrap();
    // When
    let composed = compose_providers(&config(), deps(store)).unwrap();
    // Then
    assert_eq!(
        composed.providers["x"].auth,
        providers::ProviderAuth::new("gui-secret")
    );
}

#[test]
fn compose_providers_fails_closed_when_keyring_secret_missing() {
    // Given
    let store = Arc::new(MemoryStore::default());
    // When
    let error = compose_providers(&config(), deps(store)).unwrap_err();
    // Then
    assert_eq!(
        error.to_string(),
        "keyring credential `x` for provider `x` is missing or empty"
    );
}

#[test]
fn compose_providers_fails_closed_when_keyring_secret_empty() {
    // Given
    let store = Arc::new(MemoryStore::default());
    store.set("x", &Secret::from("  ".to_owned())).unwrap();
    // When
    let error = compose_providers(&config(), deps(store)).unwrap_err();
    // Then
    assert_eq!(
        error.to_string(),
        "keyring credential `x` for provider `x` is missing or empty"
    );
}

#[test]
fn a_key_no_profile_references_is_never_read_and_changes_nothing() {
    // Given: the key a profile references, and a key a failed save left behind under a name
    //        no profile mentions
    let referenced = {
        let store = Arc::new(MemoryStore::default());
        store
            .set("x", &Secret::from("gui-secret".to_owned()))
            .unwrap();
        store
    };
    let with_orphan = {
        let store = Arc::new(MemoryStore::default());
        store
            .set("x", &Secret::from("gui-secret".to_owned()))
            .unwrap();
        store
            .set(
                "evorch-0123456789abcdef0123456789abcdef",
                &Secret::from("orphan-secret".to_owned()),
            )
            .unwrap();
        store
    };
    // When
    let alone = compose_providers(&config(), deps(referenced.clone())).unwrap();
    let beside = compose_providers(&config(), deps(with_orphan.clone())).unwrap();
    // Then: the same auth comes out, and only the referenced account was ever read
    assert_eq!(beside.providers["x"].auth, alone.providers["x"].auth);
    assert_eq!(*with_orphan.reads.lock().unwrap(), ["x"]);
    assert_eq!(*referenced.reads.lock().unwrap(), ["x"]);
}
