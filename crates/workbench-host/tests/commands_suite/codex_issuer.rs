//! A stand-in for the Sign in with ChatGPT authorization server and the Codex model catalog.
//! It signs real ID tokens with the throwaway keys of the providers' tests.
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_rustls::rustls::{
    SignatureScheme,
    crypto::ring::sign::any_supported_type,
    pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

#[allow(dead_code)]
#[path = "../../../providers/tests/siwc_suite/keys.rs"]
mod keys;

pub const PLAN_SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const CLIENT: &str = "issued-client";
/// An answer that no test waits for.
pub const NEVER: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    Exchange,
    Refresh,
    Revoke,
    Models,
}

/// A request that arrived: the form body, or the `authorization` header of the catalog.
#[derive(Debug, Clone)]
pub struct Call {
    pub endpoint: Endpoint,
    pub detail: String,
}

#[derive(Default)]
pub struct Script {
    exchange: Mutex<Option<(u16, Value)>>,
    pub exchange_delay: Mutex<Duration>,
    /// The next exchange is not answered until this is sent to (or dropped).
    exchange_gate: Mutex<Option<mpsc::Receiver<()>>>,
    pub revoke_status: AtomicU16,
    pub revoke_delay: Mutex<Duration>,
    pub models_delay: Mutex<Duration>,
}

pub struct Issuer {
    server: MockServer,
    pub script: Arc<Script>,
    calls: watch::Receiver<Vec<Call>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A compact JWT signed with RSASSA-PKCS1-v1_5/SHA-256 by test key 1.
fn sign(claims: &Value) -> String {
    let pkcs8 = STANDARD.decode(keys::KEY1_PKCS8).unwrap();
    let key = any_supported_type(&PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8))).unwrap();
    let signer = key
        .choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256])
        .unwrap();
    let header = json!({"alg": "RS256", "typ": "JWT", "kid": "kid-1"});
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = signer.sign(input.as_bytes()).unwrap();
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

impl Issuer {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        let script = Arc::new(Script::default());
        script.revoke_status.store(200, Ordering::SeqCst);
        let (sender, calls) = watch::channel(Vec::new());
        let arrived = move |endpoint, detail: String| {
            sender.send_modify(|calls| calls.push(Call { endpoint, detail }));
        };

        Mock::given(method("GET"))
            .and(path("/.well-known/jwks.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keys": [{
                "kty": "RSA", "kid": "kid-1", "alg": "RS256", "use": "sig",
                "n": keys::KEY1_N, "e": keys::KEY1_E,
            }]})))
            .mount(&server)
            .await;

        let (seen, state) = (arrived.clone(), script.clone());
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/token"))
            .respond_with(move |request: &Request| {
                let form = String::from_utf8_lossy(&request.body).into_owned();
                if form.contains("grant_type=refresh_token") {
                    seen(Endpoint::Refresh, form);
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "access_token": "access-refreshed",
                        "refresh_token": "refresh-1",
                        "expires_in": 3600,
                        "token_type": "Bearer",
                    }));
                }
                seen(Endpoint::Exchange, form);
                if let Some(gate) = state.exchange_gate.lock().unwrap().take() {
                    let _ = gate.recv();
                }
                let (status, body) = state.exchange.lock().unwrap().clone().expect("a reply");
                ResponseTemplate::new(status)
                    .set_body_json(body)
                    .set_delay(*state.exchange_delay.lock().unwrap())
            })
            .mount(&server)
            .await;

        let (seen, state) = (arrived.clone(), script.clone());
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/revoke"))
            .respond_with(move |request: &Request| {
                seen(
                    Endpoint::Revoke,
                    String::from_utf8_lossy(&request.body).into_owned(),
                );
                ResponseTemplate::new(state.revoke_status.load(Ordering::SeqCst))
                    .set_delay(*state.revoke_delay.lock().unwrap())
            })
            .mount(&server)
            .await;

        let (seen, state) = (arrived, script.clone());
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(move |request: &Request| {
                let bearer = request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default();
                seen(Endpoint::Models, bearer.to_owned());
                ResponseTemplate::new(200)
                    .set_body_json(json!({"models": [{"slug": "gpt-from-catalog"}]}))
                    .set_delay(*state.models_delay.lock().unwrap())
            })
            .mount(&server)
            .await;

        Self {
            server,
            script,
            calls,
        }
    }

    pub fn url(&self) -> String {
        self.server.uri()
    }

    /// The requests of `endpoint` that arrived so far.
    pub fn calls(&self, endpoint: Endpoint) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.endpoint == endpoint)
            .map(|call| call.detail.clone())
            .collect()
    }

    /// Waits until `count` requests of `endpoint` arrived.
    pub async fn arrived(&mut self, endpoint: Endpoint, count: usize) {
        self.calls
            .wait_for(|calls| calls.iter().filter(|c| c.endpoint == endpoint).count() >= count)
            .await
            .expect("the server lives");
    }

    /// The next exchange answers with a sign-in for `nonce` that lasts `expires_in` seconds and
    /// was granted `scope`.
    pub fn grant(&self, nonce: &str, expires_in: u64, scope: &str) {
        let claims = json!({
            "iss": self.url(), "aud": CLIENT, "exp": now() + 3600, "iat": now(),
            "nonce": nonce, "sub": "user-1", "sid": "sid-1",
        });
        *self.script.exchange.lock().unwrap() = Some((
            200,
            json!({
                "access_token": "access-login",
                "refresh_token": "refresh-0",
                "id_token": sign(&claims),
                "scope": scope,
                "expires_in": expires_in,
                "token_type": "Bearer",
            }),
        ));
    }

    /// The next exchange refuses the code.
    pub fn refuse_code(&self) {
        *self.script.exchange.lock().unwrap() = Some((400, json!({"error": "invalid_grant"})));
    }

    /// Holds the answer of the next exchange until the returned sender is used.
    pub fn gate_exchange(&self) -> mpsc::Sender<()> {
        let (sender, receiver) = mpsc::channel();
        *self.script.exchange_gate.lock().unwrap() = Some(receiver);
        sender
    }
}
