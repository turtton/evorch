//! [`SiwcAccount`]: sign-in, refresh, recovery and sign-out of one credential key.
//!
//! Every write follows one order: take the key's lock, read the stored text again, check it is
//! what the operation was based on (byte for byte), and only then write. Refresh and revoke keep
//! the lock while they talk to the authorization server, with a bounded time. Store reads and
//! writes, and the file lock, run on the blocking pool.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sandbox::credential::{CredentialStore, Secret};

use super::SIWC_REGISTRATION_CLIENT_ID;
use super::error::{ReauthReason, SiwcError};
use super::id_token::{IdTokenExpectations, Jwk, VerifiedIdToken, header_key_id, verify};
use super::lock::{self, AccountLock, LockError};
use super::login::{AuthorizeParams, LoginBasis, LoginCallback, LoginMode, LoginRequest};
use super::record::{CodexRecord, SessionTokens, SiwcRecord, scope_identity};
use super::token::{RevokeOutcome, TokenClient};

/// The access token is refreshed when it expires within this many seconds.
const REFRESH_WINDOW_SECS: u64 = 300;
/// Default wait for the credential lock.
const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(30);
/// Time one revoke attempt may take; three attempts stay inside the default lock wait.
const REVOKE_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(8);
/// A revoke that fails transiently is retried at most this many times.
const REVOKE_RETRIES: u32 = 2;
const REVOKE_RETRY_DELAY: Duration = Duration::from_millis(200);

/// OAuth `error` codes that end a refresh token for good.
const TERMINAL_REFRESH_CODES: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// Where the account talks to and how long it waits for others.
#[derive(Debug, Clone)]
pub struct SiwcConfig {
    /// The authorization server base URL.
    pub auth_base_url: String,
    /// Directory of the cross-process lock files. `None` serializes within this process only.
    pub lock_dir: Option<PathBuf>,
    /// Longest wait for the credential lock.
    pub lock_wait: Duration,
}

impl SiwcConfig {
    /// A configuration for `auth_base_url` with the default lock wait and no lock directory.
    #[must_use]
    pub fn new(auth_base_url: impl Into<String>) -> Self {
        Self {
            auth_base_url: auth_base_url.into(),
            lock_dir: None,
            lock_wait: DEFAULT_LOCK_WAIT,
        }
    }

    /// Serializes writers across processes through lock files in `dir`.
    #[must_use]
    pub fn with_lock_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(dir.into());
        self
    }

    /// Bounds the wait for the credential lock.
    #[must_use]
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }
}

/// What the credential of a key can do for requests right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialState {
    /// There is nothing to send with: sign in (again) is needed.
    Missing,
    /// The credential store could not be read.
    Unavailable,
    /// A session with the plan scope is stored.
    Present {
        /// When its access token expires, seconds since the UNIX epoch.
        expires_at: u64,
    },
}

/// An access token that may be sent now. `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct SiwcAccess {
    access_token: String,
    expires_at: u64,
    scope_identity: String,
}

impl SiwcAccess {
    /// The bearer token.
    #[must_use]
    pub fn bearer(&self) -> &str {
        &self.access_token
    }

    /// When the token expires, seconds since the UNIX epoch.
    #[must_use]
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    /// The account scope of the registration this token belongs to.
    #[must_use]
    pub fn scope_identity(&self) -> &str {
        &self.scope_identity
    }
}

impl fmt::Debug for SiwcAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcAccess")
            .field("expires_at", &self.expires_at)
            .field("scope_identity", &self.scope_identity)
            .finish_non_exhaustive()
    }
}

/// Why a stored token could not be handed to the quota reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaTokenUnavailable {
    /// The credential store could not be read.
    Store,
    /// No session with the plan scope is stored.
    NotSignedIn,
    /// The token is expired or about to expire. The quota reader never refreshes.
    Expiring,
}

/// Whether sign-out could confirm that the refresh token is revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeStatus {
    /// There was no session to revoke.
    NotNeeded,
    /// The authorization server confirmed the revocation.
    Confirmed,
    /// Revocation was refused or could not be reached; the session is gone locally anyway.
    Unconfirmed,
}

