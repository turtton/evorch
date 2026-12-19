//! Where a measurement keeps its session directories: a short fixed base that is private to the
//! user, and a directory of each start's own under it. A session's relay socket lives below the
//! start's directory and the path of a unix socket is limited to 107 bytes, so none of this
//! follows `TMPDIR` (a thread's temporary directory alone can be 70 bytes). The start's directory
//! holds both the scratch of the sessions and the runs' persistent copies: no other start, now or
//! later, shares a path with it, and ending a start removes only what that start made.

use std::{
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// The longest a root may be to keep the relay socket path of a session below it under the limit.
const LONGEST_ROOT: usize = 24;

/// Where the base goes: `$XDG_RUNTIME_DIR` when that is short enough, else `/tmp`.
pub fn default_root() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.as_os_str().len() <= LONGEST_ROOT)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// The base under `root`: made with mode 0700 when it is not there, and refused when it is there
/// and is not a plain directory of this user that nobody else can open.
///
/// # Errors
/// The base cannot be made, or an existing one is not private.
pub fn private_base(root: &Path) -> io::Result<PathBuf> {
    let own = std::fs::metadata("/proc/self")?.uid();
    let base = root.join("evorch-s2");
    match std::fs::symlink_metadata(&base) {
        Ok(meta) => {
            if !meta.is_dir() || meta.uid() != own || meta.mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} is not a private (0700) directory of this user",
                        base.display()
                    ),
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().mode(0o700).create(&base)?;
        }
        Err(error) => return Err(error),
    }
    Ok(base)
}

/// A directory of this start alone, made exclusively under `base`: a name that exists is never
/// taken over.
///
/// # Errors
/// The directory cannot be made.
pub fn start_dir(base: &Path) -> io::Result<PathBuf> {
    let seconds = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for attempt in 0..1000u32 {
        let dir = base.join(format!("{:x}-{seconds:x}-{attempt:x}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no unused name for the start's directory",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::claude_agent_sdk::{install_host_services, run_copy_dir};
    use std::os::unix::fs::PermissionsExt;

    fn root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    // Given: a root without the base, and then the base it made
    // When: the base is asked for again, and after someone else can open it
    // Then: it is made 0700, taken again as it is, and refused once it is open to others
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn the_base_is_private_or_refused() {
        let root = root();
        let base = private_base(root.path()).unwrap();
        assert_eq!(
            std::fs::metadata(&base).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(private_base(root.path()).unwrap(), base);
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(private_base(root.path()).is_err());
    }

    // Given: two starts of the same user under one base, one of which keeps a run's copy
    // When: the services of each are installed in its own directory, and the second start ends
    //       (its directory is removed)
    // Then: the two share no path (the copy of the same run ID is somewhere else for each) and
    //       the first start's copy is untouched
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the Claude Agent SDK provider runs on Linux only"
    )]
    fn two_starts_share_no_path_and_ending_one_leaves_the_other() {
        let root = root();
        let base = private_base(root.path()).unwrap();
        let first = start_dir(&base).unwrap();
        let second = start_dir(&base).unwrap();
        assert_ne!(first, second);
        install_host_services(sandbox::SpawnLedger::new(), &first).unwrap();
        let first_copy = run_copy_dir("run-same-id").unwrap();
        std::fs::create_dir_all(&first_copy).unwrap();
        std::fs::write(first_copy.join("binding.json"), "kept").unwrap();
        install_host_services(sandbox::SpawnLedger::new(), &second).unwrap();
        let second_copy = run_copy_dir("run-same-id").unwrap();
        assert_ne!(first_copy, second_copy);
        assert!(!second_copy.starts_with(&first) && !first_copy.starts_with(&second));
        std::fs::remove_dir_all(&second).unwrap();
        assert_eq!(
            std::fs::read_to_string(first_copy.join("binding.json")).unwrap(),
            "kept"
        );
    }

    // Given: the longest root and base the example takes
    // Then: a relay socket path below a start's directory is under the limit of a unix socket
    #[test]
    fn a_relay_socket_below_the_longest_root_fits() {
        let root = PathBuf::from("/").join("r".repeat(LONGEST_ROOT - 1));
        let socket = root
            .join("evorch-s2")
            .join(format!("{:x}-{:x}-{:x}", u32::MAX, u64::MAX, 999))
            .join(u32::MAX.to_string())
            .join("x".repeat(crate::provider::claude_agent_sdk::hub::RUN_NAME_LEN + 1))
            .join("relay")
            .join("e.sock");
        assert!(socket.as_os_str().len() < 108, "{}", socket.display());
    }
}
