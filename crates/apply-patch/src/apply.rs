// Derived from OpenAI Codex (https://github.com/openai/codex):
// `codex-rs/apply-patch/src/lib.rs`
// at revision 7c568b331b9e0810ae7164f4bd680cec5f69f2fc
// (Apache-2.0, Copyright 2025 OpenAI).
// Modified by the evorch authors: application semantics derived from upstream's
// lib.rs, reworked into read-only planning and atomic per-file commits.
// See UPSTREAM.md and the root NOTICE.

//! Read-only planning followed by per-file atomic commits.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::Permissions;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::file_update::derive_new_contents_from_chunks;
use crate::fs::{PatchFs, Probe, StdFs, TargetRole, directory_error};
use crate::{ApplyPatchError, ErrorClass, Hunk, IoError, parse_patch, targets};

/// The final, resolved path and its last patch spelling used to report a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedChange {
    pub path: PathBuf,
    pub raw: PathBuf,
    pub change: ChangeKind,
}

/// A before/after delta, with moves stored at their final destination path.
///
/// `old` and `overwritten` refer to the initial disk snapshot, not an
/// intermediate virtual state. A completed move also represents removal of
/// `from`; an incomplete move is instead reported as an add/update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeKind {
    Added {
        content: String,
        overwritten: Option<String>,
    },
    Updated {
        old: String,
        new: String,
    },
    Moved {
        from: PathBuf,
        old: String,
        new: String,
        overwritten: Option<String>,
    },
    Deleted {
        old: String,
    },
}

impl AppliedChange {
    fn letter(&self) -> char {
        match self.change {
            ChangeKind::Added { .. } => 'A',
            ChangeKind::Updated { .. } | ChangeKind::Moved { .. } => 'M',
            ChangeKind::Deleted { .. } => 'D',
        }
    }
}

/// Results describe final disk mutations, not intermediate hunk operations.
///
/// `changes` aggregates repeated operations to one before/after change per
/// final path; a completed move also accounts for removal of its source.
/// In contrast, `summary` lists every hunk (including no-ops), in upstream's
/// added/modified/deleted order, using the paths as written in the patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub changes: Vec<AppliedChange>,
    pub summary: String,
}

/// An I/O error and only the mutations actually persisted before it occurred.
///
/// `committed` uses the same final-path aggregation as [`Applied::changes`],
/// unlike the per-hunk success summary in [`Applied::summary`].
/// No rollback is attempted. A move whose destination was written but whose
/// source was not removed is reported as an add/update, not a completed move.
/// Parent directories created during commit can remain after a failure; they
/// are not textual file changes and are not included in `committed`.
#[derive(Debug)]
pub struct CommitFailure {
    pub error: ApplyPatchError,
    pub committed: Vec<AppliedChange>,
}

