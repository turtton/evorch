//! Executables of one resolved update output, shared by the core that prepares them and
//! the GUI that starts them.
//!
//! An entry is trusted only as a path below the output root that passes the same rules as
//! [`CoreBinary::explicit`], together with the file identity seen at that moment.
//! [`recheck`] must run immediately before each start: a path whose identity moved is a
//! different file.
#[cfg(unix)]
use crate::CoreBinary;
#[cfg(unix)]
use std::{fs, os::unix::fs::MetadataExt};
use std::{
    io,
    path::{Component, Path, PathBuf},
};
#[cfg(windows)]
use windows_security::installation::{Directory, pin_executable};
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

#[cfg(unix)]
pub fn identity(metadata: &fs::Metadata) -> FileIdentity {
    FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        ctime_sec: metadata.ctime(),
        ctime_nsec: metadata.ctime_nsec(),
    }
}

/// Both entries of a single resolved update. Keep this value alive
/// through probing or launch. Windows denies writes and renames through
/// open image and directory handles. Unix keeps its per-launch recheck.
#[must_use]
pub struct Output {
    pub root: PathBuf,
    pub gui: Entry,
    pub core: Entry,
    _leases: [Lease; 2],
}

/// Holds a previously verified image and its installation directories.
#[must_use]
pub struct Lease {
    #[cfg(windows)]
    _image: std::fs::File,
    #[cfg(windows)]
    _parents: Vec<std::fs::File>,
}

/// Verify the installed GUI offered by an earlier update. Keep this
/// lease until the new process has been created.
pub fn pin_gui(path: &Path) -> io::Result<Lease> {
    #[cfg(unix)]
    {
        CoreBinary::explicit(path)?;
        Ok(Lease {})
    }
    #[cfg(windows)]
    {
        let (image, parents) = pin_executable(path)?;
        Ok(Lease {
            _image: image,
            _parents: parents,
        })
    }
}

pub mod record;

struct Root {
    path: PathBuf,
    #[cfg(windows)]
    pin: Directory,
}

impl Root {
    fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(refused("update output root is not an absolute local path"));
        }
        #[cfg(unix)]
        {
            let path = fs::canonicalize(path)?;
            if !path.is_dir() {
                return Err(refused("update output root is not a directory"));
            }
            Ok(Self { path })
        }
        #[cfg(windows)]
        {
            let pin = Directory::pin(path)?;
            Ok(Self {
                path: pin.path().to_owned(),
                pin,
            })
        }
    }

    fn entry(&self, relative: &Path) -> io::Result<(Entry, Lease)> {
        let plain = relative.to_str().is_some_and(|text| {
            !text.is_empty()
                && !text.chars().any(char::is_control)
                && (!cfg!(windows)
                    || text
                        .split(std::path::is_separator)
                        .all(|part| !matches!(part, "" | "." | "..")))
                && relative
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)))
        });
        if !plain {
            return Err(refused(
                "update entry must be a relative UTF-8 path of plain components",
            ));
        }
        #[cfg(unix)]
        let (path, identity, lease) = {
            let candidate = self.path.join(relative);
            let path = CoreBinary::explicit(&candidate)?.0;
            let identity = identity(&fs::metadata(&path)?);
            (path, identity, Lease {})
        };
        #[cfg(windows)]
        let (path, identity, lease) = {
            // Normalize suffix separators before joining a verbatim drive path.
            let suffix = relative
                .to_str()
                .ok_or_else(|| refused("invalid update suffix"))?
                .replace('/', r"\");
            let candidate = self.pin.original().join(suffix);
            let (file, parents) = pin_executable(&candidate)?;
            self.pin.require_member(&candidate)?;
            let (dev, ino) = windows_security::identity(&file)?;
            let (ctime_sec, ctime_nsec) = windows_security::file_times(&file)?.changed;
            let identity = FileIdentity {
                dev,
                ino,
                size: file.metadata()?.len(),
                ctime_sec,
                ctime_nsec,
            };
            (
                candidate.canonicalize()?,
                identity,
                Lease {
                    _image: file,
                    _parents: parents,
                },
            )
        };
        if path == self.path || !path.starts_with(&self.path) {
            return Err(refused("update entry escapes the output root"));
        }
        if path
            .to_str()
            .is_none_or(|text| text.chars().any(char::is_control))
        {
            return Err(refused("update entry path is not valid UTF-8 text"));
        }
        Ok((Entry { path, identity }, lease))
    }
}

pub fn inspect_output(root: &Path, gui_suffix: &Path, core_suffix: &Path) -> io::Result<Output> {
    let root = Root::open(root)?;
    let (gui, gui_lease) = root.entry(gui_suffix)?;
    let (core, core_lease) = root.entry(core_suffix)?;
    // The Windows workbench resolves CoreBinary::sibling on startup.
    // Authorize only the installation it can actually reopen.
    #[cfg(windows)]
    if gui.path == core.path || gui.path.with_file_name("evorch-core.exe") != core.path {
        return Err(refused(
            "the GUI requires evorch-core.exe in the same directory",
        ));
    }
    Ok(Output {
        root: root.path,
        gui,
        core,
        _leases: [gui_lease, core_lease],
    })
}

fn suffix<'a>(root: &Path, entry: &'a Entry) -> io::Result<&'a Path> {
    entry
        .path
        .strip_prefix(root)
        .map_err(|_| refused("update entry is outside the output root"))
}

/// Acquire both files again from a prepared response before authorizing
/// a stop. Success applies only to this pair and this generation.
pub fn pin_prepared(root: &Path, gui: &Entry, core: &Entry) -> io::Result<Output> {
    let output = inspect_output(root, suffix(root, gui)?, suffix(root, core)?)?;
    if output.root != root || output.gui != *gui || output.core != *core {
        return Err(refused("update output changed"));
    }
    Ok(output)
}

pub fn inspect(root: &Path, relative: &Path) -> io::Result<Entry> {
    Ok(Root::open(root)?.entry(relative)?.0)
}

/// The entry is the same file, at the same place, that Prepare returned.
pub fn recheck(root: &Path, entry: &Entry) -> io::Result<()> {
    let root = Root::open(root)?;
    if root.entry(suffix(&root.path, entry)?)?.0 != *entry {
        return Err(refused("update entry changed"));
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_tests;

#[cfg(all(test, unix))]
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
