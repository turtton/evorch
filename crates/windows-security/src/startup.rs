//! Checks on a handle inherited at process start.
use std::{io, os::windows::io::AsRawHandle, ptr::null_mut};
use windows_sys::{
    Wdk::Foundation::{NtQueryObject, ObjectBasicInformation},
    Win32::{
        Foundation::RtlNtStatusToDosError,
        System::WindowsProgramming::PUBLIC_OBJECT_BASIC_INFORMATION,
    },
};

/// Check the rights on this particular handle, independent of the object's
/// DACL and any other handles retained by another process.
pub fn granted_access(handle: &impl AsRawHandle) -> io::Result<u32> {
    let mut info = PUBLIC_OBJECT_BASIC_INFORMATION::default();
    // SAFETY: the handle is borrowed and the fixed output buffer matches
    // ObjectBasicInformation. No variable-size object name is queried.
    let status = unsafe {
        NtQueryObject(
            handle.as_raw_handle(),
            ObjectBasicInformation,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    };
    if status < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    Ok(info.GrantedAccess)
}

/// Take an inherited standard handle as a non-inheritable file and
/// replace the CRT descriptor and process stdin with NUL.
///
/// # Safety
/// Only at process entry with exclusive access to standard input. No
/// other thread may hold or use the inherited standard handle.
pub unsafe fn take_stdin() -> io::Result<std::fs::File> {
    use std::os::windows::io::AsHandle;
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation},
        Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType},
        System::Console::{GetStdHandle, STD_INPUT_HANDLE},
    };
    // SAFETY: process entry, before borrowing stdin. GUI applications
    // without a console need not have any standard handles.
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if input.is_null() || input == INVALID_HANDLE_VALUE {
        return Err(io::Error::other("missing inherited standard input"));
    }
    let file = std::fs::File::from(io::stdin().as_handle().try_clone_to_owned()?);
    // SAFETY: exclusive ownership per caller. The CRT updates the Win32
    // standard handle too. Check it before any other child can start.
    unsafe {
        if SetHandleInformation(file.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        let null = libc::open(c"NUL".as_ptr(), libc::O_RDWR | libc::O_NOINHERIT);
        if null < 0 {
            return Err(io::Error::other("cannot open NUL"));
        }
        let redirected = libc::dup2(null, 0);
        libc::close(null);
        if redirected != 0 || GetFileType(GetStdHandle(STD_INPUT_HANDLE)) != FILE_TYPE_CHAR {
            return Err(io::Error::other("cannot detach inherited standard input"));
        }
    }
    Ok(file)
}
