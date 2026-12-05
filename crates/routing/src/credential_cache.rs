//! OS keyring の一時的な障害（Secret Service の NoSession など）から provider run を守る
//! 認証情報ストアのデコレータです。
//!
//! 読み取りは常にバックエンドを先に試し、成功した値をメモリ上だけに保持します。
//! バックエンドが一時的に利用できないときだけ、保持済みの値を返すか、
//! 上限付きバックオフで再試行します。値は書き込み・削除・[`CredentialStore::invalidate`]
//! で破棄または更新されるため、バックエンドが生きている間は古い値を返しません。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use providers::RetryPolicy;
use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};

/// 再試行間の待機を差し替えるための境界。テストでは実時間を使わない実装に置き換える。
pub trait BackoffSleeper: Send + Sync {
    fn sleep(&self, duration: Duration);
}

/// 呼び出しスレッドを実際に止める既定の待機。
/// keyring の読み取り自体が同期でスレッドを塞ぐため、同じ性質のまま短い待機だけを足す。
struct ThreadSleeper;

impl BackoffSleeper for ThreadSleeper {
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Default)]
struct Cache {
    entries: HashMap<String, Secret>,
    /// 書き込み・破棄のたびに進める。読み取り中に起きた更新を古い値で上書きしないために使う。
    generation: u64,
}

/// 読み取れた認証情報をプロセス内に保持し、一時的な障害を吸収するストア。
pub struct CachingCredentialStore {
    inner: Arc<dyn CredentialStore>,
    cache: Mutex<Cache>,
    policy: RetryPolicy,
    sleeper: Arc<dyn BackoffSleeper>,
}

impl CachingCredentialStore {
    /// 既存の provider 再試行ポリシー（短く有限）と実時間の待機で包みます。
    pub fn new(inner: Arc<dyn CredentialStore>) -> Self {
        Self::with_policy(inner, RetryPolicy::default(), Arc::new(ThreadSleeper))
    }

