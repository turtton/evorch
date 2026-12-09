//! The references `discord_read` hands the agent (ADR 0049 §5).
//!
//! A reference is random text that the host issued and remembers: the scope it stands for
//! (intake, connection, policy, message) is held here and never written into the text, so
//! nothing the agent writes by hand opens anything. The table lives in memory only and is
//! bounded; after a restart, an eviction or the deadline the agent reads again. That a
//! reference opens is never a permission: each use judges the message and its author
//! afresh.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use config::{
    DiscordBinding, DiscordEpochs, DiscordId, RefKind, RefTable, RefUnavailable, ScopedRef,
};

use super::reply::Clock;

pub struct IssuedRefs {
    table: Mutex<RefTable>,
    clock: Arc<dyn Clock>,
    /// The latest time the clock has shown. The wall clock can be set back; a handle never
    /// lives longer for that, so time here never runs backwards.
    latest_ms: AtomicI64,
    /// A test may ask for a counted, predictable sequence instead of random bytes, so that a
    /// scripted model can name the handle the host will issue.
    #[cfg(test)]
    counted: std::sync::Mutex<Option<u8>>,
}

impl IssuedRefs {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            table: Mutex::new(RefTable::default()),
            clock,
            latest_ms: AtomicI64::new(i64::MIN),
            #[cfg(test)]
            counted: Mutex::new(None),
        }
    }

    /// From now on every handle is `[n; 16]` for the n-th issue. Never in production.
    #[cfg(test)]
    pub(super) fn count_instead_of_random(&self) {
        *self.counted.lock().unwrap() = Some(0);
    }

    /// What a restart of the core does to the table: nothing issued before it opens. Tests only.
    #[cfg(test)]
    pub(super) fn forget_all(&self) {
        *self.lock() = RefTable::default();
    }

    /// How many handles the table holds. Tests only.
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.lock().len()
    }

    fn now_ms(&self) -> i64 {
        let shown = self.clock.now_ms();
        self.latest_ms.fetch_max(shown, Ordering::SeqCst).max(shown)
    }

    fn fresh_bytes(&self) -> [u8; 16] {
        #[cfg(test)]
        if let Some(count) = self.counted.lock().unwrap().as_mut() {
            *count += 1;
            return [*count; 16];
        }
        *uuid::Uuid::new_v4().as_bytes()
    }

    /// A fresh reference to `message` of the binding as it is now, or `None` when no
    /// unused random value could be had.
    pub fn issue(
        &self,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        message: DiscordId,
    ) -> Option<String> {
        let scope = ScopedRef::issue(kind, binding, epochs, message);
        let now = self.now_ms();
        self.lock().issue(scope, now, || self.fresh_bytes())
    }

    /// A fresh reference to a scope already built, or `None` when no unused random value could be
    /// had.
    pub fn issue_scoped(&self, scope: ScopedRef) -> Option<String> {
        let now = self.now_ms();
        self.lock().issue(scope, now, || self.fresh_bytes())
    }

    /// What `handle` stands for if it is live, of `kind`, and still belongs to the binding's
    /// intake, connection and policy.
    ///
    /// # Errors
    /// [`RefUnavailable`], with no reason.
    pub fn open(
        &self,
        handle: &str,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
    ) -> Result<ScopedRef, RefUnavailable> {
        let now = self.now_ms();
        self.lock().open(handle, kind, binding, epochs, now)
    }

    /// A fresh reference that stands in `thread` of the binding's parent channel, under the
    /// subscription of it that is current now. `None` when no unused random value could be had.
    pub fn issue_in_thread(
        &self,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        thread: DiscordId,
        message: DiscordId,
        subscription: u64,
    ) -> Option<String> {
        let scope =
            ScopedRef::issue_in_thread(kind, binding, epochs, thread, message, subscription);
        let now = self.now_ms();
        self.lock().issue(scope, now, || self.fresh_bytes())
    }

    /// [`Self::open`] for a handle that was issued in a thread.
    ///
    /// # Errors
    /// [`RefUnavailable`], with no reason.
    pub fn open_in_thread(
        &self,
        handle: &str,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
    ) -> Result<ScopedRef, RefUnavailable> {
        let now = self.now_ms();
        self.lock()
            .open_in_thread(handle, kind, binding, epochs, now)
    }

    /// The parent channel `handle` was issued for, while it is live: it routes a call to the
    /// source that issued it and opens nothing.
    pub fn source_of(&self, handle: &str) -> Option<DiscordId> {
        let now = self.now_ms();
        self.lock().channel_of(handle, now)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RefTable> {
        self.table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
