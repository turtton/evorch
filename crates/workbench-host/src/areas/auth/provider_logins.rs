//! The real providers behind [`LoginStarter`]: Codex and Claude read their
//! callback from a loopback listener of the core host (or from a pasted
//! redirect URL), Cursor polls the provider until the person finished in the
//! browser. The token exchange and the credential store are the same code the
//! runs use (`providers`, `routing`).
use super::login::{BoxFuture, Callback, LoginFailure, LoginFlow, LoginStarter, SignOutReport};
use providers::{
    ProviderError,
    provider::{
        claude::{
            ClaudeLoginRequest, ClaudeOAuthClient, ClaudeOAuthConfig, ClaudeOAuthError,
            ClaudeTokenStore,
        },
        codex::siwc::{
            CODEX_AGENT_HOST_ID_FILE, CodexAgentHostId, LoginBasis, LoginCallback, LoginOutcome,
            LoginRequest, LoopbackError, LoopbackServer, RevokeStatus, SIWC_CALLBACK_PORTS,
            SiwcAccount, SiwcError,
        },
        cursor::{CursorLoginRequest, CursorOAuthClient, CursorOAuthConfig, CursorTokenStore},
    },
};
use reqwest::Url as AuthorizeUrl;
use routing::factory::{
    CredentialStoreClaudeTokenStore, CredentialStoreCursorTokenStore, FactoryOptions,
};
use sandbox::{CredentialStore, Secret};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use workbench_protocol::namespaces::auth::{LoginInputRejection, LoginMethod};

const CLAUDE_PORT: u16 = 54545;
/// How long a blocking listener goes without looking at its stop flag.
const LISTENER_SLICE: Duration = Duration::from_millis(100);

pub struct ProviderLogins {
    credentials: Arc<dyn CredentialStore>,
    /// The user configuration directory: the Codex host id and the credential locks live in it.
    config_dir: Option<std::path::PathBuf>,
    /// Test-only authorization server of the Codex sign-in.
    codex_auth_base_url: Option<String>,
    /// The Claude Agent SDK sign-in; without it that sign-in is not offered.
    claude_sdk: Option<Arc<super::ClaudeSdk>>,
}

impl ProviderLogins {
    pub fn new(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            config_dir: None,
            codex_auth_base_url: None,
            claude_sdk: None,
        }
    }

    /// Offers the Claude Agent SDK sign-in of `sdk`.
    #[must_use]
    pub fn with_claude_sdk(mut self, sdk: Arc<super::ClaudeSdk>) -> Self {
        self.claude_sdk = Some(sdk);
        self
    }

    /// Keeps the Codex host id in `dir` and takes its credential locks in `dir/locks`.
    #[must_use]
    pub fn with_config_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.config_dir = Some(dir);
        self
    }

    /// Points the Codex sign-in at another authorization server. For tests.
    #[must_use]
    pub fn with_codex_auth_base_url(mut self, base_url: String) -> Self {
        self.codex_auth_base_url = Some(base_url);
        self
    }

    fn factory_options(&self) -> FactoryOptions {
        FactoryOptions {
            codex_lock_dir: self.config_dir.as_ref().map(|dir| dir.join("locks")),
            auth_base_url_override: self.codex_auth_base_url.clone(),
            ..FactoryOptions::default()
        }
    }
}

