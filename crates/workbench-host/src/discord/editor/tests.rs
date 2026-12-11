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

/// The account the form would show for the project at `root` now.
fn account_of(editor: &DiscordEditor, root: &std::path::Path) -> String {
    editor.target(root).unwrap().account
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
        .store(
            &fixture.root(),
            secret(TOKEN),
            &account_of(&fixture.editor, &fixture.root()),
            &[],
            &proof,
        )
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
        .store(
            &fixture.root(),
            secret("rotated-token-1111"),
            &account_of(&fixture.editor, &fixture.root()),
            &[],
            &proof,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture.keyring.value("my-bot").as_deref(),
        Some("rotated-token-1111")
    );
    let refused = fixture
        .editor
        .store(
            &fixture.root(),
            secret(OTHER_TOKEN),
            &account_of(&fixture.editor, &fixture.root()),
            &[],
            &proof,
        )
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
            .store(
                &fixture.root(),
                secret(TOKEN),
                &account_of(&fixture.editor, &fixture.root()),
                &[],
                &proof,
            )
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
            .store(
                &fixture.root(),
                secret(bad),
                &account_of(&fixture.editor, &fixture.root()),
                &[],
                &proof,
            )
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
            .store(
                &fixture.root(),
                secret(TOKEN),
                &account_of(&fixture.editor, &fixture.root()),
                &[],
                &proof,
            )
            .await
            .unwrap_err();
        assert_eq!(error, EditorError::Keyring(failure));
        assert_eq!(fixture.keyring.writes(), 0);
    }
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
            .store(
                &fixture.root(),
                secret(TOKEN),
                &account_of(&fixture.editor, &fixture.root()),
                &[],
                &proof
            )
            .await
            .unwrap_err(),
        EditorError::NotLive
    );
    assert_eq!(fixture.identity.calls.load(Ordering::SeqCst), 0);

    fixture.identity.gate();
    let (proof, lease) = local_proof();
    let editor = fixture.editor.clone();
    let root = fixture.root();
    let account = account_of(&editor, &root);
    let store = tokio::spawn(async move {
        editor
            .store(&root, secret(TOKEN), &account, &[], &proof)
            .await
    });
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
    let account = account_of(&editor, &root);
    let store = tokio::spawn(async move {
        editor
            .store(&root, secret(TOKEN), &account, &[], &proof)
            .await
    });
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
            .remove(&fixture.root(), "another-account", &[], &proof)
            .await
            .unwrap_err(),
        EditorError::Stale
    );
    assert_eq!(fixture.keyring.deletes.load(Ordering::SeqCst), 0);
    fixture
        .editor
        .remove(&fixture.root(), "my-bot", &[], &proof)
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
    let (proof, _lease) = local_proof();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Unchecked);
    assert_eq!(fixture.keyring.gets.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.keyring.opens.load(Ordering::SeqCst), 0);

    fixture
        .editor
        .refresh(&fixture.root(), &proof)
        .await
        .unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Missing);
    fixture
        .editor
        .store(
            &fixture.root(),
            secret(TOKEN),
            &account_of(&fixture.editor, &fixture.root()),
            &[],
            &proof,
        )
        .await
        .unwrap();
    fixture
        .editor
        .refresh(&fixture.root(), &proof)
        .await
        .unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Present);
    *fixture.keyring.open_failure.lock().unwrap() = Some(CredentialFailure::Locked);
    fixture
        .editor
        .refresh(&fixture.root(), &proof)
        .await
        .unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Locked);
    assert_eq!(fixture.keyring.writes(), 1, "only the store wrote");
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
    let (proof, _lease) = local_proof();
    fixture
        .editor
        .refresh(&fixture.root(), &proof)
        .await
        .unwrap();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Present);
    fixture.write_binding("mine", "new-account", BOT);
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Unchecked);
}

