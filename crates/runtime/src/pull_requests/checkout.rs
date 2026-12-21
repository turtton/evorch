//! Finding the local checkout of a pull request's head, so the harness can report that
//! checkout's HEAD commit (`local_worktree_head`).
//!
//! The question is "which checkout holds this pull request's head branch?", and the answer
//! is given only when it is certain:
//!
//! - The search stays inside the directories it is given (the project root, the allowed
//!   directories, the thread's read directories). For each it takes the checkout the
//!   directory belongs to and the worktrees of that repository that live under the
//!   directory. Nothing else on the disk is looked at.
//! - Checkouts are identified by canonical path, so a directory reached twice, through a
//!   symlink or as a subdirectory, is one checkout.
//! - A checkout matches when **any** of its remotes (not only `origin`) names the head
//!   repository on github.com and its current branch is the head branch.
//! - Exactly one match gives its HEAD commit. No match, several matches, a detached HEAD, an
//!   unknown head repository (the fork was deleted), a branch that changed while it was being
//!   read, and a git failure all give no commit, and say why ([`CheckoutMiss`]).
//!
//! Git is run through [`crate::git_read`] (hardened, bounded, under one deadline) on the
//! blocking pool.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::git_read::{GitReadError, GitReader};
use crate::repository::parse_remote;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Observation;
#[cfg(not(windows))]
mod portable;
#[cfg(not(windows))]
pub(crate) use portable::Observation;

/// The most checkouts one resolution looks at; more is "too many to be sure".
pub const MAX_CHECKOUT_CANDIDATES: usize = 32;

const LIST_LIMIT: usize = 256 * 1024;
const SMALL_LIMIT: usize = 16 * 1024;

/// A checkout that holds the head branch of the pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// The canonical path of the checkout.
    pub path: PathBuf,
    /// The commit its HEAD is at (lowercase hex).
    pub head_sha: String,
    /// The name of the remote that points at the head repository.
    pub remote: String,
}

/// Why no checkout was named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutMiss {
    /// The head repository is not known (a deleted fork), so nothing can be matched.
    HeadRepositoryUnknown,
    /// No checkout in the given directories is on the head branch of the head repository
    /// (or the directories hold no git checkout at all).
    NoCheckout,
    /// A checkout of the head repository has a detached HEAD, and no other one matches.
    Detached,
    /// More than one checkout matches.
    Ambiguous,
    /// The branch or HEAD of a checkout changed while it was being read.
    Changed,
    /// More than [`MAX_CHECKOUT_CANDIDATES`] checkouts are in range.
    TooManyCandidates,
    /// Git failed (not installed, unreadable repository, output over the limit).
    ReadFailed,
    /// The deadline passed.
    TimedOut,
}

/// The outcome of a resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutResolution {
    /// Exactly one checkout matches.
    Found(Checkout),
    /// No checkout can be named.
    Missing(CheckoutMiss),
}

impl CheckoutResolution {
    /// The HEAD commit of the matching checkout, if there is exactly one.
    #[must_use]
    pub fn head_sha(&self) -> Option<&str> {
        match self {
            Self::Found(checkout) => Some(&checkout.head_sha),
            Self::Missing(_) => None,
        }
    }
}

/// Finds the checkout of `head_branch` of `head_repository` (`owner/name`, lowercase; `None`
/// when unknown) among `dirs`, within `budget`. Runs git on the blocking pool.
pub async fn resolve_checkout(
    dirs: Vec<PathBuf>,
    head_repository: Option<String>,
    head_branch: String,
    budget: Duration,
    ledger: Option<sandbox::SpawnLedger>,
) -> CheckoutResolution {
    tokio::task::spawn_blocking(move || {
        resolve_blocking(
            &dirs,
            head_repository.as_deref(),
            &head_branch,
            budget,
            ledger,
        )
    })
    .await
    .unwrap_or(CheckoutResolution::Missing(CheckoutMiss::ReadFailed))
}

/// [`resolve_checkout`] without the pool, for a caller that is already on a blocking thread.
#[must_use]
pub fn resolve_blocking(
    dirs: &[PathBuf],
    head_repository: Option<&str>,
    head_branch: &str,
    budget: Duration,
    ledger: Option<sandbox::SpawnLedger>,
) -> CheckoutResolution {
    let reader = GitReader::owned(Instant::now() + budget, ledger);
    resolve_with(&reader, dirs, head_repository, head_branch, &|_, _| {})
}

