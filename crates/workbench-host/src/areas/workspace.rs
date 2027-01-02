//! Host service of the `workspace` area: the core is the writer of the shared
//! sidebar (`sidebar.json`), of project trust and of the directories a project
//! or thread may reach (ADR 0045, PR 09).
//!
//! Every mutation runs in one order: the command is validated, the lock of the
//! shared file is taken (the one desktops that still write the file take too),
//! the file is **re-read under the lock**, tombstoned threads are pruned from
//! what was read, the expected revision is compared with the entity as read,
//! the edit is applied, the file is written atomically, and only then are the
//! live runtime declarations, the event and the projection updated. A failure
//! before the durable save leaves the file as it was. Projection failures after
//! that boundary are retried without replaying the edit.
//!
//! Interim state (until PR 19a): desktops that still hold a sidebar in memory
//! merge the file with their own three-way merge, so this writer and a legacy
//! desktop coexist through the file lock only. The write of the file itself is
//! not yet a database table.
//!
//! Handlers run under the host's mutex and never wait: a held lock is answered
//! with [`WorkspaceRejection::Busy`] at once.
mod layout;
mod online_retention;
mod retention;
mod review;
#[cfg(test)]
mod review_tests;
mod title;
use super::AreaHandles;
use crate::areas::ProjectionSource;
use crate::bootstrap::BootstrapError;
use crate::queries::{Pager, revision};
use crate::send_lock::{self, SendLockBudget, SendLockSite};
use event_bus::{EventKind, LedgerEvent, RecvError};
pub(crate) use online_retention::OnlineSnapshot;
pub(crate) use review::ReviewCreation;
use runtime::AgentRuntime;
use runtime::thread_retention::{
    BindingPaths, StartupPaths, ThreadRetention, check_binding, startup_input,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use storage::thread_retention::{BlockReason, RetentionStatus, SidebarThread};
use workbench_protocol::commands::{CommandReply, CommandResult};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::{ProjectId as WireProject, ThreadId as WireThread};
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::namespaces::{WorkspaceEvent, WorkspaceReply};
use workbench_protocol::queries::PageRequest;
use workbench_protocol::views::Page;
use workbench_protocol::wire::Revision;
use workspace_state::{
    LineageKind, ProjectError, SidebarDocument, SidebarStore, StoreError, ThreadChatRole,
    ThreadError, ThreadId, ThreadRecord, TrustState,
};

type Deleted = Arc<dyn Fn(&str) -> bool + Send + Sync>;
type Tombstones = dyn Fn() -> Result<Deleted, String> + Send + Sync;
/// Sends one thread ID to the scratch archive worker. Never blocks or does IO.
pub type ScratchHint = Arc<dyn Fn(&str) + Send + Sync>;

struct Service {
    store: SidebarStore,
    runtime: Option<AgentRuntime>,
    retention: Option<RetentionSource>,
    /// Where the archive and pin state of a family is projected into the
    /// `threads` table. The sidebar is the source; the projection only follows.
    mirror: Option<storage::StorageHandle>,
    /// Directories that hold the core's own configuration and databases.
    protected: Vec<PathBuf>,
    source: Option<ProjectionSource>,
    tombstones: Box<Tombstones>,
    pager: Pager,
    changes: AtomicU64,
    /// Threads the core already registered (or found) in the sidebar, so that
    /// a follow-up message does not take the file lock again.
    registered: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// Where the title request runs; none for a service without a host.
    tasks: Option<super::AreaTasks>,
    /// Reproject all saved state at startup too: a failed mirror may have been
    /// followed by a crash, leaving no in-memory retry information.
    needs_projection: AtomicBool,
    /// Tells the scratch owner that a family was archived (hint only).
    scratch_hint: Option<ScratchHint>,
    /// How long an archive keeps its scratch and attachments.
    grace: crate::archive_grace::ArchiveGrace,
    /// Ticks after every save that may change an archive state, for idle compaction waits.
    archive_changes: Arc<tokio::sync::watch::Sender<u64>>,
}

/// What the ledger and the `threads` table already hold of a lane whose thread the sidebar
/// is about to list.
struct LaneMaterial {
    title: String,
    /// Seconds since the epoch.
    created_at: i64,
    /// The `threads` row's project, to find the sidebar project that lists the lane.
    project_id: Option<String>,
    project_root: Option<String>,
    /// The thread whose setting a lane that did not run yet copies.
    origin_thread: String,
    /// What the quick model is asked to title.
    objective: String,
    /// The title is still the one the lane was created with, so a generated one may replace it.
    title_is_generated: bool,
}

impl LaneMaterial {
    fn of(lane: &storage::lanes::LaneRecord, row: Option<&storage::threads::ThreadRow>) -> Self {
        let title = row
            .and_then(|row| row.title.as_deref())
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map_or_else(
                || runtime::thread_title::fallback_title(&lane.brief.objective),
                str::to_owned,
            );
        let created_ns = row
            .map(|row| row.created_at_ns)
            .filter(|at| *at > 0)
            .unwrap_or(lane.created_at_ns);
        // A handoff lane has a fixed title of its own, which an objective may happen to
        // match. Both sides are trimmed: the cut of the first line may end in a space.
        let title_is_generated = row.is_none_or(|row| row.escalation_source_run_id.is_none())
            && row
                .and_then(|row| row.title.as_deref())
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .is_none_or(|title| {
                    title == runtime::thread_title::fallback_title(&lane.brief.objective).trim()
                });
        Self {
            title,
            created_at: created_ns.max(0) / 1_000_000_000,
            project_id: row.and_then(|row| row.project_id.clone()),
            project_root: row.and_then(|row| row.project_root.clone()),
            origin_thread: lane.origin_thread_id.clone(),
            objective: lane.brief.objective.clone(),
            title_is_generated,
        }
    }
}

/// A conversation the core created, to be listed in the sidebar.
pub struct NewThread<'a> {
    pub project: &'a WireProject,
    pub thread: &'a WireThread,
    /// The first line of what the user said; empty keeps a placeholder title.
    pub title_hint: &'a str,
    /// The title is provisional: the quick model may replace it after the message
    /// that begins the conversation, and a rename by the user ends that.
    pub title_by_model: bool,
    /// The root directory the project directory knows, for a project that the
    /// sidebar does not list yet.
    pub project_root: Option<PathBuf>,
    pub orchestrator: bool,
    /// The run and message count a fork starts after.
    pub fork: Option<(String, u64)>,
    /// What the client asked of the thread's review setting.
    pub(crate) review: ReviewCreation,
    /// Whether the conversation already began (a root, a chat run or a saved root exists).
    /// Only read when `review` states something: a begun thread is no reservation to retry.
    pub(crate) begun: bool,
    /// The wait for the sidebar lock of a user's send; `None` is a single attempt.
    pub(crate) lock_budget: Option<&'a SendLockBudget<'a>>,
}

/// The `workspace` service, reached from `ingress/namespaces/workspace.rs` as
/// `self.areas.workspace`. Unwired (`Default`) it answers nothing.
#[derive(Default)]
pub struct WorkspaceArea {
    inner: Option<Arc<Service>>,
}

mod archive_read;
mod archived_waiting;
mod branch;
pub(crate) mod close_archive;
pub use archive_read::{SidebarArchiveLease, SidebarArchiveReader, SidebarThreadArchive};
pub(crate) use archived_waiting::RetainedBinding;
pub use archived_waiting::{
    ArchiveWaitingPublication, RetainedBindingError, repair_initial_retained_binding,
};
pub(crate) use branch::read_recorded_fork;

fn unwired() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::StorageUnavailable,
        "the workspace service is not wired in this host",
        RetryAdvice::Never,
    )
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn to_trust(trust: TrustLevel) -> TrustState {
    match trust {
        TrustLevel::Approved => TrustState::Approved,
        TrustLevel::Unapproved => TrustState::Unapproved,
    }
}

fn from_trust(trust: TrustState) -> TrustLevel {
    match trust {
        TrustState::Approved => TrustLevel::Approved,
        TrustState::Unapproved => TrustLevel::Unapproved,
    }
}

fn project_revision(project: &workspace_state::ProjectRecord) -> Revision {
    revision(&(
        &project.name,
        &project.repo_root,
        &project.trust,
        &project.allowed_directories,
    ))
}

