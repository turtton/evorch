//! The token operations against a fake keyring and a fake Discord. Every wait is an event of the
//! test (a gate it opens), never a duration.

use std::sync::atomic::Ordering;

use super::fixtures::*;
use super::*;
use crate::discord::credential::CredentialFailure;
use crate::discord::identity::IdentityFailure;
use sandbox::Secret;

fn secret(value: &str) -> Secret {
    Secret::from(value.to_owned())
}

fn planned(fixture: &Fixture) -> (String, String) {
    crate::discord::target::planned_names(&std::fs::canonicalize(fixture.root()).unwrap())
}

// Given: a project with no binding and a token of a bot
// When: the token is stored
// Then: it is in the keyring under the account the core named, once, and the state says present
#[tokio::test]
async fn a_first_token_is_stored_under_the_account_the_core_names() {
    let fixture = Fixture::new();
    let (proof, _lease) = local_proof();
    fixture
        .editor
        .store(&fixture.root(), secret(TOKEN), &proof)
        .await
        .unwrap();
    let (_, account) = planned(&fixture);
    assert_eq!(fixture.keyring.value(&account).as_deref(), Some(TOKEN));
    assert_eq!(fixture.keyring.sets.load(Ordering::SeqCst), 1);
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Present);
    assert!(
        fixture.config_text().is_empty(),
        "storing a token saves no setting"
    );
}

// Given: a binding of one bot with a token stored
// When: a token of the same bot (rotation) and then a token of another bot arrive
// Then: the rotation replaces the value; the other bot is refused and the value stays
#[tokio::test]
async fn a_rotation_keeps_the_bot_and_another_bot_is_refused_without_a_write() {
    let keyring = FakeKeyring::with("my-bot", TOKEN);
    let identity = FakeIdentity::knowing(TOKEN, BOT);
    identity.owns("rotated-token-1111", Ok(BOT));
    identity.owns(OTHER_TOKEN, Ok(OTHER_BOT));
    let fixture = Fixture::with(keyring, identity);
    fixture.write_binding("mine", "my-bot", BOT);
    let (proof, _lease) = local_proof();
    fixture
        .editor
        .store(&fixture.root(), secret("rotated-token-1111"), &proof)
        .await
        .unwrap();
    assert_eq!(
        fixture.keyring.value("my-bot").as_deref(),
        Some("rotated-token-1111")
    );
    let refused = fixture
        .editor
        .store(&fixture.root(), secret(OTHER_TOKEN), &proof)
        .await
        .unwrap_err();
    assert_eq!(refused, EditorError::OtherBot);
    assert_eq!(
        fixture.keyring.value("my-bot").as_deref(),
        Some("rotated-token-1111")
    );
    assert_eq!(fixture.keyring.sets.load(Ordering::SeqCst), 1);
    assert!(refused.message().contains("Config file"));
}

// Given: answers of Discord that are not "a bot's ID"
// When: each is tried as the token's owner
// Then: nothing is written, and each answer is a fixed kind
#[tokio::test]
async fn a_token_discord_does_not_vouch_for_never_reaches_the_keyring() {
    for failure in [
        IdentityFailure::Rejected,
        IdentityFailure::Forbidden,
        IdentityFailure::RateLimited,
        IdentityFailure::Unreachable,
        IdentityFailure::Unexpected,
        IdentityFailure::NotABot,
        IdentityFailure::Unavailable,
    ] {
        let identity = FakeIdentity::default();
        identity.owns(TOKEN, Err(failure));
        let fixture = Fixture::with(std::sync::Arc::new(FakeKeyring::default()), identity.into());
        let (proof, _lease) = local_proof();
        let error = fixture
            .editor
            .store(&fixture.root(), secret(TOKEN), &proof)
            .await
            .unwrap_err();
        assert_eq!(error, EditorError::Identity(failure));
        assert_eq!(fixture.keyring.writes(), 0, "{failure:?}");
        assert!(!error.message().contains(TOKEN));
    }
}

