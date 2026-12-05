use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use providers::ProviderError;
use providers::provider::claude::{ClaudeTokenBundle, ClaudeTokenStore};
use routing::factory::{CredentialStoreClaudeTokenStore, forget_claude_credential_cache};
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};

#[derive(Default)]
struct Keyring {
    value: Mutex<Option<Secret>>,
    session_lost: AtomicBool,
    locked: AtomicBool,
}

impl CredentialStore for Keyring {
    fn get(&self, _key: &str) -> Result<Option<Secret>, CredentialError> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(CredentialError::KeychainLocked);
        }
        if self.session_lost.load(Ordering::SeqCst) {
            return Err(CredentialError::KeychainSessionUnavailable {
                detail: "SENTINEL-backend-detail".into(),
            });
        }
        Ok(self.value.lock().unwrap().clone())
    }
    fn set(&self, _key: &str, value: &Secret) -> Result<(), CredentialError> {
        *self.value.lock().unwrap() = Some(value.clone());
        Ok(())
    }
    fn delete(&self, _key: &str) -> Result<(), CredentialError> {
        *self.value.lock().unwrap() = None;
        Ok(())
    }
}

fn bundle(access: &str) -> ClaudeTokenBundle {
    ClaudeTokenBundle {
        access_token: access.into(),
        refresh_token: "refresh".into(),
        expires_at: u64::MAX,
        account_id: None,
        email: None,
        org_id: None,
        org_name: None,
    }
}

fn adapter() -> (Arc<Keyring>, Arc<dyn CredentialStore>) {
    let keyring = Arc::new(Keyring::default());
    let store: Arc<dyn CredentialStore> = keyring.clone();
    (keyring, store)
}

// Given: 一度読めた Claude 認証情報 / When: keyring のセッションが失われる
// Then: 別の adapter（run ごとの client 構築相当）でも同じ値で続行でき、保存後は新しい値になる
#[test]
fn claude_login_survives_a_lost_session_across_adapters() {
    let (keyring, store) = adapter();
    let first = CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into());
    first.save(&bundle("first")).unwrap();
    keyring.session_lost.store(true, Ordering::SeqCst);

    let second = CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into());
    assert_eq!(second.load().unwrap().unwrap().access_token, "first");

    keyring.session_lost.store(false, Ordering::SeqCst);
    second.save(&bundle("rotated")).unwrap();
    keyring.session_lost.store(true, Ordering::SeqCst);
    assert_eq!(first.load().unwrap().unwrap().access_token, "rotated");
}

// Given: キャッシュのない Claude token store / When: セッション喪失
// Then: provider 層が再試行できる一時エラーになり、バックエンドの詳細を含まない
#[test]
fn an_uncached_lost_session_becomes_a_retryable_provider_error_without_details() {
    let (keyring, store) = adapter();
    keyring.session_lost.store(true, Ordering::SeqCst);
    let adapter = CredentialStoreClaudeTokenStore::new(store, "claude".into());

    let error = adapter.load().unwrap_err();

    assert!(providers::retry::is_retryable(&error));
    assert!(matches!(error, ProviderError::Transport { .. }));
    assert!(!format!("{error:?} {error}").contains("SENTINEL"));
}

// Given: キャッシュ済みの Claude 認証情報 / When: ロック中になる
// Then: キャッシュに迂回せずエラーを返す
#[test]
fn a_locked_keyring_is_not_bypassed_by_the_cache() {
    let (keyring, store) = adapter();
    let adapter = CredentialStoreClaudeTokenStore::new(store, "claude".into());
    adapter.save(&bundle("first")).unwrap();
    keyring.locked.store(true, Ordering::SeqCst);

    assert!(adapter.load().is_err());
}

// Given: キャッシュ済み / When: 認証エラーで破棄、または外部で置換・削除されたと通知され、その後セッション喪失
// Then: 破棄済みの値は使われない
#[test]
fn rejected_or_replaced_credentials_are_not_served_during_an_outage() {
    let (keyring, store) = adapter();
    let adapter = CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into());
    adapter.save(&bundle("first")).unwrap();
    adapter.invalidate_cache();
    keyring.session_lost.store(true, Ordering::SeqCst);
    assert!(adapter.load().is_err());

    keyring.session_lost.store(false, Ordering::SeqCst);
    adapter.save(&bundle("second")).unwrap();
    forget_claude_credential_cache(&store, "claude");
    keyring.session_lost.store(true, Ordering::SeqCst);
    assert!(adapter.load().is_err());
}
