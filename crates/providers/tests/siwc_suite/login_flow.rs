//! Sign-in through the whole account: registration, re-authentication and every refusal.

use std::sync::Arc;

use providers::provider::codex::siwc::{
    AUTHORIZATION_CODE_FORM_KEYS, CodexRecord, CredentialState, LoginBasis, LoginCallback,
    LoginOutcome, LoginRequest, ReauthReason, SIWC_PLAN_SCOPE, SIWC_REGISTRATION_CLIENT_ID,
    SIWC_RESOURCE, SiwcAccount, SiwcError,
};
use serde_json::json;

use super::support::{
    FULL_SCOPE, HOST_ID, ISSUED_CLIENT, Issuer, MemStore, REDIRECT, SUBJECT, account, legacy_json,
    query, record_json, session, sign_in,
};

const KEY: &str = super::support::KEY;

// Given: nothing stored / When: a whole sign-in / Then: the issued client id and the account are stored, the ID token is not, and the exchange is a form with the issued id
#[tokio::test]
async fn a_first_sign_in_registers_and_stores_no_id_token() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);

    let outcome = sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();

    let LoginOutcome::Ready {
        newly_granted_plan_scope,
        scope_identity,
        ..
    } = outcome
    else {
        panic!("expected Ready, got {outcome:?}");
    };
    assert!(newly_granted_plan_scope);
    let raw = store.raw(KEY).unwrap();
    assert!(!raw.contains("id_token"));
    let CodexRecord::Some(record) = CodexRecord::parse(Some(&raw)) else {
        panic!("not a record: {raw}");
    };
    assert_eq!(record.client_id, ISSUED_CLIENT);
    assert_eq!(record.subject, SUBJECT);
    assert_eq!(record.issuer, issuer.url());
    assert_eq!(record.scope_identity(), scope_identity);
    assert!(record.has_plan_scope());

    let exchanges = issuer.state.exchange_requests.lock().unwrap().clone();
    assert_eq!(exchanges.len(), 1);
    let form = &exchanges[0];
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], "code-1");
    assert_eq!(form["redirect_uri"], REDIRECT);
    assert_eq!(
        form["client_id"], ISSUED_CLIENT,
        "the issued id, never the placeholder"
    );
    assert!(!form["code_verifier"].is_empty());
    assert_eq!(
        form["resource"], SIWC_RESOURCE,
        "the exchange repeats the authorize resource"
    );
    let mut keys: Vec<&str> = form.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut documented = AUTHORIZATION_CODE_FORM_KEYS.to_vec();
    documented.sort_unstable();
    assert_eq!(keys, documented);
    assert!(!form.values().any(|v| v == SIWC_REGISTRATION_CLIENT_ID));
}