impl LoginStarter for ProviderLogins {
    fn begin_claude_sdk(
        &self,
        login_id: workbench_protocol::ids::OperationId,
        target: super::SdkTarget,
    ) -> BoxFuture<'_, Result<Arc<dyn LoginFlow>, LoginFailure>> {
        Box::pin(async move {
            let Some(sdk) = &self.claude_sdk else {
                return Err(LoginFailure::Unavailable);
            };
            sdk.begin(login_id, target).await
        })
    }

    fn begin(
        &self,
        method: LoginMethod,
        account: &str,
    ) -> Result<Arc<dyn LoginFlow>, LoginFailure> {
        let store = self.credentials.clone();
        let account = account.to_owned();
        Ok(match method {
            LoginMethod::Codex => Arc::new(CodexFlow::begin(self, store, &account)?),
            LoginMethod::Claude => Arc::new(ClaudeFlow::begin(store, account)?),
            LoginMethod::Cursor => Arc::new(CursorFlow::begin(store, account)?),
            // The Agent SDK sign-in is not a keyring login; the auth area starts it itself.
            LoginMethod::ClaudeAgentSdk => return Err(LoginFailure::Unavailable),
        })
    }

    fn sign_out(
        &self,
        method: LoginMethod,
        account: &str,
    ) -> BoxFuture<'_, Result<Option<SignOutReport>, LoginFailure>> {
        let store = self.credentials.clone();
        let account = account.to_owned();
        Box::pin(async move {
            if method != LoginMethod::Codex {
                return Ok(None);
            }
            let siwc = self
                .factory_options()
                .codex_account(store, &account)
                .map_err(|error| siwc_failure(&error))?;
            let outcome = siwc
                .sign_out()
                .await
                .map_err(|error| siwc_failure(&error))?;
            Ok(Some(SignOutReport {
                revocation_unconfirmed: outcome.revoke == RevokeStatus::Unconfirmed,
            }))
        })
    }

    fn exchange_api_key(
        &self,
        method: LoginMethod,
        account: &str,
        key: Secret,
    ) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
        let store = self.credentials.clone();
        let account = account.to_owned();
        Box::pin(async move {
            if method != LoginMethod::Cursor {
                return Err(LoginFailure::Unavailable);
            }
            let client = CursorOAuthClient::new(CursorOAuthConfig::default())
                .map_err(|e| provider_failure(&e))?;
            let bundle = client
                .exchange_api_key(key.expose())
                .await
                // The provider's own text can carry the key it rejected; only
                // the class is kept, and a refusal is the usual cause.
                .map_err(|e| match provider_failure(&e) {
                    LoginFailure::Unavailable => LoginFailure::Rejected,
                    other => other,
                })?;
            let expires = bundle.expires_at;
            let tokens = Arc::new(CredentialStoreCursorTokenStore::new(store, account));
            let lock = tokens.refresh_lock();
            let _guard = lock.lock().await;
            blocking(move || tokens.save(&bundle))
                .await?
                .map_err(|_| LoginFailure::StoreUnavailable)?;
            Ok(Some(expires))
        })
    }
}

fn provider_failure(error: &ProviderError) -> LoginFailure {
    match error {
        ProviderError::Timeout
        | ProviderError::Request(_)
        | ProviderError::Transport { .. }
        | ProviderError::RetriesExhausted { .. }
        | ProviderError::RateLimited { .. } => LoginFailure::Network,
        ProviderError::Http { .. } => LoginFailure::Rejected,
        _ => LoginFailure::Unavailable,
    }
}

fn claude_failure(error: &ClaudeOAuthError) -> LoginFailure {
    match error {
        ClaudeOAuthError::Timeout | ClaudeOAuthError::Transport => LoginFailure::Network,
        ClaudeOAuthError::Callback
        | ClaudeOAuthError::ReauthenticationRequired
        | ClaudeOAuthError::HttpStatus(_) => LoginFailure::Rejected,
        ClaudeOAuthError::Configuration | ClaudeOAuthError::Protocol => LoginFailure::Unavailable,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, LoginFailure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| LoginFailure::Unavailable)
}

/// Gives back a listener the flow still holds and waits until the blocking
/// thread that served it let go too (it does within one slice once the stop
/// flag is set), so the port is free when this returns.
async fn drain<T: Send + Sync + 'static>(slot: &Mutex<Option<Arc<T>>>) {
    let taken = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(held) = taken {
        let _ = blocking(move || {
            while Arc::strong_count(&held) > 1 {
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .await;
    }
}

/// The code of a redirect URL of `path` on the loopback host, after the
/// `state` of the login was compared. Any other URL, a repeated or missing
/// parameter, or an `error` parameter is `Malformed`.
fn code_of_redirect(
    url: &AuthorizeUrl,
    path: &str,
    state: &str,
) -> Result<String, LoginInputRejection> {
    if !matches!(url.scheme(), "http" | "https")
        || !matches!(url.host_str(), Some("localhost" | "127.0.0.1"))
        || url.path() != path
    {
        return Err(LoginInputRejection::Malformed);
    }
    let (mut code, mut seen_state) = (None, None);
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" if code.is_none() => code = Some(value.into_owned()),
            "state" if seen_state.is_none() => seen_state = Some(value.into_owned()),
            "code" | "state" | "error" => return Err(LoginInputRejection::Malformed),
            _ => {}
        }
    }
    let seen_state = seen_state.ok_or(LoginInputRejection::Malformed)?;
    if seen_state != state {
        return Err(LoginInputRejection::StateMismatch);
    }
    code.filter(|code| !code.is_empty() && !code.chars().any(char::is_whitespace))
        .ok_or(LoginInputRejection::Malformed)
}

