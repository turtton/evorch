//! What only the tests see of the actor: the point it can be held at and a count of what it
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
        };
        *count += 1;
    }
}

#[cfg(test)]
struct Pause {
    entered: oneshot::Sender<()>,
    released: oneshot::Receiver<Option<StorageError>>,
}

/// Where a scenario can hold the actor.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SyncPoints {
    sleep_binding: Arc<Mutex<Option<Pause>>>,
}

#[cfg(test)]
impl SyncPoints {
    /// Holds the next read of a binding for a sleep. The first is sent when the actor is
    /// held; sending on the second releases it, and an error makes the read fail with it.
    pub(crate) fn pause_sleep_binding(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<Option<StorageError>>) {
        let (entered, held) = oneshot::channel();
        let (release, released) = oneshot::channel();
        *self.sleep_binding.lock().unwrap() = Some(Pause { entered, released });
        (held, release)
    }

    /// The error the held read is to fail with.
    pub(super) async fn sleep_binding(&self) -> Option<StorageError> {
        let pause = self.sleep_binding.lock().unwrap().take()?;
        let _ = pause.entered.send(());
        pause.released.await.unwrap_or_default()
    }
}
