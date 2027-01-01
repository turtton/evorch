//! What only the tests see of the actor: the points it can be held at and a count of what it
//! has done.

#[cfg(test)]
use std::sync::{Arc, Mutex};

#[cfg(test)]
use storage::StorageError;
#[cfg(test)]
use tokio::sync::oneshot;

/// Something the actor did.
#[derive(Debug, Clone, Copy)]
pub(super) enum Noted {
    /// One event was taken up.
    Step,
    /// A read of a gate was started.
    Probe,
    /// The answer of a read was handled.
    Answer,
    /// A sleep of the actor's own was sent.
    AutoSleep,
    /// The answer of a sleep was handled.
    Slept,
    /// A write of a use record was made, whatever became of it.
    Saved,
    /// A create or wake of an environment was taken as made.
    Adopted,
    /// The record of a destroy of an unused environment was made or refused.
    IdleDestroy,
    /// A list was applied.
    Listed,
}

/// How often each was done.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct IdleEvents {
    pub(crate) steps: u64,
    pub(crate) probes: u64,
    pub(crate) answers: u64,
    pub(crate) auto_sleeps: u64,
    pub(crate) slept: u64,
    pub(crate) saves: u64,
    pub(crate) idle_destroys: u64,
    /// The writes of use records made before the first list was applied.
    pub(crate) saves_at_first_list: Option<u64>,
    /// The step that last took a create or wake of an environment as made.
    pub(crate) adopted_at_step: Option<u64>,
    /// The step of the latest write of a use record.
    pub(crate) saved_at_step: Option<u64>,
}

#[cfg(test)]
impl IdleEvents {
    pub(super) fn note(&mut self, what: Noted) {
        let count = match what {
            Noted::Step => &mut self.steps,
            Noted::Probe => &mut self.probes,
            Noted::Answer => &mut self.answers,
            Noted::AutoSleep => &mut self.auto_sleeps,
            Noted::Slept => &mut self.slept,
            Noted::Saved => {
                self.saved_at_step = Some(self.steps);
                &mut self.saves
            }
            Noted::Adopted => {
                self.adopted_at_step = Some(self.steps);
                return;
            }
            Noted::IdleDestroy => &mut self.idle_destroys,
            Noted::Listed => {
                self.saves_at_first_list.get_or_insert(self.saves);
                return;
            }
        };
        *count += 1;
    }
}

#[cfg(test)]
struct Pause<T> {
    entered: oneshot::Sender<()>,
    released: oneshot::Receiver<T>,
}

/// One point the actor can be held at, once for each time it is armed.
#[cfg(test)]
struct Point<T>(Arc<Mutex<Option<Pause<T>>>>);

#[cfg(test)]
impl<T> Clone for Point<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

#[cfg(test)]
impl<T> Default for Point<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

#[cfg(test)]
impl<T> Point<T> {
    fn arm(&self) -> (oneshot::Receiver<()>, oneshot::Sender<T>) {
        let (entered, held) = oneshot::channel();
        let (release, released) = oneshot::channel();
        *self.0.lock().unwrap() = Some(Pause { entered, released });
        (held, release)
    }

    /// What the release sent; `None` when the point was not armed or the sender is gone.
    async fn pass(&self) -> Option<T> {
        let pause = self.0.lock().unwrap().take()?;
        let _ = pause.entered.send(());
        pause.released.await.ok()
    }
}

/// Where a scenario can hold the actor.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SyncPoints {
    sleep_binding: Point<Option<StorageError>>,
    use_record: Point<()>,
    host_destroy_record: Point<()>,
    forget_saved: Arc<Mutex<bool>>,
}

#[cfg(test)]
impl SyncPoints {
    /// Holds the next read of a binding for a sleep. The first is sent when the actor is
    /// held; sending on the second releases it, and an error makes the read fail with it.
    pub(crate) fn pause_sleep_binding(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<Option<StorageError>>) {
        self.sleep_binding.arm()
    }

    /// The error the held read is to fail with.
    pub(super) async fn sleep_binding(&self) -> Option<StorageError> {
        self.sleep_binding.pass().await.flatten()
    }

    /// Holds the next write of a use record before it is made.
    pub(crate) fn pause_use_record(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.use_record.arm()
    }

    pub(super) async fn use_record(&self) {
        self.use_record.pass().await;
    }

    /// Holds the next destroy of an unused environment once it is recorded, before it is
    /// judged again.
    pub(crate) fn pause_host_destroy_record(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.host_destroy_record.arm()
    }

    pub(super) async fn host_destroy_record(&self) {
        self.host_destroy_record.pass().await;
    }

    /// Makes the actor take the record of the next key it is about to lease as not written.
    pub(crate) fn forget_saved_at_next_lease(&self) {
        *self.forget_saved.lock().unwrap() = true;
    }

    pub(super) fn forget_saved(&self) -> bool {
        std::mem::take(&mut *self.forget_saved.lock().unwrap())
    }
}