/// The request line of a callback received on a loopback socket.
fn read_request_target(stream: &mut std::net::TcpStream) -> Option<String> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 1024];
    while bytes.len() <= 8192 && !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    if bytes.len() > 8192 {
        return None;
    }
    let line = std::str::from_utf8(&bytes).ok()?.lines().next()?;
    let mut parts = line.split_whitespace();
    (parts.next()? == "GET").then_some(())?;
    parts.next().map(str::to_owned)
}

fn respond(stream: &mut std::net::TcpStream, accepted: bool) {
    let (status, body) = if accepted {
        ("200 OK", "Authorization received. Return to evorch.")
    } else {
        (
            "400 Bad Request",
            "Invalid callback. Return to evorch and retry.",
        )
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

// ---- Codex ----------------------------------------------------------------

/// How long one wait for the browser's redirect lasts before the flow looks again. The login's
/// own deadline ends the wait for good long before.
const CODEX_WAIT: Duration = Duration::from_secs(3600);

/// What the login failure of a SIWC error is. The sentence a person reads is fixed per class.
fn siwc_failure(error: &SiwcError) -> LoginFailure {
    match error {
        SiwcError::StoreUnavailable => LoginFailure::StoreUnreadable,
        SiwcError::LockTimeout | SiwcError::LockUnavailable => LoginFailure::StoreUnavailable,
        SiwcError::Timeout | SiwcError::Transport => LoginFailure::Network,
        SiwcError::Declined => LoginFailure::Declined,
        SiwcError::AccountMismatch => LoginFailure::AccountMismatch,
        SiwcError::CallbackRejected | SiwcError::Token { .. } | SiwcError::IdToken(_) => {
            LoginFailure::Rejected
        }
        SiwcError::Superseded | SiwcError::Protocol(_) | SiwcError::ReauthRequired(_) => {
            LoginFailure::Unavailable
        }
    }
}

struct CodexFlow {
    account: Arc<SiwcAccount>,
    host_id: String,
    server: Mutex<Option<Arc<LoopbackServer>>>,
    request: Mutex<Option<Arc<LoginRequest>>>,
    /// What the first authorize was decided from. A new authorize of this attempt starts from
    /// it and never reads the store again.
    basis: LoginBasis,
    authorize_url: Mutex<String>,
    /// Set when the provider refused the code of the last exchange as `invalid_grant`: what the
    /// next authorize of this attempt starts from. Taken by [`LoginFlow::retry`].
    refused: Mutex<Option<Refused>>,
    /// The attempt already authorized again once; a second refusal ends it.
    retried: AtomicBool,
}

/// What a refused code exchange leaves for the new authorize of the same attempt.
struct Refused {
    /// The `client_id` the provider issued to this first sign-in. `None` for a registered
    /// account, whose own id the new authorize reuses anyway.
    issued_client_id: Option<String>,
}

impl CodexFlow {
    /// Prepares the login: binds the loopback port and builds the authorize URL (reading the
    /// credential store once to decide between a first registration and a re-authentication).
    /// Blocks, so it runs on the blocking pool of a runtime.
    fn begin(
        logins: &ProviderLogins,
        credentials: Arc<dyn CredentialStore>,
        account: &str,
    ) -> Result<Self, LoginFailure> {
        let dir = logins
            .config_dir
            .as_ref()
            .ok_or(LoginFailure::Unavailable)?;
        let host_id = CodexAgentHostId::load_or_create(&dir.join(CODEX_AGENT_HOST_ID_FILE))
            .map_err(|_| LoginFailure::Unavailable)?;
        let server =
            LoopbackServer::bind_ports(&SIWC_CALLBACK_PORTS).map_err(|error| match error {
                LoopbackError::PortBusy => LoginFailure::PortBusy,
                LoopbackError::NotLoopback | LoopbackError::Io(_) => LoginFailure::Unavailable,
            })?;
        let siwc = logins
            .factory_options()
            .codex_account(credentials, account)
            .map_err(|error| siwc_failure(&error))?;
        let request = tokio::runtime::Handle::current()
            .block_on(siwc.begin_login(host_id.as_str(), &server.redirect_uri()))
            .map_err(|error| siwc_failure(&error))?;
        Ok(Self {
            basis: request.basis(),
            authorize_url: Mutex::new(request.authorize_url().to_owned()),
            account: Arc::new(siwc),
            host_id: host_id.as_str().to_owned(),
            server: Mutex::new(Some(Arc::new(server))),
            request: Mutex::new(Some(Arc::new(request))),
            refused: Mutex::new(None),
            retried: AtomicBool::new(false),
        })
    }

    fn request(&self) -> Option<Arc<LoginRequest>> {
        self.request
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Resolves once `stop` is set.
async fn stopped(stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(LISTENER_SLICE).await;
    }
}

impl LoginFlow for CodexFlow {
    fn authorize_url(&self) -> String {
        self.authorize_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn accepts_input(&self) -> bool {
        true
    }

    fn check_input(&self, input: &str) -> Result<Callback, LoginInputRejection> {
        let request = self.request().ok_or(LoginInputRejection::Malformed)?;
        let callback = request
            .parse_callback_url(input)
            .map_err(|_| LoginInputRejection::Malformed)?;
        Ok(Callback::new(request.callback_url(&callback)))
    }

    fn wait_loopback(
        &self,
        stop: Arc<AtomicBool>,
    ) -> BoxFuture<'_, Result<Callback, LoginFailure>> {
        let server = self
            .server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let request = self.request();
        Box::pin(async move {
            let (server, request) = server.zip(request).ok_or(LoginFailure::Unavailable)?;
            loop {
                let wait = server.wait_for_callback(&request, CODEX_WAIT);
                let halt = stopped(stop.clone());
                futures_util::pin_mut!(wait, halt);
                match futures_util::future::select(wait, halt).await {
                    futures_util::future::Either::Left((Ok(callback), _)) => {
                        return Ok(Callback::new(request.callback_url(&callback)));
                    }
                    // A stray or wrong request does not end the login.
                    futures_util::future::Either::Left((Err(SiwcError::CallbackRejected), _)) => {}
                    futures_util::future::Either::Left((Err(error), _)) => {
                        return Err(siwc_failure(&error));
                    }
                    futures_util::future::Either::Right(((), _)) => {
                        return Err(LoginFailure::Unavailable);
                    }
                }
            }
        })
    }

    fn complete(&self, callback: Callback) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
        Box::pin(async move {
            let shared = self
                .request
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or(LoginFailure::Unavailable)?;
            let parsed = shared
                .parse_callback_url(callback.expose())
                .map_err(|error| siwc_failure(&error))?;
            // The wait released its handle before the exchange; a holder that is still there
            // means the login is not at its end.
            let request = Arc::try_unwrap(shared).map_err(|_| LoginFailure::Unavailable)?;
            let issued = match (&parsed, request.is_reauthentication()) {
                (LoginCallback::Code { client_id, .. }, false) => client_id.clone(),
                _ => None,
            };
            match self.account.complete_login(request, parsed).await {
                Ok(LoginOutcome::Ready { expires_at, .. }) => Ok(Some(expires_at)),
                Ok(LoginOutcome::PlanUsageNotAllowed) => Err(LoginFailure::PlanUsageNotAllowed),
                Err(error) => {
                    // A code the provider calls invalid is dropped; SIWC then authorizes again
                    // with the issued client id (see `retry`).
                    if matches!(&error, SiwcError::Token { code: Some(code), .. } if code == "invalid_grant")
                    {
                        *self.refused.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some(Refused {
                                issued_client_id: issued,
                            });
                    }
                    Err(siwc_failure(&error))
                }
            }
        })
    }

    fn retry(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let refused = self
                .refused
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let Some(refused) = refused else {
                return false;
            };
            if self.retried.swap(true, Ordering::SeqCst) {
                return false;
            }
            let Ok(server) = LoopbackServer::bind_ports(&SIWC_CALLBACK_PORTS) else {
                return false;
            };
            let redirect = server.redirect_uri();
            let request = self.account.restart_login(
                &self.basis,
                refused.issued_client_id.as_deref(),
                &self.host_id,
                &redirect,
            );
            let Ok(request) = request else {
                return false;
            };
            *self
                .authorize_url
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = request.authorize_url().to_owned();
            *self.server.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(server));
            *self.request.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(request));
            true
        })
    }

    fn release(&self) -> BoxFuture<'_, ()> {
        Box::pin(drain(&self.server))
    }
}

