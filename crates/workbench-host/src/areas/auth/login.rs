//! One login: what a flow is, and the session that keeps its single outcome.
//!
//! A flow is what differs between providers (where the browser is sent, how a
//! callback is read, how the code is exchanged). The session is what must not
//! differ: the callback is accepted once, whichever of the loopback listener
//! and a pasted input arrives first, a pasted input is checked against the
//! `state` this login started with, and the outcome is claimed once.
//!
//! Nothing here logs, publishes or stores a callback, a code or a pasted text.
use super::{codex_draft::DraftLoginGuard, draft_sign_ins::DraftSignIns};
use crate::areas::AreaTasks;
use sandbox::Secret;
use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tokio::sync::Notify;
use workbench_protocol::{
    ids::OperationId,
    namespaces::auth::{
        LoginInputOutcome, LoginInputRejection, LoginMethod, LoginPhase, LoginView,
    },
    operation::CancelReason,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a callback carries to the exchange: the code, or the text the flow
/// needs to make it. Never printed.
pub struct Callback(String);

impl Callback {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Callback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Callback(<redacted>)")
    }
}

/// Why a login ended without credentials. Fixed sentences only: the text of a
/// provider error can carry the code it rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFailure {
    PortBusy,
    Network,
    Rejected,
    Unavailable,
    StoreUnavailable,
    /// The credential store could not be read, so the login did not start and nothing was written.
    StoreUnreadable,
    /// The person did not allow evorch on the consent page.
    Declined,
    /// Another account signed in than the one the provider is registered to.
    AccountMismatch,
    /// The sign-in worked but did not grant the ChatGPT plan scope.
    PlanUsageNotAllowed,
    /// The Claude Agent SDK sign-in (ADR 0048): the closed reasons it ends without a saved
    /// credential. The words are the approved M2/M3 mock sentences.
    ///
    /// The pasted code was refused.
    ClaudeCodeRejected,
    /// The service could not be reached.
    ClaudeUnreachable,
    /// The account has Extra Usage on.
    ClaudeExtraUsage,
    /// The account has no Claude plan.
    ClaudeNoPlan,
    /// The sign-in is of another account than the one the provider is bound to.
    ClaudeOtherAccount,
    /// The saved sign-in record cannot be read: only a new provider can use that name.
    ClaudeRecordUnreadable,
    /// The isolated sign-in process did not start or end as it should.
    ClaudeCouldNotStart,
    /// Signed in, but the sign-in could not be made permanent.
    ClaudeNotSaved,
    /// A sign-in is running already.
    ClaudeBusy,
    /// A previous sign-in could not be confirmed stopped.
    ClaudeNeedsRestart,
    /// The provider was changed or removed while the sign-in ran.
    ClaudeProviderChanged,
    /// This build carries no Claude Code.
    ClaudeNoBundle,
    /// This system cannot run the sign-in.
    ClaudeUnsupportedSystem,
}

impl LoginFailure {
    pub const fn message(self) -> &'static str {
        match self {
            Self::PortBusy => "the login callback port is in use; close the other login and retry",
            Self::Network => "the provider could not be reached; retry the login",
            Self::Rejected => "the provider rejected the authorization; start the login again",
            Self::Unavailable => "the login could not run; start it again",
            Self::StoreUnavailable => "the credentials could not be saved",
            Self::StoreUnreadable => "The credential store could not be read; nothing was changed.",
            Self::Declined => {
                "You didn't allow evorch to use your ChatGPT plan, so nothing was changed. Continue with ChatGPT to try again."
            }
            Self::AccountMismatch => {
                "This provider is registered to a different ChatGPT account, so nothing was changed. Continue with ChatGPT and choose that account, or add a new Codex provider for this one."
            }
            Self::PlanUsageNotAllowed => {
                "ChatGPT plan use was not allowed. Continue with ChatGPT again and allow it."
            }
            Self::ClaudeCodeRejected => "The code was rejected. Sign in again to get a new one.",
            Self::ClaudeUnreachable => {
                "Could not reach Claude. Check the connection and try again."
            }
            Self::ClaudeExtraUsage => {
                "Extra Usage is on for this account. Turn it off in your Claude settings, then sign in again."
            }
            Self::ClaudeNoPlan => {
                "This account has no Claude plan. Sign in with a Pro or Max account."
            }
            Self::ClaudeOtherAccount => "To use a different account, add a new provider.",
            Self::ClaudeRecordUnreadable => "Add a new provider to sign in.",
            Self::ClaudeCouldNotStart => "Could not start the sign-in on this machine.",
            Self::ClaudeNotSaved => "Signed in, but the sign-in could not be saved. Try again.",
            Self::ClaudeBusy => "Another sign-in is in progress. Finish or cancel it first.",
            Self::ClaudeNeedsRestart => "Restart evorch to sign in again.",
            Self::ClaudeProviderChanged => {
                "The provider changed during sign-in. Nothing was saved."
            }
            Self::ClaudeNoBundle => {
                "Claude sign-in is not available in this build. Use the Nix build of evorch."
            }
            Self::ClaudeUnsupportedSystem => {
                "Claude sign-in is not available on this system. It needs Linux x86_64 or macOS on Apple silicon."
            }
        }
    }
}

