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
        atomic::{AtomicU64, Ordering},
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

pub(super) struct Console {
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
    pub(super) fn install() -> io::Result<&'static Self> {
        let console = Self {
            wake: event(false)?,
            done: event(true)?,
            received: AtomicU64::new(0),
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
    pub(super) fn wake(&self) {
        // SAFETY: both event handles are owned for the process lifetime.
        unsafe {
            SetEvent(self.wake.as_raw_handle());
        }
    }
    pub(super) fn complete(&self) {
        // SAFETY: any outstanding close callbacks may now return.
        unsafe {
            SetEvent(self.done.as_raw_handle());
        }
    }
    pub(super) fn wait(&self, timeout_ms: i32) -> bool {
        // SAFETY: wake is an auto-reset event, never closed during this wait.
        matches!(
            unsafe { WaitForSingleObject(self.wake.as_raw_handle(), timeout_ms as u32) },
            WAIT_OBJECT_0 | WAIT_TIMEOUT
        )
    }
    pub(super) fn receipts(&self) -> u64 {
        self.received.load(Ordering::Acquire)
    }
    pub(super) fn publish(&self) {
        self.changed.notify_one();
    }
}

pub struct OperatorSignals(&'static Console);
impl OperatorSignals {
    pub fn new() -> io::Result<Self> {
        CONSOLE
            .get()
            .map(Self)
            .ok_or_else(|| io::Error::other("Core signal owner unavailable"))
    }
    pub(crate) fn set_shutdown_watchdog(
        &self,
        observer: super::shutdown_watchdog::Observer,
    ) -> io::Result<()> {
        observer.installed_hook();
        Ok(())
    }
    pub(super) fn receipts(&self) -> u64 {
        self.0.receipts()
    }
    pub async fn received(&mut self) {
        self.next_receipt(0).await;
    }
    pub(super) async fn next_receipt(&mut self, after: u64) -> Option<u64> {
        loop {
            let count = self.receipts();
            if count > after {
                return Some(count);
            }
            self.0.changed.notified().await;
        }
    }
}
