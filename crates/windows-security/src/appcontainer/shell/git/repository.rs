//! Select a root only inside this immutable snapshot. Never discover
//! a repository through the launcher's own environment or working directory.
use super::*;
use std::path::Component;

#[derive(Debug)]
pub struct NotRepository;
impl std::fmt::Display for NotRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a Git repository in the selected workspace")
    }
}
impl std::error::Error for NotRepository {}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "isolated Git requires a local worktree and a self-contained .git directory",
    )
}

fn repository(cwd: &Path, source: &Path) -> io::Result<PathBuf> {
    for dir in cwd.ancestors().take_while(|dir| dir.starts_with(source)) {
        let git = dir.join(".git");
        if git.try_exists()? {
            if !std::fs::read_dir(dir)?.any(|e| e.is_ok_and(|entry| entry.file_name() == ".git"))
                || !git.is_dir()
                || !git.join("HEAD").is_file()
                || !git.join("objects").is_dir()
                || !git.join("refs").is_dir()
            {
                return Err(unsupported());
            }
            return Ok(dir.to_owned());
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, NotRepository))
}

pub(in crate::appcontainer::shell) fn resolve(
    mut relative: PathBuf,
    path: &Path,
) -> io::Result<PathBuf> {
    for part in path.components() {
        match part {
            Component::Normal(name) => {
                let name = name.to_str().ok_or_else(denied)?;
                relative::check_name(name)?;
                if name.eq_ignore_ascii_case(".git") {
                    return Err(denied());
                }
                relative.push(name);
            }
            Component::CurDir => (),
            Component::ParentDir if relative.pop() => (),
            _ => return Err(denied()),
        }
    }
    Ok(relative)
}

fn filter(root: &Path, cwd: &Path, path: &Path) -> io::Result<OsString> {
    let relative = resolve(
        cwd.strip_prefix(root).map_err(|_| denied())?.to_owned(),
        path,
    )?;
    if relative.as_os_str().is_empty() {
        return Ok(".".into());
    }
    Ok(relative
        .to_str()
        .ok_or_else(denied)?
        .replace('\\', "/")
        .into())
}

pub(in crate::appcontainer::shell) fn prepare(
    stage: &stage::Stage,
    path: Option<&str>,
) -> io::Result<Vec<OsString>> {
    let source = stage.workspace.join("source");
    resolve(
        PathBuf::new(),
        stage.cwd.strip_prefix(&source).map_err(|_| denied())?,
    )?;
    let root = repository(&stage.cwd, &source)?;
    let filter = path
        .map(|p| filter(&root, &stage.cwd, Path::new(p)))
        .transpose()?;
    let mut args = vec![root.into_os_string()];
    args.extend(filter);
    Ok(args)
}
