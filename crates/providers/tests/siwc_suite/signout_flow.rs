//! Sign-out: which token is revoked, how a failed revocation ends, and races with refresh.

use std::sync::Arc;
use std::time::Duration;

use providers::provider::codex::siwc::{
    CodexRecord, CredentialState, ReauthReason, RevokeStatus, SiwcError, SiwcRecord,
};

use super::support::{
    ISSUED_CLIENT, Issuer, KEY, MemStore, SUBJECT, account, legacy_json, record_json, session,
};

fn signed_out_record(issuer: &Issuer) -> CodexRecord {
    CodexRecord::Some(SiwcRecord {
        issuer: issuer.url(),
        client_id: ISSUED_CLIENT.into(),
        subject: SUBJECT.into(),
        tokens: None,
        generation: 1,
    })
}

fn stored(issuer: &Issuer, session: super::support::Session<'_>) -> Arc<MemStore> {
    MemStore::with(
        KEY,
        &record_json(&issuer.url(), ISSUED_CLIENT, SUBJECT, Some(session)),
    )
}

// Given: a session / When: sign out / Then: the refresh token is revoked (form with the issued id), the registration stays and the next request needs a sign-in
#[tokio::test]
async fn sign_out_revokes_and_keeps_the_registration() {
    let issuer = Issuer::start().await;
    let store = stored(&issuer, session("a", "refresh-0", 3600));
    let account = account(store.clone(), &issuer);

    let outcome = account.sign_out().await.unwrap();

    assert_eq!(outcome.revoke, RevokeStatus::Confirmed);
    assert_eq!(issuer.revoked_tokens(), ["refresh-0"]);
    let form = issuer.state.revoke_requests.lock().unwrap()[0].clone();
    assert_eq!(form["client_id"], ISSUED_CLIENT);
    assert_eq!(form["token_type_hint"], "refresh_token");
    assert_eq!(
        CodexRecord::parse(store.raw(KEY).as_deref()),
        signed_out_record(&issuer)
    );
    assert_eq!(account.credential_state().await, CredentialState::Missing);
    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::SignedOut)
    );
}

// Given: a rotation that happened first / When: sign out / Then: the rotated refresh token is the one revoked
#[tokio::test]
async fn sign_out_after_a_rotation_revokes_the_rotated_token() {
    let issuer = Issuer::start().await;
    let store = stored(&issuer, session("a", "refresh-0", 60));
    let account = account(store, &issuer);
    account.authorize().await.unwrap();
    assert_eq!(issuer.refresh_tokens_seen(), ["refresh-0"]);

    account.sign_out().await.unwrap();

    assert_eq!(
        issuer.revoked_tokens(),
        ["refresh-1"],
        "not the stale refresh-0"
    );
}

async fn until(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// Given: a refresh in flight (holding the lock) / When: sign out starts meanwhile / Then: it waits, then revokes the rotated token, and the refresh itself succeeds
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_out_during_a_refresh_revokes_the_rotated_token() {
    let issuer = Issuer::start().await;
    *issuer.state.refresh_delay.lock().unwrap() = Duration::from_millis(300);
    let store = stored(&issuer, session("a", "refresh-0", 60));
    let account = Arc::new(account(store.clone(), &issuer));
    let refreshing = {
        let account = Arc::clone(&account);
        tokio::spawn(async move { account.authorize().await })
    };
    until("the refresh request", || issuer.refresh_count() == 1).await;

    let signed_out = account.sign_out().await.unwrap();

    assert_eq!(refreshing.await.unwrap().unwrap().bearer(), "access-1");
    assert_eq!(signed_out.revoke, RevokeStatus::Confirmed);
    assert_eq!(
        issuer.revoked_tokens(),
        ["refresh-1"],
        "the token the refresh issued, not refresh-0"
    );
    assert_eq!(issuer.refresh_tokens_seen(), ["refresh-0"]);
    assert_eq!(
        CodexRecord::parse(store.raw(KEY).as_deref()),
        signed_out_record(&issuer)
    );
}

// Given: a sign-out in flight (holding the lock) / When: a refresh is needed meanwhile / Then: the refresh waits, finds no session and sends nothing, and the revoked token is never refreshed
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_during_a_sign_out_is_not_sent() {
    let issuer = Issuer::start().await;
    *issuer.state.revoke_delay.lock().unwrap() = Duration::from_millis(300);
    let store = stored(&issuer, session("a", "refresh-0", 60));
    let account = Arc::new(account(store.clone(), &issuer));
    let signing_out = {
        let account = Arc::clone(&account);
        tokio::spawn(async move { account.sign_out().await })
    };
    until("the revoke request", || !issuer.revoked_tokens().is_empty()).await;

    let refreshed = account.authorize().await;

    assert_eq!(
        refreshed.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::SignedOut)
    );
    assert_eq!(
        signing_out.await.unwrap().unwrap().revoke,
        RevokeStatus::Confirmed
    );
    assert_eq!(issuer.refresh_count(), 0);
    assert_eq!(issuer.revoked_tokens(), ["refresh-0"]);
}

