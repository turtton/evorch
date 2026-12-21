//! Windows lease comparisons use the open object, including the volume.
//! Open the entry itself so a junction or symlink never proves ownership.
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
pub(super) use windows_security::identity;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GetDiskFreeSpaceExW,
    GetFileInformationByHandleEx, GetTempPathW,
};
pub(super) type Identity = (u64, u64);

pub(super) fn open_entry(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn entry_identity(path: &Path) -> io::Result<Identity> {
    identity(&open_entry(path)?)
}

pub(super) fn lock_options(options: &mut OpenOptions) {
    // Cooperating processes can open and lock the same object, but the
    // directory entry cannot be replaced while a writer holds the handle.
    options
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

/// Charge the destination volume, including a mounted directory or junction.
pub(super) fn volume(directory: &Path) -> io::Result<u64> {
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(directory)?;
    if !handle.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the directory remains open, and FileIdInfo specifies the provided buffer type.
    if unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.VolumeSerialNumber)
}

pub(super) fn available_space(directory: &Path) -> io::Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    let path = directory.canonicalize()?;
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    // UNC paths require a trailing backslash.
    if wide.last().copied() != Some(u16::from(b'\\')) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    let mut available = 0;
    // SAFETY: terminated canonical path and writable result. The first result
    // honors the calling user's quota. The total and global free counts are unused.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

/// Match the native SQLite VFS's winGetTempname rather than Unix TMPDIR.
pub(super) fn scratch_directory() -> io::Result<std::path::PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    let mut buffer = vec![0u16; 32768];
    // SAFETY: writable UTF-16 buffer, length in code units.
    let length = unsafe { GetTempPathW(buffer.len() as u32, buffer.as_mut_ptr()) } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= buffer.len() {
        return Err(io::Error::other("SQLite scratch path too long"));
    }
    Ok(OsString::from_wide(&buffer[..length]).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_checks_use_existing_directories_and_per_volume_identity() {
        let base = tempfile::tempdir().unwrap();
        let child = base.path().join("日本語");
        assert!(available_space(&child).is_err());
        std::fs::create_dir(&child).unwrap();
        assert_eq!(volume(base.path()).unwrap(), volume(&child).unwrap());
        super::super::offline::require_space(&child, 0).unwrap();
        assert!(super::super::offline::require_space(&child, u64::MAX).is_err());
        assert!(scratch_directory().unwrap().is_dir());
    }
}
