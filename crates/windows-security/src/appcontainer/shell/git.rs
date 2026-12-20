//! Qualification only. Determine whether the native Git for Windows image
//! and its libraries can run in a restricted, zero-capability package.
use super::{super::stage, *};
use crate::{installation, validate_library};
use std::{io::Read, os::windows::ffi::OsStringExt, ptr::null_mut};
use windows_sys::Win32::{
    Globalization::lstrlenW,
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath},
};

// Do not trust environment overrides, PATH shims or the worktree.
fn git() -> io::Result<PathBuf> {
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
    Ok(PathBuf::from(dir).join(r"Git\mingw64\bin\git.exe"))
}

const LIBRARIES: &[&str] = &[
    "libintl-8.dll",
    "libiconv-2.dll",
    "libpcre2-8-0.dll",
    "libpcre-1.dll",
    "libwinpthread-1.dll",
    "libgcc_s_seh-1.dll",
    "zlib1.dll",
    "libcrypto-3-x64.dll",
    "libssl-3-x64.dll",
    "libexpat-1.dll",
];

fn pin(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    crate::identity(&file)?;
    installation::same_name(path, &path.canonicalize()?)?;
    if !file.metadata()?.is_file() {
        return Err(crate::denied());
    }
    Ok(file)
}

impl Image {
    pub(in crate::appcontainer) fn qualification_git(
        target: Option<&stage::Stage>,
    ) -> io::Result<Self> {
        let path = git()?;
        let (exe, mut pins) = installation::pin_executable(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("pin Git: {e}")))?;
        let mut files = vec![("git.exe", exe)];
        for &name in LIBRARIES {
            let dll = path.with_file_name(name);
            match pin(&dll) {
                Ok(file) => {
                    validate_library(&dll)
                        .map_err(|e| io::Error::new(e.kind(), format!("validate {name}: {e}")))?;
                    files.push((name, file));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io::Error::new(e.kind(), format!("pin {name}: {e}"))),
            }
        }
        eprintln!("LPAC Git pinned {} libraries", files.len() - 1);
        let Some(stage) = target else {
            pins.extend(files.into_iter().map(|(_, file)| file));
            return Ok(Self { path, _pins: pins });
        };
        let dir = stage.workspace.parent().unwrap().join("git bin");
        let grant = stage::read_grant(&stage.package)?;
        stage::create(&dir, &grant)?;
        let root = relative::open_root(&dir)?;
        let mut remaining = 64_u64 << 20;
        relative::StagedObjects::with_acl(&grant, |objects| {
            for (name, file) in files {
                let mut output = objects.create(&root, Path::new(name), false)?;
                let n = io::copy(&mut file.take(remaining + 1), &mut output)?;
                remaining = remaining
                    .checked_sub(n)
                    .ok_or(io::ErrorKind::FileTooLarge)?;
                drop(output);
                pins.push(pin(&dir.join(name))?);
            }
            Ok(())
        })?;
        pins.push(root);
        eprintln!("LPAC Git staged {} bytes", (64 << 20) - remaining);
        Ok(Self {
            path: dir.join("git.exe"),
            _pins: pins,
        })
    }
}
