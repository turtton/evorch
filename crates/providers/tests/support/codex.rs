use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use providers::provider::codex::siwc::{SiwcAccount, SiwcConfig};
use providers::provider::codex::{CodexClient, CodexConfig};
use providers::{ChatRequest, ContentBlock, Message, Role};
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};
use wiremock::MockServer;

#[allow(dead_code)]
pub const MODEL: &str = "gpt-5.1-codex";

#[allow(dead_code)]
pub fn request() -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: MODEL.to_string(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "Hello".to_string(),
            }],
        }],
        tools: Vec::new(),
        temperature: None,
        max_tokens: Some(123),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

#[allow(dead_code)]
pub const KEY: &str = "codex-key";
#[allow(dead_code)]
pub const SCOPE: &str = "openid offline_access resource.invoke chatgpt.tokens.use.direct";

/// A credential store in memory that counts its writes.
#[derive(Default)]
#[allow(dead_code)]
pub struct MemStore {
    map: Mutex<HashMap<String, String>>,
    writes: AtomicUsize,
}

#[allow(dead_code)]
impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn raw(&self) -> Option<String> {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(KEY)
            .cloned()
    }

    pub fn put(&self, value: &str) {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(KEY.into(), value.into());
    }

    /// Points the stored record at `issuer`, as if it had been issued by that server, without
    /// counting a write. A record of another issuer cannot serve requests.
    pub fn rebase(&self, issuer: &str) {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(raw) = map.get_mut(KEY)
            && let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw)
        {
            value["issuer"] = serde_json::json!(issuer);
            *raw = value.to_string();
        }
    }

    pub fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

impl CredentialStore for MemStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        Ok(self
            .map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
            .map(Secret::from))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.into(), value.expose().into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        Ok(())
    }
}

#[allow(dead_code)]
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time is after epoch")
        .as_secs()
}

/// The stored text of a signed-in record for `issuer`.
#[allow(dead_code)]
pub fn record_json(issuer: &str, access: &str, refresh: &str, expires_at: u64) -> String {
    record_json_for(issuer, "user-1", access, refresh, expires_at)
}

/// As [`record_json`] for another account `subject` of the same registration.
#[allow(dead_code)]
pub fn record_json_for(
    issuer: &str,
    subject: &str,
    access: &str,
    refresh: &str,
    expires_at: u64,
) -> String {
    serde_json::json!({
        "issuer": issuer,
        "client_id": "issued-client",
        "subject": subject,
        "tokens": {
            "access_token": access,
            "refresh_token": refresh,
            "scopes": SCOPE.split(' ').collect::<Vec<_>>(),
            "expires_at": expires_at,
        },
    })
    .to_string()
}

/// A client over `store` whose token endpoint is the mock `server`.
#[allow(dead_code)]
pub fn client(server: &MockServer, store: Arc<MemStore>) -> CodexClient {
    store.rebase(&server.uri());
    let account = SiwcAccount::new(store, KEY, SiwcConfig::new(server.uri()))
        .expect("SIWC account can be built");
    CodexClient::new(
        CodexConfig {
            base_url: server.uri(),
            timeout: Duration::from_secs(1),
            event_bus: None,
        },
        Arc::new(account),
    )
    .map(|client| {
        client.with_catalog_cache(std::sync::Arc::new(providers::CodexCatalogCache::new()))
    })
    .expect("Codex client can be built")
}

/// Serves an empty Codex catalog. A Codex client reads `GET {base}/models` once before its
/// first generation, so a server that scripts a chat flow must answer it.
#[allow(dead_code)]
pub async fn mount_empty_catalog(server: &MockServer) {
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, ResponseTemplate};

    Mock::given(method("GET"))
        .and(path_regex("/models$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"models": []})))
        .mount(server)
        .await;
}

/// The requests that carried a Responses body (generation or compaction), in arrival
/// order, without the catalog read.
#[allow(dead_code)]
pub async fn response_requests(server: &MockServer) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("requests are recorded")
        .into_iter()
        .filter(|request| request.method == wiremock::http::Method::POST)
        .collect()
}

/// A client over `store`, for tests that build their own [`CodexConfig`]. The token endpoint is
/// `config.base_url`.
#[allow(dead_code)]
pub fn with_config(
    config: CodexConfig,
    store: Arc<MemStore>,
) -> Result<CodexClient, providers::ProviderError> {
    store.rebase(&config.base_url);
    let account = SiwcAccount::new(store, KEY, SiwcConfig::new(config.base_url.clone()))
        .expect("SIWC account can be built");
    CodexClient::new(config, Arc::new(account))
}

/// A store holding a signed-in record with the given tokens, valid for a day.
#[allow(dead_code)]
pub fn store_with(access: &str, refresh: &str) -> Arc<MemStore> {
    let store = Arc::new(MemStore::new());
    store.put(&record_json(
        "https://auth.openai.com",
        access,
        refresh,
        now() + 86_400,
    ));
    store
}
