//! Two real processes sharing one credential store and lock directory.
//!
//! The test binary re-runs itself with `child_entry`, which acts as the second process. The
//! authorization server is a mock in the parent; the child reaches it over loopback.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use providers::provider::codex::siwc::{
    CodexRecord, ReauthReason, RevokeStatus, SiwcError, lock_path,
};
use sandbox::credential::CredentialStore;

use super::support::{
    ISSUED_CLIENT, Issuer, KEY, SUBJECT, SharedFileStore, account_with, record_json, session,
};

const OP: &str = "SIWC_CHILD_OP";
const AUTH: &str = "SIWC_CHILD_AUTH";
const STORE: &str = "SIWC_CHILD_STORE";
const LOCKS: &str = "SIWC_CHILD_LOCKS";
const RESULT: &str = "SIWC_CHILD_RESULT=";

/// The second process: does one operation on the shared store and prints how it ended.
#[tokio::test]
async fn child_entry() {
    let Ok(op) = std::env::var(OP) else {
        return;
    };
    let issuer_url = std::env::var(AUTH).unwrap();
    let store: Arc<dyn CredentialStore> = Arc::new(SharedFileStore::new(Path::new(
        &std::env::var(STORE).unwrap(),
    )));
    let config = providers::provider::codex::siwc::SiwcConfig::new(issuer_url)
        .with_lock_dir(std::env::var(LOCKS).unwrap());
    let account = providers::provider::codex::siwc::SiwcAccount::new(store, KEY, config).unwrap();
    let line = match op.as_str() {
        "authorize" => match account.authorize().await {
            Ok(access) => format!("ok:{}", access.bearer()),
            Err(error) => format!("err:{error:?}"),
        },
        "sign_out" => match account.sign_out().await {
            Ok(outcome) => format!("ok:{:?}", outcome.revoke),
            Err(error) => format!("err:{error:?}"),
        },
        other => panic!("unknown op {other}"),
    };
    println!("{RESULT}{line}");
}

struct Child(std::process::Child);

impl Child {
    fn start(op: &str, issuer: &Issuer, store: &Path, locks: &Path) -> Self {
        Self(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cross_process::child_entry",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(OP, op)
                .env(AUTH, issuer.url())
                .env(STORE, store)
                .env(LOCKS, locks)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("the test binary can re-run itself"),
        )
    }

    async fn result(self) -> String {
        let output = tokio::task::spawn_blocking(move || self.0.wait_with_output().unwrap())
            .await
            .unwrap();
        assert!(output.status.success(), "child failed: {output:?}");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.split_once(RESULT).map(|(_, value)| value))
            .unwrap_or_else(|| {
                panic!(
                    "no result line in {:?}",
                    String::from_utf8_lossy(&output.stdout)
                )
            })
            .to_owned()
    }
}

async fn until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs `operation` while the other process still holds the lock (its answer is delayed 1.5 s):
/// it must still be waiting after 300 ms and must not have sent a request of its own. This proves
/// the two really overlapped, instead of passing when they happen to run one after the other.
async fn while_the_child_holds_the_lock<T>(
    setup: &Setup,
    operation: impl std::future::Future<Output = T>,
) -> T {
    let requests_before = setup.issuer.refresh_count();
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut operation)
            .await
            .is_err(),
        "the operation finished while the other process held the lock"
    );
    assert_eq!(setup.issuer.refresh_count(), requests_before);
    operation.await
}

struct Setup {
    issuer: Issuer,
    store_dir: tempfile::TempDir,
    lock_dir: tempfile::TempDir,
    store: Arc<SharedFileStore>,
}

async fn setup(expires_in: i64) -> Setup {
    let issuer = Issuer::start().await;
    let store_dir = tempfile::tempdir().unwrap();
    let lock_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SharedFileStore::new(store_dir.path()));
    store
        .set(
            KEY,
            &sandbox::credential::Secret::from(record_json(
                &issuer.url(),
                ISSUED_CLIENT,
                SUBJECT,
                Some(session("access-0", "refresh-0", expires_in)),
            )),
        )
        .unwrap();
    Setup {
        issuer,
        store_dir,
        lock_dir,
        store,
    }
}

fn stored(setup: &Setup) -> CodexRecord {
    let raw = setup.store.get(KEY).unwrap();
    CodexRecord::parse(raw.as_ref().map(sandbox::credential::Secret::expose))
}

