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

/// Flush and atomically install a file below a private local directory.
/// Refuse an existing link or an untrusted destination. The caller supplies
/// an absolute directory and a single file name.
/// Check whether publication is still wanted after all writes have
/// completed. A false result keeps the previous file intact.
pub fn replace_private_if(
    parent: &Path,
    name: &Path,
    bytes: &[u8],
    commit: impl FnOnce() -> bool,
) -> io::Result<bool> {
    use crate::{identity, open_private, relative};
    use std::io::Write;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE};

    let _pins = relative::pin_directory(parent)?;
    let dir = open_private(parent)?;
    relative::check_name(name.to_str().ok_or(io::ErrorKind::InvalidInput)?)?;
    match relative::open_file(&dir, name) {
        Ok(existing) => validate_private_file(&existing)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let temp = std::path::PathBuf::from(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let mut file = create_file(
        &parent.join(&temp),
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
        0,
        CREATE_NEW,
    )?;
    let id = identity(&file)?;
    let published = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        if !commit() {
            return Ok(false);
        }
        relative::rename_open(&dir, &file, name, true)?;
        Ok(true)
    })();
    if !matches!(published, Ok(true)) {
        drop(file);
        let _ = relative::remove_checked(&dir, &temp, false, id);
    }
    published
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replace_private(parent: &Path, name: &Path, bytes: &[u8]) -> io::Result<bool> {
        replace_private_if(parent, name, bytes, || true)
    }

    #[test]
    fn replaces_only_private_single_link_files_inside_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("private");
        crate::create_private(&dir).unwrap();
        let name = Path::new("last.json");
        let path = dir.join(name);
        replace_private(&dir, name, b"first").unwrap();
        assert!(!replace_private_if(&dir, name, b"cancelled", || false).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        replace_private(&dir, name, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert!(replace_private(&dir, Path::new(r"..\bad"), b"bad").is_err());
        assert!(replace_private(&dir, Path::new("file:stream"), b"bad").is_err());
        std::fs::hard_link(&path, dir.join("alias")).unwrap();
        assert!(replace_private(&dir, name, b"bad").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);
    }
}
