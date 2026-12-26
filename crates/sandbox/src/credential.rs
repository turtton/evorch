//! 資格情報の秘匿値と永続化ストアを提供します。

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
#[cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt};

use tempfile::NamedTempFile;

use crate::error::CredentialError;

/// Asked right before each call that reaches the OS keyring; `false` stops the call.
pub type KeyringGate = Arc<dyn Fn() -> bool + Send + Sync>;

/// ログやデバッグ表示で内容を伏せる秘密値。
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret(<redacted>)")
    }
}

/// 資格情報を読み書きする同期ストア。
pub trait CredentialStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError>;
    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError>;
    fn delete(&self, key: &str) -> Result<(), CredentialError>;

    /// [`Self::get`] for a caller whose right to it can end while the call waits: once `gate`
    /// says `false` the store is not touched and the call ends as
    /// [`CredentialError::KeychainCancelled`].
    ///
    /// This default asks `gate` once, before the call. A store that waits inside a call (a
    /// queue, a lock, a reconnect) must override it and ask `gate` again after each wait, right
    /// before the effect.
    fn get_gated(&self, key: &str, gate: &KeyringGate) -> Result<Option<Secret>, CredentialError> {
        if !gate() {
            return Err(CredentialError::KeychainCancelled);
        }
        self.get(key)
    }

    /// [`Self::set`] under `gate`; see [`Self::get_gated`].
    fn set_gated(
        &self,
        key: &str,
        value: &Secret,
        gate: &KeyringGate,
    ) -> Result<(), CredentialError> {
        if !gate() {
            return Err(CredentialError::KeychainCancelled);
        }
        self.set(key, value)
    }

    /// [`Self::delete`] under `gate`; see [`Self::get_gated`].
    fn delete_gated(&self, key: &str, gate: &KeyringGate) -> Result<(), CredentialError> {
        if !gate() {
            return Err(CredentialError::KeychainCancelled);
        }
        self.delete(key)
    }
}

/// 権限を制限した JSON ファイルによる資格情報ストア。
pub struct FileCredentialStore {
    dir: PathBuf,
    path: PathBuf,
    values: RwLock<HashMap<String, String>>,
}

impl FileCredentialStore {
    #[cfg(unix)]
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, CredentialError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).map_err(io_error)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(io_error)?;
        let path = dir.join("credentials.json");
        let values = if path.exists() {
            let bytes = fs::read(&path).map_err(io_error)?;
            serde_json::from_slice(&bytes).map_err(|error| CredentialError::Malformed {
                detail: error.to_string(),
            })?
        } else {
            HashMap::new()
        };
        let store = Self {
            dir,
            path,
            values: RwLock::new(values),
        };
        if !store.path.exists() {
            store.persist(&HashMap::new())?;
        } else {
            fs::set_permissions(&store.path, fs::Permissions::from_mode(0o600))
                .map_err(io_error)?;
        }
        Ok(store)
    }

    /// Refused before anything is created: a credential file cannot be made owner-only here
    /// yet, and a secret is never written without that (ADR 0021).
    #[cfg(not(unix))]
    pub fn open(_dir: impl AsRef<Path>) -> Result<Self, CredentialError> {
        Err(CredentialError::Io {
            detail:
                "a credential file cannot be made owner-only on windows yet; nothing was written"
                    .into(),
        })
    }

    fn persist(&self, values: &HashMap<String, String>) -> Result<(), CredentialError> {
        let mut file = NamedTempFile::new_in(&self.dir).map_err(io_error)?;
        serde_json::to_writer(&mut file, values).map_err(|error| CredentialError::Io {
            detail: error.to_string(),
        })?;
        #[cfg(unix)]
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(io_error)?;
        file.persist(&self.path)
            .map_err(|error| io_error(error.error))?;
        Ok(())
    }

    fn read(
        &self,
        key: &str,
        gate: Option<&KeyringGate>,
    ) -> Result<Option<Secret>, CredentialError> {
        let values = self.values.read().map_err(lock_error)?;
        ask(gate)?;
        Ok(values.get(key).cloned().map(Secret))
    }

    /// Changes a copy, writes it, and only then lets memory see it: a failed write leaves both
    /// as they were. `gate` is asked with the write lock held.
    fn change(
        &self,
        gate: Option<&KeyringGate>,
        change: impl FnOnce(&mut HashMap<String, String>),
    ) -> Result<(), CredentialError> {
        let mut values = self.values.write().map_err(lock_error)?;
        ask(gate)?;
        let mut next = values.clone();
        change(&mut next);
        self.persist(&next)?;
        *values = next;
        Ok(())
    }
}

