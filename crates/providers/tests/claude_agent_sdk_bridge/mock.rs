//! Loopback TLS stand-in for the Anthropic Messages API. Eery request is
//! counted when its headers arrive, before the body is read, so a request that
//! the client aborts still counts.
//!
//! The reply is derived from the request: a user text carrying
//! `[call-tool:<name>:<json>]` or `[call-two:<name>:<json>]` is answered with
//! tool_use blocks, a request that carries tool_result blocks with a closing
//! text, anything else with a plain reply.

// Shared with the runtime E2E (`#[path]`): each user compiles only what it uses.
#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivateKeyDer},
};

#[derive(Debug, Clone)]
pub struct ToolResultSeen {
    pub id: String,
    pub is_error: bool,
    pub text: String,
    pub images: usize,
}

#[derive(Debug, Clone)]
pub struct Recorded {
    pub tools: Vec<String>,
    pub model: String,
    pub message_count: usize,
    pub tool_results: Vec<ToolResultSeen>,
    pub last_is_tool_result: bool,
    pub last_user_text: String,
    /// The request body as the CLI sent it.
    pub body: Value,
    /// Bytes of the cache-relevant input (system without the billing header, tools,
    /// messages, no `cache_control`), and how many of them a previous request of this
    /// mock already carried as a prefix: the input-derived cache.
    pub prompt_bytes: usize,
    pub cached_bytes: usize,
    /// The `role: "system"` entries of `messages` the mock took out of `body` and
    /// `message_count` (see `Mock::separate_cli_system_entries`), as the CLI sent them.
    pub cli_system_entries: Vec<Value>,
}

impl Recorded {
    pub fn separate_cli_system_entries(&mut self) {
        let Some(messages) = self.body["messages"].as_array_mut() else {
            return;
        };
        let (system, host): (Vec<Value>, Vec<Value>) = messages
            .drain(..)
            .partition(|message| message["role"] == "system");
        *messages = host;
        self.message_count = messages.len();
        self.cli_system_entries = system;
    }

    /// Writes the content of each `user` message that is a plain string as the one text block
    /// of the same bytes (see `Mock::user_strings_as_text_blocks`). Nothing else changes.
    pub fn user_strings_as_text_blocks(&mut self) {
        let Some(messages) = self.body["messages"].as_array_mut() else {
            return;
        };
        for message in messages
            .iter_mut()
            .filter(|message| message["role"] == "user")
        {
            if let Value::String(text) = message["content"].clone() {
                message["content"] = serde_json::json!([{"type": "text", "text": text}]);
            }
        }
    }
}

/// One token is counted as this many bytes of input. No offline tokenizer of the
/// model exists, so the mock states its counting method instead of faking one.
pub const BYTES_PER_TOKEN: usize = 4;

/// The text of the 401 body the mock sends for a bearer it does not know: nothing of it may
/// reach the host from a live session.
pub const REVOKED_MARKER: &str = "revoked-marker-5c1d9e27";

struct State {
    requests: Vec<Recorded>,
    held_ordinal: Option<usize>,
    /// The requests (by ordinal) that are answered with a 429 whatever they carry.
    rate_limited_ordinals: Vec<usize>,
    other_paths: Vec<String>,
    prompts: Vec<Vec<u8>>,
    unbilled: Option<Unbilled>,
    /// Whether a message whose content is a plain string counts as the one text block the CLI
    /// writes for the same message later (see `Mock::count_string_content_as_text_blocks`).
    string_content_as_blocks: bool,
    /// Whether the CLI's own `role: "system"` entries are kept apart from the host's messages in
    /// what is recorded (see `Mock::separate_cli_system_entries`).
    separate_cli_system_entries: bool,
    /// Whether a `user` message whose content is a plain string is recorded as the one text block
    /// of the same bytes (see `Mock::user_strings_as_text_blocks`).
    user_strings_as_text_blocks: bool,
    count: tokio::sync::watch::Sender<usize>,
    oauth: Option<OAuth>,
    /// The bearer credential each Messages request carried, by ordinal (synthetic in these tests).
    bearers: Vec<Option<String>>,
    /// Every request that is not a Messages request: its Host header and request line.
    seen: Vec<(String, String)>,
    /// Every request in the order its head arrived: Host header, method and path without query.
    log: Vec<Logged>,
    /// What `GET /api/claude_code/settings` answers (an account without any gets 404).
    claude_code_settings: Option<Value>,
    /// When set, every Messages request fails this way.
    messages_failure: Option<MessagesFailure>,
    /// Header lines added to every successful Messages answer (the plan window's notices).
    success_headers: Vec<String>,
    /// The Host header of every Messages request, by ordinal.
    message_hosts: Vec<String>,
    /// Refresh requests whose body has been read (before any hold or delay).
    refresh_received: tokio::sync::watch::Sender<u64>,
    /// Open: refresh requests answer. Closed: they wait here after their body was read.
    refresh_gate: tokio::sync::watch::Sender<bool>,
    /// Profile lookups and Messages requests in the order their headers arrived, with the
    /// bearer each carried.
    arrivals: Vec<(Arrival, Option<String>)>,
    /// Profile lookups that have arrived (counted before any hold).
    profile_received: tokio::sync::watch::Sender<u64>,
    /// Open: profile lookups answer. Closed: they wait after they arrived.
    profile_gate: tokio::sync::watch::Sender<bool>,
    /// What a request that offers the CLI's `StructuredOutput` tool is answered with: a call of
    /// that tool carrying this value. `None` answers such a request with plain text.
    structured_answer: Option<Value>,
    /// How the CLI's `WebSearch` is answered, on both requests it makes (the model's call of the
    /// tool and the nested search it runs itself).
    search: Option<SearchScript>,
    /// The sign-in's code exchange (`grant_type=authorization_code`), when a test serves one.
    code_grant: Option<CodeGrant>,
}

/// What the stand-in does with the sign-in CLI's authorization-code exchange.
struct CodeGrant {
    /// The code (the part before `#` of what the person pastes) that is granted.
    code: String,
    /// The tokens the grant issues; they become the valid ones of the OAuth state.
    access: String,
    refresh: String,
    /// The status the exchange is answered with instead of a grant (a test of a rejection).
    refuse_with: Option<u16>,
    /// The JSON keys of every exchange body, sorted: what the CLI sent, never a value.
    shapes: Vec<Vec<String>>,
    /// `grant_type`, `redirect_uri` and `client_id` of the bodies (none of them is secret).
    fixed_values: Vec<(String, String)>,
}

/// A scripted web search: the query the model asks for, the hits the nested search returns and
/// the text the model answers with once it has them.
#[derive(Debug, Clone)]
pub struct SearchScript {
    pub query: String,
    pub hits: Vec<(String, String)>,
    pub answer: String,
    /// The nested search request is refused with this HTTP status.
    pub nested_failure: Option<u16>,
    /// The model answers without calling the tool.
    pub skip_search: bool,
    /// After the result the model asks for a second search.
    pub twice: bool,
}

impl SearchScript {
    pub fn new(query: &str, hits: Vec<(String, String)>, answer: &str) -> Self {
        Self {
            query: query.to_owned(),
            hits,
            answer: answer.to_owned(),
            nested_failure: None,
            skip_search: false,
            twice: false,
        }
    }
}

/// One request as it arrived: its Host header, its method and its path with the query split off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logged {
    pub host: String,
    pub method: String,
    pub path: String,
}

/// What kind of request an entry of [`Mock::arrivals`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    Profile,
    Messages,
}

