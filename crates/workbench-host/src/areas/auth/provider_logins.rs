//! The real providers behind [`LoginStarter`]: Codex reads its
//! callback from a loopback listener of the core host (or from a pasted
//! redirect URL), Cursor polls the provider until the person finished in the
//! browser. The token exchange and the credential store are the same code the
//! runs use (`providers`, `routing`).
#[cfg(any(test, feature = "test-support"))]
use super::codex_draft::RearmPause;
use super::{
    codex_draft::{DraftLoginGuard, HeldCodex, HeldParts, HeldStore, producers_closed},
    draft_sign_ins::DraftSignIns,
    login::{
        BoxFuture, Callback, CodexDraftTarget, LoginFailure, LoginFlow, LoginStarter, SignOutReport,
    },
};
use crate::areas::AreaTasks;
use providers::{
    ProviderError,
    provider::{
        codex::siwc::{
            CODEX_AGENT_HOST_ID_FILE, CodexAgentHostId, LoginBasis, LoginCallback, LoginOutcome,
            LoginRequest, LoopbackError, LoopbackServer, RevokeStatus, SIWC_CALLBACK_PORTS,
            SiwcAccount, SiwcError,
        },
        cursor::{CursorLoginRequest, CursorOAuthClient, CursorOAuthConfig, CursorTokenStore},
    },
};
use routing::factory::{CredentialStoreCursorTokenStore, FactoryOptions};
use runtime::producer::ProducerGate;
use sandbox::{CredentialStore, Secret};
use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use workbench_protocol::{
    ids::OperationId,
    namespaces::auth::{LoginInputRejection, LoginMethod},
};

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
    /// The in-memory stores of the Codex draft logins made, to tell which are still alive.
    #[cfg(any(test, feature = "test-support"))]
    draft_stores: Mutex<Vec<std::sync::Weak<HeldStore>>>,
    /// Holds a draft login between preparing its new authorize and waiting on it.
    #[cfg(any(test, feature = "test-support"))]
    rearm_pause: Option<Arc<RearmPause>>,
}