fn thread_revision(thread: &ThreadRecord) -> Revision {
    revision(&(
        &thread.title,
        &thread.extra_read_dirs,
        &thread.model_preference,
        &thread.sandbox_review,
    ))
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn project_rejection(error: ProjectError) -> WorkspaceRejection {
    match error {
        ProjectError::UnknownProject | ProjectError::UnknownAllowedDirectory => {
            WorkspaceRejection::NotFound
        }
        ProjectError::DuplicateProject
        | ProjectError::DuplicateAllowedDirectory
        | ProjectError::EmptyName => WorkspaceRejection::Invalid {
            reason: error.to_string(),
        },
        other => WorkspaceRejection::InvalidPath {
            reason: other.to_string(),
        },
    }
}

fn thread_rejection(error: ThreadError) -> WorkspaceRejection {
    match error {
        ThreadError::UnknownThread | ThreadError::UnknownProject => WorkspaceRejection::NotFound,
        ThreadError::InvalidReadDirectory(reason) => WorkspaceRejection::InvalidPath { reason },
        other => WorkspaceRejection::Invalid {
            reason: other.to_string(),
        },
    }
}

fn store_rejection(error: StoreError) -> WorkspaceRejection {
    match error {
        StoreError::Busy => WorkspaceRejection::Busy,
        other => WorkspaceRejection::StorageFailed {
            reason: other.to_string(),
        },
    }
}

pub(crate) struct SavedArchive {
    pub family: FamilyIdentity,
    pub archived: bool,
    pub revision: Revision,
}

struct Done {
    applied: Applied,
    /// The thread whose own review setting the command saved, and its new value. The runtime takes
    /// it before the sidebar lock is released.
    review: Option<(ThreadId, Option<workspace_state::ThreadReview>)>,
    /// What a run may read or load changed: the runtime declarations are redone.
    access: bool,
}

fn check_expected(expected: Revision, actual: Revision) -> Result<(), WorkspaceRejection> {
    if expected == actual {
        Ok(())
    } else {
        Err(WorkspaceRejection::Conflict { expected, actual })
    }
}

impl WorkspaceArea {
    pub(crate) fn thread_archived(&self, thread: &str) -> Result<bool, WorkbenchError> {
        let Some(service) = &self.inner else {
            return Ok(false);
        };
        let document = service.read()?;
        Ok(document
            .sidebar
            .threads
            .iter()
            .find(|r| r.id.to_string() == thread)
            .and_then(|r| {
                document
                    .sidebar
                    .resolve_effective_states()
                    .get(&r.id)
                    .cloned()
            })
            .is_some_and(|state| state.archived))
    }

    pub(super) fn new(handles: &AreaHandles) -> Result<Self, BootstrapError> {
        let runtime = handles.runtime.clone();
        let reader = runtime.clone();
        let source = handles.source("workspace").ok();
        let service = Arc::new(Service {
            store: SidebarStore::new(handles.config_dir.join("sidebar.json")),
            runtime: Some(runtime),
            mirror: Some(handles.storage.clone()),
            retention: Some(RetentionSource {
                ownership_root: handles.ownership_root.clone(),
                sidebar_path: handles.config_dir.join("sidebar.json"),
                policy: runtime::thread_retention::policy_from_config(&handles.config.storage),
            }),
            protected: vec![canonical(&handles.config_dir)],
            source,
            tombstones: Box::new(move || {
                let set = reader
                    .with_storage_reader(|db| db.tombstones())
                    .map_err(|error| error.to_string())?
                    .unwrap_or_default();
                Ok(Arc::new(move |id: &str| set.contains_thread(id)))
            }),
            pager: Pager::default(),
            changes: AtomicU64::new(0),
            registered: Default::default(),
            tasks: Some(handles.tasks.clone()),
            needs_projection: AtomicBool::new(true),
            scratch_hint: Some({
                let archive = handles.scratch_archive.clone();
                Arc::new(move |thread: &str| archive.hint(thread))
            }),
            grace: handles.archive_grace.clone(),
            archive_changes: Arc::new(tokio::sync::watch::channel(0).0),
        });
        handles
            .runtime
            .set_thread_archive_authority(Arc::new(archive_read::HostArchive::new(
                &service,
                &handles.runtime,
            )));
        handles
            .runtime
            .set_lane_review_authority(Arc::new(review::HostLaneReview::new(&service)));
        let mut events = handles.bus.subscribe();
        // The service owns the registry this task is in: a strong handle would keep both alive
        // when a failed start-up drops them without a shutdown.
        let weak = Arc::downgrade(&service);
        handles
            .tasks
            .spawn("lane-titles", move |mut stop| async move {
                loop {
                    let event = tokio::select! {
                        () = stop.stopped() => break,
                        event = events.recv() => event,
                    };
                    match event {
                        Ok(event) => {
                            if let EventKind::Ledger(LedgerEvent::LaneCreated {
                                thread_id, ..
                            }) = &event.kind
                            {
                                let Some(service) = weak.upgrade() else {
                                    break;
                                };
                                title::title_lane(&service, thread_id.clone());
                            }
                        }
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => break,
                    }
                }
                Ok(())
            })
            .map_err(|error| BootstrapError::from(error.to_string()))?;
        Ok(Self {
            inner: Some(service),
        })
    }

    /// Reports every archived family member to `hint` once the archive is
    /// saved (the scratch owner of the production wiring, or a test probe).
    #[must_use]
    pub fn with_scratch_hint(mut self, hint: ScratchHint) -> Self {
        if let Some(service) = self.inner.as_mut().and_then(Arc::get_mut) {
            service.scratch_hint = Some(hint);
        }
        self
    }

    /// Keeps archived families' scratch and attachments for `grace`. A service
    /// made by [`Self::with_store`] removes them at once unless this is set.
    #[must_use]
    pub fn with_archive_grace(mut self, grace: crate::archive_grace::ArchiveGrace) -> Self {
        if let Some(service) = self.inner.as_mut().and_then(Arc::get_mut) {
            service.grace = grace;
        }
        self
    }

    /// A service over an explicit sidebar file, for hosts and tests that have
    /// no bootstrap. `deleted` names the tombstoned threads.
    pub fn with_store(
        store: SidebarStore,
        runtime: Option<AgentRuntime>,
        protected: Vec<PathBuf>,
        source: Option<ProjectionSource>,
        deleted: impl Fn(&str) -> bool + Send + Sync + Clone + 'static,
    ) -> Self {
        Self {
            inner: Some(Arc::new(Service {
                store,
                runtime,
                retention: None,
                mirror: None,
                protected: protected.iter().map(|p| canonical(p)).collect(),
                source,
                tombstones: Box::new(move || Ok(Arc::new(deleted.clone()))),
                pager: Pager::default(),
                changes: AtomicU64::new(0),
                registered: Default::default(),
                tasks: None,
                needs_projection: AtomicBool::new(true),
                scratch_hint: None,
                grace: crate::archive_grace::ArchiveGrace::immediate(),
                archive_changes: Arc::new(tokio::sync::watch::channel(0).0),
            })),
        }
    }

    /// Lists a conversation the core just created in the sidebar and the
    /// `threads` table, under the same lock and file as every other sidebar
    /// write. A thread that is listed already is left alone, so a follow-up
    /// message, or a desktop that listed it itself, changes nothing.
    ///
    /// # Errors
    /// The sidebar could not be locked, read or written.
    pub fn register_thread(&self, new: &NewThread<'_>) -> Result<(), WorkbenchError> {
        let _admission = self
            .inner
            .as_ref()
            .and_then(|s| s.runtime.as_ref())
            .map(|r| r.retention_workspace_admission());
        let Some(service) = self.inner.as_ref() else {
            return Ok(());
        };
        service
            .register_thread(new, None)
            .map_err(review::CreateError::into_wire)
    }

    pub(crate) fn register_setup_thread(
        &self,
        new: &NewThread<'_>,
        binding: workspace_state::SetupThreadBinding,
    ) -> Result<(), WorkbenchError> {
        self.inner
            .as_ref()
            .ok_or_else(crate::setup::unavailable)?
            .register_thread(new, Some(binding))
            .map_err(|_| crate::setup::unavailable())
    }

    pub(crate) fn retained_send_workspace(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }

    /// Resolve the wire send after duplicate checks. An explicit send saves under
    /// the shared lock, but does not update any live run or runtime binding.
    pub(crate) fn choice_for_send(
        &self,
        thread: &str,
        explicit: Option<&runtime::ModelPreference>,
        lock_budget: Option<&SendLockBudget<'_>>,
    ) -> Result<runtime::ModelPreferenceUpdate, WorkbenchError> {
        self.choose_send(thread, explicit, None, lock_budget)
    }

    pub(crate) fn choose_send(
        &self,
        thread: &str,
        explicit: Option<&runtime::ModelPreference>,
        lease: Option<&SidebarArchiveLease>,
        lock_budget: Option<&SendLockBudget<'_>>,
    ) -> Result<runtime::ModelPreferenceUpdate, WorkbenchError> {
        let Some(service) = self.inner.as_ref() else {
            return Ok(explicit.cloned().map_or(
                runtime::ModelPreferenceUpdate::RoleDefault,
                runtime::ModelPreferenceUpdate::explicit,
            ));
        };
        let deleted = service.deleted().map_err(|e| internal(&format!("{e:?}")))?;
        if deleted(thread) {
            return Err(not_found("thread was deleted"));
        }
        let owned;
        let lock = if let Some(lease) = lease {
            &lease.lock
        } else {
            owned = send_lock::acquire(&service.store, lock_budget, SendLockSite::ModelChoice)
                .map_err(|error| match error {
                    StoreError::Busy => WorkbenchError::new(
                        ErrorCode::Busy,
                        "the shared sidebar is being saved; send again",
                        RetryAdvice::SameRequest,
                    ),
                    error => internal(&error.to_string()),
                })?;
            &owned
        };
        let mut document = service
            .store
            .read(lock)
            .map_err(|e| internal(&e.to_string()))?;
        let selection = if let Some(p) = explicit {
            let selection = workspace_state::ModelPreference {
                profile: p.profile.clone(),
                model: p.model.clone(),
                speed: crate::model_attributes::speed_to_saved(p.speed),
                daybreak: crate::model_attributes::daybreak_to_saved(p.daybreak),
                reasoning_effort: p.reasoning_effort.clone(),
            };
            service
                .validate_selection(
                    &document,
                    &WireThread::new(thread).map_err(|e| internal(&e.to_string()))?,
                    Some(&selection),
                )
                .map_err(|e| {
                    WorkbenchError::new(
                        ErrorCode::InvalidRequest,
                        format!("{e:?}"),
                        RetryAdvice::Never,
                    )
                })?;
            let record = document
                .sidebar
                .threads
                .iter_mut()
                .find(|t| t.id.to_string() == thread)
                .ok_or_else(|| not_found("thread is not registered"))?;
            let changed = record.model_preference.as_ref() != Some(&selection);
            record.model_preference = Some(selection.clone());
            if changed {
                service
                    .store
                    .write(lock, &document)
                    .map_err(|e| internal(&e.to_string()))?;
                service.publish();
            }
            Some(selection)
        } else {
            document
                .sidebar
                .threads
                .iter()
                .find(|t| t.id.to_string() == thread)
                .and_then(|t| t.model_preference.clone())
        };
        service
            .validate_selection(
                &document,
                &WireThread::new(thread).map_err(|e| internal(&e.to_string()))?,
                selection.as_ref(),
            )
            .map_err(|e| {
                WorkbenchError::new(
                    ErrorCode::InvalidRequest,
                    format!("{e:?}"),
                    RetryAdvice::Never,
                )
            })?;
        Ok(
            selection.map_or(runtime::ModelPreferenceUpdate::RoleDefault, |p| {
                runtime::ModelPreferenceUpdate::explicit(runtime::ModelPreference {
                    profile: p.profile,
                    model: p.model,
                    speed: crate::model_attributes::speed_from_saved(p.speed),
                    daybreak: crate::model_attributes::daybreak_from_saved(p.daybreak),
                    reasoning_effort: p.reasoning_effort,
                })
            }),
        )
    }

    /// The projects of the sidebar: id, root directory and the name saved.
    ///
    /// # Errors
    /// The sidebar could not be read.
    pub fn project_entries(&self) -> Result<Vec<(WireProject, PathBuf, String)>, WorkbenchError> {
        let service = self.inner.as_ref().ok_or_else(unwired)?;
        let document = service.read()?;
        Ok(document
            .sidebar
            .projects
            .iter()
            .filter_map(|p| {
                Some((
                    WireProject::new(p.id.to_string()).ok()?,
                    p.repo_root.clone(),
                    p.name.clone(),
                ))
            })
            .collect())
    }

    /// Projects the archive and pin state of the family of every thread into
    /// `handle` (the `threads` table).
    #[must_use]
    pub fn with_mirror(mut self, handle: storage::StorageHandle) -> Self {
        if let Some(service) = self.inner.as_mut().and_then(Arc::get_mut) {
            service.mirror = Some(handle);
        }
        self
    }

    /// Declares trust, allowed directories and read-only directories of the
    /// saved sidebar to the runtime, as a core does at start. A saved
    /// directory that no longer exists stays declared in the sidebar and is
    /// not made a live permission (the runtime skips it).
    pub fn declare_saved(&self) -> Result<(), WorkbenchError> {
        let _admission = self
            .inner
            .as_ref()
            .and_then(|s| s.runtime.as_ref())
            .map(|r| r.retention_workspace_admission());
        let service = self.inner.as_ref().ok_or_else(unwired)?;
        let document = service.read()?;
        service.declare(&document);
        service.declare_review(&document);
        Ok(())
    }

    pub fn command(
        &self,
        command: WorkspaceCommand,
        provenance: &Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        self.command_observing_save(command, provenance, &mut None)
    }

    pub(crate) fn command_observing_save(
        &self,
        command: WorkspaceCommand,
        provenance: &Provenance,
        saved: &mut Option<SavedArchive>,
    ) -> Result<CommandReply, WorkbenchError> {
        let _admission = self
            .inner
            .as_ref()
            .and_then(|s| s.runtime.as_ref())
            .map(|r| r.retention_workspace_admission());
        let service = self.inner.as_ref().ok_or_else(unwired)?;
        let result = match service.run(&command, provenance, saved) {
            Ok(done) => {
                if done.applied.changed
                    && matches!(
                        &command,
                        WorkspaceCommand::SetFamilyArchived(_)
                            | WorkspaceCommand::SetFamilyPinned(_)
                    )
                {
                    service.refresh_sidebar_summaries();
                }
                if matches!(&command, WorkspaceCommand::RenameThread(_))
                    && done.applied.changed
                    && let Some(source) = &service.source
                    && let Err(error) = source.refresh_models()
                {
                    tracing::warn!(%error, "renamed thread projection refresh is deferred");
                }
                service.publish();
                WorkspaceResult::Applied(done.applied)
            }
            Err(rejection) => {
                // An archive may have been saved before a later step failed.
                service.notify_archive_changed();
                if saved.is_some() {
                    service.refresh_sidebar_summaries();
                }
                WorkspaceResult::Rejected(rejection)
            }
        };
        Ok(CommandReply::with_result(CommandResult::Workspace(result)))
    }

    pub fn query(
        &self,
        query: &workbench_protocol::namespaces::WorkspaceQuery,
    ) -> Result<WorkspaceReply, WorkbenchError> {
        let _admission = self
            .inner
            .as_ref()
            .and_then(|s| s.runtime.as_ref())
            .map(|r| r.retention_workspace_admission());
        use workbench_protocol::namespaces::WorkspaceQuery as Q;
        let service = self.inner.as_ref().ok_or_else(unwired)?;
        // The projects the layout is arranged over are read before the sidebar lock.
        let layout_base = matches!(query, Q::GetProjectLayout {})
            .then(|| service.layout_base())
            .flatten();
        let document = service.read()?;
        match query {
            Q::GetProjectAccess(target) => service
                .access_view(&document, &target.project)
                .map(|view| WorkspaceReply::ProjectAccess(Box::new(view))),
            Q::ListFamilies(page) => service
                .families(&document, page)
                .map(WorkspaceReply::Families),
            Q::GetRetention(page) => service
                .retention(&document, page)
                .map(WorkspaceReply::Retention),
            Q::GetThreadDetail(target) => service
                .detail(&document, &target.thread)
                .map(|detail| WorkspaceReply::ThreadDetail(Box::new(detail))),
            Q::GetNewThreadDefaults(target) => {
                Self::new_thread_defaults(&document, &target.project)
                    .map(WorkspaceReply::NewThreadDefaults)
            }
            Q::GetProjectLayout {} => {
                let base = layout_base.unwrap_or_else(|| layout::fallback_base(&document.sidebar));
                layout::view(&document.sidebar, &base)
                    .map(|view| WorkspaceReply::ProjectLayout(Box::new(view)))
            }
            Q::ListProjects(_)
            | Q::ListThreads(_)
            | Q::GetThread(_)
            | Q::ListSkills(_)
            | Q::SearchThreads(_) => Err(WorkbenchError::new(
                ErrorCode::InvalidRequest,
                "answered by the projection",
                RetryAdvice::Never,
            )),
        }
    }
}

fn internal(text: &str) -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::StorageUnavailable,
        format!("workspace: {text}"),
        RetryAdvice::SameRequest,
    )
}