// Given: a first sign-in / When: begin_login / Then: the authorize URL has no hints and no credential, and the JWKS is fetched once for a known kid
#[tokio::test]
async fn the_authorize_url_carries_no_hint_and_the_jwks_is_cached() {
    let issuer = Issuer::start().await;
    let account = account(MemStore::empty(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    assert_eq!(params["client_id"], SIWC_REGISTRATION_CLIENT_ID);
    assert!(!params.contains_key("id_token_hint") && !params.contains_key("login_hint"));
    assert!(
        request
            .authorize_url()
            .starts_with(&format!("{}/api/accounts/authorize?", issuer.url()))
    );

    sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();
    sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();
    assert_eq!(issuer.jwks_calls(), 1, "a known kid does not refetch");
}

// Given: an ID token under a kid the cache lacks / When: signing in / Then: the JWKS is refetched once and the sign-in passes; a still-unknown kid fails
#[tokio::test]
async fn an_unknown_kid_refetches_the_jwks_once() {
    let issuer = Issuer::start().await;
    let account = account(MemStore::empty(), &issuer);
    sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();
    assert_eq!(issuer.jwks_calls(), 1);

    *issuer.state.keys.lock().unwrap() = vec![
        super::support::jwk(1, "kid-1"),
        super::support::jwk(2, "kid-2"),
    ];
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    let claims = super::support::id_claims(
        &issuer.url(),
        &params["client_id"],
        &params["nonce"],
        SUBJECT,
    );
    *issuer.state.exchange_reply.lock().unwrap() = Some((
        200,
        json!({
            "access_token": "a", "refresh_token": "r", "expires_in": 3600, "scope": FULL_SCOPE,
            "id_token": super::support::sign_jwt(2, &super::support::rs256_header("kid-2"), &claims),
        }),
    ));
    let callback = request
        .parse_callback_url(&format!("{REDIRECT}?code=c&state={}", params["state"]))
        .unwrap();
    account.complete_login(request, callback).await.unwrap();
    assert_eq!(issuer.jwks_calls(), 2);

    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    let claims = super::support::id_claims(
        &issuer.url(),
        &params["client_id"],
        &params["nonce"],
        SUBJECT,
    );
    *issuer.state.exchange_reply.lock().unwrap() = Some((
        200,
        json!({
            "access_token": "a", "refresh_token": "r", "expires_in": 3600, "scope": FULL_SCOPE,
            "id_token": super::support::sign_jwt(2, &super::support::rs256_header("kid-9"), &claims),
        }),
    ));
    let callback = request
        .parse_callback_url(&format!("{REDIRECT}?code=c&state={}", params["state"]))
        .unwrap();
    let error = account.complete_login(request, callback).await.unwrap_err();
    assert!(matches!(error, SiwcError::IdToken(_)), "{error:?}");
    assert_eq!(issuer.jwks_calls(), 3, "one refetch, not a loop");
}

// Given: a denial on the consent page / When: completed / Then: Declined, no token request, nothing written
#[tokio::test]
async fn a_denial_exchanges_nothing_and_writes_nothing() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let state = query(request.authorize_url())["state"].clone();
    let callback = request
        .parse_callback_url(&format!("{REDIRECT}?error=access_denied&state={state}"))
        .unwrap();
    assert_eq!(callback, LoginCallback::Declined);
    assert_eq!(
        account.complete_login(request, callback).await,
        Err(SiwcError::Declined)
    );
    assert_eq!(issuer.total_requests().await, 0);
    assert_eq!(store.writes(), 0);
}

// Given: callbacks whose client_id is missing, the placeholder, or a different one on re-authentication / When: completed / Then: rejected before any exchange
#[tokio::test]
async fn the_callback_client_id_is_checked_before_the_exchange() {
    let issuer = Issuer::start().await;
    let first = account(MemStore::empty(), &issuer);
    for client_id in [None, Some(SIWC_REGISTRATION_CLIENT_ID)] {
        let request = first.begin_login(HOST_ID, REDIRECT).await.unwrap();
        let callback = LoginCallback::Code {
            code: "c".into(),
            client_id: client_id.map(str::to_owned),
        };
        assert_eq!(
            first.complete_login(request, callback).await,
            Err(SiwcError::CallbackRejected),
            "{client_id:?}"
        );
    }

    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            "issued-A",
            SUBJECT,
            Some(session("a", "r", 3600)),
        ),
    );
    let second = account(store.clone(), &issuer);
    let request = second.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let callback = LoginCallback::Code {
        code: "c".into(),
        client_id: Some("issued-B".into()),
    };
    assert_eq!(
        second.complete_login(request, callback).await,
        Err(SiwcError::CallbackRejected)
    );
    assert_eq!(issuer.total_requests().await, 0);
    assert_eq!(store.writes(), 0);
}

// Given: a registered account / When: a different account signs in / Then: AccountMismatch and the stored record is untouched
#[tokio::test]
async fn a_different_account_is_refused_and_nothing_is_overwritten() {
    let issuer = Issuer::start().await;
    let original = record_json(
        &issuer.url(),
        ISSUED_CLIENT,
        SUBJECT,
        Some(session("a", "r", 3600)),
    );
    let store = MemStore::with(KEY, &original);
    let account = account(store.clone(), &issuer);

    let error = sign_in(&account, &issuer, "someone-else", FULL_SCOPE)
        .await
        .unwrap_err();

    assert_eq!(error, SiwcError::AccountMismatch);
    assert_eq!(store.raw(KEY).unwrap(), original);
    assert_eq!(store.writes(), 0);
}