// Given: a token this core stored for a project that has no binding yet
// When: the bot is resolved for a first save, with the value then missing, malformed and good
// Then: the owner's ID comes from Discord; a missing or malformed value is a fixed keyring kind
#[tokio::test]
async fn the_bot_of_a_first_save_is_the_owner_of_the_stored_token() {
    let fixture = Fixture::new();
    let (proof, _lease) = local_proof();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(
        fixture
            .editor
            .resolve_bot(&target, &proof)
            .await
            .unwrap_err(),
        EditorError::Keyring(CredentialFailure::Missing)
    );
    fixture
        .editor
        .store(
            &fixture.root(),
            secret(TOKEN),
            &account_of(&fixture.editor, &fixture.root()),
            &[],
            &proof,
        )
        .await
        .unwrap();
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(target.account.clone(), "two words".into());
    assert_eq!(
        fixture
            .editor
            .resolve_bot(&target, &proof)
            .await
            .unwrap_err(),
        EditorError::Keyring(CredentialFailure::Malformed)
    );
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(target.account.clone(), TOKEN.into());
    assert_eq!(
        fixture
            .editor
            .resolve_bot(&target, &proof)
            .await
            .unwrap()
            .as_str(),
        BOT
    );
    assert_eq!(fixture.keyring.writes(), 1, "only the store wrote");
}

/// A project without a binding whose automatic account already holds a value somebody put there
/// (another tool, an earlier run). It is not known and not shown, and it is the person's to replace.
fn with_an_old_value() -> Fixture {
    let fixture = Fixture::new();
    let (_, account) = planned(&fixture);
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(account, OLD_VALUE.into());
    fixture
}

const OLD_VALUE: &str = "old-value-from-somewhere-else";

// Given: an old value under the account the core names, whatever its origin
// When: a new token (Discord vouches for it) is stored
// Then: it replaces the old value; the old value is not read and never goes to Discord
#[tokio::test]
async fn a_store_replaces_an_old_value_without_reading_it() {
    let fixture = with_an_old_value();
    let (proof, _lease) = local_proof();
    let (_, account) = planned(&fixture);
    fixture
        .editor
        .store(
            &fixture.root(),
            secret(TOKEN),
            &account_of(&fixture.editor, &fixture.root()),
            &[],
            &proof,
        )
        .await
        .unwrap();
    assert_eq!(fixture.keyring.value(&account).as_deref(), Some(TOKEN));
    assert_eq!(fixture.keyring.gets.load(Ordering::SeqCst), 0, "not read");
    assert_eq!(*fixture.identity.seen.lock().unwrap(), [TOKEN]);
}

// Given: an old value under the account the core names
// When: the person removes it (the form asked first)
// Then: it is deleted, without being read or sent anywhere
#[tokio::test]
async fn a_removal_deletes_an_old_value_without_reading_it() {
    let fixture = with_an_old_value();
    let (proof, _lease) = local_proof();
    let (_, account) = planned(&fixture);
    fixture
        .editor
        .remove(&fixture.root(), &account, &[], &proof)
        .await
        .unwrap();
    assert_eq!(fixture.keyring.value(&account), None);
    assert_eq!(fixture.keyring.gets.load(Ordering::SeqCst), 0, "not read");
    assert!(fixture.identity.seen.lock().unwrap().is_empty());
}

// Given: a value under the account (any origin)
// When: the keyring is checked, and the bot of a first save is resolved
// Then: the check reads and drops it, changes nothing and sends nothing; a first save names the
//       bot of what is stored (that is the token the person stored for it)
#[tokio::test]
async fn a_check_only_looks_and_a_first_save_uses_what_is_stored() {
    let fixture = Fixture::new();
    let (proof, _lease) = local_proof();
    let (_, account) = planned(&fixture);
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(account, TOKEN.into());
    fixture
        .editor
        .refresh(&fixture.root(), &proof)
        .await
        .unwrap();
    assert_eq!(fixture.keyring.writes(), 0);
    assert!(fixture.identity.seen.lock().unwrap().is_empty());
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Present);
    let bot = fixture.editor.resolve_bot(&target, &proof).await.unwrap();
    assert_eq!(bot.to_string(), BOT);
    assert_eq!(*fixture.identity.seen.lock().unwrap(), [TOKEN]);
}

