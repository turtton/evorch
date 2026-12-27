//! The descriptor-relative walk behind [`super::enumerate`].

pub(super) mod case;
mod collector;
pub(super) mod git;
pub(super) mod hook;
pub(super) mod list;
mod marker;
mod root;
mod rules;
mod walk;

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use sandbox::pinned::PinnedDirectory;

use super::{EnumerateError, Enumeration, Limits, Manifest, RepoInfo};

pub(super) fn enumerate(
    path: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<Enumeration, EnumerateError> {
    let root = root::open(path)?;
    let layout = git::Layout::new(PathBuf::from(root.identity.key.as_str()), &root.directory);
    // Decided once, before any rule is compiled, and held for the whole enumeration.
    let mut rules = rules::RuleStack::new(case::of(&root.directory.fd));
    // One for the enumeration: resolving the root below its repository lists names too.
    let mut names = list::NameBudget::default();
    let repo = repository(
        &layout,
        &root.directory,
        &mut rules,
        limits,
        cancel,
        &mut names,
    )?;
    layout.revalidate()?;
    let (entries, excluded) =
        walk::Walk::new(limits, cancel, &layout, rules, names).run(&root.directory.fd)?;
    Ok(Enumeration {
        root: root.identity,
        repo,
        manifest: Arc::new(Manifest::from_entries(entries)),
        excluded,
    })
}

/// The repository that holds the root, with its `info/exclude` added to the rules. A root
/// that those rules exclude, itself or through a directory above it, is refused.
fn repository(
    layout: &git::Layout,
    root: &PinnedDirectory,
    rules: &mut rules::RuleStack,
    limits: &Limits,
    cancel: &AtomicBool,
    names: &mut list::NameBudget,
) -> Result<Option<RepoInfo>, EnumerateError> {
    let Some(git::Repository { top, common, below }) =
        layout.repository(root, limits, cancel, names)?
    else {
        return Ok(None);
    };
    let mut exclude_file = None;
    if let Some((path, content)) = git::read_exclude(&common, limits)? {
        let source = path.as_os_str().as_bytes();
        rules.set_exclude(&content, source, below, limits)?;
        if rules.excludes_root() {
            return Err(EnumerateError::RootExcludedByRepo {
                pattern_source: collector::display(source),
            });
        }
        exclude_file = Some(path);
    }
    Ok(Some(RepoInfo { top, exclude_file }))
}
