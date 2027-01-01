//! The entry points of the host: [`CommandHost`].
//!
//! Desktop, web and CLI clients all reach the runtime through here, by one of two
//! doors that share everything after the translation:
//!
//! - [`CommandHost::handle_command`] takes a `workbench_protocol::commands::Command`
//!   and the [`Provenance`] its transport derived;
//! - [`CommandHost::submit_local`] takes the host's own [`HostCommand`] from an
//!   in-process client (the desktop adapter).
//!
//! Both use host admission, then the submission ledger (a chat whose
//! submission id was seen is applied once), then the [`CommandService`]. The
//! service's execution entry points are crate-private, so this type is the only
//! way to run a command and none of the steps can be skipped.

#[cfg(test)]
mod attachment_race;
#[cfg(test)]
mod begins_conversation;
#[cfg(test)]
mod command_refresh_tests;
pub(crate) mod namespaces;
mod retained;
#[cfg(test)]
mod send_lock_tests;
pub use retained::DeferredCommand;
use retained::{DeferredWork, persist_submission};
mod restart;
mod setup;
mod setup_diagnostics;
use workbench_authority::IngressContext;

use crate::areas::workspace::ReviewCreation;
use workbench_protocol::commands::{
    Command, CommandDisposition, CommandReply, ComposerRole as WireRole, Delegation,
    ModelPreference, ReferenceKind as WireReferenceKind, SendChat, SubmitGoal, WithdrawFollowUp,
};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::{ErrorCode, ErrorDetails, RetryAdvice, WorkbenchError};
use workbench_protocol::ids::{ProjectId, RequestId, SessionId, SubmissionId};
use workbench_protocol::namespaces::workspace::{NewThreadReview, actor_may_grant};
use workbench_protocol::namespaces::{QuestionsCommand, browser::BrowserCommand};
use workbench_protocol::queries::{CommandReceipt, Query, QueryReply};

use crate::commands::{
    ChatInput, CommandService, ComposerRole, GoalInput, HostCommand, HostEvent, NoticeOutcome,
    PacketReference, ReferenceKind, RejectKind, ReservedFork,
};
use crate::projects::{ProjectDirectory, StaticProjects};
use crate::receipts::fingerprint::chat_fingerprint;
use crate::receipts::{Receipts, SubmissionRecord};
use crate::send_lock::SendLockBudget;

/// The command service together with what the host remembers about commands.
pub struct CommandHost {
    service: CommandService,
    admin: Option<std::sync::Arc<crate::admin::AdminService>>,
    attachments: Option<crate::attachments::AttachmentService>,
    pub(crate) lane_sidebar_path: Option<std::path::PathBuf>,
    /// How long a family archive keeps its attachments at startup cleanup.
    pub(crate) archive_grace: crate::archive_grace::ArchiveGrace,
    receipts: Receipts,
    projects: Box<dyn ProjectDirectory>,
    projection: std::sync::Arc<crate::projection::Projection>,
    /// The services behind the namespaces that later PRs fill in; see [`crate::areas`].
    pub(crate) areas: crate::areas::Areas,
    status: std::sync::Arc<HostStatusProbe>,
    setup_diagnostics: setup_diagnostics::SetupDiagnostics,
    /// Whether this core serves federation peers (`[federation] accept_peers`).
    pub(crate) federation: bool,
    /// How a user's send waits for a held sidebar lock (see [`crate::send_lock`]).
    send_lock_wait: std::sync::Arc<dyn crate::send_lock::SendLockWait>,
    /// Always `None` outside tests; see [`crate::refs`].
    pub(crate) ref_hook: crate::refs::RefHook,
}

/// What the handshake reports about the host, read without taking the host lock.
pub struct HostStatusProbe {
    admin: std::sync::Mutex<std::sync::Weak<crate::admin::AdminService>>,
    renderer: std::sync::Mutex<std::sync::Weak<crate::areas::browser::service::RendererService>>,
    restart_gate: crate::bootstrap::restart::HostRestartGate,
}
impl HostStatusProbe {
    pub fn management_enabled(&self) -> bool {
        self.admin
            .lock()
            .unwrap()
            .upgrade()
            .is_some_and(|admin| admin.management_enabled())
    }
    pub fn renderer_reconnect_grace(&self) -> crate::areas::browser::RendererReconnectGrace {
        let renderer = self.renderer.lock().unwrap().upgrade();
        renderer
            .map(|service| service.reconnect_grace())
            .unwrap_or_default()
    }
    pub fn running_invocations(&self) -> usize {
        self.restart_gate.running_invocations()
    }
}

/// What the host knows about a submission id.
enum Seen {
    New,
    /// Only the runtime's input receipt exists: the words, not the identity.
    Unverifiable,
    /// The conversation it went to was deleted.
    Deleted,
    Known {
        fingerprint: String,
        run_id: Option<String>,
        sent_by: Option<Provenance>,
    },
}

/// The message that may begin a conversation, to be titled once it is accepted.
struct TitleStart<'a> {
    thread: &'a str,
    text: &'a str,
    root: &'a std::path::Path,
}

/// What running a command came to.
enum Executed {
    /// A chat whose submission id was accepted before, with the same content. It
    /// was not applied again.
    Duplicate {
        thread_id: String,
        run_id: Option<String>,
    },
    Events(Vec<HostEvent>),
}

struct WireChat<'a> {
    reserved_fork: Option<ReservedFork>,
    /// The wait for the sidebar lock that the model choice and the attachment checks share with
    /// the registration of the thread.
    lock_budget: Option<&'a SendLockBudget<'a>>,
}

impl CommandHost {
    /// Startup reconciliation is also safe beside another live core: upload fds and
    /// per-thread archive locks are shared across processes.
    pub fn reconcile_attachments(&mut self) -> Result<(), WorkbenchError> {
        self.reconcile_attachments_after_snapshot(|| {})
    }

    fn reconcile_attachments_after_snapshot(
        &mut self,
        after_snapshot: impl FnOnce(),
    ) -> Result<(), WorkbenchError> {
        let root =
            self.service.runtime().attachment_root().map_err(|_| {
                reject_error(RejectKind::Unavailable, "attachment root unavailable")
            })?;
        if !root
            .path()
            .try_exists()
            .map_err(|_| reject_error(RejectKind::Unavailable, "attachment root unavailable"))?
        {
            return Ok(());
        }
        let removed = self.attachment_cleanup_candidates()?;
        after_snapshot();
        let guard = runtime::attachments::AttachmentArchive::lock(root.clone(), removed.clone())
            .map_err(|_| {
                reject_error(
                    RejectKind::Unavailable,
                    "attachment archive cleanup is busy; retry",
                )
            })?;
        // Another core can restore a thread and publish new attachments after the
        // first snapshot. Only the state read under the attachment locks may
        // authorize deletion. Archive/unarchive and send use these same locks.
        let current = self.attachment_cleanup_candidates()?;
        for thread in removed.iter().filter(|thread| current.contains(thread)) {
            root.remove_thread(thread).map_err(|_| {
                reject_error(
                    RejectKind::Unavailable,
                    "attachment archive cleanup incomplete; retry",
                )
            })?;
        }
        drop(guard);
        self.attachment_service()?.recover_dead_uploads()
    }

    fn attachment_cleanup_candidates(&self) -> Result<Vec<String>, WorkbenchError> {
        let mut removed = self
            .service
            .runtime()
            .with_storage_reader(|db| Ok(db.tombstones()?.threads.into_iter().collect::<Vec<_>>()))
            .map_err(|_| {
                reject_error(RejectKind::Unavailable, "cannot read attachment tombstones")
            })?
            .unwrap_or_default();
        if let Some(path) = &self.lane_sidebar_path {
            let store = workspace_state::SidebarStore::new(path.clone());
            let lock = store
                .lock()
                .map_err(|_| reject_error(RejectKind::Unavailable, "attachment sidebar is busy"))?;
            let document = store.read(&lock).map_err(|_| {
                reject_error(RejectKind::Unavailable, "attachment sidebar unavailable")
            })?;
            // Close-only cleanup needs the recovery-aware retention owner and
            // its run/shell usage gate, neither of which is ready at startup.
            // A family archive still in its grace keeps its attachments; the
            // activated cleanup scan removes them once the grace ended.
            let now_ns = self.archive_grace.now_ns();
            removed.extend(
                document
                    .sidebar
                    .resolve_states()
                    .into_iter()
                    .filter(|(_, state)| self.archive_grace.family_due(state, now_ns))
                    .map(|(id, _)| id.to_string()),
            );
        }
        Ok(removed)
    }

