//! Explicit delivery keeps the host fence and admissions, not the host mutex.
use super::*;
use crate::areas::workspace::{
    ArchiveWaitingPublication, RetainedBinding, RetainedBindingError, WorkspaceArea,
};
use crate::bootstrap::restart::HostCommandPermit;
use crate::commands::RootRecoveryGuard;
use std::{path::PathBuf, sync::Mutex};
use workbench_protocol::conversation::ConversationCommand;

pub struct DeferredCommand {
    _permit: HostCommandPermit,
    _retention: Box<dyn storage::MutationAdmission>,
    work: Option<DeferredWork>,
    pub(super) request: Option<(SessionId, RequestId, Provenance)>,
}

pub(super) enum DeferredWork {
    Archive(ArchiveWaitingPublication),
    Chat(Box<RetainedChat>),
}

impl DeferredCommand {
    pub(super) fn new(
        permit: HostCommandPermit,
        retention: Box<dyn storage::MutationAdmission>,
        work: DeferredWork,
    ) -> Self {
        Self {
            _permit: permit,
            _retention: retention,
            work: Some(work),
            request: None,
        }
    }

    pub fn finish(
        &mut self,
        host: &Mutex<CommandHost>,
        reply: Result<CommandReply, WorkbenchError>,
    ) -> Result<CommandReply, WorkbenchError> {
        let (session, request, provenance) =
            self.request.take().expect("deferred wire request identity");
        let reply = match self.work.take().expect("one-use deferred command") {
            DeferredWork::Archive(publication) => {
                publication.run(host);
                reply
            }
            DeferredWork::Chat(chat) => chat.run(host, &provenance),
        }
        .map_err(|error| error.for_request(request.clone()));
        host.lock()
            .unwrap()
            .receipts
            .record_request(&session, &request, &provenance, &reply);
        reply
    }
}

pub(super) struct RetainedChat {
    target: RetainedBinding,
    guard: RootRecoveryGuard,
    needs_binding: bool,
    send: Option<SendChat>,
    cached: Option<SubmissionRecord>,
    project: PathBuf,
    workspace: WorkspaceArea,
    setup_authority: Option<runtime::RunConfig>,
    config_dir: Option<PathBuf>,
}

impl CommandHost {
    pub(super) fn prepare_retained_command(
        &self,
        command: &Command,
    ) -> Result<Option<RetainedChat>, WorkbenchError> {
        let Command::Conversation(command) = command else {
            return Ok(None);
        };
        let (thread, project, send) = match command {
            ConversationCommand::SendChat(send) | ConversationCommand::CreateExecution(send) => {
                (&send.thread, &send.project, Some(send))
            }
            ConversationCommand::ContinueChat(input) => (&input.thread, &input.project, None),
            _ => return Ok(None),
        };
        if self.service.root_recovery_pending(thread.as_str()) {
            return Err(retained_busy());
        }
        let Some(target) = self.areas.workspace.retained_binding(thread.as_str()) else {
            return Ok(None);
        };
        let guard = target.fence(&self.service).map_err(WorkbenchError::from)?;
        let setup_authority = if project.as_str() == crate::setup::PROJECT {
            let sidebar = self
                .lane_sidebar_path
                .as_deref()
                .ok_or_else(crate::setup::unavailable)?;
            let binding = crate::setup::binding(sidebar, thread.as_str())?
                .ok_or_else(crate::setup::unavailable)?;
            let config = crate::setup::config_dir_load(
                sidebar.parent().ok_or_else(crate::setup::unavailable)?,
            )?;
            Some(crate::setup::run_config(
                self.service.runtime(),
                sidebar,
                &config,
                &binding,
            )?)
        } else {
            None
        };
        let project = self.project_root(project)?;
        let cached = send.and_then(|send| {
            self.receipts
                .submission(send.submission_id.as_str())
                .cloned()
        });
        Ok(Some(RetainedChat {
            target,
            guard,
            send: send.cloned(),
            cached,
            project,
            needs_binding: !self
                .service
                .bindings
                .chat_runs
                .contains_key(thread.as_str()),
            workspace: self.areas.workspace.retained_send_workspace(),
            setup_authority,
            config_dir: self
                .lane_sidebar_path
                .as_deref()
                .and_then(std::path::Path::parent)
                .map(std::path::Path::to_owned),
        }))
    }
}

pub(super) fn retained_busy() -> WorkbenchError {
    reject_error(
        RejectKind::Busy,
        "retained conversation changed or is being restored; retry the same request",
    )
}

impl From<RetainedBindingError> for WorkbenchError {
    fn from(error: RetainedBindingError) -> Self {
        match error {
            RetainedBindingError::Progress | RetainedBindingError::AuthorityChanged => {
                retained_busy()
            }
            RetainedBindingError::Archived => reject_error(
                RejectKind::Fenced,
                "retained conversation is archived; unarchive it first",
            ),
            RetainedBindingError::Storage(reason) => reject_error(RejectKind::Unavailable, &reason),
        }
    }
}

