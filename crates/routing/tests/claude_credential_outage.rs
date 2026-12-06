use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    gets: AtomicUsize,
}

impl CredentialStore for Keyring {
    fn get(&self, _key: &str) -> Result<Option<Secret>, CredentialError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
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
        if self.session_lost.load(Ordering::SeqCst) {
            return Err(CredentialError::KeychainSessionUnavailable {
                detail: "SENTINEL-backend-detail".into(),
            });
        }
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

const FIXED_MESSAGE: &str =
    "OS の資格情報サービスに接続できません（Secret Service のセッションがありません）";

// Given: キャッシュのない Claude token store / When: セッション喪失
// Then: 再試行も fallback の対象にもならない、原因が分かる固定文言のエラーがすぐ返り、backend の詳細は含まない
#[test]
fn an_uncached_lost_session_fails_at_once_with_a_fixed_non_retryable_error() {
    let (keyring, store) = adapter();
    keyring.session_lost.store(true, Ordering::SeqCst);
    let adapter = CredentialStoreClaudeTokenStore::new(store, "claude".into());

    let error = adapter.load().unwrap_err();

    assert_eq!(keyring.gets.load(Ordering::SeqCst), 1);
    assert!(matches!(&error, ProviderError::Request(message) if message == FIXED_MESSAGE));
    assert!(!providers::retry::is_retryable(&error));
    assert!(!routing::is_transient(&error));
    assert!(!format!("{error:?} {error}").contains("SENTINEL"));
}

// Given: キャッシュのない Claude client / When: run がストリーミング送信する
// Then: 既存の再試行経路に乗らず、keyring の読み取りは 1 回だけでエラーになる
#[tokio::test]
async fn a_run_with_a_lost_session_and_no_cache_is_not_retried() {
    use providers::provider::anthropic::AnthropicConfig;
    use providers::provider::claude::ClaudeClient;
    use providers::{ChatRequest, ProviderAuth, ProviderClient};

    let (keyring, store) = adapter();
    keyring.session_lost.store(true, Ordering::SeqCst);
    let tokens = Arc::new(CredentialStoreClaudeTokenStore::new(store, "claude".into()));
    let client = ClaudeClient::new(AnthropicConfig::default(), tokens).unwrap();
    let request: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "claude-test", "max_tokens": 16,
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
    }))
    .unwrap();
    let bus = event_bus::EventBus::new(16);

    let error = client
        .send_streaming(&ProviderAuth::new("unused"), &request, &bus)
        .await
        .unwrap_err();

    assert!(matches!(&error, ProviderError::Request(message) if message == FIXED_MESSAGE));
    assert_eq!(keyring.gets.load(Ordering::SeqCst), 1);
}

// Given: キャッシュ済みの Claude 認証情報 / When: 新しい値への置換後に古い値の拒否が通知される
// Then: 新しい値はフォールバックに残る
#[test]
fn rejecting_an_older_login_keeps_the_newer_cached_one() {
    let (keyring, store) = adapter();
    let adapter = CredentialStoreClaudeTokenStore::new(store, "claude".into());
    adapter.save(&bundle("newer")).unwrap();
    adapter.invalidate_cache(&bundle("older"));
    keyring.session_lost.store(true, Ordering::SeqCst);

    assert_eq!(adapter.load().unwrap().unwrap().access_token, "newer");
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
    adapter.invalidate_cache(&bundle("first"));
    keyring.session_lost.store(true, Ordering::SeqCst);
    assert!(adapter.load().is_err());

    keyring.session_lost.store(false, Ordering::SeqCst);
    adapter.save(&bundle("second")).unwrap();
    forget_claude_credential_cache(&store, "claude");
    keyring.session_lost.store(true, Ordering::SeqCst);
    assert!(adapter.load().is_err());
}

// Given: keyring 障害中に OAuth refresh で回転した token（freshen_bundle の save 相当）
// When: 障害中に使い続け、keyring が復旧して最初の操作が走る
// Then: 保存は成功扱いで回転後の token を使い続け、復旧後の最初の操作で keyring へ保存され、再ログインは要らない
#[test]
fn a_token_rotated_during_an_outage_is_stored_after_recovery() {
    let (keyring, store) = adapter();
    let adapter = CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into());
    adapter.save(&bundle("first")).unwrap();
    keyring.session_lost.store(true, Ordering::SeqCst);

    adapter.save(&bundle("rotated")).unwrap();
    assert_eq!(adapter.load().unwrap().unwrap().access_token, "rotated");
    let other = CredentialStoreClaudeTokenStore::new(store, "claude".into());
    assert_eq!(other.load().unwrap().unwrap().access_token, "rotated");
    let stored = keyring.value.lock().unwrap().clone().unwrap();
    assert!(stored.expose().contains("first"), "障害中は保存されない");

    keyring.session_lost.store(false, Ordering::SeqCst);
    assert_eq!(other.load().unwrap().unwrap().access_token, "rotated");
    let stored = keyring.value.lock().unwrap().clone().unwrap();
    assert!(stored.expose().contains("rotated"), "復旧後に保存される");

    keyring.session_lost.store(true, Ordering::SeqCst);
    assert_eq!(adapter.load().unwrap().unwrap().access_token, "rotated");
}
