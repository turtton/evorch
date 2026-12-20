//! Atomic replacement for a single entry selected by the executor.
//! Keep the parent and destination bound to that selection until commit.
use super::*;
use std::{fs::Permissions, io::Write};

pub struct StagedEntry<'a> {
    entry: &'a TargetEntry,
    #[cfg(unix)]
    file: File,
    #[cfg(unix)]
    name: Option<OsString>,
    #[cfg(windows)]
    file: windows_security::relative::StagedFile<'a>,
}

impl TargetEntry {
    /// Open an exclusive temporary sibling. Abandoning it removes the
    /// partial file. This does not open or truncate the approved target.
    ///
    /// # Errors
    /// Returns the creation error if the directory cannot accept a new file.
    pub fn stage(&self) -> io::Result<StagedEntry<'_>> {
        #[cfg(unix)]
        let (file, name) = create_temp_file(&self.parent)?;
        #[cfg(windows)]
        let file = windows_security::relative::StagedFile::new(&self.parent)?;
        Ok(StagedEntry {
            entry: self,
            file,
            #[cfg(unix)]
            name: Some(name),
        })
    }
}

impl StagedEntry<'_> {
    /// # Errors
    /// Refuse permissions that cannot be preserved safely on this platform.
    pub fn set_permissions(&self, mode: Permissions) -> io::Result<()> {
        self.file.set_permissions(mode)
    }

    /// Install the written bytes at the single name authorized by the caller.
    ///
    /// # Errors
    /// Return the underlying rename error without publishing a partial file.
    #[cfg(unix)]
    pub fn install(mut self) -> io::Result<()> {
        let name = self.name.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
        rename_child(self.entry.parent(), name, self.entry.name())?;
        self.name = None;
        Ok(())
    }

    #[cfg(windows)]
    pub fn install(self) -> io::Result<()> {
        self.file.install(Path::new(self.entry.name()), true)
    }
}

impl Write for StagedEntry<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(unix)]
impl Drop for StagedEntry<'_> {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            let _ = remove_child_file(self.entry.parent(), &name);
        }
    }
}
