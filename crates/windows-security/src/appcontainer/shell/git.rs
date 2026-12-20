//! Git for Windows runs from a fresh loader directory beside the snapshot.
//! Its only arguments and extra environment come from the repository view.
mod config;
mod index;
mod repository;
use super::{super::stage, *};
use crate::{installation, validate_library};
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
        let base = super::helper::program_files()?.join("Git");
        // Git for Windows 2.56 ships the UCRT toolchain. Only select the
        // older layout if there is no UCRT installation in this tree.
        let path = if base.join("ucrt64").try_exists()? {
            base.join(r"ucrt64\bin\git.exe")
        } else {
            base.join(r"mingw64\bin\git.exe")
        };
        let (exe, _parents) = installation::pin_executable(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("pin Git: {e}")))?;
        let mut files = vec![("git.exe", exe)];
        for &name in LIBRARIES {
            check()?;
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
        Self::install(stage, Some("git bin"), files, 64 << 20, check)
    }
}
