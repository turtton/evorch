//! Wiring of archive-time thread scratch recovery.
//!
//! The host owns the scratch module's worker and injects saved shared-sidebar
//! state through [`install`]. The worker knows nothing about sidebar structure;
//! its ownership adapter still fences every rename against the current lease.
//!
//! The checker runs only on the runtime's archive worker thread. It reads the
//! shared sidebar file without its save lock ([`SidebarStore::read_unlocked`]:
//! the write is atomic, so a reader sees the old or the new file) and never
//! writes it. Anything it cannot establish keeps the scratch:
//!
//! - no shared sidebar configured, or the file cannot be read or parsed;
//! - the thread is not listed, or its family cannot be resolved.
//!
//! The ordinary family is authoritative in the file; a close-only reason
//! also needs a current lane ledger observation.
use runtime::scratch::archive::{ArchiveService, ScratchArchiveChecker};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use workspace_state::{SidebarStore, ThreadId};

/// The checker over the saved shared sidebar at `sidebar` (`None`: no shared
/// sidebar, every query keeps the scratch).
#[must_use]
pub fn sidebar_checker(sidebar: Option<PathBuf>) -> Arc<ScratchArchiveChecker> {
    checker(sidebar, None)
}

type CloseCheck = (
    PathBuf,
    PathBuf,
    Option<Arc<dyn crate::bootstrap::core_startup::CoreStartupDiagnostics>>,
);

fn checker(
    sidebar: Option<PathBuf>,
    close_check: Option<CloseCheck>,
) -> Arc<ScratchArchiveChecker> {
    Arc::new(move |thread: &str| {
        let Some(path) = &sidebar else {
            return Err(io::Error::other(
                "no shared sidebar to confirm the archive; keeping the scratch",
            ));
        };
        let document = SidebarStore::new(path.clone())
            .read_unlocked()
            .map_err(|error| io::Error::other(format!("shared sidebar unreadable: {error}")))?;
        let id = ThreadId::new(thread);
        match document.sidebar.resolve_states().get(&id) {
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "thread is not in the shared sidebar; keeping the scratch",
            )),
            Some(state) if !state.is_resolved() => Err(io::Error::other(
                "thread family is unresolved; keeping the scratch",
            )),
            Some(state) if state.archived => Ok(true),
            Some(_) => {
                if !document
                    .sidebar
                    .resolve_effective_states()
                    .get(&id)
                    .is_some_and(|s| s.archived)
                {
                    return Ok(false);
                }
                let Some((database, root, recovery)) = &close_check else {
                    return Ok(false);
                };
                if recovery.as_ref().is_some_and(|d| d.has_pending_work()) {
                    return Ok(false);
                }
                let db = storage::Database::open_read_only(database).map_err(io::Error::other)?;
                let binding = runtime::thread_retention::check_binding(
                    &db,
                    runtime::thread_retention::BindingPaths {
                        ownership_root: root,
                        sidebar_path: path,
                    },
                )
                .map_err(io::Error::other)?;
                if binding != runtime::thread_retention::BindingStatus::Bound {
                    return Ok(false);
                }
                crate::areas::workspace::close_archive::close_still_archives(
                    &document.sidebar,
                    &id,
                    &db,
                )
                .map_err(io::Error::other)
            }
        }
    })
}

/// Connects the host-owned archive worker to the saved shared sidebar. Call once
/// before archive hints can arrive.
pub fn install(archive: &ArchiveService, sidebar: Option<PathBuf>) {
    archive.set_checker(sidebar_checker(sidebar));
}

pub(crate) fn install_close_checker(
    archive: &ArchiveService,
    sidebar: PathBuf,
    database: PathBuf,
    ownership_root: PathBuf,
    recovery: Option<Arc<dyn crate::bootstrap::core_startup::CoreStartupDiagnostics>>,
) {
    archive.set_checker(checker(
        Some(sidebar),
        Some((database, ownership_root, recovery)),
    ));
}
