//! Private stores on Windows. A directory handle without FILE_SHARE_DELETE
//! pins each path component for all operations performed beneath it.
use super::*;
use std::{fs, os::windows::ffi::OsStrExt};
use windows_security::{create_file, ensure_private, identity, open_private};
use windows_sys::Win32::Storage::FileSystem::*;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug)]
    pub struct OFlags:u8{
        const RDONLY=0;
        const WRONLY=1;
        const RDWR=2;
        const EXCL=4;
        const CREATE=8;
    }
}

impl PrivateDirectory {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = open_private(path)?;
        Ok(Self {
            file,
            path: path.to_owned(),
            lease: None,
            ancestors: Vec::new(),
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn validate_current(&self) -> io::Result<()> {
        if identity(&self.file)? != identity(&open_private(&self.path)?)? {
            return Err(invalid("attachment directory changed identity"));
        }
        Ok(())
    }
    pub fn directory(&self, name: &str) -> io::Result<Self> {
        component(name)?;
        self.validate_current()?;
        ensure_private(&self.path.join(name))?;
        self.existing_directory(name)
    }
    pub fn existing_directory(&self, name: &str) -> io::Result<Self> {
        component(name)?;
        self.validate_current()?;
        let mut child = Self::open(&self.path.join(name))?;
        child.lease = self.lease.clone();
        child.ancestors = self.ancestors.clone();
        child.ancestors.push(Arc::new(self.file.try_clone()?));
        Ok(child)
    }
    pub fn file(&self, name: &str, flags: OFlags) -> io::Result<File> {
        self.open_file(name, flags, FILE_SHARE_DELETE)
    }
    pub(super) fn lock_file(&self, name: &str) -> io::Result<File> {
        self.open_file(name, OFlags::CREATE | OFlags::RDWR, 0)
    }
    fn open_file(&self, name: &str, flags: OFlags, extra_sharing: u32) -> io::Result<File> {
        component(name)?;
        self.validate_current()?;
        let mode = if flags.contains(OFlags::EXCL) {
            CREATE_NEW
        } else if flags.contains(OFlags::CREATE) {
            OPEN_ALWAYS
        } else {
            OPEN_EXISTING
        };
        let access = if flags.contains(OFlags::RDWR) {
            FILE_GENERIC_READ | FILE_GENERIC_WRITE
        } else if flags.contains(OFlags::WRONLY) {
            FILE_GENERIC_WRITE
        } else {
            FILE_GENERIC_READ
        };
        create_file(
            &self.path.join(name),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | extra_sharing,
            mode,
        )
    }
    pub fn remove_file(&self, name: &str) -> io::Result<()> {
        component(name)?;
        self.validate_current()?;
        match fs::remove_file(self.path.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
    pub fn rename_to(&self, name: &str, target: &Self, new_name: &str) -> io::Result<()> {
        self.transfer(name, target, new_name, MOVEFILE_REPLACE_EXISTING)
    }
    pub fn promote_to(&self, name: &str, target: &Self, new_name: &str) -> io::Result<()> {
        self.transfer(name, target, new_name, 0)
    }
    fn transfer(
        &self,
        name: &str,
        target: &Self,
        new_name: &str,
        flags: MOVE_FILE_FLAGS,
    ) -> io::Result<()> {
        component(name)?;
        component(new_name)?;
        self.validate_current()?;
        target.validate_current()?;
        let wide = |path: PathBuf| {
            path.as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let from = wide(self.path.join(name));
        let to = wide(target.path.join(new_name));
        // SAFETY: paths were successfully opened by std, and validated components
        // cannot introduce interior NULs. No cross-volume copy fallback.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags | MOVEFILE_WRITE_THROUGH) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn names(&self) -> io::Result<Vec<String>> {
        self.validate_current()?;
        fs::read_dir(&self.path)?
            .map(|entry| {
                let name = entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| invalid("non-UTF8 store entry"))?;
                component(&name)?;
                Ok(name)
            })
            .collect()
    }
}

impl AttachmentRoot {
    pub fn prepare(&self) -> io::Result<PrivateDirectory> {
        ensure_private(&self.path)?;
        let mut directory = PrivateDirectory::open(&self.path)?;
        if let Some(owner) = &self.owner {
            let mut slot = self
                .lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_none() {
                *slot = Some(Arc::new(Lease::acquire(&self.path)?));
            }
            let lease = slot.as_ref().expect("acquired lease");
            lease.mark_attachments(&self.path, owner)?;
            directory.lease = Some(Arc::clone(lease));
        }
        Ok(directory)
    }
}
