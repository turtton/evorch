//! Keep the LPAC loader directory separate from every project file.
mod repository;
use super::{super::stage, *};
use crate::denied;
pub use repository::NotRepository;
pub(super) use repository::resolve;

pub(super) enum Operation {
    Diff(Option<String>),
    ListFiles,
    Status { no_renames: bool },
    Measure(crate::measurement::Baseline),
}
impl Operation {
    pub(super) fn prepare(self, stage: &stage::Stage) -> io::Result<Vec<OsString>> {
        match self {
            Self::Diff(path) => repository::prepare(stage, path.as_deref()),
            Self::ListFiles => {
                // Derive the cwd relative to the *nearest* repository in
                // the immutable project, using the same checks as git_diff.
                let mut args = repository::prepare(stage, Some("."))?;
                args.insert(0, "--list-files".into());
                Ok(args)
            }
            Self::Status { no_renames } => {
                let mut args = repository::prepare(stage, Some("."))?;
                if !args.get(1).is_some_and(|cwd| cwd == ".") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "run isolated git status at the repository root",
                    ));
                }
                let mode = if no_renames {
                    "--status-no-renames"
                } else {
                    "--status"
                };
                args.insert(0, mode.into());
                Ok(args)
            }
            Self::Measure(baseline) => {
                let root = stage.workspace.join("source");
                if root != stage.cwd {
                    return Err(denied());
                }
                Ok(vec![
                    "--measure-replay".into(),
                    root.into_os_string(),
                    baseline.start_tree.into(),
                    baseline.configuration.into(),
                ])
            }
        }
    }
}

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
        let file = Self::pin_source(&path, workspace, check)?;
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
