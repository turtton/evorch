//! Platform operations used by shared workbench tests.
use std::path::Path;

#[cfg(windows)]
pub use std::fs::remove_dir as unlink_dir;
#[cfg(unix)]
pub use std::fs::remove_file as unlink_dir;
#[cfg(unix)]
pub use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
#[cfg(windows)]
pub use std::os::windows::fs::{symlink_dir, symlink_file};

/// Create the fixture through its long path. TEMP on Windows can contain
/// 8.3 aliases, which identity-sensitive production code deliberately refuses.
pub fn long_tempdir() -> std::io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)
}

/// Hold the original file open without permitting a rename over it.
#[cfg(windows)]
pub fn prevent_replace(path: &Path) -> std::fs::File {
    restrict(path, 3)
}

/// Prevent removal of a real attachment until the returned guard drops.
#[cfg(windows)]
pub fn prevent_removal(directory: &Path, file: &str) -> std::fs::File {
    restrict(&directory.join(file), 0)
}

#[cfg(unix)]
pub fn prevent_removal(directory: &Path, _: &str) -> AccessGuard {
    restrict(directory, 0)
}

/// Create a link where the same test exercises both file and directory
/// targets. For deliberately dangling links select the type explicitly.
pub fn symlink_existing(target: &Path, link: &Path) -> std::io::Result<()> {
    if target.metadata()?.is_dir() {
        symlink_dir(target, link)
    } else {
        symlink_file(target, link)
    }
}

/// Dropping the guard restores normal access.
#[cfg(windows)]
pub type AccessGuard = std::fs::File;

#[cfg(unix)]
pub struct AccessGuard(std::path::PathBuf, std::fs::Permissions);

#[cfg(unix)]
impl Drop for AccessGuard {
    fn drop(&mut self) {
        std::fs::set_permissions(&self.0, self.1.clone()).unwrap();
    }
}

/// Keep the file or directory readable, but make a rename or unlink fail.
/// On Unix a privileged test user may bypass the parent mode altogether.
pub fn deny_unlink(path: &Path) -> Option<AccessGuard> {
    #[cfg(unix)]
    let guard = {
        let parent = path.parent().unwrap();
        let guard = restrict(parent, 0o500);
        if tempfile::NamedTempFile::new_in(parent).is_ok() {
            return None;
        }
        guard
    };
    #[cfg(windows)]
    let guard = restrict(path, 3); // share reads and writes, but deny deletes
    if path.is_dir() {
        std::fs::read_dir(path).unwrap();
    } else {
        std::fs::File::open(path).unwrap();
    }
    Some(guard)
}

/// Deny reads until the returned handle or permission guard is dropped.
pub fn deny_read(path: &Path) -> Option<AccessGuard> {
    let directory = path.is_dir();
    let readable = || {
        if directory {
            std::fs::read_dir(path).is_ok()
        } else {
            std::fs::File::open(path).is_ok()
        }
    };
    assert!(readable());
    let guard = restrict(path, 0);
    #[cfg(windows)]
    assert!(!readable());
    (!readable()).then_some(guard)
}

#[cfg(windows)]
fn restrict(path: &Path, share: u32) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::File::options()
        .read(true)
        .share_mode(share)
        .custom_flags(0x02000000) // FILE_FLAG_BACKUP_SEMANTICS permits directory handles
        .open(path)
        .unwrap()
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> AccessGuard {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    let guard = AccessGuard(path.to_owned(), fs::metadata(path).unwrap().permissions());
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    guard
}
