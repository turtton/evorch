//! The console callback only counts OS notifications and wakes a kernel
//! event. The independent watchdog consumes the wake and alerts the one
//! lifecycle reader. A detached Core has no console, but still has the
//! same watchdog for accepted stops, idle exit and runtime destruction.
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Console::{
            CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT,
            CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
        },
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
    },
};

// The OS can still be inside a control handler during runtime destruction.
// Retain these two handles until process exit, never reuse them for a later
// generation. A successor always runs in a new process.
static CONSOLE: OnceLock<Console> = OnceLock::new();

use crate::handoff::ShutdownSignal;
const TRANSFERRED: u64 = 1 << 63;
pub struct Console {
    closing: AtomicBool,
    wake: OwnedHandle,
    done: OwnedHandle,
    received: AtomicU64,
    changed: tokio::sync::Notify,
}

fn event(manual_reset: bool) -> io::Result<OwnedHandle> {
    // SAFETY: unnamed, initially unsignalled event with a non-inheritable handle.
    let handle = unsafe { CreateEventW(null(), manual_reset.into(), 0, null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the new event is now owned only by this handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

unsafe extern "system" fn control(kind: u32) -> i32 {
    let closing = match kind {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => false,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => true,
        _ => return 0,
    };
    let Some(console) = CONSOLE.get() else {
        return 0;
    };
    if closing {
        console.closing.store(true, Ordering::Release);
    }
    console.received.fetch_add(1, Ordering::Release);
    console.wake();
    if closing {
        // Windows may terminate the process as soon as a close callback
        // returns. Let teardown finish within the OS-imposed time limit.
        // SAFETY: the event has process lifetime and is never inherited.
        unsafe {
            WaitForSingleObject(console.done.as_raw_handle(), INFINITE);
        }
    }
    1
}

impl Console {
    fn install() -> io::Result<&'static Self> {
        let console = Self {
            wake: event(false)?,
            done: event(true)?,
            received: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            changed: tokio::sync::Notify::new(),
        };
        CONSOLE.set(console).map_err(|_| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Core signal owner already installed",
            )
        })?;
        // SAFETY: callback has the system ABI and accesses only static state.
        if unsafe { SetConsoleCtrlHandler(Some(control), 1) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_INVALID_HANDLE as i32) {
                return Err(error);
            }
        }
        Ok(CONSOLE.get().unwrap())
    }
    pub fn wake(&self) {
        // SAFETY: both event handles are owned for the process lifetime.
        unsafe {
            SetEvent(self.wake.as_raw_handle());
        }
    }
    pub fn complete(&self) {
        // SAFETY: any outstanding close callbacks may now return.
        unsafe {
            SetEvent(self.done.as_raw_handle());
        }
    }
    pub fn wait(&self, timeout_ms: i32) -> bool {
        // SAFETY: wake is an auto-reset event, never closed during this wait.
        matches!(
            unsafe { WaitForSingleObject(self.wake.as_raw_handle(), timeout_ms as u32) },
            WAIT_OBJECT_0 | WAIT_TIMEOUT
        )
    }
    pub fn receipts(&self) -> u64 {
        self.received.load(Ordering::Acquire) & !TRANSFERRED
    }
    pub fn publish(&self) {
        self.changed.notify_one();
    }
}

/// The Windows callback retains every request. It never needs to take the
/// Core's lifecycle lock or to read from a handle while the Core is exiting.
pub struct BlockedShutdownSignals(&'static Console);
#[derive(Clone, Copy)]
pub struct ShutdownInbox(&'static Console);

impl BlockedShutdownSignals {
    pub fn at_entry() -> io::Result<Self> {
        Console::install().map(Self)
    }
    pub fn inbox(&self) -> io::Result<ShutdownInbox> {
        Ok(ShutdownInbox(self.0))
    }
    /// Linearize the last shutdown check against the control callback.
    /// A receipt that won first forbids the ownership transfer.
    pub(super) fn commit(&self) -> bool {
        self.0
            .received
            .compare_exchange(0, TRANSFERRED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}
impl ShutdownInbox {
    pub fn console(&self) -> &'static Console {
        self.0
    }
    pub fn pending(&self) -> Option<ShutdownSignal> {
        if self.0.receipts() == 0 {
            None
        } else if self.0.closing.load(Ordering::Acquire) {
            Some(ShutdownSignal::Terminate)
        } else {
            Some(ShutdownSignal::Interrupt)
        }
    }
    pub fn read_pending(&self) -> io::Result<Vec<ShutdownSignal>> {
        Ok(self.pending().into_iter().collect())
    }
    pub async fn next_receipt(&self, after: u64) -> u64 {
        loop {
            let count = self.0.receipts();
            if count > after {
                return count;
            }
            self.0.changed.notified().await;
        }
    }
}