/// The result of a sign-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignOutOutcome {
    /// What happened to the refresh token.
    pub revoke: RevokeStatus,
}

/// How a sign-in ended once its tokens were verified and stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginOutcome {
    /// The session was stored and carries the plan scope.
    Ready {
        /// When its access token expires, seconds since the UNIX epoch.
        expires_at: u64,
        /// The account scope of the registration.
        scope_identity: String,
        /// The registration had no plan-scope session before this sign-in.
        newly_granted_plan_scope: bool,
    },
    /// The session was stored, but the issuer did not grant the plan scope. Requests will not
    /// be sent until a sign-in grants it.
    PlanUsageNotAllowed,
}

/// Why [`SiwcAccount::move_into`] did not report success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveError {
    /// This operation did not write the target. Nothing is said about what the target holds,
    /// and the source is unchanged by this operation.
    NotWritten(SiwcError),
    /// A write of the target was attempted and its outcome is not known. The source is deleted.
    Unconfirmed,
}

/// One credential key's SIWC state.
pub struct SiwcAccount {
    store: Arc<dyn CredentialStore>,
    key: String,
    tokens: TokenClient,
    lock_dir: Option<PathBuf>,
    lock_wait: Duration,
    jwks: tokio::sync::Mutex<Vec<Jwk>>,
}

enum Write {
    Set(String),
    Delete,
}

impl SiwcAccount {
    /// An account over `key` of `store`.
    ///
    /// # Errors
    /// [`SiwcError::Transport`] when the HTTP client cannot be built.
    pub fn new(
        store: Arc<dyn CredentialStore>,
        key: impl Into<String>,
        config: SiwcConfig,
    ) -> Result<Self, SiwcError> {
        Ok(Self {
            store,
            key: key.into(),
            tokens: TokenClient::new(&config.auth_base_url)?,
            lock_dir: config.lock_dir,
            lock_wait: config.lock_wait,
            jwks: tokio::sync::Mutex::new(Vec::new()),
        })
    }

    /// The stored record as it is now. Reads only.
    ///
    /// # Errors
    /// [`SiwcError::StoreUnavailable`] when the store cannot be read.
    pub async fn read_record(&self) -> Result<CodexRecord, SiwcError> {
        let raw = self.read_raw().await?;
        Ok(CodexRecord::parse(raw.as_ref().map(Secret::expose)))
    }

    /// What the stored credential can do. Reads only.
    pub async fn credential_state(&self) -> CredentialState {
        match self.read_record().await {
            Err(_) => CredentialState::Unavailable,
            Ok(record) => match self.serving(record) {
                Ok((_, tokens)) => CredentialState::Present {
                    expires_at: tokens.expires_at,
                },
                Err(_) => CredentialState::Missing,
            },
        }
    }

    /// A token for one request. Reads the store every time; refreshes (under the lock) only
    /// when the stored token expires within five minutes.
    ///
    /// # Errors
    /// [`SiwcError::ReauthRequired`] when no usable session is stored, a store, lock or OAuth
    /// error otherwise. A refresh token the server rejects ends the session (the registration
    /// stays) and also reports `ReauthRequired`.
    pub async fn authorize(&self) -> Result<SiwcAccess, SiwcError> {
        let (record, tokens) = self.serving(self.read_record().await?)?;
        if !needs_refresh(now_unix(), tokens.expires_at) {
            return Ok(access(&record, &tokens));
        }
        let lock = self.lock().await?;
        let raw = self.read_raw().await?;
        let (record, tokens) =
            self.serving(CodexRecord::parse(raw.as_ref().map(Secret::expose)))?;
        if !needs_refresh(now_unix(), tokens.expires_at) {
            return Ok(access(&record, &tokens));
        }
        self.refresh_locked(&lock, &raw, &record, &tokens).await
    }