    pub fn attachment_writer(
        &self,
        project_root: &std::path::Path,
        thread: &str,
    ) -> Result<crate::attachments::AttachmentWriter, WorkbenchError> {
        let project = self
            .projects
            .entries()
            .into_iter()
            .find(|(_, path)| path == project_root)
            .map(|(id, _)| id)
            .unwrap_or_else(|| {
                workbench_protocol::ids::ProjectId::new(format!(
                    "native-{:x}",
                    <sha2::Sha256 as sha2::Digest>::digest(
                        project_root.as_os_str().as_encoded_bytes()
                    )
                ))
                .expect("digest id")
            });
        Ok(crate::attachments::AttachmentWriter {
            root: self.service.runtime().attachment_root().map_err(|_| {
                reject_error(RejectKind::Unavailable, "attachment root unavailable")
            })?,
            project,
            thread: workbench_protocol::ids::ThreadId::new(thread.to_owned())
                .map_err(|_| reject_error(RejectKind::Invalid, "invalid attachment thread"))?,
            authorizer: crate::attachments::AttachmentAuthorizer {
                runtime: self.service.runtime().clone(),
                sidebar: self.lane_sidebar_path.clone(),
            },
        })
    }

    pub(crate) fn attachment_service(
        &mut self,
    ) -> Result<&mut crate::attachments::AttachmentService, WorkbenchError> {
        if self.attachments.is_none() {
            let root = self.service.runtime().attachment_root().map_err(|_| {
                reject_error(RejectKind::Unavailable, "attachment root unavailable")
            })?;
            self.attachments = Some(crate::attachments::AttachmentService::new(root));
        }
        Ok(self.attachments.as_mut().expect("initialized"))
    }

    pub(crate) fn with_attachment_service<T>(
        &mut self,
        action: impl FnOnce(
            &mut crate::attachments::AttachmentService,
            &Self,
        ) -> Result<T, WorkbenchError>,
    ) -> Result<T, WorkbenchError> {
        self.attachment_service()?;
        let mut service = self.attachments.take().expect("initialized");
        let result = action(&mut service, self);
        self.attachments = Some(service);
        result
    }

    pub(crate) fn check_attachment_thread_active(
        &self,
        thread: &str,
    ) -> Result<(), WorkbenchError> {
        crate::attachments::AttachmentAuthorizer {
            runtime: self.service.runtime().clone(),
            sidebar: self.lane_sidebar_path.clone(),
        }
        .check(thread)?;
        if self.areas.workspace.thread_archived(thread)? {
            return Err(reject_error(
                RejectKind::Conflict,
                "thread is archived; restore it before attaching files",
            ));
        }
        Ok(())
    }

    fn finalize_chat_attachments(
        &mut self,
        chat: &mut ChatInput,
        lock_budget: Option<&SendLockBudget<'_>>,
    ) -> Result<Option<sandbox::attachments::ThreadLock>, WorkbenchError> {
        use crate::attachments::ChatAttachment;
        if chat.attachments.is_empty() {
            return Ok(None);
        }
        let root = self.attachment_service()?.root().clone();
        let native = chat
            .attachments
            .iter()
            .any(|a| matches!(a, ChatAttachment::Native(_)));
        if native {
            // Native drafts upload before the send takes its final attachment
            // lock. They cannot use the existing-upload exception.
            self.check_attachment_thread_active(&chat.thread_id)?;
        }
        let thread = workbench_protocol::ids::ThreadId::new(chat.thread_id.clone())
            .map_err(|_| reject_error(RejectKind::Invalid, "invalid attachment thread"))?;
        let project_root = chat
            .project_root
            .as_ref()
            .ok_or_else(|| reject_error(RejectKind::Invalid, "attachment project is missing"))?;
        let project = self
            .projects
            .entries()
            .into_iter()
            .find(|(_, path)| path == project_root)
            .map(|(id, _)| id)
            .unwrap_or_else(|| {
                workbench_protocol::ids::ProjectId::new(format!(
                    "native-{:x}",
                    <sha2::Sha256 as sha2::Digest>::digest(
                        project_root.as_os_str().as_encoded_bytes()
                    )
                ))
                .expect("digest id")
            });
        let mut ids = Vec::new();
        for attachment in &chat.attachments {
            let reference = match attachment {
                ChatAttachment::Uploaded(reference) => reference.clone(),
                ChatAttachment::Native(draft) => {
                    self.with_attachment_service(|service, host| {
                        service.upload_bytes_checked(
                            (project.clone(), thread.clone()),
                            draft.draft_id.clone(),
                            draft.filename.clone(),
                            draft.media_type.clone(),
                            &draft.bytes,
                            |thread| host.check_attachment_thread_active(thread),
                        )
                    })?
                }
            };
            ids.push(reference.id);
        }
        let lock = if native {
            self.lock_active_attachment_thread(&root, &chat.thread_id)?
        } else {
            let lock = root.lock_thread(&chat.thread_id).map_err(|_| {
                reject_error(RejectKind::Unavailable, "attachment lock unavailable")
            })?;
            crate::attachments::AttachmentAuthorizer {
                runtime: self.service.runtime().clone(),
                sidebar: self.lane_sidebar_path.clone(),
            }
            .check_uploaded_send(&chat.thread_id, lock_budget)?;
            self.areas
                .workspace
                .check_uploaded_send(&chat.thread_id, lock_budget)?;
            lock
        };
        let committed = self
            .attachment_service()?
            .commit_locked(&project, &thread, &ids)?;
        if committed.iter().zip(&chat.attachments).any(|((r, _), a)| {
            a.immutable_metadata() != ChatAttachment::Uploaded(r.clone()).immutable_metadata()
        }) {
            return Err(reject_error(
                RejectKind::Conflict,
                "attachment metadata changed",
            ));
        }
        let paths = committed
            .into_iter()
            .map(|(_, path)| path)
            .collect::<Vec<_>>();
        chat.text = crate::attachments::message_with_paths(&chat.text, &paths);
        chat.attachments.clear();
        Ok(Some(lock))
    }

    fn lock_active_attachment_thread(
        &self,
        root: &sandbox::attachments::AttachmentRoot,
        thread: &str,
    ) -> Result<sandbox::attachments::ThreadLock, WorkbenchError> {
        let lock = root
            .lock_thread(thread)
            .map_err(|_| reject_error(RejectKind::Unavailable, "attachment lock unavailable"))?;
        self.check_attachment_thread_active(thread)?;
        Ok(lock)
    }

    /// Reserve an absent thread for a new chat, after resolving its project.
    pub fn reserve_new_chat_thread(&self, send: &SendChat) -> Result<(), WorkbenchError> {
        // No provenance reaches here, so a choice the person made cannot be honored; refusing it
        // keeps this entry from being a way around the human-only check of `send_chat`.
        if send
            .thread_review
            .as_ref()
            .is_some_and(NewThreadReview::is_explicit)
        {
            return Err(review_denied());
        }
        let _permit = self
            .service
            .restart_gate()
            .enter(self.chat_access(send.thread.as_str()))
            .map_err(|_| restart::busy())?;
        self.refuse_reserved(send.thread.as_str())?;
        self.reserve_chat_after_gate(send, None)
    }

