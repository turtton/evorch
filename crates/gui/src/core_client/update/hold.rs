//! What an update holds while it replaces the core: the launch guard, the core it started
//! and has not yet seen answer, and the new window it started.
//!
//! The slot is shared between the task that runs the update and the window object, so that
//! closing the window can end what an aborted task left behind. Every operation is short and
//! synchronous, and nothing awaits while the slot is locked. The one lock is also what makes
//! "start a child" and "the window closed" exclusive: a child is started and registered in one
//! critical section, so a close either comes first (nothing is started) or finds the child
//! registered (and ends it).
use core_instance::LaunchGuard;
use core_launcher::{
    LaunchError,
    successor::{CoreChild, Successor},
};
use std::{
    io,
    process::{Child, ExitStatus},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// How long closing the window waits for a core it killed to be gone before it lets go of
/// the guard anyway.
const CLOSE_REAP: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Inner {
    closed: bool,
    guard: Option<Arc<LaunchGuard>>,
    core: Option<CoreChild>,
    gui: Option<GuiChild>,
    task: Option<tokio::task::AbortHandle>,
    core_spawns: usize,
    gui_spawns: usize,
}

#[derive(Default)]
pub struct Slot(Mutex<Inner>);

/// Why a child was not started.
#[derive(Debug)]
pub enum SpawnError {
    /// The window is closing: nothing more is started.
    Closed,
    /// The update holds no guard (it was released).
    NoGuard,
    Launch(LaunchError),
    Io(io::Error),
}

/// The new window's process, shared so that it can be polled and ended from either side.
#[derive(Clone)]
pub struct GuiChild(Arc<Mutex<Child>>);

impl GuiChild {
    pub fn new(child: Child) -> Self {
        Self(Arc::new(Mutex::new(child)))
    }

    fn lock(&self) -> MutexGuard<'_, Child> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn id(&self) -> u32 {
        self.lock().id()
    }

    /// `Some` once it has exited. A status that cannot be read counts as exited.
    pub fn try_wait(&self) -> Option<Option<ExitStatus>> {
        match self.lock().try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(Some(status)),
            Err(_) => Some(None),
        }
    }

    pub fn alive(&self) -> bool {
        self.try_wait().is_none()
    }

    /// Signal a window that has not been reaped. Reaping is `try_wait` under this same lock, so a
    /// window another holder already collected is not signalled by its number.
    pub fn signal(&self, signal: rustix::process::Signal) {
        let mut child = self.lock();
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        if let Some(pid) = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(pid, signal);
        }
    }
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keep `guard` for the update. Refused (the guard is given back) once the window closed.
    pub fn hold_guard(&self, guard: Arc<LaunchGuard>) -> Result<(), Arc<LaunchGuard>> {
        let mut inner = self.lock();
        if inner.closed {
            return Err(guard);
        }
        inner.guard = Some(guard);
        Ok(())
    }

    pub fn guard(&self) -> Option<Arc<LaunchGuard>> {
        self.lock().guard.clone()
    }

    /// Let go of the guard. The descriptor closes when the last holder of it is dropped; it is
    /// never unlocked in place, because a child that was started shares the lock.
    pub fn release_guard(&self) {
        self.lock().guard = None;
    }

    pub fn holds_guard(&self) -> bool {
        self.lock().guard.is_some()
    }

    /// Start a core under the held guard and register it, in one step against a close.
    pub fn spawn_core(
        &self,
        start: impl FnOnce(&LaunchGuard) -> Result<Successor, LaunchError>,
    ) -> Result<Successor, SpawnError> {
        let mut inner = self.lock();
        if inner.closed {
            return Err(SpawnError::Closed);
        }
        let Some(guard) = inner.guard.clone() else {
            return Err(SpawnError::NoGuard);
        };
        let successor = start(&guard).map_err(SpawnError::Launch)?;
        inner.core = Some(successor.handle());
        inner.core_spawns += 1;
        Ok(successor)
    }

    /// The core answered, or is no longer ours to end on close.
    pub fn core_settled(&self) {
        self.lock().core = None;
    }

    /// Start the new window and register it, in one step against a close.
    pub fn spawn_gui(
        &self,
        start: impl FnOnce() -> io::Result<GuiChild>,
    ) -> Result<GuiChild, SpawnError> {
        let mut inner = self.lock();
        if inner.closed {
            return Err(SpawnError::Closed);
        }
        let gui = start().map_err(SpawnError::Io)?;
        inner.gui = Some(gui.clone());
        inner.gui_spawns += 1;
        Ok(gui)
    }

    pub fn gui_settled(&self) {
        self.lock().gui = None;
    }

    /// The task that runs the update, ended when the window closes.
    pub fn set_task(&self, task: tokio::task::AbortHandle) {
        let mut inner = self.lock();
        if inner.closed {
            task.abort();
        } else {
            inner.task = Some(task);
        }
    }

    pub fn clear_task(&self) {
        self.lock().task = None;
    }

    /// How many cores and windows were started under this slot.
    pub fn spawns(&self) -> (usize, usize) {
        let inner = self.lock();
        (inner.core_spawns, inner.gui_spawns)
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// The window is closing. A core that has not answered is killed and waited for up to
    /// `reap`; then the guard is let go whether or not it is gone (a core that survives keeps
    /// the lifetime lock itself). The new window is not touched: it is the update's result.
    pub fn close_within(&self, reap: Duration) {
        let (core, task) = {
            let mut inner = self.lock();
            inner.closed = true;
            (inner.core.take(), inner.task.take())
        };
        if let Some(task) = task {
            task.abort();
        }
        if let Some(core) = core {
            core.kill_now();
            let deadline = Instant::now() + reap;
            while !core.has_exited() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let mut inner = self.lock();
        inner.guard = None;
        inner.gui = None;
    }

    pub fn close(&self) {
        self.close_within(CLOSE_REAP);
    }
}
