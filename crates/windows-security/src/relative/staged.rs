//! Publish one new sibling from its original handle. Reopening by name
//! would conflict with the writer's lease or allow a replacement in between.
use super::*;
use std::{fs::Permissions, io::Write};

pub struct StagedFile<'a> {
    dir: &'a File,
    file: Option<File>,
}

impl<'a> StagedFile<'a> {
    pub fn new(dir: &'a File) -> io::Result<Self> {
        let name = format!(".tmp{}", uuid::Uuid::new_v4().simple());
        let file = open_relative(
            dir,
            &mut component(Path::new(&name))?,
            FILE_GENERIC_WRITE | DELETE,
            FILE_NON_DIRECTORY_FILE,
            FILE_CREATE,
            0,
        )?;
        Ok(Self {
            dir,
            file: Some(file),
        })
    }

    pub fn set_permissions(&self, mode: Permissions) -> io::Result<()> {
        // Applying READONLY would prevent cleanup on a failed rename.
        // Never clear that attribute on the destination to make a write work.
        if mode.readonly() {
            return Err(denied());
        }
        self.file.as_ref().ok_or_else(denied)?.set_permissions(mode)
    }

    /// Consume the lease. A failed commit still owns its uncommitted file.
    pub fn install(mut self, name: &Path, replace: bool) -> io::Result<()> {
        rename_open(
            self.dir,
            self.file.as_ref().ok_or_else(denied)?,
            name,
            replace,
        )?;
        self.file = None;
        Ok(())
    }
}

impl Write for StagedFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.as_mut().ok_or_else(denied)?.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().ok_or_else(denied)?.flush()
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = delete(file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_the_created_file_can_be_published_or_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = open_root(root.path()).unwrap();
        let name = Path::new("日本語.txt");
        let target = root.path().join(name);
        let mut staged = StagedFile::new(&dir).unwrap();
        staged.write_all(b"first").unwrap();
        let temp = fs::read_dir(root.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(fs::write(&temp, b"replacement").is_err());
        assert!(fs::rename(&temp, &target).is_err());
        staged.install(name, false).unwrap();
        for failure in [name, Path::new(".."), Path::new("a:b")] {
            let mut other = StagedFile::new(&dir).unwrap();
            other.write_all(b"other").unwrap();
            assert!(other.install(failure, false).is_err());
            assert_eq!(fs::read(&target).unwrap(), b"first");
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        }
        let mut changed = StagedFile::new(&dir).unwrap();
        changed.write_all(b"changed").unwrap();
        changed.install(name, true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"changed");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn abandoned_and_blocked_replacements_leave_the_original_alone() {
        let root = tempfile::tempdir().unwrap();
        let dir = open_root(root.path()).unwrap();
        let name = Path::new("existing.txt");
        let target = root.path().join(name);
        fs::write(&target, b"old").unwrap();
        let locked = open_file(&dir, name).unwrap();
        let mut pending = StagedFile::new(&dir).unwrap();
        pending.write_all(b"pending").unwrap();
        assert!(pending.install(name, true).is_err());
        drop(locked);
        let original = fs::metadata(&target).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&target, readonly.clone()).unwrap();
        let mut abandoned = StagedFile::new(&dir).unwrap();
        abandoned.write_all(b"partial").unwrap();
        assert!(abandoned.set_permissions(readonly).is_err());
        drop(abandoned);
        assert!(StagedFile::new(&dir).unwrap().install(name, true).is_err());
        assert!(fs::metadata(&target).unwrap().permissions().readonly());
        fs::set_permissions(&target, original).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
