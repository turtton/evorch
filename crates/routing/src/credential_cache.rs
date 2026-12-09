//! Process-local copy of one stored credential, used only while the OS credential
//! service's session is gone (Secret Service `NoSession` and friends).
//!
//! Reads always try the backing store first and remember what they got, so a live store
//! is never shadowed by an outdated copy. The copy is served only for a confirmed
//! session-absent failure; locks, cancelled prompts and every other failure pass through.
//! Nothing is retried: without a copy the failure is reported at once (user decision on #1422).
//!
//! One exception (#1492): an OAuth refresh result saved while the session is gone (the refresh
//! rotated the token, so the stored one is already dead) is kept as the single unsaved copy and
//! written back by the first operation after the service returns. Any other write (a login, a
//! key edit) still fails when it cannot be stored, and never discards a kept refresh result; only a
//! successful replacement or deletion does. Those advance an epoch, and a refresh that started before
//! one of them (see `epoch`) is not stored or kept.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use sandbox::CredentialError;
use sandbox::credential::{CredentialStore, Secret};

#[derive(Default)]
struct State {
    value: Option<Secret>,
    /// `value` was written while the session was gone and is not in the store yet. It is the
    /// only copy of a rotated token, so it is written back before anything else is done.
    unsaved: bool,
    /// Counts successful deletions and replacements of the stored credential; a refresh that
    /// started before one of them must not store its result.
    epoch: u64,
    /// Fingerprint of a value the server rejected. It is never cached again until a
    /// different value is read or written.
    rejected: Option<u64>,
    /// Advanced on every write or drop so an older in-flight read cannot restore a value.
    generation: u64,
}

#[derive(Default)]
pub(crate) struct SecretCache {
    state: Mutex<State>,
    /// Held while the cache itself writes to the store, and by [`SecretCache::exclusive`], so a
    /// delete or replacement by someone else cannot interleave with a write-back.
    persist: Mutex<()>,
}

fn fingerprint(secret: &Secret) -> u64 {
    let mut hasher = DefaultHasher::new();
    secret.expose().hash(&mut hasher);
    hasher.finish()
}

/// Outcome of storing a refresh result.
pub(crate) enum Refreshed {
    Saved,
    /// The credential was deleted or replaced after the refresh started; nothing was stored.
    Superseded,
}

fn session_unavailable() -> CredentialError {
    CredentialError::KeychainSessionUnavailable {
        detail: "keychain session unavailable".to_owned(),
    }
}

impl SecretCache {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn persist(&self) -> MutexGuard<'_, ()> {
        self.persist.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn read(
        &self,
        store: &dyn CredentialStore,
        key: &str,
    ) -> Result<Option<Secret>, CredentialError> {
        if let Some(stored) = self.write_back(store, key) {
            return stored;
        }
        let observed = self.state().generation;
        match store.get(key) {
            Ok(value) => {
                self.remember(value.as_ref(), observed);
                Ok(value)
            }
            Err(CredentialError::KeychainSessionUnavailable { .. }) => {
                let cached = self.state().value.clone();
                tracing::warn!(
                    class = "session_unavailable",
                    cached = cached.is_some(),
                    "credential store session unavailable"
                );
                // The backend's own detail is dropped: only the classification is kept.
                cached.map(Some).ok_or_else(session_unavailable)
            }
            Err(error) => Err(error),
        }
    }

    /// Stores the value kept from an outage (`None`: nothing is waiting, or it was discarded
    /// meanwhile). The persist lock is held across the write so a deletion or replacement made
    /// through [`Self::exclusive`] is ordered strictly before or after it, never in between.
    fn write_back(
        &self,
        store: &dyn CredentialStore,
        key: &str,
    ) -> Option<Result<Option<Secret>, CredentialError>> {
        if !self.state().unsaved {
            return None;
        }
        let _persist = self.persist();
        let (value, generation) = {
            let state = self.state();
            (
                state.value.clone().filter(|_| state.unsaved)?,
                state.generation,
            )
        };
        let result = store.set(key, &value);
        let mut state = self.state();
        let unchanged = state.generation == generation;
        let rejected = state.rejected == Some(fingerprint(&value));
        match result {
            Ok(()) if unchanged => {
                state.unsaved = false;
                Some(Ok(Some(value)))
            }
            Err(CredentialError::KeychainSessionUnavailable { .. }) if unchanged => {
                Some(Ok(Some(value)))
            }
            Ok(()) if rejected => Some(Ok(None)),
            Err(CredentialError::KeychainSessionUnavailable { .. }) if rejected => {
                Some(Err(session_unavailable()))
            }
            Ok(()) | Err(CredentialError::KeychainSessionUnavailable { .. }) => None,
            // Locks and cancelled prompts need the user; the unsaved copy stays.
            Err(error) => Some(Err(error)),
        }
    }