/// [`resolve_checkout`] for the one checkout a shell call ran in. `call_dir` is where the call
/// says it ran (a literal `cd`, or the directory the shell was started in); it must be a
/// canonical path under `dirs`: with a symlink or a `..` in it, the text no longer says which
/// directory the shell was in, so nothing is named. The checkout is the one that contains
/// `call_dir`, and it matches only when its current branch is `head_branch` of `head_repository`.
#[must_use]
pub fn resolve_call_blocking(
    dirs: &[PathBuf],
    call_dir: &Path,
    head_repository: Option<&str>,
    head_branch: &str,
    budget: Duration,
    ledger: Option<sandbox::SpawnLedger>,
) -> CheckoutResolution {
    let reader = GitReader::owned(Instant::now() + budget, ledger);
    resolve_call_with(
        &reader,
        dirs,
        call_dir,
        head_repository,
        head_branch,
        &|_, _| {},
    )
}

pub(crate) fn resolve_call_with(
    reader: &GitReader,
    dirs: &[PathBuf],
    call_dir: &Path,
    head_repository: Option<&str>,
    head_branch: &str,
    hook: &dyn Fn(Stage, &Path),
) -> CheckoutResolution {
    use CheckoutResolution::Missing;
    let head_repository = head_repository
        .map(|repository| repository.trim().to_ascii_lowercase())
        .filter(|repository| {
            repository
                .split_once('/')
                .is_some_and(|(o, n)| !o.is_empty() && !n.is_empty())
        });
    let Some(head_repository) = head_repository else {
        return Missing(CheckoutMiss::HeadRepositoryUnknown);
    };
    let mut paths = Observation::default();
    let Some(canonical) = paths.authorized(call_dir, dirs) else {
        return Missing(CheckoutMiss::NoCheckout);
    };
    // A Windows pin already checked the original spelling and permits
    // either the drive or verbatim form of this one directory.
    #[cfg(not(windows))]
    if canonical != call_dir {
        return Missing(CheckoutMiss::NoCheckout);
    }
    let toplevel = match git_text(
        reader,
        &canonical,
        &["rev-parse", "--show-toplevel"],
        SMALL_LIMIT,
    ) {
        Ok(Some(text)) => text,
        Ok(None) => return Missing(CheckoutMiss::NoCheckout),
        Err(miss) => return Missing(miss),
    };
    let Ok(Some(toplevel)) = paths.top(&canonical, Path::new(toplevel.trim_end_matches('\n')))
    else {
        return Missing(CheckoutMiss::ReadFailed);
    };
    match inspect(reader, &toplevel, &head_repository, head_branch, hook) {
        Ok(Inspection::Match(checkout)) => CheckoutResolution::Found(checkout),
        Ok(Inspection::NoMatch) => Missing(CheckoutMiss::NoCheckout),
        Ok(Inspection::Detached) => Missing(CheckoutMiss::Detached),
        Ok(Inspection::ReadFailed) => Missing(CheckoutMiss::ReadFailed),
        Err(miss) => Missing(miss),
    }
}

/// Where in the inspection of a candidate a test hook is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Before anything of the candidate is read.
    BeforeRead,
    /// After the first read of HEAD and the remotes, before the second read of HEAD.
    BetweenReads,
}

/// What one candidate looked like.
enum Inspection {
    Match(Checkout),
    NoMatch,
    Detached,
    ReadFailed,
}

pub(crate) fn resolve_with(
    reader: &GitReader,
    dirs: &[PathBuf],
    head_repository: Option<&str>,
    head_branch: &str,
    hook: &dyn Fn(Stage, &Path),
) -> CheckoutResolution {
    resolve_observed(
        &mut Observation::default(),
        reader,
        dirs,
        head_repository,
        head_branch,
        hook,
    )
}

