//! ID token verification: each check is broken in turn.

use providers::provider::codex::siwc::{
    IdTokenError, IdTokenExpectations, Jwk, header_key_id, verify,
};
use serde_json::{Value, json};

use super::support::{id_claims, jwk, now, rs256_header, sign_jwt};

const ISSUER: &str = "https://auth.example";
const CLIENT: &str = "client-1";
const NONCE: &str = "nonce-1";

fn keys() -> Vec<Jwk> {
    vec![serde_json::from_value(jwk(1, "kid-1")).unwrap()]
}

fn expect() -> IdTokenExpectations<'static> {
    IdTokenExpectations {
        issuer: ISSUER,
        client_id: CLIENT,
        nonce: NONCE,
        now: now(),
    }
}

fn good_claims() -> Value {
    id_claims(ISSUER, CLIENT, NONCE, "user-1")
}

fn check(header: &Value, claims: &Value) -> Result<String, IdTokenError> {
    verify(&sign_jwt(1, header, claims), &keys(), &expect()).map(|v| v.subject)
}

// Given: a correctly signed token / When: verified / Then: the subject is returned
#[test]
fn a_valid_token_yields_its_subject() {
    assert_eq!(
        check(&rs256_header("kid-1"), &good_claims()),
        Ok("user-1".into())
    );
}

// Given: aud as a string and as an array containing the client / When: verified / Then: both pass; an array without it fails
#[test]
fn audience_may_be_a_string_or_an_array_but_must_contain_the_client() {
    let mut claims = good_claims();
    claims["aud"] = json!([CLIENT, "other"]);
    assert!(check(&rs256_header("kid-1"), &claims).is_ok());
    claims["aud"] = json!(["other"]);
    assert_eq!(
        check(&rs256_header("kid-1"), &claims),
        Err(IdTokenError::Audience)
    );
    claims["aud"] = json!("other");
    assert_eq!(
        check(&rs256_header("kid-1"), &claims),
        Err(IdTokenError::Audience)
    );
    claims["aud"] = json!(7);
    assert_eq!(
        check(&rs256_header("kid-1"), &claims),
        Err(IdTokenError::Audience)
    );
}

fn without(claims: &mut Value, key: &str) {
    claims.as_object_mut().unwrap().remove(key);
}

// Given: tokens with one claim broken each / When: verified / Then: each is refused for that claim
#[test]
fn each_claim_check_refuses_on_its_own() {
    let header = rs256_header("kid-1");
    type Mutation = fn(&mut Value);
    let cases: Vec<(&str, Mutation, IdTokenError)> = vec![
        (
            "iss",
            |c| c["iss"] = json!("https://evil.example"),
            IdTokenError::Issuer,
        ),
        ("iss missing", |c| without(c, "iss"), IdTokenError::Issuer),
        (
            "exp past",
            |c| c["exp"] = json!(now() - 60),
            IdTokenError::Expired,
        ),
        ("exp missing", |c| without(c, "exp"), IdTokenError::Expired),
        (
            "iat missing",
            |c| without(c, "iat"),
            IdTokenError::MissingIssuedAt,
        ),
        (
            "nonce",
            |c| c["nonce"] = json!("other"),
            IdTokenError::Nonce,
        ),
        (
            "nonce missing",
            |c| without(c, "nonce"),
            IdTokenError::Nonce,
        ),
        ("sub empty", |c| c["sub"] = json!(""), IdTokenError::Subject),
        ("sub missing", |c| without(c, "sub"), IdTokenError::Subject),
        (
            "sid empty",
            |c| c["sid"] = json!(""),
            IdTokenError::SessionId,
        ),
    ];
    for (name, mutate, expected) in cases {
        let mut claims = good_claims();
        mutate(&mut claims);
        assert_eq!(check(&header, &claims), Err(expected), "{name}");
    }
    let mut claims = good_claims();
    without(&mut claims, "sid");
    assert!(check(&header, &claims).is_ok(), "sid is optional");
}

// Given: exp 3s and 30s in the past / When: verified / Then: 5 seconds of skew is accepted, 30 is not
#[test]
fn exp_allows_five_seconds_of_skew() {
    let mut claims = good_claims();
    claims["exp"] = json!(now() - 3);
    assert!(check(&rs256_header("kid-1"), &claims).is_ok());
    claims["exp"] = json!(now() - 30);
    assert_eq!(
        check(&rs256_header("kid-1"), &claims),
        Err(IdTokenError::Expired)
    );
}

// Given: other algorithms in the header / When: verified / Then: only RS256 is accepted
#[test]
fn only_rs256_is_accepted() {
    for alg in ["none", "HS256", "RS384", "ES256"] {
        let header = json!({"alg": alg, "kid": "kid-1"});
        assert_eq!(
            check(&header, &good_claims()),
            Err(IdTokenError::UnsupportedAlgorithm),
            "{alg}"
        );
    }
    assert_eq!(
        check(&json!({"kid": "kid-1"}), &good_claims()),
        Err(IdTokenError::UnsupportedAlgorithm)
    );
}

// Given: a token signed by another key / When: verified / Then: the signature is refused
#[test]
fn a_foreign_signature_is_refused() {
    let token = sign_jwt(2, &rs256_header("kid-1"), &good_claims());
    assert_eq!(
        verify(&token, &keys(), &expect()),
        Err(IdTokenError::BadSignature)
    );
}

// Given: a token whose payload was altered after signing / When: verified / Then: the signature is refused
#[test]
fn a_tampered_payload_is_refused() {
    let token = sign_jwt(1, &rs256_header("kid-1"), &good_claims());
    let mut parts: Vec<&str> = token.split('.').collect();
    let forged = {
        use base64::Engine as _;
        let mut claims = good_claims();
        claims["sub"] = json!("someone-else");
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
    };
    parts[1] = &forged;
    assert_eq!(
        verify(&parts.join("."), &keys(), &expect()),
        Err(IdTokenError::BadSignature)
    );
}

// Given: a kid the key set lacks, and a key set without RSA keys / When: verified / Then: UnknownKeyId / BadSignature
#[test]
fn an_unknown_kid_is_reported_so_that_the_caller_can_refetch() {
    let token = sign_jwt(1, &rs256_header("kid-9"), &good_claims());
    assert_eq!(
        verify(&token, &keys(), &expect()),
        Err(IdTokenError::UnknownKeyId)
    );
    assert_eq!(header_key_id(&token), Ok(Some("kid-9".into())));
    assert_eq!(
        verify(&token, &[], &expect()),
        Err(IdTokenError::UnknownKeyId)
    );
}

// Given: malformed compact tokens / When: verified / Then: Malformed
#[test]
fn malformed_tokens_are_refused() {
    for bad in ["", "a", "a.b", "a.b.c.d", "!!.!!.!!", "e30.e30"] {
        assert_eq!(
            verify(bad, &keys(), &expect()),
            Err(IdTokenError::Malformed),
            "{bad}"
        );
    }
}
