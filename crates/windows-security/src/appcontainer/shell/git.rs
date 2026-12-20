//! Keep the LPAC loader directory separate from every project file.
mod repository;
use super::{super::stage, *};
use crate::{denied, identity, installation};
pub use repository::NotRepository;
pub(super) use repository::prepare;

#[cfg(test)]
fn worker() -> io::Result<PathBuf> {
    std::env::var_os("EVORCH_TEST_GIT_WORKER")
        .map(PathBuf::from)
        .ok_or_else(denied)
}

#[cfg(not(test))]
fn worker() -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Image {
    pub(super) fn git(
        stage: &stage::Stage,
        workspace: (u64, u64),
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        check()?;
        let (file, parents) = installation::pin_executable(&worker()?)?;
        for dir in &parents {
            if identity(dir)? == workspace {
                return Err(denied());
            }
        }
        relative::require_unnamed_stream(&file)?;
        Self::install(
            stage,
            Some("git bin"),
            vec![("evorch-git-worker.exe", file)],
            64 << 20,
            check,
        )
    }
}