    /// Replaces the stored credential. A write that cannot reach the store is an error: the
    /// person must not be told something is saved that is not. A failed write never discards a
    /// token kept from an outage (it is replaced only by a successful write); without one the
    /// in-memory copy is dropped because the stored value is no longer certain.
    pub(crate) fn write(
        &self,
        store: &dyn CredentialStore,
        key: &str,
        value: &Secret,
    ) -> Result<(), CredentialError> {
        let _persist = self.persist();
        let started = self.state().generation;
        let result = store.set(key, value);
        let mut state = self.state();
        match result {
            Ok(()) => {
                state.epoch += 1;
                state.unsaved = false;
                let rejected_value = state.rejected == Some(fingerprint(value));
                let invalidated_without_rejection = state.generation != started
                    && state.rejected.is_none()
                    && !state
                        .value
                        .as_ref()
                        .is_some_and(|cached| cached.expose() == value.expose());
                state.value = if rejected_value || invalidated_without_rejection {
                    None
                } else {
                    Some(value.clone())
                };
                if !rejected_value {
                    state.rejected = None;
                }
                state.generation += 1;
                Ok(())
            }
            Err(error) => {
                if !state.unsaved {
                    state.generation += 1;
                    state.value = None;
                    state.rejected = None;
                }
                Err(error)
            }
        }
    }

    /// Replaces the stored credential with the result of an OAuth refresh that started from
    /// `epoch` (see [`Self::epoch`]); a deletion or replacement since then supersedes it, and
    /// nothing is stored. The refresh already rotated the token at the server, so when the
    /// session is gone this is the only copy: it is kept (one value, in memory) and stored by the
    /// first operation after the service returns.
    pub(crate) fn write_refreshed(
        &self,
        store: &dyn CredentialStore,
        key: &str,
        value: &Secret,
        epoch: u64,
    ) -> Result<Refreshed, CredentialError> {
        let _persist = self.persist();
        if self.state().epoch != epoch {
            return Ok(Refreshed::Superseded);
        }
        let started = self.forget();
        match store.set(key, value) {
            Ok(()) => self.keep(started, value, false),
            Err(CredentialError::KeychainSessionUnavailable { .. }) => {
                tracing::warn!(
                    class = "session_unavailable",
                    "refreshed credential kept in memory until the store returns"
                );
                self.keep(started, value, true);
            }
            Err(error) => return Err(error),
        }
        Ok(Refreshed::Saved)
    }

    /// Counts the successful deletions and replacements. Take it before loading the credential a
    /// refresh starts from and hand it to [`Self::write_refreshed`].
    pub(crate) fn epoch(&self) -> u64 {
        self.state().epoch
    }

    /// Remembers `value` unless a rejection or replacement that raced with the write is newer.
    fn keep(&self, started: u64, value: &Secret, unsaved: bool) {
        let mut state = self.state();
        if state.generation == started {
            state.generation += 1;
            state.rejected = None;
            state.value = Some(value.clone());
            state.unsaved = unsaved;
        }
    }

    /// Runs a change someone else makes to the stored credential (delete, replace) so that it is
    /// ordered against [`Self::write_back`] and supersedes every refresh that started earlier. If
    /// it succeeded the in-memory copy is dropped; a failed change supersedes nothing.
    pub(crate) fn exclusive<T, E>(&self, change: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let _persist = self.persist();
        let result = change();
        if result.is_ok() {
            self.forget();
            self.state().epoch += 1;
        }
        result
    }

