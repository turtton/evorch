//! The persisted ledger of generations and policy versions issued for Discord bindings
//! (ADR 0047 §1, ADR 0049 §1). It is a small file next to the host's other state: what was
//! issued must survive a restart, or an old reference could match a value issued again.
//!
//! A file that cannot be read or parsed, that is of another layout, or that is older than
//! what storage holds, is an error, never an empty ledger: starting from nothing would issue
//! values that already exist. Discord then stays closed, with the reason and the way to
//! recover shown (ADR 0049 §6); nothing else of the host is held back. A file that is simply
//! missing is a ledger made again: its counters start above everything storage still holds a
//! trace of, and what storage holds under those values is marked as having lost its position.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use config::{DiscordBinding, DiscordConfig, DiscordEpochLedger, DiscordEpochs, IntakeGeneration};

#[derive(Debug, thiserror::Error)]
pub enum EpochStoreError {
    #[error("the Discord epoch ledger cannot be read")]
    Unreadable,
    #[error("the Discord epoch ledger is of a layout this build does not read")]
    OtherLayout,
    #[error("the Discord epoch ledger is older than the records evorch holds")]
    Behind,
    #[error("the Discord epoch ledger cannot be saved")]
    NotSaved,
}

impl EpochStoreError {
    /// What the owner does about it; it names no path content and no secret.
    pub const fn recovery(&self) -> &'static str {
        match self {
            Self::NotSaved => {
                "Discord stays closed. Free space or permissions for evorch's state directory, then restart evorch."
            }
            Self::Unreadable | Self::OtherLayout | Self::Behind => {
                "Discord stays closed and its earlier intake thread cannot be continued. First create a new dedicated thread in the same project and save it as the binding's intake thread; then stop evorch, move discord-epochs.json out of evorch's configuration directory (or delete it) and start it again: Discord then reconnects as new connections, the positions it held are not assumed delivered and the sync is shown as incomplete."
            }
        }
    }
}

/// What storage still holds a trace of: a ledger must issue above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageHighWater {
    pub generation: u64,
    pub policy: u64,
}

pub struct DiscordEpochStore {
    path: PathBuf,
    ledger: Mutex<DiscordEpochLedger>,
}

fn fresh_era() -> u64 {
    let bytes = uuid::Uuid::new_v4().as_u128().to_le_bytes();
    let mut half = [0_u8; 8];
    half.copy_from_slice(&bytes[..8]);
    // Zero is not an era; the ledger would take it as one.
    u64::from_le_bytes(half).max(1)
}