// Given: a value replaced, then removed, then checked
// When: the old value is gone (also when it is removed outside evorch)
// Then: the check says missing and a store works again, with nothing remembered about the old one
#[tokio::test]
async fn a_value_removed_outside_evorch_is_just_missing() {
    let fixture = with_an_old_value();
    let (proof, _lease) = local_proof();
    let (_, account) = planned(&fixture);
    fixture.keyring.entries.lock().unwrap().remove(&account);
    fixture
        .editor
        .refresh(&fixture.root(), &proof)
        .await
        .unwrap();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(fixture.editor.state(&target), DiscordTokenState::Missing);
    fixture
        .editor
        .store(
            &fixture.root(),
            secret(TOKEN),
            &account_of(&fixture.editor, &fixture.root()),
            &[],
            &proof,
        )
        .await
        .unwrap();
    assert_eq!(fixture.keyring.value(&account).as_deref(), Some(TOKEN));
}

// Given: the first save's token is read, and the account becomes shared (another binding names it)
//        while the keyring answers
// When: the bot of the first save is resolved
// Then: it ends stale before Discord is asked
#[tokio::test]
async fn an_account_that_becomes_shared_while_the_keyring_answers_never_reaches_discord() {
    let fixture = Fixture::new();
    let (proof, _lease) = local_proof();
    let (_, account) = planned(&fixture);
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(account.clone(), TOKEN.into());
    let target = fixture.editor.target(&fixture.root()).unwrap();
    let (entered, release) = fixture.keyring.hold_next_get();
    let editor = fixture.editor.clone();
    let operation = tokio::spawn({
        let proof = proof.clone();
        async move { editor.resolve_bot(&target, &proof).await }
    });
    tokio::task::spawn_blocking(move || entered.recv().unwrap())
        .await
        .unwrap();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(
        fixture.config_file(),
        binding_text(other.path(), "theirs", &account, BOT, "thread-2", "201"),
    )
    .unwrap();
    release.send(()).unwrap();
    assert_eq!(operation.await.unwrap().unwrap_err(), EditorError::Stale);
    assert!(fixture.identity.seen.lock().unwrap().is_empty());
}