// Given: revocation answering 503 twice then 200 / When: sign out / Then: it is retried and confirmed
#[tokio::test]
async fn a_transient_revoke_failure_is_retried() {
    let issuer = Issuer::start().await;
    issuer
        .state
        .revoke_script
        .lock()
        .unwrap()
        .extend([503, 503]);
    let account = account(stored(&issuer, session("a", "refresh-0", 3600)), &issuer);
    assert_eq!(
        account.sign_out().await.unwrap().revoke,
        RevokeStatus::Confirmed
    );
    assert_eq!(issuer.revoked_tokens().len(), 3);
}

// Given: revocation that keeps failing / When: sign out / Then: three attempts, Unconfirmed, and the session is gone locally
#[tokio::test]
async fn a_revoke_that_never_succeeds_is_unconfirmed_but_signs_out() {
    let issuer = Issuer::start().await;
    issuer
        .state
        .revoke_script
        .lock()
        .unwrap()
        .extend([503, 503, 503, 503]);
    let store = stored(&issuer, session("a", "refresh-0", 3600));
    let account = account(store.clone(), &issuer);

    assert_eq!(
        account.sign_out().await.unwrap().revoke,
        RevokeStatus::Unconfirmed
    );

    assert_eq!(
        issuer.revoked_tokens().len(),
        3,
        "one attempt and two retries"
    );
    assert_eq!(
        CodexRecord::parse(store.raw(KEY).as_deref()),
        signed_out_record(&issuer)
    );
}

// Given: revocation refused with 400 / When: sign out / Then: not retried, Unconfirmed, signed out locally
#[tokio::test]
async fn a_refused_revoke_is_not_retried() {
    let issuer = Issuer::start().await;
    issuer.state.revoke_script.lock().unwrap().push_back(400);
    let store = stored(&issuer, session("a", "refresh-0", 3600));
    let account = account(store.clone(), &issuer);
    assert_eq!(
        account.sign_out().await.unwrap().revoke,
        RevokeStatus::Unconfirmed
    );
    assert_eq!(issuer.revoked_tokens().len(), 1);
    assert_eq!(
        CodexRecord::parse(store.raw(KEY).as_deref()),
        signed_out_record(&issuer)
    );
}

// Given: an already signed-out registration, nothing, a legacy bundle and garbage / When: sign out / Then: no request; the registration is kept, the others are deleted
#[tokio::test]
async fn sign_out_without_a_session_sends_nothing() {
    let issuer = Issuer::start().await;
    let signed_out = record_json(&issuer.url(), ISSUED_CLIENT, SUBJECT, None);
    for (initial, kept) in [
        (Some(signed_out.clone()), true),
        (None, false),
        (Some(legacy_json()), false),
        (Some("garbage".into()), false),
    ] {
        let store = Arc::new(MemStore::default());
        if let Some(text) = &initial {
            store.put(KEY, text);
        }
        let account = account(store.clone(), &issuer);
        assert_eq!(
            account.sign_out().await.unwrap().revoke,
            RevokeStatus::NotNeeded
        );
        assert_eq!(store.raw(KEY).is_some(), kept, "{initial:?}");
    }
    assert_eq!(issuer.total_requests().await, 0);
}

// Given: a registration kept by sign-out / When: signing in again / Then: the issued client id is reused
#[tokio::test]
async fn signing_in_after_sign_out_reuses_the_client_id() {
    let issuer = Issuer::start().await;
    let store = stored(&issuer, session("a", "refresh-0", 3600));
    let account = account(store, &issuer);
    account.sign_out().await.unwrap();
    let request = account
        .begin_login(super::support::HOST_ID, super::support::REDIRECT)
        .await
        .unwrap();
    assert!(request.is_reauthentication());
    assert_eq!(
        super::support::query(request.authorize_url())["client_id"],
        ISSUED_CLIENT
    );
}