    /// Recovers from a 401 for `rejected`. Under the lock the store is read again: a token that
    /// differs from the rejected one (another task or process refreshed, or signed in again) is
    /// used without any request; only the very token that was rejected is refreshed.
    ///
    /// # Errors
    /// As [`Self::authorize`].
    pub async fn recover_unauthorized(
        &self,
        rejected: &SiwcAccess,
    ) -> Result<SiwcAccess, SiwcError> {
        let lock = self.lock().await?;
        let raw = self.read_raw().await?;
        let (record, tokens) =
            self.serving(CodexRecord::parse(raw.as_ref().map(Secret::expose)))?;
        if tokens.access_token != rejected.access_token {
            return Ok(access(&record, &tokens));
        }
        self.refresh_locked(&lock, &raw, &record, &tokens).await
    }

    /// A stored access token for the quota reader. It never takes the lock, never contacts the
    /// token endpoint and never writes: an expired or expiring token is simply unavailable.
    ///
    /// # Errors
    /// [`QuotaTokenUnavailable`] with the reason.
    pub async fn quota_access_token(&self) -> Result<SiwcAccess, QuotaTokenUnavailable> {
        let record = self
            .read_record()
            .await
            .map_err(|_| QuotaTokenUnavailable::Store)?;
        let (record, tokens) = self
            .serving(record)
            .map_err(|_| QuotaTokenUnavailable::NotSignedIn)?;
        if needs_refresh(now_unix(), tokens.expires_at) {
            return Err(QuotaTokenUnavailable::Expiring);
        }
        Ok(access(&record, &tokens))
    }

    /// Signs out: under the lock, revokes the refresh token that is stored at that moment (so a
    /// rotation that happened before the lock is revoked, not the stale token) and then keeps
    /// the registration with no session. A pre-SIWC or unreadable record is only deleted.
    ///
    /// Requests that already hold an access token may still finish; the next request reads the
    /// store and finds no session.
    ///
    /// # Errors
    /// Store or lock errors. A revocation the server cannot confirm is not an error: it is
    /// reported as [`RevokeStatus::Unconfirmed`].
    pub async fn sign_out(&self) -> Result<SignOutOutcome, SiwcError> {
        let lock = self.lock().await?;
        let raw = self.read_raw().await?;
        match CodexRecord::parse(raw.as_ref().map(Secret::expose)) {
            CodexRecord::None => Ok(SignOutOutcome {
                revoke: RevokeStatus::NotNeeded,
            }),
            CodexRecord::Legacy | CodexRecord::Corrupt => {
                self.compare_and_write(&lock, &raw, Write::Delete).await?;
                Ok(SignOutOutcome {
                    revoke: RevokeStatus::NotNeeded,
                })
            }
            CodexRecord::Some(mut record) => {
                let revoke = match record.tokens.take() {
                    Some(tokens) => {
                        record.generation = record.generation.saturating_add(1);
                        self.revoke(&record.client_id, &tokens.refresh_token).await
                    }
                    None => RevokeStatus::NotNeeded,
                };
                self.compare_and_write(&lock, &raw, Write::Set(encode(&record)?))
                    .await?;
                Ok(SignOutOutcome { revoke })
            }
        }
    }

    /// Moves the session of this key to the key of `target`, which must hold nothing. The stored
    /// text is copied as it is, under the lock of this key and then the lock of the target, so a
    /// refresh of this key is either before the move or finds nothing after it.
    ///
    /// Once the write of the target was attempted this key is deleted, whatever the outcome, while
    /// its lock is still held: a holder of the same source store cannot refresh and so invalidate
    /// what was written. Nothing is revoked.
    ///
    /// # Errors
    /// [`MoveError::NotWritten`] when this operation did not write the target (no usable session,
    /// a target that holds a value or cannot be read, or a lock), [`MoveError::Unconfirmed`] when
    /// the write failed and may or may not have taken effect.
    pub async fn move_into(&self, target: &SiwcAccount) -> Result<(), MoveError> {
        let lock = self.lock().await.map_err(MoveError::NotWritten)?;
        let raw = self.read_raw().await.map_err(MoveError::NotWritten)?;
        self.serving(CodexRecord::parse(raw.as_ref().map(Secret::expose)))
            .map_err(MoveError::NotWritten)?;
        let Some(session) = raw.clone() else {
            return Err(MoveError::NotWritten(SiwcError::ReauthRequired(
                ReauthReason::Missing,
            )));
        };
        let target_lock = target.lock().await.map_err(MoveError::NotWritten)?;
        let store = Arc::clone(&target.store);
        let key = target.key.clone();
        let written = tokio::task::spawn_blocking(move || {
            let _held = target_lock;
            match store.get(&key) {
                Err(_) => Err(MoveError::NotWritten(SiwcError::StoreUnavailable)),
                Ok(Some(_)) => Err(MoveError::NotWritten(SiwcError::Superseded)),
                Ok(None) => store
                    .set(&key, &session)
                    .map_err(|_| MoveError::Unconfirmed),
            }
        })
        .await
        // A task that died may have written already.
        .unwrap_or(Err(MoveError::Unconfirmed));
        if !matches!(written, Err(MoveError::NotWritten(_))) {
            // The source is a store this process owns; a failed delete changes nothing above.
            let _ = self.compare_and_write(&lock, &raw, Write::Delete).await;
        }
        written
    }