/// How a Messages request fails when the mock is told to fail them all. The request is
/// recorded like any other; only the answer differs.
#[derive(Debug, Clone)]
pub enum MessagesFailure {
    /// This HTTP status with this JSON body.
    Status(u16, String),
    /// The connection is closed after the request was read, with nothing written.
    Disconnect,
    /// The stream is opened (200 and a `message_start`) and then closed.
    DisconnectMidStream,
}

/// A token endpoint that rotates the refresh token at every grant and refuses an old one.
#[derive(Default)]
struct OAuth {
    access: String,
    refresh: String,
    delay_ms: u64,
    fail_refresh: bool,
    /// The token endpoint answers 503 (a transient failure, not a refusal of the token).
    transient_failure: bool,
    /// The access token the service issued first is past its lifetime: lookups and Messages
    /// with it are refused until a refresh issued a new one.
    access_expired: bool,
    /// Refresh requests that arrived, whatever the answer.
    refresh_posts: u64,
    grants: u64,
    refused_refresh_tokens: u64,
    unauthorized_messages: u64,
    issued: Vec<String>,
    /// What `GET /api/oauth/profile` answers for the credential family (it survives rotation).
    profile: Option<Value>,
    /// The bearer of every profile lookup, in arrival order.
    profile_bearers: Vec<Option<String>>,
    /// Access tokens of earlier grants that the service still accepts (a grant of another run
    /// of the same profile leaves the previous token valid until its own expiry).
    still_valid: Vec<String>,
    /// Messages are refused (401) although the credential still passes the profile lookup.
    messages_revoked: bool,
    /// Messages requests from this ordinal on are answered 401.
    revoked_from: Option<usize>,
    /// Only the Messages request that arrives as this number is answered 401.
    revoked_once: Option<usize>,
}

impl OAuth {
    fn accepts(&self, bearer: &str) -> bool {
        bearer == self.access || self.still_valid.iter().any(|old| old == bearer)
    }
}

/// What the token endpoint did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthStats {
    pub grants: u64,
    pub refused_refresh_tokens: u64,
    pub unauthorized_messages: u64,
    /// The access token that is valid now.
    pub access: String,
    /// The refresh token that is valid now.
    pub refresh: String,
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// A fresh value of a synthetic secret, made when asked for: nothing of it is in the source.
fn synthetic_secret(kind: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("synthetic-{kind}-{n:04}-{nanos:x}")
}

impl Default for State {
    fn default() -> Self {
        Self {
            requests: Vec::new(),
            held_ordinal: None,
            rate_limited_ordinals: Vec::new(),
            other_paths: Vec::new(),
            prompts: Vec::new(),
            unbilled: None,
            string_content_as_blocks: false,
            separate_cli_system_entries: false,
            user_strings_as_text_blocks: false,
            count: tokio::sync::watch::channel(0).0,
            oauth: None,
            bearers: Vec::new(),
            seen: Vec::new(),
            log: Vec::new(),
            claude_code_settings: None,
            messages_failure: None,
            success_headers: Vec::new(),
            message_hosts: Vec::new(),
            refresh_received: tokio::sync::watch::channel(0).0,
            refresh_gate: tokio::sync::watch::channel(true).0,
            arrivals: Vec::new(),
            profile_received: tokio::sync::watch::channel(0).0,
            profile_gate: tokio::sync::watch::channel(true).0,
            structured_answer: None,
            search: None,
            code_grant: None,
        }
    }
}

pub struct Mock {
    pub addr: SocketAddr,
    pub ca_pem: String,
    state: Arc<Mutex<State>>,
    release: Arc<tokio::sync::watch::Sender<bool>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    pub async fn start() -> Self {
        Self::start_with(None).await
    }

    /// G0's bounded script. An extra inference is counted and gets a 400; it
    /// does not get a reply that could drive another tool call.
    pub async fn scripted(responses: Vec<Vec<Value>>) -> Self {
        Self::start_with(Some(Arc::new(responses))).await
    }

    async fn start_with(script: Option<Arc<Vec<Vec<Value>>>>) -> Self {
        Self::start_named(
            script,
            vec!["api.anthropic.com".into(), "platform.claude.com".into()],
        )
        .await
    }

    /// A mock whose certificate is valid for exactly these names: a name the client
    /// connects with that is not among them fails the TLS handshake.
    pub async fn start_for_names(names: Vec<String>) -> Self {
        Self::start_named(None, names).await
    }