// ---- Claude ---------------------------------------------------------------

struct ClaudeFlow {
    client: ClaudeOAuthClient,
    listener: Mutex<Option<Arc<TcpListener>>>,
    login: Mutex<Option<ClaudeLoginRequest>>,
    authorize_url: String,
    state: String,
    tokens: Arc<CredentialStoreClaudeTokenStore>,
}

impl ClaudeFlow {
    fn begin(credentials: Arc<dyn CredentialStore>, account: String) -> Result<Self, LoginFailure> {
        let client =
            ClaudeOAuthClient::new(ClaudeOAuthConfig::default()).map_err(|e| claude_failure(&e))?;
        let login = client.begin().map_err(|e| claude_failure(&e))?;
        // A busy port leaves the pasted input as the way to finish.
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, CLAUDE_PORT)))
            .ok()
            .filter(|listener| listener.set_nonblocking(true).is_ok())
            .map(Arc::new);
        Ok(Self {
            authorize_url: login.authorize_url.clone(),
            state: login.state.clone(),
            client,
            listener: Mutex::new(listener),
            login: Mutex::new(Some(login)),
            tokens: Arc::new(CredentialStoreClaudeTokenStore::new(credentials, account)),
        })
    }

    fn normalized(code: &str, state: &str) -> Callback {
        Callback::new(format!("{code}#{state}"))
    }
}

