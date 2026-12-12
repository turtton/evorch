//! Failures of the SIWC sign-in, refresh and sign-out paths.
//!
//! The messages are technical and never carry a token or a response body. The words a person
//! reads for each case belong to the application layer that maps these variants.

use super::id_token::IdTokenError;

/// Why a stored record cannot serve requests until the person signs in again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReauthReason {
    /// Nothing is stored.
    Missing,
    /// The record is the pre-SIWC device-flow bundle.
    Legacy,
    /// The stored text is not a readable record.
    Corrupt,
    /// The registration is kept but has no session (signed out, or refresh token rejected).
    SignedOut,
    /// The session was not granted the ChatGPT plan scope.
    PlanScopeMissing,
}

/// A SIWC operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SiwcError {
    /// The credential store could not be read or written. Nothing was changed.
    #[error("the credential store is unavailable")]
    StoreUnavailable,
    /// Another holder kept the credential lock past the wait limit.
    #[error("waiting for the credential lock timed out")]
    LockTimeout,
    /// The credential lock file could not be used.
    #[error("the credential lock is unavailable")]
    LockUnavailable,
    /// An OAuth request timed out.
    #[error("the OAuth request timed out")]
    Timeout,
    /// An OAuth request could not be sent or answered.
    #[error("the OAuth request failed")]
    Transport,
    /// An OAuth endpoint refused the request.
    #[error("the OAuth endpoint answered HTTP {status}{}", code.as_deref().map(|c| format!(" ({c})")).unwrap_or_default())]
    Token {
        /// The HTTP status.
        status: u16,
        /// The OAuth `error` code, when the body had one in the expected shape.
        code: Option<String>,
        /// The issuer's short `error_description`, for diagnostics.
        description: Option<String>,
        /// The issuer's request id, for support and diagnostics.
        request_id: Option<String>,
    },
    /// A response did not have the documented shape.
    #[error("unexpected OAuth response: {0}")]
    Protocol(&'static str),
    /// The ID token was refused.
    #[error("ID token verification failed: {0}")]
    IdToken(#[from] IdTokenError),
    /// The person declined access on the consent page.
    #[error("sign-in was declined")]
    Declined,
    /// The callback was not for this sign-in.
    #[error("the callback was rejected")]
    CallbackRejected,
    /// The signed-in account differs from the one this registration belongs to.
    #[error("the signed-in account differs from the registered one")]
    AccountMismatch,
    /// The stored record changed while the operation ran; nothing was overwritten.
    #[error("the stored record changed during the operation")]
    Superseded,
    /// The stored record cannot serve requests until the person signs in again.
    #[error("sign-in is required ({0:?})")]
    ReauthRequired(ReauthReason),
}
