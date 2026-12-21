//! The files one executor call was allowed to open.
//!
//! The executor judges every path a direct file tool names against the run's
//! boundary, then hands the tool what that judgement chose: for each path, the
//! region root and plain names it has to open. The tool opens through them and
//! never re-reads the path it was given, so a name changed after the judgement
//! cannot lead somewhere the judgement did not cover. It travels in the
//! execution context, not in the arguments, so schemas, events and anything
//! the model sees are unchanged.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use sandbox::pinned::{OpenedTarget, ResolvedRegions, TargetEntry, TargetSelection};
use sandbox::upload::UploadBatch;
use sandbox::{BoundaryRegion, SandboxBoundary};

use crate::ToolError;

#[cfg(unix)]
pub(crate) type DirectoryHandle = std::os::fd::OwnedFd;
#[cfg(windows)]
pub(crate) type DirectoryHandle = std::fs::File;

/// Only for calls where the executor supplied no file boundary. Once the
/// executor has selected a target its pinned handle must be used instead.
pub(crate) fn open_unrestricted(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open};
        // Do not block on a FIFO before checking its type.
        Ok(open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?
        .into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        windows_security::identity(&file)?;
        Ok(file)
    }
}

#[cfg(windows)]
pub(crate) mod listing {
    use super::DirectoryHandle;
    use sandbox::pinned::{ChildKind, stat_child};
    use std::ffi::OsStr;

    #[derive(PartialEq, Eq)]
    pub(crate) enum FileType {
        Directory,
        RegularFile,
        Unknown,
    }

    pub(crate) fn entry_type(directory: &DirectoryHandle, name: &str) -> Option<FileType> {
        match stat_child(directory, OsStr::new(name)).ok()?.kind {
            ChildKind::Directory => Some(FileType::Directory),
            ChildKind::File => Some(FileType::RegularFile),
            _ => None,
        }
    }
}

/// A path of a patch, whether the selection is of its entry, and the selection.
pub(crate) type PatchSelection = (PathBuf, bool, TargetSelection);
pub(crate) type LiveFileBoundary = Arc<RwLock<Option<SandboxBoundary>>>;

#[derive(Debug)]
struct Authorized {
    path: PathBuf,
    /// The entry that an unlink or a rename changes, not the file it names.
    entry: bool,
    selection: TargetSelection,
}

/// Targets the executor approved for one call. Only the executor builds it.
///
/// Besides the targets it holds the regions of that very call, each resolved
/// once, for a tool that has to judge more locations than the ones it was
/// given (the links of a patch). They are never resolved again.
#[derive(Debug, Clone)]
pub struct AuthorizedFileTargets {
    targets: Arc<[Authorized]>,
    regions: ResolvedRegions,
    upload_boundary: Option<LiveFileBoundary>,
    #[cfg(test)]
    upload_base: Option<PathBuf>,
}

impl AuthorizedFileTargets {
    pub(crate) fn new(
        targets: Vec<(PathBuf, bool, TargetSelection)>,
        regions: ResolvedRegions,
    ) -> Self {
        Self {
            targets: targets
                .into_iter()
                .map(|(path, entry, selection)| Authorized {
                    path,
                    entry,
                    selection,
                })
                .collect(),
            regions,
            upload_boundary: None,
            #[cfg(test)]
            upload_base: None,
        }
    }

    pub(crate) fn for_upload(mut self, boundary: LiveFileBoundary) -> Self {
        self.upload_boundary = Some(boundary);
        self
    }
}

/// Whether a call runs under a file boundary.
#[derive(Debug, Clone, Default)]
pub enum FileScope {
    /// No boundary is configured: tools open the paths they are given.
    #[default]
    Unrestricted,
    /// Tools may only open the approved targets.
    Bounded(AuthorizedFileTargets),
}