    /// Starts a sign-in whose redirect is `redirect_uri`. A stored registration is
    /// re-authenticated (same `client_id`, same account); anything else registers anew.
    /// Nothing is written.
    ///
    /// # Errors
    /// [`SiwcError::StoreUnavailable`] when the store cannot be read: the sign-in does not start.
    pub async fn begin_login(
        &self,
        host_id: &str,
        redirect_uri: &str,
    ) -> Result<LoginRequest, SiwcError> {
        let raw = self.read_raw().await?;
        let mode = match CodexRecord::parse(raw.as_ref().map(Secret::expose)) {
            CodexRecord::Some(record) if record.issuer == self.tokens.issuer() => {
                LoginMode::Reauth {
                    had_plan_scope: record.has_plan_scope(),
                    generation: record.generation,
                    issuer: record.issuer,
                    client_id: record.client_id,
                    subject: record.subject,
                }
            }
            _ => LoginMode::Register {
                begin_raw: raw,
                issued: None,
            },
        };
        LoginRequest::new(AuthorizeParams {
            endpoint: &self.tokens.authorize_endpoint(),
            redirect_uri,
            host_id,
            mode,
        })
    }

    /// Starts a new authorize of the sign-in that `basis` describes, after a code exchange the
    /// provider refused: new `state`, `nonce` and PKCE for `redirect_uri`, and the `client_id` the
    /// provider issued to a first registration (`issued_client_id`; no `agent_name_hint`, no new
    /// dynamic registration). Nothing is read or written: what the sign-in may overwrite is the
    /// basis of the first authorize, never the store as it is now, so a sign-out or another
    /// sign-in in between still makes the completion `Superseded`.
    pub fn restart_login(
        &self,
        basis: &LoginBasis,
        issued_client_id: Option<&str>,
        host_id: &str,
        redirect_uri: &str,
    ) -> Result<LoginRequest, SiwcError> {
        let mode = match &basis.0 {
            LoginMode::Register { begin_raw, issued } => LoginMode::Register {
                begin_raw: begin_raw.clone(),
                issued: issued_client_id
                    .map(str::to_owned)
                    .or_else(|| issued.clone()),
            },
            reauth @ LoginMode::Reauth { .. } => reauth.clone(),
        };
        LoginRequest::new(AuthorizeParams {
            endpoint: &self.tokens.authorize_endpoint(),
            redirect_uri,
            host_id,
            mode,
        })
    }