// Given: an ID token that fails verification / When: signing in / Then: the error is IdToken and nothing is written
#[tokio::test]
async fn a_bad_id_token_writes_nothing() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    let claims = super::support::id_claims(&issuer.url(), ISSUED_CLIENT, "not-the-nonce", SUBJECT);
    *issuer.state.exchange_reply.lock().unwrap() = Some((
        200,
        json!({
            "access_token": "a", "refresh_token": "r", "expires_in": 3600, "scope": FULL_SCOPE,
            "id_token": super::support::sign_jwt(1, &super::support::rs256_header("kid-1"), &claims),
        }),
    ));
    let callback = request
        .parse_callback_url(&format!(
            "{REDIRECT}?code=c&state={}&client_id={ISSUED_CLIENT}",
            params["state"]
        ))
        .unwrap();
    let error = account.complete_login(request, callback).await.unwrap_err();
    assert!(matches!(error, SiwcError::IdToken(_)), "{error:?}");
    assert_eq!(store.writes(), 0);
}

// Given: a token response without the plan scope / When: signing in / Then: the session is kept but reported as not allowed, and requests need a new sign-in
#[tokio::test]
async fn a_sign_in_without_the_plan_scope_is_kept_but_not_usable() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);

    let outcome = sign_in(
        &account,
        &issuer,
        SUBJECT,
        "openid profile email offline_access",
    )
    .await;

    assert_eq!(outcome, Ok(LoginOutcome::PlanUsageNotAllowed));
    assert!(matches!(
        CodexRecord::parse(store.raw(KEY).as_deref()),
        CodexRecord::Some(record) if record.tokens.is_some() && !record.has_plan_scope()
    ));
    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::PlanScopeMissing)
    );
    // The next authorize URL asks for consent again because the stored grant lacks the scope.
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    assert_eq!(params["prompt"], "consent");
    assert_eq!(params["client_id"], ISSUED_CLIENT);
}

// Given: a registration with a plan-scope session / When: signing in again / Then: the issued id is reused, no consent is forced, and it is not a first grant
#[tokio::test]
async fn re_authentication_reuses_the_registration() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("a", "r", 3600)),
        ),
    );
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    assert_eq!(params["client_id"], ISSUED_CLIENT);
    assert!(!params.contains_key("prompt"));
    assert!(!params.contains_key("agent_name_hint"));

    let outcome = sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        LoginOutcome::Ready {
            newly_granted_plan_scope: false,
            ..
        }
    ));
}

// Given: a signed-out registration / When: signing in again / Then: the plan scope counts as newly granted
#[tokio::test]
async fn signing_in_after_a_sign_out_grants_the_plan_scope_again() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(&issuer.url(), ISSUED_CLIENT, SUBJECT, None),
    );
    let account = account(store, &issuer);
    let outcome = sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        LoginOutcome::Ready {
            newly_granted_plan_scope: true,
            ..
        }
    ));
}

// Given: a legacy device-flow bundle / When: signing in / Then: it is replaced by a registration
#[tokio::test]
async fn a_legacy_record_is_replaced_by_a_new_registration() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(KEY, &legacy_json());
    let account = account(store.clone(), &issuer);
    sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();
    assert!(matches!(
        CodexRecord::parse(store.raw(KEY).as_deref()),
        CodexRecord::Some(_)
    ));
}

// Given: a sign-in in progress / When: the stored record changes before it completes / Then: Superseded and the other record is kept
#[tokio::test]
async fn a_record_that_changed_during_sign_in_is_not_overwritten() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    issuer.reply_to_exchange(&params["nonce"], ISSUED_CLIENT, SUBJECT, FULL_SCOPE);
    let other = record_json(
        &issuer.url(),
        "other-client",
        "other-user",
        Some(session("x", "y", 3600)),
    );
    store.put(KEY, &other);
    let callback = request
        .parse_callback_url(&format!(
            "{REDIRECT}?code=c&state={}&client_id={ISSUED_CLIENT}",
            params["state"]
        ))
        .unwrap();

    assert_eq!(
        account.complete_login(request, callback).await,
        Err(SiwcError::Superseded)
    );
    assert_eq!(store.raw(KEY).unwrap(), other);
}

