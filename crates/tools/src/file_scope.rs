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
use std::sync::Arc;

use sandbox::pinned::{OpenedTarget, TargetSelection};

use crate::ToolError;

#[derive(Debug)]
struct Authorized {
    path: PathBuf,
    /// The entry that an unlink or a rename changes, not the file it names.
    entry: bool,
    selection: TargetSelection,
}

/// Targets the executor approved for one call. Only the executor builds it.
#[derive(Debug, Clone)]
pub struct AuthorizedFileTargets(Arc<[Authorized]>);

impl AuthorizedFileTargets {
    pub(crate) fn new(targets: Vec<(PathBuf, bool, TargetSelection)>) -> Self {
        Self(
            targets
                .into_iter()
                .map(|(path, entry, selection)| Authorized {
                    path,
                    entry,
                    selection,
                })
                .collect(),
        )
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
        let Self::Bounded(targets) = self else {
            return Ok(None);
        };
        targets
            .0
            .iter()
            .find(|target| !target.entry && target.path == path)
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

/// Opens an approved directory as a pass-through descriptor, with the same
/// test observer as [`open_selected`].
pub(crate) fn open_pass_through_selected(
    selection: &TargetSelection,
) -> std::io::Result<std::os::fd::OwnedFd> {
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
pub(crate) use hook::{before_open, before_selection_hook};

#[cfg(test)]
mod hook {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnMut(&Path)>;
    type Once = Box<dyn FnOnce()>;

    thread_local! {
        static BEFORE_OPEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_SELECTION: RefCell<Option<Once>> = const { RefCell::new(None) };
    }

    pub(super) fn fire(reached: &Path) {
        if let Some(mut hook) = BEFORE_OPEN.with(|slot| slot.borrow_mut().take()) {
            hook(reached);
            BEFORE_OPEN.with(|slot| {
                slot.borrow_mut().get_or_insert(hook);
            });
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

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            BEFORE_OPEN.with(|slot| slot.borrow_mut().take());
            BEFORE_SELECTION.with(|slot| slot.borrow_mut().take());
        }
    }
}
