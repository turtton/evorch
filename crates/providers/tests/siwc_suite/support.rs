//! Shared fixtures: a fake SIWC authorization server, test credential stores and ID tokens.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use providers::provider::codex::siwc::{
    LoginCallback, LoginOutcome, SIWC_PLAN_SCOPE, SiwcAccount, SiwcConfig, SiwcError,
};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::keys;

pub const KEY: &str = "codex-key";
pub const HOST_ID: &str = "urn:uuid:22222222-2222-4222-8222-222222222222";
pub const REDIRECT: &str = "http://127.0.0.1:1455/auth/callback";
pub const ISSUED_CLIENT: &str = "issued-client";
pub const SUBJECT: &str = "user-1";

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- ID tokens --------------------------------------------------------------------------------

pub fn jwk(which: u8, kid: &str) -> Value {
    let (n, e) = match which {
        1 => (keys::KEY1_N, keys::KEY1_E),
        _ => (keys::KEY2_N, keys::KEY2_E),
    };
    json!({"kty": "RSA", "kid": kid, "alg": "RS256", "use": "sig", "n": n, "e": e})
}

/// A compact JWT whose signature is RSASSA-PKCS1-v1_5/SHA-256 by test key `which`.
pub fn sign_jwt(which: u8, header: &Value, claims: &Value) -> String {
    let pkcs8 = match which {
        1 => keys::KEY1_PKCS8,
        _ => keys::KEY2_PKCS8,
    };
    let key = RsaKeyPair::from_pkcs8(&STANDARD.decode(pkcs8).unwrap()).unwrap();
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        input.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

pub fn rs256_header(kid: &str) -> Value {
    json!({"alg": "RS256", "typ": "JWT", "kid": kid})
}

pub fn id_claims(issuer: &str, client_id: &str, nonce: &str, subject: &str) -> Value {
    json!({
        "iss": issuer,
        "aud": client_id,
        "exp": now() + 3600,
        "iat": now(),
        "nonce": nonce,
        "sub": subject,
        "sid": "sid-1",
    })
}

// ---- the fake authorization server ------------------------------------------------------------

#[derive(Default)]
pub struct IssuerState {
    pub keys: Mutex<Vec<Value>>,
    pub jwks_calls: AtomicUsize,
    pub exchange_reply: Mutex<Option<(u16, Value)>>,
    pub exchange_requests: Mutex<Vec<HashMap<String, String>>>,
    pub valid_refresh: Mutex<String>,
    pub rotation: AtomicUsize,
    pub refresh_delay: Mutex<Duration>,
    pub refresh_failure: Mutex<Option<(u16, Value)>>,
    pub refresh_scope: Mutex<Option<String>>,
    pub omit_refresh_token: std::sync::atomic::AtomicBool,
    pub refresh_requests: Mutex<Vec<HashMap<String, String>>>,
    /// Notified as each refresh request arrives.
    pub refresh_arrived: tokio::sync::Notify,
    pub revoke_script: Mutex<VecDeque<u16>>,
    pub revoke_delay: Mutex<Duration>,
    pub revoke_requests: Mutex<Vec<HashMap<String, String>>>,
}

pub struct Issuer {
    pub server: MockServer,
    pub state: Arc<IssuerState>,
}

fn form(request: &Request) -> HashMap<String, String> {
    reqwest::Url::parse(&format!(
        "http://x/?{}",
        String::from_utf8_lossy(&request.body)
    ))
    .unwrap()
    .query_pairs()
    .into_owned()
    .collect()
}

impl Issuer {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        let state = Arc::new(IssuerState::default());
        *lock(&state.keys) = vec![jwk(1, "kid-1")];
        *lock(&state.valid_refresh) = "refresh-0".into();

        let st = Arc::clone(&state);
        Mock::given(method("GET"))
            .and(path("/.well-known/jwks.json"))
            .respond_with(move |_: &Request| {
                st.jwks_calls.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({"keys": lock(&st.keys).clone()}))
            })
            .mount(&server)
            .await;

        let st = Arc::clone(&state);
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/token"))
            .respond_with(move |request: &Request| {
                let body = form(request);
                match body.get("grant_type").map(String::as_str) {
                    Some("authorization_code") => {
                        lock(&st.exchange_requests).push(body);
                        let reply = lock(&st.exchange_reply).clone();
                        match reply {
                            Some((status, json)) => {
                                ResponseTemplate::new(status).set_body_json(json)
                            }
                            None => ResponseTemplate::new(500),
                        }
                    }
                    Some("refresh_token") => {
                        let presented = body.get("refresh_token").cloned().unwrap_or_default();
                        lock(&st.refresh_requests).push(body);
                        st.refresh_arrived.notify_one();
                        if let Some((status, json)) = lock(&st.refresh_failure).clone() {
                            return ResponseTemplate::new(status).set_body_json(json);
                        }
                        let mut valid = lock(&st.valid_refresh);
                        if presented != *valid {
                            return ResponseTemplate::new(400)
                                .set_body_json(json!({"error": "invalid_grant"}));
                        }
                        let n = st.rotation.fetch_add(1, Ordering::SeqCst) + 1;
                        let omit = st.omit_refresh_token.load(Ordering::SeqCst);
                        if !omit {
                            *valid = format!("refresh-{n}");
                        }
                        let mut reply = json!({
                            "access_token": format!("access-{n}"),
                            "refresh_token": format!("refresh-{n}"),
                            "expires_in": 3600,
                            "token_type": "Bearer",
                        });
                        if omit {
                            reply.as_object_mut().unwrap().remove("refresh_token");
                        }
                        if let Some(scope) = lock(&st.refresh_scope).clone() {
                            reply["scope"] = json!(scope);
                        }
                        ResponseTemplate::new(200)
                            .set_body_json(reply)
                            .set_delay(*lock(&st.refresh_delay))
                    }
                    _ => ResponseTemplate::new(400)
                        .set_body_json(json!({"error": "unsupported_grant_type"})),
                }
            })
            .mount(&server)
            .await;

        let st = Arc::clone(&state);
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/revoke"))
            .respond_with(move |request: &Request| {
                lock(&st.revoke_requests).push(form(request));
                let status = lock(&st.revoke_script).pop_front().unwrap_or(200);
                ResponseTemplate::new(status).set_delay(*lock(&st.revoke_delay))
            })
            .mount(&server)
            .await;

        Self { server, state }
    }

    pub fn url(&self) -> String {
        self.server.uri()
    }

    pub fn refresh_count(&self) -> usize {
        lock(&self.state.refresh_requests).len()
    }

    pub fn refresh_tokens_seen(&self) -> Vec<String> {
        lock(&self.state.refresh_requests)
            .iter()
            .map(|form| form["refresh_token"].clone())
            .collect()
    }

    pub fn revoked_tokens(&self) -> Vec<String> {
        lock(&self.state.revoke_requests)
            .iter()
            .map(|form| form["token"].clone())
            .collect()
    }

    pub fn jwks_calls(&self) -> usize {
        self.state.jwks_calls.load(Ordering::SeqCst)
    }

    pub async fn total_requests(&self) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .len()
    }

    /// Removes `scope` from the prepared exchange reply.
    pub fn drop_exchange_scope(&self) {
        if let Some((_, json)) = lock(&self.state.exchange_reply).as_mut() {
            json.as_object_mut().unwrap().remove("scope");
        }
    }

    /// The reply of the next authorization-code exchange: a verified ID token for `nonce`.
    pub fn reply_to_exchange(&self, nonce: &str, client_id: &str, subject: &str, scope: &str) {
        let claims = id_claims(&self.url(), client_id, nonce, subject);
        *lock(&self.state.exchange_reply) = Some((
            200,
            json!({
                "access_token": "access-login",
                "refresh_token": "refresh-0",
                "id_token": sign_jwt(1, &rs256_header("kid-1"), &claims),
                "scope": scope,
                "expires_in": 3600,
                "token_type": "Bearer",
            }),
        ));
    }
}

