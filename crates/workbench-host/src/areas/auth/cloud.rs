//! The cloud provider token of the `auth` area (ADR 0056 §8).
//!
//! The token goes into the credential store the core already holds, under the key
//! `evorch cloud token` uses for the same config directory; a second store opened on that
//! directory could drop what the first one wrote. The provider is never asked about it.
//!
//! Only a live verified local human may store, remove or look for it. The right is asked when
//! the command is accepted, again once the cloud operations before it are done, and by the
//! store itself after each wait inside a call.

use std::sync::{Arc, PoisonError};

use cloud::{CloudError, ProviderKind, token, token::Token};
use core_instance::ConfigIdentity;
use sandbox::{CredentialError, CredentialStore, KeyringGate, Secret};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    namespaces::auth::{
        AuthCommand, AuthEvent, AuthOperationKind, CloudCredential, CloudProvider, CloudTokenState,
    },
};

use super::{AuthArea, Failure, Inner, Submitted, Work, digest_of, error, lock};
use crate::bootstrap::restart::HostCommandPermit;
use crate::issue_submission::VerifiedLocal;

const NEEDS_HUMAN: &str = "the cloud token needs a verified local human";

pub(super) struct CloudWork {
    action: CloudAction,
    proof: VerifiedLocal,
}

enum CloudAction {
    Store(Token),
    Remove,
    Refresh,
}

impl CloudAction {
    const fn name(&self) -> &'static str {
        match self {
            Self::Store(_) => "store",
            Self::Remove => "remove",
            Self::Refresh => "refresh",
        }
    }
}

/// The core's store as one operation may use it: every call is refused once its human is gone.
struct Gated<'a> {
    store: &'a dyn CredentialStore,
    gate: &'a KeyringGate,
}

impl CredentialStore for Gated<'_> {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.store.get_gated(key, self.gate)
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.store.set_gated(key, value, self.gate)
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.store.delete_gated(key, self.gate)
    }
}

fn require_live(verified: Option<VerifiedLocal>) -> Result<VerifiedLocal, WorkbenchError> {
    verified
        .filter(VerifiedLocal::is_live)
        .ok_or_else(|| error(ErrorCode::PermissionDenied, NEEDS_HUMAN, RetryAdvice::Never))
}

fn refused() -> Failure {
    Failure {
        code: ErrorCode::PermissionDenied,
        message: NEEDS_HUMAN,
    }
}

impl AuthArea {
    /// Accept a cloud token command.
    ///
    /// # Errors
    /// `PermissionDenied` without a live verified local human, `InvalidRequest` for a value that
    /// cannot be a token, and the refusals of any auth command.
    pub(crate) fn submit_cloud(
        &self,
        command: AuthCommand,
        verified: Option<VerifiedLocal>,
        accepted: Option<HostCommandPermit>,
    ) -> Result<Submitted, WorkbenchError> {
        let inner = self.inner()?;
        let proof = require_live(verified)?;
        let (id, kind, digest, action): (_, _, &[u8], _) = match command {
            AuthCommand::StoreCloudToken(store) => {
                let token = Token::parse(store.value.expose()).map_err(|_| {
                    error(
                        ErrorCode::InvalidRequest,
                        "the token must be 8 to 8192 printable ASCII characters",
                        RetryAdvice::UserActionRequired,
                    )
                })?;
                (
                    store.operation_id,
                    AuthOperationKind::StoreCloudToken,
                    b"store_cloud_token",
                    CloudAction::Store(token),
                )
            }
            AuthCommand::RemoveCloudToken(remove) => (
                remove.operation_id,
                AuthOperationKind::RemoveCloudToken,
                b"remove_cloud_token",
                CloudAction::Remove,
            ),
            AuthCommand::RefreshCloudCredential(refresh) => (
                refresh.operation_id,
                AuthOperationKind::RefreshCloudCredential,
                b"refresh_cloud_credential",
                CloudAction::Refresh,
            ),
            _ => {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "this is not a cloud token command",
                    RetryAdvice::Never,
                ));
            }
        };
        inner.start_operation(
            id,
            kind,
            None,
            // The value is left out, as for a provider key.
            digest_of(&[digest, b"fly"]),
            accepted,
            Work::Cloud(CloudWork { action, proof }),
        )
    }

    /// What the core knows of the token of `provider`. It never reads the credential store.
    ///
    /// # Errors
    /// `PermissionDenied` without a live verified local human.
    pub(crate) fn cloud_credential(
        &self,
        provider: CloudProvider,
        verified: Option<VerifiedLocal>,
    ) -> Result<CloudCredential, WorkbenchError> {
        let inner = self.inner()?;
        require_live(verified)?;
        Ok(CloudCredential {
            provider,
            state: lock(&inner.state).cloud,
        })
    }
}

impl Inner {
    pub(super) async fn execute_cloud(self: &Arc<Self>, work: CloudWork) -> Result<(), Failure> {
        let inner = self.clone();
        let outcome = Self::blocking(move || inner.run_cloud(work)).await;
        // What the core knows may have changed however the operation ended.
        self.publish(AuthEvent::CloudCredentialChanged {
            provider: CloudProvider::Fly,
        });
        outcome?
    }

    /// Blocks on the store. The lock keeps what the core knows in step with what the last
    /// finished operation did.
    fn run_cloud(&self, work: CloudWork) -> Result<(), Failure> {
        let CloudWork { action, proof } = work;
        let gate: KeyringGate = Arc::new(move || proof.is_live());
        let _serial = self
            .cloud_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !gate() {
            return Err(refused());
        }
        let op = action.name();
        let state = match self.apply_cloud(&gate, action) {
            Ok(state) => state,
            // Only the gate ends a call of the core's store as cancelled: nothing was done.
            Err(CloudError::Credential(CredentialError::KeychainCancelled)) => {
                return Err(refused());
            }
            // Whatever else failed, a write already handed to the keyring may still complete,
            // even if the human left meanwhile: the earlier answer cannot be kept.
            Err(failure) => {
                tracing::warn!(
                    kind = failure.kind().as_str(),
                    op,
                    "the cloud token operation failed"
                );
                lock(&self.state).cloud = CloudTokenState::Unavailable;
                return Err(Failure {
                    code: ErrorCode::StorageUnavailable,
                    message: "the credential store could not be used",
                });
            }
        };
        lock(&self.state).cloud = state;
        Ok(())
    }

    fn apply_cloud(
        &self,
        gate: &KeyringGate,
        action: CloudAction,
    ) -> Result<CloudTokenState, CloudError> {
        // The config directory's identity names the key, as it does for the CLI.
        let identity =
            ConfigIdentity::new(&self.config_dir).map_err(|_| CloudError::InvalidInput {
                what: "config directory",
            })?;
        let key = token::key(ProviderKind::Fly, identity.identity());
        let store = Gated {
            store: self.credentials.as_ref(),
            gate,
        };
        Ok(match action {
            CloudAction::Store(value) => {
                token::store(&store, &key, &value)?;
                CloudTokenState::Set
            }
            CloudAction::Remove => {
                token::delete(&store, &key)?;
                CloudTokenState::Unset
            }
            CloudAction::Refresh => {
                if token::is_set(&store, &key)? {
                    CloudTokenState::Set
                } else {
                    CloudTokenState::Unset
                }
            }
        })
    }
}
