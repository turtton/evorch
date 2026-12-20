//! Windows replay inputs are local data only. Git runs in private directories,
//! never in the user's repository. The mirror disappears before the first run.
use super::*;
use crate::git::windows::Git;
use sandbox::ScratchRoot;
use source::Source;
use std::{
    fs::{self, File},
    io,
    time::{Duration, Instant},
};
use windows_security::{appcontainer::SnapshotLimits, installation::Directory, relative};

pub(super) mod measure;
mod source;
mod tree;

fn invalid(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn oid(name: &str, len: usize) -> bool {
    name.len() == len
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn validate_probe_base(source: &Path, base: &Path) -> io::Result<PathBuf> {
    let source = Directory::pin(&std::path::absolute(source)?)?;
    let base = Directory::pin(&base.canonicalize()?)?;
    if source.contains_directory(&base)? {
        return Err(invalid("the probe base is inside the source checkout"));
    }
    Ok(base.path().to_owned())
}

struct Scratch {
    dir: Directory,
    _owner: ScratchRoot,
}

impl Scratch {
    fn new(source: &Directory) -> io::Result<Self> {
        // The Windows temp environment can contain an 8.3 alias.
        let base = Directory::pin(&sandbox::scratch::base().canonicalize()?)?;
        if source.contains_directory(&base)? {
            return Err(invalid("the scratch base is inside the source checkout"));
        }
        let owner = ScratchRoot::ephemeral()?;
        let dir = Directory::pin(&owner.parent().canonicalize()?)?;
        if !base.contains_directory(&dir)? || source.contains_directory(&dir)? {
            return Err(invalid("the private Git scratch area moved"));
        }
        relative::verify_private_directory(dir.handle())?;
        Ok(Self { dir, _owner: owner })
    }

    fn mirror(&self) -> io::Result<PathBuf> {
        let mirror = self.dir.path().join("mirror");
        windows_security::create_private(&mirror)?;
        Ok(mirror)
    }
}

/// Check one recorded commit without running Git against source metadata.
/// A listing result is advisory. Each actual preparation checks the full
/// history again against its own pinned inputs.
///
/// # Errors
/// Returns an error for an unavailable or unsupported checkout or commit.
pub fn check_recorded_source(source: &Path, head: &str) -> Result<(), PrepareError> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let source = Source::open(source, head)?;
    let scratch = Scratch::new(&source.root)?;
    source.stage(&Git::new(deadline)?, &scratch.mirror()?, head, true)
}

pub(super) struct Preparation<'a> {
    snapshot: &'a ThreadStartSnapshot,
    git: Git,
    pub(super) toplevel: PathBuf,
    pub(super) object_format: &'static str,
    checkout: Directory,
    scratch: Scratch,
}

impl<'a> Preparation<'a> {
    pub(super) fn new(
        source: &Path,
        snapshot: &'a ThreadStartSnapshot,
        target: &Path,
    ) -> Result<Self, PrepareError> {
        let deadline = Instant::now() + Duration::from_secs(120);
        tree::validate_snapshot(snapshot)?;
        let head = &snapshot.head_commit;
        let source = Source::open(source, head)?;
        let target = std::path::absolute(target)?;
        let file = target
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| invalid("invalid workspace name"))?;
        relative::check_long_name(file)?;
        let parent = Directory::pin(
            target
                .parent()
                .ok_or_else(|| invalid("workspace has no parent"))?,
        )?;
        if source.root.contains_directory(&parent)? {
            return Err(invalid("the workspace cannot be inside the recorded source").into());
        }
        let toplevel = parent.path().join(file);
        if windows_security::overlap(source.root.path(), &toplevel)?
            || toplevel.symlink_metadata().is_ok()
        {
            return Err(invalid("the replay requires a fresh, separate workspace").into());
        }

