//! The SIWC authorize request (browser PKCE on 127.0.0.1) and its callback.

use std::fmt;

use reqwest::Url;
use sandbox::credential::Secret;

use super::error::SiwcError;
use super::{
    SIWC_AGENT_NAME, SIWC_CALLBACK_PATH, SIWC_REGISTRATION_CLIENT_ID, SIWC_RESOURCE, SIWC_SCOPE,
};
use crate::provider::codex::oauth::{PKCE_CHALLENGE_METHOD, PkcePair};

/// Whether this sign-in registers a new client or re-authenticates a registered one.
#[derive(Clone)]
pub(super) enum LoginMode {
    /// No usable record: the issuer assigns a `client_id` at the callback. `begin_raw` is the
    /// stored text this decision was made from; completion refuses to write over anything else.
    Register {
        begin_raw: Option<Secret>,
        /// The `client_id` an earlier attempt of this sign-in was issued. A code exchange that
        /// was refused leaves this registration standing, so the next authorize reuses it.
        issued: Option<String>,
    },
    /// A registration exists: its issued ids are reused and the account must stay the same.
    Reauth {
        issuer: String,
        client_id: String,
        subject: String,
        had_plan_scope: bool,
        /// The record's session generation when this sign-in started.
        generation: u64,
    },
}

/// What a sign-in was decided from: a first registration over the stored text it saw, or the
/// re-authentication of a registration at its session generation. A new authorize of the same
/// attempt ([`super::SiwcAccount::restart_login`]) starts from it, so what the sign-in is allowed
/// to overwrite never changes between its authorizes.
///
/// Opaque, and without `Debug`: it holds the stored text.
#[derive(Clone)]
pub struct LoginBasis(pub(super) LoginMode);

/// An authorize request that was started and is waiting for its callback.
pub struct LoginRequest {
    authorize_url: String,
    pub(super) state: String,
    pub(super) nonce: String,
    pub(super) redirect_uri: String,
    pub(super) pkce: PkcePair,
    pub(super) mode: LoginMode,
}

impl fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// Everything that goes into an authorize URL besides the PKCE values.
pub(super) struct AuthorizeParams<'a> {
    pub endpoint: &'a str,
    pub redirect_uri: &'a str,
    pub host_id: &'a str,
    pub mode: LoginMode,
}

impl LoginRequest {
    /// What this sign-in was decided from, for a new authorize of the same attempt.
    #[must_use]
    pub fn basis(&self) -> LoginBasis {
        LoginBasis(self.mode.clone())
    }