    pub fn with_policy(
        inner: Arc<dyn CredentialStore>,
        policy: RetryPolicy,
        sleeper: Arc<dyn BackoffSleeper>,
    ) -> Self {
        Self {
            inner,
            cache: Mutex::new(Cache::default()),
            policy,
            sleeper,
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn cached(&self, key: &str) -> Option<Secret> {
        self.cache().entries.get(key).cloned()
    }

    fn remember(&self, key: &str, value: Option<&Secret>, observed_generation: u64) {
        let mut cache = self.cache();
        if cache.generation != observed_generation {
            return;
        }
        match value {
            Some(value) => {
                cache.entries.insert(key.to_owned(), value.clone());
            }
            None => {
                cache.entries.remove(key);
            }
        }
    }

    fn forget(&self, key: &str) {
        let mut cache = self.cache();
        cache.generation += 1;
        cache.entries.remove(key);
    }
}

/// 再試行・キャッシュ利用の対象は、サービス自体が応答しない場合だけにする。
/// ロック・承認取消・破損・I/O は利用者の操作や設定が必要で、待っても回復しない。
fn is_transient(error: &CredentialError) -> bool {
    matches!(error, CredentialError::KeychainUnavailable { .. })
}

impl CredentialStore for CachingCredentialStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        let max_attempts = self.policy.max_attempts.max(1);
        let mut attempt = 0;
        loop {
            let observed_generation = self.cache().generation;
            match self.inner.get(key) {
                Ok(value) => {
                    self.remember(key, value.as_ref(), observed_generation);
                    return Ok(value);
                }
                Err(error) if is_transient(&error) => {
                    if let Some(cached) = self.cached(key) {
                        tracing::warn!(
                            %error,
                            "資格情報サービスを利用できないため、メモリ上の値を使用します"
                        );
                        return Ok(Some(cached));
                    }
                    attempt += 1;
                    if attempt >= max_attempts {
                        return Err(error);
                    }
                    tracing::warn!(%error, attempt, "資格情報サービスの読み取りを再試行します");
                    self.sleeper.sleep(self.policy.backoff_for(attempt - 1));
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        // 書き込み中の読み取りが古い値を残さないよう、先に世代を進めて破棄する。
        self.forget(key);
        self.inner.set(key, value)?;
        let mut cache = self.cache();
        cache.generation += 1;
        cache.entries.insert(key.to_owned(), value.clone());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.forget(key);
        let result = self.inner.delete(key);
        self.forget(key);
        result
    }

    fn invalidate(&self, key: &str) {
        self.forget(key);
        self.inner.invalidate(key);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};

    use super::*;

    #[derive(Default)]
    struct RecordingSleeper(Mutex<Vec<Duration>>);

    impl BackoffSleeper for RecordingSleeper {
        fn sleep(&self, duration: Duration) {
            self.0.lock().unwrap().push(duration);
        }
    }

    /// 読み取り結果を台本どおりに返し、台本が尽きたら保持値を返す。
    #[derive(Default)]
    struct ScriptedStore {
        values: Mutex<HashMap<String, Secret>>,
        get_script: Mutex<VecDeque<CredentialError>>,
        set_error: Mutex<Option<CredentialError>>,
        gets: Mutex<u32>,
    }

    impl ScriptedStore {
        fn put(&self, key: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(key.into(), Secret::from(value.to_owned()));
        }
        fn fail_next_gets(&self, count: usize) {
            let mut script = self.get_script.lock().unwrap();
            for _ in 0..count {
                script.push_back(no_session());
            }
        }
        fn get_calls(&self) -> u32 {
            *self.gets.lock().unwrap()
        }
    }

    impl CredentialStore for ScriptedStore {
        fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
            *self.gets.lock().unwrap() += 1;
            if let Some(error) = self.get_script.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(self.values.lock().unwrap().get(key).cloned())
        }
        fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
            if let Some(error) = self.set_error.lock().unwrap().take() {
                return Err(error);
            }
            self.values
                .lock()
                .unwrap()
                .insert(key.into(), value.clone());
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<(), CredentialError> {
            self.values.lock().unwrap().remove(key);
            Ok(())
        }
    }

    fn no_session() -> CredentialError {
        CredentialError::KeychainUnavailable {
            detail: "keychain operation unavailable".into(),
        }
    }

    fn fixture() -> (
        Arc<ScriptedStore>,
        Arc<RecordingSleeper>,
        CachingCredentialStore,
    ) {
        let inner = Arc::new(ScriptedStore::default());
        let sleeper = Arc::new(RecordingSleeper::default());
        let store = CachingCredentialStore::with_policy(
            inner.clone(),
            RetryPolicy::default(),
            sleeper.clone(),
        );
        (inner, sleeper, store)
    }

    fn read(store: &CachingCredentialStore, key: &str) -> Option<String> {
        store
            .get(key)
            .expect("読み取りに成功するはず")
            .map(|secret| secret.expose().to_owned())
    }

    // Given: 一度読めた認証情報 / When: keyring が NoSession で応答しない
    // Then: 待機も再試行もせず、キャッシュ済みの値を返す
    #[test]
    fn cached_value_survives_transient_failure_without_retrying() {
        let (inner, sleeper, store) = fixture();
        inner.put("claude", "v1");
        assert_eq!(read(&store, "claude").as_deref(), Some("v1"));

        inner.fail_next_gets(1);
        let calls = inner.get_calls();

        assert_eq!(read(&store, "claude").as_deref(), Some("v1"));
        assert_eq!(inner.get_calls(), calls + 1);
        assert!(sleeper.0.lock().unwrap().is_empty());
    }

    // Given: キャッシュのない状態で 2 回 NoSession / When: 読み取る
    // Then: 既存ポリシーのバックオフで再試行して回復する
    #[test]
    fn uncached_read_retries_with_backoff_and_recovers() {
        let (inner, sleeper, store) = fixture();
        inner.put("claude", "v1");
        inner.fail_next_gets(2);

        assert_eq!(read(&store, "claude").as_deref(), Some("v1"));

        let policy = RetryPolicy::default();
        assert_eq!(
            *sleeper.0.lock().unwrap(),
            vec![policy.backoff_for(0), policy.backoff_for(1)]
        );
    }

    // Given: キャッシュがなく keyring が復旧しない / When: 読み取る
    // Then: 上限回数で諦めてエラーを返し、秘密値は含まれない
    #[test]
    fn persistent_transient_failure_returns_error_after_bounded_attempts() {
        let (inner, sleeper, store) = fixture();
        inner.put("claude", "super-secret-value");
        inner.fail_next_gets(100);

        let error = store.get("claude").expect_err("復旧しないのでエラー");

        assert!(matches!(error, CredentialError::KeychainUnavailable { .. }));
        assert!(!error.to_string().contains("super-secret-value"));
        let max = RetryPolicy::default().max_attempts;
        assert_eq!(inner.get_calls(), max);
        assert_eq!(sleeper.0.lock().unwrap().len() as u32, max - 1);
    }

    // Given: 一時的でない失敗（ロック中）/ When: キャッシュがあっても読み取る
    // Then: 再試行もキャッシュ利用もせずそのままエラーを返す
    #[test]
    fn permanent_failure_is_returned_immediately_even_with_cache() {
        let (inner, sleeper, store) = fixture();
        inner.put("claude", "v1");
        assert_eq!(read(&store, "claude").as_deref(), Some("v1"));
        inner
            .get_script
            .lock()
            .unwrap()
            .push_back(CredentialError::KeychainLocked);

        let error = store.get("claude").expect_err("ロックはそのまま伝える");

        assert!(matches!(error, CredentialError::KeychainLocked));
        assert!(sleeper.0.lock().unwrap().is_empty());
    }

    // Given: キャッシュ済みの値 / When: set で更新した後に keyring が不通
    // Then: 古い値ではなく更新後の値を返す
    #[test]
    fn set_replaces_cached_value() {
        let (inner, _sleeper, store) = fixture();
        inner.put("claude", "old");
        assert_eq!(read(&store, "claude").as_deref(), Some("old"));

        store
            .set("claude", &Secret::from("new".to_owned()))
            .expect("保存できるはず");
        inner.fail_next_gets(1);

        assert_eq!(read(&store, "claude").as_deref(), Some("new"));
    }

    // Given: キャッシュ済みの値 / When: 保存が失敗する
    // Then: 更新済みか不明な値を使い続けないよう、キャッシュを破棄する
    #[test]
    fn failed_set_drops_cached_value() {
        let (inner, _sleeper, store) = fixture();
        inner.put("claude", "old");
        assert_eq!(read(&store, "claude").as_deref(), Some("old"));
        *inner.set_error.lock().unwrap() = Some(no_session());

        store
            .set("claude", &Secret::from("new".to_owned()))
            .expect_err("保存失敗は伝える");
        inner.fail_next_gets(100);

        assert!(store.get("claude").is_err());
    }

    // Given: キャッシュ済みの値 / When: invalidate または delete した後に keyring が不通
    // Then: 破棄済みの値は返らない
    #[test]
    fn invalidate_and_delete_drop_cached_value() {
        let (inner, _sleeper, store) = fixture();
        inner.put("a", "va");
        inner.put("b", "vb");
        assert_eq!(read(&store, "a").as_deref(), Some("va"));
        assert_eq!(read(&store, "b").as_deref(), Some("vb"));

        store.invalidate("a");
        store.delete("b").expect("削除できるはず");
        inner.fail_next_gets(100);

        assert!(store.get("a").is_err());
        assert!(store.get("b").is_err());
    }

    // Given: キャッシュ済みの値 / When: keyring が生きていて外部で値が変わった
    // Then: キャッシュより keyring の最新値を返す
    #[test]
    fn live_keyring_value_wins_over_cache() {
        let (inner, _sleeper, store) = fixture();
        inner.put("claude", "v1");
        assert_eq!(read(&store, "claude").as_deref(), Some("v1"));

        inner.put("claude", "v2");

        assert_eq!(read(&store, "claude").as_deref(), Some("v2"));
    }

    // Given: 読み取り中に set が完了した / When: 読み取り結果をキャッシュへ反映する
    // Then: 古い読み取り結果は新しい値を上書きしない
    #[test]
    fn stale_read_does_not_overwrite_newer_write() {
        let (_inner, _sleeper, store) = fixture();
        let observed = store.cache().generation;
        store
            .set("claude", &Secret::from("new".to_owned()))
            .expect("保存できるはず");

        store.remember("claude", Some(&Secret::from("old".to_owned())), observed);

        assert_eq!(store.cached("claude").unwrap().expose(), "new");
    }
}
