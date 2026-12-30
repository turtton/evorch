//! The sign-in of a provider that is not saved yet (an Add form), kept until it is saved or dropped.
//!
//! A sign-in that succeeded for a draft is held here, by the login's operation id. It is **not**
//! written to the configuration or to a profile directory: only `save_provider` (with
//! `sign_in`) makes it permanent, under the settings writer lock, and it is dropped by
//! `cancel_login`, by a newer draft, by the time limit and by the end of the core. At most one
//! is held. What a kind of sign-in holds and how it becomes permanent is [`HeldSignIn`]'s; nothing
//! else here depends on the kind.
//!
//! The state is a `std::sync::Mutex` and every operation is synchronous: nothing waits while it
//! is held.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use sandbox::CredentialStore;
use workbench_protocol::{ids::OperationId, namespaces::auth::LoginMethod};

use crate::areas::AreaTasks;

/// How long a held sign-in is kept for a save.
pub const DRAFT_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// Why a held sign-in cannot become a provider's. Closed; nothing of an account or a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepRefusal {
    /// The name already holds a sign-in of another account.
    OtherAccount,
    /// The name holds a sign-in record that cannot be used: only a new name can.
    Unusable,
    /// The sign-in could not be written.
    Failed,
}

/// A sign-in the service accepted, waiting for its provider to be saved.
pub trait HeldSignIn: Send {
    /// The kind of sign-in it is.
    fn method(&self) -> LoginMethod;

    /// The model ids the sign-in reported, bounded and clean.
    fn models(&self) -> &[String];

    /// Whether this sign-in could become the sign-in of the provider `name` now. Writes nothing.
    ///
    /// # Errors
    /// Why not.
    fn precheck(&self, name: &str) -> Result<(), KeepRefusal>;

    /// Makes this sign-in the sign-in of the provider `name`. What it held is gone either way.
    ///
    /// # Errors
    /// Why not; the provider is then saved without a usable sign-in.
    fn commit(self: Box<Self>, name: &str) -> Result<(), KeepRefusal>;

    /// The key and the store a kind that holds its credential itself is asked for models with.
    fn draft_credential(&self) -> Option<(String, Arc<dyn CredentialStore>)> {
        None
    }

    /// The keychain account a save of this sign-in writes, for a kind where the core picks it.
    fn target_account(&self) -> Option<&str> {
        None
    }
}

struct Entry {
    login_id: OperationId,
    held: Box<dyn HeldSignIn>,
    expires_at: tokio::time::Instant,
}

#[derive(Default)]
struct State {
    held: Option<Entry>,
    /// The sign-in a cancel named while it was being finished: dropped the moment it is held.
    cancelled: Option<OperationId>,
}

/// The held sign-in of the core, shared by the `auth` and `settings` areas.
pub struct DraftSignIns {
    state: Mutex<State>,
    tasks: AreaTasks,
    lifetime: Duration,
}

