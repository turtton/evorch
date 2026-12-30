//! Sign in with ChatGPT (SIWC): the OAuth foundation of the Codex provider.
//!
//! The pieces are independent of any wire format. [`SiwcAccount`] owns one credential key: it
//! reads the stored record on every use, serializes every writer with [`lock`], and never keeps
//! a token in memory between calls.

mod account;
mod error;
mod host_id;
mod id_token;
mod lock;
mod login;
mod loopback;
mod record;
mod token;

pub use account::{
    CredentialState, LoginOutcome, MoveError, QuotaTokenUnavailable, RevokeStatus, SignOutOutcome,
    SiwcAccess, SiwcAccount, SiwcConfig,
};
pub use error::{ReauthReason, SiwcError};
pub use host_id::{CODEX_AGENT_HOST_ID_FILE, CodexAgentHostId};
pub use id_token::{
    IdTokenError, IdTokenExpectations, Jwk, VerifiedIdToken, header_key_id, verify,
};
pub use lock::{AccountLock, LockError, acquire as acquire_lock, lock_path};
pub use login::{LoginBasis, LoginCallback, LoginRequest};
pub use loopback::{LoopbackError, LoopbackServer};
pub use record::{CodexRecord, SessionTokens, SiwcRecord, scope_identity};
pub use token::{AUTHORIZATION_CODE_FORM_KEYS, RevokeOutcome, TokenClient, TokenResponse};

/// The authorization server of Sign in with ChatGPT.
pub const SIWC_AUTH_BASE_URL: &str = "https://auth.openai.com";
/// The resource the sign-in grants access to.
pub const SIWC_RESOURCE: &str = "https://api.openai.com/v1";
/// The `client_id` that asks the issuer for a dynamic registration. It is never stored.
pub const SIWC_REGISTRATION_CLIENT_ID: &str = "dynamic_agent_client";
/// The `agent_name_hint` of a registration.
pub const SIWC_AGENT_NAME: &str = "evorch";
/// The scopes requested at sign-in.
pub const SIWC_SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The scope that allows the ChatGPT plan to pay for requests.
pub const SIWC_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Loopback ports tried for the redirect, in order.
pub const SIWC_CALLBACK_PORTS: [u16; 2] = [1455, 1457];
/// Path of the loopback redirect.
pub const SIWC_CALLBACK_PATH: &str = "/auth/callback";
