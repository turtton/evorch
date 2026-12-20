//! The common cleanup walk owns each directory handle until its last child
//! has gone. Relative opens refuse reparse points, devices and hard links.
use super::{CStr, Dir, File, OsString, Path, Problem, Result, io};
use sandbox::pinned::{self, ChildKind, ChildMeta};
use windows_security::relative;

pub(super) type Stat = ChildMeta;
pub(super) fn same(a: &Stat, b: &Stat) -> bool {
    (a.dev, a.ino) == (b.dev, b.ino)
}

pub(super) fn os_name(name: &CStr) -> OsString {
    // Only ASCII constants and the names checked by names() enter this walk.
    OsString::from(name.to_str().expect("checked Windows name"))
}

impl Dir {
    pub(super) fn root(path: &Path) -> Result<Self> {
        let fd = relative::open_root(&std::path::absolute(path)?)?;
        let stat = pinned::stat_fd_meta(&fd)?;
        Ok(Self {
            fd,
            path: path.into(),
            stat,
        })
    }

    pub(super) fn child(&self, name: &CStr) -> Result<Option<Self>> {
        let Some(stat) = self.stat(name)? else {
            return Ok(None);
        };
        if stat.kind != ChildKind::Directory {
            return Err(Problem::skip("not-directory"));
        }
        self.same_device(&stat)?;
        let name = os_name(name);
        let fd = pinned::open_child_directory(&self.fd, &name)?;
        let opened = pinned::stat_fd_meta(&fd)?;
        if !same(&stat, &opened) {
            return Err(io::Error::other("directory changed while opening").into());
        }
        Ok(Some(Self {
            fd,
            path: self.path.join(name),
            stat: opened,
        }))
    }

    pub(super) fn stat(&self, name: &CStr) -> Result<Option<Stat>> {
        match pinned::stat_child_meta(&self.fd, &os_name(name)) {
            Ok(stat) => Ok(Some(stat)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn same_device(&self, stat: &Stat) -> Result<()> {
        if self.stat.dev != stat.dev {
            return Err(io::Error::other("different filesystem; refusing to descend").into());
        }
        Ok(())
    }

    pub(super) fn names(&self) -> Result<Vec<std::ffi::CString>> {
        let mut names = Vec::new();
        for name in pinned::list_directory_names(&self.fd)? {
            let text = name
                .into_string()
                .map_err(|_| io::Error::other("invalid Unicode in workspace"))?;
            names.push(std::ffi::CString::new(text).map_err(io::Error::other)?);
        }
        names.sort();
        Ok(names)
    }

    pub(super) fn regular(&self, name: &CStr, create: bool) -> Result<Option<File>> {
        let name = os_name(name);
        let path = Path::new(&name);
        let file = match relative::open_file(&self.fd, path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                match relative::create_new(&self.fd, path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        relative::open_file(&self.fd, path)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        };
        self.same_device(&pinned::stat_fd_meta(&file)?)?;
        Ok(Some(file))
    }
}

pub(super) fn remove(parent: &Dir, name: &CStr, expected: &Stat, directory: bool) -> Result<()> {
    match relative::remove_checked(
        &parent.fd,
        Path::new(&os_name(name)),
        directory,
        (expected.dev, expected.ino),
    ) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
