//! The persisted ledger of generations and policy versions issued for Discord bindings
//! (ADR 0047 §1). It is a small file next to the host's other state: what was issued must
//! survive a restart, or an old reference could match a value issued again.
//!
//! A file that cannot be read or parsed is an error, never an empty ledger: starting
//! from nothing would issue values that already exist.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use config::{DiscordBinding, DiscordConfig, DiscordEpochLedger, DiscordEpochs};

#[derive(Debug, thiserror::Error)]
pub enum EpochStoreError {
    #[error("the Discord epoch ledger cannot be read")]
    Unreadable,
    #[error("the Discord epoch ledger cannot be saved")]
    NotSaved,
}

pub struct DiscordEpochStore {
    path: PathBuf,
    ledger: Mutex<DiscordEpochLedger>,
}

impl DiscordEpochStore {
    /// A missing file is a ledger that has issued nothing yet.
    ///
    /// # Errors
    /// [`EpochStoreError::Unreadable`] for a file that exists but cannot be used.
    pub fn open(path: PathBuf) -> Result<Self, EpochStoreError> {
        let ledger = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| EpochStoreError::Unreadable)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                DiscordEpochLedger::default()
            }
            Err(_) => return Err(EpochStoreError::Unreadable),
        };
        Ok(Self {
            path,
            ledger: Mutex::new(ledger),
        })
    }

    /// Record what `config` holds now. The file is replaced before the new values are
    /// visible, so a value that was handed out is always one that was saved.
    ///
    /// # Errors
    /// [`EpochStoreError::NotSaved`]; the values issued before stay as they were.
    pub fn observe(&self, config: &DiscordConfig) -> Result<(), EpochStoreError> {
        let mut current = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = current.clone();
        if !next.observe(config) {
            return Ok(());
        }
        self.save(&next)?;
        *current = next;
        Ok(())
    }

    pub fn epochs(&self, binding: &DiscordBinding) -> Option<DiscordEpochs> {
        self.snapshot().epochs(binding)
    }

    pub fn snapshot(&self) -> DiscordEpochLedger {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn save(&self, ledger: &DiscordEpochLedger) -> Result<(), EpochStoreError> {
        let bytes = serde_json::to_vec(ledger).map_err(|_| EpochStoreError::NotSaved)?;
        let staged = self.path.with_extension("tmp");
        let write = || -> std::io::Result<()> {
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::File::create(&staged)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&staged, &self.path)
        };
        write().map_err(|_| {
            let _ = std::fs::remove_file(&staged);
            EpochStoreError::NotSaved
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use config::{DiscordCredentialKind, DiscordCredentialRef, DiscordId};

    use super::*;

    fn binding(thread: &str) -> DiscordBinding {
        DiscordBinding {
            enabled: true,
            project_root: "/work/project".into(),
            guild_id: DiscordId::try_from("100").unwrap(),
            channel_id: DiscordId::try_from("200").unwrap(),
            bot_user_id: DiscordId::try_from("300").unwrap(),
            intake_thread: thread.into(),
            credential: DiscordCredentialRef {
                kind: DiscordCredentialKind::Keyring,
                service: "evorch".into(),
                account: "discord".into(),
            },
            content_disclosure_confirmed: true,
            auto_reply: false,
            users: BTreeMap::new(),
            roles: BTreeMap::new(),
        }
    }

    fn config_of(binding: &DiscordBinding) -> DiscordConfig {
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), binding.clone());
        config
    }

    #[test]
    fn issued_values_survive_a_restart_and_never_repeat_after_a_b_a() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("discord-epochs.json");
        let a = binding("thread-a");
        let b = binding("thread-b");
        let first = {
            let store = DiscordEpochStore::open(path.clone()).unwrap();
            store.observe(&config_of(&a)).unwrap();
            let first = store.epochs(&a).unwrap();
            store.observe(&config_of(&b)).unwrap();
            assert_eq!(store.epochs(&a), None);
            first
        };
        let store = DiscordEpochStore::open(path).unwrap();
        store.observe(&config_of(&a)).unwrap();
        let again = store.epochs(&a).unwrap();
        assert!(again.generation > first.generation);
        assert_ne!(again.policy, first.policy);
    }

    #[test]
    fn a_removal_is_saved_so_the_same_binding_registered_again_is_new_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("discord-epochs.json");
        let a = binding("thread-a");
        let first = {
            let store = DiscordEpochStore::open(path.clone()).unwrap();
            store.observe(&config_of(&a)).unwrap();
            let first = store.epochs(&a).unwrap();
            store.observe(&DiscordConfig::default()).unwrap();
            assert_eq!(store.epochs(&a), None);
            first
        };
        let store = DiscordEpochStore::open(path.clone()).unwrap();
        assert_eq!(store.epochs(&a), None);
        store.observe(&config_of(&a)).unwrap();
        let again = store.epochs(&a).unwrap();
        assert!(again.generation > first.generation);
        assert!(again.policy > first.policy);

        // The same holds when the binding only moved to another channel and came back.
        let mut elsewhere = binding("thread-a");
        elsewhere.channel_id = DiscordId::try_from("999").unwrap();
        store.observe(&config_of(&elsewhere)).unwrap();
        drop(store);
        let store = DiscordEpochStore::open(path).unwrap();
        store.observe(&config_of(&a)).unwrap();
        let back = store.epochs(&a).unwrap();
        assert!(back.generation > again.generation);
        assert!(back.policy > again.policy);
    }

    #[test]
    fn an_unusable_file_is_an_error_not_an_empty_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("discord-epochs.json");
        std::fs::write(&path, b"not json").unwrap();
        assert!(matches!(
            DiscordEpochStore::open(path.clone()),
            Err(EpochStoreError::Unreadable)
        ));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            DiscordEpochStore::open(path),
            Err(EpochStoreError::Unreadable)
        ));
    }

    #[test]
    fn a_failed_save_issues_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("epochs.json");
        let store = DiscordEpochStore::open(path.clone()).unwrap();
        // The staging file cannot be created where a directory already stands.
        std::fs::create_dir(path.with_extension("tmp")).unwrap();
        let a = binding("thread-a");
        assert!(matches!(
            store.observe(&config_of(&a)),
            Err(EpochStoreError::NotSaved)
        ));
        assert_eq!(store.epochs(&a), None);
    }
}