    /// Finishes a sign-in: exchanges the code, verifies the ID token, then stores the record
    /// under the lock if the stored text is still what the sign-in started from.
    ///
    /// # Errors
    /// [`SiwcError::Declined`] for a denial (nothing is exchanged),
    /// [`SiwcError::CallbackRejected`] for a callback whose `client_id` is missing, is the
    /// registration placeholder or differs from the registered one,
    /// [`SiwcError::AccountMismatch`] when a different account signed in,
    /// [`SiwcError::Superseded`] when the stored record changed meanwhile, and
    /// transport, token and ID-token errors.
    pub async fn complete_login(
        &self,
        request: LoginRequest,
        callback: LoginCallback,
    ) -> Result<LoginOutcome, SiwcError> {
        let LoginCallback::Code { code, client_id } = callback else {
            return Err(SiwcError::Declined);
        };
        let client_id = match (&request.mode, client_id) {
            (
                LoginMode::Register {
                    issued: Some(own), ..
                },
                Some(id),
            ) if id != *own => return Err(SiwcError::CallbackRejected),
            (
                LoginMode::Register {
                    issued: Some(own), ..
                },
                _,
            ) => own.clone(),
            (LoginMode::Register { .. }, Some(id)) if id != SIWC_REGISTRATION_CLIENT_ID => id,
            (LoginMode::Register { .. }, _) => return Err(SiwcError::CallbackRejected),
            (LoginMode::Reauth { client_id: own, .. }, Some(id)) if id != *own => {
                return Err(SiwcError::CallbackRejected);
            }
            (LoginMode::Reauth { client_id: own, .. }, _) => own.clone(),
        };

        let response = self
            .tokens
            .exchange_code(
                &client_id,
                &code,
                &request.redirect_uri,
                &request.pkce.verifier,
            )
            .await?;
        let id_token = response
            .id_token
            .as_deref()
            .ok_or(SiwcError::Protocol("token response has no ID token"))?;
        let verified = self
            .verify_id_token(id_token, &client_id, &request.nonce)
            .await?;
        if let LoginMode::Reauth { subject, .. } = &request.mode
            && *subject != verified.subject
        {
            return Err(SiwcError::AccountMismatch);
        }
        let refresh_token = response
            .refresh_token
            .clone()
            .filter(|token| !token.is_empty())
            .ok_or(SiwcError::Protocol("token response has no refresh token"))?;
        // What was granted is what the response says. A response without `scope` grants nothing
        // that evorch can rely on: it is not assumed to equal the requested scopes.
        let scopes = response.scopes().unwrap_or_default();
        let expires_at = response
            .expires_at(now_unix())
            .ok_or(SiwcError::Protocol("token response has no expiry"))?;
        let session = SessionTokens {
            access_token: response.access_token,
            refresh_token,
            scopes,
            expires_at,
        };
        let granted = session.has_plan_scope();
        let record = SiwcRecord {
            issuer: self.tokens.issuer().to_owned(),
            client_id,
            subject: verified.subject,
            tokens: Some(session),
            generation: 0,
        };

        let lock = self.lock().await?;
        let current = self.read_raw().await?;
        let (newly_granted, generation) = match &request.mode {
            LoginMode::Register { begin_raw, .. } => {
                if current != *begin_raw {
                    return Err(SiwcError::Superseded);
                }
                let before = match CodexRecord::parse(current.as_ref().map(Secret::expose)) {
                    CodexRecord::Some(stored) => stored.generation,
                    _ => 0,
                };
                (true, before)
            }
            LoginMode::Reauth {
                issuer,
                client_id,
                subject,
                had_plan_scope,
                generation,
            } => {
                // A refresh since the start only rotated tokens of the same session and keeps
                // the generation; a sign-out, another sign-in or a rejected session moved it.
                match CodexRecord::parse(current.as_ref().map(Secret::expose)) {
                    CodexRecord::Some(stored)
                        if stored.issuer == *issuer
                            && stored.client_id == *client_id
                            && stored.subject == *subject
                            && stored.generation == *generation => {}
                    _ => return Err(SiwcError::Superseded),
                }
                (!had_plan_scope, *generation)
            }
        };
        let record = SiwcRecord {
            generation: generation.saturating_add(1),
            ..record
        };
        self.compare_and_write(&lock, &current, Write::Set(encode(&record)?))
            .await?;
        if granted {
            Ok(LoginOutcome::Ready {
                expires_at,
                scope_identity: record.scope_identity(),
                newly_granted_plan_scope: newly_granted,
            })
        } else {
            Ok(LoginOutcome::PlanUsageNotAllowed)
        }
    }

