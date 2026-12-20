//! Never let a configurable helper search a project for dependencies.
//! Copy only the pinned executable into an otherwise empty loader directory.
use super::{super::stage, *};
use crate::{denied, identity, installation};
use std::io::{Read, Write};
use windows_sys::Win32::Storage::FileSystem::{FILE_EXECUTE, FILE_GENERIC_READ};

impl Image {
    pub(super) fn checker(
        stage: &stage::Stage,
        source: &Path,
        workspace: (u64, u64),
        forbidden: &[PathBuf],
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let (mut file, parents) = installation::pin_executable(source)?;
        // Alias, short-name and case variants must not turn a project file
        // into the configured checker. Compare the actual directory objects.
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
        let size = file.metadata()?.len();
        if size == 0 || size > 64 << 20 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let name = Path::new("checker.exe");
        let grant = stage::read_grant(&stage.package)?;
        let staged_id = relative::StagedObjects::with_acl(&grant, |objects| {
            let mut target = objects.create(&stage.snapshot, name, false)?;
            let mut buf = vec![0u8; 64 * 1024];
            let mut remaining = size;
            while remaining > 0 {
                check()?;
                let len = remaining.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..len])?;
                target.write_all(&buf[..len])?;
                remaining -= len as u64;
            }
            identity(&target)
        })?;
        check()?;
        let path = stage.cwd.join(name);
        let exe = File::options()
            .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        if identity(&exe)? != staged_id || exe.metadata()?.len() != size {
            return Err(denied());
        }
        Ok(Self {
            path,
            _pins: vec![exe],
        })
    }
}
