//! Job lifetime for trusted helpers. A job alone is never a filesystem or network sandbox.
//! Start suspended so the first instruction cannot run before job assignment.
use std::{
    io,
    os::windows::io::{AsRawHandle, BorrowedHandle, OwnedHandle, RawHandle},
    sync::{Arc, Mutex},
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{JobObjects::*, Threading::*},
};

pub(crate) use windows_security::job::apply_launch_policy;

#[derive(Debug, Clone)]
pub(crate) struct Pid(Arc<OwnedHandle>);
impl Pid {
    pub fn as_raw_nonzero(&self) -> std::num::NonZeroI32 {
        // SAFETY: this is a live process handle to our own child.
        std::num::NonZeroI32::new(unsafe { GetProcessId(self.0.as_raw_handle()) } as i32)
            .expect("owned child process id")
    }
}

pub(crate) fn unreaped_pid(child: &tokio::process::Child) -> Option<Pid> {
    // SAFETY: Tokio keeps the original handle alive while we duplicate it.
    let handle = unsafe { BorrowedHandle::borrow_raw(child.raw_handle()?) };
    handle.try_clone_to_owned().ok().map(|h| Pid(Arc::new(h)))
}

fn wait(pid: Pid, timeout: u32) -> io::Result<bool> {
    // SAFETY: the handle outlives the wait.
    match unsafe { WaitForSingleObject(pid.0.as_raw_handle(), timeout) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(crate) fn has_exited(pid: Pid) -> io::Result<bool> {
    wait(pid, 0)
}
pub(crate) fn wait_for_exit(pid: Pid) -> io::Result<()> {
    wait(pid, INFINITE).map(drop)
}

#[derive(Debug, Clone)]
pub(crate) struct ProcessGroup(Arc<Mutex<Option<(Pid, OwnedHandle)>>>);
impl ProcessGroup {
    pub(crate) fn new(process: Option<RawHandle>) -> io::Result<Self> {
        let process = process.ok_or_else(|| io::Error::other("child is no longer available"))?;
        // SAFETY: both callers own the newly spawned child until we return.
        let process = unsafe { BorrowedHandle::borrow_raw(process) };
        let job = windows_security::job::assign(&process)?;
        // Any error here drops the job, stopping the entire assigned tree.
        let child = process.try_clone_to_owned()?;
        Ok(Self(Arc::new(Mutex::new(Some((
            Pid(Arc::new(child)),
            job,
        ))))))
    }

    pub fn spawn_pty(
        _: &dyn portable_pty::SlavePty,
        _: portable_pty::CommandBuilder,
    ) -> io::Result<(Box<dyn portable_pty::Child + Send + Sync>, Self)> {
        // portable-pty does not expose the suspended launch required for job ownership.
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "owned ConPTY launches require atomic job assignment",
        ))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<(Pid, OwnedHandle)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn leader(&self) -> Option<Pid> {
        self.lock().as_ref().map(|(pid, _)| pid.clone())
    }
    pub fn kill(&self) {
        if let Some((_, job)) = self.lock().as_ref() {
            // SAFETY: protected against concurrent retirement by the lock.
            unsafe {
                TerminateJobObject(job.as_raw_handle(), 1);
            }
        }
    }
    pub fn terminate(&self) {
        self.kill()
    }
    pub fn release(&self) {
        self.lock().take();
    }
    pub fn kill_and_release(&self) {
        self.release();
    }
    pub fn kill_and_reap<T>(
        &self,
        reap: impl FnOnce() -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        self.kill();
        let status = reap()?;
        if status.is_some() {
            self.release();
        }
        Ok(status)
    }
}