    /// Refreshes the session of `record` while the caller holds the lock and `raw` is the text
    /// that was just read. A terminal rejection of the refresh token ends the session, or
    /// removes the registration for `invalid_client`; both only if the text is unchanged.
    async fn refresh_locked(
        &self,
        lock: &Arc<AccountLock>,
        raw: &Option<Secret>,
        record: &SiwcRecord,
        tokens: &SessionTokens,
    ) -> Result<SiwcAccess, SiwcError> {
        match self
            .tokens
            .refresh(&record.client_id, &tokens.refresh_token)
            .await
        {
            Ok(response) => {
                let now = now_unix();
                let refreshed = SessionTokens {
                    access_token: response.access_token.clone(),
                    refresh_token: response
                        .refresh_token
                        .clone()
                        .filter(|token| !token.is_empty())
                        .unwrap_or_else(|| tokens.refresh_token.clone()),
                    scopes: response.scopes().unwrap_or_else(|| tokens.scopes.clone()),
                    expires_at: response
                        .expires_at(now)
                        .ok_or(SiwcError::Protocol("token response has no expiry"))?,
                };
                let next = SiwcRecord {
                    tokens: Some(refreshed.clone()),
                    ..record.clone()
                };
                self.compare_and_write(lock, raw, Write::Set(encode(&next)?))
                    .await?;
                // A refresh that took the plan scope away is stored (the rotated tokens are the
                // live ones) but its access token is not handed out.
                if !refreshed.has_plan_scope() {
                    return Err(SiwcError::ReauthRequired(ReauthReason::PlanScopeMissing));
                }
                Ok(access(&next, &refreshed))
            }
            Err(SiwcError::Token {
                status: 400..=499,
                code: Some(code),
                ..
            }) if code == "invalid_client" => {
                self.compare_and_write(lock, raw, Write::Delete).await?;
                Err(SiwcError::ReauthRequired(ReauthReason::Missing))
            }
            Err(SiwcError::Token {
                status: 400..=499,
                code: Some(code),
                ..
            }) if TERMINAL_REFRESH_CODES.contains(&code.as_str()) => {
                let ended = SiwcRecord {
                    tokens: None,
                    generation: record.generation.saturating_add(1),
                    ..record.clone()
                };
                self.compare_and_write(lock, raw, Write::Set(encode(&ended)?))
                    .await?;
                Err(SiwcError::ReauthRequired(ReauthReason::SignedOut))
            }
            Err(error) => Err(error),
        }
    }

    async fn revoke(&self, client_id: &str, refresh_token: &str) -> RevokeStatus {
        for attempt in 0..=REVOKE_RETRIES {
            let outcome = tokio::time::timeout(
                REVOKE_ATTEMPT_TIMEOUT,
                self.tokens.revoke(client_id, refresh_token),
            )
            .await
            .unwrap_or(RevokeOutcome::Transient);
            match outcome {
                RevokeOutcome::Revoked => return RevokeStatus::Confirmed,
                RevokeOutcome::Rejected(_) => return RevokeStatus::Unconfirmed,
                RevokeOutcome::Transient if attempt < REVOKE_RETRIES => {
                    tokio::time::sleep(REVOKE_RETRY_DELAY).await;
                }
                RevokeOutcome::Transient => {}
            }
        }
        RevokeStatus::Unconfirmed
    }

    async fn verify_id_token(
        &self,
        token: &str,
        client_id: &str,
        nonce: &str,
    ) -> Result<VerifiedIdToken, SiwcError> {
        let kid = header_key_id(token)?;
        let mut keys = self.jwks.lock().await;
        let known = kid
            .as_deref()
            .is_none_or(|kid| keys.iter().any(|key| key.kid.as_deref() == Some(kid)));
        if keys.is_empty() || !known {
            *keys = self.tokens.fetch_jwks().await?;
        }
        Ok(verify(
            token,
            &keys,
            &IdTokenExpectations {
                issuer: self.tokens.issuer(),
                client_id,
                nonce,
                now: now_unix(),
            },
        )?)
    }