    /// Refuses input to a thread reserved for a GitHub intake that is not current, before the
    /// request writes anything.
    fn refuse_reserved(&self, thread: &str) -> Result<(), WorkbenchError> {
        match crate::github::designation::refusal(
            self.config_dir(),
            self.service.runtime(),
            thread,
            true,
        ) {
            Some(reason) => Err(reject_error(RejectKind::Fenced, reason)),
            None => Ok(()),
        }
    }

    /// The core's configuration directory, where the sidebar file is.
    fn config_dir(&self) -> Option<&std::path::Path> {
        self.lane_sidebar_path
            .as_deref()
            .and_then(std::path::Path::parent)
    }

    fn reserve_chat_after_gate(
        &self,
        send: &SendChat,
        lock_budget: Option<&SendLockBudget<'_>>,
    ) -> Result<(), WorkbenchError> {
        self.reserve_new_thread(
            &send.project,
            &send.thread,
            &send.text,
            send.composer_role == workbench_protocol::commands::ComposerRole::Orchestrator,
            send.fork_seed
                .as_ref()
                .map(|seed| (seed.source_run_id.to_string(), seed.context_len.get())),
            true,
            ReviewCreation::from_wire(send.thread_review.as_ref()),
            lock_budget,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn reserve_new_thread(
        &self,
        project: &ProjectId,
        thread: &workbench_protocol::ids::ThreadId,
        title_hint: &str,
        orchestrator: bool,
        fork: Option<(String, u64)>,
        title_by_model: bool,
        review: ReviewCreation,
        lock_budget: Option<&SendLockBudget<'_>>,
    ) -> Result<(), WorkbenchError> {
        let root = self.project_root(project)?;
        crate::lane::current_thread_project(
            self.service.runtime(),
            self.lane_sidebar_path.as_deref(),
            thread.as_str(),
            Some(&root),
        )?;
        // The conversation is the core's own now: list it in the sidebar, under
        // the same lock and file as every other sidebar write. Idempotent, and
        // nothing when the workspace service is not wired (a desktop that lists
        // its own threads).
        self.areas
            .workspace
            .register_thread(&crate::areas::workspace::NewThread {
                project,
                thread,
                title_hint,
                title_by_model,
                project_root: Some(root),
                orchestrator,
                fork,
                review,
                begun: review.is_stated() && !self.begins_conversation(thread.as_str()),
                lock_budget,
            })
    }

    pub fn new(service: CommandService) -> Self {
        Self::new_with_epoch(service, None)
    }

    /// `epoch` fixes the projection's initial epoch (see
    /// [`crate::projection::Projection::with_epoch`]); `None` draws one.
    pub fn new_with_epoch(service: CommandService, epoch: Option<u64>) -> Self {
        let projection = crate::projection::Projection::with_epoch(
            service.runtime().clone(),
            service.handle(),
            Default::default(),
            epoch,
        );
        Self::with_projection(service, projection)
    }

    pub(crate) fn new_staged(service: CommandService, epoch: Option<u64>) -> Self {
        let projection = crate::projection::Projection::staged(
            service.runtime().clone(),
            service.handle(),
            Default::default(),
            epoch,
        );
        Self::with_projection(service, projection)
    }

    fn with_projection(
        service: CommandService,
        projection: std::sync::Arc<crate::projection::Projection>,
    ) -> Self {
        let status = std::sync::Arc::new(HostStatusProbe {
            admin: Default::default(),
            renderer: Default::default(),
            restart_gate: service.restart_gate(),
        });
        Self {
            status,
            federation: false,
            setup_diagnostics: Default::default(),
            service,
            admin: None,
            attachments: None,
            lane_sidebar_path: None,
            archive_grace: crate::archive_grace::ArchiveGrace::immediate(),
            projection,
            areas: Default::default(),
            receipts: Receipts::default(),
            projects: Box::new(StaticProjects::default()),
            send_lock_wait: std::sync::Arc::new(crate::send_lock::Sleep),
            ref_hook: None,
        }
    }

    /// Acts in the middle of a reference resolution.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_ref_hook_for_test(&mut self, hook: crate::refs::RefHook) {
        self.ref_hook = hook;
    }

    /// Replaces how a user's send waits for the sidebar lock.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_send_lock_wait_for_test(
        &mut self,
        wait: std::sync::Arc<dyn crate::send_lock::SendLockWait>,
    ) {
        self.send_lock_wait = wait;
    }

    /// Serve federation peers; every federation handler checks this again.
    #[must_use]
    pub fn with_federation(mut self, accept_peers: bool) -> Self {
        self.federation = accept_peers;
        self
    }
    pub fn with_admin(mut self, admin: std::sync::Arc<crate::admin::AdminService>) -> Self {
        *self.status.admin.lock().unwrap() = std::sync::Arc::downgrade(&admin);
        self.admin = Some(admin);
        self
    }
    pub fn status_probe(&self) -> std::sync::Arc<HostStatusProbe> {
        self.status.clone()
    }
    pub fn admin(&self) -> Option<std::sync::Arc<crate::admin::AdminService>> {
        self.admin.clone()
    }
    pub fn with_projects(mut self, projects: impl ProjectDirectory + 'static) -> Self {
        self.projection.configure(projects.entries());
        self.projects = Box::new(projects);
        self
    }

    /// Makes the project directory and the projection follow the projects the
    /// workspace service holds: the roots runs work in, and the saved names.
    ///
    /// # Errors
    /// The sidebar could not be read, or the projection could not be read again.
    pub(crate) fn sync_projects(&mut self) -> Result<(), WorkbenchError> {
        let entries = self.areas.workspace.project_entries()?;
        let mut names = std::collections::BTreeMap::new();
        for (id, root, name) in entries {
            self.projects.upsert(&id, root);
            names.insert(id.as_str().to_owned(), name);
        }
        self.projection
            .configure_projects(self.projects.entries(), names)
    }

    /// Install the area services, constructed from the bootstrap's handles
    /// (the projection they publish through is [`Self::projection`]). The
    /// projects the saved sidebar holds join the project directory.
    pub fn with_areas(mut self, areas: crate::areas::Areas) -> Self {
        *self.status.renderer.lock().unwrap() = areas.browser.service_handle();
        self.areas = areas;
        self.projection
            .set_reminder_archive(self.sidebar_archive_reader());
        if let Err(error) = self.sync_projects() {
            tracing::warn!(?error.code, "the saved projects were not read into the project directory");
        }
        self
    }

    pub fn with_receipts(mut self, receipts: Receipts) -> Self {
        self.receipts = receipts;
        self
    }

    /// The service behind the host, for what is not a command: binding threads,
    /// configuring the runtime, reading state. Commands run only through the host.
    pub fn service(&self) -> &CommandService {
        &self.service
    }

