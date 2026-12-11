//! The tab's key-value storage (`localStorage` in a page).
//!
//! Only the sending gate (`gate`) reads and writes it. A page whose storage cannot be written
//! (a full disk, a private window) goes on with [`MemoryStore`]: nothing the gate keeps is then
//! kept across a reload, and the gate treats the failed write as exactly that.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use crate::core_client::link::{MaybeSend, MaybeSync};

pub trait KvStore: Clone + MaybeSend + MaybeSync + 'static {
    fn get(&self, key: &str) -> Option<String>;

    /// Whether the value was written. A refused write leaves the old value in place.
    fn set(&self, key: &str, value: &str) -> bool;

    fn remove(&self, key: &str);

    /// Every key that starts with `prefix`.
    fn keys(&self, prefix: &str) -> Vec<String>;
}

/// A store that lives as long as the tab does; clones share it.
#[derive(Clone, Default)]
pub struct MemoryStore {
    entries: Arc<Mutex<BTreeMap<String, String>>>,
    #[cfg(test)]
    refuse_writes: Arc<std::sync::atomic::AtomicBool>,
}

impl MemoryStore {
    /// A store that refuses every write, like a full `localStorage`.
    #[cfg(test)]
    pub fn refusing() -> Self {
        let store = Self::default();
        store
            .refuse_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        store
    }

    #[cfg(test)]
    pub fn refuse_writes(&self, refuse: bool) {
        self.refuse_writes
            .store(refuse, std::sync::atomic::Ordering::SeqCst);
    }

    /// A write that another tab made: it is not recorded by the gate.
    #[cfg(test)]
    pub fn write_elsewhere(&self, key: &str, value: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), value.to_owned());
    }
}

impl KvStore for MemoryStore {
    fn get(&self, key: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn set(&self, key: &str, value: &str) -> bool {
        #[cfg(test)]
        if self.refuse_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), value.to_owned());
        true
    }

    fn remove(&self, key: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }

    fn keys(&self, prefix: &str) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect()
    }
}
