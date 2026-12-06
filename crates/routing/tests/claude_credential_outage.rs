use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use providers::ProviderError;
use providers::provider::claude::{ClaudeTokenBundle, ClaudeTokenStore, RefreshBasis};
use routing::factory::{CredentialStoreClaudeTokenStore, with_claude_credential_exclusive};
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
    with_claude_credential_exclusive::<(), ()>(&store, "claude", || Ok(())).unwrap();
    keyring.session_lost.store(true, Ordering::SeqCst);
    assert!(adapter.load().is_err());
}

fn expired_bundle() -> ClaudeTokenBundle {
    ClaudeTokenBundle {
        expires_at: 0,
        refresh_token: "refresh-1".into(),
        ..bundle("access-1")
    }
}

// Given: 期限切れの保存済み token と、keyring のセッションが失われた状態
// When: 実際の OAuth refresh（refresh token が回転する）が走り、その後 keyring が復旧する
// Then: 障害中は回転後の token で続行でき、復旧後の最初の token-store 操作で keyring へ保存され、
// 再ログインも二度目の refresh も要らない
#[tokio::test]
async fn a_refresh_during_an_outage_is_stored_after_recovery_without_logging_in_again() {
    use providers::provider::claude::{ClaudeOAuthClient, ClaudeOAuthConfig, ensure_fresh};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-2",
            "refresh_token": "refresh-2",
            "expires_in": 3600,
            "token_type": "bearer",
        })))
        .expect(1)
        .mount(&server)
        .await;
    let oauth = ClaudeOAuthClient::new(ClaudeOAuthConfig {
        token_url: format!("{}/token", server.uri()),
        ..Default::default()
    })
    .unwrap();
    let (keyring, store) = adapter();
    let adapter = CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into());
    adapter.save(&expired_bundle()).unwrap();
    keyring.session_lost.store(true, Ordering::SeqCst);

    let refreshed = ensure_fresh(&adapter, &oauth).await.unwrap();
    assert_eq!(refreshed.refresh_token, "refresh-2");
    let stored = keyring.value.lock().unwrap().clone().unwrap();
    assert!(
        stored.expose().contains("refresh-1"),
        "障害中は保存されない"
    );
    assert_eq!(adapter.load().unwrap().unwrap().refresh_token, "refresh-2");

    keyring.session_lost.store(false, Ordering::SeqCst);
    let later = CredentialStoreClaudeTokenStore::new(store, "claude".into());
    assert_eq!(later.load().unwrap().unwrap().refresh_token, "refresh-2");
    let stored = keyring.value.lock().unwrap().clone().unwrap();
    assert!(stored.expose().contains("refresh-2"), "復旧後に保存される");

    let again = ensure_fresh(&later, &oauth).await.unwrap();
    assert_eq!(again.access_token, "access-2");
}

// Given: keyring のセッションが失われている / When: 通常の保存（GUI のログインなど）
// Then: 保存できたと偽らずエラーを返し、後から書き戻される値を残さない
#[test]
fn an_ordinary_save_during_an_outage_fails_and_leaves_nothing_to_write_back() {
    let (keyring, store) = adapter();
    let adapter = CredentialStoreClaudeTokenStore::new(store, "claude".into());
    keyring.session_lost.store(true, Ordering::SeqCst);

    assert!(adapter.save(&bundle("login")).is_err());

    keyring.session_lost.store(false, Ordering::SeqCst);
    assert_eq!(adapter.load().unwrap(), None);
    assert!(keyring.value.lock().unwrap().is_none());
}

/// 回転の保存の直前に、GUI の削除（本番と同じ helper）が完了する出来事を差し込む store。
/// OAuth の応答を待つ間に別経路で削除された、という順序を決定的に作る。
struct DeletedWhileRefreshing {
    inner: CredentialStoreClaudeTokenStore,
    store: Arc<dyn CredentialStore>,
    keyring: Arc<Keyring>,
}

