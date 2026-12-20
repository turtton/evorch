//! Keep the LPAC loader directory separate from every project file.
mod repository;
use super::{super::stage, *};
use crate::{denied, identity, installation};
pub use repository::NotRepository;
pub(super) use repository::{prepare, resolve};

#[cfg(test)]
fn worker() -> io::Result<(PathBuf, Option<&'static str>)> {
    std::env::var_os("EVORCH_TEST_GIT_WORKER")
        .map(|path| (PathBuf::from(path), None))
        .ok_or_else(denied)
}

#[cfg(not(test))]
fn worker() -> io::Result<(PathBuf, Option<&'static str>)> {
    if std::env::var_os("EVORCH_TEST_GIT_WORKER").is_some()
        || std::env::var_os("EVORCH_GIT_WORKER").is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot override the Windows Git worker",
        ));
    }
    let digest = option_env!("EVORCH_WINDOWS_GIT_SHA256").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "this build has no packaged Windows Git worker",
        )
    })?;
    let path = std::env::current_exe()?.with_file_name("evorch-git-worker.exe");
    Ok((path, Some(digest)))
}

impl Image {
    pub(super) fn git(
        stage: &stage::Stage,
        workspace: (u64, u64),
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let (path, digest) = worker()?;
        let (file, parents) = installation::pin_executable(&path)?;
        for dir in &parents {
            if identity(dir)? == workspace {
                return Err(denied());
            }
        }
        relative::require_unnamed_stream(&file)?;
        Self::install(
            stage,
            Some("git bin"),
            ("evorch-git-worker.exe", file),
            64 << 20,
            digest,
            check,
        )
    }
}