impl LoginFlow for ClaudeFlow {
    fn authorize_url(&self) -> String {
        self.authorize_url.clone()
    }

    fn accepts_input(&self) -> bool {
        true
    }

    fn check_input(&self, input: &str) -> Result<Callback, LoginInputRejection> {
        let input = input.trim();
        if let Ok(url) = AuthorizeUrl::parse(input) {
            return code_of_redirect(&url, "/callback", &self.state)
                .map(|code| Self::normalized(&code, &self.state));
        }
        // The console shows `code#state`. A bare code has no state to check.
        let (code, state) = input
            .split_once('#')
            .ok_or(LoginInputRejection::Malformed)?;
        if code.is_empty() || code.chars().any(char::is_whitespace) {
            return Err(LoginInputRejection::Malformed);
        }
        if state != self.state {
            return Err(LoginInputRejection::StateMismatch);
        }
        Ok(Self::normalized(code, state))
    }

    fn wait_loopback(
        &self,
        stop: Arc<AtomicBool>,
    ) -> BoxFuture<'_, Result<Callback, LoginFailure>> {
        let listener = self
            .listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(listener) = listener else {
            return Box::pin(std::future::pending());
        };
        let state = self.state.clone();
        Box::pin(async move {
            blocking(move || {
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return Err(LoginFailure::Unavailable);
                    }
                    match listener.accept() {
                        Ok((mut stream, peer)) => {
                            if !peer.ip().is_loopback() {
                                continue;
                            }
                            let code = read_request_target(&mut stream).and_then(|target| {
                                let url = AuthorizeUrl::parse(&format!("http://localhost{target}"))
                                    .ok()?;
                                code_of_redirect(&url, "/callback", &state).ok()
                            });
                            respond(&mut stream, code.is_some());
                            if let Some(code) = code {
                                return Ok(Self::normalized(&code, &state));
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(LISTENER_SLICE.min(Duration::from_millis(25)));
                        }
                        Err(_) => return Err(LoginFailure::Unavailable),
                    }
                }
            })
            .await?
        })
    }

    fn complete(&self, callback: Callback) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
        Box::pin(async move {
            let login = self
                .login
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or(LoginFailure::Unavailable)?;
            let bundle = self
                .client
                .complete(login, callback.expose())
                .await
                .map_err(|e| claude_failure(&e))?;
            let expires = bundle.expires_at;
            let lock = self.tokens.refresh_lock();
            let _guard = lock.lock().await;
            let tokens = self.tokens.clone();
            blocking(move || tokens.save(&bundle))
                .await?
                .map_err(|_| LoginFailure::StoreUnavailable)?;
            Ok(Some(expires))
        })
    }

    fn release(&self) -> BoxFuture<'_, ()> {
        Box::pin(drain(&self.listener))
    }
}

// ---- Cursor ---------------------------------------------------------------

struct CursorFlow {
    client: CursorOAuthClient,
    request: CursorLoginRequest,
    bundle: Mutex<Option<providers::provider::cursor::CursorTokenBundle>>,
    tokens: Arc<CredentialStoreCursorTokenStore>,
}