/// The provider side of one login.
pub trait LoginFlow: Send + Sync {
    /// Where the person is sent. Shown by `get_login` only. It changes when [`Self::retry`]
    /// prepared a new authorize.
    fn authorize_url(&self) -> String;

    /// Whether a pasted redirect URL or code can finish this login.
    fn accepts_input(&self) -> bool;

    /// Read a pasted input against this login's own `state`.
    ///
    /// # Errors
    /// `Malformed` for text that is no callback of this flow, `StateMismatch`
    /// for one whose `state` is not this login's. Nothing is consumed.
    fn check_input(&self, input: &str) -> Result<Callback, LoginInputRejection>;

    /// Resolves with the callback the loopback listener receives, never for a
    /// flow without one. The listener stops once `stop` is set.
    fn wait_loopback(&self, stop: Arc<AtomicBool>)
    -> BoxFuture<'_, Result<Callback, LoginFailure>>;

    /// Exchange `callback` for credentials and store them.
    fn complete(&self, callback: Callback) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>>;

    /// Called after `complete` failed: when the provider's procedure is to start the authorization
    /// again (a code it refused as invalid), prepares a fresh authorize (new `state`, `nonce` and
    /// PKCE, keeping what the provider issued to this login) and its callback listener, and
    /// returns `true`. The login then waits for the new callback. `false` ends the login with
    /// the failure. A flow retries at most once.
    fn retry(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    /// Whether a person cancelled this login while it was being finished: a failure then ends it
    /// as cancelled. Only a flow that accepts such a cancel says so.
    fn cancel_requested(&self) -> bool {
        false
    }

    /// Runs `rearm`, which puts the login back to waiting after [`Self::retry`], unless a cancel
    /// this flow accepted forbids it. `false` when the login does not wait again.
    fn rearm_with(&self, rearm: &mut dyn FnMut() -> bool) -> bool {
        rearm()
    }

    /// Give back what the login holds while it waits (the loopback port). Called
    /// once the wait is over, after the stop flag was set and before the outcome
    /// is written, so a settled login never keeps a port. Resolves when the
    /// resources are gone; a flow that holds none keeps the default.
    fn release(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Called once when the login is over, whatever way it ended and whether or not
    /// [`Self::complete`] ran: gives back what a login that took a code but was never completed
    /// still holds (the gate refused the exchange). Idempotent; a flow that holds nothing keeps
    /// the default.
    fn end(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// What a sign-out did besides ending the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignOutReport {
    /// The provider could not confirm that it revoked the access. The session is gone from this
    /// device either way.
    pub revocation_unconfirmed: bool,
}

/// Starts flows. Production drives the real providers; a test supplies its own.
pub trait LoginStarter: Send + Sync {
    /// Prepare a login for `method`, whose credentials live under `account`.
    /// Cheap and synchronous: it binds a loopback port and builds the URL, and
    /// waits for nothing.
    ///
    /// # Errors
    /// `PortBusy` or `Unavailable` when the login cannot be offered at all.
    fn begin(&self, method: LoginMethod, account: &str)
    -> Result<Arc<dyn LoginFlow>, LoginFailure>;

    /// Sign in with an API key the person typed instead of a browser login
    /// (Cursor). The key is exchanged with the provider and the result stored
    /// under `account`; the key is kept only inside the stored login (the provider re-exchanges it to
    /// renew the access token) and is never returned to a client. Returns when
    /// the credentials expire, when the provider says so.
    ///
    /// # Errors
    /// `Unavailable` when the provider has no API-key sign-in.
    fn exchange_api_key(
        &self,
        method: LoginMethod,
        account: &str,
        key: Secret,
    ) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
        let _ = (method, account, key);
        Box::pin(async { Err(LoginFailure::Unavailable) })
    }

    /// Sign out of `method`'s provider under `account`: end the session at the provider and on
    /// this device while the registration stays. `None` when this provider has no sign-out and a
    /// stored credential is simply deleted.
    ///
    /// # Errors
    /// `StoreUnavailable` when the store could not be read or written; nothing was changed.
    fn sign_out(
        &self,
        method: LoginMethod,
        account: &str,
    ) -> BoxFuture<'_, Result<Option<SignOutReport>, LoginFailure>> {
        let _ = (method, account);
        Box::pin(async { Ok(None) })
    }

    /// Prepare the Codex sign-in of a provider that is not saved (an Add form): the credential is
    /// held in memory and kept in `target` for a save. Synchronous and blocking like
    /// [`Self::begin`].
    ///
    /// # Errors
    /// As [`Self::begin`]; `Unavailable` when this starter has no such sign-in.
    fn begin_codex_draft(
        &self,
        login_id: OperationId,
        target: CodexDraftTarget,
    ) -> Result<Arc<dyn LoginFlow>, LoginFailure> {
        let _ = (login_id, target);
        Err(LoginFailure::Unavailable)
    }

    /// Prepare the Claude Agent SDK sign-in of `target` (ADR 0048): the pinned Claude Code's own
    /// login in its sandbox, which waits for the code the page shows. Never reads or writes a
    /// keychain. `login_id` names the sign-in a draft is kept under.
    ///
    /// # Errors
    /// A closed reason the sign-in cannot start.
    fn begin_claude_sdk(
        &self,
        login_id: OperationId,
        target: SdkTarget,
    ) -> BoxFuture<'_, Result<Arc<dyn LoginFlow>, LoginFailure>> {
        let _ = (login_id, target);
        Box::pin(async { Err(LoginFailure::Unavailable) })
    }
}

