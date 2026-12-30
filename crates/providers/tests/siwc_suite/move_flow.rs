//! `SiwcAccount::move_into`: what a save does with a sign-in held for it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use providers::provider::codex::siwc::{MoveError, ReauthReason, SiwcAccount, SiwcError};
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};
use serde_json::json;

use super::support::{Issuer, MemStore, account, account_with, record_json, session};

const SOURCE: &str = super::support::KEY;
const TARGET: &str = "codex-target";

/// What the target store does when it is asked.
#[derive(Default)]
struct Target {
    entry: Mutex<Option<String>>,
    fail_get: AtomicBool,
    /// `set` reports an error; `write_anyway` says whether the value is stored first.
    fail_set: AtomicBool,
    write_anyway: AtomicBool,
}

impl Target {
    fn value(&self) -> Option<String> {
        self.entry.lock().unwrap().clone()
    }
}

fn broken() -> CredentialError {
    CredentialError::Io {
        detail: "broken".into(),
    }
}

impl CredentialStore for Target {
    fn get(&self, _: &str) -> Result<Option<Secret>, CredentialError> {
        if self.fail_get.load(Ordering::SeqCst) {
            return Err(broken());
        }
        Ok(self.value().map(Secret::from))
    }

    fn set(&self, _: &str, value: &Secret) -> Result<(), CredentialError> {
        let failing = self.fail_set.load(Ordering::SeqCst);
        if !failing || self.write_anyway.load(Ordering::SeqCst) {
            *self.entry.lock().unwrap() = Some(value.expose().to_owned());
        }
        if failing { Err(broken()) } else { Ok(()) }
    }

    fn delete(&self, _: &str) -> Result<(), CredentialError> {
        *self.entry.lock().unwrap() = None;
        Ok(())
    }
}

/// A source holding a session that expires in `expires_in` seconds.
fn source(issuer: &Issuer, expires_in: i64) -> (Arc<MemStore>, SiwcAccount, String) {
    let raw = record_json(
        &issuer.url(),
        "issued-client",
        "user-1",
        Some(session("access-0", "refresh-0", expires_in)),
    );
    let store = MemStore::with(SOURCE, &raw);
    let held = account(store.clone(), issuer);
    (store, held, raw)
}

fn target(store: &Arc<Target>, issuer: &Issuer) -> SiwcAccount {
    account_with(store.clone(), issuer, TARGET, None, None)
}

fn reauth(reason: ReauthReason) -> MoveError {
    MoveError::NotWritten(SiwcError::ReauthRequired(reason))
}

// Given: a session and an empty target / When: moved / Then: the stored text is the target's as
// it was, the source holds nothing and nothing was asked of the issuer
#[tokio::test]
async fn a_session_moves_to_an_empty_target() {
    let issuer = Issuer::start().await;
    let (from, held, raw) = source(&issuer, 3600);
    let to = Arc::new(Target::default());

    assert_eq!(held.move_into(&target(&to, &issuer)).await, Ok(()));

    assert_eq!(to.value().as_deref(), Some(raw.as_str()));
    assert_eq!(from.raw(SOURCE), None);
    assert_eq!(issuer.total_requests().await, 0);
}

// Given: a target that holds a value, or one that cannot be read / When: moved / Then: nothing
// was written by the move and the source stays
#[tokio::test]
async fn a_target_that_is_taken_or_unreadable_is_not_written() {
    let issuer = Issuer::start().await;
    let (from, held, raw) = source(&issuer, 3600);
    let to = Arc::new(Target::default());
    *to.entry.lock().unwrap() = Some("someone else's".into());

    assert_eq!(
        held.move_into(&target(&to, &issuer)).await,
        Err(MoveError::NotWritten(SiwcError::Superseded))
    );
    assert_eq!(to.value().as_deref(), Some("someone else's"));
    assert_eq!(from.raw(SOURCE).as_deref(), Some(raw.as_str()));

    // A target known to be empty, which fails to be read: still nothing written.
    let unreadable = Arc::new(Target::default());
    unreadable.fail_get.store(true, Ordering::SeqCst);
    assert_eq!(
        held.move_into(&target(&unreadable, &issuer)).await,
        Err(MoveError::NotWritten(SiwcError::StoreUnavailable))
    );
    assert_eq!(unreadable.value(), None);
    assert_eq!(from.raw(SOURCE).as_deref(), Some(raw.as_str()));
}

