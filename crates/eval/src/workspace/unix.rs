//! Source transport through the local Git pack protocol (ADR 0036).
use super::*;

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

pub(super) struct Preparation {
    source: String,
    pub(super) toplevel: PathBuf,
    pub(super) object_format: String,
}
impl Preparation {
    pub(super) fn new(
        source: &Path,
        snapshot: &ThreadStartSnapshot,
        target: &Path,
    ) -> Result<Self, PrepareError> {
        let parent = target
            .parent()
            .ok_or_else(|| std::io::Error::other("workspace has no parent directory"))?;
        std::fs::create_dir_all(parent)?;
        check_recorded_source(source, &snapshot.head_commit)?;
        let source = path_str(source)?;
        let object_format = git::text(Path::new(source), &["rev-parse", "--show-object-format"])?;
        std::fs::create_dir(target)?;
        Ok(Self {
            source: source.to_owned(),
            toplevel: target.canonicalize()?,
            object_format,
        })
    }

    pub(super) fn commands(&self) -> (Execution<'_>, Execution<'_>) {
        (Execution::Host, Execution::ClonePreparation)
    }

    pub(super) fn populate(
        &self,
        origin: &Path,
        initial_branch: &str,
        object_format: &str,
        head: &str,
        branch: Option<&str>,
    ) -> Result<(), PrepareError> {
        // Only the recorded commit and its ancestors are transferred, through the pack protocol
        // (never hardlinks or alternates). No tags are followed and FETCH_HEAD is not written,
        // so no ref or log names a later commit.
        Execution::Host.run(
            &self.toplevel,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                self.source.as_str(),
                head,
            ],
        )?;

        // The stand-in for the original remotes holds the same history and nothing else; it is
        // filled from the clone by push, which again transfers only what the ref reaches.
        let origin_str = path_str(origin)?;
        Execution::Host.run(
            &self.toplevel,
            &[
                "init",
                "--quiet",
                "--bare",
                initial_branch,
                object_format,
                origin_str,
            ],
        )?;
        if let Some(branch) = branch {
            Execution::Host.run(
                &self.toplevel,
                &[
                    "push",
                    "--quiet",
                    origin_str,
                    &format!("{head}:refs/heads/{branch}"),
                ],
            )?;
        }
        Execution::Host.run(&self.toplevel, &["remote", "add", "origin", origin_str])?;
        Execution::Host.run(
            &self.toplevel,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "origin",
            ],
        )?;

        Ok(())
    }

    pub(super) fn apply(&self, input: &[u8]) -> Result<(), PrepareError> {
        git::apply_to_clone(&self.toplevel, input).map_err(PrepareError::Apply)
    }

    pub(super) fn start_tree(&self) -> Result<String, PrepareError> {
        Ok(Execution::ClonePreparation.worktree_tree(&self.toplevel)?)
    }

    pub(super) fn project(&self, prefix: &str) -> Result<PathBuf, PrepareError> {
        Ok(self.toplevel.join(prefix))
    }
}
