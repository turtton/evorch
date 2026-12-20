//! Describe a staged repository without discovering or loading any host
//! Git configuration. Only the read-only index, objects and worktree are
//! taken from it. The refs, config and loader directory are private.
use super::{config::Settings, index, stage};
use crate::{denied, relative};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

#[derive(Debug)]
pub struct NotRepository;
impl std::fmt::Display for NotRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a Git repository in the selected workspace")
    }
}
impl std::error::Error for NotRepository {}

pub(in crate::appcontainer) struct Parameters {
    pub args: Vec<OsString>,
    pub env: Vec<(&'static str, OsString)>,
}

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
            if !git.is_dir()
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

// Bound reads separately from the overall project snapshot. Check
// cancellation while admitting an unusually large index.
fn read(path: &Path, limit: u64, check: &mut dyn FnMut() -> io::Result<()>) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size > limit {
        return Err(unsupported());
    }
    let mut data = vec![0; size as usize];
    for chunk in data.chunks_mut(64 * 1024) {
        check()?;
        file.read_exact(chunk)?;
    }
    Ok(data)
}

fn validate(git: &Path, check: &mut dyn FnMut() -> io::Result<()>) -> io::Result<Settings> {
    for entry in [
        "commondir",
        "gitdir",
        "worktrees",
        "config.worktree",
        "index.lock",
        "info/sparse-checkout",
        "info/attributes",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        if git.join(entry).try_exists()? {
            return Err(unsupported());
        }
    }
    let packs = git.join("objects/pack");
    if packs.try_exists()? {
        for item in fs::read_dir(&packs)? {
            check()?;
            if item?
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("promisor"))
            {
                return Err(unsupported());
            }
        }
    }
    let config = git.join("config");
    let settings = if config.try_exists()? {
        Settings::parse(&read(&config, 1024 * 1024, check)?)?
    } else {
        Settings::default()
    };
    let file = git.join("index");
    if file.try_exists()? {
        index::check(&read(&file, 64 << 20, check)?)?;
    }
    Ok(settings)
}

fn filter(root: &Path, cwd: &Path, path: &Path) -> io::Result<OsString> {
    let mut relative = cwd.strip_prefix(root).map_err(|_| denied())?.to_owned();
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
    if relative.as_os_str().is_empty() {
        return Ok(".".into());
    }
    Ok(relative
        .to_str()
        .ok_or_else(denied)?
        .replace('\\', "/")
        .into())
}

fn option(key: &str, value: &Path) -> OsString {
    let mut arg = OsString::from(key);
    arg.push(value);
    arg
}

impl Parameters {
    pub(super) fn prepare(
        stage: &stage::Stage,
        path: Option<&str>,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let root = repository(&stage.cwd, &stage.workspace.join("source"))?;
        let git = root.join(".git");
        let settings = validate(&git, check)?;
        let filter = path
            .map(|p| filter(&root, &stage.cwd, Path::new(p)))
            .transpose()?;
        let grant = stage::read_grant(&stage.package)?;
        let meta = stage.workspace.join("metadata");
        relative::StagedObjects::with_acl(&grant, |objects| {
            let dir = objects.create(&stage.snapshot, Path::new("metadata"), true)?;
            objects.create(&dir, Path::new("refs"), true)?;
            objects
                .create(&dir, Path::new("HEAD"), false)?
                .write_all(b"ref: refs/heads/main\n")?;
            objects.create(&dir, Path::new("config"), false)?;
            Ok(())
        })?;
        let empty = meta.join("config");
        let mut args = vec![
            "--no-pager".into(),
            "--literal-pathspecs".into(),
            option("--git-dir=", &meta),
            option("--work-tree=", &root),
            "-c".into(),
            "core.fsmonitor=false".into(),
            "-c".into(),
            "core.filemode=false".into(),
            "-c".into(),
            format!("core.autocrlf={}", settings.autocrlf).into(),
            "-c".into(),
            format!("core.eol={}", settings.eol).into(),
            "-c".into(),
            format!("core.quotePath={}", settings.quote_path).into(),
            "-c".into(),
            format!("core.ignoreCase={}", settings.ignore_case).into(),
            "-c".into(),
            option("core.attributesFile=", &empty),
            "diff".into(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
        ];
        if let Some(filter) = filter {
            args.extend(["--".into(), filter]);
        }
        let env = vec![
            ("GIT_ATTR_NOSYSTEM", "1".into()),
            ("GIT_CONFIG_GLOBAL", empty.into_os_string()),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_INDEX_FILE", git.join("index").into_os_string()),
            ("GIT_OBJECT_DIRECTORY", git.join("objects").into_os_string()),
            ("GIT_OPTIONAL_LOCKS", "0".into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
        ];
        Ok(Self { args, env })
    }
}