/// Where a Codex sign-in of an Add form is kept, and what orders it with a person's cancel.
pub struct CodexDraftTarget {
    pub(super) drafts: Arc<DraftSignIns>,
    pub(super) tasks: AreaTasks,
    pub(super) guard: Arc<DraftLoginGuard>,
}

/// What a Claude Agent SDK sign-in is for.
#[derive(Debug, Clone)]
pub enum SdkTarget {
    /// A provider that is saved: the sign-in is made permanent when it succeeds.
    Saved { profile: String },
    /// A provider of an Add form that is not saved: the sign-in is kept until it is saved or
    /// dropped.
    Draft,
}

struct Inner {
    phase: LoginPhase,
    /// A callback was committed (from either source).
    input_used: bool,
    callback: Option<Callback>,
    /// A person cancelled while the login waited; the login task writes the
    /// outcome once the listener is released.
    cancelled: Option<CancelReason>,
}

pub(super) struct Session {
    pub(super) login_id: OperationId,
    pub(super) profile: String,
    pub(super) method: LoginMethod,
    pub(super) flow: Arc<dyn LoginFlow>,
    deadline: Instant,
    inner: Mutex<Inner>,
    pub(super) wake: Notify,
    /// Tells a blocking loopback listener to stop.
    pub(super) stop_listener: Arc<AtomicBool>,
}

