//! Windows private scratch lives below the user temp directory. Holding a
//! non-delete-shared directory handle replaces the Unix directory lease.
use std::{
    fs::{self, File},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows_security::{ensure_private, identity, open_private, validate_private_file};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

pub(crate) fn component(name: &str) -> io::Result<()> {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
        .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit());
    if name.ends_with('.') || matches!(base.as_str(), "CON" | "NUL" | "PRN" | "AUX") || device {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved Windows file name",
        ));
    }
    Ok(())
}

pub(super) fn private_dir(path: &Path) -> io::Result<()> {
    ensure_private(path)
}
pub(super) fn is_private(meta: &fs::Metadata) -> bool {
    // The immediately following Lease::acquire/validate checks the ACL by handle.
    meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

pub(crate) fn ensure_layout(dir: &Path) -> io::Result<()> {
    let _parent = open_private(dir)?;
    let home = dir.join("home");
    ensure_private(&home)?;
    let _home = open_private(&home)?;
    ensure_private(&home.join(".cargo"))
}

pub(super) fn reject_reparse(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(super::not_private());
    }
    Ok(())
}

pub(super) fn read_marker(path: &Path) -> io::Result<String> {
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    validate_private_file(&file)?;
    io::read_to_string(io::Read::take(file, 4096))
}

pub(crate) struct Temporary(Option<PathBuf>);
impl Temporary {
    pub(crate) fn path(&self) -> &Path {
        self.0.as_ref().unwrap()
    }
    pub(crate) fn keep(mut self) -> PathBuf {
        self.0.take().unwrap()
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}
pub(crate) fn temporary(base: &Path, prefix: &str) -> io::Result<Temporary> {
    let path = base.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
    windows_security::create_private(&path)?;
    Ok(Temporary(Some(path)))
}

pub(super) mod managed {
    use super::*;
    use crate::scratch::marker::{Format, LIMIT, MARKER};
    use std::io::Write;
    #[derive(Debug)]
    pub(crate) struct Lease(File);
    impl Lease {
        pub(crate) fn acquire(path: &Path) -> io::Result<Self> {
            Ok(Self(open_private(path)?))
        }
        pub(in crate::scratch) fn mark(&self, path: &Path, format: &Format) -> io::Result<()> {
            self.validate(path)?;
            let marker = path.join(MARKER);
            match marker.symlink_metadata() {
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let data = serde_json::to_vec(format)?;
            if data.len() as u64 > LIMIT {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let mut staged = crate::private_temp_file(path)?;
            staged.write_all(&data)?;
            match staged.persist_noclobber(marker) {
                Ok(_) => Ok(()),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                Err(e) => Err(e.error),
            }
        }
        pub(crate) fn mark_attachments(&self, path: &Path, owner: &Path) -> io::Result<()> {
            self.mark(
                path,
                &Format::new(crate::scratch::marker::Kind::Attachments, Some(owner)),
            )
        }
        pub(crate) fn validate(&self, path: &Path) -> io::Result<()> {
            if identity(&self.0)? != identity(&open_private(path)?)? {
                return Err(crate::scratch::not_private());
            }
            Ok(())
        }
    }
}

mod orphans;
pub(super) mod cleanup {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::{Mutex, mpsc};
    use std::thread::{Builder, JoinHandle};
    pub(in crate::scratch) type Identity = (u64, u64);
    pub(in crate::scratch) fn created_identity(path: &Path) -> io::Result<Identity> {
        identity(&open_private(path)?)
    }
    enum Task {
        Orphans(PathBuf),
        Exact(PathBuf, Identity),
        Trash(PathBuf, Identity),
    }
    struct Worker {
        queue: mpsc::Sender<Task>,
        handle: JoinHandle<()>,
    }
    pub(in crate::scratch) struct Service(Mutex<Option<Worker>>);
    static SERVICE: Service = Service(Mutex::new(None));
    pub(in crate::scratch) fn service() -> &'static Service {
        &SERVICE
    }

    fn remove(path: &Path, expected: Identity) -> io::Result<()> {
        if created_identity(path)? != expected {
            return Err(crate::scratch::not_private());
        }
        // std uses handle-relative, reparse-point-safe removal on Windows.
        fs::remove_dir_all(path)
    }
    fn run(task: Task) -> io::Result<()> {
        match task {
            Task::Orphans(base) => orphans::scan(&base),
            Task::Exact(path, expected) => remove(&path, expected),
            Task::Trash(parent, expected) => {
                let pin = open_private(&parent)?;
                if identity(&pin)? != expected {
                    return Err(crate::scratch::not_private());
                }
                for entry in fs::read_dir(parent)? {
                    let entry = entry?;
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(crate::scratch::TRASH_PREFIX)
                    {
                        let path = entry.path();
                        remove(&path, created_identity(&path)?)?;
                    }
                }
                Ok(())
            }
        }
    }
    impl Service {
        fn submit(&self, task: Task) -> io::Result<()> {
            let mut worker = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if worker.is_none() {
                let (queue, rx) = mpsc::channel();
                let handle = Builder::new()
                    .name("scratch-cleanup".into())
                    .spawn(move || {
                        for task in rx {
                            if let Err(error) = run(task)
                                && error.kind() != io::ErrorKind::NotFound
                            {
                                tracing::warn!(%error,"Windows scratch cleanup failed");
                            }
                        }
                    })?;
                *worker = Some(Worker { queue, handle });
            }
            worker
                .as_ref()
                .unwrap()
                .queue
                .send(task)
                .map_err(io::Error::other)
        }
        pub(in crate::scratch) fn request_exact(&self, path: &Path, expected: Identity) {
            if let Err(error) = self.submit(Task::Exact(path.to_owned(), expected)) {
                tracing::warn!(%error,"Windows scratch cleanup unavailable");
            }
        }
        pub(in crate::scratch) fn wake_root(&self, root: &crate::ScratchRoot) -> io::Result<()> {
            self.submit(Task::Trash(
                root.parent.clone(),
                created_identity(&root.parent)?,
            ))
        }
    }
    pub fn stop_scratch_cleanup() -> io::Result<()> {
        let mut worker = SERVICE
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(Worker { queue, handle }) = worker.take() {
            orphans::STOP.store(true, Ordering::Release);
            drop(queue);
            let joined = handle.join();
            orphans::STOP.store(false, Ordering::Release);
            joined.map_err(|_| io::Error::other("scratch cleanup failed"))?;
        }
        Ok(())
    }
    pub fn resume_scratch_cleanup() -> io::Result<()> {
        if orphans::RETRY.swap(false, Ordering::AcqRel) {
            request_orphan_scratch_cleanup()?;
        }
        Ok(())
    }
    pub fn request_orphan_scratch_cleanup() -> io::Result<()> {
        service().submit(Task::Orphans(crate::scratch::base()))
    }
}