    /// The record and session that can serve requests, or why none can.
    fn serving(&self, record: CodexRecord) -> Result<(SiwcRecord, SessionTokens), SiwcError> {
        match record {
            CodexRecord::None => Err(SiwcError::ReauthRequired(ReauthReason::Missing)),
            CodexRecord::Legacy => Err(SiwcError::ReauthRequired(ReauthReason::Legacy)),
            CodexRecord::Corrupt => Err(SiwcError::ReauthRequired(ReauthReason::Corrupt)),
            CodexRecord::Some(record) if record.issuer != self.tokens.issuer() => {
                Err(SiwcError::ReauthRequired(ReauthReason::Corrupt))
            }
            CodexRecord::Some(mut record) => match record.tokens.take() {
                None => Err(SiwcError::ReauthRequired(ReauthReason::SignedOut)),
                Some(tokens) if !tokens.has_plan_scope() => {
                    Err(SiwcError::ReauthRequired(ReauthReason::PlanScopeMissing))
                }
                Some(tokens) => {
                    record.tokens = Some(tokens.clone());
                    Ok((record, tokens))
                }
            },
        }
    }

    /// Takes the key's lock. The lock is shared (`Arc`) so that the task that really touches the
    /// store can keep it past a caller that is cancelled: it is released only when the last
    /// holder is done.
    async fn lock(&self) -> Result<Arc<AccountLock>, SiwcError> {
        lock::acquire(&self.key, self.lock_dir.as_deref(), self.lock_wait)
            .await
            .map(Arc::new)
            .map_err(|error| match error {
                LockError::Timeout => SiwcError::LockTimeout,
                LockError::Unavailable => SiwcError::LockUnavailable,
            })
    }

    async fn read_raw(&self) -> Result<Option<Secret>, SiwcError> {
        let store = Arc::clone(&self.store);
        let key = self.key.clone();
        tokio::task::spawn_blocking(move || store.get(&key))
            .await
            .map_err(|_| SiwcError::StoreUnavailable)?
            .map_err(|_| SiwcError::StoreUnavailable)
    }

    /// Writes `next` only if the stored text is still `expected`. The blocking task owns a
    /// share of `lock`, so the lock outlives the comparison and the write even when the caller
    /// is cancelled in between.
    async fn compare_and_write(
        &self,
        lock: &Arc<AccountLock>,
        expected: &Option<Secret>,
        next: Write,
    ) -> Result<(), SiwcError> {
        let store = Arc::clone(&self.store);
        let key = self.key.clone();
        let expected = expected.clone();
        let lock = Arc::clone(lock);
        tokio::task::spawn_blocking(move || {
            let _held = lock;
            let current = store.get(&key).map_err(|_| SiwcError::StoreUnavailable)?;
            if current != expected {
                return Err(SiwcError::Superseded);
            }
            match next {
                Write::Set(json) => store.set(&key, &Secret::from(json)),
                Write::Delete => store.delete(&key),
            }
            .map_err(|_| SiwcError::StoreUnavailable)
        })
        .await
        .map_err(|_| SiwcError::StoreUnavailable)?
    }
}

fn access(record: &SiwcRecord, tokens: &SessionTokens) -> SiwcAccess {
    SiwcAccess {
        access_token: tokens.access_token.clone(),
        expires_at: tokens.expires_at,
        scope_identity: scope_identity(&record.client_id, &record.subject),
    }
}

fn encode(record: &SiwcRecord) -> Result<String, SiwcError> {
    serde_json::to_string(record).map_err(|_| SiwcError::Protocol("record cannot be encoded"))
}

fn needs_refresh(now: u64, expires_at: u64) -> bool {
    expires_at.saturating_sub(now) <= REFRESH_WINDOW_SECS
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use super::super::{SIWC_PLAN_SCOPE, SIWC_SCOPE};
    use super::*;

    // Given: expiries around the window / When: needs_refresh / Then: 300s is inside, 301s is outside, past is inside
    #[test]
    fn the_refresh_window_boundary() {
        assert!(needs_refresh(1000, 1300));
        assert!(!needs_refresh(1000, 1301));
        assert!(needs_refresh(1000, 999));
    }

    // Given: the plan scope constant / When: compared with the requested scopes / Then: it is requested
    #[test]
    fn the_plan_scope_is_requested() {
        assert!(SIWC_SCOPE.split(' ').any(|scope| scope == SIWC_PLAN_SCOPE));
    }
}
