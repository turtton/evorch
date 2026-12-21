//! Handle-relative, one-component-at-a-time opens. In particular an intermediate
//! junction cannot redirect a caller after it has selected a project root.
use super::{denied, identity};
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, Prefix},
    ptr::{null, null_mut},
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
            FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
            FileRenameInformation, NtCreateFile, NtSetInformationFile,
        },
    },
    Win32::{
        Foundation::{OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING},
        Storage::FileSystem::*,
        System::IO::IO_STATUS_BLOCK,
    },
};

fn component(path: &Path) -> io::Result<Vec<u16>> {
    let Some(Component::Normal(name)) = path.components().next() else {
        return Err(denied());
    };
    if name != path.as_os_str() {
        return Err(denied());
    }
    let units: Vec<_> = name.encode_wide().collect();
    if units.len() > 255
        || units.iter().any(|c| matches!(*c, 0 | 58 | 47 | 92))
        || matches!(units.last(), Some(32 | 46))
    {
        return Err(denied());
    }
    Ok(units)
}
fn status(code: i32) -> io::Result<()> {
    if code < 0 {
        // SAFETY: pure status code translation.
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(code) } as i32,
        ))
    } else {
        Ok(())
    }
}
fn child(
    directory: &File,
    path: &Path,
    access: u32,
    kind: u32,
    disposition: u32,
) -> io::Result<File> {
    open_relative(
        directory,
        &mut component(path)?,
        access,
        kind,
        disposition,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )
}

/// An empty NT relative name reopens the directory itself. Request enumeration
/// rights on this handle only. A duplicated handle would share the cursor.
pub fn enumeration_cursor(directory: &File) -> io::Result<File> {
    open_relative(
        directory,
        &mut [],
        FILE_LIST_DIRECTORY,
        FILE_DIRECTORY_FILE,
        FILE_OPEN,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )
}

/// A traversal handle may lack READ_CONTROL. Reopen just the pinned
/// directory, never any ancestor or the current object at its old path.
pub fn verify_private_directory(directory: &File) -> io::Result<()> {
    let acl = open_relative(
        directory,
        &mut [],
        READ_CONTROL,
        FILE_DIRECTORY_FILE,
        FILE_OPEN,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )?;
    if identity(directory)? != identity(&acl)? {
        return Err(denied());
    }
    super::verify_private(&acl)
}

fn open_relative(
    directory: &File,
    units: &mut [u16],
    access: u32,
    kind: u32,
    disposition: u32,
    share: u32,
) -> io::Result<File> {
    open_with_security(directory, units, access, kind, disposition, share, None)
}

fn open_with_security(
    directory: &File,
    units: &mut [u16],
    access: u32,
    kind: u32,
    disposition: u32,
    share: u32,
    security: Option<&windows_sys::Win32::Security::SECURITY_ATTRIBUTES>,
) -> io::Result<File> {
    let len = (units.len() * 2) as u16;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: if units.is_empty() {
            null_mut()
        } else {
            units.as_mut_ptr()
        },
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: directory.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: security.map_or(null(), |s| s.lpSecurityDescriptor.cast()),
        ..Default::default()
    };
    let mut handle = null_mut();
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: a synchronous call with live directory, name and output storage.
    // Only a successful call transfers ownership of a new handle.
    let file = unsafe {
        status(NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            &mut iosb,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            kind | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        ))?;
        File::from_raw_handle(handle)
    };
    identity(&file)?;
    Ok(file)
}

/// Pin every directory leading to an absolute local file, including its
/// immediate parent. Keep the handles until the path-based API is finished.
pub fn pin_parents(path: &Path) -> io::Result<Vec<File>> {
    pin_directory(path.parent().ok_or_else(denied)?)
}

/// Pin an absolute directory and each of its parents against replacement.
/// Only local drive paths with no reparse points are accepted.
pub fn pin_directory(path: &Path) -> io::Result<Vec<File>> {
    let root = path.ancestors().last().ok_or_else(denied)?;
    pin_descendants(
        open_root(root)?,
        path.strip_prefix(root).map_err(|_| denied())?,
    )
}

