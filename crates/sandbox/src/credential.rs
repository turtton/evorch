//! 資格情報の秘匿値と永続化ストアを提供します。

use std::{
    collections::HashMap,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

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
}

/// 権限を制限した JSON ファイルによる資格情報ストア。
pub struct FileCredentialStore {
    dir: PathBuf,
    path: PathBuf,
    values: RwLock<HashMap<String, String>>,
}

impl FileCredentialStore {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, CredentialError> {
        let dir = dir.as_ref().to_path_buf();
        #[cfg(windows)]
        let _pin = {
            windows_security::ensure_private(&dir).map_err(io_error)?;
            windows_security::open_private(&dir).map_err(io_error)?
        };
        #[cfg(unix)]
        fs::create_dir_all(&dir).map_err(io_error)?;
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(io_error)?;
        let path = dir.join("credentials.json");
        let values = if path.exists() {
            #[cfg(windows)]
            let bytes = {
                use std::{io::Read, os::windows::fs::OpenOptionsExt};
                let mut file = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(
                        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
                    )
                    .open(&path)
                    .map_err(io_error)?;
                windows_security::validate_private_file(&file).map_err(io_error)?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).map_err(io_error)?;
                bytes
            };
            #[cfg(unix)]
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
            #[cfg(unix)]
            fs::set_permissions(&store.path, fs::Permissions::from_mode(0o600))
                .map_err(io_error)?;
        }
        Ok(store)
    }

    fn persist(&self, values: &HashMap<String, String>) -> Result<(), CredentialError> {
        #[cfg(windows)]
        let _pin = windows_security::open_private(&self.dir).map_err(io_error)?;
        let mut file = crate::private_temp_file(&self.dir).map_err(io_error)?;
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
}

impl CredentialStore for FileCredentialStore {
    fn get(&self, key: &str) -> Result<Option<Secret>, CredentialError> {
        let values = self.values.read().map_err(lock_error)?;
        Ok(values.get(key).cloned().map(Secret::from))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), CredentialError> {
        let mut values = self.values.write().map_err(lock_error)?;
        let mut next = values.clone();
        next.insert(key.to_owned(), value.expose().to_owned());
        self.persist(&next)?;
        *values = next;
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        let mut values = self.values.write().map_err(lock_error)?;
        values.remove(key);
        self.persist(&values)
    }
}

#[cfg(not(feature = "keychain"))]
pub fn open_default(dir: impl AsRef<Path>) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    Ok(Arc::new(FileCredentialStore::open(dir)?))
}

#[cfg(feature = "keychain")]
pub fn open_default(dir: impl AsRef<Path>) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    open_default_from(dir, crate::KeyringCredentialStore::probe)
}

#[cfg(any(feature = "keychain", test))]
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

/// [`open_keychain_only`] whose worker asks `gate` right before every call to the OS keyring (the
/// opening probe included); `false` ends that call as a cancelled request.
#[cfg(feature = "keychain")]
pub fn open_keychain_only_gated(
    gate: KeyringGate,
) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    keychain_only_from(|| crate::KeyringCredentialStore::probe_keychain_only_gated(gate))
}

#[cfg(not(feature = "keychain"))]
pub fn open_keychain_only_gated(
    _gate: KeyringGate,
) -> Result<Arc<dyn CredentialStore>, CredentialError> {
    Err(CredentialError::KeychainUnavailable {
        detail: "keychain feature disabled".into(),
    })
}

/// Explicit keychain-only entry. No directory argument and no plaintext fallback.
#[cfg(feature = "keychain")]
pub fn open_keychain_only() -> Result<Arc<dyn CredentialStore>, CredentialError> {
    keychain_only_from(crate::KeyringCredentialStore::probe_keychain_only)
}

#[cfg(not(feature = "keychain"))]
pub fn open_keychain_only() -> Result<Arc<dyn CredentialStore>, CredentialError> {
    Err(CredentialError::KeychainUnavailable {
        detail: "keychain feature disabled".into(),
    })
}

#[cfg(any(feature = "keychain", test))]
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

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn keychain_failure_never_falls_back_to_file() {
        // The same fake failure triggers legacy fallback, but not MCP's factory.
        let dir = tempdir().unwrap();
        let result =
            keychain_only_from::<FileCredentialStore>(|| Err(CredentialError::KeychainLocked));
        assert!(matches!(result, Err(CredentialError::KeychainLocked)));
        assert!(!dir.path().join("store").join("credentials.json").exists());
        let store = open_default_from::<FileCredentialStore>(dir.path().join("store"), || {
            Err(CredentialError::KeychainLocked)
        })
        .unwrap();
        assert!(store.get("missing").unwrap().is_none());
        assert!(dir.path().join("store").join("credentials.json").exists());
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

    // Given: 空のファイルストア / When: 設定・取得・削除 / Then: 値のライフサイクルが保存される
    #[test]
    fn round_trip_set_get_delete() {
        let dir = tempdir().expect("一時ディレクトリを作成できるはずです");
        let store =
            FileCredentialStore::open(dir.path().join("store")).expect("ストアを開けるはずです");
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
        let store =
            FileCredentialStore::open(dir.path().join("store")).expect("ストアを開けるはずです");
        assert!(store.get("missing").expect("取得できるはずです").is_none());
    }

    // Given: 新規ストア / When: ファイル情報を確認 / Then: ディレクトリとファイルの権限が制限される
    #[cfg(unix)]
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
        FileCredentialStore::open(dir.path().join("store")).unwrap();
        fs::write(dir.path().join("store").join("credentials.json"), b"{")
            .expect("不正な fixture を書けるはずです");
        assert!(matches!(
            FileCredentialStore::open(dir.path().join("store")),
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
        FileCredentialStore::open(dir.path().join("store"))
            .expect("ストアを開けるはずです")
            .set("token", &Secret::from("persisted".to_owned()))
            .expect("設定できるはずです");
        let reopened =
            FileCredentialStore::open(dir.path().join("store")).expect("再度開けるはずです");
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
