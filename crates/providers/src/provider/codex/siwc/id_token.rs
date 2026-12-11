//! RS256 verification of the ID token the SIWC token endpoint returns.
//!
//! The ID token is checked once at sign-in and then dropped: nothing in the stored record or in
//! any later request carries it (no `id_token_hint`).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rsa::PublicKeyComponents;
use ring::signature::RSA_PKCS1_2048_8192_SHA256;
use serde::Deserialize;
use serde_json::Value;

/// Clock skew accepted on `exp`, in seconds.
const EXP_LEEWAY_SECS: u64 = 5;

/// One RSA signing key of the issuer's JWKS.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Jwk {
    /// Key type; only `RSA` is usable.
    pub kty: String,
    /// Key id that an ID token header selects.
    #[serde(default)]
    pub kid: Option<String>,
    /// Declared algorithm, when the issuer states one.
    #[serde(default)]
    pub alg: Option<String>,
    /// Declared use, when the issuer states one.
    #[serde(default, rename = "use")]
    pub key_use: Option<String>,
    /// Modulus, base64url.
    #[serde(default)]
    pub n: Option<String>,
    /// Exponent, base64url.
    #[serde(default)]
    pub e: Option<String>,
}

/// What an ID token must say to be accepted.
#[derive(Debug, Clone, Copy)]
pub struct IdTokenExpectations<'a> {
    /// The issuer URL (the auth base URL, without a trailing slash).
    pub issuer: &'a str,
    /// The `client_id` issued to this installation.
    pub client_id: &'a str,
    /// The `nonce` sent in the authorize request.
    pub nonce: &'a str,
    /// Current time, seconds since the UNIX epoch.
    pub now: u64,
}

/// Claims of an accepted ID token that evorch keeps using.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedIdToken {
    /// The account identity (`sub`).
    pub subject: String,
}

/// Why an ID token was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IdTokenError {
    /// Not a three-segment JWT with decodable header and payload.
    #[error("ID token is malformed")]
    Malformed,
    /// The header names an algorithm other than RS256.
    #[error("ID token algorithm is not RS256")]
    UnsupportedAlgorithm,
    /// The header's `kid` is not in the given key set.
    #[error("ID token key id is unknown")]
    UnknownKeyId,
    /// No usable key verified the signature.
    #[error("ID token signature is invalid")]
    BadSignature,
    /// `iss` differs from the auth base URL.
    #[error("ID token issuer mismatch")]
    Issuer,
    /// `aud` does not contain the issued client id.
    #[error("ID token audience mismatch")]
    Audience,
    /// `exp` is missing or in the past.
    #[error("ID token is expired")]
    Expired,
    /// `iat` is missing.
    #[error("ID token has no iat")]
    MissingIssuedAt,
    /// `nonce` is missing or differs from the request's.
    #[error("ID token nonce mismatch")]
    Nonce,
    /// `sub` is missing or empty.
    #[error("ID token has no subject")]
    Subject,
    /// `sid` is present but empty.
    #[error("ID token session id is empty")]
    SessionId,
}

/// The `kid` of the token header, so that a caller can tell whether its key set knows it.
///
/// # Errors
/// [`IdTokenError::Malformed`] when the header cannot be read.
pub fn header_key_id(token: &str) -> Result<Option<String>, IdTokenError> {
    let parsed = split(token)?;
    Ok(parsed
        .header
        .get("kid")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// Verifies the signature and every claim of `token`.
///
/// # Errors
/// The first failing check, as an [`IdTokenError`].
pub fn verify(
    token: &str,
    keys: &[Jwk],
    expect: &IdTokenExpectations<'_>,
) -> Result<VerifiedIdToken, IdTokenError> {
    let Parsed {
        header,
        claims,
        signing_input,
        signature,
    } = split(token)?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err(IdTokenError::UnsupportedAlgorithm);
    }
    let kid = header.get("kid").and_then(Value::as_str);
    let candidates: Vec<&Jwk> = keys
        .iter()
        .filter(|key| key.kty == "RSA")
        .filter(|key| key.alg.as_deref().is_none_or(|alg| alg == "RS256"))
        .filter(|key| key.key_use.as_deref().is_none_or(|u| u == "sig"))
        .filter(|key| kid.is_none() || key.kid.as_deref() == kid)
        .collect();
    if candidates.is_empty() {
        return Err(if kid.is_some() {
            IdTokenError::UnknownKeyId
        } else {
            IdTokenError::BadSignature
        });
    }
    if !candidates
        .iter()
        .any(|key| signature_matches(key, signing_input.as_bytes(), &signature))
    {
        return Err(IdTokenError::BadSignature);
    }

    if claims.get("iss").and_then(Value::as_str) != Some(expect.issuer) {
        return Err(IdTokenError::Issuer);
    }
    if !audience_contains(claims.get("aud"), expect.client_id) {
        return Err(IdTokenError::Audience);
    }
    let exp = claims
        .get("exp")
        .and_then(Value::as_u64)
        .ok_or(IdTokenError::Expired)?;
    if exp.saturating_add(EXP_LEEWAY_SECS) < expect.now {
        return Err(IdTokenError::Expired);
    }
    if claims.get("iat").and_then(Value::as_u64).is_none() {
        return Err(IdTokenError::MissingIssuedAt);
    }
    if claims.get("nonce").and_then(Value::as_str) != Some(expect.nonce) {
        return Err(IdTokenError::Nonce);
    }
    let subject = claims
        .get("sub")
        .and_then(Value::as_str)
        .filter(|sub| !sub.is_empty())
        .ok_or(IdTokenError::Subject)?;
    if let Some(sid) = claims.get("sid")
        && sid.as_str().is_none_or(str::is_empty)
    {
        return Err(IdTokenError::SessionId);
    }
    Ok(VerifiedIdToken {
        subject: subject.to_owned(),
    })
}

fn audience_contains(aud: Option<&Value>, client_id: &str) -> bool {
    match aud {
        Some(Value::String(one)) => one == client_id,
        Some(Value::Array(all)) => all.iter().any(|item| item.as_str() == Some(client_id)),
        _ => false,
    }
}

fn signature_matches(key: &Jwk, message: &[u8], signature: &[u8]) -> bool {
    let (Some(n), Some(e)) = (key.n.as_deref(), key.e.as_deref()) else {
        return false;
    };
    let (Ok(n), Ok(e)) = (URL_SAFE_NO_PAD.decode(n), URL_SAFE_NO_PAD.decode(e)) else {
        return false;
    };
    PublicKeyComponents { n, e }
        .verify(&RSA_PKCS1_2048_8192_SHA256, message, signature)
        .is_ok()
}

struct Parsed {
    header: Value,
    claims: Value,
    signing_input: String,
    signature: Vec<u8>,
}

/// Splits a compact JWT into its decoded parts.
fn split(token: &str) -> Result<Parsed, IdTokenError> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(IdTokenError::Malformed);
    };
    let decode = |segment: &str| {
        URL_SAFE_NO_PAD
            .decode(segment)
            .map_err(|_| IdTokenError::Malformed)
    };
    let header_json: Value =
        serde_json::from_slice(&decode(header)?).map_err(|_| IdTokenError::Malformed)?;
    let claims: Value =
        serde_json::from_slice(&decode(payload)?).map_err(|_| IdTokenError::Malformed)?;
    if !header_json.is_object() || !claims.is_object() {
        return Err(IdTokenError::Malformed);
    }
    Ok(Parsed {
        header: header_json,
        claims,
        signing_input: format!("{header}.{payload}"),
        signature: decode(signature)?,
    })
}
