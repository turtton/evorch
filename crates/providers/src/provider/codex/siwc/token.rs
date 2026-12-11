//! The SIWC authorization server's token, revoke and JWKS endpoints.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;

use super::SIWC_RESOURCE;
use super::error::SiwcError;
use super::id_token::Jwk;
use crate::http::build_http_client_without_redirects;

/// Largest error or JWKS body that is read.
const MAX_BODY_BYTES: usize = 64 * 1024;
/// Longest OAuth `error` code that is kept.
const MAX_CODE_LEN: usize = 64;
/// Total time one OAuth request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// The token endpoint's success body. Every secret is redacted from `Debug`.
#[derive(Deserialize)]
pub struct TokenResponse {
    /// New access token.
    pub access_token: String,
    /// New refresh token; absent when the old one stays valid.
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// ID token, present at the authorization-code exchange.
    #[serde(default)]
    pub id_token: Option<String>,
    /// Space-separated granted scopes.
    #[serde(default)]
    pub scope: Option<String>,
    /// Lifetime of the access token in seconds.
    #[serde(default)]
    pub expires_in: Option<serde_json::Number>,
}

impl fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenResponse")
            .field("scope", &self.scope)
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

impl TokenResponse {
    /// The granted scopes, when the response states them.
    #[must_use]
    pub fn scopes(&self) -> Option<Vec<String>> {
        self.scope
            .as_deref()
            .map(|scope| scope.split_whitespace().map(str::to_owned).collect())
    }

    /// When the access token expires: `now + expires_in`, else the JWT `exp` of the token.
    #[must_use]
    pub fn expires_at(&self, now: u64) -> Option<u64> {
        let lifetime = self
            .expires_in
            .as_ref()
            .and_then(|n| n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)));
        lifetime
            .map(|seconds| now.saturating_add(seconds))
            .or_else(|| jwt_exp(&self.access_token))
    }
}

fn jwt_exp(token: &str) -> Option<u64> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_u64()
}

/// What the revoke endpoint said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeOutcome {
    /// HTTP 2xx: the token is revoked (RFC 7009 also answers 200 for an unknown token).
    Revoked,
    /// A 4xx that a retry cannot fix.
    Rejected(u16),
    /// A transport failure, timeout or 5xx that a retry may fix.
    Transient,
}

/// HTTP client for the authorization server at one base URL.
#[derive(Clone)]
pub struct TokenClient {
    base: String,
    http: reqwest::Client,
}

/// The form keys of the authorization-code exchange, for diagnostics (values are never shown).
pub const AUTHORIZATION_CODE_FORM_KEYS: [&str; 6] = [
    "grant_type",
    "code",
    "redirect_uri",
    "client_id",
    "code_verifier",
    "resource",
];

impl TokenClient {
    /// A client without redirects and with a bounded request time.
    ///
    /// # Errors
    /// [`SiwcError::Transport`] when the HTTP client cannot be built.
    pub fn new(auth_base_url: &str) -> Result<Self, SiwcError> {
        Ok(Self {
            base: auth_base_url.trim_end_matches('/').to_owned(),
            http: build_http_client_without_redirects(Some(REQUEST_TIMEOUT))
                .map_err(|_| SiwcError::Transport)?,
        })
    }

    /// The issuer: the base URL without a trailing slash.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.base
    }

    /// `{base}/api/accounts/authorize`.
    #[must_use]
    pub fn authorize_endpoint(&self) -> String {
        format!("{}/api/accounts/authorize", self.base)
    }

    fn token_endpoint(&self) -> String {
        format!("{}/api/accounts/oauth/token", self.base)
    }

    fn revoke_endpoint(&self) -> String {
        format!("{}/api/accounts/oauth/revoke", self.base)
    }

    fn jwks_endpoint(&self) -> String {
        format!("{}/.well-known/jwks.json", self.base)
    }

    /// Exchanges an authorization code. The form carries the issued `client_id`, the code, the
    /// verifier, the same `redirect_uri` and the same `resource` as the authorize request
    /// (see [`AUTHORIZATION_CODE_FORM_KEYS`]); there is no client secret.
    ///
    /// # Errors
    /// Transport, timeout, endpoint refusal or an unexpected body.
    pub async fn exchange_code(
        &self,
        client_id: &str,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
    ) -> Result<TokenResponse, SiwcError> {
        self.token_request(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("code_verifier", code_verifier),
            ("resource", SIWC_RESOURCE),
        ])
        .await
    }

    /// Refreshes with `resource` and without `scope`, so the grant keeps its scopes.
    ///
    /// # Errors
    /// Transport, timeout, endpoint refusal or an unexpected body.
    pub async fn refresh(
        &self,
        client_id: &str,
        refresh_token: &str,
    ) -> Result<TokenResponse, SiwcError> {
        self.token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
            ("resource", SIWC_RESOURCE),
        ])
        .await
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<TokenResponse, SiwcError> {
        let response = self
            .http
            .post(self.token_endpoint())
            .form(form)
            .send()
            .await
            .map_err(map_transport)?;
        let status = response.status();
        let request_id = request_id(&response);
        let body = read_limited(response).await?;
        if !status.is_success() {
            return Err(SiwcError::Token {
                status: status.as_u16(),
                code: oauth_error_code(&body),
                description: oauth_error_description(&body),
                request_id,
            });
        }
        let parsed: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| SiwcError::Protocol("token response is not the documented shape"))?;
        if parsed.access_token.is_empty() {
            return Err(SiwcError::Protocol(
                "token response has an empty access token",
            ));
        }
        Ok(parsed)
    }

    /// Revokes `refresh_token` (RFC 7009 form body).
    pub async fn revoke(&self, client_id: &str, refresh_token: &str) -> RevokeOutcome {
        let sent = self
            .http
            .post(self.revoke_endpoint())
            .form(&[
                ("token", refresh_token),
                ("token_type_hint", "refresh_token"),
                ("client_id", client_id),
            ])
            .send()
            .await;
        match sent {
            Ok(response) => {
                let status = response.status().as_u16();
                match status {
                    200..=299 => RevokeOutcome::Revoked,
                    400..=499 if !matches!(status, 408 | 425 | 429) => {
                        RevokeOutcome::Rejected(status)
                    }
                    _ => RevokeOutcome::Transient,
                }
            }
            Err(_) => RevokeOutcome::Transient,
        }
    }

    /// Fetches the issuer's signing keys.
    ///
    /// # Errors
    /// Transport, timeout, a non-success status or an unexpected body.
    pub async fn fetch_jwks(&self) -> Result<Vec<Jwk>, SiwcError> {
        #[derive(Deserialize)]
        struct Set {
            keys: Vec<Jwk>,
        }
        let response = self
            .http
            .get(self.jwks_endpoint())
            .send()
            .await
            .map_err(map_transport)?;
        let status = response.status();
        let body = read_limited(response).await?;
        if !status.is_success() {
            return Err(SiwcError::Token {
                status: status.as_u16(),
                code: None,
                description: None,
                request_id: None,
            });
        }
        serde_json::from_slice::<Set>(&body)
            .map(|set| set.keys)
            .map_err(|_| SiwcError::Protocol("JWKS is not the documented shape"))
    }
}