// Given: values that cannot be a bot token
// When: each is stored
// Then: Discord is never asked and nothing is written
#[tokio::test]
async fn a_value_that_cannot_be_a_token_is_refused_before_discord_is_asked() {
    let fixture = Fixture::new();
    let (proof, _lease) = local_proof();
    for bad in [
        "",
        "two words",
        "Bot abc.def.ghi",
        "line\nbreak",
        &"x".repeat(300),
    ] {
        let error = fixture
            .editor
            .store(&fixture.root(), secret(bad), &proof)
            .await
            .unwrap_err();
        assert_eq!(error, EditorError::NotAToken, "{bad:?}");
    }
    assert_eq!(fixture.identity.calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.keyring.writes(), 0);
}

// Given: a keyring that cannot be opened (locked, denied, unavailable)
// When: a verified token is stored
// Then: the failure is a fixed kind and nothing is written
#[tokio::test]
async fn a_keyring_that_cannot_be_opened_stops_the_store() {
    for failure in [
        CredentialFailure::Locked,
        CredentialFailure::Denied,
        CredentialFailure::Unavailable,
    ] {
        let fixture = Fixture::new();
        *fixture.keyring.open_failure.lock().unwrap() = Some(failure);
        let (proof, _lease) = local_proof();
        let error = fixture
            .editor
            .store(&fixture.root(), secret(TOKEN), &proof)
            .await
            .unwrap_err();
        assert_eq!(error, EditorError::Keyring(failure));
        assert_eq!(fixture.keyring.writes(), 0);
    }
}

// Given: another binding that names the same keyring account
// When: a token is stored and removed for this project
// Then: both are refused and the entry is untouched
#[tokio::test]
async fn an_account_another_binding_uses_is_neither_written_nor_removed() {
    let keyring = FakeKeyring::with("shared", TOKEN);
    let fixture = Fixture::with(keyring, FakeIdentity::knowing(TOKEN, BOT));
    let other = tempfile::tempdir().unwrap();
    std::fs::write(
        fixture.config_file(),
        format!(
            "{}{}",
            binding_text(&fixture.root(), "mine", "shared", BOT, "thread-1", "200"),
            binding_text(other.path(), "theirs", "shared", BOT, "thread-2", "201")
        ),
    )
    .unwrap();
    let (proof, _lease) = local_proof();
    assert_eq!(
        fixture
            .editor
            .store(&fixture.root(), secret(TOKEN), &proof)
            .await
            .unwrap_err(),
        EditorError::AccountShared
    );
    assert_eq!(
        fixture
            .editor
            .remove(&fixture.root(), "shared", &proof)
            .await
            .unwrap_err(),
        EditorError::AccountShared
    );
    assert_eq!(fixture.keyring.writes(), 0);
    assert_eq!(fixture.identity.calls.load(Ordering::SeqCst), 0);
}

// Given: a connection that is revoked, then one revoked while Discord is being asked
// When: a token is stored
// Then: both end as "not live" and the keyring is not written
#[tokio::test]
async fn a_connection_that_lapses_never_reaches_the_keyring() {
    let fixture = Fixture::new();
    let (proof, lease) = local_proof();
    lease.revoke();
    assert_eq!(
        fixture
            .editor
            .store(&fixture.root(), secret(TOKEN), &proof)
            .await
            .unwrap_err(),
        EditorError::NotLive
    );
    assert_eq!(fixture.identity.calls.load(Ordering::SeqCst), 0);

    fixture.identity.gate();
    let (proof, lease) = local_proof();
    let editor = fixture.editor.clone();
    let root = fixture.root();
    let store = tokio::spawn(async move { editor.store(&root, secret(TOKEN), &proof).await });
    fixture.identity.entered.notified().await;
    lease.revoke();
    fixture.identity.release.notify_one();
    assert_eq!(store.await.unwrap().unwrap_err(), EditorError::NotLive);
    assert_eq!(fixture.keyring.writes(), 0);
}