    /// The server rejected the credentials a request used. Only if the cache still holds
    /// exactly those (`is_rejected`) stop serving them and never re-cache the same value;
    /// a newer value stays.
    pub(crate) fn reject_matching(&self, is_rejected: impl Fn(&Secret) -> bool) {
        let mut state = self.state();
        if state.value.as_ref().is_some_and(is_rejected) {
            state.generation += 1;
            let value = state.value.take().expect("checked above");
            state.unsaved = false;
            state.rejected = Some(fingerprint(&value));
        }
    }

    /// The stored credential was replaced or removed by someone else.
    pub(crate) fn forget(&self) -> u64 {
        let mut state = self.state();
        state.generation += 1;
        state.value = None;
        state.unsaved = false;
        state.rejected = None;
        state.generation
    }

    fn remember(&self, value: Option<&Secret>, observed: u64) {
        let mut state = self.state();
        if state.generation != observed {
            return;
        }
        match value {
            Some(value) if state.rejected == Some(fingerprint(value)) => state.value = None,
            Some(value) => {
                state.rejected = None;
                state.value = Some(value.clone());
            }
            None => {
                state.rejected = None;
                state.value = None;
            }
        }
    }
}

type Registry = Vec<(Weak<dyn CredentialStore>, String, Arc<SecretCache>)>;

