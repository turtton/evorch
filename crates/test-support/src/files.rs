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

/// Hold the original file open without permitting a rename over it.
#[cfg(windows)]
pub fn prevent_replace(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::File::options()
        .read(true)
        .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE
        .open(path)
        .unwrap()
}

/// Prevent removal of a real attachment until the returned guard drops.
#[cfg(windows)]
pub fn prevent_removal(directory: &Path, file: &str) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::File::options()
        .read(true)
        .share_mode(0)
        .open(directory.join(file))
        .unwrap()
}

#[cfg(unix)]
pub fn prevent_removal<'a>(directory: &'a Path, _: &str) -> impl Drop + 'a {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    struct PermissionsGuard<'a>(&'a Path, Permissions);

    impl Drop for PermissionsGuard<'_> {
        fn drop(&mut self) {
            fs::set_permissions(self.0, self.1.clone()).unwrap();
        }
    }

    let guard = PermissionsGuard(directory, fs::metadata(directory).unwrap().permissions());
    fs::set_permissions(directory, Permissions::from_mode(0o000)).unwrap();
    guard
}