fn map_transport(error: reqwest::Error) -> SiwcError {
    if error.is_timeout() {
        SiwcError::Timeout
    } else {
        SiwcError::Transport
    }
}

async fn read_limited(mut response: reqwest::Response) -> Result<Vec<u8>, SiwcError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(map_transport)? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(SiwcError::Protocol("response body is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The `error` member of an OAuth error body, kept only when it is a short token-like string.
/// The request id header of a response, when it is short plain text.
fn request_id(response: &reqwest::Response) -> Option<String> {
    let value = ["x-request-id", "openai-request-id"]
        .iter()
        .find_map(|name| response.headers().get(*name))?
        .to_str()
        .ok()?;
    (!value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')))
    .then(|| value.to_owned())
}

/// The `error_description` of an OAuth error body when it is short plain text. It comes from the
/// issuer and holds no credential; anything unusual is dropped.
fn oauth_error_description(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Body {
        error_description: String,
    }
    let text = serde_json::from_slice::<Body>(body).ok()?.error_description;
    (!text.is_empty() && text.len() <= 240 && text.bytes().all(|b| (0x20..0x7f).contains(&b)))
        .then_some(text)
}

fn oauth_error_code(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Body {
        error: String,
    }
    let code = serde_json::from_slice::<Body>(body).ok()?.error;
    (!code.is_empty()
        && code.len() <= MAX_CODE_LEN
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')))
    .then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(json: &str) -> TokenResponse {
        serde_json::from_str(json).unwrap()
    }

    // Given: expires_in / a JWT exp / neither / When: expires_at / Then: now+expires_in, the exp, None
    #[test]
    fn expiry_comes_from_expires_in_then_the_access_token() {
        assert_eq!(
            response(r#"{"access_token":"x","expires_in":3600}"#).expires_at(1000),
            Some(4600)
        );
        assert_eq!(
            response(r#"{"access_token":"x","expires_in":3600.5}"#).expires_at(1000),
            Some(4600)
        );
        // header {} . {"exp":777} . sig
        let jwt = "e30.eyJleHAiOjc3N30.c2ln";
        assert_eq!(
            response(&format!(r#"{{"access_token":"{jwt}"}}"#)).expires_at(1000),
            Some(777)
        );
        assert_eq!(
            response(r#"{"access_token":"opaque"}"#).expires_at(1000),
            None
        );
    }

    // Given: a response / When: Debug / Then: no token appears
    #[test]
    fn token_response_debug_is_redacted() {
        let rendered = format!(
            "{:?}",
            response(
                r#"{"access_token":"access-secret","refresh_token":"refresh-secret","id_token":"id-secret"}"#
            )
        );
        for secret in ["access-secret", "refresh-secret", "id-secret"] {
            assert!(!rendered.contains(secret), "{secret}");
        }
    }

    // Given: well-formed, odd and oversized error bodies / When: parsed / Then: only a short token-like code survives
    #[test]
    fn only_short_token_like_error_codes_are_kept() {
        assert_eq!(
            oauth_error_code(br#"{"error":"invalid_grant","error_description":"x"}"#).as_deref(),
            Some("invalid_grant")
        );
        for bad in [
            &br#"{"error":"has space"}"#[..],
            br#"{"error":""}"#,
            br#"{"detail":"nope"}"#,
            b"not json",
        ] {
            assert_eq!(oauth_error_code(bad), None);
        }
        let long = format!(r#"{{"error":"{}"}}"#, "a".repeat(65));
        assert_eq!(oauth_error_code(long.as_bytes()), None);
    }
}