    pub fn service_mut(&mut self) -> &mut CommandService {
        &mut self.service
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn receipts(&self) -> &Receipts {
        &self.receipts
    }

    /// Run one protocol command for `provenance`, which the caller derived from
    /// the authenticated transport and session, never from the request.
    ///
    /// A chat is deduplicated by its submission id: the same message again is
    /// answered [`CommandDisposition::AlreadyApplied`] without a second run, a
    /// different message under the same id is [`ErrorCode::Conflict`].
    ///
    /// Pending answers must quote the current routing revision. An already-saved
    /// identical answer remains an idempotent repeat.
    ///
    /// # Errors
    /// A structured error when the command is invalid, refused, or conflicts
    /// with an earlier submission that used the same id.
    pub fn handle_command(
        &mut self,
        command: Command,
        provenance: Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        self.handle_command_preparing_archive(command, provenance, None, None)
    }

    fn handle_command_preparing_archive(
        &mut self,
        command: Command,
        provenance: Provenance,
        context: Option<&IngressContext>,
        deferred: Option<&mut Option<DeferredCommand>>,
    ) -> Result<CommandReply, WorkbenchError> {
        let _retention_admission = self.service.runtime().retention_workspace_admission();
        if matches!(&command, Command::Lifecycle(_)) {
            return Err(crate::queries::error(
                workbench_protocol::errors::ErrorCode::PermissionDenied,
                "management command requires verified async ingress",
            ));
        }
        provenance.validate()?;
        command.validate()?;
        self.check_setup_command(&command)?;
        let permit = self.restart_command_permit(&command)?;
        if let Some(chat) = self.prepare_retained_command(&command)? {
            let slot = deferred.ok_or_else(restart::busy)?;
            *slot = Some(DeferredCommand::new(
                permit,
                _retention_admission,
                DeferredWork::Chat(Box::new(chat)),
            ));
            return Ok(CommandReply::accepted());
        }
        let Some(slot) = deferred else {
            return self.dispatch_command(command, &provenance, context, permit, None);
        };
        let mut archive_waiting = None;
        let result = self.dispatch_command(
            command,
            &provenance,
            context,
            permit.clone(),
            Some(&mut archive_waiting),
        );
        if let Some(publication) = archive_waiting {
            *slot = Some(DeferredCommand::new(
                permit,
                _retention_admission,
                DeferredWork::Archive(publication),
            ));
        }
        result
    }

    /// Run a command through host admission, the submission ledger and the command
    /// service, and report what it produced.
    fn run_host_command(
        &mut self,
        command: HostCommand,
        provenance: &Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        self.run_host_command_tracked(command, provenance, None)
    }

    fn run_host_command_tracked(
        &mut self,
        command: HostCommand,
        provenance: &Provenance,
        restart: Option<crate::bootstrap::restart::HostCommandPermit>,
    ) -> Result<CommandReply, WorkbenchError> {
        let events = self.execute_host_command(command, provenance, restart)?;
        reply_from_events(events, None)
    }

    /// Like [`Self::handle_command`], and remember the outcome under `session` and
    /// `request` so `GetCommandReceipt` can answer for a client that lost the reply.
    /// Renderer result acknowledgements are best effort and receive only a direct reply.
    pub fn handle_request(
        &mut self,
        session: &SessionId,
        request: &RequestId,
        command: Command,
        provenance: Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        self.handle_request_inner(session, request, command, provenance, None, None)
    }

    /// Finish the returned command outside CommandHost, then keep its admission
    /// until the reply is constructed.
    pub fn handle_request_preparing_archive(
        &mut self,
        session: &SessionId,
        request: &RequestId,
        command: Command,
        provenance: Provenance,
    ) -> (
        Result<CommandReply, WorkbenchError>,
        Option<DeferredCommand>,
    ) {
        self.handle_verified_request_preparing_archive(session, request, command, provenance, None)
    }

    pub fn handle_verified_request_preparing_archive(
        &mut self,
        session: &SessionId,
        request: &RequestId,
        command: Command,
        provenance: Provenance,
        context: Option<&IngressContext>,
    ) -> (
        Result<CommandReply, WorkbenchError>,
        Option<DeferredCommand>,
    ) {
        let mut deferred = None;
        let reply = self.handle_request_inner(
            session,
            request,
            command,
            provenance,
            context,
            Some(&mut deferred),
        );
        (reply, deferred)
    }

    fn handle_request_inner(
        &mut self,
        session: &SessionId,
        request: &RequestId,
        command: Command,
        provenance: Provenance,
        context: Option<&IngressContext>,
        mut deferred: Option<&mut Option<DeferredCommand>>,
    ) -> Result<CommandReply, WorkbenchError> {
        let acknowledgement = matches!(
            &command,
            Command::Browser(BrowserCommand::AcknowledgeRendererOperation { .. })
        );
        // Issue submission has an authenticated, scope-bound status query.
        // A generic request receipt must not retain a replayed private preview.
        let issue_submission = matches!(
            &command,
            Command::Improvement(
                workbench_protocol::namespaces::improvement::ImprovementCommand::ReportImprovement(_)
                    | workbench_protocol::namespaces::improvement::ImprovementCommand::PrepareSetupIssue(_)
                    | workbench_protocol::namespaces::improvement::ImprovementCommand::PrepareManualIssue(_)
                    | workbench_protocol::namespaces::improvement::ImprovementCommand::ConfirmIssueSubmission(_)
                    | workbench_protocol::namespaces::improvement::ImprovementCommand::ResolveIssueSubmission(_)
            )
        );
        let subject = match &command {
            Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(q)) => self
                .service
                .runtime()
                .user_question_group(q.group_id.as_str())
                .ok()
                .flatten()
                .and_then(|members| members.into_iter().next())
                .map(|question| {
                    let thread = self
                        .service
                        .runtime()
                        .with_storage_reader(|db| {
                            Ok(db.thread_of_run(&question.run_id)?.map(|r| r.thread_id))
                        })
                        .ok()
                        .flatten()
                        .flatten();
                    (Some(question.run_id), thread)
                }),
            _ => None,
        };
        let result = self
            .handle_command_preparing_archive(
                command,
                provenance.clone(),
                context,
                deferred.as_deref_mut(),
            )
            .map_err(|error| error.for_request(request.clone()));
        if let Some(job) = deferred.and_then(Option::as_mut) {
            job.request = Some((session.clone(), request.clone(), provenance));
            return result;
        }
        // Clients do not recover best-effort ACKs by receipt. Recording one for every
        // renderer result would evict recoverable command outcomes across sessions.
        if acknowledgement || issue_submission {
            return result;
        }
        let recorded = self
            .receipts
            .record_request(session, request, &provenance, &result);
        if recorded && let Some((run, thread)) = subject {
            self.receipts
                .associate_request(session, request, run, thread);
        }
        result
    }

    /// Shared transport-independent read and subscription service.
    pub fn projection(&self) -> &std::sync::Arc<crate::projection::Projection> {
        &self.projection
    }

    /// The registry a transport reports its clients' connections to (see
    /// [`crate::connections`]). Cloned out like [`Self::projection`], so that a
    /// connection ends without taking the host's lock.
    pub fn connections(&self) -> std::sync::Arc<crate::connections::ConnectionHooks> {
        self.areas.connections.clone()
    }

    /// When the control-reconnection grace of the renderer previews ends, as a
    /// copy. The core retains itself until then and not beyond.
    pub fn renderer_reconnect_grace(&self) -> crate::areas::browser::RendererReconnectGrace {
        self.areas.renderer_reconnect_grace()
    }

    /// The core's renderer owner, which a test stops to restart the helper
    /// without waiting for its idle deadline.
    #[cfg(any(test, feature = "test-support"))]
    pub fn renderer_owner(&self) -> Option<crate::areas::browser::renderer::RendererOwner> {
        self.areas.browser.renderer.clone()
    }

    /// Replaces the agent observation service with a test-built one (a fake
    /// port). A fake injection: it proves nothing about the production source
    /// that bootstrap installs.
    #[cfg(any(test, feature = "test-support"))]
    pub fn install_agent_observation_for_test(
        &mut self,
        service: std::sync::Arc<crate::areas::browser::observation::service::ObservationService>,
    ) {
        self.areas.browser.observation = Some(service);
    }

    /// The data connections of the core's renderer owner. A data connection is
    /// not a client and has no provenance: it opens a channel here, and only a
    /// control command that passed its own authorization binds the channel to
    /// frames or a blob (see `BindRendererData` and `BindArtifactContent`).
    /// The plane offers no way to take frames or bytes without such a binding,
    /// and this is not the reconnect-grace accessor: that one only tells when
    /// previews expire.
    pub fn renderer_data_plane(&self) -> Option<crate::areas::browser::renderer::data::DataPlane> {
        Some(self.areas.browser.data.clone())
    }

    /// Answer `query` for `session`.
    ///
    /// `provenance` is what the transport established for the caller (the same
    /// value commands get); a namespace that decides who may read what uses it,
    /// never a surface or owner named in the request body. `session` correlates
    /// the request and is not an authorization basis by itself. There is no
    /// default: an in-process caller names itself too.
    pub fn handle_query(
        &self,
        session: &SessionId,
        query: &Query,
        provenance: &Provenance,
    ) -> Result<QueryReply, WorkbenchError> {
        self.handle_verified_query(session, query, provenance, None)
    }