// Given: an unreadable credential store / When: signing in starts / Then: it fails with StoreUnavailable and writes nothing
#[tokio::test]
async fn an_unreadable_store_stops_the_sign_in_before_it_starts() {
    let issuer = Issuer::start().await;
    let store = Arc::new(super::support::FailingStore::default());
    let account = account(store.clone(), &issuer);
    assert_eq!(
        account.begin_login(HOST_ID, REDIRECT).await.unwrap_err(),
        SiwcError::StoreUnavailable
    );
    assert_eq!(store.writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(issuer.total_requests().await, 0);
}

// Given: a record from another issuer / When: begin_login / Then: it registers anew instead of reusing the foreign client id
#[tokio::test]
async fn a_foreign_issuer_record_is_not_reused() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            "https://elsewhere.example",
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("a", "r", 3600)),
        ),
    );
    let account = account(store, &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    assert!(!request.is_reauthentication());
    assert_eq!(
        query(request.authorize_url())["client_id"],
        SIWC_REGISTRATION_CLIENT_ID
    );
    assert!(SIWC_PLAN_SCOPE.starts_with("chatgpt."));
}

// Given: a refused code exchange after registration / When: the diagnostic is read and a fresh authorize is started with the issued id / Then: the OAuth error and description are kept, the retry reuses the issued id without a new registration, and the retry stores the account
#[tokio::test]
async fn a_refused_exchange_keeps_the_issued_client_for_the_next_authorize() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);

    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let basis = request.basis();
    let state = query(request.authorize_url())["state"].clone();
    *issuer.state.exchange_reply.lock().unwrap() = Some((
        400,
        json!({"error": "invalid_grant", "error_description": "The code is not valid."}),
    ));
    let callback = request
        .parse_callback_url(&format!(
            "{REDIRECT}?code=bad&state={state}&client_id={ISSUED_CLIENT}"
        ))
        .unwrap();
    let error = account.complete_login(request, callback).await.unwrap_err();
    assert_eq!(
        error,
        SiwcError::Token {
            status: 400,
            code: Some("invalid_grant".into()),
            description: Some("The code is not valid.".into()),
            request_id: None,
        }
    );
    assert_eq!(store.writes(), 0);

    let request = account
        .restart_login(&basis, Some(ISSUED_CLIENT), HOST_ID, REDIRECT)
        .unwrap();
    let params = query(request.authorize_url());
    assert_eq!(params["client_id"], ISSUED_CLIENT);
    assert!(!params.contains_key("agent_name_hint"));
    assert!(!params.contains_key("prompt"));
    issuer.reply_to_exchange(&params["nonce"], ISSUED_CLIENT, SUBJECT, FULL_SCOPE);
    let callback = request
        .parse_callback_url(&format!("{REDIRECT}?code=good&state={}", params["state"]))
        .unwrap();
    let outcome = account.complete_login(request, callback).await.unwrap();
    assert!(matches!(outcome, LoginOutcome::Ready { .. }), "{outcome:?}");
    let CodexRecord::Some(record) = CodexRecord::parse(store.raw(KEY).as_deref()) else {
        panic!("not stored");
    };
    assert_eq!(record.client_id, ISSUED_CLIENT);

    // A callback that names a different client than the retained one is refused.
    let other = MemStore::empty();
    let other = self::account(other, &issuer);
    let request = other
        .restart_login(&basis, Some(ISSUED_CLIENT), HOST_ID, REDIRECT)
        .unwrap();
    let callback = LoginCallback::Code {
        code: "c".into(),
        client_id: Some("someone-else".into()),
    };
    assert_eq!(
        other.complete_login(request, callback).await,
        Err(SiwcError::CallbackRejected)
    );
}

/// Starts a re-authentication on `account` and returns it with its callback. The fake server
/// answers one exchange at a time: call [`answer`] before completing.
fn answer(issuer: &Issuer, request: &LoginRequest) {
    let params = query(request.authorize_url());
    issuer.reply_to_exchange(&params["nonce"], ISSUED_CLIENT, SUBJECT, FULL_SCOPE);
}

