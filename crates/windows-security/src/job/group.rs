//! Job lifetime for Windows children. A job alone is never a filesystem or network sandbox.
//! Start suspended so the first instruction cannot run before job assignment.
use std::{
    io,
    os::windows::io::{AsRawHandle, BorrowedHandle, OwnedHandle},
    sync::{Arc, Mutex},
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{JobObjects::*, Threading::*},
};

#[derive(Debug, Clone)]
pub struct Pid {
    handle: Arc<OwnedHandle>,
    id: std::num::NonZeroI32,
}
impl Pid {
    pub fn duplicate(handle: BorrowedHandle<'_>) -> io::Result<Self> {
        // SAFETY: a borrowed handle is live. Reject non-process handles
        // or a handle without the process query permission at construction.
        let id = std::num::NonZeroI32::new(unsafe { GetProcessId(handle.as_raw_handle()) } as i32)
            .ok_or_else(io::Error::last_os_error)?;
        Ok(Self {
            handle: Arc::new(handle.try_clone_to_owned()?),
            id,
        })
    }

    pub fn as_raw_nonzero(&self) -> std::num::NonZeroI32 {
        self.id
    }
}

fn wait(pid: Pid, timeout: u32) -> io::Result<bool> {
    // SAFETY: the handle outlives the wait.
    match unsafe { WaitForSingleObject(pid.handle.as_raw_handle(), timeout) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn has_exited(pid: Pid) -> io::Result<bool> {
    wait(pid, 0)
}
pub fn wait_for_exit(pid: Pid) -> io::Result<()> {
    wait(pid, INFINITE).map(drop)
}

#[derive(Debug, Clone)]
pub struct ProcessGroup(Arc<Mutex<Option<(Pid, OwnedHandle)>>>);
impl ProcessGroup {
    /// Assign a newly created, still suspended helper and start it.
    pub fn assign(process: BorrowedHandle<'_>) -> io::Result<Self> {
        let job = super::assign(&process)?;
        // Any error here drops the Job, stopping the entire assigned tree.
        Self::from_job(process, job)
    }

    /// As for assign, for a trusted builtin which must not run helpers.
    /// The Job admits just the suspended leader, with no breakaway flags.
    pub fn assign_single(process: BorrowedHandle<'_>) -> io::Result<Self> {
        let job = super::assign_with_limit(&process, true)?;
        Self::from_job(process, job)
    }

    /// The isolation backend assigns the Job at creation. Never assign a
    /// second one or resume a child while constructing this control object.
    pub(crate) fn from_job(process: BorrowedHandle<'_>, job: OwnedHandle) -> io::Result<Self> {
        let pid = Pid::duplicate(process)?;
        Ok(Self(Arc::new(Mutex::new(Some((pid, job))))))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<(Pid, OwnedHandle)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    #[cfg(test)]
    pub(crate) fn peak_memory(&self) -> io::Result<usize> {
        let lock = self.lock();
        let (_, job) = lock.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: the control lock pins the handle and the buffer has the
        // exact layout of the requested information class.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&mut info as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.PeakJobMemoryUsed)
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
        self.kill();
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