fn not_found(text: &str) -> WorkbenchError {
    WorkbenchError::new(ErrorCode::NotFound, text, RetryAdvice::Never)
}

impl Service {
    /// What listing an existing lane's thread needs from the ledger, or `None` for a thread
    /// that is not a lane (or when no ledger is wired).
    fn lane_materialization(&self, thread: &str) -> Result<Option<LaneMaterial>, String> {
        let Some(runtime) = &self.runtime else {
            return Ok(None);
        };
        runtime
            .with_storage_reader(|db| {
                let Some(lane) = db.lane_by_thread(thread)? else {
                    return Ok(None);
                };
                Ok(Some(LaneMaterial::of(&lane, db.thread(thread)?.as_ref())))
            })
            .map(Option::flatten)
            .map_err(|error| format!("the lane ledger could not be read: {error}"))
    }

    /// Lists the lane threads the ledger holds and the sidebar lacks. A runtime lane
    /// (`open_lane`) creates its thread in the ledger only; without an entry here its detail
    /// is unknown and it stays out of its lead's family. Listed as `register_thread` lists an
    /// existing lane, under the sidebar project that holds its project root. A lane whose
    /// project the sidebar does not hold is left out (no project is invented); deleted
    /// threads are never listed. Nothing changes once every lane thread is listed.
    fn adopt_lane_threads(
        &self,
        sidebar: &mut workspace_state::SidebarState,
    ) -> Result<(), String> {
        let Some(mirror) = &self.mirror else {
            return Ok(());
        };
        let unlisted = mirror
            .unlisted_lane_threads(sidebar.threads.iter().map(|t| t.id.to_string()).collect())
            .map_err(|error| format!("the lane ledger could not be read: {error}"))?;
        if unlisted.is_empty() {
            return Ok(());
        }
        let deleted = (self.tombstones)()?;
        for (record, row) in unlisted {
            Self::materialize_lane(sidebar, &record, row.as_ref(), &*deleted)?;
        }
        Ok(())
    }

    fn materialize_lane(
        sidebar: &mut workspace_state::SidebarState,
        record: &storage::lanes::LaneRecord,
        row: Option<&storage::threads::ThreadRow>,
        deleted: &dyn Fn(&str) -> bool,
    ) -> Result<bool, String> {
        let thread = &record.thread_id;
        if deleted(thread) {
            return Ok(false);
        }
        let lane = LaneMaterial::of(record, row);
        let by_id = lane
            .project_id
            .as_deref()
            .filter(|id| sidebar.projects.iter().any(|p| p.id.to_string() == *id));
        let project = by_id.map(workspace_state::ProjectId::new).or_else(|| {
            let root = canonical(Path::new(lane.project_root.as_deref()?));
            sidebar
                .projects
                .iter()
                .find(|p| canonical(&p.repo_root) == root)
                .map(|p| p.id.clone())
        });
        let Some(project) = project else {
            return Ok(false);
        };
        let record_is_started = record.is_started();
        let origin_review = sidebar
            .threads
            .iter()
            .find(|t| t.id.to_string() == lane.origin_thread)
            .and_then(review::copy_of);
        let id = ThreadId::new(thread);
        let title = if lane.title.is_empty() {
            "New conversation"
        } else {
            &lane.title
        };
        sidebar
            .create_thread(id.clone(), project, title)
            .map_err(|e| e.to_string())?;
        if let Some(record) = sidebar.threads.iter_mut().find(|t| t.id == id) {
            record.title_is_placeholder = lane.title_is_generated;
            record.created_at = lane.created_at;
            record.chat_role = Some(ThreadChatRole::Orchestrator);
            // The copy is made once, with the lane's first record. A lane that already ran under
            // the global setting is not given its creator's current setting after the fact.
            if !record_is_started {
                record.sandbox_review = origin_review;
            }
        }
        Ok(true)
    }

