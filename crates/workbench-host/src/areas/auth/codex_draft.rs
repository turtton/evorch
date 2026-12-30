//! The Codex sign-in of a provider that is not saved yet (an Add form). Until the provider is
//! saved the credential is held in memory only: nothing of it is written to the credential store.
//!
//! - [`HeldStore`] is the in-memory store of one draft login.
//! - [`DraftLoginGuard`] puts a person's cancel in one order with what the login does.
//! - [`HeldCodex`] is the sign-in kept for a save. A save moves it to the credential store; dropped
//!   otherwise, its token is revoked on a best-effort basis.
//!
//! Once the producers are closed (the start of a stop) no draft request is made and none is
//! waited for: the credential is dropped as it is.
//!
//! Only fixed codes are logged: never a token or an account.
use super::draft_sign_ins::{HeldSignIn, KeepRefusal};
use crate::areas::AreaTasks;
use providers::provider::codex::siwc::{MoveError, RevokeStatus, SiwcAccount};
use routing::factory::FactoryOptions;
use runtime::producer::ProducerGate;
use sandbox::{CredentialError, CredentialStore, Secret};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use workbench_protocol::namespaces::auth::LoginMethod;

/// The log target of the Codex draft sign-in; its lines carry fixed codes only.
pub const CODEX_DRAFT_LOG_TARGET: &str = "workbench_host::codex_draft";

fn guarded<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Resolves once the producers of `gate` are closed. A pause does not count.
pub(crate) async fn producers_closed(gate: ProducerGate) {
    let mut changes = gate.subscribe_admission();
    while !gate.is_closed() {
        if changes.changed().await.is_err() {
            break;
        }
    }
}

/// Holds a draft login whose new authorize is prepared until the test lets it wait again.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct RearmPause {
    /// Notified when a login stops here.
    pub reached: tokio::sync::Notify,
    /// Notify to let it go on.
    pub resume: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-support"))]
impl RearmPause {
    pub(super) async fn wait(&self) {
        self.reached.notify_one();
        self.resume.notified().await;
    }
}

/// The credential store of one draft login: one entry under one key, in memory.
pub(super) struct HeldStore {
    key: String,
    value: Mutex<Option<Secret>>,
}

impl HeldStore {
    /// The store of the draft login `login_id`; its key is unique to that login.
    pub(super) fn new(login_id: &str) -> Self {
        Self {
            key: format!("codex-draft-{login_id}"),
            value: Mutex::new(None),
        }
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    fn own(&self, key: &str) -> Result<MutexGuard<'_, Option<Secret>>, CredentialError> {
        if key != self.key {
            return Err(CredentialError::Io {
                detail: "the draft credential store holds one key only".into(),
            });
        }
        Ok(guarded(&self.value))
    }
}

impl CredentialStore for HeldStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        Ok((key == self.key)
            .then(|| guarded(&self.value).clone())
            .flatten())
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        *self.own(key)? = Some(value.clone());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        *self.own(key)? = None;
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Stage {
    #[default]
    Open,
    Cancelled,
    /// The sign-in of this login is kept for a save.
    Held,
}

/// What a login was when a cancel reached it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Before {
    Open,
    Held,
    Cancelled,
}

/// Orders a person's cancel of one draft login with the hold and the rearm of that login.
///
/// Its lock is the outermost one: what runs under it may take the service state, the session, the
/// held sign-ins and the task registry, and none of those take it. No I/O runs under it.
#[derive(Debug, Default)]
pub struct DraftLoginGuard(Mutex<Stage>);

impl DraftLoginGuard {
    /// Cancels, and runs `then` with what the login was, before anything else of the login moves.
    pub(super) fn cancel<R>(&self, then: impl FnOnce(Before) -> R) -> R {
        let mut stage = guarded(&self.0);
        let before = match *stage {
            Stage::Open => Before::Open,
            Stage::Held => Before::Held,
            Stage::Cancelled => Before::Cancelled,
        };
        *stage = Stage::Cancelled;
        then(before)
    }

    pub(super) fn is_cancelled(&self) -> bool {
        *guarded(&self.0) == Stage::Cancelled
    }

    /// Keeps `held` unless the login was cancelled; `hold` answers whether it was kept. A
    /// cancelled login gets `held` back, to be dropped outside the lock.
    pub(super) fn settle_hold<H, D>(
        &self,
        held: H,
        hold: impl FnOnce(H) -> (bool, D),
    ) -> Result<(bool, D), H> {
        let mut stage = guarded(&self.0);
        if *stage == Stage::Cancelled {
            return Err(held);
        }
        let (kept, displaced) = hold(held);
        if kept {
            *stage = Stage::Held;
        }
        Ok((kept, displaced))
    }