/// Starts a re-authentication on `account` and returns it with its callback.
async fn started_reauth(account: &SiwcAccount) -> (LoginRequest, LoginCallback) {
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    assert!(request.is_reauthentication());
    let params = query(request.authorize_url());
    let callback = request
        .parse_callback_url(&format!(
            "{REDIRECT}?code=c&state={}&client_id={ISSUED_CLIENT}",
            params["state"]
        ))
        .unwrap();
    (request, callback)
}

// Given: a token response without `scope` / When: signing in / Then: nothing is assumed granted: not usable, plan scope missing
#[tokio::test]
async fn a_token_response_without_scope_does_not_grant_the_plan_scope() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let params = query(request.authorize_url());
    issuer.reply_to_exchange(&params["nonce"], ISSUED_CLIENT, SUBJECT, FULL_SCOPE);
    issuer.drop_exchange_scope();
    let callback = request
        .parse_callback_url(&format!(
            "{REDIRECT}?code=c&state={}&client_id={ISSUED_CLIENT}",
            params["state"]
        ))
        .unwrap();

    assert_eq!(
        account.complete_login(request, callback).await,
        Ok(LoginOutcome::PlanUsageNotAllowed)
    );
    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::PlanScopeMissing)
    );
}

// Given: a re-authentication started with a session / When: the user signs out before the callback is pasted / Then: the stale sign-in is not stored and the sign-out stands
#[tokio::test]
async fn a_sign_in_started_before_a_sign_out_does_not_undo_it() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("a", "refresh-0", 3600)),
        ),
    );
    let account = account(store.clone(), &issuer);
    let (request, callback) = started_reauth(&account).await;

    account.sign_out().await.unwrap();
    let signed_out = store.raw(KEY).unwrap();
    answer(&issuer, &request);
    assert_eq!(
        account.complete_login(request, callback).await,
        Err(SiwcError::Superseded)
    );
    assert_eq!(store.raw(KEY).unwrap(), signed_out);
    assert_eq!(account.credential_state().await, CredentialState::Missing);
}

// Given: two re-authentications started from the same session / When: the first completes / Then: the second is stale
#[tokio::test]
async fn only_one_of_two_started_sign_ins_is_stored() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("a", "refresh-0", 3600)),
        ),
    );
    let account = account(store.clone(), &issuer);
    let (first, first_callback) = started_reauth(&account).await;
    let (second, second_callback) = started_reauth(&account).await;

    answer(&issuer, &first);
    assert!(matches!(
        account.complete_login(first, first_callback).await,
        Ok(LoginOutcome::Ready { .. })
    ));
    let stored = store.raw(KEY).unwrap();
    answer(&issuer, &second);
    assert_eq!(
        account.complete_login(second, second_callback).await,
        Err(SiwcError::Superseded)
    );
    assert_eq!(store.raw(KEY).unwrap(), stored);
}

// Given: a re-authentication started with a session / When: a refresh rotates the tokens before the callback / Then: it is the same session and the sign-in is stored
#[tokio::test]
async fn a_refresh_rotation_does_not_make_a_started_sign_in_stale() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("a", "refresh-0", 60)),
        ),
    );
    let account = account(store.clone(), &issuer);
    let (request, callback) = started_reauth(&account).await;

    account.authorize().await.unwrap();
    assert_eq!(issuer.refresh_count(), 1);

    answer(&issuer, &request);
    assert!(matches!(
        account.complete_login(request, callback).await,
        Ok(LoginOutcome::Ready { .. })
    ));
}

/// Starts the first authorize of `request`'s sign-in and has the provider refuse its code as
/// `invalid_grant`. Returns what the sign-in was decided from.
async fn refuse_the_first_exchange(
    account: &SiwcAccount,
    issuer: &Issuer,
    request: LoginRequest,
) -> LoginBasis {
    let basis = request.basis();
    let params = query(request.authorize_url());
    let client = if request.is_reauthentication() {
        params["client_id"].clone()
    } else {
        ISSUED_CLIENT.to_owned()
    };
    *issuer.state.exchange_reply.lock().unwrap() = Some((400, json!({"error": "invalid_grant"})));
    let callback = request
        .parse_callback_url(&format!(
            "{REDIRECT}?code=bad&state={}&client_id={client}",
            params["state"]
        ))
        .unwrap();
    assert!(matches!(
        account.complete_login(request, callback).await,
        Err(SiwcError::Token { .. })
    ));
    basis
}