    fn register_thread(
        &self,
        new: &NewThread<'_>,
        setup: Option<workspace_state::SetupThreadBinding>,
    ) -> Result<(), review::CreateError> {
        let id = ThreadId::new(new.thread.as_str());
        if setup.is_none()
            && !new.review.is_stated()
            && self
                .registered
                .lock()
                .unwrap()
                .contains(new.thread.as_str())
        {
            return Ok(());
        }
        let deleted = (self.tombstones)()?;
        if deleted(new.thread.as_str()) {
            return Ok(());
        }
        // The projects a layout is arranged over, read before the sidebar lock.
        let layout_base = self.layout_base();
        // Only a user's send carries a budget and retries a busy lock; every other caller, which
        // may hold the host mutex on an async worker, gets Busy at once and sends the same request
        // again, as `choose_send` does.
        let lock = send_lock::acquire(&self.store, new.lock_budget, SendLockSite::Register)
            .map_err(|error| match error {
                StoreError::Busy => review::CreateError::Busy,
                error => review::CreateError::Other(error.to_string()),
            })?;
        let mut document = self.store.read(&lock).map_err(|e| e.to_string())?;
        document.prune_threads(&*deleted);
        if let Some(existing) = document.sidebar.threads.iter().find(|t| t.id == id) {
            if setup.is_some() && existing.setup != setup {
                return Err("setup thread identity conflict".to_owned().into());
            }
            // A request that states what the new thread's setting should be is the retry of a
            // reservation only while the conversation has not begun, and only when the saved
            // record holds exactly what the request would have created. Nothing is rewritten and
            // the project's default, which another thread may have changed since, is not read again.
            if setup.is_none()
                && new.fork.is_none()
                && new.review.is_stated()
                && (new.begun || existing.sandbox_review != new.review.intended())
            {
                return Err(review::CreateError::Conflict);
            }
            self.registered
                .lock()
                .unwrap()
                .insert(new.thread.as_str().to_owned());
            return Ok(());
        }
        let project = workspace_state::ProjectId::new(new.project.as_str());
        if !document.sidebar.projects.iter().any(|p| p.id == project) {
            let root = new
                .project_root
                .as_ref()
                .ok_or_else(|| "the project is not in the sidebar".to_owned())?;
            let name = root.file_name().map_or_else(
                || "project".to_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let base = layout_base.unwrap_or_else(|| layout::fallback_base(&document.sidebar));
            document
                .sidebar
                .add_project(project.clone(), &name, root)
                .map_err(|e| e.to_string())?;
            document.sidebar.note_registered(&project, &base);
        }
        // An existing lane is listed as it already is (its stored title, creation time and
        // Orchestrator root); the message that happened to reach it first is no title.
        let lane = self.lane_materialization(new.thread.as_str())?;
        let title = match &lane {
            Some(lane) => lane.title.clone(),
            None => {
                let first = new.title_hint.lines().next().unwrap_or("").trim();
                first.chars().take(80).collect()
            }
        };
        document
            .sidebar
            .create_thread(
                id.clone(),
                project,
                if title.is_empty() {
                    "New conversation"
                } else {
                    &title
                },
            )
            .map_err(|e| e.to_string())?;
        let parent = new
            .fork
            .as_ref()
            .filter(|_| lane.is_none())
            .and_then(|(run, _)| {
                self.runtime
                    .as_ref()?
                    .with_storage_reader(|db| db.thread_of_run(run))
                    .ok()
                    .flatten()
                    .and_then(|row| row.map(|row| row.thread_id))
            });
        let project_id = workspace_state::ProjectId::new(new.project.as_str());
        let thread_source = lane
            .as_ref()
            .map(|lane| ThreadId::new(&lane.origin_thread))
            .or_else(|| parent.as_deref().map(ThreadId::new));
        let source = match (&thread_source, new.fork.is_some()) {
            (Some(origin), _) => review::ReviewSource::Thread(origin),
            (None, true) if self.runtime.is_some() => {
                return Err(
                    "the thread this fork was made from could not be found, so its setting cannot be copied"
                        .to_owned()
                        .into(),
                );
            }
            (None, true) => review::ReviewSource::Detached,
            (None, false) => review::ReviewSource::Project,
        };
        let (first_review, next_default) = if setup.is_some() {
            (None, None)
        } else {
            review::first_value(&document.sidebar, &project_id, &new.review, &source)?
        };
        let parent_preference = parent
            .as_ref()
            .and_then(|parent| {
                document
                    .sidebar
                    .threads
                    .iter()
                    .find(|t| t.id.to_string() == *parent)
            })
            .and_then(|t| t.model_preference.clone());
        let now = lane
            .as_ref()
            .map_or_else(now_seconds, |lane| lane.created_at);
        if let Some(record) = document.sidebar.threads.iter_mut().find(|t| t.id == id) {
            record.model_preference = parent_preference;
            record.sandbox_review = first_review;
            if let Some(binding) = setup {
                record.model_preference = Some(workspace_state::ModelPreference {
                    profile: binding.provider.clone(),
                    model: Some(binding.model.clone()),
                    speed: Default::default(),
                    daybreak: Default::default(),
                    reasoning_effort: None,
                });
                record.setup = Some(binding);
            }
            record.title_is_placeholder = match &lane {
                Some(lane) => lane.title_is_generated,
                None => new.title_by_model || title.is_empty(),
            };
            record.created_at = now;
            record.chat_role = Some(if lane.is_some() || new.orchestrator {
                ThreadChatRole::Orchestrator
            } else {
                ThreadChatRole::Worker
            });
            if let (Some(parent), Some((run, context_len))) = (parent, &new.fork) {
                record.parent_thread_id = Some(ThreadId::new(parent));
                record.lineage = Some(workspace_state::ThreadLineage {
                    kind: LineageKind::Fork,
                    point: Some(workspace_state::ForkPoint {
                        run_id: run.clone(),
                        context_len: *context_len,
                    }),
                });
            }
        }
        document.sidebar.refresh_derived();
        let snapshot = self.repair_membership(&mut document.sidebar)?;
        if let Some(next) = next_default
            && let Some(project) = document
                .sidebar
                .projects
                .iter_mut()
                .find(|p| p.id == project_id)
        {
            project.next_thread_sandbox_review = next;
        }
        self.store
            .write(&lock, &document)
            .map_err(|e| e.to_string())?;
        self.apply_review_live(&id, first_review);
        self.project_saved(&lock, &mut document, snapshot);
        drop(lock);
        self.registered
            .lock()
            .unwrap()
            .insert(new.thread.as_str().to_owned());
        self.publish();
        Ok(())
    }

    fn deleted(&self) -> Result<Deleted, WorkspaceRejection> {
        (self.tombstones)().map_err(|reason| WorkspaceRejection::StorageFailed { reason })
    }

    fn read(&self) -> Result<SidebarDocument, WorkbenchError> {
        self.read_with(None)
    }

    /// [`Self::read`], waiting for the lock within a user's send budget when there is one.
    fn read_with(
        &self,
        lock_budget: Option<&SendLockBudget<'_>>,
    ) -> Result<SidebarDocument, WorkbenchError> {
        let lock = send_lock::acquire(&self.store, lock_budget, SendLockSite::AttachmentWorkspace)
            .map_err(|error| match error {
                StoreError::Busy => WorkbenchError::new(
                    ErrorCode::Busy,
                    "the shared sidebar is being saved; read it again",
                    RetryAdvice::SameRequest,
                ),
                error => internal(&error.to_string()),
            })?;
        let mut document = self
            .store
            .read(&lock)
            .map_err(|e| internal(&e.to_string()))?;
        let before = document.clone();
        let deleted = (self.tombstones)().map_err(|e| internal(&e))?;
        document.prune_threads(&*deleted);
        let snapshot = self
            .repair_membership(&mut document.sidebar)
            .map_err(|e| internal(&e))?;
        let repaired = document != before;
        if repaired {
            self.store
                .write(&lock, &document)
                .map_err(|e| internal(&e.to_string()))?;
        }
        if repaired
            || self.needs_projection.load(Ordering::Relaxed)
            || snapshot.as_ref().is_some_and(|s| s.projection_pending)
        {
            self.project_saved(&lock, &mut document, snapshot);
        }
        Ok(document)
    }

    /// Applies the lane ledger to `sidebar` before a family is resolved: the
    /// membership of every lane and the revision floors of the `threads`
    /// table (the ledger is authoritative, a file written before a lane
    /// changed is repaired). A ledger that cannot be read is an error, never a
    /// guess: nothing is edited on top of an unrepaired family.
    fn repair_membership(
        &self,
        sidebar: &mut workspace_state::SidebarState,
    ) -> Result<Option<storage::sidebar_projection::SidebarProjectionSnapshot>, String> {
        let Some(mirror) = &self.mirror else {
            return Ok(None);
        };
        self.adopt_lane_threads(sidebar)?;
        let snapshot = mirror
            .sidebar_projection_snapshot(sidebar.threads.iter().map(|t| t.id.to_string()).collect())
            .map_err(|error| format!("the lane ledger could not be read: {error}"))?;
        Self::apply_membership(sidebar, &snapshot)?;
        Ok(Some(snapshot))
    }

    fn apply_lane_links(
        sidebar: &mut workspace_state::SidebarState,
        snapshot: &storage::sidebar_projection::SidebarProjectionSnapshot,
    ) -> Result<(), String> {
        let closes: BTreeMap<_, _> = snapshot
            .fence
            .closes
            .iter()
            .map(|c| (c.lane_id.as_str(), c))
            .collect();
        for lane in &snapshot.lanes {
            let mut link = lane_link(lane);
            link.close_archive = closes.get(lane.lane_id.as_str()).and_then(|c| {
                Some(workspace_state::LaneCloseArchive {
                    close_id: c.current_close_id.clone()?,
                    at_ns: c.archive_at_ns?,
                })
            });
            sidebar
                .set_lane_link(&ThreadId::new(&lane.thread_id), link)
                .map_err(|error| format!("the lane ledger could not be applied: {error}"))?;
        }
        Ok(())
    }

    fn apply_membership(
        sidebar: &mut workspace_state::SidebarState,
        snapshot: &storage::sidebar_projection::SidebarProjectionSnapshot,
    ) -> Result<(), String> {
        Self::apply_lane_links(sidebar, snapshot)?;
        // Obsolete membership states go first: an old epoch may carry much
        // higher revisions, but must not mask the reset of a new one.
        sidebar.refresh_derived();
        Self::settle_effective(sidebar, Some(snapshot))?;
        let independent: std::collections::BTreeSet<_> = sidebar
            .threads
            .iter()
            .filter(|thread| thread.effective_archive.is_some())
            .map(|thread| thread.id.clone())
            .collect();
        sidebar.raise_family_revisions(
            &|id| {
                let (archive, pin) = snapshot
                    .revision_floors
                    .get(&id.to_string())
                    .copied()
                    .unwrap_or_default();
                (if independent.contains(id) { 0 } else { archive }, pin)
            },
            false,
        );
        sidebar.refresh_derived();
        Ok(())
    }

    fn settle_effective(
        sidebar: &mut workspace_state::SidebarState,
        snapshot: Option<&storage::sidebar_projection::SidebarProjectionSnapshot>,
    ) -> Result<(), String> {
        sidebar
            .settle_effective_archive(&|id| {
                snapshot
                    .and_then(|s| s.revision_floors.get(&id.to_string()))
                    .map_or(0, |r| r.0)
            })
            .map_err(str::to_owned)
    }

    fn check_family(
        sidebar: &workspace_state::SidebarState,
        id: &ThreadId,
        expected: &FamilyIdentity,
    ) -> Result<workspace_state::lane_management::FamilyRevision, WorkspaceRejection> {
        let current = sidebar.lane_family_revision(id).map_err(|error| {
            WorkspaceRejection::FamilyChanged {
                reason: error.to_string(),
            }
        })?;
        if current.key.to_string() != expected.key.as_str()
            || current.membership_epoch != expected.membership_epoch
        {
            return Err(WorkspaceRejection::FamilyChanged {
                reason: "the family membership changed; read the families again".into(),
            });
        }
        Ok(current)
    }

    fn protected(&self, path: &Path) -> Result<(), WorkspaceRejection> {
        let path = canonical(path);
        for guard in &self.protected {
            if path.starts_with(guard) || guard.starts_with(&path) {
                return Err(WorkspaceRejection::InvalidPath {
                    reason: "the path holds or contains the core's configuration or database"
                        .into(),
                });
            }
        }
        Ok(())
    }

    fn run(
        &self,
        command: &WorkspaceCommand,
        provenance: &Provenance,
        saved: &mut Option<SavedArchive>,
    ) -> Result<Done, WorkspaceRejection> {
        if command.grants_access()
            && !workbench_protocol::namespaces::workspace::actor_may_grant(provenance.actor)
        {
            return Err(WorkspaceRejection::PermissionDenied {
                reason: "only a human actor may change trust, reachable directories or a thread's sandbox review".into(),
            });
        }
        // Attachment locks precede the save lock; deletion never holds that lock.
        // An unarchive after the archive's grace first retries any incomplete
        // archive removal; one within it keeps the files.
        let mut attachment_members = Vec::new();
        // Pinning an archived family restores it first, so it takes the same locks.
        let archive_target = match command {
            WorkspaceCommand::SetFamilyArchived(c) => Some((&c.thread, false)),
            WorkspaceCommand::SetFamilyPinned(c) if c.pinned => Some((&c.thread, true)),
            _ => None,
        };
        let attachment_guard =
            if let (Some((thread, pin)), Some(runtime)) = (archive_target, self.runtime.as_ref()) {
                let document = self.read().map_err(|e| {
                    if e.code == ErrorCode::Busy {
                        WorkspaceRejection::Busy
                    } else {
                        WorkspaceRejection::StorageFailed {
                            reason: e.to_string(),
                        }
                    }
                })?;
                let id = ThreadId::new(thread.as_str());
                if pin
                    && !document
                        .sidebar
                        .resolve_states()
                        .get(&id)
                        .is_some_and(|state| state.archived)
                {
                    None
                } else {
                    let key = document.sidebar.family_key(&id).map_err(thread_rejection)?;
                    attachment_members = document
                        .sidebar
                        .family_members(&key)
                        .into_iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>();
                    attachment_members.sort();
                    let root = runtime.attachment_root().map_err(|e| {
                        WorkspaceRejection::StorageFailed {
                            reason: e.to_string(),
                        }
                    })?;
                    let guard = runtime::attachments::AttachmentArchive::lock(
                        root,
                        attachment_members.clone(),
                    )
                    .map_err(|e| WorkspaceRejection::StorageFailed {
                        reason: format!("attachment archive is busy or unavailable; retry: {e}"),
                    })?;
                    Some(guard)
                }
            } else {
                None
            };
        let deleted = self.deleted()?;
        // The projects a layout is arranged over, read before the sidebar lock.
        let wants_base = matches!(
            command,
            WorkspaceCommand::RegisterProject(_) | WorkspaceCommand::SetProjectLayout(_)
        );
        let layout_base = wants_base.then(|| self.layout_base()).flatten();
        let lock = self.store.lock().map_err(store_rejection)?;
        let mut document = self.store.read(&lock).map_err(store_rejection)?;
        document.prune_threads(&*deleted);
        let before = document.sidebar.clone();
        let snapshot = self
            .repair_membership(&mut document.sidebar)
            .map_err(|reason| WorkspaceRejection::StorageFailed { reason })?;
        if let WorkspaceCommand::SetFamilyArchived(c) = command
            && attachment_guard.is_some()
        {
            let id = Self::family_member(&document, &c.thread, &*deleted)?;
            let current = Self::check_family(&document.sidebar, &id, &c.expected_family)?;
            check_expected(c.expected_revision, Revision(current.archive_revision))?;
            let key = current.key;
            let mut members = document
                .sidebar
                .family_members(&key)
                .into_iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>();
            members.sort();
            if members != attachment_members {
                return Err(WorkspaceRejection::FamilyChanged {
                    reason: "the attachment family changed; retry".into(),
                });
            }
        }
        if let WorkspaceCommand::SetFamilyPinned(c) = command
            && attachment_guard.is_some()
        {
            let id = Self::family_member(&document, &c.thread, &*deleted)?;
            let current = Self::check_family(&document.sidebar, &id, &c.expected_family)?;
            check_expected(c.expected_revision, Revision(current.pin_revision))?;
            let key = current.key;
            let mut members = document
                .sidebar
                .family_members(&key)
                .into_iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>();
            members.sort();
            if members != attachment_members {
                return Err(WorkspaceRejection::FamilyChanged {
                    reason: "the attachment family changed; retry".into(),
                });
            }
        }
        let restores = match command {
            WorkspaceCommand::SetFamilyArchived(c) => !c.archived,
            WorkspaceCommand::SetFamilyPinned(c) => c.pinned,
            _ => false,
        } && archive_target.is_some_and(|(thread, _)| {
            document
                .sidebar
                .resolve_states()
                .get(&ThreadId::new(thread.as_str()))
                .is_some_and(|state| state.archived)
        });
        // A restore within the grace keeps the files the archive kept; one
        // after it first retries any incomplete removal, as before the grace.
        let restore_removes = restores
            && archive_target.is_some_and(|(thread, _)| {
                document
                    .sidebar
                    .resolve_states()
                    .get(&ThreadId::new(thread.as_str()))
                    .is_some_and(|state| self.grace.family_due(state, self.grace.now_ns()))
            });
        if restore_removes && let Some(guard) = &attachment_guard {
            guard
                .remove()
                .map_err(|e| WorkspaceRejection::StorageFailed {
                    reason: e.to_string(),
                })?;
        }
        if let WorkspaceCommand::SetFamilyArchived(c) = command
            && c.archived
        {
            Self::reject_open_lanes_of_pinned_family(
                &document.sidebar,
                &ThreadId::new(c.thread.as_str()),
                snapshot.as_ref(),
            )?;
        }
        let base = if wants_base {
            layout_base.unwrap_or_else(|| layout::fallback_base(&document.sidebar))
        } else {
            Vec::new()
        };
        let done = self.apply(command, &mut document, &*deleted, &base)?;
        Self::settle_effective(&mut document.sidebar, snapshot.as_ref())
            .map_err(|reason| WorkspaceRejection::StorageFailed { reason })?;
        if document.sidebar != before {
            self.store
                .write(&lock, &document)
                .map_err(store_rejection)?;
        }
        // Still under the lock that saved it: a writer that saves after this one also reaches the
        // runtime after it.
        if let Some((thread, review)) = &done.review {
            self.apply_review_live(thread, *review);
        }
        if let WorkspaceCommand::SetFamilyArchived(c) = command {
            *saved = Some(SavedArchive {
                family: c.expected_family.clone(),
                archived: c.archived,
                revision: done.applied.revision,
            });
        } else if let WorkspaceCommand::SetFamilyPinned(c) = command
            && restores
            && let Some(state) = document
                .sidebar
                .resolve_states()
                .get(&ThreadId::new(c.thread.as_str()))
        {
            *saved = Some(SavedArchive {
                family: c.expected_family.clone(),
                archived: false,
                revision: Revision(state.archive_revision),
            });
        }
        self.project_saved(&lock, &mut document, snapshot);
        drop(lock);
        // The archive is saved and its lock released. Hint the scratch owner
        // before attachment removal, which may fail, so scratch recovery never
        // depends on it. A repeated archive request hints again. Only IDs are
        // sent; the owner's archive worker reads the sidebar and renames.
        if let WorkspaceCommand::SetFamilyArchived(c) = command
            && c.archived
            && let Some(hint) = &self.scratch_hint
            && let Ok(key) = document
                .sidebar
                .family_key(&ThreadId::new(c.thread.as_str()))
        {
            for member in document.sidebar.family_members(&key) {
                hint(&member.to_string());
            }
        }
        // The archive is saved: its attachments go now only when its grace is
        // already over (no grace, or a repeated request for an old archive).
        // Otherwise the archive cleanup scan removes them once it ended.
        if let Some(guard) = attachment_guard
            && let WorkspaceCommand::SetFamilyArchived(c) = command
            && c.archived
            && document
                .sidebar
                .resolve_states()
                .get(&ThreadId::new(c.thread.as_str()))
                .is_some_and(|state| self.grace.family_due(state, self.grace.now_ns()))
        {
            guard
                .remove()
                .map_err(|e| WorkspaceRejection::StorageFailed {
                    reason: format!("attachments were not fully removed; retry archive: {e}"),
                })?;
        }
        if done.access {
            self.declare(&document);
        }
        Ok(done)
    }

    /// A pinned family's lane that no close has ended is never archived with the
    /// family: archiving would reach it through the lead. A closed lane is archived
    /// by its close; the family may be archived once none is open. `snapshot` is the
    /// ledger read this command repaired the sidebar from; without a ledger the
    /// sidebar's own record of an archiving close is all there is.
    fn reject_open_lanes_of_pinned_family(
        sidebar: &workspace_state::SidebarState,
        id: &ThreadId,
        snapshot: Option<&storage::sidebar_projection::SidebarProjectionSnapshot>,
    ) -> Result<(), WorkspaceRejection> {
        let Ok(key) = sidebar.family_key(id) else {
            return Ok(());
        };
        if !sidebar.resolve_states().get(id).is_some_and(|s| s.pinned) {
            return Ok(());
        }
        let members = sidebar.family_members(&key);
        let open = sidebar
            .threads
            .iter()
            .filter(|thread| members.contains(&thread.id))
            .filter_map(|thread| thread.lane.as_ref().map(|lane| (thread, lane)))
            .filter(|(_, lane)| lane.managing_lead().is_some())
            .any(|(_, lane)| {
                snapshot.map_or(lane.close_archive.is_none(), |snapshot| {
                    !snapshot.fence.closes.iter().any(|close| {
                        close.lane_id == lane.lane_id && close.current_close_id.is_some()
                    })
                })
            });
        if open {
            return Err(WorkspaceRejection::Invalid {
                reason: "the pinned family has a lane that is not closed; close the lane or unpin the family first"
                    .into(),
            });
        }
        Ok(())
    }

    fn validate_selection(
        &self,
        document: &SidebarDocument,
        thread: &WireThread,
        selection: Option<&workspace_state::ModelPreference>,
    ) -> Result<(), WorkspaceRejection> {
        let Some(selection) = selection else {
            return Ok(());
        };
        let record = document
            .sidebar
            .threads
            .iter()
            .find(|t| t.id.to_string() == thread.as_str())
            .ok_or(WorkspaceRejection::NotFound)?;
        let root = document
            .sidebar
            .projects
            .iter()
            .find(|p| p.id == record.project_id)
            .map(|p| &p.repo_root)
            .ok_or(WorkspaceRejection::NotFound)?;
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| WorkspaceRejection::Invalid {
                reason: "model selection is unavailable".into(),
            })?;
        runtime
            .project_model_snapshot(root)
            .validate_model_preference(&runtime::ModelPreference {
                profile: selection.profile.clone(),
                model: selection.model.clone(),
                speed: crate::model_attributes::speed_from_saved(selection.speed),
                daybreak: crate::model_attributes::daybreak_from_saved(selection.daybreak),
                reasoning_effort: selection.reasoning_effort.clone(),
            })
            .map_err(|e| WorkspaceRejection::Invalid {
                reason: e.to_string(),
            })
    }

