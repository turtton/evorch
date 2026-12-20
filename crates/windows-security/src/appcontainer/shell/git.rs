//! Git for Windows runs from a fresh loader directory beside the snapshot.
//! Its only arguments and extra environment come from the repository view.
mod config;
mod index;
mod repository;
use super::{super::stage, *};
use crate::{
    denied, file_information,
    installation::{self, Directory},
    object_id, validate_installation, validate_library,
};
pub use repository::NotRepository;
pub(in crate::appcontainer) use repository::Parameters;
const LIBRARIES: &[&str] = &[
    "libintl-8.dll",
    "libiconv-2.dll",
    "libpcre2-8-0.dll",
    "libpcre-1.dll",
    "libwinpthread-1.dll",
    "libgcc_s_seh-1.dll",
    "zlib1.dll",
    "libz-1.dll",
    "libcrypto-3-x64.dll",
    "libssl-3-x64.dll",
    "libexpat-1.dll",
];

// The official Git installer creates hard links to git.exe for built-ins,
// and to DLLs in libexec. The links share one NTFS security descriptor and
// one sharing check. Only copy from a trusted, pinned machine installation.
// Never give a multiply-linked input to the sandbox as a launch image.
fn source(bin: &Directory, name: &str) -> io::Result<File> {
    if name != "git.exe" && !LIBRARIES.contains(&name) {
        return Err(denied());
    }
    let path = bin.original().join(name);
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    let info = file_information(&file)?;
    if info.nNumberOfLinks == 0 || !file.metadata()?.is_file() {
        return Err(denied());
    }
    bin.require_member(&path)?;
    if name == "git.exe" {
        validate_installation(&path)?;
    } else {
        validate_library(&path)?;
    }
    let canonical = File::open(path.canonicalize()?)?;
    if object_id(&file_information(&canonical)?) != object_id(&info) {
        return Err(denied());
    }
    #[cfg(test)]
    eprintln!("LPAC Git source {name}, links={}", info.nNumberOfLinks);
    Ok(file)
}

pub(in crate::appcontainer) fn machine() -> io::Result<(File, Directory)> {
    let base = installation::program_files()?.join("Git");
    // Git for Windows 2.56 ships UCRT. Only use the older layout in the
    // absence of a UCRT installation, never on a failed validation.
    let path = if base.join("ucrt64").try_exists()? {
        base.join(r"ucrt64\bin")
    } else {
        base.join(r"mingw64\bin")
    };
    let bin = Directory::pin(&path)?;
    Ok((source(&bin, "git.exe")?, bin))
}

pub(super) fn prepare(
    stage: &stage::Stage,
    path: Option<&str>,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Parameters> {
    Parameters::prepare(stage, path, check)
}

impl Image {
    pub(in crate::appcontainer) fn git(
        stage: &stage::Stage,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let (exe, bin) =
            machine().map_err(|e| io::Error::new(e.kind(), format!("pin Git: {e}")))?;
        let mut files = vec![("git.exe", exe)];
        for &name in LIBRARIES {
            check()?;
            match source(&bin, name) {
                Ok(file) => files.push((name, file)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io::Error::new(e.kind(), format!("pin {name}: {e}"))),
            }
        }
        Self::install(stage, Some("git bin"), files, 64 << 20, check)
    }
}

#[test]
fn installation_aliases_are_locked_during_copy_but_not_ordinary_launch_targets() {
    let root = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let bin = Directory::pin(root.path()).unwrap();
    let exe = root.path().join("git.exe");
    let alias = root.path().join("alias.exe");
    std::fs::write(&exe, b"fixture").unwrap();
    std::fs::hard_link(&exe, &alias).unwrap();
    let pinned = source(&bin, "git.exe").unwrap();
    assert!(crate::identity(&pinned).is_err());
    assert!(installation::pin_executable(&exe).is_err());
    for name in ["alias.exe", r"..\git.exe", r"C:\other\git.exe"] {
        assert_eq!(
            source(&bin, name).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    assert!(std::fs::write(&alias, b"changed").is_err());
    assert!(std::fs::remove_file(&alias).is_err());
    drop(pinned);
    std::fs::remove_file(&alias).unwrap();
    assert!(installation::pin_executable(&exe).is_ok());
}