    pub(super) fn new(params: AuthorizeParams<'_>) -> Result<Self, SiwcError> {
        let pkce = PkcePair::generate().map_err(|_| SiwcError::Protocol("no randomness"))?;
        let state = random_token()?;
        let nonce = random_token()?;
        let reauth = match &params.mode {
            LoginMode::Register { issued: None, .. } => None,
            LoginMode::Register {
                issued: Some(client_id),
                ..
            } => Some((client_id.as_str(), true)),
            LoginMode::Reauth {
                client_id,
                had_plan_scope,
                ..
            } => Some((client_id.as_str(), *had_plan_scope)),
        };
        let mut query: Vec<(&str, &str)> = vec![
            (
                "client_id",
                reauth.map_or(SIWC_REGISTRATION_CLIENT_ID, |(id, _)| id),
            ),
            ("ext_agent_host_id", params.host_id),
            ("response_type", "code"),
            ("redirect_uri", params.redirect_uri),
            ("scope", SIWC_SCOPE),
            ("resource", SIWC_RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", PKCE_CHALLENGE_METHOD),
        ];
        if reauth.is_none() {
            query.push(("agent_name_hint", SIWC_AGENT_NAME));
        }
        if reauth.is_some_and(|(_, had_plan_scope)| !had_plan_scope) {
            query.push(("prompt", "consent"));
        }
        let authorize_url = Url::parse_with_params(params.endpoint, &query)
            .map_err(|_| SiwcError::Protocol("authorize URL is invalid"))?
            .into();
        Ok(Self {
            authorize_url,
            state,
            nonce,
            redirect_uri: params.redirect_uri.to_owned(),
            pkce,
            mode: params.mode,
        })
    }

    /// The URL to open in a browser. It holds no credential and no personal data, but it is not
    /// logged.
    #[must_use]
    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    /// The loopback redirect URI of this request.
    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Whether this sign-in re-authenticates an existing registration.
    #[must_use]
    pub fn is_reauthentication(&self) -> bool {
        matches!(self.mode, LoginMode::Reauth { .. })
    }

    /// Reads a pasted callback URL. Only this request's own `http://127.0.0.1:<port>` redirect
    /// is accepted, and its `state` must match.
    ///
    /// # Errors
    /// [`SiwcError::CallbackRejected`] for any other URL or a bad `state`.
    pub fn parse_callback_url(&self, pasted: &str) -> Result<LoginCallback, SiwcError> {
        let url = Url::parse(pasted.trim()).map_err(|_| SiwcError::CallbackRejected)?;
        let mut origin_and_path = url.clone();
        origin_and_path.set_query(None);
        origin_and_path.set_fragment(None);
        if url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || origin_and_path.as_str() != self.redirect_uri
        {
            return Err(SiwcError::CallbackRejected);
        }
        callback_from_query(&url, &self.state)
    }

    /// The redirect URL that carries `callback` for this request: what [`Self::parse_callback_url`]
    /// reads back. A caller that holds callbacks as text (and checks them again at completion)
    /// uses it to carry a callback the loopback listener already read.
    #[must_use]
    pub fn callback_url(&self, callback: &LoginCallback) -> String {
        let mut url = Url::parse(&self.redirect_uri)
            .unwrap_or_else(|_| unreachable!("the redirect URI was built by this crate"));
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("state", &self.state);
            match callback {
                LoginCallback::Code { code, client_id } => {
                    query.append_pair("code", code);
                    if let Some(client_id) = client_id {
                        query.append_pair("client_id", client_id);
                    }
                }
                LoginCallback::Declined => {
                    query.append_pair("error", "access_denied");
                }
            }
        }
        url.into()
    }

    /// Reads the request target a browser sent to the loopback listener.
    pub(super) fn parse_callback_target(&self, target: &str) -> Result<LoginCallback, SiwcError> {
        if !target.starts_with(&format!("{SIWC_CALLBACK_PATH}?")) {
            return Err(SiwcError::CallbackRejected);
        }
        let url = Url::parse(&format!("http://127.0.0.1{target}"))
            .map_err(|_| SiwcError::CallbackRejected)?;
        callback_from_query(&url, &self.state)
    }
}

fn random_token() -> Result<String, SiwcError> {
    PkcePair::generate()
        .map(|pair| pair.verifier)
        .map_err(|_| SiwcError::Protocol("no randomness"))
}

/// What the callback carried.
#[derive(Clone, PartialEq, Eq)]
pub enum LoginCallback {
    /// An authorization code, with the `client_id` the issuer reports.
    Code {
        /// The authorization code.
        code: String,
        /// The issued client id, when the callback states it.
        client_id: Option<String>,
    },
    /// The person denied access on the consent page.
    Declined,
}

impl fmt::Debug for LoginCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code { client_id, .. } => f
                .debug_struct("LoginCallback::Code")
                .field("client_id", client_id)
                .finish_non_exhaustive(),
            Self::Declined => f.write_str("LoginCallback::Declined"),
        }
    }
}