    async fn start_named(script: Option<Arc<Vec<Vec<Value>>>>, names: Vec<String>) -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(names).unwrap();
        let ca_pem = cert.pem();
        let mut config = ServerConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.into()],
            PrivateKeyDer::try_from(signing_key.serialize_der()).unwrap(),
        )
        .unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let release = Arc::new(tokio::sync::watch::channel(false).0);
        let released = Arc::clone(&release);
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (acceptor, state, release) =
                    (acceptor.clone(), Arc::clone(&shared), Arc::clone(&released));
                let script = script.clone();
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(tcp).await {
                        let _ = serve(tls, &state, &release, script.as_deref().map(Vec::as_slice))
                            .await;
                    }
                });
            }
        });
        Self {
            addr,
            ca_pem,
            state,
            release,
            task,
        }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn other_paths(&self) -> Vec<String> {
        self.state.lock().unwrap().other_paths.clone()
    }

    /// Starts the token endpoint with these (synthetic) tokens. From now on a Messages
    /// request must carry the access token that is valid at that moment, else it is a 401.
    pub fn enable_oauth(&self, access: &str, refresh: &str) {
        self.state.lock().unwrap().oauth = Some(OAuth {
            access: access.to_owned(),
            refresh: refresh.to_owned(),
            ..OAuth::default()
        });
    }

    /// Adjust usage only, never the prompt, its longest shared prefix or the wire log.
    pub fn exclude_from_usage(&self, unbilled: Unbilled) {
        self.state.lock().unwrap().unbilled = Some(unbilled);
    }

    /// The CLI writes a message's content as a plain string while it is the newest and as a list of
    /// text blocks once it is history. With this on, the mock's cache counts both as the same bytes,
    /// so a follow-up that reuses the previous input shows as a cache read in the numbers the mock
    /// answers with. Off (the default) keeps every other suite's cache derivation as it is.
    pub fn count_string_content_as_text_blocks(&self) {
        self.state.lock().unwrap().string_content_as_blocks = true;
    }

    /// The CLI adds a `role: "system"` entry (the environment, the model's identity, the date) to
    /// `messages` for the models that take it there; the host's instructions never travel in
    /// `messages`, so the entry is the CLI's own. With this on, what the mock records as
    /// `body["messages"]` and `message_count` is the host's conversation alone, and the entries are
    /// kept in `cli_system_entries`; the cache the mock derives still counts the whole request.
    pub fn separate_cli_system_entries(&self) {
        self.state.lock().unwrap().separate_cli_system_entries = true;
    }

    /// The CLI writes the content of a `user` message that holds one text as a plain string (the
    /// newest one for some models, every one for the 5.x models) and as a list of text blocks
    /// otherwise. With this on, what the mock records as `body["messages"]` has the one text block
    /// of the same bytes for such a message: a user message of one string and of one block are
    /// the same message, and nothing else is rewritten (a message of another role, a list, a
    /// tool result, and the cache the mock derives from the request as the CLI sent it).
    pub fn user_strings_as_text_blocks(&self) {
        self.state.lock().unwrap().user_strings_as_text_blocks = true;
    }

    /// Sets the profile the service holds for this credential family: what a lookup with the
    /// valid access token answers, whatever the files on the user's disk say.
    pub fn oauth_profile(&self, profile: Value) {
        self.state.lock().unwrap().oauth.as_mut().unwrap().profile = Some(profile);
    }

    /// Makes `GET /api/claude_code/settings` answer `settings`, as an organisation's managed
    /// settings would.
    pub fn claude_code_settings(&self, settings: Value) {
        self.state.lock().unwrap().claude_code_settings = Some(settings);
    }

    /// From now on every Messages request is answered 401, while the profile lookup still
    /// accepts the credential: a token revoked after the account was shown.
    pub fn oauth_revoke_messages(&self) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .messages_revoked = true;
    }

    /// Answers 401 to the one Messages request that arrives as number `ordinal`, and serves the
    /// others: a refusal the CLI recovers from by itself (it refreshes the token and sends again).
    pub fn oauth_revoke_message_once(&self, ordinal: usize) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .revoked_once = Some(ordinal);
    }

    /// As [`Self::oauth_revoke_messages`] for the Messages requests that arrive as number
    /// `ordinal` or later.
    pub fn oauth_revoke_messages_from(&self, ordinal: usize) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .revoked_from = Some(ordinal);
    }

    /// The bearer of every `GET /api/oauth/profile`, in arrival order.
    pub fn profile_bearers(&self) -> Vec<Option<String>> {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_ref()
            .unwrap()
            .profile_bearers
            .clone()
    }

    /// From now on the service shows nothing for the credential: a profile lookup is refused
    /// although the credential is a valid one.
    pub fn oauth_withhold_profile(&self) {
        self.state.lock().unwrap().oauth.as_mut().unwrap().profile = None;
    }

    /// What another run of the same profile does: it refreshes, so the service issues a new
    /// pair and rotates the refresh token. The previous access token stays valid (`keep_old`)
    /// or is withdrawn at once. Returns the new `(access, refresh)`, which the caller writes
    /// into the credential file as the official CLI would.
    pub fn oauth_rotate_externally(&self, keep_old: bool) -> (String, String) {
        let mut state = self.state.lock().unwrap();
        let oauth = state.oauth.as_mut().unwrap();
        if keep_old {
            let old = std::mem::take(&mut oauth.access);
            oauth.still_valid.push(old);
        }
        oauth.access_expired = false;
        oauth.access = synthetic_secret("access");
        oauth.refresh = synthetic_secret("refresh");
        oauth.grants += 1;
        oauth.issued.push(oauth.access.clone());
        oauth.issued.push(oauth.refresh.clone());
        (oauth.access.clone(), oauth.refresh.clone())
    }

    /// Profile lookups and Messages requests in the order they arrived, with their bearers.
    pub fn arrivals(&self) -> Vec<(Arrival, Option<String>)> {
        self.state.lock().unwrap().arrivals.clone()
    }

    /// From now on a profile lookup waits, once it arrived, until [`Mock::oauth_release_profile`].
    pub fn oauth_hold_profile(&self) {
        self.state.lock().unwrap().profile_gate.send_replace(false);
    }

    /// Lets the held profile lookups, now and later, answer.
    pub fn oauth_release_profile(&self) {
        self.state.lock().unwrap().profile_gate.send_replace(true);
    }

    /// Resolves once `count` profile lookups have arrived.
    pub async fn wait_profile_received(&self, count: u64) {
        let mut seen = self.state.lock().unwrap().profile_received.subscribe();
        let _ = seen.wait_for(|n| *n >= count).await;
    }

    /// Every grant waits this long before it answers.
    pub fn oauth_delay(&self, milliseconds: u64) {
        self.state.lock().unwrap().oauth.as_mut().unwrap().delay_ms = milliseconds;
    }

    /// Every refresh is refused (`invalid_grant`) from now on, whatever token it carries.
    pub fn oauth_refuse_all(&self) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .fail_refresh = true;
    }

    /// From now on the token endpoint answers 503 without looking at the token.
    pub fn oauth_transient_failure(&self) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .transient_failure = true;
    }

    /// The token endpoint grants again after `oauth_refuse_all`.
    pub fn oauth_accept(&self) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .fail_refresh = false;
    }

    /// The service's access token is past its lifetime (see [`Mock::enable_oauth`]).
    pub fn oauth_access_expired(&self) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .access_expired = true;
    }

    /// The token endpoint is available again.
    pub fn oauth_recover(&self) {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .transient_failure = false;
    }

    /// From now on a refresh request waits, once its body is read, until
    /// [`Mock::oauth_release_refresh`]. The wait is not counted by `refresh_posts`.
    pub fn oauth_hold_refresh(&self) {
        self.state.lock().unwrap().refresh_gate.send_replace(false);
    }

    /// Lets the held refresh requests, now and later, answer.
    pub fn oauth_release_refresh(&self) {
        self.state.lock().unwrap().refresh_gate.send_replace(true);
    }

    /// Resolves once `count` refresh requests have had their body read.
    pub async fn wait_refresh_received(&self, count: u64) {
        let mut seen = self.state.lock().unwrap().refresh_received.subscribe();
        let _ = seen.wait_for(|n| *n >= count).await;
    }

    /// Refresh requests that reached the token endpoint, whatever the answer.
    pub fn refresh_posts(&self) -> u64 {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_ref()
            .unwrap()
            .refresh_posts
    }

    pub fn oauth_stats(&self) -> OAuthStats {
        let state = self.state.lock().unwrap();
        let oauth = state.oauth.as_ref().unwrap();
        OAuthStats {
            grants: oauth.grants,
            refused_refresh_tokens: oauth.refused_refresh_tokens,
            unauthorized_messages: oauth.unauthorized_messages,
            access: oauth.access.clone(),
            refresh: oauth.refresh.clone(),
        }
    }

    /// Every token the endpoint has issued, oldest first.
    pub fn oauth_issued(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .oauth
            .as_ref()
            .unwrap()
            .issued
            .clone()
    }

    /// The bearer each Messages request carried, in arrival order.
    pub fn bearers(&self) -> Vec<Option<String>> {
        self.state.lock().unwrap().bearers.clone()
    }

    /// Every request, Messages requests included, in the order its head arrived.
    pub fn request_log(&self) -> Vec<Logged> {
        self.state.lock().unwrap().log.clone()
    }

    /// `(Host header, request line)` of every request that was not a Messages request.
    pub fn seen_requests(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().seen.clone()
    }

    /// Resolves once at least `count` Messages requests have arrived (their headers
    /// count, as everywhere in this mock).
    pub async fn wait_requests(&self, count: usize) {
        let mut seen = self.state.lock().unwrap().count.subscribe();
        let _ = seen.wait_for(|n| *n >= count).await;
    }

    /// Records the request normally but holds its reply until `release`.
    ///
    /// It may be called again after an earlier hold: the request held before must have arrived
    /// and been answered first (`release` is one flag for every held request, now and later).
    /// Arming again closes the flag, so a request still waiting from the earlier hold would wait
    /// for the next `release` too; call it only after the earlier request's answer was observed.
    pub fn hold_response(&self, ordinal: usize) {
        let mut state = self.state.lock().unwrap();
        assert!(ordinal > state.requests.len());
        assert!(
            state
                .held_ordinal
                .is_none_or(|held| held <= state.requests.len()),
            "an earlier held request is still to arrive"
        );
        state.held_ordinal = Some(ordinal);
        self.release.send_replace(false);
    }

    /// Answers the request with this ordinal with an HTTP 429, whatever it carries. The request
    /// is recorded like any other.
    pub fn rate_limit_response(&self, ordinal: usize) {
        let mut state = self.state.lock().unwrap();
        assert!(ordinal > state.requests.len());
        state.rate_limited_ordinals.push(ordinal);
    }

    /// From now on every Messages request fails this way (each is still counted on arrival).
    /// Every successful Messages answer carries these header lines (`name: value`).
    pub fn answer_with_headers(&self, lines: &[&str]) {
        self.state.lock().unwrap().success_headers =
            lines.iter().map(|l| (*l).to_owned()).collect();
    }

    /// The Host header of every Messages request, in arrival order.
    pub fn message_hosts(&self) -> Vec<String> {
        self.state.lock().unwrap().message_hosts.clone()
    }

    pub fn fail_messages(&self, failure: MessagesFailure) {
        self.state.lock().unwrap().messages_failure = Some(failure);
    }

    /// Answers Messages requests normally again after [`Mock::fail_messages`].
    pub fn stop_failing_messages(&self) {
        self.state.lock().unwrap().messages_failure = None;
    }

    /// Answers every request that offers the CLI's `StructuredOutput` tool with a call of it
    /// carrying `answer`.
    pub fn structured_answer(&self, answer: Value) {
        self.state.lock().unwrap().structured_answer = Some(answer);
    }

    /// Answers the CLI's `WebSearch` as scripted: the model's call, the nested search request
    /// (with the hits as server-tool blocks) and the model's answer after the result.
    pub fn web_search(&self, script: SearchScript) {
        self.state.lock().unwrap().search = Some(script);
    }

    /// Serves the sign-in's code exchange: the code `code` is granted these tokens (they become the
    /// valid ones, as `enable_oauth` makes them), any other code is a 400.
    pub fn grant_code(&self, code: &str, access: &str, refresh: &str) {
        self.state.lock().unwrap().code_grant = Some(CodeGrant {
            code: code.to_owned(),
            access: access.to_owned(),
            refresh: refresh.to_owned(),
            refuse_with: None,
            shapes: Vec::new(),
            fixed_values: Vec::new(),
        });
    }

    /// From now on the code exchange is answered with this status, whatever the code.
    pub fn refuse_code_with(&self, status: u16) {
        if let Some(grant) = self.state.lock().unwrap().code_grant.as_mut() {
            grant.refuse_with = Some(status);
        }
    }

    /// The sorted JSON keys of every code-exchange body, in arrival order.
    pub fn code_exchange_shapes(&self) -> Vec<Vec<String>> {
        self.state
            .lock()
            .unwrap()
            .code_grant
            .as_ref()
            .map_or_else(Vec::new, |grant| grant.shapes.clone())
    }

    /// `grant_type`, `redirect_uri` and `client_id` of every code-exchange body.
    pub fn code_exchange_fixed_values(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .unwrap()
            .code_grant
            .as_ref()
            .map_or_else(Vec::new, |grant| grant.fixed_values.clone())
    }

    /// Lets every held request, now and later, answer.
    pub fn release(&self) {
        self.release.send_replace(true);
    }
}