/// Keep the verified root and every intermediate directory alive together.
pub(crate) fn pin_descendants(root: File, path: &Path) -> io::Result<Vec<File>> {
    pin_with(root, path, open_directory)
}

/// Create missing private components relative to pinned ancestors. Never
/// create through a junction, even when several ancestors are missing.
pub(crate) fn pin_or_create(root: File, path: &Path) -> io::Result<Vec<File>> {
    pin_with(root, path, |parent, name| {
        match open_directory(parent, name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match create_private_directory(parent, name) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        open_directory(parent, name)
                    }
                    result => result,
                }
            }
            result => result,
        }
    })
}

fn pin_with(
    root: File,
    path: &Path,
    next: impl Fn(&File, &Path) -> io::Result<File>,
) -> io::Result<Vec<File>> {
    let mut guards = vec![root];
    for part in path.components() {
        let parent = guards.last().ok_or_else(denied)?;
        let Component::Normal(name) = part else {
            return Err(denied());
        };
        guards.push(next(parent, Path::new(name))?);
    }
    Ok(guards)
}

pub fn open_root(path: &Path) -> io::Result<File> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(denied());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || parts.next() != Some(Component::RootDir)
    {
        return Err(denied());
    }
    let mut root = prefix.as_os_str().to_owned();
    root.push("\\");
    let volume = OpenOptions::new()
        .access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)?;
    identity(&volume)?;
    open_directory(&volume, parts.as_path())
}
pub fn open_directory(root: &File, path: &Path) -> io::Result<File> {
    let mut dir = root.try_clone()?;
    for part in path.components() {
        dir = child(
            &dir,
            Path::new(part.as_os_str()),
            FILE_TRAVERSE,
            FILE_DIRECTORY_FILE,
            FILE_OPEN,
        )?;
    }
    Ok(dir)
}
/// A nonexclusive hint for maintenance scans. Do not authorize deletion
/// from this timestamp. The directory and file can change during the probe.
pub fn private_child_modified(
    base: &File,
    directory: &Path,
    name: &Path,
) -> io::Result<std::time::SystemTime> {
    let shared = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let dir = open_relative(
        base,
        &mut component(directory)?,
        FILE_TRAVERSE | READ_CONTROL,
        FILE_DIRECTORY_FILE,
        FILE_OPEN,
        shared,
    )?;
    super::verify_private(&dir)?;
    let file = open_relative(
        &dir,
        &mut component(name)?,
        READ_CONTROL,
        FILE_NON_DIRECTORY_FILE,
        FILE_OPEN,
        shared,
    )?;
    super::validate_private_file(&file)?;
    file.metadata()?.modified()
}

pub fn open_file(root: &File, path: &Path) -> io::Result<File> {
    let parent = open_directory(root, path.parent().ok_or_else(denied)?)?;
    child(
        &parent,
        Path::new(path.file_name().ok_or_else(denied)?),
        FILE_GENERIC_READ,
        FILE_NON_DIRECTORY_FILE,
        FILE_OPEN,
    )
}
/// Create a fresh single component with an explicit user owner and DACL.
/// A process with an elevated token can have Administrators as default owner.
pub fn create_private_file(dir: &File, name: &Path) -> io::Result<File> {
    let file = StagedObjects::with_acl("", |objects| objects.create(dir, name, false))?;
    super::validate_private_file(&file)?;
    Ok(file)
}

/// The directory counterpart to create_private_file. ACLs apply at creation.
pub fn create_private_directory(dir: &File, name: &Path) -> io::Result<File> {
    let child = StagedObjects::with_acl("", |objects| objects.create(dir, name, true))?;
    verify_private_directory(&child)?;
    Ok(child)
}

pub fn create_new(dir: &File, name: &Path) -> io::Result<File> {
    child(
        dir,
        name,
        FILE_GENERIC_WRITE,
        FILE_NON_DIRECTORY_FILE,
        FILE_CREATE,
    )
}
pub fn rename(dir: &File, from: &Path, to: &Path) -> io::Result<()> {
    rename_with(dir, from, to, true)
}
pub fn rename_with(dir: &File, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let source = child(dir, from, DELETE, FILE_NON_DIRECTORY_FILE, FILE_OPEN)?;
    rename_open(dir, &source, to, replace)
}

