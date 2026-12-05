use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use providers::RetryPolicy;
use providers::provider::claude::{ClaudeTokenBundle, ClaudeTokenStore};
use routing::credential_cache::{BackoffSleeper, CachingCredentialStore};
use routing::factory::CredentialStoreClaudeTokenStore;
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};

/// Secret Service が NoSession で応答しない間だけ失敗するストア。
#[derive(Default)]
struct FlakyKeyring {
    value: Mutex<Option<Secret>>,
    outage_reads: AtomicUsize,
}

impl CredentialStore for FlakyKeyring {
    fn get(&self, _key: &str) -> Result<Option<Secret>, CredentialError> {
        let remaining = self.outage_reads.load(Ordering::SeqCst);
        if remaining > 0 {
            self.outage_reads.store(remaining - 1, Ordering::SeqCst);
            return Err(CredentialError::KeychainUnavailable {
                detail: "keychain operation unavailable".into(),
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

struct NoSleep;
impl BackoffSleeper for NoSleep {
    fn sleep(&self, _duration: Duration) {}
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

fn adapter() -> (Arc<FlakyKeyring>, CredentialStoreClaudeTokenStore) {
    let keyring = Arc::new(FlakyKeyring::default());
    let caching: Arc<dyn CredentialStore> = Arc::new(CachingCredentialStore::with_policy(
        keyring.clone(),
        RetryPolicy::default(),
        Arc::new(NoSleep),
    ));
    let adapter = CredentialStoreClaudeTokenStore::new(caching, "claude".into());
    (keyring, adapter)
}

// Given: 一度ログイン情報を読めた Claude token store / When: keyring が NoSession になる
// Then: run は同じ認証情報で続行でき、復旧後は refresh 済みの値が読まれる
#[test]
fn claude_load_rides_out_a_keyring_outage_and_follows_saves() {
    let (keyring, adapter) = adapter();
    adapter.save(&bundle("first")).unwrap();
    keyring.outage_reads.store(1, Ordering::SeqCst);
    assert_eq!(adapter.load().unwrap().unwrap().access_token, "first");

    adapter.save(&bundle("rotated")).unwrap();
    keyring.outage_reads.store(1, Ordering::SeqCst);
    assert_eq!(adapter.load().unwrap().unwrap().access_token, "rotated");
}

// Given: 起動直後でキャッシュのない Claude token store / When: keyring が短時間 NoSession になる
// Then: 再試行で回復し、復旧しなければ秘密値を含まないエラーになる
#[test]
fn claude_load_without_cache_retries_then_gives_up_without_leaking() {
    let (keyring, adapter) = adapter();
    *keyring.value.lock().unwrap() = Some(Secret::from(
        serde_json::to_string(&bundle("SENTINEL-access")).unwrap(),
    ));
    keyring.outage_reads.store(2, Ordering::SeqCst);
    assert_eq!(
        adapter.load().unwrap().unwrap().access_token,
        "SENTINEL-access"
    );

    let (broken, adapter) = self::adapter();
    *broken.value.lock().unwrap() = Some(Secret::from(
        serde_json::to_string(&bundle("SENTINEL-access")).unwrap(),
    ));
    broken.outage_reads.store(100, Ordering::SeqCst);
    let error = adapter.load().unwrap_err();
    assert!(!error.to_string().contains("SENTINEL"));
}

// Given: キャッシュ済みの Claude 認証情報 / When: 認証エラーでキャッシュを破棄した後に keyring が不通
// Then: 破棄済みの値は使われずエラーになる
#[test]
fn claude_invalidate_cache_stops_serving_the_cached_bundle() {
    let (keyring, adapter) = adapter();
    adapter.save(&bundle("first")).unwrap();
    adapter.invalidate_cache();
    keyring.outage_reads.store(100, Ordering::SeqCst);
    assert!(adapter.load().is_err());
}