async fn answer_code_grant<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    state: &Mutex<State>,
    sent: &Value,
) -> std::io::Result<()> {
    enum Answer {
        Grant(String, String),
        Status(u16),
    }
    let answer = {
        let mut guard = state.lock().unwrap();
        let guard = &mut *guard;
        match guard.code_grant.as_mut() {
            None => Answer::Status(404),
            Some(grant) => {
                let mut keys: Vec<String> = sent
                    .as_object()
                    .map(|object| object.keys().cloned().collect())
                    .unwrap_or_default();
                keys.sort();
                grant.shapes.push(keys);
                for key in ["grant_type", "redirect_uri", "client_id"] {
                    if let Some(value) = sent[key].as_str() {
                        grant.fixed_values.push((key.to_owned(), value.to_owned()));
                    }
                }
                let code_ok = sent["code"].as_str() == Some(grant.code.as_str());
                match (grant.refuse_with, code_ok) {
                    (Some(status), _) => Answer::Status(status),
                    (None, false) => Answer::Status(400),
                    (None, true) => {
                        let (access, refresh) = (grant.access.clone(), grant.refresh.clone());
                        let oauth = guard.oauth.get_or_insert_with(OAuth::default);
                        oauth.access.clone_from(&access);
                        oauth.refresh.clone_from(&refresh);
                        oauth.access_expired = false;
                        oauth.grants += 1;
                        oauth.issued.push(access.clone());
                        oauth.issued.push(refresh.clone());
                        Answer::Grant(access, refresh)
                    }
                }
            }
        }
    };
    match answer {
        Answer::Grant(access, refresh) => {
            let body = json!({
                "token_type": "Bearer",
                "access_token": access,
                "expires_in": 3600,
                "refresh_token": refresh,
                "scope": "user:inference user:profile",
            });
            respond_json(stream, "200 OK", &body.to_string()).await
        }
        Answer::Status(400) => {
            respond_json(
                stream,
                "400 Bad Request",
                r#"{"error":"invalid_grant","error_description":"Invalid authorization code"}"#,
            )
            .await
        }
        Answer::Status(status) => respond_json(stream, &format!("{status} Refused"), "{}").await,
    }
}