impl Session {
    pub(super) fn new(
        login_id: OperationId,
        profile: String,
        method: LoginMethod,
        flow: Arc<dyn LoginFlow>,
        deadline: Instant,
    ) -> Self {
        Self {
            login_id,
            profile,
            method,
            flow,
            deadline,
            inner: Mutex::new(Inner {
                phase: LoginPhase::Waiting,
                input_used: false,
                callback: None,
                cancelled: None,
            }),
            wake: Notify::new(),
            stop_listener: Arc::new(AtomicBool::new(false)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// When the whole login attempt ends, whatever authorize it is waiting on.
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) fn phase(&self) -> LoginPhase {
        self.lock().phase
    }

    pub(super) fn view(&self) -> LoginView {
        let inner = self.lock();
        let live = inner.phase != LoginPhase::Settled;
        LoginView {
            login_id: self.login_id.clone(),
            profile: self.profile.clone(),
            method: self.method,
            phase: inner.phase,
            authorize_url: live.then(|| self.flow.authorize_url()),
            accepts_input: inner.phase == LoginPhase::Waiting && self.flow.accepts_input(),
        }
    }

    /// A pasted input. Only the first callback of this login is committed.
    pub(super) fn submit(&self, input: &str, now: Instant) -> LoginInputOutcome {
        let reject = |reason| LoginInputOutcome::Rejected { reason };
        let mut inner = self.lock();
        if inner.input_used {
            return reject(LoginInputRejection::AlreadyUsed);
        }
        if inner.phase != LoginPhase::Waiting {
            return reject(LoginInputRejection::NotWaiting);
        }
        if now >= self.deadline {
            return reject(LoginInputRejection::Expired);
        }
        if !self.flow.accepts_input() {
            return reject(LoginInputRejection::NotWaiting);
        }
        match self.flow.check_input(input) {
            Ok(callback) => {
                inner.phase = LoginPhase::Completing;
                inner.input_used = true;
                inner.callback = Some(callback);
                drop(inner);
                self.wake.notify_one();
                LoginInputOutcome::Accepted
            }
            Err(reason) => reject(reason),
        }
    }

    /// The loopback listener's callback. `false` when another source won.
    pub(super) fn commit_loopback(&self, callback: Callback) -> bool {
        let mut inner = self.lock();
        if inner.input_used || inner.phase != LoginPhase::Waiting {
            return false;
        }
        inner.phase = LoginPhase::Completing;
        inner.input_used = true;
        inner.callback = Some(callback);
        true
    }

    pub(super) fn take_callback(&self) -> Option<Callback> {
        self.lock().callback.take()
    }

    /// Claim the outcome while nothing was committed yet (a person's cancel, a
    /// restart, the deadline). `false` when a callback was committed or the
    /// outcome was claimed already.
    pub(super) fn claim_while_waiting(&self) -> bool {
        let mut inner = self.lock();
        if inner.phase != LoginPhase::Waiting {
            return false;
        }
        inner.phase = LoginPhase::Settled;
        inner.callback = None;
        drop(inner);
        self.stop_listener.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        true
    }

    /// A person's cancel while nothing was committed. The outcome is written by
    /// the login task (see `take_cancel`), after the listener was released.
    pub(super) fn cancel(&self) -> bool {
        let mut inner = self.lock();
        if inner.phase != LoginPhase::Waiting {
            return false;
        }
        inner.phase = LoginPhase::Settled;
        inner.callback = None;
        inner.cancelled = Some(CancelReason::Requested);
        drop(inner);
        self.stop_listener.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        true
    }

    /// The reason a person's cancel left, once.
    pub(super) fn take_cancel(&self) -> Option<CancelReason> {
        self.lock().cancelled.take()
    }

    /// Back to waiting for a callback after a failed exchange whose flow prepared a new
    /// authorize. `false` when the login is no longer completing (it was settled meanwhile).
    pub(super) fn rearm(&self) -> bool {
        let mut inner = self.lock();
        if inner.phase != LoginPhase::Completing {
            return false;
        }
        inner.phase = LoginPhase::Waiting;
        inner.input_used = false;
        inner.callback = None;
        drop(inner);
        self.stop_listener.store(false, Ordering::SeqCst);
        true
    }

    /// Claim the outcome from any phase; `false` when it was claimed already.
    pub(super) fn claim(&self) -> bool {
        let mut inner = self.lock();
        if inner.phase == LoginPhase::Settled {
            return false;
        }
        inner.phase = LoginPhase::Settled;
        inner.callback = None;
        drop(inner);
        self.stop_listener.store(true, Ordering::SeqCst);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Fixed {
        state: &'static str,
    }

    impl LoginFlow for Fixed {
        fn authorize_url(&self) -> String {
            "https://example.invalid/authorize".to_owned()
        }

        fn accepts_input(&self) -> bool {
            true
        }

        fn check_input(&self, input: &str) -> Result<Callback, LoginInputRejection> {
            match input.split_once('#') {
                None => Err(LoginInputRejection::Malformed),
                Some((_, state)) if state != self.state => Err(LoginInputRejection::StateMismatch),
                Some((code, _)) => Ok(Callback::new(code)),
            }
        }

        fn wait_loopback(
            &self,
            _stop: Arc<AtomicBool>,
        ) -> BoxFuture<'_, Result<Callback, LoginFailure>> {
            Box::pin(std::future::pending())
        }

        fn complete(&self, _: Callback) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
            Box::pin(async { Ok(None) })
        }
    }

    fn session(deadline: Instant) -> Session {
        Session::new(
            OperationId::new("login-1").unwrap(),
            "codex".into(),
            LoginMethod::Claude,
            Arc::new(Fixed { state: "s1" }),
            deadline,
        )
    }

    fn rejected(outcome: LoginInputOutcome) -> LoginInputRejection {
        match outcome {
            LoginInputOutcome::Rejected { reason } => reason,
            LoginInputOutcome::Accepted => panic!("accepted"),
        }
    }

    #[test]
    fn a_pasted_input_must_carry_this_logins_state_and_is_used_once() {
        let now = Instant::now();
        let session = session(now + Duration::from_secs(60));
        assert_eq!(
            rejected(session.submit("code-only", now)),
            LoginInputRejection::Malformed
        );
        assert_eq!(
            rejected(session.submit("code#other", now)),
            LoginInputRejection::StateMismatch
        );
        assert_eq!(session.phase(), LoginPhase::Waiting);
        assert_eq!(session.submit("code#s1", now), LoginInputOutcome::Accepted);
        assert_eq!(
            rejected(session.submit("code#s1", now)),
            LoginInputRejection::AlreadyUsed
        );
        assert_eq!(session.take_callback().unwrap().expose(), "code");
    }

    #[test]
    fn the_first_of_loopback_and_paste_is_committed() {
        let now = Instant::now();
        let loopback_first = session(now + Duration::from_secs(60));
        assert!(loopback_first.commit_loopback(Callback::new("from-loopback")));
        assert_eq!(
            rejected(loopback_first.submit("late#s1", now)),
            LoginInputRejection::AlreadyUsed
        );
        assert_eq!(
            loopback_first.take_callback().unwrap().expose(),
            "from-loopback"
        );

        let paste_first = session(now + Duration::from_secs(60));
        assert_eq!(
            paste_first.submit("pasted#s1", now),
            LoginInputOutcome::Accepted
        );
        assert!(!paste_first.commit_loopback(Callback::new("from-loopback")));
        assert_eq!(paste_first.take_callback().unwrap().expose(), "pasted");
    }

    #[test]
    fn an_input_after_the_deadline_or_the_end_is_refused() {
        let now = Instant::now();
        let expired = session(now);
        assert_eq!(
            rejected(expired.submit("code#s1", now)),
            LoginInputRejection::Expired
        );
        let ended = session(now + Duration::from_secs(60));
        assert!(ended.claim_while_waiting());
        assert_eq!(
            rejected(ended.submit("code#s1", now)),
            LoginInputRejection::NotWaiting
        );
        assert!(ended.view().authorize_url.is_none());
    }

    #[test]
    fn a_committed_callback_is_not_cancelled_as_waiting() {
        let session = session(Instant::now() + Duration::from_secs(60));
        assert!(session.commit_loopback(Callback::new("c")));
        assert!(!session.claim_while_waiting());
        assert!(session.claim());
        assert!(!session.claim());
    }
}