// Given: the binding's file changes while Discord is being asked
// When: the answer arrives
// Then: the store ends as stale and writes nothing
#[tokio::test]
async fn a_target_that_moves_while_discord_is_asked_stops_the_store() {
    let fixture = Fixture::new();
    fixture.identity.gate();
    let (proof, _lease) = local_proof();
    let editor = fixture.editor.clone();
    let root = fixture.root();
    let store = tokio::spawn(async move { editor.store(&root, secret(TOKEN), &proof).await });
    fixture.identity.entered.notified().await;
    fixture.write_binding("mine", "my-bot", BOT);
    fixture.identity.release.notify_one();
    assert_eq!(store.await.unwrap().unwrap_err(), EditorError::Stale);
    assert_eq!(fixture.keyring.writes(), 0);
}

// Given: a stored token
// When: a removal names the wrong account, and then the right one
// Then: the wrong one is stale and deletes nothing; the right one deletes once
#[tokio::test]
async fn a_removal_deletes_only_the_account_the_confirmation_named() {
    let fixture = Fixture::with(
        FakeKeyring::with("my-bot", TOKEN),
        FakeIdentity::knowing(TOKEN, BOT),
    );
    fixture.write_binding("mine", "my-bot", BOT);
    let (proof, _lease) = local_proof();
    assert_eq!(
        fixture
            .editor
            .remove(&fixture.root(), "another-account", &proof)
            .await
            .unwrap_err(),
        EditorError::Stale
    );
    assert_eq!(fixture.keyring.deletes.load(Ordering::SeqCst), 0);
    fixture
        .editor
        .remove(&fixture.root(), "my-bot", &proof)
        .await
        .unwrap();
    assert_eq!(fixture.keyring.deletes.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.keyring.value("my-bot"), None);
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Missing);
}

// Given: nothing asked the keyring
// When: the state is read, and then a refresh finds a token, nothing, and a locked keyring
// Then: the read never touches the keyring and says unchecked; the refresh says what it found
#[tokio::test]
async fn the_state_never_reads_the_keyring_and_a_refresh_says_what_it_found() {
    let fixture = Fixture::new();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Unchecked);
    assert_eq!(fixture.keyring.gets.load(Ordering::SeqCst), 0);

    fixture.editor.refresh(&fixture.root()).await.unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Missing);
    let (_, account) = planned(&fixture);
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(account, TOKEN.into());
    fixture.editor.refresh(&fixture.root()).await.unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Present);
    *fixture.keyring.open_failure.lock().unwrap() = Some(CredentialFailure::Locked);
    fixture.editor.refresh(&fixture.root()).await.unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Locked);
    assert_eq!(fixture.keyring.writes(), 0);
}

// Given: a state remembered for one account
// When: the binding's account is changed in the file
// Then: the remembered state does not carry over to the new account
#[tokio::test]
async fn a_remembered_state_does_not_follow_a_changed_account() {
    let fixture = Fixture::with(
        FakeKeyring::with("my-bot", TOKEN),
        FakeIdentity::knowing(TOKEN, BOT),
    );
    fixture.write_binding("mine", "my-bot", BOT);
    fixture.editor.refresh(&fixture.root()).await.unwrap();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Present);
    fixture.write_binding("mine", "new-account", BOT);
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Unchecked);
}

// Given: a token stored under the account of a project without a binding
// When: the bot is resolved for a first save, with a good, a missing and a malformed token
// Then: the owner's ID comes from Discord; a missing or malformed value is a fixed keyring kind
#[tokio::test]
async fn the_bot_of_a_first_save_is_the_owner_of_the_stored_token() {
    let fixture = Fixture::new();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(
        fixture.editor.resolve_bot(&target).await.unwrap_err(),
        EditorError::Keyring(CredentialFailure::Missing)
    );
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(target.account.clone(), "two words".into());
    assert_eq!(
        fixture.editor.resolve_bot(&target).await.unwrap_err(),
        EditorError::Keyring(CredentialFailure::Malformed)
    );
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(target.account.clone(), TOKEN.into());
    assert_eq!(
        fixture.editor.resolve_bot(&target).await.unwrap().as_str(),
        BOT
    );
    assert_eq!(fixture.keyring.writes(), 0);
}
