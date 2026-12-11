//! Serializes one credential key's writers across tasks and across processes.
//!
//! In-process, a keyed async mutex; across processes, an advisory file lock under a lock
//! directory that the application supplies. Nothing here blocks an executor thread: the file is
//! opened and polled with `try_lock` on the blocking pool, and the wait is bounded.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::Instant;

/// How often a held file lock is polled while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The lock could not be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LockError {
    /// Another holder kept the lock past the wait limit.
    #[error("credential lock wait timed out")]
    Timeout,
    /// The lock file could not be opened or locked.
    #[error("credential lock is unavailable")]
    Unavailable,
}

/// Holds one key's lock until dropped.
pub struct AccountLock {
    _process: OwnedMutexGuard<()>,
    _file: Option<File>,
}

/// The lock file of `key` under `dir`: `codex-<first 16 hex of sha256(key)>.lock`.
#[must_use]
pub fn lock_path(dir: &Path, key: &str) -> PathBuf {
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    dir.join(format!("codex-{hex}.lock"))
}

fn process_mutex(key: &str) -> Arc<AsyncMutex<()>> {
    type Locks = BTreeMap<String, Weak<AsyncMutex<()>>>;
    static LOCKS: OnceLock<Mutex<Locks>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(AsyncMutex::new(()));
    locks.insert(key.to_owned(), Arc::downgrade(&lock));
    lock
}

/// Takes the lock of `key`, waiting at most `wait` in total.
///
/// Without `dir` only the in-process mutex is taken.
///
/// # Errors
/// [`LockError::Timeout`] when the wait limit passes, [`LockError::Unavailable`] when the lock
/// file cannot be used.
pub async fn acquire(
    key: &str,
    dir: Option<&Path>,
    wait: Duration,
) -> Result<AccountLock, LockError> {
    let deadline = Instant::now() + wait;
    let process = tokio::time::timeout_at(deadline, process_mutex(key).lock_owned())
        .await
        .map_err(|_| LockError::Timeout)?;
    let Some(dir) = dir else {
        return Ok(AccountLock {
            _process: process,
            _file: None,
        });
    };
    let path = lock_path(dir, key);
    loop {
        let attempt = path.clone();
        let outcome = tokio::task::spawn_blocking(move || try_lock_file(&attempt))
            .await
            .map_err(|_| LockError::Unavailable)??;
        if let Some(file) = outcome {
            return Ok(AccountLock {
                _process: process,
                _file: Some(file),
            });
        }
        if Instant::now() + POLL_INTERVAL > deadline {
            return Err(LockError::Timeout);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn try_lock_file(path: &Path) -> Result<Option<File>, LockError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| LockError::Unavailable)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| LockError::Unavailable)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(_)) => Err(LockError::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: two keys / When: lock_path / Then: distinct stable names under the directory
    #[test]
    fn lock_path_is_keyed_and_stable() {
        let dir = Path::new("/locks");
        let a = lock_path(dir, "codex-a");
        assert_eq!(a, lock_path(dir, "codex-a"));
        assert_ne!(a, lock_path(dir, "codex-b"));
        let name = a.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            name.starts_with("codex-") && name.ends_with(".lock"),
            "{name}"
        );
        assert_eq!(name.len(), "codex-".len() + 16 + ".lock".len());
    }

    // Given: a held lock / When: another acquire for the same key with a short wait / Then: it times out, then succeeds after release
    #[tokio::test]
    async fn a_second_holder_waits_a_bounded_time() {
        let dir = tempfile::tempdir().unwrap();
        let first = acquire("k", Some(dir.path()), Duration::from_secs(1))
            .await
            .unwrap();
        let err = acquire("k", Some(dir.path()), Duration::from_millis(120))
            .await
            .err();
        assert_eq!(err, Some(LockError::Timeout));
        drop(first);
        acquire("k", Some(dir.path()), Duration::from_secs(1))
            .await
            .unwrap();
    }

    // Given: no lock directory / When: acquired twice / Then: the in-process mutex alone serializes them
    #[tokio::test]
    async fn without_a_directory_only_the_process_mutex_is_used() {
        let first = acquire("only-process", None, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(
            acquire("only-process", None, Duration::from_millis(50))
                .await
                .err(),
            Some(LockError::Timeout)
        );
        drop(first);
        acquire("only-process", None, Duration::from_secs(1))
            .await
            .unwrap();
    }

    // Given: two different keys / When: both held / Then: they do not block each other
    #[tokio::test]
    async fn different_keys_do_not_contend() {
        let dir = tempfile::tempdir().unwrap();
        let _a = acquire("a", Some(dir.path()), Duration::from_secs(1))
            .await
            .unwrap();
        let _b = acquire("b", Some(dir.path()), Duration::from_secs(1))
            .await
            .unwrap();
    }
}