    pub fn handle_verified_query(
        &self,
        session: &SessionId,
        query: &Query,
        provenance: &Provenance,
        context: Option<&IngressContext>,
    ) -> Result<QueryReply, WorkbenchError> {
        provenance.validate()?;
        self.dispatch_query(session, query, provenance, context)
    }

    /// Complete immutable arguments for an authenticated human's confirmation.
    /// List summaries are not sufficient evidence for offering Approve.
    pub fn full_approval_input(
        &self,
        approval_id: &workbench_protocol::ids::ApprovalId,
        epoch: workbench_protocol::wire::InstanceEpoch,
        revision: workbench_protocol::wire::Revision,
        provenance: &Provenance,
    ) -> Result<Option<std::sync::Arc<serde_json::Value>>, WorkbenchError> {
        provenance.validate()?;
        if provenance.actor != workbench_protocol::envelope::Actor::Human {
            return Err(reject_error(
                RejectKind::Fenced,
                "approval input requires human ingress",
            ));
        }
        self.approval_input_value(approval_id, epoch, revision, provenance, approval_error)
    }

    fn approval_input_value(
        &self,
        approval_id: &workbench_protocol::ids::ApprovalId,
        epoch: workbench_protocol::wire::InstanceEpoch,
        revision: workbench_protocol::wire::Revision,
        provenance: &Provenance,
        map_error: fn(sandbox::approval::ApprovalError) -> WorkbenchError,
    ) -> Result<Option<std::sync::Arc<serde_json::Value>>, WorkbenchError> {
        let registry = self.projection.approval_registry();
        let id = sandbox::approval::ApprovalId {
            core_epoch: epoch.get(),
            value: approval_id.as_str().to_owned(),
        };
        if let Some(approval) = registry.get(&id) {
            self.check_approval_tombstones(&approval)?;
        }
        registry
            .full_input_verified(&id, revision.get(), approval_provenance(provenance))
            .map_err(map_error)
    }

    fn check_approval_tombstones(
        &self,
        approval: &sandbox::approval::ApprovalSnapshot,
    ) -> Result<(), WorkbenchError> {
        let runtime = self.service.runtime();
        let deleted = runtime.tombstone_guard().is_some_and(|guard| {
            guard.check_run(&approval.run_id).is_err()
                || approval
                    .thread_id
                    .as_deref()
                    .is_some_and(|thread| guard.check_thread(thread).is_err())
        });
        if deleted
            || !runtime
                .deleted_runs(std::slice::from_ref(&approval.run_id))
                .map_err(crate::queries::storage_error)?
                .is_empty()
        {
            return Err(reject_error(
                RejectKind::NotFound,
                "approval conversation was deleted",
            ));
        }
        Ok(())
    }

    fn decide_approval(
        &self,
        decide: &workbench_protocol::commands::DecideToolApproval,
        provenance: &Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        use sandbox::approval::{
            ApprovalActor, ApprovalDecision, ApprovalId, ApprovalProvenance, ApprovalSurface,
        };
        use workbench_protocol::envelope::{Actor, Surface};
        if provenance.actor != Actor::Human {
            return Err(reject_error(
                RejectKind::Fenced,
                "tool approvals require human ingress",
            ));
        }
        let registry = self.projection.approval_registry();
        let id = ApprovalId {
            core_epoch: decide.core_epoch.get(),
            value: decide.approval_id.as_str().to_owned(),
        };
        if let Some(approval) = registry.get(&id) {
            self.check_approval_tombstones(&approval)?;
        }
        let decided = registry
            .resolve_verified(
                &id,
                decide.approval_revision.get(),
                match decide.decision {
                    workbench_protocol::commands::ApprovalDecision::Approve => {
                        ApprovalDecision::Approve
                    }
                    workbench_protocol::commands::ApprovalDecision::Deny => ApprovalDecision::Deny,
                },
                ApprovalProvenance {
                    actor: ApprovalActor::Human,
                    surface: match provenance.surface {
                        Surface::Web => ApprovalSurface::Web,
                        Surface::Desktop => ApprovalSurface::Desktop,
                        Surface::Cli => ApprovalSurface::Cli,
                        Surface::None | Surface::Federation => ApprovalSurface::None,
                    },
                },
            )
            .map_err(approval_error)?;
        // The reply does not wait for the models (#2148, as #2103): the decided identity is
        // recorded with this command's generation, so every later refresh reads it.
        self.projection.approval_decided(decided.id);
        Ok(CommandReply::accepted())
    }

