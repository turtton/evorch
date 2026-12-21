//! Private, host-side snapshots for browser uploads. The shell mount plan
//! must not expose the staging parent at either of the upload's checks.

use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::BoundaryRegion;

/// One call's private copies. Dropping the batch removes the whole directory.
pub struct UploadBatch {
    #[cfg(windows)]
    _pins: [std::fs::File; 2],
    #[cfg(unix)]
    directory: tempfile::TempDir,
    #[cfg(windows)]
    directory: crate::scratch::windows::Temporary,
    paths: Vec<String>,
}

impl UploadBatch {
    /// Checks the fixed production location and creates a private batch.
    pub fn new(regions: &[BoundaryRegion]) -> io::Result<Self> {
        Self::new_in(&crate::scratch::base(), regions)
    }

    /// Internal constructor with an explicit base for isolated test fixtures.
    /// Never pass a location from configuration or tool arguments.
    #[doc(hidden)]
    pub fn new_in(base: &Path, regions: &[BoundaryRegion]) -> io::Result<Self> {
        #[cfg(windows)]
        let uid = "user";
        #[cfg(unix)]
        let uid = rustix::process::geteuid().as_raw();
        let parent = base
            .canonicalize()?
            .join(format!("evorch-browser-upload-{uid}"));
        check_overlap(&parent, regions)?;
        #[cfg(unix)]
        let directory = {
            match DirBuilder::new().mode(0o700).create(&parent) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let metadata = parent.symlink_metadata()?;
            if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o7777 != 0o700 {
                return Err(io::Error::other(
                    "upload staging parent is not a private directory",
                ));
            }
            let directory = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(parent)?;
            check_mode(&directory.path().metadata()?, 0o700)?;

            directory
        };
        #[cfg(windows)]
        let (directory, _pins) = {
            windows_security::ensure_private(&parent)?;
            let parent_pin = windows_security::open_private(&parent)?;
            let directory = crate::scratch::windows::temporary(&parent, "batch-")?;
            let pin = windows_security::open_private(directory.path())?;
            (directory, [parent_pin, pin])
        };
        Ok(Self {
            #[cfg(windows)]
            _pins,
            directory,
            paths: Vec::new(),
        })
    }

    /// Check again against a fresh snapshot of the run's regions before CDP.
    pub fn check_regions(&self, regions: &[BoundaryRegion]) -> io::Result<()> {
        check_overlap(
            self.directory.path().parent().expect("batch has parent"),
            regions,
        )
    }

    /// Append exactly these bytes with the original basename and a new parent.
    pub fn write(&mut self, basename: &OsStr, content: &[u8]) -> io::Result<()> {
        let mut components = Path::new(basename).components();
        if !matches!(components.next(), Some(Component::Normal(name)) if name == basename)
            || components.next().is_some()
        {
            return Err(io::Error::other("invalid upload basename"));
        }
        let directory = self.directory.path().join(self.paths.len().to_string());
        #[cfg(unix)]
        {
            DirBuilder::new().mode(0o700).create(&directory)?;
            check_mode(&directory.metadata()?, 0o700)?;
        }
        #[cfg(windows)]
        let _pin = {
            let component = basename
                .to_str()
                .ok_or_else(|| io::Error::other("non-Unicode upload basename"))?;
            if component.contains(':') || component.ends_with(' ') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            crate::scratch::windows::component(component)?;
            windows_security::ensure_private(&directory)?;
            windows_security::open_private(&directory)?
        };
        let path = directory.join(basename);
        let name = path
            .to_str()
            .ok_or_else(|| io::Error::other("the path is not UTF-8"))?;
        #[cfg(unix)]
        let mut file = {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            check_mode(&file.metadata()?, 0o600)?;
            file
        };
        #[cfg(windows)]
        let mut file = {
            use windows_sys::Win32::Storage::FileSystem::*;
            windows_security::create_file(&path, FILE_GENERIC_WRITE, FILE_SHARE_READ, CREATE_NEW)?
        };
        file.write_all(content)?;
        self.paths.push(name.to_owned());
        Ok(())
    }

    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Leave the copies in place if the browser might still read them.
    pub fn keep(self) {
        let _ = self.directory.keep();
    }
}

