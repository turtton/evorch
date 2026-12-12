//! Reading a session for a request, refreshing it, recovering from a 401, and the quota read.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use providers::provider::codex::siwc::{
    CodexRecord, CredentialState, QuotaTokenUnavailable, ReauthReason, SiwcError, lock_path,
};
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};
use serde_json::json;

use super::support::{
    FailingStore, ISSUED_CLIENT, Issuer, KEY, MemStore, SUBJECT, account, account_with,
    legacy_json, record_json, session,
};

fn parse(store: &MemStore) -> CodexRecord {
    CodexRecord::parse(store.raw(KEY).as_deref())
}

// Given: a token valid for an hour / When: authorize twice / Then: the stored token is returned with no request and no write
#[tokio::test]
async fn a_fresh_token_is_read_not_refreshed() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-a", "refresh-0", 3600)),
        ),
    );
    let account = account(store.clone(), &issuer);

    for _ in 0..2 {
        assert_eq!(account.authorize().await.unwrap().bearer(), "access-a");
    }
    assert_eq!(issuer.total_requests().await, 0);
    assert_eq!(store.writes(), 0);
}

// Given: a token that expires in 60s / When: authorize / Then: one refresh (resource, no scope, issued id), the rotated tokens are stored and reused
#[tokio::test]
async fn an_expiring_token_is_refreshed_and_rotated() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 60)),
        ),
    );
    let account = account(store.clone(), &issuer);

    let first = account.authorize().await.unwrap();
    let second = account.authorize().await.unwrap();

    assert_eq!(first.bearer(), "access-1");
    assert_eq!(second.bearer(), "access-1");
    assert_eq!(issuer.refresh_count(), 1);
    let form = issuer.state.refresh_requests.lock().unwrap()[0].clone();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["refresh_token"], "refresh-0");
    assert_eq!(form["client_id"], ISSUED_CLIENT);
    assert_eq!(form["resource"], "https://api.openai.com/v1");
    assert!(!form.contains_key("scope"));
    let CodexRecord::Some(record) = parse(&store) else {
        panic!("record lost");
    };
    let tokens = record.tokens.unwrap();
    assert_eq!(
        (tokens.access_token.as_str(), tokens.refresh_token.as_str()),
        ("access-1", "refresh-1")
    );
    assert!(
        tokens.has_plan_scope(),
        "scopes are kept when the response omits them"
    );
}

// Given: a refresh response that omits the refresh token / When: authorize / Then: the old refresh token is kept
#[tokio::test]
async fn a_response_without_a_refresh_token_keeps_the_old_one() {
    let issuer = Issuer::start().await;
    issuer
        .state
        .omit_refresh_token
        .store(true, Ordering::SeqCst);
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 60)),
        ),
    );
    let account = account(store.clone(), &issuer);

    assert_eq!(account.authorize().await.unwrap().bearer(), "access-1");

    let CodexRecord::Some(stored) = parse(&store) else {
        panic!()
    };
    assert_eq!(stored.tokens.unwrap().refresh_token, "refresh-0");
}

// Given: a refresh response that names scopes without the plan scope / When: authorize / Then: the rotated tokens are stored but no token is handed out, in that very call and after
#[tokio::test]
async fn losing_the_plan_scope_at_refresh_stops_requests_at_once() {
    let issuer = Issuer::start().await;
    *issuer.state.refresh_scope.lock().unwrap() = Some("openid".into());
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 60)),
        ),
    );
    let account = account(store.clone(), &issuer);
    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::PlanScopeMissing)
    );
    let CodexRecord::Some(stored) = parse(&store) else {
        panic!()
    };
    let tokens = stored.tokens.unwrap();
    assert_eq!(
        tokens.refresh_token, "refresh-1",
        "the rotated token is kept"
    );
    assert!(!tokens.has_plan_scope());
    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::PlanScopeMissing)
    );
    assert_eq!(issuer.refresh_count(), 1);
}