// Given: a value that is replaced with the person's confirmation of a shared account
// When: the same operations are tried with no list, a wrong list and the right list (any order)
// Then: only the right list changes the keyring, and a binding that goes away from the list makes
//       the old confirmation stale
#[tokio::test]
async fn a_shared_account_changes_only_with_the_list_that_was_confirmed() {
    let keyring = FakeKeyring::with("shared", OLD_VALUE);
    let fixture = Fixture::with(keyring, FakeIdentity::knowing(TOKEN, BOT));
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(
        fixture.config_file(),
        format!(
            "{}{}{}",
            binding_text(&fixture.root(), "mine", "shared", BOT, "thread-1", "200"),
            binding_text(a.path(), "alpha", "shared", BOT, "thread-2", "201"),
            binding_text(b.path(), "beta", "shared", BOT, "thread-3", "202"),
        ),
    )
    .unwrap();
    let (proof, _lease) = local_proof();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(target.shared_with, ["binding alpha", "binding beta"]);
    let root = fixture.root();
    for wrong in [vec![], vec!["binding alpha".to_owned()]] {
        assert_eq!(
            fixture
                .editor
                .store(
                    &root,
                    secret(TOKEN),
                    &account_of(&fixture.editor, &root),
                    &wrong,
                    &proof
                )
                .await,
            Err(EditorError::SharedNotConfirmed)
        );
        assert_eq!(
            fixture.editor.remove(&root, "shared", &wrong, &proof).await,
            Err(EditorError::SharedNotConfirmed)
        );
    }
    assert_eq!(fixture.keyring.writes(), 0);
    assert!(fixture.identity.seen.lock().unwrap().is_empty());
    let both = vec!["binding beta".to_owned(), "binding alpha".to_owned()];
    fixture
        .editor
        .store(
            &root,
            secret(TOKEN),
            &account_of(&fixture.editor, &root),
            &both,
            &proof,
        )
        .await
        .unwrap();
    assert_eq!(fixture.keyring.value("shared").as_deref(), Some(TOKEN));
    fixture
        .editor
        .remove(&root, "shared", &both, &proof)
        .await
        .unwrap();
    assert_eq!(fixture.keyring.value("shared"), None);

    // Nobody else uses it any more: a confirmation of the old list is stale, none is needed.
    std::fs::write(
        fixture.config_file(),
        binding_text(&fixture.root(), "mine", "shared", BOT, "thread-1", "200"),
    )
    .unwrap();
    assert_eq!(
        fixture
            .editor
            .store(
                &root,
                secret(TOKEN),
                &account_of(&fixture.editor, &root),
                &both,
                &proof
            )
            .await,
        Err(EditorError::SharedNotConfirmed)
    );
    fixture
        .editor
        .store(
            &root,
            secret(TOKEN),
            &account_of(&fixture.editor, &root),
            &[],
            &proof,
        )
        .await
        .unwrap();
}

// Given: a provider that uses the account of the project's binding
// When: the target is read
// Then: it is listed as a provider
#[tokio::test]
async fn a_provider_using_the_account_is_listed_by_name() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.config_file(),
        format!(
            "{}[providers.openai]\ntype = \"openai-codex\"\napi_protocol = \"openai-codex-responses\"\nbase_url = \"https://chatgpt.com/backend-api/codex\"\ncredential = {{ type = \"keyring\", service = \"evorch\", account = \"my-bot\" }}\n",
            binding_text(&fixture.root(), "mine", "my-bot", BOT, "thread-1", "200"),
        ),
    )
    .unwrap();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(target.shared_with, ["provider openai"]);
}

// Given: a connection that is revoked before anything starts
// When: each token operation and the resolution of a bot are tried
// Then: the keyring is not opened or read, Discord is not asked, and nothing is written
#[tokio::test]
async fn a_revoked_connection_starts_nothing_in_any_path() {
    let fixture = Fixture::new();
    let (proof, lease) = local_proof();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    lease.revoke();
    let root = fixture.root();
    assert_eq!(
        fixture
            .editor
            .store(
                &root,
                secret(TOKEN),
                &account_of(&fixture.editor, &root),
                &[],
                &proof
            )
            .await,
        Err(EditorError::NotLive)
    );
    assert_eq!(
        fixture
            .editor
            .remove(&root, &target.account, &[], &proof)
            .await,
        Err(EditorError::NotLive)
    );
    assert_eq!(
        fixture.editor.refresh(&root, &proof).await,
        Err(EditorError::NotLive)
    );
    assert_eq!(
        fixture
            .editor
            .resolve_bot(&target, &proof)
            .await
            .unwrap_err(),
        EditorError::NotLive
    );
    assert_eq!(fixture.keyring.opens.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.keyring.gets.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.identity.calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.keyring.writes(), 0);
}

