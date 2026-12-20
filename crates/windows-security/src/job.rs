//! Shared process lifetime for trusted Windows helpers. Jobs do not isolate files or network.
mod cpu;
pub use cpu::CpuQuota;
mod group;
mod session;
pub(crate) mod suspended;
pub(crate) use session::JobSession;
pub use session::{Pipes, Retired};
mod host;
pub use group::{Pid, ProcessGroup, has_exited, wait_for_exit};
pub use host::{Host, IssueCommand};
use std::{
    io,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    ptr::null,
};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*},
};

/// Start suspended so no child code can run before assignment. Call [`assign`]
/// immediately after spawning the child, before sharing any of its pipes.
pub fn apply_launch_policy(cmd: &mut std::process::Command) {
    cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
}

/// Keep a foreground CLI helper attached to its console while assigning the job.
pub fn apply_foreground_policy(cmd: &mut std::process::Command) {
    cmd.creation_flags(CREATE_SUSPENDED);
}

fn unnamed() -> io::Result<OwnedHandle> {
    // SAFETY: an unnamed, non-inheritable Job with default security.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call transfers ownership of the new Job.
    Ok(unsafe { OwnedHandle::from_raw_handle(job) })
}

/// A private, non-inheritable job. It is safe to put the handle in a
/// process creation attribute list before any child thread exists.
pub(crate) fn kill_on_close() -> io::Result<OwnedHandle> {
    let job = unnamed()?;
    configure_private_job(&job, None)?;
    Ok(job)
}

/// Only configure freshly created private Jobs before process creation.
pub(crate) fn configure_private_job(job: &OwnedHandle, memory: Option<usize>) -> io::Result<()> {
    set_limits(job, memory, false)
}

fn set_limits(job: &OwnedHandle, memory: Option<usize>, single_process: bool) -> io::Result<()> {
    // SAFETY: the Job and the initialized limits buffer are live throughout the call.
    unsafe {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if single_process {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.BasicLimitInformation.ActiveProcessLimit = 1;
        }
        if let Some(bytes) = memory {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.JobMemoryLimit = bytes;
        }
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&info) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Take lifetime ownership of a newly created suspended child and start it.
/// The final job handle closes the entire process tree. On failure the caller
/// receives no running process and should still reap its child.
pub fn assign(child: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    assign_with_limit(child, false)
}

fn assign_with_limit(child: &impl AsRawHandle, single_process: bool) -> io::Result<OwnedHandle> {
    let process = child.as_raw_handle();
    // SAFETY: the caller keeps its child alive during this synchronous call.
    // We own only the job handle, and close it on every failure after creation.
    unsafe {
        let result = (|| {
            let job = unnamed()?;
            set_limits(&job, None, single_process)?;
            if AssignProcessToJobObject(job.as_raw_handle(), process) == 0 {
                return Err(io::Error::last_os_error());
            }
            let pid = GetProcessId(process);
            if pid == 0 {
                return Err(io::Error::last_os_error());
            }
            start(pid)?;

            Ok(job)
        })();
        if result.is_err() && TerminateProcess(process, 1) != 0 {
            WaitForSingleObject(process, INFINITE);
        }
        result
    }
}

// Stable Rust does not expose ChildExt::main_thread_handle yet. Only resume
// the initial thread owned by the suspended child we just assigned to the job.
fn start(pid: u32) -> io::Result<()> {
    // SAFETY: ToolHelp and thread handles are checked and owned. Thread identity
    // is checked again on the opened handle before resuming it.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut info = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut info);
        while found != 0 {
            if info.th32OwnerProcessID == pid {
                let thread = OpenThread(
                    THREAD_QUERY_LIMITED_INFORMATION | THREAD_SUSPEND_RESUME,
                    0,
                    info.th32ThreadID,
                );
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let thread = OwnedHandle::from_raw_handle(thread);
                if GetProcessIdOfThread(thread.as_raw_handle()) != pid
                    || ResumeThread(thread.as_raw_handle()) != 1
                {
                    return Err(io::Error::other("could not start job child"));
                }
                return Ok(());
            }
            found = Thread32Next(snapshot.as_raw_handle(), &mut info);
        }
        Err(io::Error::other(
            "main thread of suspended child unavailable",
        ))
    }
}

/// Stop this process at an irreversible handoff or watchdog boundary. A
/// normal CRT exit runs DLL detach callbacks which may be blocked behind
/// the same loader, I/O or runtime lock as the work being timed out.
pub fn exit_immediately(code: u32) -> ! {
    // SAFETY: only this process is targeted. No handle lookup or cleanup.
    unsafe {
        TerminateProcess(GetCurrentProcess(), code);
    }
    std::process::abort()
}
