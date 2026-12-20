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