// Given: a connection that is revoked while the keyring is being read for the last time
// When: a store, a removal, a refresh and a first save's resolution are in that read
// Then: the old value stays and nothing is written, deleted or sent to Discord
#[tokio::test]
async fn a_connection_revoked_during_the_final_read_leaves_the_old_value() {
    for path in ["store", "remove", "refresh", "resolve"] {
        let fixture = Fixture::new();
        let (proof, _lease) = local_proof();
        let (_, account) = planned(&fixture);
        fixture
            .editor
            .store(
                &fixture.root(),
                secret(TOKEN),
                &account_of(&fixture.editor, &fixture.root()),
                &[],
                &proof,
            )
            .await
            .unwrap();
        let sets_before = fixture.keyring.sets.load(Ordering::SeqCst);
        let asked_before = fixture.identity.calls.load(Ordering::SeqCst);
        let reads = matches!(path, "refresh" | "resolve");
        let (entered, release) = fixture.keyring.hold_next_get();
        if !reads {
            fixture.keyring.hold_next_get_cancel();
            fixture.keyring.hold_open.store(true, Ordering::SeqCst);
        }
        let (proof, lease) = local_proof();
        let editor = fixture.editor.clone();
        let root = fixture.root();
        let target = editor.target(&root).unwrap();
        let operation = tokio::spawn(async move {
            match path {
                "store" => {
                    editor
                        .store(&root, secret(TOKEN), &target.account, &[], &proof)
                        .await
                }
                "remove" => editor.remove(&root, &target.account, &[], &proof).await,
                "refresh" => editor.refresh(&root, &proof).await,
                _ => editor.resolve_bot(&target, &proof).await.map(|_| ()),
            }
        });
        if reads {
            tokio::task::spawn_blocking(move || entered.recv().unwrap())
                .await
                .unwrap();
            lease.revoke();
            release.send(()).unwrap();
        } else {
            fixture.keyring.open_entered.notified().await;
            lease.revoke();
            fixture.keyring.open_release.notify_one();
        }
        assert_eq!(
            operation.await.unwrap(),
            Err(EditorError::NotLive),
            "{path}"
        );
        assert_eq!(fixture.keyring.value(&account).as_deref(), Some(TOKEN));
        assert_eq!(
            fixture.keyring.sets.load(Ordering::SeqCst),
            sets_before,
            "{path}"
        );
        assert_eq!(fixture.keyring.deletes.load(Ordering::SeqCst), 0, "{path}");
        let asked = if path == "store" { 1 } else { 0 };
        assert_eq!(
            fixture.identity.calls.load(Ordering::SeqCst),
            asked_before + asked,
            "{path}: the stored value is not sent after the connection went"
        );
    }
}

// Given: a confirmation that named an account and the other users of it
// When: the project's account changes to another that has the very same other users, and the
//       store quotes the old account (with the old, equal list)
// Then: it is stale: nothing is written and Discord is not asked about the token
#[tokio::test]
async fn a_confirmation_of_another_account_with_the_same_users_is_stale() {
    let fixture = Fixture::with(
        FakeKeyring::with("acct-a", OLD_VALUE),
        FakeIdentity::knowing(TOKEN, BOT),
    );
    let other = tempfile::tempdir().unwrap();
    let write = |account: &str| {
        std::fs::write(
            fixture.config_file(),
            format!(
                "{}{}",
                binding_text(&fixture.root(), "mine", account, BOT, "thread-1", "200"),
                binding_text(other.path(), "other", account, BOT, "thread-2", "201"),
            ),
        )
        .unwrap();
    };
    write("acct-a");
    let (proof, _lease) = local_proof();
    let root = fixture.root();
    let users = vec!["binding other".to_owned()];
    write("acct-b");
    assert_eq!(
        fixture
            .editor
            .store(&root, secret(TOKEN), "acct-a", &users, &proof)
            .await,
        Err(EditorError::Stale)
    );
    assert_eq!(
        fixture.editor.remove(&root, "acct-a", &users, &proof).await,
        Err(EditorError::Stale)
    );
    assert_eq!(fixture.keyring.writes(), 0);
    assert!(fixture.identity.seen.lock().unwrap().is_empty());
    fixture
        .editor
        .store(&root, secret(TOKEN), "acct-b", &users, &proof)
        .await
        .unwrap();
    assert_eq!(fixture.keyring.value("acct-b").as_deref(), Some(TOKEN));
}

