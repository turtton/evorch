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

#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
pub use observed::ChildLog;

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
    #[cfg(all(
        any(test, feature = "test-support"),
        any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
    ))]
    log: Option<ChildLog>,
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

    /// Record every child this slot starts in `log` from now on (see [`ChildLog`]). Only a fixture
    /// that asks for it is observed.
    #[cfg(all(
        any(test, feature = "test-support"),
        any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
    ))]
    pub fn observe(&self, log: ChildLog) {
        self.lock().log = Some(log);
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
        #[cfg(all(
            any(test, feature = "test-support"),
            any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
        ))]
        if let Some(log) = &inner.log {
            // Still under the lock and before anyone else can reap it: its number is this process.
            log.core(&successor.handle());
        }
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
        #[cfg(all(
            any(test, feature = "test-support"),
            any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
        ))]
        if let Some(log) = &inner.log {
            log.gui(&gui);
        }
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

/// What a test needs to end the processes an Update started, and only those.
///
/// A slot that was given a [`ChildLog`] opens a pidfd for each core and window it starts, in the
/// same critical section that registers it, while nothing else can have reaped the child: the
/// descriptor names that process for good. A test ends them through these descriptors, never by
/// a number read back later, which may by then belong to another child of the same test process.
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
mod observed {
    use super::GuiChild;
    use rustix::{
        event::{PollFd, PollFlags, poll},
        process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
    };
    use std::{
        os::fd::OwnedFd,
        sync::{Arc, Mutex, MutexGuard},
    };

    #[derive(Default)]
    struct Entries {
        ended: bool,
        cores: Vec<OwnedFd>,
        guis: Vec<(GuiChild, OwnedFd)>,
        /// The cores that were ended; kept so that a test can still read that they exited.
        gone: Vec<OwnedFd>,
    }

    /// The children registered by the slots that were given this log.
    #[derive(Clone, Default)]
    pub struct ChildLog(Arc<Mutex<Entries>>);

    fn pidfd(pid: u32) -> Option<OwnedFd> {
        let pid = Pid::from_raw(i32::try_from(pid).ok()?)?;
        pidfd_open(pid, PidfdFlags::empty()).ok()
    }

    impl ChildLog {
        fn lock(&self) -> MutexGuard<'_, Entries> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        pub(super) fn core(&self, core: &core_launcher::successor::CoreChild) {
            let Some(fd) = pidfd(core.pid()) else {
                return;
            };
            let mut entries = self.lock();
            if entries.ended {
                // Registered after the test ended its children: not left behind.
                let _ = pidfd_send_signal(&fd, Signal::KILL);
            }
            entries.cores.push(fd);
        }

        pub(super) fn gui(&self, gui: &GuiChild) {
            let Some(fd) = pidfd(gui.id()) else {
                return;
            };
            let mut entries = self.lock();
            if entries.ended {
                gui.signal(Signal::KILL);
            }
            entries.guis.push((gui.clone(), fd));
        }

        /// How many cores were started and registered, ended or not.
        pub fn cores(&self) -> usize {
            let entries = self.lock();
            entries.gone.len() + entries.cores.len()
        }

        /// Signal every registered core that is still there (a fault injected into the test).
        pub fn signal_cores(&self, signal: Signal) {
            for fd in &self.lock().cores {
                let _ = pidfd_send_signal(fd, signal);
            }
        }

        /// Whether the `index`th registered core has exited, read from its pidfd.
        pub fn core_exited(&self, index: usize) -> bool {
            let entries = self.lock();
            let fd = entries
                .gone
                .iter()
                .chain(&entries.cores)
                .nth(index)
                .expect("a registered core");
            let mut fds = [PollFd::new(fd, PollFlags::IN)];
            poll(
                &mut fds,
                Some(&rustix::fs::Timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                }),
            )
            .is_ok_and(|ready| ready > 0)
        }

        /// End every registered child with `signal` and wait, on the pidfds, until each has
        /// exited. From now on a child registered afterwards is killed at once. Nothing the log
        /// does not name is touched, and a second call finds nothing to do. Nothing is awaited
        /// while the log (or a slot) is locked.
        pub fn end(&self, signal: Signal) {
            let (cores, guis) = {
                let mut entries = self.lock();
                entries.ended = true;
                (
                    std::mem::take(&mut entries.cores),
                    std::mem::take(&mut entries.guis),
                )
            };
            for fd in &cores {
                let _ = pidfd_send_signal(fd, signal);
            }
            for (gui, _) in &guis {
                gui.signal(signal);
            }
            let windows: Vec<_> = guis.iter().map(|(gui, _)| gui.id()).collect();
            eprintln!(
                "ChildLog::end({signal:?}): waiting for {} core(s) and the windows {windows:?} to exit",
                cores.len()
            );
            let fds = cores.iter().chain(guis.iter().map(|(_, fd)| fd));
            for fd in fds {
                let mut one = [PollFd::new(fd, PollFlags::IN)];
                // The exit is the event; a hung child is the runner's to cut off.
                let _ = poll(&mut one, None);
            }
            self.lock().gone.extend(cores);
        }
    }
}