impl DraftSignIns {
    pub fn new(tasks: AreaTasks, lifetime: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            tasks,
            lifetime,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds the sign-in `login_id` made, in place of any other. `false` when it was dropped at
    /// once: its login was cancelled while it was finishing, or the host is stopping.
    pub fn hold(self: &Arc<Self>, login_id: OperationId, held: Box<dyn HeldSignIn>) -> bool {
        let expires_at = tokio::time::Instant::now() + self.lifetime;
        let displaced = {
            let mut state = self.lock();
            if state.cancelled.take().as_ref() == Some(&login_id) {
                drop(state);
                drop(held);
                return false;
            }
            state.held.replace(Entry {
                login_id: login_id.clone(),
                held,
                expires_at,
            })
        };
        drop(displaced);
        if !self.spawn_expiry(login_id.clone(), expires_at) {
            self.discard(&login_id);
            return false;
        }
        true
    }

    /// [`Self::hold`] for a login that orders its own cancel: the cancel mark is neither read nor
    /// consumed. Returns whether the sign-in is kept, and the one it displaced, for the caller to
    /// drop.
    pub fn hold_unmarked(
        self: &Arc<Self>,
        login_id: OperationId,
        held: Box<dyn HeldSignIn>,
    ) -> (bool, Option<Box<dyn HeldSignIn>>) {
        let expires_at = tokio::time::Instant::now() + self.lifetime;
        let displaced = self.lock().held.replace(Entry {
            login_id: login_id.clone(),
            held,
            expires_at,
        });
        let kept = self.spawn_expiry(login_id.clone(), expires_at);
        if !kept {
            self.discard_if_held(&login_id);
        }
        (kept, displaced.map(|entry| entry.held))
    }

    /// Drops the sign-in `login_id` when its time is up or the host stops. `false` when that
    /// cannot be arranged.
    fn spawn_expiry(
        self: &Arc<Self>,
        login_id: OperationId,
        expires_at: tokio::time::Instant,
    ) -> bool {
        let keeper = Arc::clone(self);
        self.tasks
            .spawn("draft-sign-in-expiry", move |mut stop| async move {
                tokio::select! {
                    () = tokio::time::sleep_until(expires_at) => {}
                    () = stop.stopped() => {}
                }
                keeper.discard_if_held(&login_id);
                Ok(())
            })
            .is_ok()
    }

    fn expired(entry: &Entry) -> bool {
        tokio::time::Instant::now() >= entry.expires_at
    }

    /// The models of the held sign-in `login_id`, if it is still held.
    pub fn models(&self, login_id: &OperationId) -> Option<Vec<String>> {
        self.with_held(login_id, |held| held.models().to_vec())
    }

    /// Runs `look` on the held sign-in `login_id`, if it is still held.
    pub fn with_held<R>(
        &self,
        login_id: &OperationId,
        look: impl FnOnce(&dyn HeldSignIn) -> R,
    ) -> Option<R> {
        let mut state = self.lock();
        match &state.held {
            Some(entry) if entry.login_id == *login_id && !Self::expired(entry) => {
                Some(look(entry.held.as_ref()))
            }
            Some(entry) if entry.login_id == *login_id => {
                let gone = state.held.take();
                drop(state);
                drop(gone);
                None
            }
            _ => None,
        }
    }

    /// Takes the held sign-in `login_id` out, if it is still held.
    pub fn take(&self, login_id: &OperationId) -> Option<Box<dyn HeldSignIn>> {
        let mut state = self.lock();
        if state
            .held
            .as_ref()
            .is_some_and(|entry| entry.login_id == *login_id)
        {
            let entry = state.held.take()?;
            drop(state);
            return (!Self::expired(&entry)).then_some(entry.held);
        }
        None
    }

    /// [`Self::take`], only when `fits` accepts what is held: otherwise it stays.
    pub fn take_if(
        &self,
        login_id: &OperationId,
        fits: impl FnOnce(&dyn HeldSignIn) -> bool,
    ) -> Option<Box<dyn HeldSignIn>> {
        let mut state = self.lock();
        let entry = state
            .held
            .as_ref()
            .filter(|entry| entry.login_id == *login_id)?;
        let expired = Self::expired(entry);
        if !expired && !fits(entry.held.as_ref()) {
            return None;
        }
        let entry = state.held.take()?;
        drop(state);
        (!expired).then_some(entry.held)
    }

    /// Drops the held sign-in `login_id`, and if none is held yet makes the one that is about to
    /// be held under it drop at once. Idempotent.
    pub fn discard(&self, login_id: &OperationId) {
        let gone = {
            let mut state = self.lock();
            if state
                .held
                .as_ref()
                .is_some_and(|entry| entry.login_id == *login_id)
            {
                state.held.take()
            } else {
                state.cancelled = Some(login_id.clone());
                None
            }
        };
        drop(gone);
    }

    fn discard_if_held(&self, login_id: &OperationId) {
        let gone = {
            let mut state = self.lock();
            if state
                .held
                .as_ref()
                .is_some_and(|entry| entry.login_id == *login_id)
            {
                state.held.take()
            } else {
                None
            }
        };
        drop(gone);
    }

    /// Drops whatever is held (the host is stopping).
    pub fn discard_all(&self) {
        let gone = {
            let mut state = self.lock();
            state.cancelled = None;
            state.held.take()
        };
        drop(gone);
    }

    #[cfg(test)]
    pub fn is_held(&self) -> bool {
        self.lock().held.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake {
        models: Vec<String>,
        dropped: Arc<AtomicUsize>,
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl HeldSignIn for Fake {
        fn method(&self) -> LoginMethod {
            LoginMethod::ClaudeAgentSdk
        }

        fn models(&self) -> &[String] {
            &self.models
        }

        fn precheck(&self, _: &str) -> Result<(), KeepRefusal> {
            Ok(())
        }

        fn commit(self: Box<Self>, _: &str) -> Result<(), KeepRefusal> {
            Ok(())
        }
    }

    fn id(text: &str) -> OperationId {
        OperationId::new(text).unwrap()
    }

    fn fake(dropped: &Arc<AtomicUsize>) -> Box<Fake> {
        Box::new(Fake {
            models: vec!["claude-a".into()],
            dropped: dropped.clone(),
        })
    }

    fn drafts() -> Arc<DraftSignIns> {
        DraftSignIns::new(
            AreaTasks::new(tokio::runtime::Handle::current()),
            DRAFT_LIFETIME,
        )
    }

    // Given: a sign-in kept for a save
    // When: the time limit passes
    // Then: it is gone, whoever asks, and what it held is dropped once
    #[tokio::test(start_paused = true)]
    async fn a_kept_sign_in_is_dropped_when_its_time_is_up() {
        let (drafts, dropped) = (drafts(), Arc::new(AtomicUsize::new(0)));
        assert!(drafts.hold(id("login-1"), fake(&dropped)));
        tokio::time::advance(DRAFT_LIFETIME - Duration::from_secs(1)).await;
        assert!(drafts.models(&id("login-1")).is_some());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(drafts.models(&id("login-1")).is_none());
        assert!(drafts.take(&id("login-1")).is_none());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!drafts.is_held());
    }

    // Given: a Claude sign-in cancelled while it was being finished
    // When: a sign-in that orders its own cancel is kept, then the cancelled one arrives
    // Then: the mark is still there for it, and what was displaced is the caller's to drop
    #[tokio::test(start_paused = true)]
    async fn an_unmarked_hold_leaves_the_cancel_mark_and_gives_back_what_it_displaced() {
        let (drafts, dropped) = (drafts(), Arc::new(AtomicUsize::new(0)));
        assert!(drafts.hold(id("claude-1"), fake(&dropped)));
        drafts.discard(&id("claude-2"));

        let (kept, displaced) = drafts.hold_unmarked(id("codex-1"), fake(&dropped));
        assert!(kept);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        drop(displaced);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);

        assert!(!drafts.hold(id("claude-2"), fake(&dropped)));
        assert!(drafts.models(&id("codex-1")).is_some());
    }

    // Given: a kept sign-in
    // When: taken only if it fits
    // Then: one that does not fit stays, one that does is taken, an expired one is neither
    #[tokio::test(start_paused = true)]
    async fn a_conditional_take_leaves_what_does_not_fit() {
        let (drafts, dropped) = (drafts(), Arc::new(AtomicUsize::new(0)));
        assert!(drafts.hold(id("login-1"), fake(&dropped)));
        assert!(drafts.take_if(&id("login-1"), |_| false).is_none());
        assert!(drafts.take_if(&id("login-2"), |_| true).is_none());
        assert!(drafts.is_held());
        assert!(drafts.take_if(&id("login-1"), |_| true).is_some());
        assert!(!drafts.is_held());

        assert!(drafts.hold(id("login-3"), fake(&dropped)));
        tokio::time::advance(DRAFT_LIFETIME).await;
        assert!(drafts.take_if(&id("login-3"), |_| true).is_none());
        assert!(!drafts.is_held());
    }

    // Given: a kept sign-in
    // When: another one is kept
    // Then: the first is dropped at once and only the second can be asked for
    #[tokio::test(start_paused = true)]
    async fn a_second_sign_in_replaces_the_first() {
        let (drafts, dropped) = (drafts(), Arc::new(AtomicUsize::new(0)));
        assert!(drafts.hold(id("login-1"), fake(&dropped)));
        assert!(drafts.hold(id("login-2"), fake(&dropped)));
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(drafts.models(&id("login-1")).is_none());
        assert!(drafts.models(&id("login-2")).is_some());
    }

    // Given: a login cancelled while its sign-in was still being finished
    // When: the sign-in is kept
    // Then: it is dropped at once and nothing is kept
    #[tokio::test(start_paused = true)]
    async fn a_cancel_that_came_first_drops_the_sign_in_when_it_arrives() {
        let (drafts, dropped) = (drafts(), Arc::new(AtomicUsize::new(0)));
        drafts.discard(&id("login-1"));
        assert!(!drafts.hold(id("login-1"), fake(&dropped)));
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!drafts.is_held());
        // A later sign-in is not affected by the mark.
        assert!(drafts.hold(id("login-2"), fake(&dropped)));
    }

    // Given: a kept sign-in
    // When: the host stops (discard_all) and an id other than the kept one is cancelled
    // Then: stopping drops it; cancelling another id leaves it
    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_host_drops_a_kept_sign_in_and_another_cancel_does_not() {
        let (drafts, dropped) = (drafts(), Arc::new(AtomicUsize::new(0)));
        assert!(drafts.hold(id("login-1"), fake(&dropped)));
        drafts.discard(&id("login-2"));
        assert!(drafts.models(&id("login-1")).is_some());
        drafts.discard_all();
        assert!(!drafts.is_held());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