pub const FULL_SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

// ---- stores -----------------------------------------------------------------------------------

#[derive(Default)]
pub struct MemStore {
    map: Mutex<HashMap<String, String>>,
    pub writes: AtomicUsize,
}

impl MemStore {
    pub fn with(key: &str, value: &str) -> Arc<Self> {
        let store = Self::default();
        lock(&store.map).insert(key.into(), value.into());
        Arc::new(store)
    }

    pub fn empty() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn raw(&self, key: &str) -> Option<String> {
        lock(&self.map).get(key).cloned()
    }

    pub fn put(&self, key: &str, value: &str) {
        lock(&self.map).insert(key.into(), value.into());
    }

    pub fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

impl CredentialStore for MemStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        Ok(lock(&self.map).get(key).cloned().map(Secret::from))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        lock(&self.map).insert(key.into(), value.expose().into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        lock(&self.map).remove(key);
        Ok(())
    }
}

/// A store whose every call fails, and counts the writes it was asked for.
#[derive(Default)]
pub struct FailingStore {
    pub writes: AtomicUsize,
}

impl CredentialStore for FailingStore {
    fn get(&self, _: &str) -> Result<Option<Secret>, CredentialError> {
        Err(CredentialError::KeychainLocked)
    }

    fn set(&self, _: &str, _: &Secret) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Err(CredentialError::KeychainLocked)
    }

    fn delete(&self, _: &str) -> Result<(), CredentialError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Err(CredentialError::KeychainLocked)
    }
}

/// A store that reads and writes files on every call, so that processes share it.
pub struct SharedFileStore {
    dir: PathBuf,
}