/// Rename the very file opened with DELETE permission. In particular, a
/// publisher can keep its temporary file exclusive until the rename.
pub(crate) fn rename_open(dir: &File, source: &File, to: &Path, replace: bool) -> io::Result<()> {
    let name = component(to)?;
    let bytes = name.len() * 2;
    let len = size_of::<FILE_RENAME_INFORMATION>() + bytes;
    let mut storage = vec![0usize; len.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: aligned zeroed storage includes the variable-length UTF-16 name.
    // Both handles and the allocation remain live through the synchronous rename.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = replace;
        (*info).RootDirectory = dir.as_raw_handle();
        (*info).FileNameLength = bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast(),
            name.len(),
        );
        status(NtSetInformationFile(
            source.as_raw_handle(),
            &mut iosb,
            info.cast(),
            len as u32,
            FileRenameInformation,
        ))
    }
}
pub fn remove(dir: &File, name: &Path) -> io::Result<()> {
    let source = child(dir, name, DELETE, FILE_NON_DIRECTORY_FILE, FILE_OPEN)?;
    delete(source)
}
/// Remove a selected cleanup entry, including read-only Git objects, only
/// while holding the previously observed identity. Ordinary file removal
/// does not opt into read-only deletion.
pub fn remove_checked(
    dir: &File,
    name: &Path,
    is_directory: bool,
    expected: (u64, u64),
) -> io::Result<()> {
    let kind = if is_directory {
        FILE_DIRECTORY_FILE
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    let source = child(dir, name, DELETE, kind, FILE_OPEN)?;
    if identity(&source)? != expected {
        return Err(denied());
    }
    if !is_directory && source.metadata()?.permissions().readonly() {
        // Git for Windows marks loose objects and packs read-only. Apply
        // the exception to this disposition only. Never clear attributes
        // on a name or leave a surviving object writable on failure.
        let info = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        // SAFETY: the same identity-checked DELETE handle and fixed-size
        // input remain live throughout the synchronous call.
        if unsafe {
            SetFileInformationByHandle(
                source.as_raw_handle(),
                FileDispositionInfoEx,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        return Ok(());
    }
    delete(source)
}
/// A deletion lease conflicts with open_private directory leases. The
/// caller can inspect the exact object and delete without a second lookup.
/// Never follow a reparse point or accept a multiply linked file.
pub struct Removal(File);
impl Removal {
    /// Exclusively create a non-shared marker in a pinned private directory.
    /// Closing without explicit removal leaves interruption evidence behind.
    pub fn create_lock(parent: &File, name: &Path) -> io::Result<Self> {
        verify_private_directory(parent)?;
        check_name(name.to_str().ok_or_else(denied)?)?;
        Ok(Self(open_relative(
            parent,
            &mut component(name)?,
            FILE_GENERIC_WRITE | DELETE,
            FILE_NON_DIRECTORY_FILE,
            FILE_CREATE,
            0,
        )?))
    }

    pub fn open(parent: &File, name: &Path) -> io::Result<Self> {
        Self::for_removal(parent, name, None)
    }
    pub(crate) fn for_removal(
        parent: &File,
        name: &Path,
        owner: Option<&crate::appcontainer::ScratchOwner>,
    ) -> io::Result<Self> {
        let file = open_relative(
            parent,
            &mut component(name)?,
            FILE_GENERIC_READ | DELETE,
            0,
            FILE_OPEN,
            FILE_SHARE_READ,
        )?;
        super::verify(&file, super::SE_FILE_OBJECT, false, owner)
            .map_err(|e| io::Error::new(e.kind(), format!("check removal owner: {e}")))?;
        Ok(Self(file))
    }
    pub fn file(&self) -> &File {
        &self.0
    }
    pub fn remove(self) -> io::Result<()> {
        delete(self.0)
    }
}

fn delete(source: File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: valid live handle, fixed-size initialized structure.
    if unsafe {
        SetFileInformationByHandle(
            source.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn create_directory(dir: &File, name: &Path) -> io::Result<File> {
    child(dir, name, FILE_TRAVERSE, FILE_DIRECTORY_FILE, FILE_CREATE)
}

fn check_syntax(name: &str) -> io::Result<()> {
    component(Path::new(name))?;
    if name
        .chars()
        .any(|c| c.is_control() || "<>\"|?*".contains(c))
    {
        return Err(denied());
    }
    Ok(())
}

pub fn check_name(name: &str) -> io::Result<()> {
    check_syntax(name)?;
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    let number = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    if matches!(
        stem.as_str(),
        "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
    ) || number.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
    {
        return Err(denied());
    }
    Ok(())
}

/// Require a long name even for entries that do not exist yet. An 8.3
/// spelling may resolve to an existing object as the tree is populated.
pub fn check_long_name(name: &str) -> io::Result<()> {
    check_name(name)?;
    reject_short_alias(name)
}

/// An opaque regular-file label in a comparison of two Git trees can
/// describe a DOS device name from another OS. Never use for an OS path.
#[cfg(feature = "diff-worker")]
pub(crate) fn check_git_label(name: &str) -> io::Result<()> {
    check_syntax(name)?;
    reject_short_alias(name)
}

fn reject_short_alias(name: &str) -> io::Result<()> {
    let stem = name.split('.').next().unwrap_or_default();
    if stem
        .rsplit_once('~')
        .is_some_and(|(_, suffix)| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(denied());
    }
    Ok(())
}

mod enumerate;
pub(crate) use enumerate::enumerate_checked;
pub use enumerate::enumerate_from_start;
mod snapshot;
mod staged;
pub(crate) use snapshot::StagedObjects;
pub use snapshot::{open_source, require_unnamed_stream};
pub use staged::StagedFile;

mod transaction;
pub use transaction::local_ntfs;
pub(crate) use transaction::{Replacement, absent, create_guarded, replace_guarded};
pub use transaction::{Update, replace_if_unchanged};
mod symlink;
pub use symlink::create_local_symlink;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checked_cleanup_can_remove_readonly_git_objects_but_not_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open_root(tmp.path()).unwrap();
        let name = Path::new("loose-object");
        let path = tmp.path().join(name);
        let other = tmp.path().join("other");
        std::fs::write(&path, b"git object").unwrap();
        let id = identity(&open_file(&dir, name).unwrap()).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();

        assert!(remove_checked(&dir, name, false, (id.0, id.1 ^ 1)).is_err());
        assert!(std::fs::metadata(&path).unwrap().permissions().readonly());
        remove_checked(&dir, name, false, id).unwrap();
        assert!(!path.try_exists().unwrap());

        std::fs::write(&path, b"outside").unwrap();
        let id = identity(&open_file(&dir, name).unwrap()).unwrap();
        std::fs::hard_link(&path, &other).unwrap();
        assert!(remove_checked(&dir, name, false, id).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"outside");
        assert!(path.is_file());
    }

    #[test]
    fn relative_operations_stay_inside_the_selected_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = open_root(tmp.path()).unwrap();
        let name = Path::new("日本語.txt");
        drop(create_new(&dir, name).unwrap());
        assert!(create_new(&dir, name).is_err());
        for bad in ["..", "..\\outside", "a:b", "a\\b", "a.", "C:\\test"] {
            assert!(create_new(&dir, Path::new(bad)).is_err());
        }
        let target = Path::new("target");
        rename(&dir, name, target).unwrap();
        assert!(open_file(&dir, target).is_ok());
        assert!(remove_checked(&dir, target, false, (0, 0)).is_err());
        remove(&dir, target).unwrap();
        let sub = Path::new("sub");
        let expected = identity(&create_directory(&dir, sub).unwrap()).unwrap();
        remove_checked(&dir, sub, true, expected).unwrap();
        assert!(!tmp.path().join(target).exists());
    }
}
