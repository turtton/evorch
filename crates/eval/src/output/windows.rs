//! Write only through the selected directory. A fresh sibling name and
//! handle-relative rename avoid following stale partial files or links.
use super::{PinnedDir, plain};
use sandbox::pinned;
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
};
use windows_security::relative;

impl PinnedDir {
    pub fn open_root(path: &Path) -> io::Result<Self> {
        let fd = relative::open_root(&std::path::absolute(path)?)?;
        Ok(Self {
            fd,
            path: path.to_owned(),
        })
    }

    pub fn open_dir(&self, name: &str) -> io::Result<Self> {
        plain(name)?;
        Ok(Self {
            fd: pinned::open_child_directory(&self.fd, name.as_ref())?,
            path: self.join(name),
        })
    }

    pub fn ensure_dir(&self, name: &str) -> io::Result<Self> {
        plain(name)?;
        Ok(Self {
            fd: pinned::open_or_create_child_directory(&self.fd, name.as_ref())?,
            path: self.join(name),
        })
    }

    pub fn is_regular_file(&self, name: &str) -> io::Result<bool> {
        Ok(self.open_regular(name)?.is_some())
    }

    pub fn open_regular(&self, name: &str) -> io::Result<Option<File>> {
        plain(name)?;
        match relative::open_file(&self.fd, Path::new(name)) {
            Ok(file) => Ok(Some(file)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.publish(name, bytes, true)
    }
    pub fn write_new(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.publish(name, bytes, false)
    }
    fn publish(&self, name: &str, bytes: &[u8], replace: bool) -> io::Result<()> {
        plain(name)?;
        let (mut file, partial) = pinned::create_temp_file(&self.fd)?;
        let written = file.write_all(bytes).and_then(|()| file.flush());
        drop(file);
        let result = written.and_then(|()| {
            relative::rename_with(&self.fd, Path::new(&partial), Path::new(name), replace)
        });
        if result.is_err() {
            let _ = pinned::remove_child_file(&self.fd, &partial);
        }
        result
    }
}