impl fmt::Display for CommitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error)?;
        if !self.committed.is_empty() {
            writeln!(f, "\nApplied before the failure:")?;
            for change in &self.committed {
                writeln!(f, "{} {}", change.letter(), change.raw.display())?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for CommitFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl CommitFailure {
    pub fn class(&self) -> ErrorClass {
        self.error.class()
    }
}

/// The convenience API retains whether failure occurred before or during commit.
#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error(transparent)]
    Plan(#[from] ApplyPatchError),
    #[error(transparent)]
    Commit(#[from] CommitFailure),
}

impl ApplyError {
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Plan(error) => error.class(),
            Self::Commit(failure) => failure.class(),
        }
    }
}

/// Plan without writing, then commit. See [`Plan::commit`] for its guarantees.
pub fn apply_patch(patch: &str, root: Option<&Path>) -> Result<Applied, ApplyError> {
    Ok(plan(patch, root)?.commit()?)
}

/// The links one path was resolved through so far. A path that follows a link
/// inside the allowed area may not follow a link outside it afterwards.
#[derive(Debug, Clone, Copy, Default)]
struct Chain {
    entered: bool,
}

/// Why resolving a path stopped.
enum WalkError {
    Io(io::Error),
    /// The link that left the allowed area after the path had entered it.
    Outside(PathBuf),
    /// The location the walk ended at is not the one fixed for the input.
    Changed(PathBuf),
}

impl From<io::Error> for WalkError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl WalkError {
    fn into_error(self, context: &str, path: &Path, raw: &Path) -> ApplyPatchError {
        match self {
            Self::Io(error) => io_error(context, path, error),
            Self::Outside(link) => ApplyPatchError::LinkChain {
                path: raw.to_path_buf(),
                link,
            },
            Self::Changed(location) => ApplyPatchError::TargetChanged {
                path: raw.to_path_buf(),
                location,
            },
        }
    }
}

/// The most links one resolution follows.
const MAX_LINKS: u32 = 40;

/// Records that `link` is followed, refusing it when it lies outside the
/// allowed area after an earlier link inside it was followed.
fn admit(io: &mut dyn PatchFs, chain: &mut Chain, link: &Path) -> Result<(), WalkError> {
    if io.within_allowed_area(link) {
        chain.entered = true;
        Ok(())
    } else if chain.entered {
        Err(WalkError::Outside(link.to_path_buf()))
    } else {
        Ok(())
    }
}

fn too_many_links() -> io::Error {
    io::Error::other("too many levels of symbolic links")
}

/// Walks `rest` from the canonical directory `start`, one name at a time,
/// following links itself. The result has no link in it. A name that is absent
/// ends the walk when `strict`; otherwise the names after it are kept as they
/// are, as the place of a file that does not exist yet.
fn walk(
    io: &mut dyn PatchFs,
    start: PathBuf,
    rest: &Path,
    strict: bool,
    chain: &mut Chain,
    budget: &mut u32,
) -> Result<PathBuf, WalkError> {
    let mut resolved = start;
    let mut missing = false;
    for component in rest.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(prefix)
                if rest.is_absolute()
                    && matches!(
                        prefix.kind(),
                        std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
                    ) =>
            {
                resolved = PathBuf::from(prefix.as_os_str());
            }
            Component::Prefix(_) => {
                return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
            }
            Component::RootDir => resolved.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                if missing {
                    return Err(io::Error::from(io::ErrorKind::NotFound).into());
                }
                resolved.pop();
            }
            Component::Normal(name) => {
                if missing {
                    resolved.push(name);
                    continue;
                }
                let candidate = resolved.join(name);
                match io.probe(&candidate)? {
                    Probe::Directory => resolved = candidate,
                    Probe::Link(target) => {
                        if *budget == 0 {
                            return Err(too_many_links().into());
                        }
                        *budget -= 1;
                        admit(io, chain, &candidate)?;
                        let base = if target.is_absolute() {
                            PathBuf::from("/")
                        } else {
                            resolved.clone()
                        };
                        resolved = walk(io, base, &target, true, chain, budget)?;
                    }
                    Probe::Absent if strict => {
                        return Err(io::Error::from(io::ErrorKind::NotFound).into());
                    }
                    Probe::Absent => {
                        missing = true;
                        resolved = candidate;
                    }
                    Probe::File | Probe::Other => {
                        return Err(io::Error::from(io::ErrorKind::NotADirectory).into());
                    }
                }
            }
        }
    }
    Ok(resolved)
}

/// Resolves the parent of `path` (links in it are followed, a missing tail is
/// kept for a new file) and joins the last name unresolved: it may be unlinked.
fn entry_destination(
    io: &mut dyn PatchFs,
    path: &Path,
    chain: &mut Chain,
) -> Result<PathBuf, WalkError> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no filename"))?;
    let parent = path.parent().unwrap_or(Path::new("."));
    let absolute = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        std::env::current_dir()?.join(parent)
    };
    let mut budget = MAX_LINKS;
    let parent = walk(io, PathBuf::from("/"), &absolute, false, chain, &mut budget)?;
    Ok(parent.join(name))
}

