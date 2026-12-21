//! Directory enumeration over one NT handle. The bounded caller decides
//! whether a truncation means a partial scan or a rejected snapshot.
use std::{
    ffi::OsString,
    fs::File,
    io,
    os::windows::{ffi::OsStringExt, io::AsRawHandle},
};
use windows_sys::Win32::{Foundation::ERROR_NO_MORE_FILES, Storage::FileSystem::*};

/// Caller owns the cursor exclusively. Used when a DELETE lease prohibits
/// reopening the directory with a second independent cursor.
pub fn enumerate_from_start(handle: &File, limit: usize) -> io::Result<Vec<OsString>> {
    enumerate_checked(handle, limit, &mut || Ok(()))
}

pub(crate) fn enumerate_checked(
    handle: &File,
    limit: usize,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    let mut words = vec![0u64; 8192];
    let mut mode = FileIdBothDirectoryRestartInfo;
    while names.len() < limit {
        check()?;
        let bytes = words.len() * 8;
        // SAFETY: writable, aligned storage of exactly bytes bytes. The cursor
        // advances synchronously and is local to the reopened handle.
        if unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                mode,
                words.as_mut_ptr().cast(),
                bytes as u32,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(error);
        }
        mode = FileIdBothDirectoryInfo;
        let mut offset = 0usize;
        loop {
            if !offset.is_multiple_of(8) || bytes - offset < size_of::<FILE_ID_BOTH_DIR_INFO>() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // SAFETY: offset is aligned and the whole fixed header is in bounds.
            let info = unsafe {
                &*words
                    .as_ptr()
                    .add(offset / 8)
                    .cast::<FILE_ID_BOTH_DIR_INFO>()
            };
            let len = info.FileNameLength as usize;
            let start = offset + std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
            if !len.is_multiple_of(2) || len > bytes - start {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // SAFETY: the variable length UTF-16 payload fits in the same buffer.
            let name = OsString::from_wide(unsafe {
                std::slice::from_raw_parts(words.as_ptr().cast::<u16>().add(start / 2), len / 2)
            });
            if name != "." && name != ".." {
                names.push(name);
                if names.len() == limit {
                    return Ok(names);
                }
            }
            let next = info.NextEntryOffset as usize;
            if next == 0 {
                break;
            }
            if next > bytes - offset {
                return Err(io::ErrorKind::InvalidData.into());
            }
            offset += next;
        }
    }
    Ok(names)
}