/// The caller can retain the directory observation through additional
/// evidence reads (index flags, status and final HEAD).
pub(crate) fn resolve_observed(
    paths: &mut Observation,
    reader: &GitReader,
    dirs: &[PathBuf],
    head_repository: Option<&str>,
    head_branch: &str,
    hook: &dyn Fn(Stage, &Path),
) -> CheckoutResolution {
    use CheckoutResolution::Missing;
    let head_repository = head_repository
        .map(|repository| repository.trim().to_ascii_lowercase())
        .filter(|repository| {
            repository
                .split_once('/')
                .is_some_and(|(o, n)| !o.is_empty() && !n.is_empty())
        });
    let Some(head_repository) = head_repository else {
        return Missing(CheckoutMiss::HeadRepositoryUnknown);
    };
    let candidates = match candidates(reader, dirs, paths) {
        Ok(candidates) => candidates,
        Err(miss) => return Missing(miss),
    };
    if candidates.len() > MAX_CHECKOUT_CANDIDATES {
        return Missing(CheckoutMiss::TooManyCandidates);
    }
    let mut matches = Vec::new();
    let (mut detached, mut read_failed) = (false, false);
    for path in &candidates {
        match inspect(reader, path, &head_repository, head_branch, hook) {
            Ok(Inspection::Match(checkout)) => matches.push(checkout),
            Ok(Inspection::NoMatch) => {}
            Ok(Inspection::Detached) => detached = true,
            Ok(Inspection::ReadFailed) => read_failed = true,
            Err(miss) => return Missing(miss),
        }
    }
    // A candidate that could not be read may be a second match, so no commit is named.
    if read_failed {
        return Missing(CheckoutMiss::ReadFailed);
    }
    match matches.len() {
        1 => CheckoutResolution::Found(matches.remove(0)),
        0 if detached => Missing(CheckoutMiss::Detached),
        0 => Missing(CheckoutMiss::NoCheckout),
        _ => Missing(CheckoutMiss::Ambiguous),
    }
}

fn miss_of(error: GitReadError) -> CheckoutMiss {
    match error {
        GitReadError::TimedOut => CheckoutMiss::TimedOut,
        GitReadError::TooLarge | GitReadError::Failed => CheckoutMiss::ReadFailed,
    }
}

/// The text a successful git command printed, or `None` when it exited non-zero.
fn git_text(
    reader: &GitReader,
    dir: &Path,
    arguments: &[&str],
    limit: usize,
) -> Result<Option<String>, CheckoutMiss> {
    let output = reader.run(dir, arguments, limit).map_err(miss_of)?;
    if !output.status.success() {
        return Ok(None);
    }
    String::from_utf8(output.stdout)
        .map(Some)
        .map_err(|_| CheckoutMiss::ReadFailed)
}

/// The canonical checkouts in range, sorted. A directory contributes the checkout it
/// belongs to, and the worktrees of that repository that are located under it.
fn candidates(
    reader: &GitReader,
    dirs: &[PathBuf],
    paths: &mut Observation,
) -> Result<BTreeSet<PathBuf>, CheckoutMiss> {
    let mut roots = BTreeSet::new();
    for dir in dirs {
        if Instant::now() >= reader.deadline() {
            return Err(CheckoutMiss::TimedOut);
        }
        if let Some(root) = paths.root(dir)? {
            roots.insert(root);
        }
    }
    let mut found = BTreeSet::new();
    for root in &roots {
        let Some(toplevel) =
            git_text(reader, root, &["rev-parse", "--show-toplevel"], SMALL_LIMIT)?
        else {
            continue;
        };
        let Some(toplevel) = paths.top(root, Path::new(toplevel.trim_end_matches('\n')))? else {
            continue;
        };
        found.insert(toplevel.clone());
        // With -z Git leaves UTF-8 names and embedded whitespace intact.
        // In particular a non-ASCII Windows checkout must not disappear
        // from the ambiguity check because Git quoted it.
        let Some(list) = git_text(
            reader,
            &toplevel,
            &["worktree", "list", "--porcelain", "-z"],
            LIST_LIMIT,
        )?
        else {
            return Err(CheckoutMiss::ReadFailed);
        };
        for entry in worktrees(&list)? {
            if Instant::now() >= reader.deadline() {
                return Err(CheckoutMiss::TimedOut);
            }
            if let Some(path) = paths.linked(root, Path::new(entry))? {
                found.insert(path);
            }
            if found.len() > MAX_CHECKOUT_CANDIDATES {
                return Err(CheckoutMiss::TooManyCandidates);
            }
        }
    }
    Ok(found)
}