// Given: a 401 whose recovery refresh drops the plan scope / When: recover_unauthorized / Then: no token is returned to resend with
#[tokio::test]
async fn a_recovery_that_drops_the_plan_scope_hands_out_no_token() {
    let issuer = Issuer::start().await;
    *issuer.state.refresh_scope.lock().unwrap() = Some("openid".into());
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 3600)),
        ),
    );
    let account = account(store.clone(), &issuer);
    let rejected = account.authorize().await.unwrap();
    assert_eq!(
        account.recover_unauthorized(&rejected).await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::PlanScopeMissing)
    );
    assert!(matches!(
        parse(&store),
        CodexRecord::Some(record) if record.tokens.as_ref().is_some_and(|t| !t.has_plan_scope())
    ));
}

// Given: each terminal refresh error / When: authorize / Then: the session ends, the registration stays, and the next call needs a sign-in without another request
#[tokio::test]
async fn a_rejected_refresh_token_ends_the_session_but_keeps_the_registration() {
    for code in [
        "invalid_grant",
        "invalid_refresh_token",
        "token_expired",
        "refresh_token_expired",
        "refresh_token_invalidated",
        "refresh_token_reused",
    ] {
        let issuer = Issuer::start().await;
        *issuer.state.refresh_failure.lock().unwrap() = Some((400, json!({"error": code})));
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

        assert_eq!(
            account.authorize().await.unwrap_err(),
            SiwcError::ReauthRequired(ReauthReason::SignedOut),
            "{code}"
        );
        assert_eq!(
            parse(&store),
            CodexRecord::Some(providers::provider::codex::siwc::SiwcRecord {
                issuer: issuer.url(),
                client_id: ISSUED_CLIENT.into(),
                subject: SUBJECT.into(),
                tokens: None,
                generation: 1,
            }),
            "{code}"
        );
        assert_eq!(account.credential_state().await, CredentialState::Missing);
        account.authorize().await.unwrap_err();
        assert_eq!(issuer.refresh_count(), 1, "{code}: no second request");
    }
}

// Given: invalid_client at refresh / When: authorize / Then: the whole record is deleted
#[tokio::test]
async fn invalid_client_removes_the_registration() {
    let issuer = Issuer::start().await;
    *issuer.state.refresh_failure.lock().unwrap() = Some((401, json!({"error": "invalid_client"})));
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
    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::Missing)
    );
    assert_eq!(store.raw(KEY), None);
}

// Given: transient refresh failures (503, unknown 400 code, non-JSON) / When: authorize / Then: the error is returned and the record is not touched
#[tokio::test]
async fn transient_refresh_failures_change_nothing() {
    for (status, body) in [
        (503, json!({"error": "temporarily_unavailable"})),
        (400, json!({"error": "some_new_code"})),
        (500, json!("oops")),
        (429, json!({"error": "rate_limited"})),
    ] {
        let issuer = Issuer::start().await;
        *issuer.state.refresh_failure.lock().unwrap() = Some((status, body));
        let original = record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("a", "refresh-0", 60)),
        );
        let store = MemStore::with(KEY, &original);
        let account = account(store.clone(), &issuer);
        let error = account.authorize().await.unwrap_err();
        assert!(
            matches!(error, SiwcError::Token { status: s, .. } if s == status),
            "{status}: {error:?}"
        );
        assert_eq!(store.raw(KEY).unwrap(), original, "{status}");
    }
}

// Given: the token another task already rotated / When: recover_unauthorized(rejected) / Then: it is used with no request
#[tokio::test]
async fn a_token_rotated_elsewhere_is_adopted_without_a_request() {
    let issuer = Issuer::start().await;
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 3600)),
        ),
    );
    let account = account(store.clone(), &issuer);
    let rejected = account.authorize().await.unwrap();
    store.put(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-new", "refresh-1", 3600)),
        ),
    );

    let recovered = account.recover_unauthorized(&rejected).await.unwrap();

    assert_eq!(recovered.bearer(), "access-new");
    assert_eq!(issuer.total_requests().await, 0);
}