    /// Runs `rearm` unless the login was cancelled.
    pub(super) fn rearm_with(&self, rearm: &mut dyn FnMut() -> bool) -> bool {
        let stage = guarded(&self.0);
        *stage != Stage::Cancelled && rearm()
    }
}

/// What a [`HeldCodex`] holds until it is saved or dropped.
pub(super) struct HeldParts {
    /// The account over `store`.
    pub(super) siwc: Arc<SiwcAccount>,
    pub(super) store: Arc<HeldStore>,
    /// The credential store of the core, written only by a save.
    pub(super) real_store: Arc<dyn CredentialStore>,
    /// How the account over `real_store` is built (with the cross-process lock directory).
    pub(super) options: FactoryOptions,
}

/// The Codex sign-in of a provider that is not saved yet.
pub(super) struct HeldCodex {
    /// `None` once a commit took it: a sign-in that was saved, or tried to be, is never revoked.
    inner: Option<HeldParts>,
    /// The keychain account a save writes, chosen by the core.
    target_account: String,
    tasks: AreaTasks,
}

impl HeldCodex {
    pub(super) fn new(parts: HeldParts, tasks: AreaTasks) -> Self {
        Self {
            inner: Some(parts),
            target_account: format!("evorch-codex-{}", uuid::Uuid::new_v4().simple()),
            tasks,
        }
    }
}

impl HeldSignIn for HeldCodex {
    fn method(&self) -> LoginMethod {
        LoginMethod::Codex
    }

    fn models(&self) -> &[String] {
        &[]
    }

    fn precheck(&self, _: &str) -> Result<(), KeepRefusal> {
        Ok(())
    }

    fn draft_credential(&self) -> Option<(String, Arc<dyn CredentialStore>)> {
        let parts = self.inner.as_ref()?;
        Some((parts.store.key().to_owned(), parts.store.clone()))
    }

    fn target_account(&self) -> Option<&str> {
        Some(&self.target_account)
    }

    /// Writes the session under [`Self::target_account`], whatever the provider is called.
    /// Blocks: it runs on the blocking pool of a runtime.
    fn commit(mut self: Box<Self>, _name: &str) -> Result<(), KeepRefusal> {
        let parts = self.inner.take().ok_or(KeepRefusal::Failed)?;
        let moved = parts
            .options
            .codex_account(parts.real_store.clone(), &self.target_account)
            .map_err(MoveError::NotWritten)
            .and_then(|target| {
                tokio::runtime::Handle::current().block_on(parts.siwc.move_into(&target))
            });
        match moved {
            Ok(()) => Ok(()),
            Err(MoveError::NotWritten(_)) => {
                tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "commit_not_written");
                Err(KeepRefusal::Unusable)
            }
            Err(MoveError::Unconfirmed) => {
                tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "commit_unconfirmed");
                Err(KeepRefusal::Failed)
            }
        }
    }
}

impl Drop for HeldCodex {
    fn drop(&mut self) {
        if let Some(parts) = self.inner.take() {
            revoke(&self.tasks, parts);
        }
    }
}

/// Revokes the dropped sign-in in a task of its own, unless the host is stopping. Returns at once.
fn revoke(tasks: &AreaTasks, parts: HeldParts) {
    let gate = tasks.producer_gate();
    if gate.is_closed() {
        tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "revoke_skipped", reason = "stopping");
        return;
    }
    let spawned = tasks.spawn("codex-draft-revoke", move |mut stop| async move {
        tokio::select! {
            biased;
            () = stop.stopped() => {
                tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "revoke_abandoned");
            }
            () = producers_closed(gate) => {
                tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "revoke_abandoned");
            }
            outcome = parts.siwc.sign_out() => match outcome {
                Ok(outcome) if outcome.revoke == RevokeStatus::Unconfirmed => {
                    tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "revocation_unconfirmed");
                }
                Ok(_) => {}
                Err(_) => tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "revoke_failed"),
            },
        }
        Ok(())
    });
    if spawned.is_err() {
        tracing::warn!(target: CODEX_DRAFT_LOG_TARGET, code = "revoke_skipped", reason = "refused");
    }
}

#[cfg(test)]
mod tests;
