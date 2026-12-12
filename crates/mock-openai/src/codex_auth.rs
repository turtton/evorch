//! Offline Sign in with ChatGPT credential fixtures.
//!
//! The stored record is what the Codex provider reads from the credential store: an issuer, the
//! issued client id, the account (`subject`) and a session. Nothing here is a real credential.

use serde_json::{Value, json};

/// Unix time 2100-01-01T00:00:00Z: a token expiry no test run reaches.
pub const FAR_FUTURE_EXP: u64 = 4_102_444_800;

/// The public authorization server a production-configured client records as the issuer.
pub const AUTH_ISSUER: &str = "https://auth.openai.com";

/// The client id every fixture record carries.
pub const CLIENT_ID: &str = "oaiapp_fixture";

/// The scopes of a session that may use the ChatGPT plan directly.
pub const PLAN_SCOPES: [&str; 6] = [
    "openid",
    "profile",
    "email",
    "offline_access",
    "resource.invoke",
    "chatgpt.tokens.use.direct",
];

/// The stored record of a signed-in account issued by [`AUTH_ISSUER`].
///
/// `subject` names the account; two records with different subjects are different accounts.
pub fn siwc_record(
    access_token: &str,
    refresh_token: &str,
    subject: &str,
    expires_at_unix: u64,
) -> Value {
    siwc_record_for(
        AUTH_ISSUER,
        access_token,
        refresh_token,
        subject,
        expires_at_unix,
    )
}

/// As [`siwc_record`] for a registration issued by `issuer` (a test that points the client at
/// this fixture as its authorization server).
pub fn siwc_record_for(
    issuer: &str,
    access_token: &str,
    refresh_token: &str,
    subject: &str,
    expires_at_unix: u64,
) -> Value {
    json!({
        "issuer": issuer,
        "client_id": CLIENT_ID,
        "subject": subject,
        "tokens": {
            "access_token": access_token,
            "refresh_token": refresh_token,
            "scopes": PLAN_SCOPES,
            "expires_at": expires_at_unix,
        },
    })
}

/// The token endpoint's answer to a refresh: a new access token and a rotated refresh token for
/// the same grant (see [`crate::StreamingMockOpenAi::set_oauth_token_response`]). `expires_in` of `0`
/// makes every later request refresh again.
pub fn token_response(access_token: &str, refresh_token: &str, expires_in: u64) -> Value {
    json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "token_type": "Bearer",
        "expires_in": expires_in,
        "scope": PLAN_SCOPES.join(" "),
    })
}