fn callback_from_query(url: &Url, expected_state: &str) -> Result<LoginCallback, SiwcError> {
    let (mut state, mut code, mut error, mut client_id) = (None, None, None, None);
    for (key, value) in url.query_pairs() {
        let slot = match key.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            "client_id" => &mut client_id,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return Err(SiwcError::CallbackRejected);
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(SiwcError::CallbackRejected);
    }
    match (error.as_deref(), code) {
        (Some("access_denied"), None) => Ok(LoginCallback::Declined),
        (Some(_), _) => Err(SiwcError::CallbackRejected),
        (None, Some(code)) if !code.is_empty() => Ok(LoginCallback::Code {
            code,
            client_id: client_id.filter(|id| !id.is_empty()),
        }),
        (None, _) => Err(SiwcError::CallbackRejected),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::provider::codex::siwc::SIWC_PLAN_SCOPE;

    const HOST: &str = "urn:uuid:11111111-1111-4111-8111-111111111111";

    fn request(mode: LoginMode) -> LoginRequest {
        LoginRequest::new(AuthorizeParams {
            endpoint: "https://auth.example/api/accounts/authorize",
            redirect_uri: "http://127.0.0.1:1455/auth/callback",
            host_id: HOST,
            mode,
        })
        .unwrap()
    }

    fn register() -> LoginMode {
        LoginMode::Register {
            begin_raw: None,
            issued: None,
        }
    }

    fn reauth(had_plan_scope: bool) -> LoginMode {
        LoginMode::Reauth {
            issuer: "https://auth.example".into(),
            client_id: "issued-client".into(),
            subject: "user-1".into(),
            had_plan_scope,
            generation: 0,
        }
    }

    fn params(request: &LoginRequest) -> HashMap<String, String> {
        Url::parse(request.authorize_url())
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    // Given: no registration / When: begin / Then: the dynamic-registration parameters, PKCE S256 and no hints
    #[test]
    fn the_first_authorize_url_registers_a_dynamic_client() {
        let request = request(register());
        let query = params(&request);
        assert_eq!(query["client_id"], SIWC_REGISTRATION_CLIENT_ID);
        assert_eq!(query["agent_name_hint"], "evorch");
        assert_eq!(query["ext_agent_host_id"], HOST);
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["redirect_uri"], "http://127.0.0.1:1455/auth/callback");
        assert_eq!(query["scope"], SIWC_SCOPE);
        assert_eq!(query["resource"], "https://api.openai.com/v1");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(
            query["code_challenge"],
            PkcePair::challenge_for(&request.pkce.verifier)
        );
        assert_eq!(query["state"], request.state);
        assert_eq!(query["nonce"], request.nonce);
        assert!(request.state.len() >= 32 && request.nonce.len() >= 32);
        assert_ne!(request.state, request.nonce);
        assert!(!query.contains_key("prompt"));
        for forbidden in [
            "id_token_hint",
            "login_hint",
            "codex_cli_simplified_flow",
            "id_token_add_organizations",
            "originator",
        ] {
            assert!(!query.contains_key(forbidden), "{forbidden}");
        }
        assert!(SIWC_SCOPE.split(' ').any(|s| s == SIWC_PLAN_SCOPE));
    }

    // Given: a registration with / without the plan scope / When: begin / Then: the issued id, and consent only without the scope
    #[test]
    fn reauthentication_reuses_the_issued_ids_and_asks_consent_only_without_the_plan_scope() {
        let with_scope = params(&request(reauth(true)));
        assert_eq!(with_scope["client_id"], "issued-client");
        assert_eq!(with_scope["ext_agent_host_id"], HOST);
        assert!(!with_scope.contains_key("prompt"));
        assert!(!with_scope.contains_key("agent_name_hint"));
        let without = params(&request(reauth(false)));
        assert_eq!(without["prompt"], "consent");
        assert!(!without.values().any(|v| v == "user-1"));
    }

    // Given: callbacks read from the listener / When: carried as a URL and read back / Then: the same callback, bound to this request's state
    #[test]
    fn a_callback_survives_a_round_trip_through_its_url() {
        let request = request(register());
        for callback in [
            LoginCallback::Code {
                code: "a b&c".into(),
                client_id: Some("issued".into()),
            },
            LoginCallback::Code {
                code: "code".into(),
                client_id: None,
            },
            LoginCallback::Declined,
        ] {
            let url = request.callback_url(&callback);
            assert!(url.starts_with("http://127.0.0.1:1455/auth/callback?"));
            assert_eq!(request.parse_callback_url(&url).unwrap(), callback);
        }
        let other = self::request(register());
        let foreign = other.callback_url(&LoginCallback::Declined);
        assert_eq!(
            request.parse_callback_url(&foreign),
            Err(SiwcError::CallbackRejected)
        );
    }

    // Given: a request / When: Debug / Then: neither the URL nor the verifier appears
    #[test]
    fn debug_does_not_print_the_authorize_url() {
        let request = request(register());
        let rendered = format!("{request:?}");
        assert!(!rendered.contains(request.authorize_url()));
        assert!(!rendered.contains(&request.pkce.verifier));
        assert!(!rendered.contains(&request.state));
    }

    fn callback(request: &LoginRequest, query: &str) -> Result<LoginCallback, SiwcError> {
        request.parse_callback_url(&format!("http://127.0.0.1:1455/auth/callback{query}"))
    }

    // Given: callback queries / When: parsed / Then: code and issued client id are read; denial is Declined
    #[test]
    fn a_callback_yields_the_code_the_client_id_or_a_denial() {
        let request = request(register());
        let state = request.state.clone();
        assert_eq!(
            callback(
                &request,
                &format!("?code=abc&state={state}&client_id=issued")
            ),
            Ok(LoginCallback::Code {
                code: "abc".into(),
                client_id: Some("issued".into())
            })
        );
        assert_eq!(
            callback(&request, &format!("?code=abc&state={state}")),
            Ok(LoginCallback::Code {
                code: "abc".into(),
                client_id: None
            })
        );
        assert_eq!(
            callback(&request, &format!("?error=access_denied&state={state}")),
            Ok(LoginCallback::Declined)
        );
    }

    // Given: bad callbacks / When: parsed / Then: every one is rejected, including a denial with a wrong state
    #[test]
    fn bad_callbacks_are_rejected() {
        let request = request(register());
        let state = request.state.clone();
        for query in [
            String::new(),
            "?code=abc".into(),
            "?code=abc&state=wrong".into(),
            "?error=access_denied&state=wrong".into(),
            "?error=access_denied".into(),
            format!("?error=server_error&state={state}"),
            format!("?code=abc&state={state}&error=access_denied"),
            format!("?code=&state={state}"),
            format!("?code=a&code=b&state={state}"),
            format!("?code=a&state={state}&state={state}"),
            format!("?code=a&state={state}&client_id=x&client_id=y"),
        ] {
            assert_eq!(
                callback(&request, &query),
                Err(SiwcError::CallbackRejected),
                "{query}"
            );
        }
    }

    // Given: pasted URLs other than this request's loopback redirect / When: parsed / Then: rejected
    #[test]
    fn only_this_requests_loopback_redirect_is_accepted_when_pasted() {
        let request = request(register());
        let state = &request.state;
        for url in [
            format!("http://localhost:1455/auth/callback?code=a&state={state}"),
            format!("http://127.0.0.1:1457/auth/callback?code=a&state={state}"),
            format!("https://127.0.0.1:1455/auth/callback?code=a&state={state}"),
            format!("http://127.0.0.1:1455/other?code=a&state={state}"),
            format!("http://evil.example/auth/callback?code=a&state={state}"),
            format!("http://127.0.0.1.evil.example:1455/auth/callback?code=a&state={state}"),
            "not a url".into(),
        ] {
            assert_eq!(
                request.parse_callback_url(&url),
                Err(SiwcError::CallbackRejected),
                "{url}"
            );
        }
        assert!(
            request
                .parse_callback_url(&format!(
                    "  http://127.0.0.1:1455/auth/callback?code=a&state={state}  "
                ))
                .is_ok()
        );
    }
}