// Given: a provider that already refers to the account a new binding would get, with its own key
//        in that slot, and no Store
// When: the bot of a first save is resolved
// Then: the provider's key is neither read nor sent to Discord, and the refusal names the cause
#[tokio::test]
async fn a_providers_key_is_never_sent_to_discord_to_name_a_bot() {
    let fixture = Fixture::new();
    let (_, account) = planned(&fixture);
    std::fs::write(
        fixture.config_file(),
        format!(
            "[providers.openai]\ntype = \"openai-codex\"\napi_protocol = \"openai-codex-responses\"\nbase_url = \"https://chatgpt.com/backend-api/codex\"\ncredential = {{ type = \"keyring\", service = \"evorch\", account = \"{account}\" }}\n"
        ),
    )
    .unwrap();
    fixture
        .keyring
        .entries
        .lock()
        .unwrap()
        .insert(account, TOKEN.into());
    let (proof, _lease) = local_proof();
    let target = fixture.editor.target(&fixture.root()).unwrap();
    assert_eq!(target.shared_with, ["provider openai"]);
    let error = fixture
        .editor
        .resolve_bot(&target, &proof)
        .await
        .unwrap_err();
    assert_eq!(error, EditorError::ProviderAccount);
    assert!(
        error
            .message()
            .contains("provider uses this keyring account")
    );
    assert_eq!(fixture.keyring.opens.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.keyring.gets.load(Ordering::SeqCst), 0);
    assert!(fixture.identity.seen.lock().unwrap().is_empty());
}

const RESERVED: &str = "evorch-management-00000000000000000000000000000001";

// Given: a binding whose keyring account is one a Management key is stored under, with a value in
//        that slot that Discord would vouch for
// When: the project's token is stored, removed, checked, or the target is read
// Then: every one is refused before the keyring is opened, read or written and before Discord is
//       asked, and the slot is as it was
#[tokio::test]
async fn a_management_key_account_is_never_a_discord_token_account() {
    let keyring = FakeKeyring::with(RESERVED, TOKEN);
    let fixture = Fixture::with(keyring, FakeIdentity::knowing(TOKEN, BOT));
    fixture.write_binding("p", RESERVED, BOT);
    let (proof, _lease) = local_proof();
    let root = fixture.root();

    assert_eq!(
        fixture.editor.target(&root).unwrap_err(),
        EditorError::ReservedAccount
    );
    let stored = fixture
        .editor
        .store(&root, secret(OTHER_TOKEN), RESERVED, &[], &proof)
        .await;
    assert_eq!(stored, Err(EditorError::ReservedAccount));
    let removed = fixture.editor.remove(&root, RESERVED, &[], &proof).await;
    assert_eq!(removed, Err(EditorError::ReservedAccount));
    let refreshed = fixture.editor.refresh(&root, &proof).await;
    assert_eq!(refreshed, Err(EditorError::ReservedAccount));

    assert_eq!(fixture.counts(), (0, 0, 0, 0));
    assert!(fixture.identity.seen.lock().unwrap().is_empty());
    assert_eq!(fixture.keyring.value(RESERVED).as_deref(), Some(TOKEN));
    assert!(EditorError::ReservedAccount.message().contains("reserved"));
}

// Given: the same binding pointed at an ordinary account
// When: its token is stored and checked
// Then: both work as before, so only the reserved accounts are refused
#[tokio::test]
async fn an_ordinary_discord_account_is_unaffected_by_the_reserved_ones() {
    let fixture = Fixture::new();
    fixture.write_binding("p", "evorch-discord", BOT);
    let (proof, _lease) = local_proof();
    fixture
        .editor
        .store(
            &fixture.root(),
            secret(TOKEN),
            "evorch-discord",
            &[],
            &proof,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture.keyring.value("evorch-discord").as_deref(),
        Some(TOKEN)
    );
    fixture
        .editor
        .refresh(&fixture.root(), &proof)
        .await
        .unwrap();
}