impl CursorFlow {
    fn begin(credentials: Arc<dyn CredentialStore>, account: String) -> Result<Self, LoginFailure> {
        let client = CursorOAuthClient::new(CursorOAuthConfig::default())
            .map_err(|e| provider_failure(&e))?;
        let request = client.begin().map_err(|e| provider_failure(&e))?;
        Ok(Self {
            client,
            request,
            bundle: Mutex::new(None),
            tokens: Arc::new(CredentialStoreCursorTokenStore::new(credentials, account)),
        })
    }
}

impl LoginFlow for CursorFlow {
    fn authorize_url(&self) -> String {
        self.request.authorization_url.clone()
    }

    fn accepts_input(&self) -> bool {
        false
    }

    fn check_input(&self, _input: &str) -> Result<Callback, LoginInputRejection> {
        Err(LoginInputRejection::NotWaiting)
    }

    /// The provider is polled until the person finished in the browser; that
    /// poll is the part that waits for a person.
    fn wait_loopback(
        &self,
        _stop: Arc<AtomicBool>,
    ) -> BoxFuture<'_, Result<Callback, LoginFailure>> {
        Box::pin(async move {
            let bundle = self
                .client
                .complete(&self.request)
                .await
                .map_err(|e| provider_failure(&e))?;
            *self.bundle.lock().unwrap_or_else(PoisonError::into_inner) = Some(bundle);
            Ok(Callback::new("polled"))
        })
    }

    fn complete(&self, _callback: Callback) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
        Box::pin(async move {
            let bundle = self
                .bundle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or(LoginFailure::Unavailable)?;
            let expires = bundle.expires_at;
            let lock = self.tokens.refresh_lock();
            let _guard = lock.lock().await;
            let tokens = self.tokens.clone();
            blocking(move || tokens.save(&bundle))
                .await?
                .map_err(|_| LoginFailure::StoreUnavailable)?;
            Ok(Some(expires))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> AuthorizeUrl {
        AuthorizeUrl::parse(text).unwrap()
    }

    #[test]
    fn a_redirect_is_read_only_for_its_path_and_state() {
        let ok = url("http://localhost:1455/auth/callback?code=abc&state=s1");
        assert_eq!(
            code_of_redirect(&ok, "/auth/callback", "s1").unwrap(),
            "abc"
        );
        assert_eq!(
            code_of_redirect(&ok, "/auth/callback", "s2"),
            Err(LoginInputRejection::StateMismatch)
        );
        for bad in [
            "http://localhost:1455/other?code=abc&state=s1",
            "http://evil.example/auth/callback?code=abc&state=s1",
            "http://localhost:1455/auth/callback?code=abc",
            "http://localhost:1455/auth/callback?state=s1",
            "http://localhost:1455/auth/callback?code=a&code=b&state=s1",
            "http://localhost:1455/auth/callback?code=abc&state=s1&error=denied",
            "ftp://localhost/auth/callback?code=abc&state=s1",
        ] {
            assert_eq!(
                code_of_redirect(&url(bad), "/auth/callback", "s1"),
                Err(LoginInputRejection::Malformed),
                "{bad}"
            );
        }
    }

    fn store() -> (tempfile::TempDir, Arc<dyn CredentialStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = sandbox::FileCredentialStore::open(dir.path()).unwrap();
        (dir, Arc::new(store))
    }

    /// A login that ended gives its callback port back, whichever way it ended:
    /// more logins than there are candidate ports can follow one another.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_released_codex_login_gives_its_port_back() {
        let (dir, store) = store();
        let logins =
            Arc::new(ProviderLogins::new(store.clone()).with_config_dir(dir.path().to_path_buf()));
        for _ in 0..=SIWC_CALLBACK_PORTS.len() {
            let (logins, store) = (logins.clone(), store.clone());
            let flow =
                tokio::task::spawn_blocking(move || CodexFlow::begin(&logins, store, "account"))
                    .await
                    .unwrap()
                    .expect("a callback port is free");
            let stop = Arc::new(AtomicBool::new(false));
            // The wait exists (it holds the listener) before the login ends.
            let waiting = flow.wait_loopback(stop.clone());
            let (outcome, ()) = tokio::join!(waiting, async {
                stop.store(true, Ordering::SeqCst);
                flow.release().await;
            });
            assert!(outcome.is_err());
        }
    }

    fn query_of(url: &str) -> std::collections::HashMap<String, String> {
        AuthorizeUrl::parse(url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    /// Counts the reads of the key the login works on.
    struct CountingStore {
        inner: Arc<dyn CredentialStore>,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl CredentialStore for CountingStore {
        fn get(&self, key: &str) -> Result<Option<Secret>, sandbox::CredentialError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.get(key)
        }

        fn set(&self, key: &str, value: &Secret) -> Result<(), sandbox::CredentialError> {
            self.inner.set(key, value)
        }

        fn delete(&self, key: &str) -> Result<(), sandbox::CredentialError> {
            self.inner.delete(key)
        }
    }

    // Given: a first sign-in whose code the provider refuses as invalid_grant, and another sign-in that stores a registration meanwhile / When: the login authorizes again / Then: the issued client id is kept (no new registration), state, nonce and PKCE are new, the store is not read again (the sign-in keeps the basis of its first authorize), and a second refusal ends the attempt
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_first_code_authorizes_again_with_the_issued_client() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let issuer = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/accounts/oauth/token"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"error": "invalid_grant"})),
            )
            .mount(&issuer)
            .await;
        let (dir, plain) = store();
        let counting = Arc::new(CountingStore {
            inner: plain.clone(),
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let store: Arc<dyn CredentialStore> = counting.clone();
        let logins = Arc::new(
            ProviderLogins::new(store.clone())
                .with_config_dir(dir.path().to_path_buf())
                .with_codex_auth_base_url(issuer.uri()),
        );
        let flow = {
            let (logins, store) = (logins.clone(), store.clone());
            tokio::task::spawn_blocking(move || CodexFlow::begin(&logins, store, "account"))
                .await
                .unwrap()
                .expect("a callback port is free")
        };
        let first = query_of(&flow.authorize_url());
        assert_eq!(first["client_id"], "dynamic_agent_client");
        assert!(first.contains_key("agent_name_hint"));
        let redirect = first["redirect_uri"].clone();

        // The login releases its listener before the exchange.
        flow.release().await;
        let callback = flow
            .check_input(&format!(
                "{redirect}?code=stale&state={}&client_id=issued-1",
                first["state"]
            ))
            .unwrap();
        assert_eq!(flow.complete(callback).await, Err(LoginFailure::Rejected));

        // Another sign-in stores a registration before this one authorizes again.
        plain
            .set("account", &Secret::from("another-registration".to_owned()))
            .unwrap();
        let reads = counting.reads.load(Ordering::SeqCst);
        assert!(flow.retry().await);
        assert_eq!(
            counting.reads.load(Ordering::SeqCst),
            reads,
            "authorizing again reads nothing"
        );
        let second = query_of(&flow.authorize_url());
        assert_eq!(second["client_id"], "issued-1");
        assert!(!second.contains_key("agent_name_hint"));
        for fresh in ["state", "nonce", "code_challenge"] {
            assert_ne!(second[fresh], first[fresh], "{fresh} must be new");
        }
        assert_eq!(
            plain.get("account").unwrap().unwrap().expose(),
            "another-registration",
            "nothing was stored over it"
        );

        flow.release().await;
        let callback = flow
            .check_input(&format!(
                "{}?code=stale-too&state={}&client_id=issued-1",
                second["redirect_uri"], second["state"]
            ))
            .unwrap();
        assert_eq!(flow.complete(callback).await, Err(LoginFailure::Rejected));
        let exchanges = issuer.received_requests().await.unwrap();
        assert_eq!(exchanges.len(), 2);
        assert!(
            String::from_utf8_lossy(&exchanges[1].body).contains("client_id=issued-1"),
            "the second exchange uses the issued id"
        );
        assert!(!flow.retry().await, "one authorize again per attempt");
        flow.release().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_released_claude_login_gives_its_port_back() {
        let (_dir, store) = store();
        let flow = ClaudeFlow::begin(store, "account".into()).unwrap();
        assert!(
            flow.listener.lock().unwrap().is_some(),
            "the callback port is free for this test"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = flow.wait_loopback(stop.clone());
        let (outcome, ()) = tokio::join!(waiting, async {
            stop.store(true, Ordering::SeqCst);
            flow.release().await;
        });
        assert!(outcome.is_err());
        TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, CLAUDE_PORT)))
            .expect("the port was given back");
    }
}