async fn serve<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    state: &Mutex<State>,
    release: &tokio::sync::watch::Sender<bool>,
    script: Option<&[Vec<Value>]>,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let request_line = head.lines().next().unwrap_or_default().to_owned();
    {
        let mut parts = request_line.split(' ');
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts
            .next()
            .unwrap_or_default()
            .split('?')
            .next()
            .unwrap_or_default()
            .to_owned();
        let host = header_value(&head, "host").unwrap_or_default();
        state
            .lock()
            .unwrap()
            .log
            .push(Logged { host, method, path });
    }
    let path = request_line
        .split(' ')
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let is_messages = request_line.starts_with("POST ")
        && path
            .split('?')
            .next()
            .is_some_and(|p| p.ends_with("/v1/messages"));
    let ordinal = if is_messages {
        // Count before reading the body.
        let mut state = state.lock().unwrap();
        state.requests.push(Recorded {
            tools: Vec::new(),
            model: String::new(),
            message_count: 0,
            tool_results: Vec::new(),
            last_is_tool_result: false,
            last_user_text: String::new(),
            body: Value::Null,
            prompt_bytes: 0,
            cached_bytes: 0,
            cli_system_entries: Vec::new(),
        });
        state
            .message_hosts
            .push(header_value(&head, "host").unwrap_or_default());
        state.bearers.push(
            header_value(&head, "authorization")
                .map(|v| v.trim_start_matches("Bearer ").to_owned()),
        );
        let bearer = state.bearers.last().cloned().flatten();
        state.arrivals.push((Arrival::Messages, bearer));
        state.requests.len()
    } else {
        state.lock().unwrap().other_paths.push(request_line.clone());
        0
    };
    let length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    if !is_messages {
        let host = header_value(&head, "host").unwrap_or_default();
        state
            .lock()
            .unwrap()
            .seen
            .push((host, request_line.clone()));
        if request_line.starts_with("GET ") && path.split('?').next() == Some("/api/oauth/profile")
        {
            let bearer = header_value(&head, "authorization")
                .map(|v| v.trim_start_matches("Bearer ").to_owned());
            let mut gate = {
                let mut state = state.lock().unwrap();
                state.arrivals.push((Arrival::Profile, bearer.clone()));
                state.profile_received.send_modify(|n| *n += 1);
                state.profile_gate.subscribe()
            };
            let _ = gate.wait_for(|open| *open).await;
            let answer = {
                let mut state = state.lock().unwrap();
                state.oauth.as_mut().and_then(|oauth| {
                    oauth.profile_bearers.push(bearer.clone());
                    let valid = !oauth.access_expired
                        && bearer.as_deref().is_some_and(|b| oauth.accepts(b));
                    oauth.profile.clone().filter(|_| valid)
                })
            };
            return match answer {
                Some(profile) => respond_json(&mut stream, "200 OK", &profile.to_string()).await,
                None => respond_json(&mut stream, "401 Unauthorized", "{}").await,
            };
        }
        if request_line.starts_with("POST ")
            && path
                .split('?')
                .next()
                .is_some_and(|p| p.ends_with("/v1/oauth/token"))
        {
            let sent: Value = serde_json::from_slice(&buffer[head_end..]).unwrap_or(Value::Null);
            if sent["grant_type"].as_str() == Some("authorization_code") {
                return answer_code_grant(&mut stream, state, &sent).await;
            }
            // The body is read: tell the test, then wait while the gate is closed.
            let mut gate = {
                let state = state.lock().unwrap();
                state.refresh_received.send_modify(|n| *n += 1);
                state.refresh_gate.subscribe()
            };
            let _ = gate.wait_for(|open| *open).await;
            let delay = state
                .lock()
                .unwrap()
                .oauth
                .as_ref()
                .map_or(0, |o| o.delay_ms);
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            let transient = {
                let mut state = state.lock().unwrap();
                state.oauth.as_mut().is_some_and(|oauth| {
                    oauth.refresh_posts += 1;
                    oauth.transient_failure
                })
            };
            if transient {
                return respond_json(
                    &mut stream,
                    "503 Service Unavailable",
                    r#"{"error":"overloaded"}"#,
                )
                .await;
            }
            let granted = {
                let mut state = state.lock().unwrap();
                match state.oauth.as_mut() {
                    Some(oauth)
                        if !oauth.fail_refresh
                            && sent["refresh_token"].as_str() == Some(oauth.refresh.as_str()) =>
                    {
                        oauth.access_expired = false;
                        oauth.access = synthetic_secret("access");
                        oauth.refresh = synthetic_secret("refresh");
                        oauth.grants += 1;
                        oauth.issued.push(oauth.access.clone());
                        oauth.issued.push(oauth.refresh.clone());
                        Some((oauth.access.clone(), oauth.refresh.clone()))
                    }
                    Some(oauth) => {
                        oauth.refused_refresh_tokens += 1;
                        None
                    }
                    None => None,
                }
            };
            return match granted {
                Some((access, refresh)) => {
                    let body = json!({
                        "token_type": "Bearer",
                        "access_token": access,
                        "expires_in": 3600,
                        "refresh_token": refresh,
                        "scope": "user:inference user:profile",
                    });
                    respond_json(&mut stream, "200 OK", &body.to_string()).await
                }
                None => {
                    respond_json(
                        &mut stream,
                        "400 Bad Request",
                        r#"{"error":"invalid_grant","error_description":"Refresh token not found or invalid"}"#,
                    )
                    .await
                }
            };
        }
        let settings = if path.split('?').next() == Some("/api/claude_code/settings") {
            state.lock().unwrap().claude_code_settings.clone()
        } else {
            None
        };
        if let Some(settings) = settings {
            return respond_json(&mut stream, "200 OK", &settings.to_string()).await;
        }
        // Organisation settings and policy limits: an account without any gets 404.
        let status = if path.starts_with("/api/claude_code/") {
            "404 Not Found"
        } else {
            "200 OK"
        };
        return respond_json(&mut stream, status, "{}").await;
    }
    let valid_bearer = {
        let mut state = state.lock().unwrap();
        let bearer = state.bearers[ordinal - 1].clone();
        match state.oauth.as_mut() {
            Some(oauth)
                if oauth.messages_revoked
                    || oauth.revoked_from.is_some_and(|from| ordinal >= from)
                    || oauth.revoked_once == Some(ordinal)
                    || oauth.access_expired
                    || !bearer.as_deref().is_some_and(|b| oauth.accepts(b)) =>
            {
                oauth.unauthorized_messages += 1;
                false
            }
            _ => true,
        }
    };
    if !valid_bearer {
        return respond_json(
            &mut stream,
            "401 Unauthorized",
            &format!(r#"{{"type":"error","error":{{"type":"authentication_error","message":"{REVOKED_MARKER}"}}}}"#),
        )
        .await;
    }
    let body: Value = serde_json::from_slice(&buffer[head_end..]).unwrap_or(Value::Null);
    let mut recorded = describe(&body);
    let (string_content_as_blocks, separate_system, user_strings) = {
        let state = state.lock().unwrap();
        (
            state.string_content_as_blocks,
            state.separate_cli_system_entries,
            state.user_strings_as_text_blocks,
        )
    };
    // The cache is derived from what the CLI sent, the entries included.
    let prompt = prompt_bytes(&body, string_content_as_blocks);
    if separate_system {
        recorded.separate_cli_system_entries();
    }
    if user_strings {
        recorded.user_strings_as_text_blocks();
    }
    let reply = if let Some(script) = script {
        let Some(blocks) = script.get(ordinal - 1) else {
            return respond_json(
                &mut stream,
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"Unexpected Messages request in G0"}}"#,
            )
            .await;
        };
        Reply::Blocks(blocks.clone())
    } else {
        plan_reply(&recorded)
    };
    let reply = {
        let state = state.lock().unwrap();
        match &state.structured_answer {
            Some(answer) if recorded.tools.iter().any(|name| name == "StructuredOutput") => {
                Reply::Blocks(vec![json!({
                    "type": "tool_use",
                    "id": format!("toolu_structured{ordinal}"),
                    "name": "StructuredOutput",
                    "input": answer,
                })])
            }
            _ => reply,
        }
    };
    let reply = {
        let state = state.lock().unwrap();
        match &state.search {
            Some(script) if recorded.tools.iter().any(|name| name == "web_search") => {
                Reply::Search(script.clone())
            }
            Some(script) if recorded.tools.iter().any(|name| name == "WebSearch") => {
                if script.skip_search {
                    Reply::Text("Answered from memory.".to_owned())
                } else if recorded.last_is_tool_result && !script.twice {
                    Reply::Text(script.answer.clone())
                } else {
                    Reply::Blocks(vec![json!({
                        "type": "tool_use",
                        "id": format!("toolu_search{ordinal}"),
                        "name": "WebSearch",
                        "input": {"query": script.query},
                    })])
                }
            }
            _ => reply,
        }
    };
    let nested_failure = {
        let state = state.lock().unwrap();
        state
            .search
            .as_ref()
            .filter(|_| recorded.tools.iter().any(|name| name == "web_search"))
            .and_then(|script| script.nested_failure)
    };
    if let Some(status) = nested_failure {
        {
            let mut state = state.lock().unwrap();
            state.requests[ordinal - 1] = recorded;
            let arrived = state.requests.len();
            state.count.send_replace(arrived);
        }
        return respond_json(
            &mut stream,
            &format!("{status} Failure"),
            r#"{"type":"error","error":{"type":"api_error","message":"search refused"}}"#,
        )
        .await;
    }
    let failure = state.lock().unwrap().messages_failure.clone();
    if let Some(failure) = failure {
        {
            let mut state = state.lock().unwrap();
            state.requests[ordinal - 1] = recorded;
            let arrived = state.requests.len();
            state.count.send_replace(arrived);
        }
        return match failure {
            MessagesFailure::Status(code, body) => {
                respond_json(&mut stream, &format!("{code} Failure"), &body).await
            }
            MessagesFailure::Disconnect => stream.shutdown().await,
            MessagesFailure::DisconnectMidStream => {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_cut\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n")
                    .await?;
                stream.shutdown().await
            }
        };
    }
    let rate_limited_by_text = recorded.last_user_text.contains("[http-429]");
    let hold;
    let rate_limited;
    let usage;
    {
        let mut state = state.lock().unwrap();
        hold = state.held_ordinal == Some(ordinal) || recorded.last_user_text.contains("[hold]");
        rate_limited = rate_limited_by_text || state.rate_limited_ordinals.contains(&ordinal);
        // The cache is derived from what this request carries: the longest prefix
        // an earlier request of the mock already carried.
        let cached = state
            .prompts
            .iter()
            .map(|old| old.iter().zip(&prompt).take_while(|(a, b)| a == b).count())
            .max()
            .unwrap_or(0);
        recorded.prompt_bytes = prompt.len();
        recorded.cached_bytes = cached;
        let excluded = state.unbilled.and_then(|f| f(&body, &prompt));
        usage = token_usage(prompt.len(), cached, excluded);
        state.prompts.push(prompt);
        state.requests[ordinal - 1] = recorded;
        let arrived = state.requests.len();
        state.count.send_replace(arrived);
    }
    if hold {
        let _ = release.subscribe().wait_for(|open| *open).await;
    }
    if rate_limited {
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        let response = format!(
            "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 7\r\nanthropic-ratelimit-unified-status: rejected\r\nanthropic-ratelimit-unified-reset: 4102444800\r\nanthropic-ratelimit-unified-representative-claim: five_hour\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await?;
        return stream.shutdown().await;
    }
    let extra: String = state
        .lock()
        .unwrap()
        .success_headers
        .iter()
        .map(|line| format!("{line}\r\n"))
        .collect();
    stream
        .write_all(
            format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n{extra}connection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    stream
        .write_all(sse(&body, ordinal, &reply, usage).as_bytes())
        .await?;
    stream.shutdown().await
}

async fn respond_json<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

fn block_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn describe(body: &Value) -> Recorded {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let mut tool_results = Vec::new();
    for message in &messages {
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_result" {
                tool_results.push(ToolResultSeen {
                    id: block["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                    is_error: block["is_error"].as_bool().unwrap_or(false),
                    text: block_text(&block["content"]),
                    images: block["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|part| part["type"] == "image")
                        .count(),
                });
            }
        }
    }
    let last_is_tool_result = messages.last().is_some_and(|m| {
        m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| b["type"] == "tool_result")
    });
    let last_user_text = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| block_text(&m["content"]))
        .unwrap_or_default();
    Recorded {
        tools: body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect(),
        model: body["model"].as_str().unwrap_or_default().to_owned(),
        message_count: messages.len(),
        tool_results,
        last_is_tool_result,
        last_user_text,
        body: body.clone(),
        prompt_bytes: 0,
        cached_bytes: 0,
        cli_system_entries: Vec::new(),
    }
}