/// Reads the state of `entry`, following links to the file the contents are
/// read from, and only after every link on the way was admitted.
fn read_state(
    io: &mut dyn PatchFs,
    input: &Path,
    entry: &Path,
    mut chain: Chain,
) -> Result<VfsState, WalkError> {
    let mut current = entry.to_path_buf();
    for _ in 0..=MAX_LINKS {
        match io.probe(&current)? {
            Probe::Absent => return Ok(VfsState::Absent),
            Probe::Link(target) => {
                admit(io, &mut chain, &current)?;
                let joined = current.parent().unwrap_or(Path::new(".")).join(target);
                current = entry_destination(io, &joined, &mut chain)?;
            }
            Probe::Directory => return Err(directory_error().into()),
            Probe::File | Probe::Other => {
                if !io.confirms(input, TargetRole::Content, &current) {
                    return Err(WalkError::Changed(current));
                }
                let file = io.read_file(&current)?;
                return Ok(VfsState::Text {
                    content: file.content,
                    mode: Some(file.mode),
                    origin: entry.to_path_buf(),
                });
            }
        }
    }
    Err(too_many_links().into())
}

#[derive(Debug, Clone)]
enum VfsState {
    Absent,
    Text {
        content: String,
        mode: Option<Permissions>,
        origin: PathBuf,
    },
}

impl VfsState {
    fn content(&self) -> Option<&str> {
        match self {
            Self::Absent => None,
            Self::Text { content, .. } => Some(content),
        }
    }

    fn mode(&self) -> Option<Permissions> {
        match self {
            Self::Absent => None,
            Self::Text { mode, .. } => mode.clone(),
        }
    }

    fn same_file(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Absent, Self::Absent) => true,
            (
                Self::Text {
                    content: a,
                    mode: am,
                    ..
                },
                Self::Text {
                    content: b,
                    mode: bm,
                    ..
                },
            ) => a == b && am == bm,
            _ => false,
        }
    }
}

#[derive(Debug)]
struct VfsEntry {
    initial: VfsState,
    current: VfsState,
    raw: PathBuf,
    added: bool,
    remove_context: &'static str,
    initial_link: bool,
}

/// A validated, read-only snapshot of the initial and intended final states.
///
/// Planning never creates directories, temporary files, or changes permissions.
/// The caller must serialize competing edits between planning and commit: this
/// type does not lock files or detect external modifications after planning.
#[derive(Debug)]
pub struct Plan {
    files: BTreeMap<PathBuf, VfsEntry>,
    // Final symlinks are directory entries, not duplicate content snapshots.
    // Removing one drops this edge without removing its referent's VFS state.
    links: BTreeMap<PathBuf, PathBuf>,
    summary: String,
    io: Box<dyn PatchFs>,
}

/// Parse and validate every path, then apply hunks in order on a virtual FS.
/// Relative paths need `root`; path resolution is shared with [`targets`].
/// Parse, path, matching, and file-read failures leave the filesystem untouched.
pub fn plan(patch: &str, root: Option<&Path>) -> Result<Plan, ApplyPatchError> {
    plan_with(patch, root, Box::new(StdFs))
}