#[cfg(unix)]
fn check_mode(metadata: &fs::Metadata, mode: u32) -> io::Result<()> {
    if metadata.mode() & 0o7777 == mode {
        Ok(())
    } else {
        Err(io::Error::other("could not create private upload staging"))
    }
}

fn check_overlap(parent: &Path, regions: &[BoundaryRegion]) -> io::Result<()> {
    for region in regions {
        let root = normalized_root(&region.path)?;
        #[cfg(unix)]
        let overlap = parent.starts_with(&root) || root.starts_with(parent);
        #[cfg(windows)]
        let overlap = windows_security::overlap(parent, &root)?;
        if overlap {
            return Err(io::Error::other(
                "this run's sandbox overlaps private upload staging",
            ));
        }
    }
    Ok(())
}

// Also account for a bind not yet present (such as the reserved directory
// itself before the first upload). Resolve aliases in its existing ancestors.
pub(crate) fn normalized_root(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(mut root) => {
                root.extend(missing.into_iter().rev());
                return Ok(root);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(ancestor.file_name().ok_or(error)?);
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("unresolvable sandbox region"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::PathAccess;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn parent(base: &Path) -> PathBuf {
        base.canonicalize().unwrap().join(format!(
            "evorch-browser-upload-{}",
            rustix::process::geteuid().as_raw()
        ))
    }

    #[test]
    fn staging_requires_private_existing_parent_and_creates_private_copies() {
        let base = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let parent = parent(base.path());

        fs::write(&parent, "existing file").unwrap();
        assert!(UploadBatch::new_in(base.path(), &[]).is_err());
        assert_eq!(fs::read_to_string(&parent).unwrap(), "existing file");
        fs::remove_file(&parent).unwrap();
        symlink(external.path(), &parent).unwrap();
        assert!(UploadBatch::new_in(base.path(), &[]).is_err());
        assert!(parent.symlink_metadata().unwrap().is_symlink());
        fs::remove_file(&parent).unwrap();
        DirBuilder::new().mode(0o700).create(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(UploadBatch::new_in(base.path(), &[]).is_err());
        assert_eq!(parent.metadata().unwrap().mode() & 0o7777, 0o750);
        fs::remove_dir(&parent).unwrap();

        let mut batch = UploadBatch::new_in(base.path(), &[]).unwrap();
        batch.write(OsStr::new("name"), b"approved").unwrap();
        let path = Path::new(&batch.paths()[0]);
        assert_eq!(fs::read(path).unwrap(), b"approved");
        assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o600);
        for dir in path.ancestors().skip(1).take(3) {
            assert_eq!(dir.metadata().unwrap().mode() & 0o7777, 0o700);
        }
        drop(batch);
        assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
    }

    #[test]
    fn overlap_rejects_equal_ancestor_and_descendant_even_through_base_alias() {
        let base = tempfile::tempdir().unwrap();
        let alias = tempfile::tempdir().unwrap();
        let linked = alias.path().join("alias");
        symlink(base.path(), &linked).unwrap();
        let parent = parent(base.path());
        let alias_parent = linked.join(parent.file_name().unwrap());
        for path in [
            linked.clone(),
            alias_parent.clone(),
            alias_parent.join("future"),
        ] {
            for access in [PathAccess::ReadOnly, PathAccess::ReadWrite] {
                let regions = [BoundaryRegion {
                    path: path.clone(),
                    access,
                    identity: None,
                    fixed_root: false,
                }];
                assert!(UploadBatch::new_in(base.path(), &regions).is_err());
                assert!(!parent.exists());
            }
        }
    }
}