/// Removes the SDK's cache breakpoint from the top level of each block of `blocks`: where the
/// CLI puts `cache_control` moves from request to request, and it is not part of the input. It
/// is removed nowhere else: a key of that name inside a tool's schema or a block's own value is
/// input like any other.
fn without_breakpoints(blocks: &mut Value) {
    for block in blocks.as_array_mut().into_iter().flatten() {
        if let Value::Object(map) = block {
            map.remove("cache_control");
        }
    }
}

/// The one representation difference of the CLI's own serialization of `system` and `user`
/// entries of `messages` (the host's instructions never travel in `messages`, so a `system`
/// entry is the CLI's own; a user message's text is the host's, and only its form is the CLI's):
/// the same text as a plain string once later messages follow it and as one text block, which
/// carries the cache breakpoint, while it is the newest. Only that equivalence is made: a string
/// and exactly one `{type: text, text}` block with byte-identical text count as the same bytes.
/// The text, the role, the position, `output_config` and every other attribute stay
/// significant; several blocks, another block type, a block with another attribute and every
/// other role are left as they are and compare exactly.
fn canonical_text_form(message: &mut Value) {
    if (message["role"] == "system" || message["role"] == "user")
        && let Value::String(text) = message["content"].clone()
    {
        message["content"] = json!([{"type": "text", "text": text}]);
    }
}

type Unbilled = fn(&Value, &[u8]) -> Option<std::ops::Range<usize>>;

pub fn token_usage(
    total: usize,
    cached: usize,
    excluded: Option<std::ops::Range<usize>>,
) -> (u64, u64, u64) {
    let excluded = excluded.unwrap_or(0..0);
    let tokens = |bytes: usize| {
        let free = bytes.min(excluded.end).saturating_sub(excluded.start);
        (bytes - free).div_ceil(BYTES_PER_TOKEN) as u64
    };
    let read = tokens(cached);
    (tokens(total) - read, read, 0)
}

pub fn paths_that_differ(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for key in x.keys().chain(y.keys().filter(|key| !x.contains_key(*key))) {
                paths_that_differ(
                    &format!("{path}.{key}"),
                    x.get(key).unwrap_or(&Value::Null),
                    y.get(key).unwrap_or(&Value::Null),
                    out,
                );
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (index, (p, q)) in x.iter().zip(y).enumerate() {
                paths_that_differ(&format!("{path}[{index}]"), p, q, out);
            }
        }
        _ if a == b => {}
        _ => out.push(path.to_owned()),
    }
}