// Given: a 401 for the stored token / When: eight tasks recover at once / Then: exactly one refresh happens and all get the rotated token
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_recoveries_refresh_once() {
    let issuer = Issuer::start().await;
    *issuer.state.refresh_delay.lock().unwrap() = Duration::from_millis(150);
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 3600)),
        ),
    );
    let account = Arc::new(account(store, &issuer));
    let rejected = account.authorize().await.unwrap();

    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let (account, rejected) = (Arc::clone(&account), rejected.clone());
            tokio::spawn(async move { account.recover_unauthorized(&rejected).await.unwrap() })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap().bearer(), "access-1");
    }
    assert_eq!(issuer.refresh_count(), 1);
}

// Given: a 401 whose refresh token the server then rejects / When: recover / Then: ReauthRequired and the session is ended once
#[tokio::test]
async fn a_recovery_that_the_server_rejects_ends_the_session() {
    let issuer = Issuer::start().await;
    *issuer.state.refresh_failure.lock().unwrap() = Some((400, json!({"error": "invalid_grant"})));
    let store = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 3600)),
        ),
    );
    let account = account(store.clone(), &issuer);
    let rejected = account.authorize().await.unwrap();
    assert_eq!(
        account.recover_unauthorized(&rejected).await.unwrap_err(),
        SiwcError::ReauthRequired(ReauthReason::SignedOut)
    );
    assert!(matches!(parse(&store), CodexRecord::Some(record) if record.tokens.is_none()));
}

// Given: each unusable stored state / When: authorize and credential_state / Then: ReauthRequired with the reason, state Missing, and nothing is written or sent
#[tokio::test]
async fn unusable_records_ask_for_a_sign_in_and_are_not_modified() {
    let issuer = Issuer::start().await;
    let no_plan = {
        let mut s = session("a", "r", 3600);
        s.scopes = &["openid"];
        record_json(&issuer.url(), ISSUED_CLIENT, SUBJECT, Some(s))
    };
    let cases: Vec<(Option<String>, ReauthReason)> = vec![
        (None, ReauthReason::Missing),
        (Some(legacy_json()), ReauthReason::Legacy),
        (Some("garbage".into()), ReauthReason::Corrupt),
        (
            Some(r#"{"issuer":"i","client_id":"c","subject":"s","tokens":null,"extra":1}"#.into()),
            ReauthReason::Corrupt,
        ),
        (
            Some(record_json(&issuer.url(), ISSUED_CLIENT, SUBJECT, None)),
            ReauthReason::SignedOut,
        ),
        (Some(no_plan), ReauthReason::PlanScopeMissing),
        (
            Some(record_json(
                "https://elsewhere.example",
                ISSUED_CLIENT,
                SUBJECT,
                Some(session("a", "r", 3600)),
            )),
            ReauthReason::Corrupt,
        ),
    ];
    for (stored, reason) in cases {
        let store = Arc::new(MemStore::default());
        if let Some(text) = &stored {
            store.put(KEY, text);
        }
        let account = account(store.clone(), &issuer);
        assert_eq!(
            account.authorize().await.unwrap_err(),
            SiwcError::ReauthRequired(reason),
            "{stored:?}"
        );
        assert_eq!(
            account.credential_state().await,
            CredentialState::Missing,
            "{stored:?}"
        );
        assert_eq!(store.raw(KEY), stored, "{stored:?}");
        assert_eq!(store.writes(), 0);
    }
    assert_eq!(issuer.total_requests().await, 0);
}

// Given: a store that cannot be read / When: authorize, credential_state, quota / Then: StoreUnavailable / Unavailable, never ReauthRequired, and nothing is written
#[tokio::test]
async fn a_store_failure_is_not_reported_as_a_missing_sign_in() {
    let issuer = Issuer::start().await;
    let store = Arc::new(FailingStore::default());
    let account = account(store.clone(), &issuer);

    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::StoreUnavailable
    );
    assert_eq!(
        account.credential_state().await,
        CredentialState::Unavailable
    );
    assert_eq!(
        account.quota_access_token().await.unwrap_err(),
        QuotaTokenUnavailable::Store
    );
    assert_eq!(
        account.sign_out().await.unwrap_err(),
        SiwcError::StoreUnavailable
    );
    assert_eq!(store.writes.load(Ordering::SeqCst), 0);
    assert_eq!(issuer.total_requests().await, 0);
}