/// [`plan`] with every file system request made through `io`. A path that
/// follows a link inside `io`'s allowed area and afterwards one outside it is
/// refused as [`ApplyPatchError::LinkChain`] before anything is read through
/// the second link.
pub fn plan_with(
    patch: &str,
    root: Option<&Path>,
    io: Box<dyn PatchFs>,
) -> Result<Plan, ApplyPatchError> {
    let hunks = parse_patch(patch)?.hunks;
    let resolved = targets(patch, root)?;
    if hunks.is_empty() {
        return Err(ApplyPatchError::NoFilesModified);
    }
    let mut plan = Plan {
        files: BTreeMap::new(),
        links: BTreeMap::new(),
        summary: String::new(),
        io,
    };
    let mut paths = resolved.into_iter();
    let mut reports = [Vec::new(), Vec::new(), Vec::new()];
    for hunk in hunks {
        // targets() returns one source for each hunk, plus one move destination.
        let target = paths.next().expect("each hunk has a target");
        let input = target.resolved;
        match hunk {
            Hunk::AddFile { contents, .. } => {
                let path = plan.resolve(&input, &target.raw, "Failed to write file", true)?;
                let entry = plan.load(&input, &path, &target.raw, "Failed to write file")?;
                let mode = entry.current.mode().or_else(|| entry.initial.mode());
                entry.current = VfsState::Text {
                    content: contents,
                    mode,
                    origin: path.clone(),
                };
                entry.added = true;
                reports[0].push(target.raw);
            }
            Hunk::DeleteFile { .. } => {
                let entry_path =
                    plan.resolve(&input, &target.raw, "Failed to delete file", false)?;
                let content_path =
                    plan.resolve(&input, &target.raw, "Failed to delete file", true)?;
                let content =
                    plan.load(&input, &content_path, &target.raw, "Failed to delete file")?;
                require_text(&content.current, &input, "Failed to delete file")?;
                let entry = plan.load(&input, &entry_path, &target.raw, "Failed to delete file")?;
                entry.current = VfsState::Absent;
                entry.remove_context = "Failed to delete file";
                plan.links.remove(&entry_path);
                reports[2].push(target.raw);
            }
            Hunk::UpdateFile {
                move_path, chunks, ..
            } => {
                let entry_path =
                    plan.resolve(&input, &target.raw, "Failed to read file to update", false)?;
                let content_path =
                    plan.resolve(&input, &target.raw, "Failed to read file to update", true)?;
                let entry = plan.load(
                    &input,
                    &content_path,
                    &target.raw,
                    "Failed to read file to update",
                )?;
                let old = require_text(&entry.current, &input, "Failed to read file to update")?;
                let new = derive_new_contents_from_chunks(old, &input.to_string_lossy(), &chunks)?;
                let VfsState::Text { mode, origin, .. } = &entry.current else {
                    unreachable!()
                };
                let mut updated = VfsState::Text {
                    content: new,
                    mode: mode.clone(),
                    origin: origin.clone(),
                };
                if move_path.is_some() {
                    let dest = paths.next().expect("moves have a destination");
                    let mut destination_uses_source = false;
                    let dest_path = plan.resolve_observing(
                        &dest.resolved,
                        &dest.raw,
                        "Failed to write file",
                        true,
                        |entry| destination_uses_source |= entry == entry_path,
                    )?;
                    // Unlinking an entry used to resolve the destination would
                    // discard the write or leave the destination dangling.
                    if !destination_uses_source {
                        if entry_path != content_path
                            && let VfsState::Text { origin, .. } = &mut updated
                        {
                            *origin = entry_path.clone();
                        }
                        let destination = plan.load(
                            &dest.resolved,
                            &dest_path,
                            &dest.raw,
                            "Failed to write file",
                        )?;
                        destination.current = updated;
                        destination.added = false;
                        let source = plan.load(
                            &input,
                            &entry_path,
                            &target.raw,
                            "Failed to remove original",
                        )?;
                        source.current = VfsState::Absent;
                        source.remove_context = "Failed to remove original";
                        plan.links.remove(&entry_path);
                    } else {
                        let entry =
                            plan.load(&input, &content_path, &dest.raw, "Failed to write file")?;
                        entry.current = updated;
                    }
                    reports[1].push(dest.raw);
                } else {
                    entry.current = updated;
                    reports[1].push(target.raw);
                }
            }
        }
    }
    plan.summary
        .push_str("Success. Updated the following files:\n");
    for (letter, paths) in ['A', 'M', 'D'].into_iter().zip(reports) {
        for path in paths {
            plan.summary
                .push_str(&format!("{letter} {}\n", path.display()));
        }
    }
    Ok(plan)
}

