//! Human scheduling operations. No wire or model command exposes them in PR-A1.
use super::*;
use runtime::lane_delivery::LaneDeliveryHost;
use storage::reminders::{NewReminder, Reminder, ReminderCreator, ReminderTime};
use workbench_protocol::{envelope::Actor, ids::ProjectId};

impl CommandHost {
    #[allow(dead_code, reason = "Conversation wire connection lands in PR-A2")]
    pub(crate) fn schedule_human_reminder(
        &self,
        provenance: &Provenance,
        project: &ProjectId,
        thread: &ThreadId,
        operation: String,
        due_at_ms: i64,
        body: String,
    ) -> Result<(Reminder, i64), WorkbenchError> {
        require_human(provenance)?;
        let _restart = self.reminder_command_permit()?;
        self.project_root(project)?;
        let runtime = self.service.runtime();
        let thread = thread.as_str();
        let _retention = runtime.retention_reminder_admission(thread);
        let host = self.service.lane_delivery_host();
        let observed = host.reminder_thread(thread, true).map_err(delivery_error)?;
        if observed.project_id != project.as_str() {
            return Err(error(
                ErrorCode::NotFound,
                "conversation not found in project",
            ));
        }
        if observed.archived {
            return Err(error(
                ErrorCode::Conflict,
                "cannot register a reminder for an archived conversation",
            ));
        }
        if !runtime
            .reminder_general_root(thread, &observed.owner)
            .map_err(delivery_error)?
        {
            return Err(error(
                ErrorCode::Conflict,
                "reminders require an Orchestrator conversation",
            ));
        }
        let due_at_ns = due_at_ms.checked_mul(1_000_000).ok_or_else(|| {
            error(
                ErrorCode::InvalidRequest,
                "reminder deadline is out of range",
            )
        })?;
        let now = host.now_ns();
        let result = self
            .service
            .reminder_writer()
            .ok_or_else(unavailable)?
            .create_reminder(
                NewReminder {
                    project_id: observed.project_id,
                    thread_id: thread.to_owned(),
                    creator: ReminderCreator::Human,
                    creation_key: operation,
                    time: ReminderTime::Absolute(due_at_ns),
                    body,
                },
                now,
                observed.fence,
            )
            .map_err(storage_error);
        drop(observed.lease);
        Ok((result?, now))
    }

    #[allow(dead_code, reason = "Conversation wire connection lands in PR-A2")]
    pub(crate) fn cancel_human_reminder(
        &self,
        provenance: &Provenance,
        project: &ProjectId,
        thread: &ThreadId,
        id: String,
    ) -> Result<Reminder, WorkbenchError> {
        require_human(provenance)?;
        let _restart = self.reminder_command_permit()?;
        self.project_root(project)?;
        let reader = self.sidebar_archive_reader().ok_or_else(unavailable)?;
        let _sidebar = reader
            .lock_waiting()
            .map_err(|_| error(ErrorCode::Busy, "conversation state changed"))?;
        let (current, _) = self
            .service
            .runtime()
            .with_storage_reader(|db| Ok(reader.reminder_thread(db, thread.as_str())))
            .map_err(|_| unavailable())?
            .flatten()
            .ok_or_else(|| error(ErrorCode::NotFound, "conversation not found in project"))?;
        if current != project.as_str() {
            return Err(error(
                ErrorCode::NotFound,
                "conversation not found in project",
            ));
        }
        self.service
            .reminder_writer()
            .ok_or_else(unavailable)?
            .cancel_reminder(current, thread.to_string(), id, true)
            .map_err(storage_error)
    }
}

fn require_human(provenance: &Provenance) -> Result<(), WorkbenchError> {
    provenance.validate()?;
    if provenance.actor != Actor::Human {
        return Err(error(
            ErrorCode::PermissionDenied,
            "only a human may use this reminder command",
        ));
    }
    Ok(())
}

fn unavailable() -> WorkbenchError {
    error(
        ErrorCode::StorageUnavailable,
        "reminder storage is unavailable",
    )
}

fn delivery_error(reason: storage::lane_delivery::LaneDeliveryNack) -> WorkbenchError {
    use storage::lane_delivery::LaneDeliveryNack;
    match reason {
        LaneDeliveryNack::UnknownThread => {
            error(ErrorCode::NotFound, "conversation is unavailable")
        }
        LaneDeliveryNack::BindingConflict => error(ErrorCode::Busy, "conversation state changed"),
        _ => unavailable(),
    }
}