// Given: a source that cannot serve requests (nothing stored, the plan scope lost in a refresh,
// the refresh token rejected) / When: moved / Then: nothing is written and why is told
#[tokio::test]
async fn a_source_that_cannot_serve_is_not_moved() {
    let issuer = Issuer::start().await;
    let to = Arc::new(Target::default());

    let empty = account(MemStore::empty(), &issuer);
    assert_eq!(
        empty.move_into(&target(&to, &issuer)).await,
        Err(reauth(ReauthReason::Missing))
    );

    let (_from, held, _) = source(&issuer, 100);
    *issuer.state.refresh_scope.lock().unwrap() = Some("openid".into());
    assert!(held.authorize().await.is_err());
    assert_eq!(
        held.move_into(&target(&to, &issuer)).await,
        Err(reauth(ReauthReason::PlanScopeMissing))
    );

    let (_from, held, _) = source(&issuer, 100);
    *issuer.state.refresh_failure.lock().unwrap() = Some((400, json!({"error": "invalid_grant"})));
    assert!(held.authorize().await.is_err());
    assert_eq!(
        held.move_into(&target(&to, &issuer)).await,
        Err(reauth(ReauthReason::SignedOut))
    );
    assert_eq!(to.value(), None);
}

// Given: a target whose write reports an error, having written or not / When: moved / Then: the
// outcome is unconfirmed and the source is gone either way, so another holder of the source
// store can neither refresh the session nor change what the target holds
#[tokio::test]
async fn an_unconfirmed_write_still_ends_the_source() {
    for write_anyway in [true, false] {
        let issuer = Issuer::start().await;
        // Near its end: a holder that still found it would refresh it.
        let (from, held, raw) = source(&issuer, 100);
        let other_holder = account(from.clone(), &issuer);
        let to = Arc::new(Target::default());
        to.fail_set.store(true, Ordering::SeqCst);
        to.write_anyway.store(write_anyway, Ordering::SeqCst);

        assert_eq!(
            held.move_into(&target(&to, &issuer)).await,
            Err(MoveError::Unconfirmed)
        );

        assert_eq!(from.raw(SOURCE), None, "write_anyway={write_anyway}");
        assert_eq!(
            other_holder.authorize().await.unwrap_err(),
            SiwcError::ReauthRequired(ReauthReason::Missing)
        );
        assert_eq!(issuer.refresh_count(), 0);
        assert_eq!(to.value(), write_anyway.then_some(raw));
    }
}

// Given: a refresh of the source under way / When: moved meanwhile / Then: the move waits for it
// and takes the rotated token
#[tokio::test]
async fn a_move_takes_what_a_running_refresh_leaves() {
    let issuer = Issuer::start().await;
    let (from, held, _) = source(&issuer, 100);
    let held = Arc::new(held);
    *issuer.state.refresh_delay.lock().unwrap() = std::time::Duration::from_millis(200);
    let refreshing = {
        let held = held.clone();
        tokio::spawn(async move { held.authorize().await })
    };
    // The refresh holds the key's lock while its request is at the issuer.
    issuer.state.refresh_arrived.notified().await;
    let to = Arc::new(Target::default());

    assert_eq!(held.move_into(&target(&to, &issuer)).await, Ok(()));

    refreshing.await.unwrap().unwrap();
    assert!(to.value().unwrap().contains("refresh-1"));
    assert_eq!(from.raw(SOURCE), None);
}