// Given: another process refreshing (single-use refresh tokens) / When: this process needs a token meanwhile / Then: it waits on the file lock, adopts the rotated token, and the server sees one refresh
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_processes_refresh_once() {
    let s = setup(60).await;
    *s.issuer.state.refresh_delay.lock().unwrap() = Duration::from_millis(1500);
    let child = Child::start(
        "authorize",
        &s.issuer,
        s.store_dir.path(),
        s.lock_dir.path(),
    );
    until("the child's refresh request", || {
        s.issuer.refresh_count() >= 1
    })
    .await;

    let mine = account_with(
        s.store.clone(),
        &s.issuer,
        KEY,
        Some(s.lock_dir.path()),
        None,
    );
    let access = while_the_child_holds_the_lock(&s, mine.authorize())
        .await
        .expect("no invalid_grant: the lock serialized the refreshes");

    assert_eq!(access.bearer(), "access-1");
    assert_eq!(child.result().await, "ok:access-1");
    assert_eq!(s.issuer.refresh_count(), 1);
    assert!(lock_path(s.lock_dir.path(), KEY).exists());
    let CodexRecord::Some(record) = stored(&s) else {
        panic!()
    };
    assert_eq!(record.tokens.unwrap().refresh_token, "refresh-1");
}

// Given: another process rotating the token / When: this process signs out meanwhile / Then: the rotated token is revoked, and the final record is signed out
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sign_out_waits_for_another_process_rotation_and_revokes_the_new_token() {
    let s = setup(60).await;
    *s.issuer.state.refresh_delay.lock().unwrap() = Duration::from_millis(1500);
    let child = Child::start(
        "authorize",
        &s.issuer,
        s.store_dir.path(),
        s.lock_dir.path(),
    );
    until("the child's refresh request", || {
        s.issuer.refresh_count() >= 1
    })
    .await;

    let mine = account_with(
        s.store.clone(),
        &s.issuer,
        KEY,
        Some(s.lock_dir.path()),
        None,
    );
    let outcome = while_the_child_holds_the_lock(&s, mine.sign_out())
        .await
        .unwrap();

    assert_eq!(outcome.revoke, RevokeStatus::Confirmed);
    assert_eq!(
        s.issuer.revoked_tokens(),
        ["refresh-1"],
        "the post-rotation token, not refresh-0"
    );
    assert_eq!(child.result().await, "ok:access-1");
    assert!(matches!(stored(&s), CodexRecord::Some(record) if record.tokens.is_none()));
}

// Given: another process signing out (slow revoke) / When: this process needs a refresh meanwhile / Then: it waits, finds the session gone, and never refreshes the revoked token
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_after_another_process_signed_out_is_not_sent() {
    let s = setup(60).await;
    *s.issuer.state.revoke_delay.lock().unwrap() = Duration::from_millis(1500);
    let child = Child::start("sign_out", &s.issuer, s.store_dir.path(), s.lock_dir.path());
    until("the child's revoke request", || {
        !s.issuer.revoked_tokens().is_empty()
    })
    .await;

    let mine = account_with(
        s.store.clone(),
        &s.issuer,
        KEY,
        Some(s.lock_dir.path()),
        None,
    );
    let error = while_the_child_holds_the_lock(&s, mine.authorize())
        .await
        .unwrap_err();

    assert_eq!(error, SiwcError::ReauthRequired(ReauthReason::SignedOut));
    assert_eq!(s.issuer.refresh_count(), 0);
    assert_eq!(child.result().await, "ok:Confirmed");
    assert_eq!(s.issuer.revoked_tokens(), ["refresh-0"]);
}

// Given: another process holding the lock past this process's wait limit / When: this process needs a refresh / Then: LockTimeout within the bound, and no request is sent
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wait_for_another_process_is_bounded() {
    let s = setup(60).await;
    *s.issuer.state.refresh_delay.lock().unwrap() = Duration::from_millis(2500);
    let child = Child::start(
        "authorize",
        &s.issuer,
        s.store_dir.path(),
        s.lock_dir.path(),
    );
    until("the child's refresh request", || {
        s.issuer.refresh_count() >= 1
    })
    .await;

    let mine = account_with(
        s.store.clone(),
        &s.issuer,
        KEY,
        Some(s.lock_dir.path()),
        Some(Duration::from_millis(300)),
    );
    let started = Instant::now();
    assert_eq!(mine.authorize().await.unwrap_err(), SiwcError::LockTimeout);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(s.issuer.refresh_count(), 1, "only the child's request");
    assert_eq!(child.result().await, "ok:access-1");
}
