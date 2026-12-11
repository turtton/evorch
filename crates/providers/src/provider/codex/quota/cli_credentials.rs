//! The Codex CLI's own login, read for plan usage numbers only.
//!
//! The usage endpoint does not answer a Sign in with ChatGPT token, so the numbers come from the
//! access token the Codex CLI keeps in `$CODEX_HOME/auth.json` (`~/.codex/auth.json` when
//! `CODEX_HOME` is not set). This file is another program's: it is read, never written, never
//! refreshed, and nothing read from it is kept, logged or sent anywhere except the usage request.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

use super::QuotaError;

/// A token this close to its expiry is treated as expired: it cannot be refreshed here.
const EXPIRY_MARGIN_SECS: u64 = 60;

/// The Codex CLI's auth file: `$CODEX_HOME/auth.json`, else `~/.codex/auth.json`.
#[must_use]
pub fn default_auth_path() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| Path::new(&home).join(".codex"))
        })?;
    Some(home.join("auth.json"))
}

/// What the usage request needs from the Codex CLI's login. Never printed.
pub(super) struct CliAccess {
    pub(super) bearer: String,
    pub(super) account_id: Option<String>,
}

#[derive(Deserialize)]
struct AuthFile {
    tokens: Option<AuthTokens>,
}

#[derive(Deserialize)]
struct AuthTokens {
    access_token: Option<String>,
    id_token: Option<String>,
    account_id: Option<String>,
}

/// Reads the file on the blocking pool (it is synchronous disk I/O) and returns the usable
/// access token, or why there is none. Every reason is "usage numbers unavailable".
pub(super) async fn read(path: Option<PathBuf>) -> Result<CliAccess, QuotaError> {
    let path = path.ok_or(QuotaError::Credentials)?;
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(path))
        .await
        .map_err(|_| QuotaError::Credentials)?
        .map_err(|_| QuotaError::Credentials)?;
    parse(&bytes, now_unix())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn parse(bytes: &[u8], now: u64) -> Result<CliAccess, QuotaError> {
    let file: AuthFile = serde_json::from_slice(bytes).map_err(|_| QuotaError::Credentials)?;
    let tokens = file.tokens.ok_or(QuotaError::Credentials)?;
    let bearer = tokens
        .access_token
        .filter(|token| !token.is_empty())
        .ok_or(QuotaError::Credentials)?;
    if jwt_claims(&bearer)
        .and_then(|claims| claims.get("exp")?.as_u64())
        .is_some_and(|exp| exp <= now.saturating_add(EXPIRY_MARGIN_SECS))
    {
        return Err(QuotaError::TokenUnavailable);
    }
    let account_id = tokens
        .account_id
        .filter(|id| !id.is_empty())
        .or_else(|| {
            let claims = jwt_claims(tokens.id_token.as_deref()?)?;
            claims
                .get("https://api.openai.com/auth")?
                .get("chatgpt_account_id")?
                .as_str()
                .map(str::to_owned)
        })
        .filter(|id| id.bytes().all(|b| b.is_ascii_graphic()));
    Ok(CliAccess { bearer, account_id })
}

/// The payload of a JWT without verifying it: only its expiry and account id are read, and the
/// server judges the token itself.
fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn jwt(claims: &serde_json::Value) -> String {
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    fn file(access: &str, extra: serde_json::Value) -> Vec<u8> {
        let mut tokens = json!({"access_token": access});
        tokens
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"OPENAI_API_KEY": null, "tokens": tokens, "last_refresh": "x"})
            .to_string()
            .into_bytes()
    }

    // Given: files with a live, expiring, expired, unparseable-expiry and missing token
    // When: parsed / Then: only a token that is not about to expire is usable
    #[test]
    fn only_a_live_access_token_is_usable() {
        let now = 1_000_000;
        let live = jwt(&json!({"exp": now + 3600}));
        assert!(parse(&file(&live, json!({})), now).is_ok());
        for exp in [now + 30, now, now - 5] {
            let token = jwt(&json!({ "exp": exp }));
            assert!(
                matches!(
                    parse(&file(&token, json!({})), now),
                    Err(QuotaError::TokenUnavailable)
                ),
                "{exp}"
            );
        }
        // No readable expiry: the server decides (a 401 becomes "unavailable" too).
        assert!(parse(&file("opaque", json!({})), now).is_ok());
        for bad in [
            &b"not json"[..],
            br#"{"tokens": null}"#,
            br#"{"tokens": {"access_token": ""}}"#,
            br#"{"OPENAI_API_KEY": "sk-x"}"#,
        ] {
            assert!(matches!(parse(bad, now), Err(QuotaError::Credentials)));
        }
    }

    // Given: an account id in `tokens.account_id`, only in the ID token, and nowhere
    // When: parsed / Then: the first wins, then the claim, else none
    #[test]
    fn the_account_id_comes_from_the_file_then_the_id_token() {
        let now = 1;
        let live = jwt(&json!({"exp": 4_000_000_000_u64}));
        let id_token =
            jwt(&json!({"https://api.openai.com/auth": {"chatgpt_account_id": "from-claim"}}));
        let read = |extra| parse(&file(&live, extra), now).unwrap().account_id;
        assert_eq!(
            read(json!({"account_id": "from-file", "id_token": id_token})).as_deref(),
            Some("from-file")
        );
        assert_eq!(
            read(json!({"id_token": id_token})).as_deref(),
            Some("from-claim")
        );
        assert_eq!(read(json!({})), None);
    }

    // Given: no path and a missing file / When: read / Then: credentials are unavailable
    #[tokio::test]
    async fn a_missing_file_is_unavailable() {
        assert!(matches!(read(None).await, Err(QuotaError::Credentials)));
        let directory = tempfile::tempdir().unwrap();
        assert!(matches!(
            read(Some(directory.path().join("auth.json"))).await,
            Err(QuotaError::Credentials)
        ));
    }
}
