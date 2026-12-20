//! NT handle-relative operations for the shared region walk.
use super::*;
use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
use windows_security::relative;
use windows_sys::Win32::{Foundation::ERROR_NO_MORE_FILES, Storage::FileSystem::*};

fn child(name: &OsStr) -> io::Result<&Path> {
    let path = Path::new(name);
    if !matches!(path.components().next(),Some(Component::Normal(component)) if component==name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(path)
}

fn checked(result: io::Result<File>, name: &OsStr) -> io::Result<File> {
    result.map_err(|error| match error.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotADirectory => changed(Path::new(name)),
        _ => error,
    })
}

pub fn open_child_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    checked(relative::open_directory(parent, child(name)?), name)
}
pub fn open_child_file(parent: &File, name: &OsStr) -> io::Result<File> {
    checked(relative::open_file(parent, child(name)?), name)
}
pub fn open_or_create_child_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    match open_child_directory(parent, name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match relative::create_directory(parent, child(name)?) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    open_child_directory(parent, name)
                }
                result => result,
            }
        }
        result => result,
    }
}

fn open_any(dir: &File, name: &OsStr) -> io::Result<File> {
    let path = child(name)?;
    match relative::open_directory(dir, path) {
        Ok(file) => Ok(file),
        Err(_) => open_child_file(dir, name),
    }
}

impl TargetSelection {
    pub(super) fn open_collecting(
        &self,
        before: &mut dyn FnMut(&Path),
        collect: Option<&mut Vec<Ancestor>>,
    ) -> io::Result<OpenedTarget> {
        let (parent, name, mut seen) = self.walk_collecting(before, collect, false)?;
        let fd = if let Some((parent, name)) = parent.zip(name) {
            seen.push(&name);
            before(&seen);
            open_any(&parent, &name)?
        } else {
            before(&seen);
            relative::open_root(&seen)?
        };
        if self.relative.as_os_str().is_empty() {
            self.check_identity(&fd)?;
        }
        let kind = if fd.metadata()?.is_dir() {
            TargetKind::Directory
        } else {
            TargetKind::File
        };
        Ok(OpenedTarget { fd, kind })
    }
    pub fn open_pass_through_observed(&self, before: &mut dyn FnMut(&Path)) -> io::Result<File> {
        let target = self.open_observed(before)?;
        if target.kind() != TargetKind::Directory {
            return Err(changed(&self.location()));
        }
        Ok(target.into_file())
    }
}

pub fn create_child_file(
    dir: &File,
    name: &OsStr,
    permissions: &std::fs::Permissions,
) -> io::Result<File> {
    let file = relative::create_new(dir, child(name)?)?;
    file.set_permissions(permissions.clone())?;
    Ok(file)
}

pub fn create_temp_file(dir: &File) -> io::Result<(File, OsString)> {
    let name = OsString::from(format!(".tmp{}", uuid::Uuid::new_v4().simple()));
    let file = relative::create_new(dir, child(&name)?)?;
    Ok((file, name))
}

pub fn remove_child_file(dir: &File, name: &OsStr) -> io::Result<()> {
    relative::remove(dir, child(name)?)
}
pub fn rename_child(dir: &File, from: &OsStr, to: &OsStr) -> io::Result<()> {
    relative::rename(dir, child(from)?, child(to)?)
}

pub fn stat_child(parent: &File, name: &OsStr) -> io::Result<ChildStat> {
    let fd = open_any(parent, name)?;
    let meta = fd.metadata()?;
    Ok(ChildStat {
        kind: if meta.is_dir() {
            ChildKind::Directory
        } else {
            ChildKind::File
        },
        mode: 0,
        size: meta.len(),
    })
}

pub fn list_directory_names(dir: &File) -> io::Result<Vec<OsString>> {
    list_directory_names_bounded(dir, usize::MAX)
}

/// Read a fresh enumeration cursor on the already-pinned object, never its path.
pub fn list_directory_names_bounded(dir: &File, limit: usize) -> io::Result<Vec<OsString>> {
    let handle = relative::enumeration_cursor(dir)?;
    if windows_security::identity(&handle)? != windows_security::identity(dir)? {
        return Err(changed(Path::new(".")));
    }
    enumerate_from_start(&handle, limit)
}

/// Caller owns the cursor exclusively. Used when a DELETE lease prohibits
/// reopening the directory with a second independent cursor.
pub(crate) fn enumerate_from_start(handle: &File, limit: usize) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    let mut words = vec![0u64; 8192];
    let mut mode = FileIdBothDirectoryRestartInfo;
    while names.len() < limit {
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

/// The Unix mode and uid have no Windows equivalent. Callers must use ACLs,
/// rather than interpreting these handles as POSIX permission data.
pub fn stat_fd_meta(fd: &File) -> io::Result<ChildMeta> {
    let (dev, ino) = windows_security::identity(fd)?;
    let metadata = fd.metadata()?;
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: a live handle and writable storage matching the selected class.
    if unsafe {
        GetFileInformationByHandleEx(
            fd.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let timestamp = |ticks: i64| {
        (
            ticks.div_euclid(10_000_000) - 11_644_473_600,
            ticks.rem_euclid(10_000_000) * 100,
        )
    };
    let (ctime_sec, ctime_nsec) = timestamp(info.ChangeTime);
    let (mtime_sec, mtime_nsec) = timestamp(info.LastWriteTime);
    Ok(ChildMeta {
        kind: if metadata.is_dir() {
            ChildKind::Directory
        } else {
            ChildKind::File
        },
        size: metadata.len(),
        dev,
        ino,
        ctime_sec,
        ctime_nsec,
        mtime_sec,
        mtime_nsec,
    })
}

pub fn stat_child_meta(parent: &File, name: &OsStr) -> io::Result<ChildMeta> {
    stat_fd_meta(&open_any(parent, name)?)
}

pub fn open_absolute_directory(path: &Path) -> io::Result<PinnedDirectory> {
    let root = volume(path)?;
    let mut fd = relative::open_root(root)?;
    let mut ancestors = Vec::new();
    for name in plain_names(
        path.strip_prefix(root)
            .map_err(|_| io::ErrorKind::InvalidInput)?,
    )? {
        ancestors.push(stat_fd_meta(&fd)?);
        fd = open_child_directory(&fd, name)?;
    }
    let meta = stat_fd_meta(&fd)?;
    Ok(PinnedDirectory {
        fd,
        meta,
        ancestors,
    })
}

/// Materialize the parent directories of *all* links before inspecting any
/// targets. A link may point at a directory containing only another link.
pub fn restore_local_links<'a>(
    root: &Path,
    links: &[(&'a str, &[u8])],
) -> Result<(), (&'a str, io::Error)> {
    let parent = |path: &str| -> io::Result<File> {
        let mut dir = relative::open_root(root)?;
        let mut parts = Path::new(path).components();
        if !matches!(parts.next_back(), Some(Component::Normal(_))) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = open_or_create_child_directory(&dir, name)?;
        }
        Ok(dir)
    };
    for &(name, _) in links {
        parent(name).map_err(|error| (name, error))?;
    }
    for &(name, target) in links {
        parent(name)
            .and_then(|dir| relative::create_local_symlink(root, Path::new(name), &dir, target))
            .map_err(|error| (name, error))?;
    }
    Ok(())
}