impl RetainedChat {
    fn run(
        self,
        host: &Mutex<CommandHost>,
        provenance: &Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        let thread = self.target.thread();
        let runtime = &self.target.runtime;
        if std::fs::canonicalize(&self.project).ok().as_deref() != Some(self.target.project()) {
            return Err(reject_error(
                RejectKind::Fenced,
                "conversation belongs to another project",
            ));
        }
        if let Some(send) = &self.send {
            match CommandHost::read_submission_status(
                runtime,
                send.submission_id.as_str(),
                self.cached.as_ref(),
            )
            .map_err(|e| {
                reject_error(
                    RejectKind::Unavailable,
                    &format!("could not read earlier submissions: {e}"),
                )
            })? {
                Seen::Known {
                    fingerprint,
                    run_id,
                    ..
                } => {
                    return duplicate_wire_reply(send, &self.project, fingerprint, run_id);
                }
                Seen::New => (),
                Seen::Unverifiable | Seen::Deleted => {
                    return Err(reject_error(
                        RejectKind::Conflict,
                        "earlier submission cannot be reapplied",
                    ));
                }
            }
            if send.fork_seed.is_some() {
                // Validate new explicit seeds before publishing a binding or
                // adopting input. A reserved fork only seeds a new root.
                CommandHost::validate_wire_fork_with(&self.workspace, runtime, send, || {
                    Ok(self.project.clone())
                })?;
            }
        }
        // Before the binding is published and anything is delivered.
        if let Some(reason) =
            crate::github::designation::refusal(self.config_dir.as_deref(), runtime, thread, true)
        {
            return Err(reject_error(RejectKind::Fenced, reason));
        }
        let revision = self
            .needs_binding
            .then(|| {
                self.target
                    .publish_with_retry(host, Some(&self.guard), None)
            })
            .transpose()?;
        let attachments = self
            .send
            .as_ref()
            .filter(|send| !send.attachments.is_empty())
            .map(|_| {
                runtime.attachment_root().map_err(|_| {
                    reject_error(RejectKind::Unavailable, "attachment root unavailable")
                })
            })
            .transpose()?;
        let mut accepted = None;
        let run =
            self.target
                .deliver(host, &self.guard, revision, attachments.as_ref(), |lease| {
                    let Some(send) = &self.send else {
                        return Ok((self.setup_authority.clone().unwrap_or_default(), None));
                    };
                    let mut service = attachments
                        .clone()
                        .map(crate::attachments::AttachmentService::new);
                    let references = service
                        .as_ref()
                        .map(|service| {
                            service.references(&send.project, &send.thread, &send.attachments)
                        })
                        .transpose()?
                        .unwrap_or_default();
                    let chat = wire_chat_input(
                        send,
                        self.project.clone(),
                        references
                            .into_iter()
                            .map(crate::attachments::ChatAttachment::Uploaded)
                            .collect(),
                    );
                    let explicit = match &chat.model_preference {
                        runtime::ModelPreferenceUpdate::Explicit(preference) => {
                            Some(preference.as_ref())
                        }
                        _ => None,
                    };
                    let choice = self
                        .workspace
                        .choose_send(thread, explicit, Some(lease), None)?;
                    let mut text = chat.text.clone();
                    if let Some(service) = &mut service {
                        let committed = service.commit_locked(
                            &send.project,
                            &send.thread,
                            &send.attachments,
                        )?;
                        if committed.iter().zip(&chat.attachments).any(|((r, _), a)| {
                            a.immutable_metadata()
                                != crate::attachments::ChatAttachment::Uploaded(r.clone())
                                    .immutable_metadata()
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
                        text = crate::attachments::message_with_paths(&text, &paths);
                    }
                    let config = runtime::RunConfig {
                        initial_prompt_id: Some(chat.submission_id.clone()),
                        skill_mentions: chat.skills.clone(),
                        ..self.setup_authority.clone().unwrap_or_default()
                    };
                    accepted = Some(chat);
                    Ok((config, Some((text, choice))))
                })?;
        if let (Some(chat), Some(run)) = (accepted, run) {
            let record = persist_submission(runtime, &chat, &run.to_string(), provenance);
            host.lock()
                .unwrap()
                .receipts
                .record_submission(&chat.submission_id, record);
        }
        let event = match run {
            Some(run) => HostEvent::ChatAccepted {
                thread_id: thread.into(),
                run_id: run.to_string(),
            },
            None => HostEvent::ChatNotice {
                outcome: crate::commands::NoticeOutcome::NotApplied,
                thread_id: thread.into(),
                text: "Run is already waiting for input".into(),
            },
        };
        reply_from_events(vec![event], self.send.map(|send| send.submission_id))
    }
}

pub(super) fn persist_submission(
    runtime: &runtime::AgentRuntime,
    chat: &ChatInput,
    run: &str,
    provenance: &Provenance,
) -> SubmissionRecord {
    let fingerprint = chat_fingerprint(chat);
    if let Err(error) = runtime.record_host_chat_submission(
        &storage::HostChatSubmission {
            submission_id: chat.submission_id.clone(),
            fingerprint: fingerprint.clone(),
            run_id: run.into(),
            provenance_json: serde_json::to_string(provenance).unwrap_or_default(),
            accepted_at_ns: storage::system_time_to_ns(std::time::SystemTime::now())
                .unwrap_or_default(),
        },
        crate::queries::input_draft::edit_data(chat).as_ref(),
    ) {
        tracing::warn!(%error, submission = %chat.submission_id, "could not persist chat submission");
    }
    SubmissionRecord {
        fingerprint,
        run_id: Some(run.into()),
        sent_by: provenance.clone(),
    }
}
