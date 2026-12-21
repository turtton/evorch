//! Only disposable, newly created directories receive the per-job SID.
//! The host project and the parent temp directory never receive an ACE.
use super::token::Package;
use crate::{denied, identity, open_private, relative, with_directory_security};
use std::{
    fs::File,
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

#[derive(Clone, Copy)]
pub(super) struct Roots {
    pub workspace: (u64, u64),
    pub scratch: (u64, u64),
}

/// The same positions as the primary processes in the supervised Job.
pub(super) type ImageSlots<T> = [Option<T>; crate::job::JobSession::MAX_PIPELINE_STAGES];

pub(super) struct Stage {
    pub workspace: PathBuf,
    pub cwd: PathBuf,
    pub scratch: PathBuf,
    pub roots: Roots,
    pub package: Package,
    pub cpu: Option<crate::job::CpuQuota>,
    pub cargo_offline: bool,
    /// Capture the creation identity for each selected project executable.
    pub selected_images: ImageSlots<(u64, u64)>,
    /// Retain the exact imported directory, which may be nested beside loader images.
    pub(super) edits: Option<(super::snapshot::Manifest, File)>,
    pub(super) snapshot: File,
    _pins: Vec<File>,
}

pub(super) fn read_grant(package: &Package) -> io::Result<String> {
    Ok(format!("(A;OICI;GRGX;;;{})", package.string()?))
}

impl Stage {
    #[cfg(test)]
    pub fn create(parent: &Path) -> io::Result<Self> {
        Self::with_package(parent, Package::new()?)
    }

    pub(super) fn with_package(parent: &Path, package: Package) -> io::Result<Self> {
        let sid = package.string()?;
        let workspace = parent.join("workspace");
        let scratch = parent.join("scratch");
        let mut pins = relative::pin_parents(&workspace)?;
        let dir = pins.last().ok_or_else(denied)?;
        if identity(dir)? != identity(&open_private(parent)?)? {
            return Err(denied());
        }
        if !relative::local_ntfs(parent, dir)? {
            return Err(io::ErrorKind::Unsupported.into());
        }
        // No low-integrity write label on the read-only snapshot.
        create(&workspace, &read_grant(&package)?)?;
        create(
            &scratch,
            &format!("(A;OICI;0x1301ff;;;{sid})S:(ML;OICI;NW;;;LW)"),
        )?;
        let work = relative::open_directory(dir, Path::new("workspace"))?;
        let temp = relative::open_directory(dir, Path::new("scratch"))?;
        let roots = Roots {
            workspace: identity(&work)?,
            scratch: identity(&temp)?,
        };
        pins.push(temp);
        Ok(Self {
            cwd: workspace.clone(),
            workspace,
            scratch,
            roots,
            package,
            snapshot: work,
            cpu: None,
            cargo_offline: false,
            selected_images: ImageSlots::default(),
            edits: None,
            _pins: pins,
        })
    }
    // This qualification copies a single known file. Never grant a child
    // a handle to the source or import its security descriptor.
    #[cfg(test)]
    pub fn stage_file(&self, source: &File, name: &Path, max: usize) -> io::Result<()> {
        use std::io::{Read, Write};
        let file = relative::open_file(source, name)?;
        let before = file.metadata()?;
        if before.len() > max as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let mut bytes = Vec::new();
        (&file)
            .take(max.saturating_add(1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > max
            || bytes.len() as u64 != before.len()
            || file.metadata()?.modified()? != before.modified()?
            || identity(&file)? != identity(&relative::open_file(source, name)?)?
        {
            return Err(denied());
        }
        relative::create_new(&self.snapshot, name)?.write_all(&bytes)
    }
}

pub(super) fn create(path: &Path, grant: &str) -> io::Result<()> {
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(denied());
    }
    name.push(0);
    with_directory_security(grant, |attributes| {
        // SAFETY: terminated name and a descriptor live throughout creation.
        if unsafe { CreateDirectoryW(name.as_ptr(), attributes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}