/// The aarch64-darwin [`ChildLog`]. macOS has no pidfd: each child is held by its own handle,
/// which signals it only while it is unreaped, and its exit is registered with the log's kqueue
/// in the critical section that registers the child, while its number still names it.
#[cfg(all(
    any(test, feature = "test-support"),
    all(target_os = "macos", target_arch = "aarch64")
))]
mod observed {
    use super::GuiChild;
    use core_launcher::successor::CoreChild;
    use rustix::{
        event::kqueue::{Event, EventFilter, EventFlags, ProcessEvents, kevent, kqueue},
        process::{Pid, Signal},
    };
    use std::{
        mem::MaybeUninit,
        os::fd::OwnedFd,
        sync::{Arc, Mutex, MutexGuard},
        time::Duration,
    };

    #[derive(Default)]
    struct Entries {
        ended: bool,
        cores: Vec<CoreChild>,
        guis: Vec<GuiChild>,
        /// The cores that were ended; kept so that a test can still read that they exited.
        gone: Vec<CoreChild>,
        exits: Option<Arc<OwnedFd>>,
        /// Exits registered with `exits` and not yet read.
        pending: usize,
    }

    /// The children registered by the slots that were given this log.
    #[derive(Clone, Default)]
    pub struct ChildLog(Arc<Mutex<Entries>>);

    impl Entries {
        fn watch(&mut self, pid: u32) {
            let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
                return;
            };
            if self.exits.is_none() {
                self.exits = kqueue().ok().map(Arc::new);
            }
            let Some(exits) = &self.exits else {
                return;
            };
            let change = Event::new(
                EventFilter::Proc {
                    pid,
                    flags: ProcessEvents::EXIT,
                },
                EventFlags::ADD | EventFlags::ONESHOT,
                std::ptr::null_mut(),
            );
            let mut none: [MaybeUninit<Event>; 0] = [];
            // SAFETY: the change names a process, not a descriptor.
            if unsafe { kevent(&**exits, &[change], &mut none[..], Some(Duration::ZERO)) }.is_ok() {
                self.pending += 1;
            }
        }
    }

    impl ChildLog {
        fn lock(&self) -> MutexGuard<'_, Entries> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        pub(super) fn core(&self, core: &CoreChild) {
            let mut entries = self.lock();
            entries.watch(core.pid());
            if entries.ended {
                // Registered after the test ended its children: not left behind.
                core.kill_now();
            }
            entries.cores.push(core.clone());
        }

        pub(super) fn gui(&self, gui: &GuiChild) {
            let mut entries = self.lock();
            entries.watch(gui.id());
            if entries.ended {
                gui.signal(Signal::KILL);
            }
            entries.guis.push(gui.clone());
        }

        /// How many cores were started and registered, ended or not.
        pub fn cores(&self) -> usize {
            let entries = self.lock();
            entries.gone.len() + entries.cores.len()
        }

        /// Signal every registered core that is still there (a fault injected into the test).
        pub fn signal_cores(&self, signal: Signal) {
            for core in &self.lock().cores {
                core.signal(signal);
            }
        }

        /// Whether the `index`th registered core has exited.
        pub fn core_exited(&self, index: usize) -> bool {
            let entries = self.lock();
            entries
                .gone
                .iter()
                .chain(&entries.cores)
                .nth(index)
                .expect("a registered core")
                .has_exited()
        }

        /// End every registered child with `signal` and wait, on the kqueue, until each exit
        /// registered so far has been reported. From now on a child registered afterwards is
        /// killed at once. Nothing the log does not name is touched, and a second call finds
        /// nothing to do. Nothing is awaited while the log (or a slot) is locked.
        pub fn end(&self, signal: Signal) {
            let (cores, guis, exits, pending) = {
                let mut entries = self.lock();
                entries.ended = true;
                (
                    std::mem::take(&mut entries.cores),
                    std::mem::take(&mut entries.guis),
                    entries.exits.clone(),
                    std::mem::take(&mut entries.pending),
                )
            };
            for core in &cores {
                core.signal(signal);
            }
            for gui in &guis {
                gui.signal(signal);
            }
            let cores_left: Vec<_> = cores.iter().map(CoreChild::pid).collect();
            let windows: Vec<_> = guis.iter().map(GuiChild::id).collect();
            eprintln!(
                "ChildLog::end({signal:?}): waiting for {pending} exit(s) of the cores {cores_left:?} and the windows {windows:?}"
            );
            if let Some(exits) = exits {
                let mut reported = 0;
                while reported < pending {
                    let mut events = [MaybeUninit::<Event>::uninit(); 8];
                    // SAFETY: no change is passed. The exit is the event; a hung child is the
                    // runner's to cut off.
                    match unsafe { kevent(&*exits, &[], &mut events[..], None) } {
                        Ok((ready, _)) => reported += ready.len(),
                        Err(rustix::io::Errno::INTR) => {}
                        Err(_) => break,
                    }
                }
            }
            self.lock().gone.extend(cores);
        }
    }
}