    /// What became of `request` in `session`. An applied request whose submission or
    /// run was deleted since reads as unknown: deletion removes what the host knew, and
    /// the reply names the deleted run.
    ///
    /// # Errors
    /// [`ErrorCode::StorageUnavailable`] when deletion cannot be checked.
    pub fn command_receipt(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<CommandReceipt, WorkbenchError> {
        let receipt = self.receipts.command_receipt(session, request);
        let deleted = self
            .request_subject_deleted(session, request)
            .map_err(|error| {
                reject_error(
                    RejectKind::Unavailable,
                    &format!("could not check the request's conversation: {error}"),
                )
            })?;
        Ok(if deleted {
            CommandReceipt {
                request_id: receipt.request_id,
                state: workbench_protocol::queries::CommandReceiptState::Unknown,
            }
        } else {
            receipt
        })
    }

    /// Who sent `request`; `None` for an unknown request and for one whose submission or
    /// run was deleted.
    pub fn request_provenance(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Option<Provenance> {
        if self.request_subject_deleted(session, request).ok()? {
            return None;
        }
        self.receipts.request_provenance(session, request).cloned()
    }

    fn request_subject_deleted(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<bool, storage::StorageError> {
        let Some(subject) = self.receipts.request_subject(session, request) else {
            return Ok(false);
        };
        if let Some(thread) = &subject.thread
            && self
                .service
                .runtime()
                .with_storage_reader(|db| Ok(db.tombstones()?.contains_thread(thread)))?
                .unwrap_or(false)
        {
            return Ok(true);
        }
        if let Some(run) = &subject.run
            && !self
                .service
                .runtime()
                .deleted_runs(std::slice::from_ref(run))?
                .is_empty()
        {
            return Ok(true);
        }
        if let Some(submission) = &subject.submission {
            return Ok(matches!(self.submission_status(submission)?, Seen::Deleted));
        }
        Ok(false)
    }

    /// Run a command from an in-process client (the desktop adapter) as
    /// `provenance`. It passes the same admission checks and submission ledger as a
    /// protocol command: a chat resent under a used submission id is not applied
    /// twice, and the first answer saved to a question is remembered with who
    /// saved it.
    pub fn submit_local(
        &mut self,
        command: HostCommand,
        provenance: &Provenance,
    ) -> Vec<HostEvent> {
        self.execute_local(command, provenance)
    }

    /// Who sent the accepted chat named `submission`, from memory or from storage.
    /// `None` for an unknown id and for one whose run was deleted: deletion removes
    /// what the host knew about the message.
    pub fn submission_provenance(&self, submission: &str) -> Option<Provenance> {
        match self.submission_status(submission).ok()? {
            Seen::Known { sent_by, .. } => sent_by,
            Seen::New | Seen::Unverifiable | Seen::Deleted => None,
        }
    }

    /// Who saved the answer to `question`, if this host saw it saved. An answer
    /// stored before this host started has no provenance here; it is never
    /// credited to whoever repeats it. `None` once the question was deleted.
    pub fn answer_provenance(&self, question: &str) -> Option<Provenance> {
        let runtime = self.service.runtime();
        if runtime.has_run_store() && !matches!(runtime.user_question(question), Ok(Some(_))) {
            return None;
        }
        self.receipts.answer_provenance(question).cloned()
    }

    fn execute_local(&mut self, command: HostCommand, provenance: &Provenance) -> Vec<HostEvent> {
        let restart = match self.restart_local_permit(&command) {
            Ok(permit) => permit,
            Err(refusal) => return vec![refusal],
        };
        match self.execute(command, provenance, Some(restart.clone()), None, None) {
            Executed::Duplicate { thread_id, run_id } => vec![HostEvent::ChatAccepted {
                thread_id,
                run_id: run_id.unwrap_or_default(),
            }],
            Executed::Events(events) => events,
        }
    }

    fn execute_host_command(
        &mut self,
        command: HostCommand,
        provenance: &Provenance,
        restart: Option<crate::bootstrap::restart::HostCommandPermit>,
    ) -> Result<Vec<HostEvent>, WorkbenchError> {
        match self.execute(command, provenance, restart, None, None) {
            Executed::Events(events) => Ok(events),
            Executed::Duplicate { .. } => unreachable!("only a chat can be a duplicate"),
        }
    }

    /// Deduplicate, run and record after host admission.
    fn execute(
        &mut self,
        mut command: HostCommand,
        provenance: &Provenance,
        restart: Option<crate::bootstrap::restart::HostCommandPermit>,
        wire_chat: Option<WireChat<'_>>,
        title: Option<TitleStart<'_>>,
    ) -> Executed {
        let lock_budget = wire_chat.as_ref().and_then(|wire| wire.lock_budget);
        let submission = match &command {
            HostCommand::SendChat(chat) if !chat.submission_id.is_empty() => Some(chat.clone()),
            _ => None,
        };
        if let Some(chat) = &submission {
            match self.earlier_submission(chat) {
                Ok(None) => {}
                Ok(Some(run_id)) => {
                    return Executed::Duplicate {
                        thread_id: chat.thread_id.clone(),
                        run_id,
                    };
                }
                Err(refusal) => {
                    return Executed::Events(vec![HostEvent::chat_rejected(
                        chat.thread_id.clone(),
                        refusal.0,
                        refusal.1,
                    )]);
                }
            }
        }
        // A wire chat was judged in `send_chat`, before it registered the thread.
        if wire_chat.is_none()
            && let HostCommand::SendChat(chat) = &command
            && let Some(reason) = crate::github::designation::refusal(
                self.config_dir(),
                self.service.runtime(),
                &chat.thread_id,
                true,
            )
        {
            return Executed::Events(vec![HostEvent::chat_rejected(
                chat.thread_id.clone(),
                RejectKind::Fenced,
                reason,
            )]);
        }
        if let Some(wire) = &wire_chat
            && let HostCommand::SendChat(chat) = &mut command
        {
            if let Some(fork) = &wire.reserved_fork
                && let Err((kind, message)) = self.service.preflight_fork_role(chat, fork)
            {
                return Executed::Events(vec![HostEvent::chat_rejected(
                    &chat.thread_id,
                    kind,
                    message,
                )]);
            }
            let explicit = match &chat.model_preference {
                runtime::ModelPreferenceUpdate::Explicit(p) => Some(p.as_ref()),
                _ => None,
            };
            match self
                .areas
                .workspace
                .choice_for_send(&chat.thread_id, explicit, lock_budget)
            {
                Ok(choice) => chat.model_preference = choice,
                Err(error) => {
                    let kind = match error.code {
                        ErrorCode::Busy => RejectKind::Busy,
                        ErrorCode::NotFound => RejectKind::NotFound,
                        ErrorCode::StorageUnavailable => RejectKind::Unavailable,
                        ErrorCode::InvalidRequest => RejectKind::Invalid,
                        _ => RejectKind::Failed,
                    };
                    return Executed::Events(vec![HostEvent::chat_rejected(
                        &chat.thread_id,
                        kind,
                        error.message,
                    )]);
                }
            }
        }
        let _attachment_lock = if let HostCommand::SendChat(chat) = &mut command {
            match self.finalize_chat_attachments(chat, lock_budget) {
                Ok(lock) => lock,
                Err(error) => {
                    // A send that spent its wait for the sidebar lock is told to send again, not
                    // that storage failed. Without the wait the answer is what it always was.
                    let kind = if lock_budget.is_some() && error.code == ErrorCode::Busy {
                        RejectKind::Busy
                    } else {
                        RejectKind::Unavailable
                    };
                    return Executed::Events(vec![HostEvent::chat_rejected(
                        chat.thread_id.clone(),
                        kind,
                        error.message,
                    )]);
                }
            }
        } else {
            None
        };
        if let Some(title) = &title {
            self.service.keep_model_at_acceptance(title.root.to_owned());
        }
        let events = self.service.submit_authorized_tracked(
            command,
            restart,
            wire_chat.and_then(|chat| chat.reserved_fork),
        );
        // The model kept when the root was created, not one read after the acceptance
        // was published.
        let accepted_model = self.service.take_model_at_acceptance();
        if let Some(title) = title
            && events
                .iter()
                .any(|event| matches!(event, HostEvent::ChatAccepted { .. }))
            && let Some(model) =
                accepted_model.and_then(crate::areas::workspace::WorkspaceArea::quick_model)
        {
            self.areas
                .workspace
                .title_by_model(title.thread, title.text, model);
        }
        for event in &events {
            match event {
                HostEvent::ChatAccepted { run_id, .. } => {
                    if let Some(chat) = &submission {
                        self.remember_submission(chat, run_id, provenance);
                    }
                }
                HostEvent::UserAnswerSaved {
                    question_id,
                    newly_saved: true,
                } => {
                    self.receipts.record_answer(question_id, provenance);
                    self.projection.note_answer(question_id, provenance);
                }
                _ => {}
            }
        }
        // The reply does not wait for the models: their events follow it (#2103).
        self.projection.command_changed_models();
        Executed::Events(events)
    }

    /// Remember an accepted chat in memory and in storage. A storage failure does
    /// not undo the acceptance; it only means a resend after a restart is refused
    /// as unverifiable instead of being answered with the original run.
    fn remember_submission(&mut self, chat: &ChatInput, run_id: &str, provenance: &Provenance) {
        let record = persist_submission(self.service.runtime(), chat, run_id, provenance);
        self.receipts.record_submission(&chat.submission_id, record);
    }

    /// What this host knows about a submission id, from storage and memory.
    ///
    /// Storage is authoritative: a row whose run was deleted is `Deleted` and a live
    /// row is compared by fingerprint. Memory covers what storage does not have: no run
    /// store at all, or a fingerprint that could not be stored. A memory entry whose
    /// input receipt is gone from a store that has receipts was reclaimed with its
    /// run, so it counts as deleted. The runtime's input receipt alone records only
    /// the words, which cannot prove two messages are the same.
    fn submission_status(&self, id: &str) -> Result<Seen, storage::StorageError> {
        Self::read_submission_status(self.service.runtime(), id, self.receipts.submission(id))
    }

    fn read_submission_status(
        runtime: &runtime::AgentRuntime,
        id: &str,
        cached: Option<&SubmissionRecord>,
    ) -> Result<Seen, storage::StorageError> {
        let ids = [id.to_owned()];
        match runtime.host_chat_submissions(&ids)?.into_iter().next() {
            Some(storage::HostChatSubmissionState::Deleted(_)) => return Ok(Seen::Deleted),
            Some(storage::HostChatSubmissionState::Live(stored)) => {
                return Ok(Seen::Known {
                    fingerprint: stored.fingerprint,
                    run_id: Some(stored.run_id),
                    sent_by: serde_json::from_str(&stored.provenance_json).ok(),
                });
            }
            None => {}
        }
        let has_receipt = !runtime.host_input_receipts(&ids)?.is_empty();
        Ok(match cached {
            Some(record) if !runtime.has_run_store() || has_receipt => Seen::Known {
                fingerprint: record.fingerprint.clone(),
                run_id: record.run_id.clone(),
                sent_by: Some(record.sent_by.clone()),
            },
            Some(_) => Seen::Deleted,
            None if has_receipt => Seen::Unverifiable,
            None => Seen::New,
        })
    }

    /// The earlier outcome of a chat's submission id: `Ok(Some(run))` for the same
    /// message again, `Err` for an id that cannot be applied, `Ok(None)` for a new
    /// submission.
    ///
    /// "The same message" is the digest of every field of the message
    /// ([`chat_fingerprint`]): thread, project, composer role, text, skills, images,
    /// model preference and fork seed. An id whose run was deleted, or that has only
    /// the runtime's input receipt (accepted before fingerprints were stored, or while
    /// storing one failed), cannot be answered and is refused.
    fn earlier_submission(
        &mut self,
        chat: &ChatInput,
    ) -> Result<Option<Option<String>>, (RejectKind, String)> {
        let id = chat.submission_id.as_str();
        let status = self.submission_status(id).map_err(|error| {
            (
                RejectKind::Unavailable,
                format!("could not read earlier submissions: {error}"),
            )
        })?;
        match status {
            Seen::New => Ok(None),
            Seen::Known {
                fingerprint,
                run_id,
                ..
            } => {
                if fingerprint == chat_fingerprint(chat) {
                    Ok(Some(run_id))
                } else {
                    Err((
                        RejectKind::Conflict,
                        format!(
                            "submission `{}` was already used for a different message",
                            id.escape_debug()
                        ),
                    ))
                }
            }
            Seen::Deleted => {
                self.receipts.forget_submission(id);
                Err((
                    RejectKind::Conflict,
                    format!(
                        "submission `{}` belonged to a conversation that was deleted",
                        id.escape_debug()
                    ),
                ))
            }
            Seen::Unverifiable => Err((
                RejectKind::Conflict,
                format!(
                    "submission `{}` was accepted without a stored fingerprint; it cannot be \
                     checked against this message, so it is not applied again",
                    id.escape_debug()
                ),
            )),
        }
    }

    /// A user's `SendChat` or `CreateExecution`: the sidebar lock is waited for within one budget
    /// shared by the registration, the model choice and the attachment checks.
    fn send_chat_waiting(
        &mut self,
        send: &SendChat,
        provenance: &Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        let wait = self.send_lock_wait.clone();
        let budget = SendLockBudget::new(wait.as_ref());
        self.send_chat(send, provenance, Some(&budget))
    }

    fn send_chat(
        &mut self,
        send: &SendChat,
        provenance: &Provenance,
        lock_budget: Option<&SendLockBudget<'_>>,
    ) -> Result<CommandReply, WorkbenchError> {
        review_permission(send.thread_review.as_ref(), provenance)?;
        // Resolve an identical receipt before reading files: archive deliberately
        // removes attachment metadata, but does not undo an accepted submission.
        if let Seen::Known {
            fingerprint,
            run_id,
            ..
        } = self
            .submission_status(send.submission_id.as_str())
            .map_err(|e| {
                WorkbenchError::new(
                    ErrorCode::StorageUnavailable,
                    format!("could not read earlier submissions: {e}"),
                    RetryAdvice::SameRequest,
                )
            })?
        {
            return duplicate_wire_reply(
                send,
                &self.project_root(&send.project)?,
                fingerprint,
                run_id,
            );
        }
        self.refuse_reserved(send.thread.as_str())?;
        let reserved_fork = self.validate_wire_fork(send)?;
        // Invalid attachments must not leave a new thread reserved.
        let command = HostCommand::SendChat(self.chat_input(send)?);
        let setup = send.project.as_str() == crate::setup::PROJECT;
        if !setup {
            self.reserve_chat_after_gate(send, lock_budget)?;
        }
        let root = self.project_root(&send.project)?;
        let title =
            (!setup && self.begins_conversation(send.thread.as_str())).then_some(TitleStart {
                thread: send.thread.as_str(),
                text: &send.text,
                root: &root,
            });
        match self.execute(
            command,
            provenance,
            None,
            Some(WireChat {
                reserved_fork,
                lock_budget,
            }),
            title,
        ) {
            Executed::Duplicate { run_id, .. } => Ok(CommandReply {
                disposition: CommandDisposition::AlreadyApplied,
                submission_id: Some(send.submission_id.clone()),
                run_id: run_id.and_then(|run| workbench_protocol::ids::RunId::new(run).ok()),
                ..CommandReply::accepted()
            }),
            Executed::Events(events) => reply_from_events(events, Some(send.submission_id.clone())),
        }
    }

    /// Whether a message accepted now creates the conversation's root: no root is bound,
    /// none has a saved history, and none is recorded for the thread. A record that cannot
    /// be read is taken as older.
    fn begins_conversation(&self, thread: &str) -> bool {
        let runtime = self.service.runtime();
        self.service.bindings.root_of(thread).is_none()
            && matches!(runtime.latest_chat_run(thread), Ok(None))
            && matches!(
                runtime.with_storage_reader(|db| db.thread(thread)),
                Ok(None
                    | Some(None)
                    | Some(Some(storage::threads::ThreadRow {
                        root_run_id: None,
                        ..
                    })))
            )
    }

    fn project_root(&self, project: &ProjectId) -> Result<std::path::PathBuf, WorkbenchError> {
        if project.as_str() == crate::setup::PROJECT {
            return crate::setup::workspace(self.service.runtime());
        }
        self.projects.root_of(project).ok_or_else(|| {
            WorkbenchError::new(
                ErrorCode::NotFound,
                format!("unknown project `{}`", project.as_str().escape_debug()),
                RetryAdvice::Never,
            )
        })
    }

    fn chat_input(&mut self, send: &SendChat) -> Result<ChatInput, WorkbenchError> {
        let attachments = if send.attachments.is_empty() {
            Vec::new()
        } else {
            self.attachment_service()?
                .references(&send.project, &send.thread, &send.attachments)?
                .into_iter()
                .map(crate::attachments::ChatAttachment::Uploaded)
                .collect()
        };
        Ok(wire_chat_input(
            send,
            self.project_root(&send.project)?,
            attachments,
        ))
    }

    fn goal_input(&self, goal: &SubmitGoal) -> Result<GoalInput, WorkbenchError> {
        match &goal.delegation {
            None | Some(Delegation::Direct) => {}
            Some(Delegation::Reference { .. }) => {
                return Err(unsupported(
                    "delegating a goal to a reference is not available yet",
                ));
            }
        }
        Ok(GoalInput {
            project_root: Some(self.project_root(&goal.project)?),
            project_id: goal.project.as_str().to_owned(),
            thread_id: goal.thread.as_str().to_owned(),
            goal: goal.objective.clone(),
            references: goal
                .references
                .iter()
                .map(|reference| PacketReference {
                    kind: match reference.kind {
                        WireReferenceKind::Packet => ReferenceKind::Packet,
                        WireReferenceKind::Issue => ReferenceKind::Issue,
                    },
                    value: reference.value.clone(),
                })
                .collect(),
            constraints: goal.constraints.clone(),
        })
    }

    fn withdraw_follow_up(
        &mut self,
        withdraw: &WithdrawFollowUp,
    ) -> Result<CommandReply, WorkbenchError> {
        let thread = withdraw.thread.as_str();
        let bound = self.service.bindings.root_of(thread);
        if bound.map(|run| run.to_string()).as_deref() != Some(withdraw.run.as_str()) {
            return Err(reject_error(
                RejectKind::NotFound,
                "the run is not the active conversation root of this thread",
            ));
        }
        match self
            .service
            .withdraw_follow_up(thread, withdraw.submission_id.as_str())
        {
            Ok(()) => {
                // No bus event says the receipt changed.
                self.projection.command_changed_models();
                Ok(CommandReply {
                    submission_id: Some(withdraw.submission_id.clone()),
                    run_id: Some(withdraw.run.clone()),
                    ..CommandReply::accepted()
                })
            }
            Err(runtime::RuntimeError::FollowUpWithdrawal(
                runtime::FollowUpWithdrawalError::Unknown,
            )) => Err(reject_error(RejectKind::NotFound, "unknown queued message")),
            Err(runtime::RuntimeError::FollowUpWithdrawal(error)) => {
                Err(reject_error(RejectKind::Conflict, &error.to_string()))
            }
            Err(error) => Err(reject_error(RejectKind::Failed, &error.to_string())),
        }
    }
}

fn composer_role(role: WireRole) -> ComposerRole {
    match role {
        WireRole::Worker => ComposerRole::Worker,
        WireRole::Orchestrator => ComposerRole::Orchestrator,
    }
}

fn model_preference(preference: &ModelPreference) -> runtime::ModelPreference {
    runtime::ModelPreference {
        profile: preference.profile.clone(),
        model: preference.model.clone(),
        speed: crate::model_attributes::speed_from_wire(preference.speed),
        daybreak: crate::model_attributes::daybreak_from_wire(preference.daybreak),
        reasoning_effort: preference.reasoning_effort.clone(),
    }
}

fn unsupported(message: &str) -> WorkbenchError {
    reject_error(RejectKind::Unsupported, message)
}

/// The protocol error for a refusal the command service reported.
pub fn reject_error(kind: RejectKind, reason: &str) -> WorkbenchError {
    let (code, retry) = match kind {
        RejectKind::Fenced => (ErrorCode::PermissionDenied, RetryAdvice::UserActionRequired),
        RejectKind::NotFound => (ErrorCode::NotFound, RetryAdvice::Never),
        RejectKind::Conflict => (ErrorCode::Conflict, RetryAdvice::AfterResync),
        RejectKind::AlreadyResolved => (ErrorCode::AlreadyResolved, RetryAdvice::Never),
        RejectKind::Busy => (ErrorCode::Busy, RetryAdvice::SameRequest),
        RejectKind::StopUnconfirmed => {
            return WorkbenchError::new(ErrorCode::Busy, reason, RetryAdvice::UserActionRequired)
                .with_details(ErrorDetails::RestartRefusal {
                    reason: workbench_protocol::namespaces::lifecycle::restart::RestartRefusalReason::StopUnconfirmed,
                });
        }
        RejectKind::StopTargetChanged => return WorkbenchError::stop_target_changed(),
        RejectKind::Unsupported => (ErrorCode::UnsupportedCapability, RetryAdvice::Never),
        RejectKind::Invalid => (ErrorCode::InvalidRequest, RetryAdvice::Never),
        RejectKind::Unavailable => (ErrorCode::StorageUnavailable, RetryAdvice::SameRequest),
        RejectKind::RestoreBlocked => (ErrorCode::RestoreBlocked, RetryAdvice::Never),
        RejectKind::Failed => (ErrorCode::Internal, RetryAdvice::Never),
    };
    WorkbenchError::new(code, reason, retry)
}

/// The reply for what a command produced: the first refusal is the error; a
/// notice that reports nothing took effect is a conflict; otherwise accepted.
fn wire_chat_input(
    send: &SendChat,
    root: std::path::PathBuf,
    attachments: Vec<crate::attachments::ChatAttachment>,
) -> ChatInput {
    ChatInput {
        submission_id: send.submission_id.to_string(),
        project_root: Some(root),
        composer_role: composer_role(send.composer_role),
        attachments,
        thread_id: send.thread.to_string(),
        text: send.text.clone(),
        skills: send.skills.clone(),
        model_preference: send.model_preference.as_ref().map(model_preference).map_or(
            runtime::ModelPreferenceUpdate::RoleDefault,
            runtime::ModelPreferenceUpdate::explicit,
        ),
        fork_seed: send.fork_seed.as_ref().map(|seed| runtime::ChatForkSeed {
            source_run_id: seed.source_run_id.to_string(),
            context_len: seed.context_len.get(),
        }),
        thread_review: send.thread_review.clone(),
    }
}

pub(crate) fn review_denied() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::PermissionDenied,
        "only a human actor may choose a conversation's sandbox review setting",
        RetryAdvice::Never,
    )
}

/// A creation that sets or resets the review setting is a person's choice. The actor comes from
/// the authenticated transport, never from the request, and the check precedes every reservation.
pub(crate) fn review_permission(
    review: Option<&NewThreadReview>,
    provenance: &Provenance,
) -> Result<(), WorkbenchError> {
    if review.is_some_and(NewThreadReview::is_explicit) && !actor_may_grant(provenance.actor) {
        return Err(review_denied());
    }
    Ok(())
}

fn duplicate_wire_reply(
    send: &SendChat,
    root: &std::path::Path,
    fingerprint: String,
    run_id: Option<String>,
) -> Result<CommandReply, WorkbenchError> {
    let attachments = send
        .attachments
        .iter()
        .map(|id| {
            crate::attachments::ChatAttachment::Uploaded(
                workbench_protocol::commands::AttachmentRef {
                    id: id.clone(),
                    filename: String::new(),
                    media_type: String::new(),
                    byte_length: 0,
                    sha256: String::new(),
                },
            )
        })
        .collect();
    let raw = chat_fingerprint(&wire_chat_input(send, root.to_owned(), attachments));
    if fingerprint.rsplit_once(':').map(|(wire, _)| wire)
        == raw.rsplit_once(':').map(|(wire, _)| wire)
    {
        Ok(CommandReply {
            disposition: CommandDisposition::AlreadyApplied,
            submission_id: Some(send.submission_id.clone()),
            run_id: run_id.and_then(|id| workbench_protocol::ids::RunId::new(id).ok()),
            ..CommandReply::accepted()
        })
    } else {
        Err(reject_error(
            RejectKind::Conflict,
            "submission was already used for a different message",
        ))
    }
}

fn reply_from_events(
    events: Vec<HostEvent>,
    submission_id: Option<SubmissionId>,
) -> Result<CommandReply, WorkbenchError> {
    let mut reply = CommandReply {
        submission_id,
        ..CommandReply::accepted()
    };
    let mut not_applied = None;
    let mut applied = false;
    for event in events {
        match event {
            HostEvent::ChatAccepted { run_id, .. } | HostEvent::ChatStopped { run_id, .. } => {
                reply.run_id = workbench_protocol::ids::RunId::new(run_id).ok();
                applied = true;
            }
            HostEvent::ChatRejected { reason, kind, .. }
            | HostEvent::CommandRejected { reason, kind } => {
                return Err(reject_error(kind, &reason));
            }
            HostEvent::ChatNotice {
                text,
                outcome: NoticeOutcome::NotApplied,
                ..
            } => {
                not_applied.get_or_insert(text);
            }
            HostEvent::ChatNotice { .. }
            | HostEvent::UserAnswerSaved { .. }
            | HostEvent::GoalAccepted { .. } => applied = true,
        }
    }
    match not_applied {
        Some(text) if !applied => Err(reject_error(RejectKind::Conflict, &text)),
        _ => Ok(reply),
    }
}

/// What the registry needs to know of the caller: a human through an interface, or not.
fn approval_provenance(provenance: &Provenance) -> sandbox::approval::ApprovalProvenance {
    use sandbox::approval::{ApprovalActor, ApprovalProvenance, ApprovalSurface};
    use workbench_protocol::envelope::{Actor, Surface};
    ApprovalProvenance {
        actor: match provenance.actor {
            Actor::Human => ApprovalActor::Human,
            Actor::Agent => ApprovalActor::Agent,
        },
        surface: match provenance.surface {
            Surface::Web => ApprovalSurface::Web,
            Surface::Desktop => ApprovalSurface::Desktop,
            Surface::Cli => ApprovalSurface::Cli,
            Surface::None | Surface::Federation => ApprovalSurface::None,
        },
    }
}

fn approval_error(e: sandbox::approval::ApprovalError) -> WorkbenchError {
    use sandbox::approval::ApprovalError;
    reject_error(
        match e {
            ApprovalError::AlreadyDecided(_) | ApprovalError::Shutdown => {
                RejectKind::AlreadyResolved
            }
            ApprovalError::Unknown | ApprovalError::Expired | ApprovalError::Cancelled => {
                RejectKind::NotFound
            }
            ApprovalError::WrongEpoch | ApprovalError::RevisionMismatch { .. } => {
                RejectKind::Conflict
            }
            ApprovalError::InputTooLarge { .. } => RejectKind::Invalid,
            ApprovalError::VerifiedIngressRequired => RejectKind::Fenced,
        },
        &e.to_string(),
    )
}