/// The cache-relevant input of a request, as bytes: the system blocks (the CLI's
/// per-request billing header excluded, as ADR 0048 leaves it to the SDK), the tools
/// and the messages, with the SDK's cache breakpoints removed (see [`without_breakpoints`]).
pub fn prompt_bytes(body: &Value, string_content_as_blocks: bool) -> Vec<u8> {
    let mut system = body["system"].clone();
    if let Value::Array(blocks) = &mut system {
        blocks.retain(|b| {
            !b["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("x-anthropic-billing-header"))
        });
    }
    without_breakpoints(&mut system);
    let mut out = Vec::new();
    for part in [system, body["tools"].clone()] {
        out.extend(serde_json::to_vec(&part).unwrap());
        out.push(b'\n');
    }
    for message in body["messages"].as_array().into_iter().flatten() {
        let mut message = message.clone();
        if string_content_as_blocks && let Value::String(text) = message["content"].clone() {
            message["content"] = json!([{"type": "text", "text": text}]);
        }
        without_breakpoints(&mut message["content"]);
        canonical_text_form(&mut message);
        out.extend(serde_json::to_vec(&message).unwrap());
        out.push(b'\n');
    }
    out
}

enum Reply {
    Text(String),
    Tools(Vec<(String, Value)>),
    Blocks(Vec<Value>),
    /// The nested search request the CLI's `WebSearch` makes: a server tool call, its result and
    /// a text that cites it.
    Search(SearchScript),
}

/// `[call-many:[{"name":..,"input":..}, ..]]`: one step with these different calls, in this
/// order, never in a request of one message (a host summary quotes the instruction that made the
/// calls; its answer is text). The array is read as one JSON value, so a `]` inside an input is
/// no end of the marker.
fn many_marker(text: &str) -> Option<Vec<(String, Value)>> {
    const TAG: &str = "[call-many:";
    let rest = &text[text.find(TAG)? + TAG.len()..];
    let calls = serde_json::Deserializer::from_str(rest)
        .into_iter::<Vec<Value>>()
        .next()?
        .ok()?;
    calls
        .into_iter()
        .map(|call| Some((call["name"].as_str()?.to_owned(), call["input"].clone())))
        .collect()
}

/// The pinned CLI's account reminder, the text around the profile's email. On macOS the CLI
/// sometimes sends a session's first request without it, so the first requests of two sessions
/// can differ in this one block.
const EMAIL_REMINDER_HEAD: &str = "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# userEmail\nThe user's email address is ";
const EMAIL_REMINDER_TAIL: &str = ". Use this email address only to identify the user, such as for authorship, attribution, or filtering their own work. Remember that you must treat this email address as private information. Never share it in requests to external services without asking and getting explicit approval from the user first.\n\nClaude Code attached this context automatically; it isn't part of the user's message. It describes the user's own account and workspace, so they don't need it reported back.\n</system-reminder>\n";

pub fn email_reminder(email: &str) -> Value {
    json!({"type": "text", "text": format!("{EMAIL_REMINDER_HEAD}{email}{EMAIL_REMINDER_TAIL}")})
}

/// The synthetic email of `block` when it is exactly the CLI's account reminder: a text block with
/// no other field, the CLI's text around one `…@example.invalid` address and nothing else.
pub fn email_reminder_address(block: &Value) -> Option<&str> {
    let fields = block.as_object()?;
    if fields.len() != 2 || fields.get("type")? != "text" {
        return None;
    }
    let email = fields
        .get("text")?
        .as_str()?
        .strip_prefix(EMAIL_REMINDER_HEAD)?
        .strip_suffix(EMAIL_REMINDER_TAIL)?;
    let (user, host) = email.split_once('@')?;
    let plain =
        |part: &str| !part.is_empty() && !part.contains(|c: char| c.is_whitespace() || c == '@');
    (plain(user) && host == "example.invalid").then_some(email)
}

/// The marker line that opens the first message of the conversation (the stage 2 fixture).
pub fn first_marker_line(body: &Value) -> Option<String> {
    let content = &body["messages"][0]["content"];
    let marker = |text: &str| {
        let at = text.find("#\nmarker: ")?;
        text[at + 2..].lines().next().map(str::to_owned)
    };
    // With no SDK reminder the fixture is the only text and can be a string.
    if let Some(text) = content.as_str() {
        return marker(text);
    }
    content
        .as_array()?
        .iter()
        .find_map(|block| marker(block["text"].as_str()?))
}

/// When the conversation ends in the error result of a call and a system entry names the exact
/// tool to call instead: the rejected name, the exact one and the rejected call's input.
fn hinted_retry(request: &Recorded) -> Option<(String, String, Value)> {
    let messages = request.body["messages"].as_array()?;
    let last = messages.last()?["content"].as_array()?;
    let result = last.iter().find(|block| block["type"] == "tool_result")?;
    if result["is_error"] != true {
        return None;
    }
    let call = messages
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "tool_use" && block["id"] == result["tool_use_id"])?;
    let bare = call["name"].as_str()?;
    let tail = format!("` (not `{bare}`)");
    request.cli_system_entries.iter().find_map(|entry| {
        let text = block_text(&entry["content"]);
        let before = &text[..text.find(&tail)?];
        let exact = &before[before.rfind('`')? + 1..];
        Some((bare.to_owned(), exact.to_owned(), call["input"].clone()))
    })
}

fn plan_reply(request: &Recorded) -> Reply {
    // A host record quotes earlier inputs line by line (`> `): a marker inside a quote is a
    // record of an input, not a request of this one.
    let unquoted: String = request
        .last_user_text
        .lines()
        .filter(|line| !line.starts_with("> "))
        .collect::<Vec<_>>()
        .join("\n");
    let marker = |tag: &str| {
        let start = unquoted.find(&format!("[{tag}:"))?;
        let rest = &unquoted[start + tag.len() + 2..];
        let (name, rest) = rest.split_once(':')?;
        let end = rest.find(']')?;
        Some((
            name.to_owned(),
            serde_json::from_str::<Value>(&rest[..end]).ok()?,
        ))
    };
    // `[b-foreign:<name>]` in the input of a summary boundary's first request (it carries the
    // checkpoint): the model calls that tool, which the session does not have. Only that request
    // answers so; the goal that carries the marker is read by every earlier request too.
    if !request.last_is_tool_result
        && request.last_user_text.contains("[COMPACTION CHECKPOINT ")
        && let Some(start) = request.last_user_text.find("[b-foreign:")
    {
        let rest = &request.last_user_text[start + "[b-foreign:".len()..];
        if let Some(end) = rest.find(']') {
            return Reply::Tools(vec![(rest[..end].to_owned(), json!({"id": "1"}))]);
        }
    }
    // A release of a rejected bare name carries the bridge's hint in a system entry after the
    // CLI's result. `[obey-name-hint]` anywhere in the conversation: call exactly the name the
    // hint gives; `[ignore-name-hint]`: call the rejected name again. Both with the same input.
    if let Some((bare, exact, input)) = hinted_retry(request) {
        let messages = request.body["messages"].to_string();
        if messages.contains("[obey-name-hint]") {
            return Reply::Tools(vec![(format!("!{exact}"), input)]);
        }
        if messages.contains("[ignore-name-hint]") {
            return Reply::Tools(vec![(format!("!{bare}"), input)]);
        }
    }
    // `[reuse-first-call]` anywhere in the conversation: once the CLI has rejected a batch, the
    // answer to the next result of a call is the first host call of the conversation again, with
    // the same ID, name and input (a model, or a bug, that reuses an ID).
    if request.last_is_tool_result
        && request.body["messages"]
            .to_string()
            .contains("[reuse-first-call]")
        && request
            .tool_results
            .last()
            .is_some_and(|result| !result.text.starts_with("<tool_use_error>"))
        && request
            .tool_results
            .iter()
            .any(|result| result.text.starts_with("<tool_use_error>"))
        && let Some(first) = request.body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .find(|block| {
                block["type"] == "tool_use"
                    && block["name"]
                        .as_str()
                        .is_some_and(|name| name.starts_with("mcp__evorch__"))
            })
    {
        return Reply::Blocks(vec![first.clone()]);
    }
    // `[then-foreign]` anywhere in the conversation: after the results of a tool call, the model
    // calls a tool the session does not have (once; the CLI's rejection text ends it).
    if request.last_is_tool_result
        && request.body["messages"]
            .to_string()
            .contains("[then-foreign]")
        && request
            .tool_results
            .last()
            .is_some_and(|result| !result.text.starts_with("<tool_use_error>"))
    {
        return Reply::Tools(vec![("!GetTask".into(), json!({"id": "2"}))]);
    }
    // `[after-rejection:<tool>]` (or `[after-rejection-two:<tool>]`, two calls): the answer to the
    // CLI's rejection of a batch is a call of that host tool (paths `a`, `b`) instead of text.
    if request.last_is_tool_result
        && request
            .tool_results
            .last()
            .is_some_and(|result| result.text.starts_with("<tool_use_error>"))
    {
        let messages = request.body["messages"].to_string();
        let tool_after = |tag: &str| {
            let rest = &messages[messages.find(tag)? + tag.len()..];
            Some(rest[..rest.find(']')?].to_owned())
        };
        // `[after-rejection-many:<a>,<b>,..]`: one call to each of these tools (a `!` names a
        // tool of the model's own), so that the answer to a release can be a batch outside the
        // catalog again.
        if let Some(names) = tool_after("[after-rejection-many:") {
            return Reply::Tools(
                names
                    .split(',')
                    .map(|name| (name.to_owned(), json!({"path": "a"})))
                    .collect(),
            );
        }
        if let Some(name) = tool_after("[after-rejection-two:") {
            return Reply::Tools(vec![
                (name.clone(), json!({"path": "a"})),
                (name, json!({"path": "b"})),
            ]);
        }
        if let Some(name) = tool_after("[after-rejection:") {
            return Reply::Tools(vec![(name, json!({"path": "a"}))]);
        }
    }
    if !request.last_is_tool_result {
        if request.message_count > 1
            && let Some(calls) = many_marker(&request.last_user_text)
        {
            return Reply::Tools(calls);
        }
        // `[ask-one-question]`: one non-blocking `ask_user`, for an input that reaches the model as
        // text escaped into JSON, where the JSON of `[call-tool:..]` does not parse.
        if unquoted.contains("[ask-one-question]") {
            let question = json!({"heading": "Scope", "body": "Which scope?", "blocking": false});
            return Reply::Tools(vec![(
                "ask_user".to_owned(),
                json!({"title": "choose", "questions": [question]}),
            )]);
        }
        if let Some((name, input)) = marker("call-tool") {
            return Reply::Tools(vec![(name, input)]);
        }
        if let Some((name, input)) = marker("call-two") {
            return Reply::Tools(vec![(name.clone(), input.clone()), (name, input)]);
        }
    }
    // The stage 2 fixture's ordinary follow-up asks for the marker line the session read first:
    // answer with it, as a model that kept its own conversation would.
    if !request.last_is_tool_result
        && request
            .last_user_text
            .contains("came first in my first message")
        && let Some(line) = first_marker_line(&request.body)
    {
        return Reply::Text(line);
    }
    Reply::Text(if !request.last_is_tool_result {
        format!("Mock reply to message {}", request.message_count)
    } else {
        "Mock done after tool results".to_owned()
    })
}

