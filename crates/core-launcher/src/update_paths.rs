//! Executables of one resolved update output, shared by the core that prepares them and
//! the GUI that starts them.
//!
//! An entry is trusted only as a path below the output root that passes the same rules as
//! [`CoreBinary::explicit`], together with the file identity seen at that moment.
//! [`recheck`] must run immediately before each start: a path whose identity moved is a
//! different file.
use crate::CoreBinary;
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};
use workbench_protocol::namespaces::lifecycle::update::FileIdentity;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Canonical, UTF-8 and strictly below the canonical root.
    pub path: PathBuf,
    pub identity: FileIdentity,
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

pub fn identity(metadata: &fs::Metadata) -> FileIdentity {
    FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        ctime_sec: metadata.ctime(),
        ctime_nsec: metadata.ctime_nsec(),
    }
}

/// `relative` is a path of plain components. Symlinks may be followed, but the result has to
/// stay below `root`; an executable outside it is not an entry of this output.
pub fn inspect(root: &Path, relative: &Path) -> io::Result<Entry> {
    let root = fs::canonicalize(root)?;
    if !root.is_dir() {
        return Err(refused("update output root is not a directory"));
    }
    let plain = relative.to_str().is_some_and(|text| {
        !text.is_empty()
            && !text.chars().any(char::is_control)
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
    });
    if !plain {
        return Err(refused(
            "update entry must be a relative UTF-8 path of plain components",
        ));
    }
    let binary = CoreBinary::explicit(&root.join(relative))?;
    let path = binary.0;
    if path == root || !path.starts_with(&root) {
        return Err(refused("update entry escapes the output root"));
    }
    if path
        .to_str()
        .is_none_or(|text| text.chars().any(char::is_control))
    {
        return Err(refused("update entry path is not valid UTF-8 text"));
    }
    let identity = identity(&fs::metadata(&path)?);
    Ok(Entry { path, identity })
}

/// The entry is the same file, at the same place, that [`inspect`] returned.
pub fn recheck(root: &Path, entry: &Entry) -> io::Result<()> {
    let root = fs::canonicalize(root)?;
    let relative = entry
        .path
        .strip_prefix(&root)
        .map_err(|_| refused("update entry is outside the output root"))?;
    if inspect(&root, relative)? != *entry {
        return Err(refused("update entry changed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    };

    fn mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    fn output() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        // BSD gives new files the group of their directory and silently drops
        // a setgid bit its owner is not a member of, so the fixture must be in
        // our own group for the setgid case to be set at all.
        std::os::unix::fs::chown(&root, None, Some(rustix::process::getgid().as_raw())).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/gui"), "#!/bin/sh\n").unwrap();
        mode(&root.join("bin/gui"), 0o755);
        (dir, root)
    }

    #[test]
    fn an_executable_below_the_root_is_an_entry_with_the_identity_it_had() {
        let (_dir, root) = output();
        let entry = inspect(&root, Path::new("bin/gui")).unwrap();
        assert_eq!(entry.path, root.join("bin/gui"));
        assert_eq!(entry.identity.size, 10);
        recheck(&root, &entry).unwrap();
        fs::write(root.join("bin/gui"), "#!/bin/sh\n#\n").unwrap();
        assert!(recheck(&root, &entry).is_err());
    }

    #[test]
    fn a_replacement_with_identical_bytes_is_another_file() {
        let (_dir, root) = output();
        let entry = inspect(&root, Path::new("bin/gui")).unwrap();
        fs::copy(root.join("bin/gui"), root.join("bin/next")).unwrap();
        fs::rename(root.join("bin/next"), root.join("bin/gui")).unwrap();
        assert!(recheck(&root, &entry).is_err());
        fs::remove_file(root.join("bin/gui")).unwrap();
        assert!(recheck(&root, &entry).is_err());
    }

    #[test]
    fn paths_that_leave_the_root_or_are_not_plain_are_refused() {
        let (_dir, root) = output();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("gui"), "x").unwrap();
        mode(&outside.path().join("gui"), 0o755);
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("bin/gui"), root.join("bin/alias")).unwrap();
        let invalid = OsStr::from_bytes(b"bin/\xff");
        for relative in [
            Path::new("link/gui"),
            Path::new("bin/alias"),
            Path::new("../gui"),
            Path::new("bin/../bin/gui"),
            Path::new("./bin/gui"),
            Path::new("/bin/sh"),
            Path::new(""),
            Path::new("bin"),
            Path::new(invalid),
        ] {
            assert!(inspect(&root, relative).is_err(), "{relative:?}");
        }
    }

    #[test]
    fn an_executable_that_others_could_replace_is_refused() {
        for (path, bits) in [
            ("bin/gui", 0o644),
            ("bin/gui", 0o775),
            ("bin/gui", 0o757),
            ("bin/gui", 0o4755),
            ("bin/gui", 0o2755),
            ("bin", 0o775),
        ] {
            let (_dir, root) = output();
            mode(&root.join(path), bits);
            assert!(
                inspect(&root, Path::new("bin/gui")).is_err(),
                "{path} {bits:o}"
            );
        }
    }
}