    fn thread_mut<'a>(
        document: &'a mut SidebarDocument,
        thread: &WireThread,
        deleted: &dyn Fn(&str) -> bool,
    ) -> Result<&'a mut ThreadRecord, WorkspaceRejection> {
        if deleted(thread.as_str()) {
            return Err(WorkspaceRejection::Tombstoned);
        }
        document
            .sidebar
            .threads
            .iter_mut()
            .find(|t| t.id.to_string() == thread.as_str())
            .ok_or(WorkspaceRejection::NotFound)
    }

    fn apply(
        &self,
        command: &WorkspaceCommand,
        document: &mut SidebarDocument,
        deleted: &dyn Fn(&str) -> bool,
        base: &layout::Base,
    ) -> Result<Done, WorkspaceRejection> {
        let applied = |revision, changed| Applied {
            revision,
            changed,
            project: None,
        };
        match command {
            WorkspaceCommand::RegisterProject(c) => {
                let path = Path::new(&c.path);
                if !path.is_absolute() {
                    return Err(WorkspaceRejection::InvalidPath {
                        reason: ProjectError::NotAbsolute.to_string(),
                    });
                }
                self.protected(path)?;
                let root = path
                    .canonicalize()
                    .map_err(|_| WorkspaceRejection::InvalidPath {
                        reason: ProjectError::NotADirectory.to_string(),
                    })?;
                let id = workspace_state::ProjectId::new(format!(
                    "project-{:016x}",
                    revision(&path_text(&root)).0
                ));
                document
                    .sidebar
                    .add_project(id.clone(), c.name.trim(), &root)
                    .map_err(project_rejection)?;
                document.sidebar.note_registered(&id, base);
                let project = document
                    .sidebar
                    .projects
                    .iter()
                    .find(|p| p.id == id)
                    .ok_or(WorkspaceRejection::NotFound)?;
                Ok(Done {
                    applied: Applied {
                        project: WireProject::new(id.to_string()).ok(),
                        ..applied(project_revision(project), true)
                    },
                    review: None,
                    access: true,
                })
            }
            WorkspaceCommand::RenameProject(c) => {
                let id = workspace_state::ProjectId::new(c.project.as_str());
                let project = Self::project(document, &id)?;
                check_expected(c.expected_revision, project_revision(project))?;
                let before = project.name.clone();
                document
                    .sidebar
                    .rename_project(&id, &c.name)
                    .map_err(project_rejection)?;
                let project = Self::project(document, &id)?;
                Ok(Done {
                    applied: applied(project_revision(project), project.name != before),
                    review: None,
                    access: false,
                })
            }
            WorkspaceCommand::SetProjectTrust(c) => {
                let id = workspace_state::ProjectId::new(c.project.as_str());
                let project = Self::project(document, &id)?;
                check_expected(c.expected_revision, project_revision(project))?;
                let changed = project.trust != to_trust(c.trust);
                document
                    .sidebar
                    .set_project_trust(&id, to_trust(c.trust))
                    .map_err(project_rejection)?;
                Ok(Done {
                    applied: applied(project_revision(Self::project(document, &id)?), changed),
                    review: None,
                    access: true,
                })
            }
            WorkspaceCommand::UpdateAllowedDirectory(c) => {
                let id = workspace_state::ProjectId::new(c.project.as_str());
                let project = Self::project(document, &id)?;
                check_expected(c.expected_revision, project_revision(project))?;
                let before = project.allowed_directories.clone();
                match &c.action {
                    AllowedDirectoryAction::Add { path, trust } => {
                        self.protected(Path::new(path))?;
                        document
                            .sidebar
                            .add_allowed_directory(&id, Path::new(path), to_trust(*trust))
                            .map_err(project_rejection)?;
                    }
                    AllowedDirectoryAction::Remove { path } => document
                        .sidebar
                        .remove_allowed_directory(&id, Path::new(path))
                        .map_err(project_rejection)?,
                }
                let project = Self::project(document, &id)?;
                Ok(Done {
                    applied: applied(
                        project_revision(project),
                        project.allowed_directories != before,
                    ),
                    review: None,
                    access: true,
                })
            }
            WorkspaceCommand::SetThreadModelChoice(c) => {
                let selection = match &c.choice {
                    workbench_protocol::commands::ModelChoice::RoleDefault => None,
                    workbench_protocol::commands::ModelChoice::Explicit(p) => {
                        Some(workspace_state::ModelPreference {
                            profile: p.profile.clone(),
                            model: p.model.clone(),
                            speed: crate::model_attributes::speed_wire_to_saved(p.speed),
                            daybreak: crate::model_attributes::daybreak_wire_to_saved(p.daybreak),
                            reasoning_effort: p.reasoning_effort.clone(),
                        })
                    }
                };
                let current = Self::thread_mut(document, &c.thread, deleted)?;
                check_expected(c.expected_revision, thread_revision(current))?;
                self.validate_selection(document, &c.thread, selection.as_ref())?;
                let thread = Self::thread_mut(document, &c.thread, deleted)?;
                check_expected(c.expected_revision, thread_revision(thread))?;
                let changed = thread.model_preference != selection;
                thread.model_preference = selection;
                Ok(Done {
                    applied: applied(thread_revision(thread), changed),
                    review: None,
                    access: false,
                })
            }
            WorkspaceCommand::RenameThread(c) => {
                let title = c.title.trim().to_owned();
                if title.is_empty() {
                    return Err(WorkspaceRejection::Invalid {
                        reason: "the title must not be empty".into(),
                    });
                }
                let thread = Self::thread_mut(document, &c.thread, deleted)?;
                check_expected(c.expected_revision, thread_revision(thread))?;
                let changed = thread.title != title;
                thread.title = title;
                thread.title_is_placeholder = false;
                Ok(Done {
                    applied: applied(thread_revision(thread), changed),
                    review: None,
                    access: false,
                })
            }
            WorkspaceCommand::SetFamilyArchived(c) => {
                let id = Self::family_member(document, &c.thread, deleted)?;
                let current = Self::check_family(&document.sidebar, &id, &c.expected_family)?;
                check_expected(c.expected_revision, Revision(current.archive_revision))?;
                Self::archive_transition(&mut document.sidebar, &id, c.archived, now_seconds())
            }
            WorkspaceCommand::SetFamilyPinned(c) => {
                let id = Self::family_member(document, &c.thread, deleted)?;
                let current = Self::check_family(&document.sidebar, &id, &c.expected_family)?;
                check_expected(c.expected_revision, Revision(current.pin_revision))?;
                let changed = document
                    .sidebar
                    .set_family_pinned(&id, c.pinned)
                    .map_err(thread_rejection)?;
                let revision = document
                    .sidebar
                    .resolve_states()
                    .get(&id)
                    .map_or(0, |s| s.pin_revision);
                Ok(Done {
                    applied: applied(Revision(revision), changed),
                    review: None,
                    access: false,
                })
            }
            WorkspaceCommand::SetThreadSandboxReview(c) => {
                let (id, project) = {
                    let thread = Self::thread_mut(document, &c.thread, deleted)?;
                    check_expected(c.expected_revision, thread_revision(thread))?;
                    (thread.id.clone(), thread.project_id.clone())
                };
                let value = c.value.map(review::value_from_wire);
                let new = value.map(review::explicit);
                let project = document
                    .sidebar
                    .projects
                    .iter_mut()
                    .find(|p| p.id == project)
                    .ok_or(WorkspaceRejection::NotFound)?;
                let project_before = project.next_thread_sandbox_review;
                project.next_thread_sandbox_review = value;
                let project_changed = project_before != value;
                let thread = Self::thread_mut(document, &c.thread, deleted)?;
                let thread_changed = thread.sandbox_review != new;
                thread.sandbox_review = new;
                Ok(Done {
                    applied: applied(thread_revision(thread), thread_changed || project_changed),
                    review: Some((id, new)),
                    access: false,
                })
            }
            WorkspaceCommand::SetProjectLayout(c) => layout::apply_set(document, c, base),
            WorkspaceCommand::SetThreadExtraReadDirs(c) => {
                let id = {
                    let thread = Self::thread_mut(document, &c.thread, deleted)?;
                    check_expected(c.expected_revision, thread_revision(thread))?;
                    thread.id.clone()
                };
                for dir in &c.dirs {
                    self.protected(Path::new(dir))?;
                }
                let before = document
                    .sidebar
                    .threads
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| t.extra_read_dirs.clone())
                    .unwrap_or_default();
                let dirs: Vec<PathBuf> = c.dirs.iter().map(PathBuf::from).collect();
                document
                    .sidebar
                    .set_thread_extra_read_dirs(&id, &dirs)
                    .map_err(thread_rejection)?;
                let thread = Self::thread_mut(document, &c.thread, deleted)?;
                Ok(Done {
                    applied: applied(thread_revision(thread), thread.extra_read_dirs != before),
                    review: None,
                    access: true,
                })
            }
        }
    }

    fn project<'a>(
        document: &'a SidebarDocument,
        id: &workspace_state::ProjectId,
    ) -> Result<&'a workspace_state::ProjectRecord, WorkspaceRejection> {
        document
            .sidebar
            .projects
            .iter()
            .find(|p| &p.id == id)
            .ok_or(WorkspaceRejection::NotFound)
    }

    fn family_member(
        document: &SidebarDocument,
        thread: &WireThread,
        deleted: &dyn Fn(&str) -> bool,
    ) -> Result<ThreadId, WorkspaceRejection> {
        if deleted(thread.as_str()) {
            return Err(WorkspaceRejection::Tombstoned);
        }
        let id = ThreadId::new(thread.as_str());
        if !document.sidebar.threads.iter().any(|t| t.id == id) {
            return Err(WorkspaceRejection::NotFound);
        }
        Ok(id)
    }

    /// Redeclares what runs may read, write or load to the live runtime. Project
    /// instructions apply to runs started afterwards (the runtime keeps the
    /// context a running run began with); whether the project is writable and
    /// the directory list reach running runs from their next command or file
    /// tool call. A saved directory that does not exist is not declared.
    fn declare(&self, document: &SidebarDocument) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        for project in &document.sidebar.projects {
            if project.id == workspace_state::ProjectId::new(crate::setup::PROJECT)
                || runtime.setup_workspace() == Some(project.repo_root.as_path())
            {
                continue;
            }
            runtime.set_project_trust(
                project.repo_root.clone(),
                match project.trust {
                    TrustState::Approved => runtime::ProjectTrust::Approved,
                    TrustState::Unapproved => runtime::ProjectTrust::Unapproved,
                },
            );
            let approved: Vec<PathBuf> = project
                .allowed_directories
                .iter()
                .filter(|d| d.trust == TrustState::Approved && d.path.is_absolute())
                .map(|d| d.path.clone())
                .collect();
            runtime.set_project_allowed_directories(project.repo_root.clone(), approved);
        }
        for thread in &document.sidebar.threads {
            let root = document
                .sidebar
                .projects
                .iter()
                .find(|p| p.id == thread.project_id)
                .map(|p| canonical(&p.repo_root));
            let dirs: Vec<PathBuf> = thread
                .extra_read_dirs
                .iter()
                .filter(|d| {
                    self.protected(d).is_ok() && !root.as_ref().is_some_and(|r| d.starts_with(r))
                })
                .cloned()
                .collect();
            runtime.set_thread_read_only_directories(&thread.id.to_string(), dirs);
        }
    }

    fn notify_archive_changed(&self) {
        self.archive_changes.send_modify(|tick| *tick += 1);
    }

    fn refresh_sidebar_summaries(&self) {
        if let Some(source) = &self.source {
            source.sidebar_summaries_changed();
        }
    }

    fn publish(&self) {
        self.notify_archive_changed();
        let Some(source) = &self.source else {
            return;
        };
        let revision = Revision(self.changes.fetch_add(1, Ordering::Relaxed) + 1);
        if let Err(error) = source.publish(UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision,
        })) {
            tracing::warn!(?error.code, "workspace change event was not published");
        }
    }

    fn access_view(
        &self,
        document: &SidebarDocument,
        project: &WireProject,
    ) -> Result<ProjectAccessView, WorkbenchError> {
        let id = workspace_state::ProjectId::new(project.as_str());
        let record = Self::project(document, &id).map_err(|_| not_found("unknown project"))?;
        Ok(ProjectAccessView {
            project: project.clone(),
            name: record.name.clone(),
            root: path_text(&record.repo_root),
            trust: from_trust(record.trust),
            allowed_directories: record
                .allowed_directories
                .iter()
                .map(|d| AllowedDirectoryView {
                    path: path_text(&d.path),
                    trust: from_trust(d.trust),
                    live: d.trust == TrustState::Approved && d.path.is_dir(),
                })
                .collect(),
            revision: project_revision(record),
        })
    }

    fn families(
        &self,
        document: &SidebarDocument,
        page: &PageRequest,
    ) -> Result<Page<FamilyView>, WorkbenchError> {
        let states = document.sidebar.resolve_states();
        let mut families: BTreeMap<String, FamilyView> = BTreeMap::new();
        for thread in &document.sidebar.threads {
            let Some(state) = states.get(&thread.id) else {
                continue;
            };
            let Ok(key) = &state.family else {
                continue;
            };
            let entry = families
                .entry(key.to_string())
                .or_insert_with(|| FamilyView {
                    key: WireThread::new(key.to_string()).expect("a stored thread id is valid"),
                    membership_epoch: document
                        .sidebar
                        .lane_family_revision(&thread.id)
                        .map_or(0, |revision| revision.membership_epoch),
                    members: 0,
                    archived: state.archived,
                    archived_at: state.archived_at,
                    archive_revision: Revision(state.archive_revision),
                    pinned: state.pinned,
                    pin_revision: Revision(state.pin_revision),
                });
            entry.members += 1;
        }
        let items: Vec<FamilyView> = families.into_values().collect();
        self.pager
            .page("workspace/list_families", &items, page, revision(&items))
    }

    fn detail(
        &self,
        document: &SidebarDocument,
        thread: &WireThread,
    ) -> Result<ThreadDetail, WorkbenchError> {
        let id = ThreadId::new(thread.as_str());
        let record = document
            .sidebar
            .threads
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| not_found("unknown thread"))?;
        let states = document.sidebar.resolve_effective_states();
        let state = states.get(&id);
        let wire_thread = |id: &ThreadId| WireThread::new(id.to_string()).ok();
        Ok(ThreadDetail {
            thread: thread.clone(),
            project: WireProject::new(record.project_id.to_string())
                .map_err(|_| internal("invalid stored project id"))?,
            title: record.title.clone(),
            family: state
                .and_then(|s| s.family.as_ref().ok())
                .and_then(wire_thread),
            parent_thread: record.parent_thread_id.as_ref().and_then(wire_thread),
            lineage: thread_lineage(record),
            root_run: record
                .root_run_id
                .as_deref()
                .and_then(|r| workbench_protocol::ids::RunId::new(r).ok()),
            active_root: record.active_root.as_deref().map(path_text),
            model_choice: record.model_preference.as_ref().map_or(
                workbench_protocol::commands::ModelChoice::RoleDefault,
                |p| {
                    workbench_protocol::commands::ModelChoice::Explicit(
                        workbench_protocol::commands::ModelPreference {
                            profile: p.profile.clone(),
                            model: p.model.clone(),
                            speed: crate::model_attributes::speed_saved_to_wire(p.speed),
                            daybreak: crate::model_attributes::daybreak_saved_to_wire(p.daybreak),
                            reasoning_effort: p.reasoning_effort.clone(),
                        },
                    )
                },
            ),
            chat_role: record.chat_role.map(|role| match role {
                ThreadChatRole::Worker => "worker".to_owned(),
                ThreadChatRole::Orchestrator => "orchestrator".to_owned(),
            }),
            extra_read_dirs: record
                .extra_read_dirs
                .iter()
                .map(|d| AllowedDirectoryView {
                    path: path_text(d),
                    trust: TrustLevel::Approved,
                    live: d.is_dir() && self.protected(d).is_ok(),
                })
                .collect(),
            archived: state.is_some_and(|s| s.archived),
            pinned: state.is_some_and(|s| s.pinned),
            sandbox_review: record.sandbox_review.map(review::review_to_wire),
            revision: thread_revision(record),
        })
    }
}

