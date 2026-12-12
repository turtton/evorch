//! The stored SIWC record and how a stored value is read back.

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{SIWC_PLAN_SCOPE, SIWC_REGISTRATION_CLIENT_ID};

/// The access token and what it was granted.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionTokens {
    /// Bearer token for Responses calls.
    pub access_token: String,
    /// Token that refreshes (and, at sign-out, is revoked).
    pub refresh_token: String,
    /// Scopes the token response granted.
    pub scopes: Vec<String>,
    /// When the access token expires, seconds since the UNIX epoch.
    pub expires_at: u64,
}

impl fmt::Debug for SessionTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionTokens")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("scopes", &self.scopes)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// One registration (issuer, issued client id, account) and its session, if any.
///
/// The ID token is never kept. `tokens` is `None` after a sign-out or a rejected refresh token:
/// the registration stays so that the next sign-in reuses the client id.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SiwcRecord {
    /// The auth base URL that issued the registration.
    pub issuer: String,
    /// The `client_id` the issuer assigned to this installation.
    pub client_id: String,
    /// The account (`sub` of the ID token).
    pub subject: String,
    /// The session, or `None` when signed out.
    pub tokens: Option<SessionTokens>,
    /// Counts the sessions this registration has had: a sign-in, a sign-out and the end of a
    /// rejected session each add one, a refresh does not. A sign-in that started from an earlier
    /// count is stale and is not stored.
    #[serde(default)]
    pub generation: u64,
}

impl fmt::Debug for SiwcRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcRecord")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("subject", &"<redacted>")
            .field("tokens", &self.tokens)
            .field("generation", &self.generation)
            .finish()
    }
}

impl SiwcRecord {
    /// Whether the session was granted the ChatGPT plan scope.
    #[must_use]
    pub fn has_plan_scope(&self) -> bool {
        self.tokens
            .as_ref()
            .is_some_and(SessionTokens::has_plan_scope)
    }

    /// The account scope of cache and quota state that belongs to this registration.
    #[must_use]
    pub fn scope_identity(&self) -> String {
        scope_identity(&self.client_id, &self.subject)
    }

    fn is_well_formed(&self) -> bool {
        !self.issuer.is_empty()
            && !self.client_id.is_empty()
            && self.client_id != SIWC_REGISTRATION_CLIENT_ID
            && !self.subject.is_empty()
    }
}

impl SessionTokens {
    /// Whether the plan scope is among the granted scopes.
    #[must_use]
    pub fn has_plan_scope(&self) -> bool {
        self.scopes.iter().any(|scope| scope == SIWC_PLAN_SCOPE)
    }
}

/// `siwc:` plus the first 32 hex digits of `sha256(client_id \0 subject)`.
#[must_use]
pub fn scope_identity(client_id: &str, subject: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(client_id.as_bytes());
    hash.update([0]);
    hash.update(subject.as_bytes());
    let digest = hash.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("siwc:{}", &hex[..32])
}

/// The shape the device-flow integration stored before SIWC.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct LegacyBundle {
    access_token: String,
    refresh_token: String,
    id_token: String,
}

/// What the credential store held for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexRecord {
    /// Nothing stored.
    None,
    /// A readable SIWC record.
    Some(SiwcRecord),
    /// The pre-SIWC device-flow bundle.
    Legacy,
    /// Something that is neither.
    Corrupt,
}

impl CodexRecord {
    /// Classifies the stored text. `None` input is [`CodexRecord::None`].
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::None;
        };
        if let Ok(record) = serde_json::from_str::<SiwcRecord>(raw) {
            return if record.is_well_formed() {
                Self::Some(record)
            } else {
                Self::Corrupt
            };
        }
        if serde_json::from_str::<LegacyBundle>(raw).is_ok() {
            return Self::Legacy;
        }
        Self::Corrupt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(tokens: Option<SessionTokens>) -> SiwcRecord {
        SiwcRecord {
            issuer: "https://auth.openai.com".into(),
            client_id: "client-1".into(),
            subject: "user-1".into(),
            tokens,
            generation: 0,
        }
    }

    fn tokens(scopes: &[&str]) -> SessionTokens {
        SessionTokens {
            access_token: "access-secret".into(),
            refresh_token: "refresh-secret".into(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            expires_at: 10,
        }
    }

    // Given: a record / When: serialized and parsed / Then: it round-trips as Some and keeps no ID token
    #[test]
    fn record_round_trips_without_an_id_token() {
        let original = record(Some(tokens(&["openid", SIWC_PLAN_SCOPE])));
        let json = serde_json::to_string(&original).unwrap();
        assert!(!json.contains("id_token"));
        assert_eq!(CodexRecord::parse(Some(&json)), CodexRecord::Some(original));
    }

    // Given: absent, legacy, corrupt and foreign-field inputs / When: parsed / Then: each is told apart
    #[test]
    fn stored_text_is_classified() {
        assert_eq!(CodexRecord::parse(None), CodexRecord::None);
        let legacy = r#"{"access_token":"a","refresh_token":"r","id_token":"i"}"#;
        assert_eq!(CodexRecord::parse(Some(legacy)), CodexRecord::Legacy);
        for bad in [
            "not json",
            "{}",
            r#"{"issuer":"i","client_id":"c","subject":"s","tokens":null,"extra":1}"#,
            r#"{"access_token":"a","refresh_token":"r","id_token":"i","extra":1}"#,
        ] {
            assert_eq!(CodexRecord::parse(Some(bad)), CodexRecord::Corrupt, "{bad}");
        }
    }

    // Given: a record with the dynamic registration id or empty fields / When: parsed / Then: Corrupt (never stored as is)
    #[test]
    fn the_registration_client_id_and_empty_identity_are_not_a_record() {
        for (client, subject) in [
            (SIWC_REGISTRATION_CLIENT_ID, "user"),
            ("", "user"),
            ("client", ""),
        ] {
            let json = serde_json::json!({
                "issuer": "https://auth.openai.com",
                "client_id": client,
                "subject": subject,
                "tokens": null,
            })
            .to_string();
            assert_eq!(CodexRecord::parse(Some(&json)), CodexRecord::Corrupt);
        }
    }

    // Given: tokens with / without the plan scope / When: has_plan_scope / Then: only the granted one is true
    #[test]
    fn plan_scope_is_read_from_the_granted_scopes() {
        assert!(record(Some(tokens(&[SIWC_PLAN_SCOPE]))).has_plan_scope());
        assert!(!record(Some(tokens(&["openid"]))).has_plan_scope());
        assert!(!record(None).has_plan_scope());
    }

    // Given: a record / When: Debug / Then: no token and no subject appears
    #[test]
    fn debug_redacts_tokens_and_subject() {
        let rendered = format!("{:?}", record(Some(tokens(&["openid"]))));
        for secret in ["access-secret", "refresh-secret", "user-1"] {
            assert!(!rendered.contains(secret), "{secret}");
        }
    }

    // Given: client and subject / When: scope_identity / Then: stable `siwc:` + 32 hex, separated by NUL
    #[test]
    fn scope_identity_is_stable_and_separator_safe() {
        let a = scope_identity("ab", "c");
        assert_eq!(a, scope_identity("ab", "c"));
        assert_ne!(a, scope_identity("a", "bc"));
        assert!(a.starts_with("siwc:"));
        assert_eq!(a.len(), "siwc:".len() + 32);
        assert!(a["siwc:".len()..].bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