/// One cache per (store, key), shared by every adapter built over the same store.
pub(crate) fn shared_cache(store: &Arc<dyn CredentialStore>, key: &str) -> Arc<SecretCache> {
    use std::sync::OnceLock;
    static CACHES: OnceLock<Mutex<Registry>> = OnceLock::new();
    let mut caches = CACHES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    caches.retain(|(owner, ..)| owner.strong_count() > 0);
    let identity = Arc::as_ptr(store).cast::<()>();
    if let Some((_, _, cache)) = caches
        .iter()
        .find(|(owner, name, _)| owner.as_ptr().cast::<()>() == identity && name == key)
    {
        return cache.clone();
    }
    let cache = Arc::new(SecretCache::default());
    caches.push((Arc::downgrade(store), key.to_owned(), cache.clone()));
    cache
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::io;
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[derive(Default)]
    struct ScriptedStore {
        values: Mutex<HashMap<String, Secret>>,
        get_script: Mutex<VecDeque<CredentialError>>,
        set_script: Mutex<VecDeque<CredentialError>>,
    }

    impl ScriptedStore {
        fn put(&self, key: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(key.into(), Secret::from(value.to_owned()));
        }
        fn fail_gets_with(&self, count: usize, error: impl Fn() -> CredentialError) {
            let mut script = self.get_script.lock().unwrap();
            for _ in 0..count {
                script.push_back(error());
            }
        }
        fn fail_sets(&self, error: CredentialError) {
            self.set_script.lock().unwrap().push_back(error);
        }
        fn outage(&self, count: usize) {
            self.fail_gets_with(count, no_session);
        }
    }

    impl CredentialStore for ScriptedStore {
        fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
            if let Some(error) = self.get_script.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(self.values.lock().unwrap().get(key).cloned())
        }
        fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
            if let Some(error) = self.set_script.lock().unwrap().pop_front() {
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
        CredentialError::KeychainSessionUnavailable {
            detail: "SENTINEL-backend-detail".into(),
        }
    }

    fn read(cache: &SecretCache, store: &ScriptedStore) -> Option<String> {
        cache
            .read(store, "claude")
            .expect("読み取りに成功するはず")
            .map(|secret| secret.expose().to_owned())
    }

    fn primed(value: &str) -> (ScriptedStore, SecretCache) {
        let store = ScriptedStore::default();
        store.put("claude", value);
        let cache = SecretCache::default();
        assert_eq!(read(&cache, &store).as_deref(), Some(value));
        (store, cache)
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
        type Writer = LogBuffer;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    // Given: 一度読めた認証情報 / When: セッション不在で読めない / Then: キャッシュ済みの値を返す
    #[test]
    fn cached_value_survives_a_missing_session() {
        let (store, cache) = primed("v1");
        store.outage(1);

        assert_eq!(read(&cache, &store).as_deref(), Some("v1"));
    }

    // Given: キャッシュのない状態 / When: セッション不在 / Then: 一時障害として分類したエラーを返し、
    // バックエンドの詳細はエラーにもログにも残らない
    #[test]
    fn uncached_outage_is_reported_without_backend_detail_in_error_or_log() {
        let store = ScriptedStore::default();
        store.outage(1);
        let cache = SecretCache::default();
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::TRACE)
            .finish();

        let (without_cache, with_cache) = tracing::subscriber::with_default(subscriber, || {
            let without_cache = cache.read(&store, "claude").unwrap_err();
            store.put("claude", "SENTINEL-secret-value");
            let _ = read(&cache, &store);
            store.outage(1);
            let with_cache = read(&cache, &store);
            (without_cache, with_cache)
        });

        assert!(matches!(
            without_cache,
            CredentialError::KeychainSessionUnavailable { .. }
        ));
        assert_eq!(with_cache.as_deref(), Some("SENTINEL-secret-value"));
        let rendered = format!("{without_cache:?} {without_cache}");
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("credential store session unavailable"));
        for text in [rendered, logs] {
            assert!(!text.contains("SENTINEL"), "{text}");
        }
    }

    // Given: キャッシュ済みの値 / When: ロック・承認取消・その他の利用不可を受ける
    // Then: キャッシュへ迂回せず、そのままのエラーを返す
    #[test]
    fn locks_cancellations_and_other_failures_are_never_bypassed() {
        let (store, cache) = primed("v1");
        type Make = fn() -> CredentialError;
        let makers: [Make; 4] = [
            || CredentialError::KeychainLocked,
            || CredentialError::KeychainCancelled,
            || CredentialError::KeychainUnavailable {
                detail: "worker timeout".into(),
            },
            || CredentialError::Io {
                detail: "io".into(),
            },
        ];
        for make in makers {
            store.fail_gets_with(1, make);
            let error = cache.read(&store, "claude").unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&make())
            );
        }
    }

    // Given: キャッシュ済みの値 / When: set で更新した後にセッション不在
    // Then: 更新後の値を返す。保存に失敗したとき（セッション不在を含む）は成功とせず未確定の値を残さない
    #[test]
    fn writes_replace_the_cache_and_failed_writes_drop_it() {
        let (store, cache) = primed("old");
        cache
            .write(&store, "claude", &Secret::from("new".to_owned()))
            .unwrap();
        store.outage(1);
        assert_eq!(read(&cache, &store).as_deref(), Some("new"));

        store.fail_sets(no_session());
        cache
            .write(&store, "claude", &Secret::from("newer".to_owned()))
            .unwrap_err();
        store.outage(1);
        assert!(cache.read(&store, "claude").is_err());
    }

    // Given: keyring 障害中に回転した token（保存できない）
    // When: 障害中に読む / 復旧後の最初の読み取り
    // Then: 障害中はその値を使い、復旧後の最初の操作で keyring へ保存する
    #[test]
    fn a_value_written_during_an_outage_is_stored_by_the_first_operation_after_it() {
        let (store, cache) = primed("old");
        store.fail_sets(no_session());
        store.fail_sets(no_session());
        cache
            .write_refreshed(
                &store,
                "claude",
                &Secret::from("rotated".to_owned()),
                cache.epoch(),
            )
            .unwrap();
        assert_eq!(read(&cache, &store).as_deref(), Some("rotated"));
        assert_eq!(
            store.values.lock().unwrap()["claude"].expose(),
            "old",
            "障害中は保存されない"
        );

        assert_eq!(read(&cache, &store).as_deref(), Some("rotated"));
        assert_eq!(store.values.lock().unwrap()["claude"].expose(), "rotated");
        assert!(!cache.state().unsaved);
        store.outage(1);
        assert_eq!(read(&cache, &store).as_deref(), Some("rotated"));
    }

    // Given: 障害中に保持した未保存の値 / When: 復旧後の最初の操作が読み取りでなく書き込み
    // Then: 古い値ではなく新しい値が保存され、もう未保存ではない
    #[test]
    fn a_newer_write_supersedes_the_unsaved_value() {
        let (store, cache) = primed("old");
        store.fail_sets(no_session());
        cache
            .write_refreshed(
                &store,
                "claude",
                &Secret::from("first".to_owned()),
                cache.epoch(),
            )
            .unwrap();
        cache
            .write(&store, "claude", &Secret::from("second".to_owned()))
            .unwrap();

        assert_eq!(store.values.lock().unwrap()["claude"].expose(), "second");
        assert!(!cache.state().unsaved);
    }

    // Given: 未保存の値 / When: ロック中で書き戻せない、または外部の置換・拒否で破棄される
    // Then: ロック中はエラーを返して値を残し、破棄後は古い値で keyring を上書きしない
    #[test]
    fn an_unsaved_value_waits_for_unlock_and_is_not_written_after_being_discarded() {
        let (store, cache) = primed("old");
        store.fail_sets(no_session());
        cache
            .write_refreshed(
                &store,
                "claude",
                &Secret::from("rotated".to_owned()),
                cache.epoch(),
            )
            .unwrap();
        store.fail_sets(CredentialError::KeychainLocked);
        assert!(matches!(
            cache.read(&store, "claude"),
            Err(CredentialError::KeychainLocked)
        ));
        assert!(cache.state().unsaved);

        cache.reject_matching(|_| true);
        store.put("claude", "relogin");
        assert_eq!(read(&cache, &store).as_deref(), Some("relogin"));
        assert_eq!(store.values.lock().unwrap()["claude"].expose(), "relogin");
    }

    /// `set` を途中で止め、その間に別の操作を差し込めるストア。
    struct GatedStore {
        inner: ScriptedStore,
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl GatedStore {
        /// 次の `set` は、入ったことを通知し、再開の合図を待つ。
        fn gate_next_set(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            *self.entered.lock().unwrap() = Some(entered_tx);
            *self.release.lock().unwrap() = Some(release_rx);
            (entered_rx, release_tx)
        }
    }

    impl CredentialStore for GatedStore {
        fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
            self.inner.get(key)
        }
        fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
            let entered = self.entered.lock().unwrap().take();
            let release = self.release.lock().unwrap().take();
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.send(()).unwrap();
                release.recv().unwrap();
            }
            self.inner.set(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), CredentialError> {
            self.inner.delete(key)
        }
    }

    /// 障害中に回転した値を未保存で持つキャッシュと、書き戻しを途中で止められるストア。
    fn unsaved_with_gated_store(
        recovered_set: Option<CredentialError>,
    ) -> (
        GatedStore,
        SecretCache,
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
    ) {
        let store = GatedStore {
            inner: ScriptedStore::default(),
            entered: Mutex::default(),
            release: Mutex::default(),
        };
        store.inner.put("claude", "old");
        store.inner.fail_sets(no_session());
        let cache = SecretCache::default();
        cache
            .write_refreshed(
                &store,
                "claude",
                &Secret::from("rotated".to_owned()),
                cache.epoch(),
            )
            .unwrap();
        if let Some(error) = recovered_set {
            store.inner.fail_sets(error);
        }
        let (entered, release) = store.gate_next_set();
        (store, cache, entered, release)
    }

    // Given: 復旧後の書き戻しが keyring への保存の途中で止まっている
    // When: その間に GUI の削除（exclusive）が始まり、書き戻しが再開する
    // Then: 削除は書き戻しの後に行われ、削除済みの認証情報が keyring に復活しない
    #[test]
    fn a_deletion_is_ordered_after_an_in_flight_write_back() {
        let (store, cache, entered, release) = unsaved_with_gated_store(None);

        thread::scope(|scope| {
            let reader = scope.spawn(|| cache.read(&store, "claude"));
            entered.recv().unwrap();
            let held = cache.persist.try_lock().is_err();
            let deleter = scope.spawn(|| cache.exclusive(|| store.delete("claude")));
            release.send(()).unwrap();

            assert_eq!(reader.join().unwrap().unwrap().unwrap().expose(), "rotated");
            deleter.join().unwrap().unwrap();
            assert!(held, "書き戻しは保存の間、永続化の排他を保持する");
        });

        assert!(store.inner.values.lock().unwrap().is_empty());
        assert_eq!(read(&cache, &store.inner), None);
    }

    // Given: 保存の途中で止まっている書き戻しの値に対し、別のリクエストの認証拒否が届く
    // When: 保存がセッション不在で終わる
    // Then: 拒否済みの値を返さず、エラーになる
    #[test]
    fn a_rejection_during_a_write_back_stops_the_value_being_served() {
        let (store, cache, entered, release) = unsaved_with_gated_store(Some(no_session()));
        // The write-back fails with the session gone, and the read that follows finds it gone too.
        store.inner.outage(1);

        thread::scope(|scope| {
            let reader = scope.spawn(|| cache.read(&store, "claude"));
            entered.recv().unwrap();
            cache.reject_matching(|_| true);
            release.send(()).unwrap();

            assert!(reader.join().unwrap().is_err());
        });
    }

    #[test]
    fn a_rejection_during_a_successful_write_back_is_not_returned_by_that_read() {
        let (store, cache, entered, release) = unsaved_with_gated_store(None);

        thread::scope(|scope| {
            let reader = scope.spawn(|| cache.read(&store, "claude"));
            entered.recv().unwrap();
            cache.reject_matching(|secret| secret.expose() == "rotated");
            release.send(()).unwrap();

            assert!(reader.join().unwrap().unwrap().is_none());
        });
    }

    // Given: 回転後の値を保持している / When: 通常の保存が失敗する
    // Then: 保持した値は残り、復旧後の最初の読み取りで保存される。失敗したログイン値は保持しない
    #[test]
    fn a_failed_ordinary_write_keeps_the_unsaved_refresh_result() {
        let (store, cache) = primed("old");
        store.fail_sets(no_session());
        cache
            .write_refreshed(
                &store,
                "claude",
                &Secret::from("rotated".to_owned()),
                cache.epoch(),
            )
            .unwrap();
        store.fail_sets(no_session());
        cache
            .write(&store, "claude", &Secret::from("login".to_owned()))
            .unwrap_err();

        store.outage(1);
        assert_eq!(read(&cache, &store).as_deref(), Some("rotated"));
        assert_eq!(read(&cache, &store).as_deref(), Some("rotated"));
        assert_eq!(store.values.lock().unwrap()["claude"].expose(), "rotated");
    }

    // Given: refresh の開始後に成功した削除・置換 / When: その結果を保存しようとする
    // Then: 保存も保持もせず、古い結果は成功として返らない。置換した値は残る
    #[test]
    fn a_refresh_that_started_before_a_successful_change_is_superseded() {
        let rotated = || Secret::from("rotated".to_owned());
        for session_gone in [false, true] {
            let (store, cache) = primed("old");
            let epoch = cache.epoch();
            cache.exclusive(|| store.delete("claude")).unwrap();
            if session_gone {
                store.fail_sets(no_session());
            }
            assert!(matches!(
                cache.write_refreshed(&store, "claude", &rotated(), epoch),
                Ok(Refreshed::Superseded)
            ));
            assert!(store.values.lock().unwrap().is_empty());
            assert!(!cache.state().unsaved && cache.state().value.is_none());
        }

        let (store, cache) = primed("old");
        let epoch = cache.epoch();
        cache
            .write(&store, "claude", &Secret::from("login".to_owned()))
            .unwrap();
        assert!(matches!(
            cache.write_refreshed(&store, "claude", &rotated(), epoch),
            Ok(Refreshed::Superseded)
        ));
        store.outage(1);
        assert_eq!(read(&cache, &store).as_deref(), Some("login"));
    }

    // Given: refresh の開始後に失敗した削除・置換 / When: refresh の結果を保存しようとする
    // Then: 失敗した変更は何も無効にせず、結果は保存される
    #[test]
    fn a_failed_change_does_not_supersede_a_refresh() {
        let (store, cache) = primed("old");
        let epoch = cache.epoch();
        cache
            .exclusive(|| Err::<(), _>(CredentialError::KeychainLocked))
            .unwrap_err();
        store.fail_sets(CredentialError::KeychainLocked);
        cache
            .write(&store, "claude", &Secret::from("login".to_owned()))
            .unwrap_err();

        assert!(matches!(
            cache.write_refreshed(&store, "claude", &Secret::from("rotated".to_owned()), epoch),
            Ok(Refreshed::Saved)
        ));
        assert_eq!(store.values.lock().unwrap()["claude"].expose(), "rotated");
    }

    // Given: 通常の書き込み（ログイン・キー編集）/ When: セッション不在で保存できない
    // Then: 成功とせず、未保存の値を保持しない
    #[test]
    fn an_ordinary_write_that_cannot_be_stored_is_an_error_and_keeps_nothing() {
        let store = ScriptedStore::default();
        let cache = SecretCache::default();
        store.fail_sets(no_session());

        let error = cache
            .write(&store, "claude", &Secret::from("login".to_owned()))
            .unwrap_err();

        assert!(matches!(
            error,
            CredentialError::KeychainSessionUnavailable { .. }
        ));
        assert!(!cache.state().unsaved);
        assert!(cache.state().value.is_none());
    }

    // Given: キャッシュ済みの値 / When: 外部の更新・削除を forget する / Then: 破棄済みの値は使われない
    #[test]
    fn forget_drops_the_cached_value() {
        let (store, cache) = primed("v1");
        cache.forget();
        store.outage(1);

        assert!(cache.read(&store, "claude").is_err());
    }

    // Given: 認証エラーで拒否された値 / When: keyring が同じ値を返し続け、その後セッション不在
    // Then: 同じ値はフォールバックに使われない。別の値が読めた・書けた後は再び使える
    #[test]
    fn a_rejected_value_is_not_served_again_until_it_changes() {
        let (store, cache) = primed("rejected");
        cache.reject_matching(|_| true);

        assert_eq!(read(&cache, &store).as_deref(), Some("rejected"));
        store.outage(1);
        assert!(cache.read(&store, "claude").is_err());

        store.put("claude", "rotated");
        assert_eq!(read(&cache, &store).as_deref(), Some("rotated"));
        store.outage(1);
        assert_eq!(read(&cache, &store).as_deref(), Some("rotated"));

        cache.reject_matching(|_| true);
        cache
            .write(&store, "claude", &Secret::from("rejected".to_owned()))
            .unwrap();
        store.outage(1);
        assert_eq!(read(&cache, &store).as_deref(), Some("rejected"));
    }

    // Given: キャッシュ済みの値 / When: keyring が生きていて外部で値が変わった
    // Then: キャッシュより keyring の最新値を返す
    #[test]
    fn live_store_value_wins_over_the_cache() {
        let (store, cache) = primed("v1");
        store.put("claude", "v2");

        assert_eq!(read(&cache, &store).as_deref(), Some("v2"));
    }

    // Given: 読み取り中に書き込み・削除・拒否が起きた / When: 古い読み取り結果を反映する
    // Then: 新しい状態を上書きしない（削除済みの値が復活しない）
    #[test]
    fn an_older_read_never_overwrites_newer_state() {
        let cache = SecretCache::default();
        let stale = Secret::from("old".to_owned());
        let store = ScriptedStore::default();

        let observed = cache.state().generation;
        cache
            .write(&store, "claude", &Secret::from("new".to_owned()))
            .unwrap();
        cache.remember(Some(&stale), observed);
        assert_eq!(cache.state().value.as_ref().unwrap().expose(), "new");

        let observed = cache.state().generation;
        cache.forget();
        cache.remember(Some(&stale), observed);
        assert!(cache.state().value.is_none());
    }

    // Given: キャッシュ済みの値と、別の（すでに置き換わった）値に対する拒否 / When: 拒否を通知する
    // Then: 一致しない場合は新しい値を捨てない
    #[test]
    fn a_rejection_of_an_older_value_keeps_the_newer_cached_value() {
        let (store, cache) = primed("current");

        cache.reject_matching(|secret| secret.expose() == "outdated");
        store.outage(1);

        assert_eq!(read(&cache, &store).as_deref(), Some("current"));
    }

    #[test]
    fn a_successful_write_caches_a_value_different_from_the_rejected_one() {
        let store = GatedStore {
            inner: ScriptedStore::default(),
            entered: Mutex::default(),
            release: Mutex::default(),
        };
        store.inner.put("claude", "old");
        let cache = SecretCache::default();
        assert_eq!(read(&cache, &store.inner).as_deref(), Some("old"));
        let (entered, release) = store.gate_next_set();

        thread::scope(|scope| {
            let writer =
                scope.spawn(|| cache.write(&store, "claude", &Secret::from("new".to_owned())));
            entered.recv().unwrap();
            cache.reject_matching(|secret| secret.expose() == "old");
            release.send(()).unwrap();
            writer.join().unwrap().unwrap();
        });

        store.inner.outage(1);
        assert_eq!(read(&cache, &store.inner).as_deref(), Some("new"));
    }

    #[test]
    fn a_successful_write_does_not_cache_the_rejected_value() {
        let (store, cache) = primed("rejected");
        cache.reject_matching(|secret| secret.expose() == "rejected");
        cache
            .write(&store, "claude", &Secret::from("rejected".to_owned()))
            .unwrap();

        store.outage(1);
        assert!(cache.read(&store, "claude").is_err());
    }

    struct ForgetsDuringSet<'a>(&'a SecretCache);

    impl CredentialStore for ForgetsDuringSet<'_> {
        fn get(&self, _key: &str) -> Result<Option<Secret>, CredentialError> {
            unreachable!("only writes are exercised")
        }
        fn set(&self, _key: &str, _value: &Secret) -> Result<(), CredentialError> {
            self.0.forget();
            Ok(())
        }
        fn delete(&self, _key: &str) -> Result<(), CredentialError> {
            unreachable!("only writes are exercised")
        }
    }

    // Given: 書き込み中に別の経路が値を破棄した / When: 書き込みが成功する
    // Then: その書き込みはキャッシュへ反映されない
    #[test]
    fn a_write_that_raced_with_an_invalidation_is_not_cached() {
        let cache = SecretCache::default();

        cache
            .write(
                &ForgetsDuringSet(&cache),
                "claude",
                &Secret::from("new".to_owned()),
            )
            .unwrap();

        assert!(cache.state().value.is_none());
    }

    #[test]
    fn a_write_keeps_a_value_remembered_by_a_parallel_read() {
        let store = GatedStore {
            inner: ScriptedStore::default(),
            entered: Mutex::default(),
            release: Mutex::default(),
        };
        store.inner.put("claude", "old");
        let cache = SecretCache::default();
        let (entered, release) = store.gate_next_set();

        thread::scope(|scope| {
            let writer =
                scope.spawn(|| cache.write(&store, "claude", &Secret::from("new".to_owned())));
            entered.recv().unwrap();
            cache.forget();
            store.inner.put("claude", "new");
            assert_eq!(read(&cache, &store.inner).as_deref(), Some("new"));
            release.send(()).unwrap();
            writer.join().unwrap().unwrap();
        });

        store.inner.outage(1);
        assert_eq!(read(&cache, &store.inner).as_deref(), Some("new"));
    }

    // Given: 同じ store と key / When: キャッシュを取得する
    // Then: 同じキャッシュを共有し、別の store や key とは共有しない
    #[test]
    fn caches_are_shared_per_store_and_key() {
        let first: Arc<dyn CredentialStore> = Arc::new(ScriptedStore::default());
        let second: Arc<dyn CredentialStore> = Arc::new(ScriptedStore::default());

        let a = shared_cache(&first, "claude");
        assert!(Arc::ptr_eq(&a, &shared_cache(&first, "claude")));
        assert!(!Arc::ptr_eq(&a, &shared_cache(&first, "other")));
        assert!(!Arc::ptr_eq(&a, &shared_cache(&second, "claude")));
    }
}
