//! Allowlisted handle inheritance and a process-bound two-way rendezvous.
//! A normally scheduled child can time out even if the parent dies between
//! CreateProcess and the final transfer. Never leave a suspended orphan.
use super::*;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use windows_security::startup::{Attributes, command_line};
use windows_sys::{
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation},
    Win32::{
        Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, FILETIME, GetHandleInformation,
            HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        System::Threading::*,
    },
};

pub(super) fn own(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: private helper receives only newly created, non-null handles.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

pub(super) fn duplicate(from: HANDLE, access: u32) -> io::Result<OwnedHandle> {
    let mut copy = null_mut();
    // SAFETY: both process handles denote this process, the source remains
    // live and the resulting duplicate is independently owned.
    unsafe {
        let process = GetCurrentProcess();
        let options = if access == 0 {
            DUPLICATE_SAME_ACCESS
        } else {
            0
        };
        if DuplicateHandle(process, from, process, &mut copy, access, 1, options) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    own(copy)
}

pub(super) fn event() -> io::Result<OwnedHandle> {
    windows_security::with_private_security(|security| {
        // SAFETY: a new, initially unset, manual-reset event with no name.
        own(unsafe { CreateEventW(security, 1, 0, null()) })
    })
}

pub(super) fn number(handle: &OwnedHandle) -> io::Result<i32> {
    i32::try_from(handle.as_raw_handle() as usize)
        .ok()
        .filter(|n| *n >= 3)
        .ok_or_else(unsafe_path)
}

/// # Safety
/// Use only during unique ownership of the handle inheritance table at
/// planned entry. A previously consumed handle has its inheritance bit cleared.
pub(super) unsafe fn inherited(number: i32) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    if number < 3 {
        return Err(unsafe_path());
    }
    let raw = number as usize as HANDLE;
    let mut flags = 0;
    // SAFETY: reject stdio and non-inherited handles before accepting any
    // ownership. No other application threads exist during this inspection.
    unsafe {
        if [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .iter()
            .any(|id| GetStdHandle(*id) == raw)
            || GetHandleInformation(raw, &mut flags) == 0
            || flags & HANDLE_FLAG_INHERIT == 0
            || SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0) == 0
        {
            return Err(unsafe_path());
        }
        Ok(OwnedHandle::from_raw_handle(raw))
    }
}

pub(crate) fn process_start(process: HANDLE) -> io::Result<u64> {
    let [mut start, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: real or pseudo process handle and separate writable times.
    if unsafe { GetProcessTimes(process, &mut start, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(start.dwHighDateTime) << 32 | u64::from(start.dwLowDateTime))
}

pub(super) fn verify_parent(parent: &OwnedHandle, ticket: &Ticket) -> io::Result<()> {
    let mut current = PROCESS_BASIC_INFORMATION::default();
    let mut path = vec![0u16; 32768];
    let mut chars = path.len() as u32;
    // SAFETY: query our own parent ID and the inherited process handle.
    // A PID taken from the ticket alone could refer to a different process.
    unsafe {
        if NtQueryInformationProcess(
            GetCurrentProcess(),
            ProcessBasicInformation,
            (&raw mut current).cast(),
            size_of_val(&current) as u32,
            null_mut(),
        ) < 0
            || current.InheritedFromUniqueProcessId != ticket.parent_pid as usize
            || GetProcessId(parent.as_raw_handle()) != ticket.parent_pid
            || process_start(parent.as_raw_handle())? != ticket.parent_started
            || QueryFullProcessImageNameW(parent.as_raw_handle(), 0, path.as_mut_ptr(), &mut chars)
                == 0
        {
            return Err(unsafe_path());
        }
    }
    let parent_path = OsString::from_wide(&path[..chars as usize]);
    // Require that the predecessor's entrypoint names this process's mapped
    // image too. The predecessor pins that name and its ancestors until exit.
    let _pins = pin_running_image(Path::new(&parent_path))?;
    Ok(())
}

pub(super) fn launch(
    path: &Path,
    args: &[OsString],
    inherited: &[&OwnedHandle],
) -> io::Result<OwnedHandle> {
    let exe = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let mut line = command_line(path.as_os_str(), args.iter().map(|a| a.as_os_str()))?;
    let raw: Vec<HANDLE> = inherited.iter().map(|h| h.as_raw_handle()).collect();
    let mut attrs = Attributes::new(1)?;
    // SAFETY: this handle array and the handles remain live through launch.
    unsafe {
        attrs.update(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            raw.as_ptr().cast(),
            size_of_val(raw.as_slice()),
        )?
    };
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attrs.as_ptr();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: the image is pinned, application and command line are separate,
    // terminated buffers, and inheritance is restricted to the list above.
    unsafe {
        if CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            null(),
            null(),
            &startup.StartupInfo,
            &mut info,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        drop(OwnedHandle::from_raw_handle(info.hThread));
        Ok(OwnedHandle::from_raw_handle(info.hProcess))
    }
}

pub(super) fn wait_first(handles: &[HANDLE], deadline: boot::BootDeadline) -> io::Result<usize> {
    loop {
        let remaining = std::time::Duration::from_secs(boot::BOOT_TIMEOUT_SECS)
            .checked_sub(deadline.elapsed()?)
            .filter(|duration| !duration.is_zero())
            .ok_or_else(expired)?;
        // Recheck the absolute deadline after suspend instead of waiting out
        // a stale relative timeout when the machine wakes.
        let timeout = remaining.as_nanos().div_ceil(1_000_000).min(1000) as u32;
        // SAFETY: the caller owns each handle through the bounded wait.
        let result =
            unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout) };
        match result {
            WAIT_TIMEOUT => continue,
            n if n.wrapping_sub(WAIT_OBJECT_0) < handles.len() as u32 => {
                return Ok((n - WAIT_OBJECT_0) as usize);
            }
            _ => return Err(io::Error::last_os_error()),
        }
    }
}

fn expired() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Core handoff deadline expired")
}
