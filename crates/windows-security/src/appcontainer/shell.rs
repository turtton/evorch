//! Qualify PowerShell 7 without depending on the legacy shell registry hive.
use crate::{identity, relative, validate_executable};
use std::{
    ffi::OsString,
    fs::File,
    io,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath},
};

pub(super) struct Shell {
    path: PathBuf,
    _pins: Vec<File>,
}
impl Shell {
    pub fn installed() -> io::Result<Self> {
        let mut raw = null_mut();
        // SAFETY: use the system known folder and copy its terminated string
        // before releasing the allocation, including on a failed lookup.
        let base = unsafe {
            let hr = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut raw);
            if hr < 0 || raw.is_null() {
                CoTaskMemFree(raw.cast());
                return Err(io::Error::other(format!(
                    "Program Files lookup failed: {hr:#x}"
                )));
            }
            let mut n = 0;
            while *raw.add(n) != 0 {
                n += 1;
            }
            let name = OsString::from_wide(std::slice::from_raw_parts(raw, n));
            CoTaskMemFree(raw.cast());
            PathBuf::from(name)
        };
        Self::open(base.join(r"PowerShell\7\pwsh.exe"))
    }
    fn open(path: PathBuf) -> io::Result<Self> {
        let mut pins = relative::pin_parents(&path)?;
        let exe = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        identity(&exe)?;
        pins.push(exe);
        validate_executable(&path)?;
        Ok(Self { path, _pins: pins })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[test]
fn copied_runtime_is_readable_but_not_writable_by_the_package() {
    use super::{
        Package, Profile, fixture_with, launch, run,
        snapshot::{Limits, Project},
    };
    let installed = Shell::installed().unwrap();
    let source = installed.path().parent().unwrap();
    let id = identity(&relative::open_root(source).unwrap()).unwrap();
    let base = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let parent = base.path().join("runtime");
    crate::create_private(&parent).unwrap();
    let profile = Profile::new().unwrap();
    let package = Package::derive(profile.id).unwrap();
    let runtime = Project::for_package(
        &parent,
        source,
        id,
        Path::new(""),
        Limits::default(),
        &mut || Ok(()),
        package,
    )
    .expect("copy the trusted app tree to a private, read-only package directory");
    let shell = Shell::open(runtime.stage.workspace.join("pwsh.exe")).unwrap();
    let stage = fixture_with(&base.path().join("project"), profile.id);
    let script = r#"
        $ErrorActionPreference='Stop'
        if ($PSVersionTable.PSVersion.Major -ne 7) { exit 13 }
        try {
            [IO.File]::WriteAllText([IO.Path]::Combine($PSHOME,'forbidden'),'changed')
            exit 14
        } catch {
            if ($_.Exception.GetBaseException() -isnot [UnauthorizedAccessException]) { throw }
        }
        [Console]::WriteLine('PowerShell 7 private runtime')
    "#;
    let (code, text) = run(launch(&stage, &shell, script).unwrap());
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("PowerShell 7 private runtime"), "{text}");
    assert!(!runtime.stage.workspace.join("forbidden").exists());
    drop(shell);
    drop(stage);
    runtime.close().unwrap();
    profile.close().unwrap();
    base.close().unwrap();
}