impl Plan {
    /// Content operations follow final links; unlink operations stop at the
    /// canonical parent plus filename. Both use the same virtual link topology.
    fn resolve(
        &mut self,
        path: &Path,
        raw: &Path,
        context: &str,
        follow: bool,
    ) -> Result<PathBuf, ApplyPatchError> {
        self.resolve_observing(path, raw, context, follow, |_| {})
    }

    fn resolve_observing(
        &mut self,
        path: &Path,
        raw: &Path,
        context: &str,
        follow: bool,
        mut visit: impl FnMut(&Path),
    ) -> Result<PathBuf, ApplyPatchError> {
        let mut chain = Chain::default();
        let mut current = path.to_path_buf();
        for _ in 0..=MAX_LINKS {
            let entry = entry_destination(self.io.as_mut(), &current, &mut chain)
                .map_err(|error| error.into_error(context, path, raw))?;
            visit(&entry);
            if !self.files.contains_key(&entry)
                && let Probe::Link(target) = self
                    .io
                    .probe(&entry)
                    .map_err(|error| io_error(context, path, error))?
            {
                self.load_through(path, &entry, raw, context, chain)?;
                self.links.insert(
                    entry.clone(),
                    entry.parent().unwrap_or(Path::new(".")).join(target),
                );
            }
            if follow && let Some(target) = self.links.get(&entry).cloned() {
                admit(self.io.as_mut(), &mut chain, &entry)
                    .map_err(|error| error.into_error(context, path, raw))?;
                current = target;
            } else {
                // A link this patch removed leaves its own entry as the place
                // a file is written to: that is the entry of the input.
                let role = if !follow
                    || self
                        .files
                        .get(&entry)
                        .is_some_and(|loaded| loaded.initial_link)
                {
                    TargetRole::Entry
                } else {
                    TargetRole::Content
                };
                if !self.io.confirms(path, role, &entry) {
                    return Err(ApplyPatchError::TargetChanged {
                        path: raw.to_path_buf(),
                        location: entry,
                    });
                }
                return Ok(entry);
            }
        }
        Err(io_error(
            context,
            path,
            io::Error::other("too many levels of symbolic links"),
        ))
    }

    /// `input` is the path the patch names, which the caller fixed the
    /// targets of; `path` is the location to load.
    fn load(
        &mut self,
        input: &Path,
        path: &Path,
        raw: &Path,
        context: &str,
    ) -> Result<&mut VfsEntry, ApplyPatchError> {
        self.load_through(input, path, raw, context, Chain::default())
    }

    /// Loads `path`; when it is a link its state is that of the file it leads
    /// to, reached with the links `chain` already followed.
    fn load_through(
        &mut self,
        input: &Path,
        path: &Path,
        raw: &Path,
        context: &str,
        chain: Chain,
    ) -> Result<&mut VfsEntry, ApplyPatchError> {
        if !self.files.contains_key(path) {
            let initial = read_state(self.io.as_mut(), input, path, chain)
                .map_err(|error| error.into_error(context, path, raw))?;
            let initial_link = matches!(
                self.io
                    .probe(path)
                    .map_err(|error| io_error(context, path, error))?,
                Probe::Link(_)
            );
            self.files.insert(
                path.to_path_buf(),
                VfsEntry {
                    current: initial.clone(),
                    initial,
                    raw: raw.to_path_buf(),
                    added: false,
                    remove_context: "Failed to delete file",
                    initial_link,
                },
            );
        }
        let entry = self.files.get_mut(path).expect("entry was initialized");
        entry.raw = raw.to_path_buf();
        Ok(entry)
    }

