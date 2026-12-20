//! Windows process creation helpers. Keep command-line encoding and
//! ownership of the attribute buffer common to every launch policy.
use std::{
    ffi::{OsStr, c_void},
    io,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    ptr::{null, null_mut},
};
use windows_sys::{
    Wdk::Foundation::{NtQueryObject, ObjectBasicInformation},
    Win32::{
        Foundation::RtlNtStatusToDosError,
        System::{Threading::*, WindowsProgramming::PUBLIC_OBJECT_BASIC_INFORMATION},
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

/// A background desktop application needs no new console window.
pub fn hide_console(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(CREATE_NO_WINDOW);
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

/// Only an output pipe can carry a one-way GUI acknowledgement.
pub fn require_pipe_writer(file: &std::fs::File) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_DATA, FILE_TYPE_PIPE, FILE_WRITE_DATA, GetFileType,
    };
    // SAFETY: the borrowed file owns the handle throughout this query.
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_PIPE
        || granted_access(file)? & (FILE_READ_DATA | FILE_WRITE_DATA) != FILE_WRITE_DATA
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a write-only report pipe",
        ));
    }
    Ok(())
}

pub struct Attributes(Vec<usize>);
impl Attributes {
    pub fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: sizing query followed by pointer-aligned, owned storage.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes);
            if bytes == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut data = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            if InitializeProcThreadAttributeList(data.as_mut_ptr().cast(), count, 0, &mut bytes)
                == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(data))
        }
    }
    pub fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
    /// # Safety
    /// The caller must supply the value and length for this attribute and
    /// retain all referenced resources until after the list is dropped.
    pub unsafe fn update(
        &mut self,
        attribute: u32,
        value: *const c_void,
        bytes: usize,
    ) -> io::Result<()> {
        // SAFETY: the attribute payload is guaranteed by the caller.
        if unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                value,
                bytes,
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: constructed only for an initialized list.
        unsafe {
            DeleteProcThreadAttributeList(self.as_ptr());
        }
    }
}

pub fn command_line<'a>(
    program: &OsStr,
    args: impl IntoIterator<Item = &'a OsStr>,
) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    quote(&mut line, program);
    for arg in args {
        line.push(32);
        quote(&mut line, arg);
    }
    if line.len() >= 32767 || line.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    line.push(0);
    Ok(line)
}

// Quote each argument according to Windows CRT backslash and quote rules.
fn quote(line: &mut Vec<u16>, arg: &OsStr) {
    line.push(34);
    let mut slashes = 0;
    for c in arg.encode_wide() {
        if c == 92 {
            slashes += 1;
            continue;
        }
        let count = if c == 34 { slashes * 2 + 1 } else { slashes };
        line.extend(std::iter::repeat_n(92, count));
        line.push(c);
        slashes = 0;
    }
    line.extend(std::iter::repeat_n(92, slashes * 2));
    line.push(34);
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use std::{fs::File, os::windows::io::OwnedHandle};

    #[test]
    fn only_the_write_end_of_a_pipe_can_acknowledge_an_update() {
        let (read, write) = io::pipe().unwrap();
        require_pipe_writer(&File::from(OwnedHandle::from(write))).unwrap();
        assert!(require_pipe_writer(&File::from(OwnedHandle::from(read))).is_err());
        assert!(require_pipe_writer(&tempfile::tempfile().unwrap()).is_err());
    }
}