impl DiscordEpochStore {
    /// A missing file is a ledger made again over what storage holds (see the module docs).
    ///
    /// # Errors
    /// [`EpochStoreError::Unreadable`] for a file that exists but cannot be used,
    /// [`EpochStoreError::OtherLayout`] for one an earlier build wrote and
    /// [`EpochStoreError::Behind`] for one that has not issued what storage holds.
    pub fn open(path: PathBuf, high_water: StorageHighWater) -> Result<Self, EpochStoreError> {
        let ledger = match std::fs::read(&path) {
            Ok(bytes) => {
                let value: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|_| EpochStoreError::Unreadable)?;
                let ledger: DiscordEpochLedger =
                    serde_json::from_value(value).map_err(|_| EpochStoreError::OtherLayout)?;
                if ledger.behind(high_water.generation, high_water.policy) {
                    return Err(EpochStoreError::Behind);
                }
                ledger
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if high_water == StorageHighWater::default() {
                    DiscordEpochLedger::new(fresh_era())
                } else {
                    DiscordEpochLedger::after_loss(
                        fresh_era(),
                        high_water.generation,
                        high_water.policy,
                    )
                }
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
    /// `true` when the ledger changed and was saved.
    ///
    /// # Errors
    /// [`EpochStoreError::NotSaved`]; the values issued before stay as they were.
    pub fn observe(&self, config: &DiscordConfig) -> Result<bool, EpochStoreError> {
        let mut current = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = current.clone();
        if !next.observe(config) {
            return Ok(false);
        }
        self.save(&next)?;
        *current = next;
        Ok(true)
    }

    pub fn epochs(&self, binding: &DiscordBinding) -> Option<DiscordEpochs> {
        self.snapshot().epochs(binding)
    }

    pub fn intake_generation(&self, binding: &DiscordBinding) -> Option<IntakeGeneration> {
        self.snapshot().intake_generation(binding)
    }

    pub fn recovered_floor(&self) -> u64 {
        self.snapshot().recovered_floor()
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
            discover_public_threads: false,
            thread_auto_reply: false,
            lead_thread: None,
            quarantine_role_id: None,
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
            let store = DiscordEpochStore::open(path.clone(), StorageHighWater::default()).unwrap();
            store.observe(&config_of(&a)).unwrap();
            let first = store.epochs(&a).unwrap();
            store.observe(&config_of(&b)).unwrap();
            assert_eq!(store.epochs(&a), None);
            first
        };
        let store = DiscordEpochStore::open(path, StorageHighWater::default()).unwrap();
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
            let store = DiscordEpochStore::open(path.clone(), StorageHighWater::default()).unwrap();
            store.observe(&config_of(&a)).unwrap();
            let first = store.epochs(&a).unwrap();
            store.observe(&DiscordConfig::default()).unwrap();
            assert_eq!(store.epochs(&a), None);
            first
        };
        let store = DiscordEpochStore::open(path.clone(), StorageHighWater::default()).unwrap();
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
        let store = DiscordEpochStore::open(path, StorageHighWater::default()).unwrap();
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
            DiscordEpochStore::open(path.clone(), StorageHighWater::default()),
            Err(EpochStoreError::Unreadable)
        ));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            DiscordEpochStore::open(path, StorageHighWater::default()),
            Err(EpochStoreError::Unreadable)
        ));
    }

    #[test]
    fn a_ledger_of_an_earlier_layout_is_refused_with_a_way_out_and_never_read_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("discord-epochs.json");
        for old in [
            r#"{"entries":{},"last_generation":4,"last_policy_version":4}"#,
            r#"{"format":1,"era":3,"sources":{},"intakes":{},"last_generation":0,"last_policy_version":0,"last_intake_generation":0,"recovered_floor":0}"#,
            r#"{"format":2,"era":0,"sources":{},"intakes":{},"last_generation":0,"last_policy_version":0,"last_intake_generation":0,"recovered_floor":0}"#,
        ] {
            std::fs::write(&path, old).unwrap();
            let error = DiscordEpochStore::open(path.clone(), StorageHighWater::default())
                .err()
                .expect("an old ledger is not opened");
            assert!(matches!(error, EpochStoreError::OtherLayout), "{old}");
            assert!(error.recovery().contains("discord-epochs.json"));
            assert!(!error.recovery().contains(&*dir.path().to_string_lossy()));
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            br#"{"format":2,"era":0,"sources":{},"intakes":{},"last_generation":0,"last_policy_version":0,"last_intake_generation":0,"recovered_floor":0}"#,
            "the refused file is left as it was"
        );
    }

    #[test]
    fn a_ledger_older_than_storage_is_refused_and_a_lost_one_is_made_again_above_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("discord-epochs.json");
        let a = binding("thread-a");
        {
            let store = DiscordEpochStore::open(path.clone(), StorageHighWater::default()).unwrap();
            store.observe(&config_of(&a)).unwrap();
        }
        let issued = DiscordEpochStore::open(path.clone(), StorageHighWater::default())
            .unwrap()
            .epochs(&a)
            .unwrap();
        let ahead = StorageHighWater {
            generation: issued.generation.get() + 5,
            policy: issued.policy.get(),
        };
        assert!(matches!(
            DiscordEpochStore::open(path.clone(), ahead).err(),
            Some(EpochStoreError::Behind)
        ));
        assert_eq!(
            EpochStoreError::Behind.recovery(),
            EpochStoreError::Unreadable.recovery()
        );

        std::fs::remove_file(&path).unwrap();
        let store = DiscordEpochStore::open(path, ahead).unwrap();
        assert_eq!(store.recovered_floor(), ahead.generation);
        store.observe(&config_of(&a)).unwrap();
        let again = store.epochs(&a).unwrap();
        assert!(again.generation.get() > ahead.generation);
        assert!(again.policy.get() > ahead.policy);
        assert_ne!(
            store.intake_generation(&a).unwrap().to_string(),
            "i0-0",
            "an intake generation is issued, never the legacy one"
        );
    }

    #[test]
    fn a_failed_save_issues_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("epochs.json");
        let store = DiscordEpochStore::open(path.clone(), StorageHighWater::default()).unwrap();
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
