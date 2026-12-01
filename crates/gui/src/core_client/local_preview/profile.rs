//! Private GUI profiles. The helper shares the same lease; a different GUI
//! may collect a profile only after Hello confirmed ownership and both leases
//! are gone. An interrupted launch is deliberately not a collection candidate.

use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use rustix::process::geteuid;
use uuid::Uuid;

const MARKER: &[u8] = b"evorch-gui-preview-profile-v1";

pub(super) struct Profile {
    pub path: PathBuf,
    _lease: File,
    pub safe_to_remove: bool,
}

impl Profile {
    pub fn create(config_dir: &Path) -> io::Result<Self> {
        let root = config_dir.canonicalize()?.join("gui-preview-profiles");
        match private_dir(&root) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let metadata = root.symlink_metadata()?;
        if !metadata.is_dir() || !private(&metadata) {
            return Err(io::Error::other(
                "GUI preview profile root is not a private directory",
            ));
        }
        collect(&root)?;
        let path = root.join(Uuid::new_v4().to_string());
        private_dir(&path)?;
        let created = (|| {
            let lease = create_file(&path.join("owner.lock"))?;
            flock(&lease, FlockOperation::LockShared)?;
            Ok((lease, create_file(&path.join("marker"))?))
        })();
        match created {
            Ok((lease, mut marker)) => {
                let profile = Self {
                    path,
                    _lease: lease,
                    safe_to_remove: true,
                };
                std::io::Write::write_all(&mut marker, MARKER)?;
                Ok(profile)
            }
            Err(err) => {
                remove(&path);
                Err(err)
            }
        }
    }

    pub fn confirm(&self) -> io::Result<()> {
        std::io::Write::write_all(&mut create_file(&self.path.join("confirmed"))?, MARKER)
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        if self.safe_to_remove {
            remove(&self.path);
        }
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

fn private(metadata: &fs::Metadata) -> bool {
    metadata.uid() == geteuid().as_raw() && metadata.mode() & 0o077 == 0
}

fn create_file(path: &Path) -> io::Result<File> {
    Ok(open(
        path,
        OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
        Mode::RUSR | Mode::WUSR,
    )?
    .into())
}

fn existing_file(path: &Path) -> io::Result<File> {
    let file = File::from(open(
        path,
        OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    if !meta.is_file() || !private(&meta) || meta.nlink() != 1 {
        return Err(io::Error::other("unrecognized GUI preview profile entry"));
    }
    Ok(file)
}

fn marked(path: &Path) -> bool {
    let mut bytes = [0; MARKER.len() + 1];
    existing_file(path).is_ok_and(|mut file| {
        file.read_exact(&mut bytes[..MARKER.len()]).is_ok()
            && &bytes[..MARKER.len()] == MARKER
            && matches!(file.read(&mut bytes[..1]), Ok(0))
    })
}

fn collect(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(|name| {
            Uuid::parse_str(name)
                .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == name)
        }) || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && private(&m))
        {
            continue;
        }
        let Ok(lease) = existing_file(&path.join("owner.lock")) else {
            continue;
        };
        if flock(&lease, FlockOperation::NonBlockingLockExclusive).is_ok()
            && marked(&path.join("marker"))
            && marked(&path.join("confirmed"))
        {
            remove(&path);
        }
    }
    Ok(())
}

fn remove(path: &Path) {
    if let Err(error) = fs::remove_dir_all(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, profile = %path.display(), "GUI preview profile cleanup failed");
    }
}
