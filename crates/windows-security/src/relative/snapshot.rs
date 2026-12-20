//! Admission of one source object for a non-executable host data copy.
use super::{check_name, component, denied, open_relative};
use std::{fs::File, io, os::windows::io::AsRawHandle, path::Path};
use windows_sys::{
    Wdk::Storage::FileSystem::FILE_OPEN,
    Win32::{
        Foundation::{ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES},
        Storage::FileSystem::*,
    },
};

/// Use the same explicit user owner for every staged object, including
/// when an elevated token would otherwise select the Administrators group.
/// The descriptor cannot escape its allocation or be used on existing data.
pub(crate) struct StagedObjects<'a>(&'a windows_sys::Win32::Security::SECURITY_ATTRIBUTES);
impl StagedObjects<'_> {
    pub(crate) fn with_acl<T>(
        acl: &str,
        copy: impl FnOnce(&StagedObjects<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        crate::with_directory_security(acl, |security| {
            // SAFETY: The host keeps both attributes and descriptor live
            // until copy returns, including all synchronous NtCreateFile calls.
            copy(&StagedObjects(unsafe { &*security }))
        })
    }
    pub(crate) fn create(&self, parent: &File, name: &Path, directory: bool) -> io::Result<File> {
        use windows_sys::Wdk::Storage::FileSystem::{
            FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE,
        };
        let (access, kind) = if directory {
            (FILE_TRAVERSE, FILE_DIRECTORY_FILE)
        } else {
            (FILE_GENERIC_WRITE, FILE_NON_DIRECTORY_FILE)
        };
        super::open_with_security(
            parent,
            &mut component(name)?,
            access,
            kind,
            FILE_CREATE,
            FILE_SHARE_READ,
            Some(self.0),
        )
    }
}

/// No sharing for writers or deleters, including those that were already
/// writing. Retain the handle through the final comparison of all names.
pub(crate) fn open_source(parent: &File, name: &Path) -> io::Result<File> {
    check_name(name.to_str().ok_or_else(denied)?)?;
    let file = open_relative(
        parent,
        &mut component(name)?,
        FILE_GENERIC_READ,
        0,
        FILE_OPEN,
        FILE_SHARE_READ,
    )?;
    require_unnamed_stream(&file)?;
    Ok(file)
}

/// Do not silently discard an alternate stream such as Zone.Identifier.
/// NTFS directories can have no streams, ordinary files have ::$DATA.
pub(crate) fn require_unnamed_stream(file: &File) -> io::Result<()> {
    let mut buffer = [0u64; 128];
    let directory = file.metadata()?.is_dir();
    // SAFETY: the aligned buffer has the supplied size. An insufficient
    // buffer indicates an unaccepted stream layout and is never retried.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStreamInfo,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
        )
    } == 0
    {
        let err = io::Error::last_os_error();
        if directory
            && matches!(
                err.raw_os_error().map(|n| n as u32),
                Some(ERROR_HANDLE_EOF | ERROR_NO_MORE_FILES)
            )
        {
            return Ok(());
        }
        return Err(err);
    }
    // SAFETY: the aligned storage is larger than the fixed header.
    let info = unsafe { &*buffer.as_ptr().cast::<FILE_STREAM_INFO>() };
    if info.NextEntryOffset != 0 {
        return Err(denied());
    }
    if directory && info.StreamNameLength == 0 {
        return Ok(());
    }
    let expected = (*b"::$DATA").map(u16::from);
    if info.StreamNameLength as usize != size_of_val(&expected) {
        return Err(denied());
    }
    // SAFETY: the fixed seven UTF-16 units fit in the initialized backing buffer.
    let name = unsafe {
        std::slice::from_raw_parts(
            buffer
                .as_ptr()
                .cast::<u8>()
                .add(std::mem::offset_of!(FILE_STREAM_INFO, StreamName))
                .cast::<u16>(),
            expected.len(),
        )
    };
    if name != expected {
        return Err(denied());
    }
    Ok(())
}