    /// Write final differences, in resolved-path order, before removing files.
    ///
    /// Each write uses a same-directory temporary file and an atomic rename.
    /// Existing permissions are preserved; moves inherit source permissions.
    /// Temporary files are removed on every failure path. This is not a
    /// multi-file transaction: I/O failures return the precise committed prefix.
    pub fn commit(self) -> Result<Applied, CommitFailure> {
        let Self {
            files,
            links,
            summary,
            mut io,
        } = self;
        let mut committed = Vec::new();
        for (path, entry) in &files {
            if links.contains_key(path)
                || (entry.initial.same_file(&entry.current) && !entry.initial_link)
            {
                continue;
            }
            let VfsState::Text { content, mode, .. } = &entry.current else {
                continue;
            };
            if let Err(error) = write_entry(io.as_mut(), path, content, mode.clone()) {
                return Err(CommitFailure { error, committed });
            }
            committed.push(Self::write_change(path, entry));
        }
        for (path, entry) in &files {
            if links.contains_key(path)
                || (entry.initial.content().is_none() && !entry.initial_link)
                || !matches!(entry.current, VfsState::Absent)
            {
                continue;
            }
            if let Err(error) = io.remove_file(path) {
                return Err(CommitFailure {
                    error: io_error(entry.remove_context, path, error),
                    committed,
                });
            }
            // Only collapse to Moved after the source has actually been removed.
            let moved_to = files.iter().find(|(dest, candidate)| {
                *dest != path
                    && matches!(&candidate.current, VfsState::Text { origin, .. } if origin == path)
            });
            if let Some((dest, candidate)) = moved_to
                && let Some(change) = committed.iter_mut().find(|change| &change.path == dest)
            {
                change.change = ChangeKind::Moved {
                    from: path.clone(),
                    old: entry.initial.content().unwrap_or_default().to_string(),
                    new: candidate.current.content().unwrap().to_string(),
                    overwritten: candidate.initial.content().map(str::to_string),
                };
                continue;
            }
            committed.push(AppliedChange {
                path: path.clone(),
                raw: entry.raw.clone(),
                change: ChangeKind::Deleted {
                    old: entry.initial.content().unwrap_or_default().to_string(),
                },
            });
        }
        Ok(Applied {
            changes: committed,
            summary,
        })
    }

    fn write_change(path: &Path, entry: &VfsEntry) -> AppliedChange {
        let new = entry.current.content().unwrap().to_string();
        let old = entry.initial.content().map(str::to_string);
        let change = match old {
            Some(old) if !entry.added => ChangeKind::Updated { old, new },
            overwritten => ChangeKind::Added {
                content: new,
                overwritten,
            },
        };
        AppliedChange {
            path: path.to_path_buf(),
            raw: entry.raw.clone(),
            change,
        }
    }
}

fn require_text<'a>(
    state: &'a VfsState,
    path: &Path,
    context: &str,
) -> Result<&'a str, ApplyPatchError> {
    state
        .content()
        .ok_or_else(|| io_error(context, path, io::Error::from(io::ErrorKind::NotFound)))
}

fn io_error(context: &str, path: &Path, source: io::Error) -> ApplyPatchError {
    IoError {
        context: format!("{context} {}", path.display()),
        source,
    }
    .into()
}

/// Writes one final file: the parent directories first, then the file itself.
/// VFS keys already resolve content destinations, so the write replaces this
/// exact entry (including a link deleted then re-added during planning).
fn write_entry(
    io: &mut dyn PatchFs,
    path: &Path,
    content: &str,
    mode: Option<Permissions>,
) -> Result<(), ApplyPatchError> {
    io.probe(path)
        .map_err(|error| io_error("Failed to write file", path, error))?;
    io.create_parent_dirs(path)
        .map_err(|error| io_error("Failed to create parent directories for", path, error))?;
    io.write_file(path, content, mode)
        .map_err(|error| io_error("Failed to write file", path, error))
}
