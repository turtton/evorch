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
//! also needs a current lane ledger observation. Either one only authorizes
//! the move once its temporary file grace ended at the checker's clock; until
//! then the scratch is retained and the archive cleanup scan hints it again.
use crate::archive_grace::ArchiveGrace;
use runtime::scratch::archive::{
    ArchiveAuthorization, ArchiveAuthorizationChecker, ArchiveService, ScratchArchiveChecker,
};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use workspace_state::{SidebarStore, ThreadId};

/// The checker over the saved shared sidebar at `sidebar` (`None`: no shared
/// sidebar, every query keeps the scratch).
#[must_use]
pub fn sidebar_checker(
    sidebar: Option<PathBuf>,
    grace: ArchiveGrace,
) -> Arc<ScratchArchiveChecker> {
    let check = checker(sidebar, None, grace);
    Arc::new(move |thread| Ok(matches!(check(thread)?, ArchiveAuthorization::Ordinary)))
}

struct CloseCheck {
    database: PathBuf,
    root: PathBuf,
    writer: storage::StorageHandle,
    recovery: Option<Arc<dyn crate::bootstrap::core_startup::CoreStartupDiagnostics>>,
}

fn checker(
    sidebar: Option<PathBuf>,
    close_check: Option<CloseCheck>,
    grace: ArchiveGrace,
) -> Arc<ArchiveAuthorizationChecker> {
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
        let now_ns = grace.now_ns();
        match document.sidebar.resolve_states().get(&id) {
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "thread is not in the shared sidebar; keeping the scratch",
            )),
            Some(state) if !state.is_resolved() => Err(io::Error::other(
                "thread family is unresolved; keeping the scratch",
            )),
            Some(state) if state.archived => Ok(if grace.family_due(state, now_ns) {
                ArchiveAuthorization::Ordinary
            } else {
                ArchiveAuthorization::Retain
            }),
            Some(_) => {
                if !document
                    .sidebar
                    .resolve_effective_states()
                    .get(&id)
                    .is_some_and(|s| s.archived)
                {
                    return Ok(ArchiveAuthorization::Retain);
                }
                let Some(check) = &close_check else {
                    return Ok(ArchiveAuthorization::Retain);
                };
                if check
                    .recovery
                    .as_ref()
                    .is_some_and(|d| d.has_pending_work())
                {
                    return Ok(ArchiveAuthorization::Retain);
                }
                let db =
                    storage::Database::open_read_only(&check.database).map_err(io::Error::other)?;
                let binding = runtime::thread_retention::check_binding(
                    &db,
                    runtime::thread_retention::BindingPaths {
                        ownership_root: &check.root,
                        sidebar_path: path,
                    },
                )
                .map_err(io::Error::other)?;
                if binding != runtime::thread_retention::BindingStatus::Bound {
                    return Ok(ArchiveAuthorization::Retain);
                }
                crate::areas::workspace::close_archive::observe_close_cleanup(
                    &document.sidebar,
                    &id,
                    &db,
                    &check.writer,
                    &grace,
                    now_ns,
                )
                .map(|close| {
                    close.map_or(ArchiveAuthorization::Retain, ArchiveAuthorization::Close)
                })
                .map_err(io::Error::other)
            }
        }
    })
}

/// Connects the host-owned archive worker to the saved shared sidebar. Call once
/// before archive hints can arrive.
pub fn install(archive: &ArchiveService, sidebar: Option<PathBuf>, grace: ArchiveGrace) {
    archive.set_checker(sidebar_checker(sidebar, grace));
}

pub(crate) fn install_close_checker(
    archive: &ArchiveService,
    sidebar: PathBuf,
    database: PathBuf,
    ownership_root: PathBuf,
    writer: storage::StorageHandle,
    recovery: Option<Arc<dyn crate::bootstrap::core_startup::CoreStartupDiagnostics>>,
    grace: ArchiveGrace,
) {
    archive.set_authorization_checker(checker(
        Some(sidebar),
        Some(CloseCheck {
            database,
            root: ownership_root,
            writer,
            recovery,
        }),
        grace,
    ));
}