/// Authorizes again from `basis` and lets the provider accept the new code.
async fn authorize_again_and_complete(
    account: &SiwcAccount,
    issuer: &Issuer,
    basis: &LoginBasis,
    issued: Option<&str>,
) -> Result<LoginOutcome, SiwcError> {
    let request = account
        .restart_login(basis, issued, HOST_ID, REDIRECT)
        .unwrap();
    let params = query(request.authorize_url());
    let client = params["client_id"].clone();
    issuer.reply_to_exchange(&params["nonce"], &client, SUBJECT, FULL_SCOPE);
    let callback = request
        .parse_callback_url(&format!(
            "{REDIRECT}?code=good&state={}&client_id={client}",
            params["state"]
        ))
        .unwrap();
    account.complete_login(request, callback).await
}

fn session_record(issuer: &Issuer) -> String {
    record_json(
        &issuer.url(),
        ISSUED_CLIENT,
        SUBJECT,
        Some(session("a", "refresh-0", 3600)),
    )
}

// Given: a first sign-in whose code was refused / When: another sign-in stores a registration before the new authorize completes / Then: the new authorize is stale (Superseded) and the other registration stays
#[tokio::test]
async fn a_new_authorize_does_not_overwrite_a_registration_stored_in_between() {
    let issuer = Issuer::start().await;
    let store = MemStore::empty();
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let basis = refuse_the_first_exchange(&account, &issuer, request).await;

    let other = record_json(
        &issuer.url(),
        "other-client",
        "other-user",
        Some(session("x", "y", 3600)),
    );
    store.put(KEY, &other);

    assert_eq!(
        authorize_again_and_complete(&account, &issuer, &basis, Some(ISSUED_CLIENT)).await,
        Err(SiwcError::Superseded)
    );
    assert_eq!(store.raw(KEY).unwrap(), other);
}

// Given: a re-authentication whose code was refused / When: the person signs out before the new authorize completes / Then: the new authorize is stale and the sign-out stands
#[tokio::test]
async fn a_new_authorize_does_not_undo_a_sign_out_in_between() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(KEY, &session_record(&issuer));
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    assert!(request.is_reauthentication());
    let basis = refuse_the_first_exchange(&account, &issuer, request).await;

    account.sign_out().await.unwrap();
    let signed_out = store.raw(KEY).unwrap();

    assert_eq!(
        authorize_again_and_complete(&account, &issuer, &basis, None).await,
        Err(SiwcError::Superseded)
    );
    assert_eq!(store.raw(KEY).unwrap(), signed_out);
}

// Given: a re-authentication whose code was refused / When: another sign-in of the same registration completes first / Then: the new authorize is stale and the other sign-in stays
#[tokio::test]
async fn a_new_authorize_does_not_overwrite_another_sign_in_in_between() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(KEY, &session_record(&issuer));
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    let basis = refuse_the_first_exchange(&account, &issuer, request).await;

    sign_in(&account, &issuer, SUBJECT, FULL_SCOPE)
        .await
        .unwrap();
    let other_sign_in = store.raw(KEY).unwrap();

    assert_eq!(
        authorize_again_and_complete(&account, &issuer, &basis, None).await,
        Err(SiwcError::Superseded)
    );
    assert_eq!(store.raw(KEY).unwrap(), other_sign_in);
}

// Given: a first sign-in over a legacy record whose code was refused / When: the legacy record is removed (a sign-out) before the new authorize completes / Then: the new authorize is stale and nothing is stored
#[tokio::test]
async fn a_new_authorize_over_a_legacy_record_is_stale_after_it_was_removed() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(KEY, &legacy_json());
    let account = account(store.clone(), &issuer);
    let request = account.begin_login(HOST_ID, REDIRECT).await.unwrap();
    assert!(!request.is_reauthentication());
    let basis = refuse_the_first_exchange(&account, &issuer, request).await;

    account.sign_out().await.unwrap();
    assert_eq!(store.raw(KEY), None);

    assert_eq!(
        authorize_again_and_complete(&account, &issuer, &basis, Some(ISSUED_CLIENT)).await,
        Err(SiwcError::Superseded)
    );
    assert_eq!(store.raw(KEY), None);
}
