//! Rebuild a thread's start state in a runner-owned clone (ADR 0036 §3, §4).
//!
//! The clone is initialised empty and receives only the recorded commit and its
//! ancestors, so nothing the user committed afterwards (later branches, tags,
//! unreachable objects) leaks into the replay. Objects are transferred, never
//! shared: alternates would point into the user's repository, which the shell
//! sandbox does not mount. Its `origin` is a bare repository inside the clone's
//! git directory holding the same history, so pull and push work inside the
//! sandbox without network. The user's repository is only read.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use sandbox::Sandbox;
use serde::{Deserialize, Serialize};
use storage::thread_start::{ThreadStartSnapshot, UntrackedEntry, UntrackedKind};

use crate::git::{self, Execution, GitError};

/// Bare repository standing in for the original remotes, relative to the clone's git directory.
const ORIGIN_DIR: &str = "evorch-origin.git";
const START_REF: &str = "refs/evorch/eval-start";
/// Initial branch name of a repository that has no recorded branch to hold.
const FALLBACK_BRANCH: &str = "main";

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("the recorded head commit {0} is not in the source repository")]
    MissingCommit(String),
    #[error("the recorded source repository is gone or is not a git work tree: {0}")]
    NoSourceRepository(String),
    #[error(
        "the recorded source repository is gone or is not a git work tree: {path} is not a git work tree ({cause})"
    )]
    NotWorkTree {
        path: String,
        #[source]
        cause: GitError,
    },
    #[error("the recorded source repository cannot be checked: {0}")]
    SourceUnreadable(GitError),
    #[error("the recorded diff does not apply: {0}")]
    Apply(GitError),
    #[error("cannot restore untracked {path}: {reason}")]
    Untracked { path: String, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

impl CommitIdentity {
    /// The host's `user.name` and `user.email`, or a fixed evaluation identity.
    pub fn from_host(dir: &Path) -> Self {
        Self {
            name: git::user_config(dir, "user.name").unwrap_or_else(|| "evorch eval".into()),
            email: git::user_config(dir, "user.email")
                .unwrap_or_else(|| "eval@evorch.invalid".into()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub toplevel: PathBuf,
    /// The project root inside the clone: `toplevel` joined with the recorded prefix.
    pub project_dir: PathBuf,
    pub origin: PathBuf,
    pub start_tree: String,
    origin_refs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefChange {
    pub name: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceResult {
    pub final_tree: String,
    pub diff: Vec<u8>,
    pub pushed_refs: Vec<RefChange>,
}

/// Whether a thread's recorded start can still be rebuilt from its source: the
/// recorded directory is the top of a git work tree and holds the recorded head
/// commit. It reads only: nothing is cloned, fetched, checked out or applied, no
/// hook runs and no missing object is fetched lazily. The repository's current
/// head may have moved on; only the recorded commit matters. A source that
/// cannot be checked is refused, never assumed usable.
///
/// # Errors
/// Why the start cannot be rebuilt: the repository is gone or is not a work
/// tree top level, the commit is not in it, or the check itself failed.
pub fn check_recorded_source(source: &Path, head_commit: &str) -> Result<(), PrepareError> {
    let shown = source.display();
    if !source.is_dir() {
        return Err(PrepareError::NoSourceRepository(format!(
            "{shown} does not exist"
        )));
    }
    let top = match git::text(source, &["rev-parse", "--show-toplevel"]) {
        Ok(top) => top,
        Err(error) if error.is_not_a_work_tree() => {
            return Err(PrepareError::NotWorkTree {
                path: shown.to_string(),
                cause: error,
            });
        }
        Err(error) => return Err(PrepareError::SourceUnreadable(error)),
    };
    let same = match (Path::new(&top).canonicalize(), source.canonicalize()) {
        (Ok(top), Ok(source)) => top == source,
        _ => false,
    };
    if !same {
        return Err(PrepareError::NoSourceRepository(format!(
            "{shown} is not the top of a git work tree; it lies inside {top}"
        )));
    }
    match git::commit_exists(source, head_commit) {
        Ok(true) => Ok(()),
        Ok(false) => Err(PrepareError::MissingCommit(head_commit.to_owned())),
        Err(error) => Err(PrepareError::SourceUnreadable(error)),
    }
}

/// Rebuild in `target` the history up to the recorded commit, read from `source`, and rebuild the recorded working tree there.
///
/// # Errors
/// Any step that fails leaves the run unusable; a partial state is never returned.
pub fn prepare(
    source: &Path,
    snapshot: &ThreadStartSnapshot,
    target: &Path,
    identity: &CommitIdentity,
) -> Result<Workspace, PrepareError> {
    let parent = target
        .parent()
        .ok_or_else(|| std::io::Error::other("workspace has no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    check_recorded_source(source, &snapshot.head_commit)?;
    let source = path_str(source)?;
    let head = snapshot.head_commit.as_str();
    let branch = snapshot
        .head_ref
        .as_deref()
        .and_then(|name| name.strip_prefix("refs/heads/"));
    let initial_branch = format!("--initial-branch={}", branch.unwrap_or(FALLBACK_BRANCH));
    // The fetched objects must hash the same way as the source's.
    let object_format = format!(
        "--object-format={}",
        git::text(Path::new(source), &["rev-parse", "--show-object-format"])?
    );

    // The clone is built from nothing, not cloned: a clone would carry the source's later
    // branches, tags and objects (hardlinked for a local path) into a replay that must not
    // know about them.
    std::fs::create_dir(target)?;
    let toplevel = target.canonicalize()?;
    git::run(
        &toplevel,
        &["init", "--quiet", &initial_branch, &object_format],
    )?;
    for (key, value) in [
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("user.name", identity.name.as_str()),
        ("user.email", identity.email.as_str()),
    ] {
        git::run(&toplevel, &["config", "--local", key, value])?;
    }
    // Only the recorded commit and its ancestors are transferred, through the pack protocol
    // (never hardlinks or alternates). No tags are followed and FETCH_HEAD is not written,
    // so no ref or log names a later commit.
    git::run(
        &toplevel,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            source,
            head,
        ],
    )?;

    // The stand-in for the original remotes holds the same history and nothing else; it is
    // filled from the clone by push, which again transfers only what the ref reaches.
    let origin = toplevel.join(".git").join(ORIGIN_DIR);
    let origin_str = path_str(&origin)?;
    git::run(
        &toplevel,
        &[
            "init",
            "--quiet",
            "--bare",
            &initial_branch,
            &object_format,
            origin_str,
        ],
    )?;
    if let Some(branch) = branch {
        git::run(
            &toplevel,
            &[
                "push",
                "--quiet",
                origin_str,
                &format!("{head}:refs/heads/{branch}"),
            ],
        )?;
    }
    git::run(&toplevel, &["remote", "add", "origin", origin_str])?;
    git::run(
        &toplevel,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "origin",
        ],
    )?;

    let clone_git = Execution::ClonePreparation;
    match branch {
        Some(branch) => {
            clone_git.run(
                &toplevel,
                &["checkout", "--quiet", "-f", "-B", branch, head],
            )?;
            git::run(
                &toplevel,
                &[
                    "branch",
                    "--quiet",
                    &format!("--set-upstream-to=origin/{branch}"),
                    branch,
                ],
            )?;
        }
        None => {
            clone_git.run(&toplevel, &["checkout", "--quiet", "-f", "--detach", head])?;
        }
    }

    if !snapshot.diff.is_empty() {
        git::apply_to_clone(&toplevel, &snapshot.diff).map_err(PrepareError::Apply)?;
    }
    let mut untracked: Vec<_> = snapshot.untracked.iter().collect();
    untracked.sort_by_key(|entry| entry.kind == UntrackedKind::Symlink);
    #[cfg(windows)]
    let mut links = Vec::new();
    for entry in untracked {
        #[cfg(windows)]
        if entry.kind == UntrackedKind::Symlink {
            links.push((entry.path.as_str(), entry.content.as_slice()));
            continue;
        }
        restore_untracked(&toplevel, entry)?;
    }
    #[cfg(windows)]
    sandbox::pinned::restore_local_links(&std::path::absolute(&toplevel)?, &links).map_err(
        |(path, error)| PrepareError::Untracked {
            path: path.to_owned(),
            reason: error.to_string(),
        },
    )?;

    let start_tree = clone_git.worktree_tree(&toplevel)?;
    git::run(&toplevel, &["update-ref", START_REF, &start_tree])?;
    let origin_refs = refs(Execution::Host, &origin)?;
    let project_dir = toplevel.join(&snapshot.repo_prefix);
    Ok(Workspace {
        toplevel,
        project_dir,
        origin,
        start_tree,
        origin_refs,
    })
}

impl Workspace {
    /// Measure what the replay changed, relative to the rebuilt start.
    ///
    /// # Errors
    /// Fails when the clone can no longer be read, for example after its git directory was removed.
    pub fn finish(&self, sandbox: &dyn Sandbox) -> Result<WorkspaceResult, GitError> {
        let git = Execution::Sandboxed(sandbox);
        let final_tree = git.worktree_tree(&self.toplevel)?;
        let diff = git.run(
            &self.toplevel,
            &[
                "diff",
                "--binary",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                &self.start_tree,
                &final_tree,
            ],
        )?;
        let after = refs(git, &self.origin)?;
        let mut names: Vec<_> = self.origin_refs.keys().chain(after.keys()).collect();
        names.sort();
        names.dedup();
        let pushed_refs = names
            .into_iter()
            .filter_map(|name| {
                let before = self.origin_refs.get(name);
                let now = after.get(name);
                (before != now).then(|| RefChange {
                    name: name.clone(),
                    before: before.cloned(),
                    after: now.cloned(),
                })
            })
            .collect();
        Ok(WorkspaceResult {
            final_tree,
            diff,
            pushed_refs,
        })
    }
}

fn refs(git: Execution<'_>, repository: &Path) -> Result<BTreeMap<String, String>, GitError> {
    Ok(git
        .text(
            repository,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )?
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, id)| (name.to_owned(), id.to_owned()))
        .collect())
}

fn restore_untracked(toplevel: &Path, entry: &UntrackedEntry) -> Result<(), PrepareError> {
    let fail = |reason: String| PrepareError::Untracked {
        path: entry.path.clone(),
        reason,
    };
    let relative = Path::new(&entry.path);
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(fail("the path leaves the repository".into()));
    }
    restore_entry(toplevel, relative, entry, fail)
}

#[cfg(windows)]
fn restore_entry(
    toplevel: &Path,
    relative: &Path,
    entry: &UntrackedEntry,
    fail: impl Fn(String) -> PrepareError,
) -> Result<(), PrepareError> {
    use std::io::Write;
    use windows_security::relative as fs;
    let restore = || -> std::io::Result<()> {
        let root = std::path::absolute(toplevel)?;
        let mut parent = fs::open_root(&root)?;
        let mut parts = relative.components();
        let name = parts.next_back().ok_or(std::io::ErrorKind::InvalidInput)?;
        for component in parts {
            parent =
                sandbox::pinned::open_or_create_child_directory(&parent, component.as_os_str())?;
        }
        debug_assert_eq!(entry.kind, UntrackedKind::File);
        fs::create_new(&parent, Path::new(name.as_os_str()))?.write_all(&entry.content)
    };
    restore().map_err(|error| fail(error.to_string()))
}

#[cfg(unix)]
fn restore_entry(
    toplevel: &Path,
    relative: &Path,
    entry: &UntrackedEntry,
    fail: impl Fn(String) -> PrepareError,
) -> Result<(), PrepareError> {
    let path = toplevel.join(relative);
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor.filter(|dir| *dir != toplevel) {
        match std::fs::symlink_metadata(dir) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(fail(format!("{} is not a directory", dir.display())));
            }
            _ => ancestor = dir.parent(),
        }
    }
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(fail("the path already exists".into()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| fail(error.to_string()))?;
    }
    match entry.kind {
        UntrackedKind::File => write_file(&path, &entry.content, entry.executable),
        UntrackedKind::Symlink => symlink(&entry.content, &path),
    }
    .map_err(|error| fail(error.to_string()))
}

#[cfg(unix)]
fn write_file(path: &Path, content: &[u8], executable: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content)?;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn symlink(target: &[u8], path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(OsStr::from_bytes(target), path)
}

fn path_str(path: &Path) -> Result<&str, PrepareError> {
    path.to_str().ok_or_else(|| {
        PrepareError::Io(std::io::Error::other(format!(
            "path is not UTF-8: {}",
            path.display()
        )))
    })
}

#[cfg(test)]
pub(crate) mod tests;