        let git = Git::new(deadline)?;
        let scratch = Scratch::new(&source.root)?;
        if windows_security::overlap(scratch.dir.path(), &toplevel)? {
            return Err(invalid("the replay includes its own private scratch area").into());
        }
        let mirror = scratch.mirror()?;
        if let Some(name) = snapshot.head_ref.as_ref() {
            git.run(&mirror, &["check-ref-format", name])?;
        }
        source.stage(&git, &mirror, head, false)?;
        tree::bound_history(&git, &mirror, head)?;
        let start = Instant::now();
        let pack = scratch.dir.path().join("history.pack");
        let mut out = File::create_new(&pack)?;
        git.export(&mirror, head, &mut out, SnapshotLimits::default().bytes)?;
        let length = out.metadata()?.len();
        drop(out);
        tracing::debug!(
            bytes = length,
            elapsed_ms = start.elapsed().as_millis(),
            "packed recorded history"
        );
        // The mirror can contain future objects. Even a cleanup failure
        // must not return a usable workspace with that mirror attached.
        let cleanup = Instant::now();
        fs::remove_dir_all(mirror)?;
        tracing::debug!(
            elapsed_ms = cleanup.elapsed().as_millis(),
            "removed private Git mirror"
        );
        git.check()?;
        windows_security::create_private(&toplevel)?;
        let checkout = Directory::pin(&toplevel)?;
        relative::verify_private_directory(checkout.handle())?;
        if !parent.contains_directory(&checkout)? || source.root.contains_directory(&checkout)? {
            return Err(invalid("the workspace changed while being prepared").into());
        }
        Ok(Self {
            git,
            toplevel,
            object_format: source.format,
            snapshot,
            checkout,
            scratch,
        })
    }

    pub(super) fn commands(&self) -> (Execution<'_>, Execution<'_>) {
        let git = Execution::Prepared(&self.git);
        (git, git)
    }

    pub(super) fn populate(
        &self,
        origin: &Path,
        initial_branch: &str,
        object_format: &str,
        head: &str,
        branch: Option<&str>,
    ) -> Result<(), PrepareError> {
        let git = &self.git;
        let pack = || relative::open_source(self.scratch.dir.handle(), Path::new("history.pack"));
        git.import(&self.toplevel, pack()?)?;
        // Validate the complete imported tree before asking Git to write
        // even the first tracked path into the private worktree.
        let additions = if self.snapshot.diff.is_empty() {
            self.snapshot.untracked.as_slice()
        } else {
            &[]
        };
        tree::prepare_checkout(
            git,
            &self.toplevel,
            head,
            additions,
            &self.snapshot.repo_prefix,
        )?;
        windows_security::create_private(origin)?;
        let bare = Directory::pin(origin)?;
        git.run(
            origin,
            &["init", "--quiet", "--bare", initial_branch, object_format],
        )?;
        if let Some(branch) = branch {
            git.import(origin, pack()?)?;
            git.run(
                origin,
                &["update-ref", &format!("refs/heads/{branch}"), head],
            )?;
            git.run(
                &self.toplevel,
                &["update-ref", &format!("refs/remotes/origin/{branch}"), head],
            )?;
        }
        let address = bare
            .dos_path()?
            .to_str()
            .ok_or_else(|| invalid("invalid local origin"))?;
        git.run(&self.toplevel, &["remote", "add", "origin", address])?;
        fs::remove_file(self.scratch.dir.path().join("history.pack"))?;
        Ok(())
    }

    pub(super) fn check_deadline(&self) -> io::Result<()> {
        self.git.check()
    }

    pub(super) fn project(&self, prefix: &str) -> Result<PathBuf, PrepareError> {
        self.git.check()?;
        if prefix.is_empty() {
            return Ok(self.toplevel.clone());
        }
        let mut project = self.toplevel.clone();
        // Join validated components individually even under a verbatim path.
        project.extend(prefix.trim_end_matches('/').split('/'));
        let pin = Directory::pin(&project)?;
        relative::verify_private_directory(pin.handle())?;
        if !self.checkout.contains_directory(&pin)? || pin.path() != project {
            return Err(invalid("the recorded project does not match the checkout").into());
        }
        Ok(project)
    }
}