// Given: K1 holds a legacy record shared by two profiles and K2 a valid session / When: each key's account is used / Then: K2 keeps working and K1 needs a sign-in
#[tokio::test]
async fn one_key_with_a_legacy_record_does_not_stop_another_key() {
    let issuer = Issuer::start().await;
    let store = Arc::new(MemStore::default());
    store.put("k1", &legacy_json());
    store.put(
        "k2",
        &record_json(
            &issuer.url(),
            "client-2",
            "user-2",
            Some(session("access-k2", "r2", 3600)),
        ),
    );
    let store: Arc<dyn CredentialStore> = store;
    let (k1_p1, k1_p2, k2) = (
        account_with(store.clone(), &issuer, "k1", None, None),
        account_with(store.clone(), &issuer, "k1", None, None),
        account_with(store.clone(), &issuer, "k2", None, None),
    );

    assert_eq!(k2.authorize().await.unwrap().bearer(), "access-k2");
    for shared in [&k1_p1, &k1_p2] {
        assert_eq!(shared.credential_state().await, CredentialState::Missing);
        assert_eq!(
            shared.authorize().await.unwrap_err(),
            SiwcError::ReauthRequired(ReauthReason::Legacy)
        );
    }
}

// Given: valid / expiring / absent / unusable stored tokens / When: quota_access_token / Then: only the valid one is returned, and no request, write or lock file ever happens
#[tokio::test]
async fn the_quota_read_never_refreshes_writes_or_locks() {
    let issuer = Issuer::start().await;
    let locks = tempfile::tempdir().unwrap();
    let cases = [
        (Some(session("access-q", "r", 3600)), Ok("access-q")),
        (
            Some(session("a", "r", 60)),
            Err(QuotaTokenUnavailable::Expiring),
        ),
        (
            Some(session("a", "r", -60)),
            Err(QuotaTokenUnavailable::Expiring),
        ),
        (None, Err(QuotaTokenUnavailable::NotSignedIn)),
    ];
    for (stored, expected) in cases {
        let store = MemStore::empty();
        if let Some(stored) = stored {
            store.put(
                KEY,
                &record_json(&issuer.url(), ISSUED_CLIENT, SUBJECT, Some(stored)),
            );
        }
        let before = store.raw(KEY);
        let account = account_with(store.clone(), &issuer, KEY, Some(locks.path()), None);
        let got = account
            .quota_access_token()
            .await
            .map(|a| a.bearer().to_owned());
        assert_eq!(got.as_deref().map_err(|e| *e), expected);
        assert_eq!(store.raw(KEY), before);
        assert_eq!(store.writes(), 0);
    }
    assert_eq!(issuer.total_requests().await, 0);
    assert!(
        !lock_path(locks.path(), KEY).exists(),
        "no lock file was created"
    );
}

// Given: another process holds the credential lock / When: authorize needs a refresh with a short wait / Then: LockTimeout within the bound, no request, and the fresh-token path is not blocked
#[tokio::test]
async fn the_lock_wait_is_bounded_and_the_fast_path_ignores_it() {
    let issuer = Issuer::start().await;
    let locks = tempfile::tempdir().unwrap();
    let expiring = record_json(
        &issuer.url(),
        ISSUED_CLIENT,
        SUBJECT,
        Some(session("a", "refresh-0", 60)),
    );
    let store = MemStore::with(KEY, &expiring);
    let account = account_with(
        store.clone(),
        &issuer,
        KEY,
        Some(locks.path()),
        Some(Duration::from_millis(300)),
    );
    let held = providers::provider::codex::siwc::acquire_lock(
        KEY,
        Some(locks.path()),
        Duration::from_secs(1),
    )
    .await
    .unwrap();

    let started = Instant::now();
    assert_eq!(
        account.authorize().await.unwrap_err(),
        SiwcError::LockTimeout
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(issuer.total_requests().await, 0);
    assert_eq!(store.raw(KEY).unwrap(), expiring);

    store.put(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("fresh", "refresh-0", 3600)),
        ),
    );
    assert_eq!(account.authorize().await.unwrap().bearer(), "fresh");
    drop(held);
}

