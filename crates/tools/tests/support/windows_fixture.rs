//! Wait on the original fixture process even if Windows reuses its PID.
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use tokio::net::windows::named_pipe::NamedPipeServer;
use windows_sys::Win32::System::{
    Pipes::GetNamedPipeClientProcessId,
    Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

pub(super) struct Process(OwnedHandle);
impl Process {
    pub(super) fn capture(channel: &NamedPipeServer, expected: u32) -> Self {
        let mut pid = 0;
        // SAFETY: the connected server is held open and the output is writable.
        let ok = unsafe { GetNamedPipeClientProcessId(channel.as_raw_handle(), &mut pid) };
        assert_ne!(ok, 0);
        assert_eq!(expected, pid);
        // SAFETY: ask only for wait access to the fixture on our control pipe.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        assert!(!raw.is_null());
        // SAFETY: OpenProcess returned a new handle and ownership transfers once.
        Self(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    pub(super) fn wait(&self, millis: u32) -> u32 {
        // SAFETY: this handle has synchronization access and outlives the wait.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), millis) }
    }
}