fn ask(gate: Option<&KeyringGate>) -> Result<(), CredentialError> {
    match gate {
        Some(gate) if !gate() => Err(CredentialError::KeychainCancelled),
        _ => Ok(()),
    }
}

impl CredentialStore for FileCredentialStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        self.read(key, None)
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        self.change(None, |values| {
            values.insert(key.to_owned(), value.expose().to_owned());
        })
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.change(None, |values| {
            values.remove(key);
        })
    }

    fn get_gated(&self, key: &str, gate: &KeyringGate) -> Result<Option<Secret>, CredentialError> {
        self.read(key, Some(gate))
    }

    fn set_gated(
        &self,
        key: &str,
        value: &Secret,
        gate: &KeyringGate,
    ) -> Result<(), CredentialError> {
        self.change(Some(gate), |values| {
            values.insert(key.to_owned(), value.expose().to_owned());
        })
    }

    fn delete_gated(&self, key: &str, gate: &KeyringGate) -> Result<(), CredentialError> {
        self.change(Some(gate), |values| {
            values.remove(key);
        })
    }
}

#[cfg(not(all(feature = "keychain", unix)))]
pub fn open_default(dir: impl AsRef<Path>) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    Ok(Arc::new(FileCredentialStore::open(dir)?))
}

#[cfg(all(feature = "keychain", unix))]
pub fn open_default(dir: impl AsRef<Path>) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    open_default_from(dir, crate::KeyringCredentialStore::probe)
}

#[cfg(all(unix, any(feature = "keychain", test)))]
fn open_default_from<T: CredentialStore + 'static>(
    dir: impl AsRef<Path>,
    open: impl FnOnce() -> Result<T, CredentialError>,
) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    match open() {
        Ok(store) => Ok(Arc::new(store)),
        Err(error) => {
            tracing::info!(%error, "資格情報サービスを利用できないためファイルへ切り替えます");
            Ok(Arc::new(FileCredentialStore::open(dir)?))
        }
    }
}

/// Whether a secret is stored under `key` where [`open_default`] on `dir` would look for it,
/// without creating or changing anything: the OS keyring is only read, and without one the
/// credential file is read if it exists.
pub fn secret_exists(dir: impl AsRef<Path>, key: &str) -> Result<bool, CredentialError> {
    #[cfg(all(feature = "keychain", unix))]
    match crate::KeyringCredentialStore::probe() {
        Ok(store) => return Ok(store.get(key)?.is_some()),
        Err(error) => {
            tracing::info!(%error, "資格情報サービスを利用できないためファイルを参照します")
        }
    }
    file_secret_exists(dir, key)
}

/// The credential file part of [`secret_exists`]: reads `dir/credentials.json`, and answers
/// `false` when the directory or the file does not exist.
pub fn file_secret_exists(dir: impl AsRef<Path>, key: &str) -> Result<bool, CredentialError> {
    let bytes = match std::fs::read(dir.as_ref().join("credentials.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_error(error)),
    };
    // Fixed words: the parser's message can quote the file, which holds secrets.
    let values: HashMap<String, String> =
        serde_json::from_slice(&bytes).map_err(|_| CredentialError::Malformed {
            detail: "credentials.json is not a map of strings".to_owned(),
        })?;
    Ok(values.contains_key(key))
}

/// [`open_keychain_only`] whose worker asks `gate` right before every call to the OS keyring (the
/// opening probe included); `false` ends that call as a cancelled request.
#[cfg(all(feature = "keychain", unix))]
pub fn open_keychain_only_gated(
    gate: KeyringGate,
) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    keychain_only_from(|| crate::KeyringCredentialStore::probe_keychain_only_gated(gate))
}

