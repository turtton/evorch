//! Never let a configurable helper search a project for dependencies.
//! Copy only pinned executables and approved libraries into the loader directory.
use super::{super::stage, *};
use crate::{denied, identity, installation};
use std::io::{Read, Write};
use windows_sys::Win32::Storage::FileSystem::{FILE_EXECUTE, FILE_GENERIC_READ};

use std::{os::windows::ffi::OsStringExt, ptr::null_mut};
use windows_sys::Win32::{
    Globalization::lstrlenW,
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath},
};

// Do not trust environment overrides, PATH shims or the worktree.
pub(in crate::appcontainer) fn program_files() -> io::Result<PathBuf> {
    let mut name = null_mut();
    // SAFETY: the OS returns an allocated, terminated string on success.
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut name) };
    if hr < 0 || name.is_null() {
        // SAFETY: SHGetKnownFolderPath requires freeing even a partial result.
        unsafe { CoTaskMemFree(name.cast()) };
        return Err(io::Error::other(format!("Program Files: {hr:#x}")));
    }
    // SAFETY: copy the terminated string before releasing its allocation.
    let dir = unsafe {
        let units = std::slice::from_raw_parts(name, lstrlenW(name) as usize);
        let dir = OsString::from_wide(units);
        CoTaskMemFree(name.cast());
        dir
    };
    Ok(PathBuf::from(dir))
}

pub(super) enum Standalone {
    Checker,
    LanguageServer,
}

impl Image {
    /// Select the static, machine-installed tools as one pair. Stage only
    /// the requested image. The media path never enters the private tree.
    pub(super) fn media(
        stage: &stage::Stage,
        tool: super::MediaTool,
        workspace: (u64, u64),
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let base = program_files()?.join(r"ffmpeg\bin");
        let (name, sibling) = match tool {
            super::MediaTool::Probe => ("ffprobe.exe", "ffmpeg.exe"),
            super::MediaTool::Decode => ("ffmpeg.exe", "ffprobe.exe"),
        };
        let (file, parents) = installation::pin_executable(&base.join(name))?;
        for dir in &parents {
            check()?;
            if identity(dir)? == workspace {
                return Err(denied());
            }
        }
        let (other, _dirs) = installation::pin_executable(&base.join(sibling))?;
        let mut image = Self::install(stage, None, vec![(name, file)], 256 << 20, check)?;
        image._pins.push(other);
        Ok(image)
    }

    pub(super) fn standalone(
        stage: &stage::Stage,
        tool: Standalone,
        source: &Path,
        workspace: (u64, u64),
        forbidden: &[PathBuf],
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let (file, parents) = installation::pin_executable(source)?;
        // Alias, short-name and case variants must not turn a project file
        // into the configured helper. Compare the actual directory objects.
        let ancestor_ids = parents
            .iter()
            .map(identity)
            .collect::<io::Result<Vec<_>>>()?;
        if ancestor_ids.contains(&workspace) {
            return Err(denied());
        }
        for root in forbidden {
            check()?;
            if ancestor_ids.contains(&identity(&relative::open_root(root)?)?) {
                return Err(denied());
            }
        }
        let (name, limit) = match tool {
            Standalone::Checker => ("checker.exe", 64 << 20),
            Standalone::LanguageServer => ("language-server.exe", 256 << 20),
        };
        Self::install(stage, None, vec![(name, file)], limit, check)
    }

    /// Only accept pinned sources selected by a typed operation. Keep the
    /// verified file identities locked through confirmed Job retirement.
    pub(super) fn install(
        stage: &stage::Stage,
        subdirectory: Option<&'static str>,
        files: Vec<(&'static str, File)>,
        mut budget: u64,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let grant = stage::read_grant(&stage.package)?;
        let mut pins = vec![];
        let mut base = stage.workspace.clone();
        let name = files.first().ok_or_else(denied)?.0;
        relative::StagedObjects::with_acl(&grant, |objects| {
            let dir = match subdirectory {
                Some(name) => {
                    base.push(name);
                    objects.create(&stage.snapshot, Path::new(name), true)?
                }
                None if stage.cwd == stage.workspace => stage.snapshot.try_clone()?,
                None => return Err(denied()),
            };
            let mut buf = vec![0u8; 64 * 1024];
            for (name, mut file) in files {
                check()?;
                let size = file.metadata()?.len();
                if size == 0 || size > budget {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                budget -= size;
                let mut target = objects.create(&dir, Path::new(name), false)?;
                let mut remaining = size;
                while remaining > 0 {
                    check()?;
                    let len = remaining.min(buf.len() as u64) as usize;
                    file.read_exact(&mut buf[..len])?;
                    target.write_all(&buf[..len])?;
                    remaining -= len as u64;
                }
                let id = identity(&target)?;
                drop(target);
                let pin = File::options()
                    .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(base.join(name))?;
                if identity(&pin)? != id || pin.metadata()?.len() != size {
                    return Err(denied());
                }
                pins.push(pin);
            }
            pins.push(dir);
            Ok(())
        })?;
        check()?;
        Ok(Self {
            path: base.join(name),
            _pins: pins,
        })
    }
}