impl ProviderLogins {
    pub fn new(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            config_dir: None,
            codex_auth_base_url: None,
            claude_sdk: None,
            #[cfg(any(test, feature = "test-support"))]
            draft_stores: Mutex::default(),
            #[cfg(any(test, feature = "test-support"))]
            rearm_pause: None,
        }
    }

    /// How many in-memory credential stores of Codex draft logins are still held by anything.
    #[cfg(any(test, feature = "test-support"))]
    pub fn live_draft_stores(&self) -> usize {
        self.draft_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|store| store.strong_count() > 0)
            .count()
    }

    /// Holds every draft login between its new authorize and its wait, on `pause`.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_rearm_pause(mut self, pause: Arc<RearmPause>) -> Self {
        self.rearm_pause = Some(pause);
        self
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
    fn begin_codex_draft(
        &self,
        login_id: OperationId,
        target: CodexDraftTarget,
    ) -> Result<Arc<dyn LoginFlow>, LoginFailure> {
        Ok(Arc::new(CodexFlow::begin_draft(self, login_id, target)?))
    }

    fn begin_claude_sdk(
        &self,
        login_id: OperationId,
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
            LoginMethod::Cursor => Arc::new(CursorFlow::begin(store, account)?),
            // The Agent SDK sign-in is not a keyring login; the auth area starts it itself. The
            // keyring login of a Claude subscription is retired.
            LoginMethod::Claude | LoginMethod::ClaudeAgentSdk => {
                return Err(LoginFailure::Unavailable);
            }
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
    /// Taken out when the sign-in of a draft is kept, or its login ends; a saved provider's login
    /// keeps it.
    account: Mutex<Option<Arc<SiwcAccount>>>,
    /// Set for the login of a provider that is not saved.
    draft: Option<CodexDraft>,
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

/// What the login of a draft has beside that of a saved provider.
struct CodexDraft {
    login_id: OperationId,
    guard: Arc<DraftLoginGuard>,
    /// Closed once the host starts to stop: no request of the draft is made or waited for.
    gate: ProducerGate,
    /// Taken out when the sign-in is kept, or the login ends.
    parts: Mutex<Option<DraftParts>>,
    #[cfg(any(test, feature = "test-support"))]
    rearm_pause: Option<Arc<RearmPause>>,
}

/// What a [`HeldCodex`] is made of, beside the account.
struct DraftParts {
    store: Arc<HeldStore>,
    drafts: Arc<DraftSignIns>,
    tasks: AreaTasks,
    real_store: Arc<dyn CredentialStore>,
    options: FactoryOptions,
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
        Self::open(logins, &logins.factory_options(), credentials, account)
    }

    /// [`Self::begin`] over a store of its own in memory, for a provider that is not saved.
    fn begin_draft(
        logins: &ProviderLogins,
        login_id: OperationId,
        target: CodexDraftTarget,
    ) -> Result<Self, LoginFailure> {
        let store = Arc::new(HeldStore::new(login_id.as_str()));
        let options = logins.factory_options();
        // The key is this login's alone and in memory: no lock file is needed for it.
        let in_memory = FactoryOptions {
            codex_lock_dir: None,
            ..options.clone()
        };
        let mut flow = Self::open(logins, &in_memory, store.clone(), store.key())?;
        #[cfg(any(test, feature = "test-support"))]
        logins
            .draft_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(&store));
        flow.draft = Some(CodexDraft {
            login_id,
            guard: target.guard,
            gate: target.tasks.producer_gate(),
            parts: Mutex::new(Some(DraftParts {
                store,
                drafts: target.drafts,
                tasks: target.tasks,
                real_store: logins.credentials.clone(),
                options,
            })),
            #[cfg(any(test, feature = "test-support"))]
            rearm_pause: logins.rearm_pause.clone(),
        });
        Ok(flow)
    }

    fn open(
        logins: &ProviderLogins,
        options: &FactoryOptions,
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
        let siwc = options
            .codex_account(credentials, account)
            .map_err(|error| siwc_failure(&error))?;
        let request = tokio::runtime::Handle::current()
            .block_on(siwc.begin_login(host_id.as_str(), &server.redirect_uri()))
            .map_err(|error| siwc_failure(&error))?;
        Ok(Self {
            basis: request.basis(),
            authorize_url: Mutex::new(request.authorize_url().to_owned()),
            account: Mutex::new(Some(Arc::new(siwc))),
            draft: None,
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

    fn account(&self) -> Option<Arc<SiwcAccount>> {
        self.account
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether a cancel or the start of a stop ended what the draft may still do.
    fn draft_ended(&self) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|draft| draft.guard.is_cancelled() || draft.gate.is_closed())
    }

    /// Moves what the draft holds out of the flow into a sign-in to keep or drop.
    fn take_held(&self, draft: &CodexDraft) -> Option<(HeldCodex, Arc<DraftSignIns>)> {
        let parts = draft
            .parts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let siwc = self
            .account
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let held = HeldCodex::new(
            HeldParts {
                siwc,
                store: parts.store,
                real_store: parts.real_store,
                options: parts.options,
            },
            parts.tasks,
        );
        Some((held, parts.drafts))
    }

    /// Keeps the sign-in for a save, unless the login was cancelled meanwhile: it is then dropped
    /// (and revoked), outside every lock.
    fn keep_draft(&self, draft: &CodexDraft) -> Result<(), LoginFailure> {
        let (held, drafts) = self.take_held(draft).ok_or(LoginFailure::Unavailable)?;
        let login_id = draft.login_id.clone();
        let settled = draft
            .guard
            .settle_hold(held, |held| drafts.hold_unmarked(login_id, Box::new(held)));
        match settled {
            Err(cancelled) => {
                drop(cancelled);
                Err(LoginFailure::Unavailable)
            }
            Ok((kept, displaced)) => {
                if let Some(displaced) = displaced {
                    // Another kind's sign-in may do I/O when it is dropped.
                    drop(tokio::task::spawn_blocking(move || drop(displaced)));
                }
                kept.then_some(()).ok_or(LoginFailure::Unavailable)
            }
        }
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
            if self.draft_ended() {
                return Err(LoginFailure::Unavailable);
            }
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
            let account = self.account().ok_or(LoginFailure::Unavailable)?;
            let exchange = account.complete_login(request, parsed);
            let outcome = match &self.draft {
                None => exchange.await,
                Some(draft) => tokio::select! {
                    biased;
                    () = producers_closed(draft.gate.clone()) => return Err(LoginFailure::Unavailable),
                    outcome = exchange => outcome,
                },
            };
            match outcome {
                Ok(LoginOutcome::Ready { expires_at, .. }) => {
                    if let Some(draft) = &self.draft {
                        self.keep_draft(draft)?;
                    }
                    Ok(Some(expires_at))
                }
                Ok(LoginOutcome::PlanUsageNotAllowed) => {
                    if let Some(draft) = &self.draft {
                        // A sign-in that cannot serve requests is not kept: dropping it revokes.
                        drop(self.take_held(draft));
                    }
                    Err(LoginFailure::PlanUsageNotAllowed)
                }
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
            if self.draft_ended() {
                return false;
            }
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
            let Some(account) = self.account() else {
                return false;
            };
            let request = account.restart_login(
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
            #[cfg(any(test, feature = "test-support"))]
            if let Some(pause) = self
                .draft
                .as_ref()
                .and_then(|draft| draft.rearm_pause.as_ref())
            {
                pause.wait().await;
            }
            true
        })
    }

    fn cancel_requested(&self) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|draft| draft.guard.is_cancelled())
    }

    fn rearm_with(&self, rearm: &mut dyn FnMut() -> bool) -> bool {
        match &self.draft {
            Some(draft) => draft.guard.rearm_with(rearm),
            None => rearm(),
        }
    }

    fn release(&self) -> BoxFuture<'_, ()> {
        Box::pin(drain(&self.server))
    }

    /// A draft login that is over keeps no hold on its credential: it is queried after.
    fn end(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Some(draft) = &self.draft else {
                return;
            };
            drain(&self.server).await;
            let account = self
                .account
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let parts = draft
                .parts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            drop((account, parts));
        })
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
        reqwest::Url::parse(url)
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
}