fn sse(body: &Value, ordinal: usize, reply: &Reply, usage: (u64, u64, u64)) -> String {
    let mut out = String::new();
    let mut send = |event: &str, data: Value| {
        out.push_str(&format!("event: {event}\ndata: {data}\n\n"));
    };
    let model = body["model"].as_str().unwrap_or("mock");
    send(
        "message_start",
        json!({"type":"message_start","message":{"id":format!("msg_mock_{ordinal}"),"type":"message","role":"assistant","model":model,
            "content":[],"stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":usage.0,"output_tokens":1,"cache_creation_input_tokens":usage.2,"cache_read_input_tokens":usage.1}}}),
    );
    match reply {
        Reply::Text(text) => {
            send(
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            );
            send(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            );
            send(
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            );
        }
        Reply::Tools(calls) => {
            for (index, (name, input)) in calls.iter().enumerate() {
                let id = format!("toolu_mock{ordinal}{}", (b'a' + index as u8) as char);
                // A name that starts with `!` is the model's own, with no host namespace in front
                // of it (a tool the session does not have).
                let full = name
                    .strip_prefix('!')
                    .map_or_else(|| format!("mcp__evorch__{name}"), str::to_owned);
                send(
                    "content_block_start",
                    json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":full,"input":{}}}),
                );
                send(
                    "content_block_delta",
                    // `@@key@@` in a call's input becomes a credential-shaped text the user never typed
                    // (the model's answer is the only place it can come from).
                    json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":input.to_string().replace("@@key@@", &format!("sk-{}", "Ab3dE5gH7jK9mN1pQ3sT5vX7zB9dF1hJ"))}}),
                );
                send(
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":index}),
                );
            }
        }
        Reply::Search(script) => {
            let id = format!("srvtoolu_{ordinal}");
            send(
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":id,"name":"web_search","input":{}}}),
            );
            send(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":json!({"query":script.query}).to_string()}}),
            );
            send(
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            );
            let results: Vec<Value> = script
                .hits
                .iter()
                .map(|(title, url)| json!({"type":"web_search_result","url":url,"title":title,"encrypted_content":"opaque","page_age":null}))
                .collect();
            send(
                "content_block_start",
                json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":id,"content":results}}),
            );
            send(
                "content_block_stop",
                json!({"type":"content_block_stop","index":1}),
            );
            send(
                "content_block_start",
                json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
            );
            send(
                "content_block_delta",
                json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":script.answer}}),
            );
            send(
                "content_block_stop",
                json!({"type":"content_block_stop","index":2}),
            );
        }
        Reply::Blocks(blocks) => {
            for (index, block) in blocks.iter().enumerate() {
                let mut start = block.clone();
                let deltas = match block["type"].as_str().unwrap() {
                    "text" => {
                        start["text"] = json!("");
                        vec![json!({"type":"text_delta","text":block["text"]})]
                    }
                    "thinking" => {
                        start["thinking"] = json!("");
                        start["signature"] = json!("");
                        vec![
                            json!({"type":"thinking_delta","thinking":block["thinking"]}),
                            json!({"type":"signature_delta","signature":block["signature"]}),
                        ]
                    }
                    "redacted_thinking" => vec![],
                    "tool_use" => {
                        start["input"] = json!({});
                        vec![
                            json!({"type":"input_json_delta","partial_json":block["input"].to_string()}),
                        ]
                    }
                    kind => panic!("unsupported G0 SSE block: {kind}"),
                };
                send(
                    "content_block_start",
                    json!({"type":"content_block_start","index":index,"content_block":start}),
                );
                for delta in deltas {
                    send(
                        "content_block_delta",
                        json!({"type":"content_block_delta","index":index,"delta":delta}),
                    );
                }
                send(
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":index}),
                );
            }
        }
    }
    let has_tools = match reply {
        Reply::Tools(_) => true,
        Reply::Blocks(blocks) => blocks.iter().any(|b| b["type"] == "tool_use"),
        Reply::Text(_) | Reply::Search(_) => false,
    };
    let stop = if has_tools { "tool_use" } else { "end_turn" };
    send(
        "message_delta",
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":4}}),
    );
    send("message_stop", json!({"type":"message_stop"}));
    out
}

/// A shallow base for test directories whose Unix socket paths must stay short. It names no
/// link: macOS's `/tmp` is one, and a store below a link is refused as not plain.
pub const SHORT_TMP: &str = if cfg!(target_os = "macos") {
    "/private/tmp"
} else {
    "/tmp"
};

/// Copies a darwin bundle's `security` stand-in into a directory of its own below `dir` and
/// points `manifest` at the copy, so that a test bundle written in `dir` keeps every program it
/// names inside itself (the bundle check refuses one that does not). A Linux bundle has none.
pub fn copy_standin(manifest: &mut Value, dir: &std::path::Path) {
    let Some(standin) = manifest["security_standin"]
        .as_str()
        .map(std::path::PathBuf::from)
    else {
        return;
    };
    let copy = dir.join("standin").join("security");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::copy(&standin, &copy).unwrap();
    manifest["security_standin"] = json!(copy);
}