fn storage_error(err: storage::StorageError) -> WorkbenchError {
    use storage::StorageError;
    match err {
        StorageError::SecretDetected { .. } => {
            error(ErrorCode::InvalidRequest, "reminder contains a secret")
        }
        StorageError::ReminderRejected("unknown_reminder" | "unknown_thread")
        | StorageError::Tombstoned { .. } => {
            error(ErrorCode::NotFound, "reminder or conversation not found")
        }
        StorageError::ReminderRejected("already_delivered") => {
            error(ErrorCode::Conflict, "reminder was already delivered")
        }
        StorageError::ReminderRejected("already_failed") => {
            error(ErrorCode::Conflict, "reminder already failed")
        }
        StorageError::ReminderRejected("operation_conflict") => error(
            ErrorCode::Conflict,
            "operation ID identifies a different reminder",
        ),
        StorageError::ReminderRejected("active_limit") => error(
            ErrorCode::Conflict,
            "conversation already has eight active reminders",
        ),
        StorageError::ReminderRejected("deadline_range") => error(
            ErrorCode::InvalidRequest,
            "reminder must be between five minutes and 180 days away",
        ),
        StorageError::ReminderRejected("invalid_body") => error(
            ErrorCode::InvalidRequest,
            "reminder must contain text and be at most 2,048 bytes",
        ),
        StorageError::ReminderRejected("invalid_id") => {
            error(ErrorCode::InvalidRequest, "invalid reminder operation ID")
        }
        StorageError::ReminderRejected("archived") | StorageError::StaleMutation => {
            error(ErrorCode::Busy, "conversation state changed")
        }
        _ => unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        areas::{Areas, workspace::WorkspaceArea},
        commands::CommandService,
        projects::StaticProjects,
    };
    use runtime::{AgentModel, AgentRuntime, Role, RunConfig};
    use std::sync::Arc;
    use workbench_protocol::{envelope::Surface, ids::ClientId};

    struct Model;
    #[async_trait::async_trait]
    impl AgentModel for Model {
        async fn complete(
            &self,
            _: &runtime::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
            Ok(providers::ChatResponse {
                message: providers::Message {
                    role: providers::Role::Assistant,
                    content: vec![providers::ContentBlock::Text {
                        text: "ready".into(),
                    }],
                },
                usage: Default::default(),
                usage_reported: true,
                finish_reason: providers::FinishReason::Stop,
            })
        }
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "reminder-fixture".into()
        }
    }

    #[tokio::test]
    async fn scheduled_reminder_ingress_refuses_agent_secret_and_effectively_archived_thread() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("store.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let writer = storage.handle();
        let bus = Arc::new(event_bus::EventBus::new(256));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Model),
        )
        .with_run_store(runtime::RunStore::open(&config, writer.clone()).unwrap());
        let project = ProjectId::new("p").unwrap();
        let thread = ThreadId::new("t").unwrap();
        let store = workspace_state::SidebarStore::new(dir.path().join("sidebar.json"));
        let mut doc = workspace_state::SidebarDocument::default();
        let p = workspace_state::ProjectId::new("p");
        let t = workspace_state::ThreadId::new("t");
        doc.sidebar.add_project(p.clone(), "p", dir.path()).unwrap();
        doc.sidebar.create_thread(t.clone(), p, "t").unwrap();
        store.write(&store.lock().unwrap(), &doc).unwrap();
        writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "t".into(),
                ..Default::default()
            }])
            .unwrap();
        let root = runtime
            .delegate_chat(
                "t",
                Role::Orchestrator,
                "seed".into(),
                RunConfig {
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            runtime.wait(root).await.unwrap(),
            event_bus::AgentRunPhase::Done
        );
        let mut projects = StaticProjects::default();
        projects.insert(&project, dir.path().into());
        let mut service = CommandService::new(runtime, tokio::runtime::Handle::current())
            .with_reminder_writer(writer.clone())
            .with_sidebar_path(store.path().to_path_buf());
        service.bindings.chat_runs.insert("t".into(), root);
        service.publish_lane_bindings();
        let area = WorkspaceArea::with_store(store.clone(), None, vec![], None, |_| false);
        let host = CommandHost::new(service)
            .with_projects(projects)
            .with_areas(Areas {
                workspace: area,
                ..Default::default()
            });
        let human = Provenance::human(Surface::Desktop, ClientId::new("fixture").unwrap());
        let agent =
            Provenance::agent(workbench_protocol::ids::RunId::new(root.to_string()).unwrap());
        let secret = format!("key {}{}", "AKIA", "IOSFODNN7EXAMPLE");
        let attempt = |author, body| {
            host.schedule_human_reminder(author, &project, &thread, "op".into(), 0, body)
                .unwrap_err()
        };
        assert_eq!(
            attempt(&agent, secret.clone()).code,
            ErrorCode::PermissionDenied
        );
        let rejected = attempt(&human, secret.clone());
        assert_eq!(rejected.code, ErrorCode::InvalidRequest);
        assert_eq!(rejected.message, "reminder contains a secret");
        assert!(!rejected.message.contains(&secret));
        // No SQLite archive projection: the sidebar wins immediately.
        doc.sidebar.set_family_archived(&t, true, 1).unwrap();
        store.write(&store.lock().unwrap(), &doc).unwrap();
        let archived = attempt(&human, "normal".into());
        assert_eq!(archived.code, ErrorCode::Conflict);
        let conn = rusqlite::Connection::open(config.db_path).unwrap();
        for table in ["reminders", "lane_notifications"] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
    }
}