impl ClaudeTokenStore for DeletedWhileRefreshing {
    fn load(&self) -> Result<Option<ClaudeTokenBundle>, ProviderError> {
        self.inner.load()
    }
    fn save(&self, bundle: &ClaudeTokenBundle) -> Result<(), ProviderError> {
        self.inner.save(bundle)
    }
    fn load_for_refresh(&self) -> Result<Option<(ClaudeTokenBundle, RefreshBasis)>, ProviderError> {
        self.inner.load_for_refresh()
    }
    fn save_refreshed(
        &self,
        bundle: &ClaudeTokenBundle,
        basis: RefreshBasis,
    ) -> Result<(), ProviderError> {
        with_claude_credential_exclusive(&self.store, "claude", || self.store.delete("claude"))
            .unwrap();
        self.keyring.session_lost.store(true, Ordering::SeqCst);
        self.inner.save_refreshed(bundle, basis)
    }
    fn refresh_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.inner.refresh_lock()
    }
}

async fn oauth_rotating_once() -> (
    wiremock::MockServer,
    providers::provider::claude::ClaudeOAuthClient,
) {
    use providers::provider::claude::{ClaudeOAuthClient, ClaudeOAuthConfig};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-2",
            "refresh_token": "refresh-2",
            "expires_in": 3600,
            "token_type": "bearer",
        })))
        .expect(1)
        .mount(&server)
        .await;
    let oauth = ClaudeOAuthClient::new(ClaudeOAuthConfig {
        token_url: format!("{}/token", server.uri()),
        ..Default::default()
    })
    .unwrap();
    (server, oauth)
}

// Given: refresh の開始後、OAuth の応答が返る前に GUI から削除が完了し、その後 keyring が停止する
// When: 応答が返って回転後の値を保存しようとする
// Then: 削除済みの認証情報の回転結果は成功として返さず、保持もしない。復旧しても復活しない
#[tokio::test]
async fn a_refresh_that_a_deletion_overtook_is_not_kept_or_revived() {
    use providers::provider::claude::ensure_fresh;

    let (_server, oauth) = oauth_rotating_once().await;
    let (keyring, store) = adapter();
    let inner = CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into());
    inner.save(&expired_bundle()).unwrap();
    let tokens = DeletedWhileRefreshing {
        inner,
        store: store.clone(),
        keyring: keyring.clone(),
    };

    assert!(ensure_fresh(&tokens, &oauth).await.is_err());

    keyring.session_lost.store(false, Ordering::SeqCst);
    let later = CredentialStoreClaudeTokenStore::new(store, "claude".into());
    assert_eq!(later.load().unwrap(), None);
    assert!(keyring.value.lock().unwrap().is_none());
}

// Given: 障害中の refresh で回転後の token を保持している
// When: 同じプロファイルの通常ログイン保存が失敗する
// Then: 保持した回転後の token は残り、復旧後の最初の操作で保存される（二度目の refresh は不要）
#[tokio::test]
async fn a_failed_login_save_keeps_the_token_rotated_during_the_outage() {
    use providers::provider::claude::ensure_fresh;

    let (_server, oauth) = oauth_rotating_once().await;
    let (keyring, store) = adapter();
    let adapter = CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into());
    adapter.save(&expired_bundle()).unwrap();
    keyring.session_lost.store(true, Ordering::SeqCst);
    ensure_fresh(&adapter, &oauth).await.unwrap();

    assert!(adapter.save(&bundle("login")).is_err());
    assert_eq!(adapter.load().unwrap().unwrap().refresh_token, "refresh-2");

    keyring.session_lost.store(false, Ordering::SeqCst);
    let later = CredentialStoreClaudeTokenStore::new(store, "claude".into());
    assert_eq!(later.load().unwrap().unwrap().refresh_token, "refresh-2");
    let stored = keyring.value.lock().unwrap().clone().unwrap();
    assert!(stored.expose().contains("refresh-2"));
    assert_eq!(
        ensure_fresh(&later, &oauth).await.unwrap().access_token,
        "access-2"
    );
}
