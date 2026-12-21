//! Keep the LPAC loader directory separate from every project file.
mod repository;
use super::{super::stage, *};
use crate::denied;
pub use repository::NotRepository;
pub(super) use repository::resolve;

pub(super) enum Operation {
    Diff {
        source: crate::git_patch::Source,
        path: Option<String>,
    },
    // Never parsed from a shell command. Retain the original directory
    // through reconstruction of the snapshot and verification of its root.
    OmittedTarget(File),
    ListFiles,
    Head(crate::git_head::Query),
    Status(crate::git_status::Options),
    Measure(crate::measurement::Baseline),
}
impl Operation {
    pub(super) fn diff(args: &[OsString]) -> io::Result<Self> {
        use crate::git_patch::Source;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "use git diff [--no-renames] [--cached | HEAD] [-- literal-relative-path]",
            )
        };
        let mut head = false;
        let mut cached = false;
        let mut no_renames = false;
        let mut path = None;
        let mut words = args.iter();
        while let Some(arg) = words.next() {
            match arg.to_str().ok_or_else(invalid)? {
                "--cached" | "--staged" if !cached && !head => cached = true,
                "--no-renames" if !no_renames && !head => no_renames = true,
                "HEAD" if !cached && !head => head = true,
                "--" => {
                    let name = words.next().and_then(|s| s.to_str()).ok_or_else(invalid)?;
                    if words.next().is_some() || name.contains(['[', ']']) {
                        return Err(invalid());
                    }
                    let name = name
                        .strip_prefix("./")
                        .or_else(|| name.strip_prefix(r".\"))
                        .unwrap_or(name);
                    if name != "." {
                        for part in name.split(['/', '\\']) {
                            relative::check_long_name(part).map_err(|_| invalid())?;
                            if part.eq_ignore_ascii_case(".git") {
                                return Err(invalid());
                            }
                        }
                    }
                    path = Some(name.to_owned());
                    break;
                }
                _ => return Err(invalid()),
            }
        }
        let source = if head {
            Source::Head { no_renames }
        } else if cached {
            Source::Index { no_renames }
        } else {
            Source::Worktree
        };
        Ok(Self::Diff { source, path })
    }

    pub(super) fn prepare(self, stage: &stage::Stage) -> io::Result<Vec<OsString>> {
        match self {
            Self::Diff { source, path } => {
                let mut args = repository::prepare(stage, path.as_deref())?;
                if let Some(marker) = source.marker() {
                    args.insert(0, marker.into());
                }
                Ok(args)
            }
            Self::OmittedTarget(_pin) => {
                let mut args = repository::prepare(stage, None)?;
                if args.as_slice() != [stage.workspace.join("source").into_os_string()] {
                    return Err(denied());
                }
                args.insert(0, crate::git_patch::OMIT_TARGET.into());
                Ok(args)
            }
            Self::Head(query) => {
                let mut args = repository::prepare(stage, None)?;
                args.insert(0, query.marker().into());
                Ok(args)
            }
            Self::ListFiles => {
                // Derive the cwd relative to the *nearest* repository in
                // the immutable project, using the same checks as git_diff.
                let mut args = repository::prepare(stage, Some("."))?;
                args.insert(0, "--list-files".into());
                Ok(args)
            }
            Self::Status(options) => {
                let mut args = repository::prepare(stage, Some("."))?;
                args.insert(0, options.to_string().into());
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
