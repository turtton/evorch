//! Keep the LPAC loader directory separate from every project file.
mod repository;
use super::{super::stage, *};
use crate::{
    denied,
    git_head::{Query as HeadQuery, Revision},
    git_index::Query as IndexQuery,
};
pub use repository::NotRepository;
pub(super) use repository::resolve;

pub(super) enum Operation {
    Diff {
        source: crate::git_patch::Source,
        output: crate::git_patch::Output,
        path: Option<String>,
    },
    ListFiles(IndexQuery),
    IndexBlob(u8, String),
    Head(HeadQuery),
    Status(crate::git_status::Options),
    Measure(crate::measurement::Baseline),
}
impl Operation {
    pub(super) fn list_files(args: &[OsString]) -> io::Result<Self> {
        Ok(Self::ListFiles(IndexQuery::listing(args)?))
    }

    pub(super) fn show(args: &[OsString]) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "use git show HEAD:path, git show HEAD~1:path, git show :path or git show :1:path through :3:path",
            )
        };
        let [operand] = args else {
            return Err(invalid());
        };
        let operand = operand.to_str().ok_or_else(invalid)?;
        let (name, path) = operand.split_once(':').ok_or_else(invalid)?;
        let (stage, path) = match (name, path.as_bytes()) {
            ("", [slot @ b'0'..=b'3', b':', ..]) => (Some(slot - b'0'), &path[2..]),
            ("", _) => (Some(0), path),
            _ => (None, path),
        };
        crate::git_head::check_blob_path(path.strip_prefix("./").unwrap_or(path))
            .map_err(|_| invalid())?;
        Ok(match stage {
            None => Self::Head(HeadQuery::Blob(
                Revision::parse(name).ok_or_else(invalid)?,
                path.to_owned(),
            )),
            Some(stage) => Self::IndexBlob(stage, path.to_owned()),
        })
    }

    pub(super) fn diff(args: &[OsString]) -> io::Result<Self> {
        use crate::git_patch::{Output, Source, Stat};
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "use git diff [--name-only | --name-status | --numstat [--minimal] | --shortstat [--minimal] | --stat [--minimal]] [--no-renames] [--cached [HEAD or HEAD~N] | HEAD | HEAD~N [HEAD] | HEAD^2 HEAD | HEAD~N^2 HEAD] [-- literal-relative-path]. Cached name reports also accept --ignore-submodules=all",
            )
        };
        let mut output = Output::Patch;
        let mut base = None;
        let mut two_commits = false;
        let mut cached = false;
        let mut no_renames = false;
        let mut minimal = false;
        let mut ignore_submodules = false;
        let mut path = None;
        let mut words = args.iter();
        while let Some(arg) = words.next() {
            match arg.to_str().ok_or_else(invalid)? {
                "--name-only" if output == Output::Patch => output = Output::NameOnly,
                "--name-status" if output == Output::Patch => output = Output::NameStatus,
                "--numstat" if output == Output::Patch => {
                    output = Output::Stats {
                        kind: Stat::Numbers,
                        minimal,
                    }
                }
                "--shortstat" if output == Output::Patch => {
                    output = Output::Stats {
                        kind: Stat::Summary,
                        minimal,
                    }
                }
                "--stat" if output == Output::Patch => {
                    output = Output::Stats {
                        kind: Stat::Graph,
                        minimal,
                    }
                }
                "--minimal" if !minimal => minimal = true,
                "--cached" | "--staged" if !cached && base.is_none() => cached = true,
                "--no-renames" if !no_renames && base.is_none() => no_renames = true,
                "--ignore-submodules=all" if !ignore_submodules => ignore_submodules = true,
                name if base.is_none() && name.starts_with("HEAD") => {
                    base = Some(name);
                    if !cached && words.as_slice().first().is_some_and(|s| s == "HEAD") {
                        words.next();
                        two_commits = true;
                    }
                }
                "--" => {
                    let name = words.next().and_then(|s| s.to_str()).ok_or_else(invalid)?;
                    if words.next().is_some() || name.contains(['[', ']', '^']) {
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
        if minimal {
            match &mut output {
                Output::Stats { minimal, .. } => *minimal = true,
                _ => return Err(invalid()),
            }
        }
        let source = if ignore_submodules {
            if !cached || base.is_some() || !output.names() {
                return Err(invalid());
            }
            Source::IndexIgnoringSubmodules { no_renames }
        } else if let Some(name) = base {
            if two_commits {
                Source::Commits {
                    base: crate::git_patch::CommitBase::parse(name).ok_or_else(invalid)?,
                    no_renames,
                }
            } else {
                let base = Revision::parse(name).ok_or_else(invalid)?;
                if !cached && base == Revision::HEAD {
                    Source::Head { no_renames }
                } else {
                    Source::Against {
                        base,
                        cached,
                        no_renames,
                    }
                }
            }
        } else if cached {
            Source::Index { no_renames }
        } else {
            Source::Worktree { no_renames }
        };
        Ok(Self::Diff {
            source,
            path,
            output,
        })
    }

    pub(super) fn metadata_only(&self) -> bool {
        match self {
            Self::ListFiles(_) | Self::IndexBlob(..) | Self::Head(_) => true,
            Self::Diff { source, output, .. } => source.metadata_names(*output),
            Self::Status(_) | Self::Measure(_) => false,
        }
    }

    pub(super) fn can_omit_target(&self) -> bool {
        !self.metadata_only() && matches!(self, Self::Diff { path: None, .. } | Self::Status(_))
    }

    pub(super) fn prepare(
        self,
        stage: &stage::Stage,
        target_pin: Option<File>,
    ) -> io::Result<Vec<OsString>> {
        if target_pin.is_some() && !self.can_omit_target() {
            return Err(denied());
        }
        let format = match &self {
            Self::Diff { output, .. } => output.marker(),
            _ => None,
        };
        let (marker, path): (Option<OsString>, Option<String>) = match self {
            Self::Diff { source, path, .. } => (source.marker().map(OsString::from), path),
            Self::Head(HeadQuery::Blob(revision, path)) => {
                return blob_arguments(stage, &path, revision.blob_marker().into());
            }
            Self::IndexBlob(slot, path) => {
                return blob_arguments(stage, &path, IndexQuery::Blob(slot).marker().into());
            }
            Self::Head(query) => (Some(query.marker().into()), None),
            // Both reports need cwd relative to the nearest repository.
            Self::ListFiles(query) => (Some(query.marker().into()), Some(".".into())),
            Self::Status(options) => (Some(options.to_string().into()), Some(".".into())),
            Self::Measure(baseline) => {
                let root = stage.workspace.join("source");
                if root != stage.cwd {
                    return Err(denied());
                }
                return Ok(vec![
                    "--measure-replay".into(),
                    root.into_os_string(),
                    baseline.start_tree.into(),
                    baseline.configuration.into(),
                ]);
            }
        };
        let mut args = repository::prepare(stage, path.as_deref())?;
        if target_pin.is_some()
            && args.first() != Some(&stage.workspace.join("source").into_os_string())
        {
            return Err(denied());
        }
        if let Some(marker) = marker {
            args.insert(0, marker);
        }
        if let Some(format) = format {
            args.insert(0, format.into());
        }
        if target_pin.is_some() {
            args.insert(0, crate::git_patch::OMIT_TARGET.into());
        }
        Ok(args)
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

fn blob_arguments(stage: &stage::Stage, path: &str, marker: OsString) -> io::Result<Vec<OsString>> {
    // Only the explicit ./ form is relative to the caller. For a
    // root-relative name keep its bytes, including case, intact.
    let relative = path.strip_prefix("./");
    let mut args = repository::prepare(stage, relative)?;
    if relative.is_none() {
        args.push(path.into());
    }
    args.insert(0, marker);
    Ok(args)
}
