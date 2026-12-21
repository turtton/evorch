//! Never let a configurable helper search a project for dependencies.
//! Stage only pinned images and explicitly approved read-only resources.
use super::{super::stage, *};
use crate::{denied, identity, installation};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use windows_sys::Win32::Storage::FileSystem::{FILE_EXECUTE, FILE_GENERIC_READ};

pub(super) enum Standalone {
    Checker,
    LanguageServer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Image,
    Data,
}

pub(super) struct Component<'a> {
    pub access: Access,
    pub name: &'a str,
    pub file: File,
    pub budget: u64,
    pub digest: Option<&'a str>,
}

impl Image {
    /// This executable and its siblings are untrusted project content.
    /// Only the restricted LPAC loader receives the private staged path.
    pub(super) fn workspace(stage: &stage::Stage, image: &Path) -> io::Result<Self> {
        let expected = stage.selected_image.ok_or_else(denied)?;
        let path = stage.cwd.join(image);
        let mut pins = relative::pin_parents(&path)?;
        let file = File::options()
            .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        if identity(&file)? != expected || !file.metadata()?.is_file() {
            return Err(denied());
        }
        relative::require_unnamed_stream(&file)?;
        pins.push(file);
        Ok(Self { path, _pins: pins })
    }

    /// Select the static, machine-installed tools as one pair. Stage only
    /// the requested image. The media path never enters the private tree.
    pub(super) fn media(
        stage: &stage::Stage,
        tool: super::MediaTool,
        workspace: (u64, u64),
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let base = installation::program_files()?.join(r"ffmpeg\bin");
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
        let mut image = Self::install(stage, None, (name, file), 256 << 20, None, check)?;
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
        Self::install(stage, None, (name, file), limit, None, check)
    }

    /// Keep the verified installation and the selected project disjoint.
    pub(super) fn pin_source(
        path: &Path,
        workspace: (u64, u64),
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<File> {
        check()?;
        let (file, parents) = installation::pin_executable(path)?;
        for dir in &parents {
            if identity(dir)? == workspace {
                return Err(denied());
            }
        }
        relative::require_unnamed_stream(&file)?;
        Ok(file)
    }

    /// Only accept pinned sources selected by a typed operation. Keep the
    /// verified file identities locked through confirmed Job retirement.
    pub(super) fn install(
        stage: &stage::Stage,
        subdirectory: Option<&'static str>,
        (name, file): (&'static str, File),
        budget: u64,
        expected: Option<&str>,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::install_bundle(
            stage,
            subdirectory,
            vec![Component {
                access: Access::Image,
                name,
                file,
                budget,
                digest: expected,
            }],
            check,
        )
    }

    /// Create a fresh loader directory. The first component is the only
    /// program. Never discover adjacent libraries by enumerating a host path.
    pub(super) fn install_bundle(
        stage: &stage::Stage,
        subdirectory: Option<&'static str>,
        components: Vec<Component<'_>>,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let program = components
            .first()
            .filter(|c| c.access == Access::Image)
            .ok_or_else(denied)?
            .name;
        let count = components.len();
        if count > 1
            && (subdirectory.is_none() || components.iter().any(|file| file.digest.is_none()))
        {
            return Err(denied());
        }
        let names: Vec<_> = components.iter().map(|c| OsStr::new(c.name)).collect();
        let grant = stage::read_grant(&stage.package)?;
        let mut pins = vec![];
        let mut base = stage.workspace.clone();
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
            for Component {
                access,
                name,
                mut file,
                budget,
                digest: expected,
            } in components
            {
                check()?;
                let size = file.metadata()?.len();
                if size == 0 || size > budget {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                let (mut target, rights) = match access {
                    Access::Image => (
                        objects.create(&dir, Path::new(name), false)?,
                        FILE_GENERIC_READ | FILE_EXECUTE,
                    ),
                    Access::Data => {
                        let grant = stage::data_grant(&stage.package)?;
                        let target = relative::StagedObjects::with_acl(&grant, |files| {
                            files.create(&dir, Path::new(name), false)
                        })?;
                        (target, FILE_GENERIC_READ)
                    }
                };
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
                let mut pin = File::options()
                    .access_mode(rights)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(base.join(name))?;
                if identity(&pin)? != id || pin.metadata()?.len() != size {
                    return Err(denied());
                }
                if let Some(expected) = expected {
                    // Authenticate the staged bytes through the same non-writable
                    // handle that remains pinned until the entire Job is retired.
                    relative::require_unnamed_stream(&pin)?;
                    let mut hash = Sha256::new();
                    let mut remaining = size;
                    while remaining > 0 {
                        check()?;
                        let len = remaining.min(buf.len() as u64) as usize;
                        pin.read_exact(&mut buf[..len])?;
                        hash.update(&buf[..len]);
                        remaining -= len as u64;
                    }
                    if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(expected) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("Windows {name} does not match this build"),
                        ));
                    }
                }
                pins.push(pin);
            }
            if subdirectory.is_some() {
                let cursor = relative::enumeration_cursor(&dir)?;
                let files = relative::enumerate_checked(&cursor, count + 1, check)?;
                if files.len() != count
                    || !names
                        .iter()
                        .all(|name| files.iter().any(|file| file == name))
                {
                    return Err(denied());
                }
            }
            pins.push(dir);
            Ok(())
        })?;
        check()?;
        Ok(Self {
            path: base.join(program),
            _pins: pins,
        })
    }
}