#[cfg(not(all(feature = "keychain", unix)))]
pub fn open_keychain_only_gated(
    _gate: KeyringGate,
) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    Err(no_keychain())
}

/// Explicit keychain-only entry. No directory argument and no plaintext fallback.
#[cfg(all(feature = "keychain", unix))]
pub fn open_keychain_only() -> Result<Arc<dyn CredentialStore>, CredentialError> {
    keychain_only_from(crate::KeyringCredentialStore::probe_keychain_only)
}

#[cfg(not(all(feature = "keychain", unix)))]
pub fn open_keychain_only() -> Result<Arc<dyn CredentialStore>, CredentialError> {
    Err(no_keychain())
}

/// Why a keychain-only entry has no store in this build.
#[cfg(not(all(feature = "keychain", unix)))]
fn no_keychain() -> CredentialError {
    CredentialError::KeychainUnavailable {
        detail: if cfg!(unix) {
            "keychain feature disabled"
        } else {
            "no keychain backend for windows"
        }
        .into(),
    }
}

#[cfg(all(unix, any(feature = "keychain", test)))]
fn keychain_only_from<T: CredentialStore + 'static>(
    open: impl FnOnce() -> Result<T, CredentialError>,
) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    open().map(|store| Arc::new(store) as Arc<dyn CredentialStore>)
}

fn io_error(error: std::io::Error) -> CredentialError {
    CredentialError::Io {
        detail: error.to_string(),
    }
}

fn lock_error<T>(error: std::sync::PoisonError<T>) -> CredentialError {
    CredentialError::Io {
        detail: error.to_string(),
    }
}