impl FileScope {
    pub(crate) fn new_upload_batch(
        &self,
        regions: &[BoundaryRegion],
    ) -> std::io::Result<UploadBatch> {
        #[cfg(test)]
        if let Self::Bounded(targets) = self
            && let Some(base) = targets.upload_base.as_ref()
        {
            return UploadBatch::new_in(base, regions);
        }
        UploadBatch::new(regions)
    }

    #[cfg(test)]
    pub(crate) fn with_upload_base(mut self, base: PathBuf) -> Self {
        if let Self::Bounded(targets) = &mut self {
            targets.upload_base = Some(base);
        }
        self
    }

    pub(crate) fn upload_regions(&self) -> Option<Vec<BoundaryRegion>> {
        let Self::Bounded(targets) = self else {
            return None;
        };
        targets
            .upload_boundary
            .as_ref()?
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(SandboxBoundary::regions)
    }

    /// The approved referent of `path`: `Ok(None)` without a boundary.
    ///
    /// # Errors
    /// A bounded call that holds no approval for `path`. That is never read as
    /// "no boundary".
    pub(crate) fn referent(
        &self,
        tool: &str,
        path: &Path,
    ) -> Result<Option<&TargetSelection>, ToolError> {
        self.find(tool, path, false)
    }

    /// The approved entry of `path`, the name a rename or an unlink changes:
    /// `Ok(None)` without a boundary.
    ///
    /// # Errors
    /// As for [`Self::referent`].
    pub(crate) fn entry(
        &self,
        tool: &str,
        path: &Path,
    ) -> Result<Option<&TargetSelection>, ToolError> {
        self.find(tool, path, true)
    }

    fn find(
        &self,
        tool: &str,
        path: &Path,
        entry: bool,
    ) -> Result<Option<&TargetSelection>, ToolError> {
        let Self::Bounded(targets) = self else {
            return Ok(None);
        };
        targets
            .targets
            .iter()
            .find(|target| target.entry == entry && target.path == path)
            .map(|target| Some(&target.selection))
            .ok_or_else(|| ToolError::ExecutionDenied {
                tool_name: tool.into(),
                reason: format!(
                    "{} was not approved by this run's file boundary for this call",
                    path.display()
                ),
                guidance: None,
            })
    }

    /// What a patch is bound to: the regions of this call and, for each path
    /// it names, the entry and referent targets the executor selected before
    /// the tool ran, as `(path, is entry, selection)`. `None` without a boundary.
    pub(crate) fn patch_binding(&self) -> Option<(&ResolvedRegions, Vec<PatchSelection>)> {
        match self {
            Self::Unrestricted => None,
            Self::Bounded(targets) => Some((
                &targets.regions,
                targets
                    .targets
                    .iter()
                    .map(|target| (target.path.clone(), target.entry, target.selection.clone()))
                    .collect(),
            )),
        }
    }
}

/// Opens an approved target. Tests may change the filesystem between the
/// approval and the open of one component through the `before_open` test hook.
pub(crate) fn open_selected(selection: &TargetSelection) -> std::io::Result<OpenedTarget> {
    #[cfg(test)]
    {
        selection.open_observed(&mut |reached| hook::fire(reached))
    }
    #[cfg(not(test))]
    {
        selection.open()
    }
}

/// [`open_selected`], also returning the directories of the region that the walk
/// passed on the way to the target (see `TargetSelection::open_with_ancestors`).
pub(crate) fn open_selected_with_ancestors(
    selection: &TargetSelection,
) -> std::io::Result<(OpenedTarget, Vec<sandbox::pinned::Ancestor>)> {
    #[cfg(test)]
    {
        selection.open_with_ancestors_observed(&mut |reached| hook::fire(reached))
    }
    #[cfg(not(test))]
    {
        selection.open_with_ancestors()
    }
}