fn thread_lineage(record: &workspace_state::ThreadRecord) -> Option<LineageType> {
    if record.escalation_source_run_id.is_some() {
        Some(LineageType::Escalation)
    } else {
        record.lineage.as_ref().map(|l| match l.kind {
            LineageKind::Fork => LineageType::Fork,
            LineageKind::Rewind => LineageType::Rewind,
        })
    }
}

fn lane_link(record: &storage::lanes::LaneRecord) -> workspace_state::LaneLink {
    use event_bus::lane::LanePolicy as Ledger;
    workspace_state::LaneLink {
        lane_id: record.lane_id.clone(),
        origin_thread_id: ThreadId::new(record.origin_thread_id.clone()),
        lead_thread_id: record.lead_thread_id.clone().map(ThreadId::new),
        policy: match record.policy {
            Ledger::Attached => workspace_state::LanePolicy::Attached,
            Ledger::Summary => workspace_state::LanePolicy::Summary,
            Ledger::Detached => workspace_state::LanePolicy::Detached,
        },
        management_revision: record.management_revision,
        detached_since_management_revision: record.detached_since_management_revision,
        close_archive: None,
    }
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// What the retention view reads besides the sidebar: where the database and
/// the sidebar are paired, and how long an archived thread is kept.
#[derive(Debug, Clone)]
pub struct RetentionSource {
    pub ownership_root: PathBuf,
    pub sidebar_path: PathBuf,
    pub policy: storage::thread_retention::ThreadRetentionPolicy,
}

/// The sidebar's threads as the retention phase reads them, with the archive
/// and pin state their family resolves to. A thread whose family cannot be
/// found is told as not archived: nothing is guessed about it.
pub fn sidebar_threads(sidebar: &workspace_state::SidebarState) -> Vec<SidebarThread> {
    let states = sidebar.resolve_effective_states();
    sidebar
        .threads
        .iter()
        .map(|thread| {
            let state = states.get(&thread.id).filter(|state| state.is_resolved());
            SidebarThread {
                thread_id: thread.id.to_string(),
                archived: state.is_some_and(|state| state.archived),
                archived_at_s: state.and_then(|state| state.archived_at),
                pinned: state.is_some_and(|state| state.pinned),
                updated_at_s: thread.last_activity(),
                created_at_s: thread.created_at,
                archive_revision: state.map(|state| state.archive_revision),
                pin_revision: state.map(|state| state.pin_revision),
            }
        })
        .collect()
}

const RECOVERY_CLAIM_PENDING: &str = "recovery claim pending";

fn retention_block(block: BlockReason) -> RetentionBlock {
    match block {
        BlockReason::Pinned => RetentionBlock::Pinned,
        BlockReason::EvalSample => RetentionBlock::EvalSample,
        BlockReason::UndeliveredReminder => RetentionBlock::SafetyHold {
            reason: "UndeliveredReminder".into(),
        },
        BlockReason::FamilyMemberNotDue(thread) => RetentionBlock::FamilyMemberNotDue { thread },
        BlockReason::FamilyMemberBlocked(thread) => RetentionBlock::FamilyMemberBlocked { thread },
        BlockReason::FamilyUnresolved(thread) => RetentionBlock::FamilyUnresolved { thread },
        BlockReason::SafetyHold(reason)
            if reason == runtime::thread_retention::BINDING_MISMATCH_BLOCK =>
        {
            RetentionBlock::BindingMismatch
        }
        BlockReason::SafetyHold(reason) if reason == RECOVERY_CLAIM_PENDING => {
            RetentionBlock::Recovery { reason }
        }
        BlockReason::SafetyHold(reason) => RetentionBlock::SafetyHold { reason },
        BlockReason::Exploring => RetentionBlock::Exploring,
        BlockReason::OverBudget => RetentionBlock::OverBudget,
    }
}

fn retention_state(status: RetentionStatus) -> RetentionState {
    match status {
        RetentionStatus::NotArchived => RetentionState::NotArchived,
        RetentionStatus::Disabled => RetentionState::Disabled,
        RetentionStatus::DueIn { days } => RetentionState::DueIn { days },
        RetentionStatus::DueNextStartup => RetentionState::DueNextStartup,
        RetentionStatus::Blocked(block) => RetentionState::Blocked {
            block: retention_block(block),
        },
    }
}

/// The retention status of every thread of `document`, computed the way the
/// start-up phase will decide (a read only computation: nothing is confirmed
/// or deleted here). The deciding is not tied to any client: a client that is
/// closed, or none at all, changes nothing about it.
///
/// Recovery is taken into account by the storage side: a family whose run is a
/// member of a recovery component is never split from that component; a prepared
/// recovery claim blocks confirmation of the component.
///
/// # Errors
/// A message when the database, the ownership registry or the binding cannot
/// be read.
pub fn retention_entries(
    database: &storage::Database,
    document: &SidebarDocument,
    source: &RetentionSource,
    now_ns: i64,
) -> Result<Vec<RetentionEntry>, String> {
    let error = |error: &dyn std::fmt::Display| error.to_string();
    let paths = StartupPaths {
        // The input is built from the sidebar and ownership paths only; the
        // database is the handle already open.
        db_path: PathBuf::new(),
        ownership_root: source.ownership_root.clone(),
        sidebar_path: source.sidebar_path.clone(),
        artifacts_dir: None,
    };
    let input =
        startup_input(&paths, sidebar_threads(&document.sidebar), now_ns).map_err(|e| error(&e))?;
    let binding = check_binding(
        database,
        BindingPaths {
            ownership_root: &source.ownership_root,
            sidebar_path: &source.sidebar_path,
        },
    )
    .map_err(|e| error(&e))?;
    let statuses = ThreadRetention::schedule(database, &input, &source.policy, &binding)
        .map_err(|e| error(&e))?;
    let mut entries = Vec::new();
    for (thread, status) in statuses {
        if let Ok(thread) = WireThread::new(thread) {
            entries.push(RetentionEntry {
                thread,
                state: retention_state(status),
            });
        }
    }
    entries.sort_by(|a, b| a.thread.as_str().cmp(b.thread.as_str()));
    Ok(entries)
}

fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

impl Service {
    fn retention(
        &self,
        document: &SidebarDocument,
        page: &PageRequest,
    ) -> Result<Page<RetentionEntry>, WorkbenchError> {
        let (Some(source), Some(runtime)) = (&self.retention, &self.runtime) else {
            return Err(unwired());
        };
        let entries = runtime
            .with_storage_reader(|database| {
                Ok(retention_entries(database, document, source, now_nanos()))
            })
            .map_err(|e| internal(&e.to_string()))?
            .ok_or_else(|| internal("the database is not open"))?
            .map_err(|e| internal(&e))?;
        self.pager.page(
            "workspace/get_retention",
            &entries,
            page,
            revision(&entries),
        )
    }
}

impl Service {
    /// Mirror and ACK only membership durably saved under this file lock.
    /// A stale fence is never ACKed: repair/save again without replaying the edit.
    fn project_saved(
        &self,
        lock: &workspace_state::SidebarLock,
        document: &mut SidebarDocument,
        mut snapshot: Option<storage::sidebar_projection::SidebarProjectionSnapshot>,
    ) {
        let Some(mirror) = &self.mirror else {
            return;
        };
        self.needs_projection.store(true, Ordering::Relaxed);
        // Management need not take the sidebar lock. Bound contention here; a
        // still-pending projection is retried by the next read or by startup.
        for _ in 0..3 {
            let Some(current) = snapshot.take() else {
                return;
            };
            let states = document.sidebar.resolve_states();
            let can_ack = current.lanes.iter().all(|lane| {
                states
                    .get(&ThreadId::new(&lane.thread_id))
                    .is_some_and(|s| s.is_resolved())
            });
            match mirror.project_sidebar_threads(Self::upserts(document), current.fence, can_ack) {
                Ok(_) => {
                    self.needs_projection.store(!can_ack, Ordering::Relaxed);
                    return;
                }
                Err(storage::StorageError::LaneManagement(
                    storage::lane_management::LaneManagementError::StaleManagementRevision,
                )) => {
                    let before = document.clone();
                    snapshot = match self.repair_membership(&mut document.sidebar) {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            tracing::warn!(%error, "sidebar membership repair is deferred");
                            return;
                        }
                    };
                    if document != &before
                        && let Err(error) = self.store.write(lock, document)
                    {
                        tracing::warn!(%error, "sidebar membership save is deferred; not ACKed");
                        return;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "saved sidebar projection is deferred; not ACKed");
                    return;
                }
            }
        }
    }

    fn upserts(document: &SidebarDocument) -> Vec<storage::threads::ThreadUpsert> {
        Self::upserts_matching(document, |_| true)
    }

    fn upserts_matching(
        document: &SidebarDocument,
        include: impl Fn(&ThreadId) -> bool,
    ) -> Vec<storage::threads::ThreadUpsert> {
        let states = document.sidebar.resolve_effective_states();
        let mut project_roots: BTreeMap<_, Option<String>> = BTreeMap::new();
        document
            .sidebar
            .threads
            .iter()
            .filter(|thread| include(&thread.id))
            .filter_map(|t| {
                let state = states.get(&t.id).filter(|s| s.is_resolved())?;
                let root = project_roots
                    .entry(t.project_id.clone())
                    .or_insert_with(|| {
                        document
                            .sidebar
                            .projects
                            .iter()
                            .find(|p| p.id == t.project_id)
                            .and_then(|p| p.repo_root.canonicalize().ok())
                            .map(|p| path_text(&p))
                    })
                    .clone();
                let origin = branch::fork_origin(t);
                Some(storage::threads::ThreadUpsert {
                    thread_id: t.id.to_string(),
                    project_id: Some(t.project_id.to_string()),
                    project_root: root,
                    title: Some(t.title.clone()),
                    parent_thread_id: origin.as_ref().map(|o| o.parent_thread.to_string()),
                    lineage_kind: origin
                        .as_ref()
                        .map(|_| storage::threads::ThreadLineageKind::Fork),
                    fork_point_run_id: origin.as_ref().map(|o| o.point.source_run_id.to_string()),
                    fork_point_context_len: origin.as_ref().map(|o| o.point.context_len.get()),
                    archived: Some(state.archived),
                    archived_at_ns: match &t.effective_archive {
                        Some(archive) if archive.archived == state.archived => archive.at_ns,
                        _ => state.archived_at.map(|at| at.saturating_mul(1_000_000_000)),
                    },
                    pinned: Some(state.pinned),
                    archive_revision: state.archive_revision,
                    pin_revision: state.pin_revision,
                    created_at_ns: t.created_at.saturating_mul(1_000_000_000),
                    updated_at_ns: t.last_activity().saturating_mul(1_000_000_000),
                    ..storage::threads::ThreadUpsert::default()
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    #[test]
    fn a_stale_global_fence_is_repaired_and_retried_under_the_file_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("host.db");
        let storage = storage::Storage::open(storage::StorageConfig {
            db_path: path.clone(),
            ..Default::default()
        })
        .unwrap();
        let store = SidebarStore::new(temp.path().join("sidebar.json"));
        let mut document = SidebarDocument::default();
        document
            .sidebar
            .add_project(workspace_state::ProjectId::new("p"), "p", temp.path())
            .unwrap();
        document.sidebar.threads.push(ThreadRecord::new(
            ThreadId::new("t"),
            workspace_state::ProjectId::new("p"),
            "t",
        ));
        document.sidebar.refresh_derived();
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
        let area = WorkspaceArea::with_store(store, None, vec![], None, |_| false)
            .with_mirror(storage.handle());
        let service = area.inner.as_ref().unwrap();
        let snapshot = service.repair_membership(&mut document.sidebar).unwrap();
        // Deterministically interleave a management topology commit after the
        // snapshot, just as a change to a lane outside this sidebar would do.
        rusqlite::Connection::open(path).unwrap().execute(
            "UPDATE lane_state SET family_topology_revision=family_topology_revision+1 WHERE id=1", [],
        ).unwrap();
        service.project_saved(&lock, &mut document, snapshot);
        assert!(
            !service.needs_projection.load(Ordering::Relaxed),
            "CAS rejection must be repaired and retried, not ACKed or forgotten"
        );
        let count: i64 = rusqlite::Connection::open(temp.path().join("host.db"))
            .unwrap()
            .query_row(
                "SELECT count(*) FROM threads WHERE thread_id='t'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(service.store.read(&lock).unwrap(), document);
        drop(lock);
        storage.close();
    }
}

#[cfg(test)]
mod lane_title_tests {
    use super::*;

    fn lane(objective: &str) -> storage::lanes::LaneRecord {
        serde_json::from_value(serde_json::json!({
            "lane_id": "lane", "thread_id": "lane-thread", "origin_thread_id": "lead",
            "origin_run_id": "run", "creation_key": "key", "scope": "lane",
            "lead_thread_id": "lead", "policy": "attached", "management_revision": 1,
            "detached_since_management_revision": null,
            "brief": {
                "objective": objective, "inputs": [], "deliverables": [],
                "acceptance_criteria": [], "constraints": [], "report_policy": "attached"
            },
            "brief_revision": 1, "start_seed": "{}", "start_blocked_reason": null,
            "root_run_id": null, "generation": 0, "latest_report_seq": 0,
            "created_at_ns": 0, "updated_at_ns": 0, "last_activity_at_ns": 0
        }))
        .unwrap()
    }

    fn row(title: &str, escalation_source_run_id: Option<&str>) -> storage::threads::ThreadRow {
        storage::threads::ThreadRow {
            thread_id: "lane-thread".into(),
            project_id: None,
            project_root: None,
            title: Some(title.into()),
            root_run_id: None,
            chat_role: None,
            parent_thread_id: None,
            lineage_kind: None,
            fork_point_run_id: None,
            fork_point_context_len: None,
            escalation_source_run_id: escalation_source_run_id.map(str::to_owned),
            archived: false,
            superseded: false,
            archived_at_ns: None,
            pinned: false,
            archive_revision: None,
            pin_revision: None,
            created_at_ns: 0,
            updated_at_ns: 0,
            source: storage::threads::ThreadSource::Runtime,
        }
    }

    fn generated(objective: &str, row: Option<&storage::threads::ThreadRow>) -> bool {
        LaneMaterial::of(&lane(objective), row).title_is_generated
    }

    // Given: a lane whose thread has no title, its creation title, or another one
    // When: its title is judged
    // Then: only another title is not the one the lane was created with
    #[test]
    fn only_the_creation_title_may_be_replaced() {
        let objective = "Plan the release\nwith details";

        assert!(generated(objective, None));
        assert!(generated(objective, Some(&row("  ", None))));
        assert!(generated(objective, Some(&row("Plan the release", None))));
        assert!(!generated(objective, Some(&row("My own name", None))));
    }

    // Given: an objective whose first line is cut right after a space
    // When: the creation title is judged, as stored or trimmed
    // Then: both are recognized
    #[test]
    fn a_creation_title_cut_at_a_space_may_be_replaced() {
        let objective = format!("{} and more", "x".repeat(99));
        let title = runtime::thread_title::fallback_title(&objective);
        assert!(title.ends_with(' '));

        assert!(generated(&objective, Some(&row(&title, None))));
        assert!(generated(&objective, Some(&row(title.trim(), None))));
    }

    // Given: a handoff lane whose objective happens to read like its fixed title
    // When: its title is judged
    // Then: it is kept
    #[test]
    fn a_handoff_lane_keeps_its_fixed_title() {
        let title = "Handoff · Orchestrator";

        assert!(!generated(title, Some(&row(title, Some("run-1")))));
    }
}