#[cfg(all(test, not(unix)))]
mod refused_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    // Given: a platform without a keychain backend / When: the keychain-only entries are used /
    // Then: each reports the keychain unavailable and the gate is never asked.
    #[test]
    fn keychain_only_entries_are_unavailable_and_never_ask_the_gate() {
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&asked);
        let gate: KeyringGate = Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            true
        });
        assert!(matches!(
            open_keychain_only_gated(gate),
            Err(CredentialError::KeychainUnavailable { .. })
        ));
        assert!(matches!(
            open_keychain_only(),
            Err(CredentialError::KeychainUnavailable { .. })
        ));
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    // Given: a directory that does not exist / When: the file store and the default store are
    // opened on it / Then: both are refused and nothing is created.
    #[test]
    fn the_file_store_is_refused_before_anything_is_created() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("credentials");
        assert!(matches!(
            FileCredentialStore::open(&dir),
            Err(CredentialError::Io { .. })
        ));
        assert!(matches!(
            open_default(&dir),
            Err(CredentialError::Io { .. })
        ));
        assert!(!dir.exists());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::MetadataExt};

    use tempfile::tempdir;

    use super::*;

    // Given: ファイルなし / key なし / key あり / When: 存在確認 / Then: 何も作らず答える
    #[test]
    fn file_secret_exists_reads_without_creating_anything() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("credentials");
        assert!(!file_secret_exists(&dir, "token").unwrap());
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        assert!(!file_secret_exists(&dir, "token").unwrap());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        let store = FileCredentialStore::open(&dir).unwrap();
        assert!(!file_secret_exists(&dir, "token").unwrap());
        store
            .set("token", &Secret::from("secret".to_owned()))
            .unwrap();
        assert!(file_secret_exists(&dir, "token").unwrap());
        assert!(!file_secret_exists(&dir, "other").unwrap());
    }

    #[test]
    fn keychain_failure_never_falls_back_to_file() {
        // The same fake failure triggers legacy fallback, but not MCP's factory.
        let dir = tempdir().unwrap();
        let result =
            keychain_only_from::<FileCredentialStore>(|| Err(CredentialError::KeychainLocked));
        assert!(matches!(result, Err(CredentialError::KeychainLocked)));
        assert!(!dir.path().join("credentials.json").exists());
        let store = open_default_from::<FileCredentialStore>(dir.path(), || {
            Err(CredentialError::KeychainLocked)
        })
        .unwrap();
        assert!(store.get("missing").unwrap().is_none());
        assert!(dir.path().join("credentials.json").exists());
    }

    #[test]
    fn failed_set_preserves_memory_and_disk() {
        // Given: a persisted store whose directory is temporarily moved away.
        let parent = tempdir().expect("temporary directory");
        let dir = parent.path().join("store");
        let backup = parent.path().join("backup");
        let store = FileCredentialStore::open(&dir).expect("store");
        let previous = Secret::from("previous".to_owned());
        store.set("existing", &previous).expect("seed");
        fs::rename(&dir, &backup).expect("move store directory");
        // When: inserting or replacing a secret cannot be persisted.
        for key in ["new", "existing"] {
            assert!(
                store
                    .set(key, &Secret::from("sentinel-access-abc".to_owned()))
                    .is_err()
            );
        }
        fs::rename(&backup, &dir).expect("restore persisted directory");
        // Then: both readers still observe only the committed values.
        let reopened = FileCredentialStore::open(&dir).expect("reopen");
        for reader in [&store, &reopened] {
            assert_eq!(reader.get("new").expect("get"), None);
            assert_eq!(reader.get("existing").expect("get"), Some(previous.clone()));
        }
    }

    // Given: a file store holding a key / When: the three gated calls run under an open and then
    // a closed gate / Then: the gate is asked with the store's lock held, a closed gate changes
    // neither memory nor disk, and an ungated write of another thread is kept.
    #[test]
    fn gated_file_calls_ask_the_gate_under_the_lock() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir = tempdir().expect("temporary directory");
        let store = Arc::new(FileCredentialStore::open(dir.path()).expect("store"));
        let live = Arc::new(AtomicBool::new(true));
        let asked_locked = Arc::new(AtomicUsize::new(0));
        let gate: KeyringGate = {
            let (store, live, asked_locked) = (store.clone(), live.clone(), asked_locked.clone());
            Arc::new(move || {
                // Held by the asking call, so no writer can get in between the answer and the
                // effect.
                assert!(store.values.try_write().is_err());
                asked_locked.fetch_add(1, Ordering::SeqCst);
                live.load(Ordering::SeqCst)
            })
        };
        let value = Secret::from("kept-value".to_owned());

        store.set_gated("token", &value, &gate).expect("set");
        assert_eq!(
            store.get_gated("token", &gate).expect("get"),
            Some(value.clone())
        );
        store.delete_gated("token", &gate).expect("delete");
        assert_eq!(store.get("token").expect("get"), None);
        store.set_gated("token", &value, &gate).expect("set again");
        assert_eq!(asked_locked.load(Ordering::SeqCst), 4);

        live.store(false, Ordering::SeqCst);
        let before = fs::read(dir.path().join("credentials.json")).expect("file");
        let refused = [
            store.set_gated("token", &Secret::from("late-value".to_owned()), &gate),
            store.set_gated("new", &value, &gate),
            store.delete_gated("token", &gate),
            store.get_gated("token", &gate).map(|_| ()),
        ];
        for outcome in refused {
            assert!(matches!(outcome, Err(CredentialError::KeychainCancelled)));
        }
        assert_eq!(asked_locked.load(Ordering::SeqCst), 8);
        assert_eq!(store.get("token").expect("get"), Some(value.clone()));
        assert_eq!(store.get("new").expect("get"), None);
        assert_eq!(
            fs::read(dir.path().join("credentials.json")).expect("file"),
            before
        );

        std::thread::scope(|scope| {
            scope
                .spawn(|| store.set("other", &value))
                .join()
                .expect("thread")
                .expect("an ungated write");
        });
        let reopened = FileCredentialStore::open(dir.path()).expect("reopen");
        assert_eq!(reopened.get("other").expect("get"), Some(value.clone()));
        assert_eq!(reopened.get("token").expect("get"), Some(value));
    }

    // Given: a persisted key and a directory that cannot be written / When: it is deleted, with
    // and without a gate / Then: the delete fails and neither memory nor disk forgets the key.
    #[test]
    fn failed_delete_preserves_memory_and_disk() {
        let parent = tempdir().expect("temporary directory");
        let dir = parent.path().join("store");
        let backup = parent.path().join("backup");
        let store = FileCredentialStore::open(&dir).expect("store");
        let value = Secret::from("previous".to_owned());
        store.set("existing", &value).expect("seed");
        fs::rename(&dir, &backup).expect("move store directory");
        let gate: KeyringGate = Arc::new(|| true);
        assert!(store.delete("existing").is_err());
        assert!(store.delete_gated("existing", &gate).is_err());
        fs::rename(&backup, &dir).expect("restore persisted directory");

        assert_eq!(store.get("existing").expect("get"), Some(value.clone()));
        store.set("another", &value).expect("another write");
        let reopened = FileCredentialStore::open(&dir).expect("reopen");
        assert_eq!(reopened.get("existing").expect("get"), Some(value));
    }

    // Given: 空のファイルストア / When: 設定・取得・削除 / Then: 値のライフサイクルが保存される
    #[test]
    fn round_trip_set_get_delete() {
        let dir = tempdir().expect("一時ディレクトリを作成できるはずです");
        let store = FileCredentialStore::open(dir.path()).expect("ストアを開けるはずです");
        store
            .set("token", &Secret::from("secret".to_owned()))
            .expect("設定できるはずです");
        assert_eq!(
            store
                .get("token")
                .expect("取得できるはずです")
                .expect("値があるはずです")
                .expose(),
            "secret"
        );
        store.delete("token").expect("削除できるはずです");
        assert!(store.get("token").expect("取得できるはずです").is_none());
    }

    // Given: 未登録キー / When: 取得 / Then: 値なしを返す
    #[test]
    fn unknown_key_returns_none() {
        let dir = tempdir().expect("一時ディレクトリを作成できるはずです");
        let store = FileCredentialStore::open(dir.path()).expect("ストアを開けるはずです");
        assert!(store.get("missing").expect("取得できるはずです").is_none());
    }

    // Given: 新規ストア / When: ファイル情報を確認 / Then: ディレクトリとファイルの権限が制限される
    #[test]
    fn permissions_are_restricted() {
        let parent = tempdir().expect("一時ディレクトリを作成できるはずです");
        let dir = parent.path().join("credentials");
        FileCredentialStore::open(&dir).expect("ストアを開けるはずです");
        assert_eq!(
            fs::metadata(&dir).expect("情報を取得できるはずです").mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(dir.join("credentials.json"))
                .expect("情報を取得できるはずです")
                .mode()
                & 0o777,
            0o600
        );
    }

    // Given: 不正な JSON ファイル / When: ストアを開く / Then: 破損エラーになる
    #[test]
    fn malformed_file_is_rejected() {
        let dir = tempdir().expect("一時ディレクトリを作成できるはずです");
        fs::write(dir.path().join("credentials.json"), b"{")
            .expect("不正な fixture を書けるはずです");
        assert!(matches!(
            FileCredentialStore::open(dir.path()),
            Err(CredentialError::Malformed { .. })
        ));
    }

    // Given: 秘密値 / When: Debug 表示 / Then: 内容が伏せられる
    #[test]
    fn secret_debug_is_redacted() {
        assert_eq!(
            format!("{:?}", Secret::from("visible-never".to_owned())),
            "Secret(<redacted>)"
        );
    }

    // Given: 保存済みストア / When: 再度開く / Then: 値が永続化されている
    #[test]
    fn reopen_preserves_values() {
        let dir = tempdir().expect("一時ディレクトリを作成できるはずです");
        FileCredentialStore::open(dir.path())
            .expect("ストアを開けるはずです")
            .set("token", &Secret::from("persisted".to_owned()))
            .expect("設定できるはずです");
        let reopened = FileCredentialStore::open(dir.path()).expect("再度開けるはずです");
        assert_eq!(
            reopened
                .get("token")
                .expect("取得できるはずです")
                .expect("値があるはずです")
                .expose(),
            "persisted"
        );
    }
}