/// Opens the directory that holds an approved entry, with the same test
/// observer as [`open_selected`].
pub(crate) fn open_entry_selected(selection: &TargetSelection) -> std::io::Result<TargetEntry> {
    #[cfg(test)]
    {
        selection.open_entry_observed(&mut |reached| hook::fire(reached))
    }
    #[cfg(not(test))]
    {
        selection.open_entry()
    }
}

/// [`open_entry_selected`], making the directories that are missing below the
/// region root.
pub(crate) fn open_entry_creating_selected(
    selection: &TargetSelection,
) -> std::io::Result<TargetEntry> {
    #[cfg(test)]
    {
        selection.open_entry_creating_parents_observed(&mut |reached| hook::fire(reached))
    }
    #[cfg(not(test))]
    {
        selection.open_entry_creating_parents_observed(&mut |_| {})
    }
}

/// Marks the point just before the last name of an approved target is looked
/// at, which [`open_entry_selected`] does not open. It does nothing, except
/// that a test can change the filesystem here.
pub(crate) fn before_leaf(reached: &Path) {
    #[cfg(test)]
    hook::fire(reached);
    #[cfg(not(test))]
    let _ = reached;
}

/// Marks the point after a patch was planned and before it is committed. It
/// does nothing, except that a test can change the filesystem here.
pub(crate) fn before_commit() {
    #[cfg(test)]
    hook::fire_commit();
}

/// Opens an approved directory as a pass-through descriptor, with the same
/// test observer as [`open_selected`].
pub(crate) fn open_pass_through_selected(
    selection: &TargetSelection,
) -> std::io::Result<DirectoryHandle> {
    #[cfg(test)]
    {
        selection.open_pass_through_observed(&mut |reached| hook::fire(reached))
    }
    #[cfg(not(test))]
    {
        selection.open_pass_through()
    }
}

/// Marks the point after a benchmark call's inputs were checked and before its
/// targets are selected. It does nothing, except that a test can change the
/// filesystem here.
pub(crate) fn before_selection() {
    #[cfg(test)]
    hook::fire_selection();
}

#[cfg(test)]
pub(crate) use hook::{before_commit_hook, before_open, before_selection_hook};

#[cfg(test)]
mod hook {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnMut(&Path)>;
    type Once = Box<dyn FnOnce()>;

    thread_local! {
        static BEFORE_OPEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_SELECTION: RefCell<Option<Once>> = const { RefCell::new(None) };
        static BEFORE_COMMIT: RefCell<Option<Once>> = const { RefCell::new(None) };
    }

    pub(super) fn fire(reached: &Path) {
        if let Some(mut hook) = BEFORE_OPEN.with(|slot| slot.borrow_mut().take()) {
            hook(reached);
            BEFORE_OPEN.with(|slot| {
                slot.borrow_mut().get_or_insert(hook);
            });
        }
    }

    pub(super) fn fire_commit() {
        if let Some(hook) = BEFORE_COMMIT.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    pub(super) fn fire_selection() {
        if let Some(hook) = BEFORE_SELECTION.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    /// Calls `hook` with the path of each component just before an open made on
    /// this thread opens it, until the guard drops. The tool's open has to run
    /// on this thread, which a current-thread test runtime guarantees.
    pub(crate) fn before_open(hook: impl FnMut(&Path) + 'static) -> Guard {
        BEFORE_OPEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard
    }

    /// Runs `hook` once, at the next [`super::before_selection`] on this thread.
    pub(crate) fn before_selection_hook(hook: impl FnOnce() + 'static) -> Guard {
        BEFORE_SELECTION.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard
    }

    /// Runs `hook` once, at the next [`super::before_commit`] on this thread.
    pub(crate) fn before_commit_hook(hook: impl FnOnce() + 'static) -> Guard {
        BEFORE_COMMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            BEFORE_OPEN.with(|slot| slot.borrow_mut().take());
            BEFORE_SELECTION.with(|slot| slot.borrow_mut().take());
            BEFORE_COMMIT.with(|slot| slot.borrow_mut().take());
        }
    }
}