/// The paths of live, non-bare worktrees in the NUL-delimited format.
/// A partial record can hide a second match. Never guess its contents.
fn worktrees(list: &str) -> Result<Vec<&str>, CheckoutMiss> {
    let data = list.strip_suffix("\0\0").ok_or(CheckoutMiss::ReadFailed)?;
    let mut live = Vec::new();
    for block in data.split("\0\0") {
        let mut fields = block.split('\0');
        let path = fields
            .next()
            .and_then(|line| line.strip_prefix("worktree "))
            .filter(|path| !path.is_empty())
            .ok_or(CheckoutMiss::ReadFailed)?;
        let mut omit = false;
        for field in fields {
            if field.is_empty() || field.starts_with("worktree ") {
                return Err(CheckoutMiss::ReadFailed);
            }
            omit |= field == "bare" || field == "prunable" || field.starts_with("prunable ");
        }
        if !omit {
            live.push(path);
        }
    }
    Ok(live)
}

/// HEAD as read at one moment: the branch it is on (`None` when detached) and its commit.
#[derive(Debug, PartialEq, Eq)]
struct Head {
    branch: Option<String>,
    sha: String,
}

/// `Ok(None)` for a repository without a commit yet.
fn read_head(reader: &GitReader, dir: &Path) -> Result<Option<Head>, CheckoutMiss> {
    let symbolic = reader
        .run(dir, &["symbolic-ref", "-q", "HEAD"], SMALL_LIMIT)
        .map_err(miss_of)?;
    let branch = match symbolic.status.code() {
        Some(0) => {
            let reference = String::from_utf8(symbolic.stdout)
                .map_err(|_| CheckoutMiss::ReadFailed)?
                .trim()
                .to_owned();
            // A HEAD that points somewhere else than a local branch matches no branch name.
            Some(
                reference
                    .strip_prefix("refs/heads/")
                    .map_or_else(|| format!("({reference})"), str::to_owned),
            )
        }
        Some(1) => None,
        _ => return Err(CheckoutMiss::ReadFailed),
    };
    let Some(sha) = git_text(
        reader,
        dir,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        SMALL_LIMIT,
    )?
    else {
        return Ok(None);
    };
    let sha = sha.trim().to_ascii_lowercase();
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CheckoutMiss::ReadFailed);
    }
    Ok(Some(Head { branch, sha }))
}

/// The remote (its name) whose fetch URL is the head repository on github.com.
fn matching_remote(
    reader: &GitReader,
    dir: &Path,
    head_repository: &str,
) -> Result<Option<String>, CheckoutMiss> {
    let Some(text) = git_text(reader, dir, &["remote", "-v"], LIST_LIMIT)? else {
        return Err(CheckoutMiss::ReadFailed);
    };
    for line in text.lines() {
        // `<name>\t<url> (fetch)`
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let Some(url) = rest.strip_suffix(" (fetch)") else {
            continue;
        };
        if let Some(identity) = parse_remote(url)
            && identity.is_github_com()
            && identity.lowercase_slug() == head_repository
        {
            return Ok(Some(name.to_owned()));
        }
    }
    Ok(None)
}

/// A timeout or a change of the checkout ends the whole resolution (`Err`); any other trouble
/// with one checkout only rules that checkout out.
fn inspect(
    reader: &GitReader,
    path: &Path,
    head_repository: &str,
    head_branch: &str,
    hook: &dyn Fn(Stage, &Path),
) -> Result<Inspection, CheckoutMiss> {
    let soft = |miss: CheckoutMiss| match miss {
        CheckoutMiss::TimedOut => Err(CheckoutMiss::TimedOut),
        _ => Ok(Inspection::ReadFailed),
    };
    hook(Stage::BeforeRead, path);
    let first = match read_head(reader, path) {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(Inspection::NoMatch),
        Err(miss) => return soft(miss),
    };
    let remote = match matching_remote(reader, path, head_repository) {
        Ok(Some(remote)) => remote,
        Ok(None) => return Ok(Inspection::NoMatch),
        Err(miss) => return soft(miss),
    };
    hook(Stage::BetweenReads, path);
    let second = match read_head(reader, path) {
        Ok(Some(head)) => head,
        Ok(None) => return Err(CheckoutMiss::Changed),
        Err(miss) => return soft(miss),
    };
    if first != second {
        return Err(CheckoutMiss::Changed);
    }
    match first.branch {
        None => Ok(Inspection::Detached),
        Some(branch) if branch == head_branch => Ok(Inspection::Match(Checkout {
            path: path.to_owned(),
            head_sha: first.sha,
            remote,
        })),
        Some(_) => Ok(Inspection::NoMatch),
    }
}

#[cfg(test)]
mod tests;