/// A store whose first read blocks the calling thread until the test releases it, to prove
/// the read is not run on the executor.
struct SlowStore {
    inner: Arc<MemStore>,
    reads: AtomicUsize,
    entered: tokio::sync::Notify,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl CredentialStore for SlowStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            // The bound makes a read on the executor thread fail the test instead of hanging.
            let release = self
                .release
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if release.recv_timeout(Duration::from_secs(10)).is_err() {
                return Err(CredentialError::Io {
                    detail: "the read was never released".to_owned(),
                });
            }
        }
        self.inner.get(key)
    }
    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.inner.set(key, value)
    }
    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.inner.delete(key)
    }
}

// Given: a store whose read blocks its thread on a single-threaded runtime / When: authorize runs beside a task that releases the read / Then: that task runs while the read is blocked (the read is off the executor thread) and authorize succeeds
#[tokio::test(flavor = "current_thread")]
async fn store_reads_do_not_block_the_async_thread() {
    let issuer = Issuer::start().await;
    let inner = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("a", "r", 3600)),
        ),
    );
    let (release, receiver) = std::sync::mpsc::channel();
    let store = Arc::new(SlowStore {
        inner,
        reads: AtomicUsize::new(0),
        entered: tokio::sync::Notify::new(),
        release: std::sync::Mutex::new(receiver),
    });
    let account = account(store.clone(), &issuer);

    let (authorized, ()) = tokio::join!(account.authorize(), async {
        store.entered.notified().await;
        release.send(()).unwrap();
    });

    authorized.unwrap();
    assert_eq!(store.reads.load(Ordering::SeqCst), 1);
}

// Given: an invalid_client refresh whose delete has passed its comparison and is stopped / When: the caller is cancelled and a sign-in tries to store a new session / Then: the lock is still held until the delete is done, so the sign-in cannot be deleted afterwards
#[tokio::test]
async fn a_cancelled_caller_keeps_the_lock_until_the_write_is_done() {
    let issuer = Issuer::start().await;
    *issuer.state.refresh_failure.lock().unwrap() = Some((401, json!({"error": "invalid_client"})));
    let inner = MemStore::with(
        KEY,
        &record_json(
            &issuer.url(),
            ISSUED_CLIENT,
            SUBJECT,
            Some(session("access-old", "refresh-0", 60)),
        ),
    );
    let store = super::support::GateStore::new(Arc::clone(&inner));
    store.stop_next_write();
    let account = Arc::new(account(store.clone(), &issuer));

    let caller = tokio::spawn({
        let account = Arc::clone(&account);
        async move { account.authorize().await }
    });
    tokio::time::timeout(Duration::from_secs(10), store.wait_stopped())
        .await
        .expect("never stopped");
    caller.abort();
    let _ = caller.await;

    // A writer that wants the same key cannot get in while the stopped delete is pending.
    let short = account_with(
        store.clone(),
        &issuer,
        KEY,
        None,
        Some(Duration::from_millis(150)),
    );
    assert_eq!(short.sign_out().await.unwrap_err(), SiwcError::LockTimeout);
    // A sign-in that reaches its callback now waits for the lock too.
    let relogin_account = super::support::account(store.clone(), &issuer);
    let relogin = super::support::sign_in(
        &relogin_account,
        &issuer,
        SUBJECT,
        super::support::FULL_SCOPE,
    );
    tokio::pin!(relogin);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut relogin)
            .await
            .is_err(),
        "the sign-in must wait for the lock"
    );

    store.release();
    // The pending delete finishes first; the sign-in then finds its starting record gone and is
    // refused as stale instead of being stored and then deleted.
    assert_eq!(relogin.await, Err(SiwcError::Superseded));
    assert_eq!(inner.raw(KEY), None);
    // Now the key is free: a writer takes the lock and finds the finished state.
    let free = super::support::account(store, &issuer);
    assert_eq!(
        free.sign_out().await.unwrap().revoke,
        providers::provider::codex::siwc::RevokeStatus::NotNeeded
    );
}