impl SharedFileStore {
    pub fn new(dir: &Path) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        Self { dir: dir.into() }
    }

    fn file(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}.json", key.replace('/', "_")))
    }
}

impl CredentialStore for SharedFileStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        match std::fs::read_to_string(self.file(key)) {
            Ok(text) => Ok(Some(Secret::from(text))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(CredentialError::Io {
                detail: error.kind().to_string(),
            }),
        }
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        let temporary = self
            .file(key)
            .with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&temporary, value.expose())
            .and_then(|()| std::fs::rename(&temporary, self.file(key)))
            .map_err(|error| CredentialError::Io {
                detail: error.kind().to_string(),
            })
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        match std::fs::remove_file(self.file(key)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(CredentialError::Io {
                detail: error.kind().to_string(),
            }),
        }
    }
}

// ---- records and accounts ---------------------------------------------------------------------

pub struct Session<'a> {
    pub access: &'a str,
    pub refresh: &'a str,
    pub scopes: &'a [&'a str],
    pub expires_at: u64,
}

pub fn session(access: &'static str, refresh: &'static str, expires_in: i64) -> Session<'static> {
    Session {
        access,
        refresh,
        scopes: &["openid", SIWC_PLAN_SCOPE],
        expires_at: now().saturating_add_signed(expires_in),
    }
}

pub fn record_json(
    issuer: &str,
    client_id: &str,
    subject: &str,
    session: Option<Session<'_>>,
) -> String {
    json!({
        "issuer": issuer,
        "client_id": client_id,
        "subject": subject,
        "tokens": session.map(|s| json!({
            "access_token": s.access,
            "refresh_token": s.refresh,
            "scopes": s.scopes,
            "expires_at": s.expires_at,
        })),
    })
    .to_string()
}

pub fn legacy_json() -> String {
    json!({"access_token": "a", "refresh_token": "r", "id_token": "i"}).to_string()
}

pub fn account_with(
    store: Arc<dyn CredentialStore>,
    issuer: &Issuer,
    key: &str,
    lock_dir: Option<&Path>,
    lock_wait: Option<Duration>,
) -> SiwcAccount {
    let mut config = SiwcConfig::new(issuer.url());
    if let Some(dir) = lock_dir {
        config = config.with_lock_dir(dir);
    }
    if let Some(wait) = lock_wait {
        config = config.with_lock_wait(wait);
    }
    SiwcAccount::new(store, key, config).unwrap()
}

pub fn account(store: Arc<dyn CredentialStore>, issuer: &Issuer) -> SiwcAccount {
    account_with(store, issuer, KEY, None, None)
}

pub fn query(url: &str) -> HashMap<String, String> {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

/// Runs a whole browser sign-in against the fake server and returns how it ended.
pub async fn sign_in(
    account: &SiwcAccount,
    issuer: &Issuer,
    subject: &str,
    scope: &str,
) -> Result<LoginOutcome, SiwcError> {
    let request = account.begin_login(HOST_ID, REDIRECT).await?;
    let params = query(request.authorize_url());
    let client_id = if request.is_reauthentication() {
        params["client_id"].clone()
    } else {
        ISSUED_CLIENT.to_owned()
    };
    issuer.reply_to_exchange(&params["nonce"], &client_id, subject, scope);
    let callback = request.parse_callback_url(&format!(
        "{REDIRECT}?code=code-1&state={}&client_id={client_id}",
        params["state"]
    ))?;
    assert!(matches!(callback, LoginCallback::Code { .. }));
    account.complete_login(request, callback).await
}

/// A store whose next write (`set` or `delete`) stops after the caller's comparison until
/// released, so that a test can cancel the caller or start another writer in between.
pub struct GateStore {
    inner: Arc<MemStore>,
    state: Mutex<GateState>,
    changed: std::sync::Condvar,
    stopped_signal: tokio::sync::Notify,
}

#[derive(Default)]
struct GateState {
    armed: bool,
    stopped: bool,
    released: bool,
}

impl GateStore {
    pub fn new(inner: Arc<MemStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            state: Mutex::new(GateState::default()),
            changed: std::sync::Condvar::new(),
            stopped_signal: tokio::sync::Notify::new(),
        })
    }

    /// The next write waits for [`Self::release`].
    pub fn stop_next_write(&self) {
        lock(&self.state).armed = true;
    }

    /// Resolves once a write is waiting.
    pub async fn wait_stopped(&self) {
        self.stopped_signal.notified().await;
    }

    pub fn release(&self) {
        lock(&self.state).released = true;
        self.changed.notify_all();
    }

    fn gate(&self) {
        let mut state = lock(&self.state);
        if !state.armed {
            return;
        }
        state.armed = false;
        state.stopped = true;
        self.stopped_signal.notify_one();
        while !state.released {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl CredentialStore for GateStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.inner.get(key)
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.gate();
        self.inner.set(key, value)
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.gate();
        self.inner.delete(key)
    }
}
