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
/// approval and the open of one component through [`with_before_open`].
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

#[cfg(test)]
pub(crate) use hook::before_open;

#[cfg(test)]
mod hook {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnMut(&Path)>;

    thread_local! {
        static BEFORE_OPEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn fire(reached: &Path) {
        if let Some(mut hook) = BEFORE_OPEN.with(|slot| slot.borrow_mut().take()) {
            hook(reached);
            BEFORE_OPEN.with(|slot| {
                slot.borrow_mut().get_or_insert(hook);
            });
        }
    }

    /// Calls `hook` with the path of each component just before an open made on
    /// this thread opens it, until the guard drops. The tool's open has to run
    /// on this thread, which a current-thread test runtime guarantees.
    pub(crate) fn before_open(hook: impl FnMut(&Path) + 'static) -> Guard {
        BEFORE_OPEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard
    }

    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            BEFORE_OPEN.with(|slot| slot.borrow_mut().take());
        }
    }
}
