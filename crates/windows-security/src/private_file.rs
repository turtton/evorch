use crate::{validate_private_file, with_private_security};
use std::{
    fs::File,
    io,
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    path::Path,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_FLAG_OPEN_REPARSE_POINT, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING,
    },
};

/// Create a user-only file or validate an existing file before any write.
/// The parent directory must already be trusted. Never allow a disposition
/// which could truncate an unverified object during the open itself.
pub fn create_file(path: &Path, access: u32, sharing: u32, creation: u32) -> io::Result<File> {
    if !matches!(creation, CREATE_NEW | OPEN_ALWAYS | OPEN_EXISTING) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    with_private_security(|security| {
        // SAFETY: both the terminated name and protected security descriptor remain live.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                sharing,
                security,
                creation,
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful CreateFileW transferred this handle.
        let file = unsafe { File::from_raw_handle(handle) };
        validate_private_file(&file)?;
        Ok(file)
    })
}

/// Replace a flushed file within its directory, or install a new state directory
/// without replacing a concurrently initialized one. Windows cannot fsync a directory.
pub fn publish(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
        if name.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        name.push(0);
        Ok(name)
    }
    let from = wide(from)?;
    let to = wide(to)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // SAFETY: both names are terminated UTF-16 buffers valid until MoveFileExW returns.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
