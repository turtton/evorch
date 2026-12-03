//! Human scheduling operations, distinct from model tools.
use super::*;
use runtime::lane_delivery::LaneDeliveryHost;
use storage::reminders::{NewReminder, Reminder, ReminderCreator, ReminderTime};
use workbench_protocol::{envelope::Actor, ids::ProjectId};

impl CommandHost {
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
        let reminder = result?;
        self.reminder_changed(&reminder);
        Ok((reminder, now))
    }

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
        let reminder = self
            .service
            .reminder_writer()
            .ok_or_else(unavailable)?
            .cancel_reminder(current, thread.to_string(), id, true)
            .map_err(storage_error)?;
        drop(_sidebar);
        self.reminder_changed(&reminder);
        Ok(reminder)
    }

    fn reminder_changed(&self, reminder: &Reminder) {
        self.service.runtime().event_bus().emit(
            storage::reminders::ReminderChange {
                thread_id: reminder.thread_id.clone(),
                id: reminder.id.clone(),
                revision: reminder.revision,
            }
            .event(),
        );
    }

    pub(super) fn list_reminders(
        &self,
        query: &workbench_protocol::conversation::ListReminders,
    ) -> Result<workbench_protocol::conversation::ReminderPage, WorkbenchError> {
        use crate::queries::reminders as view;
        use workbench_protocol::{conversation::*, ids::PageCursor, views::Page};
        self.project_root(&query.project)?;
        let runtime = self.service.runtime();
        let sidebar = self.sidebar_archive_reader().ok_or_else(unavailable)?;
        let thread = query.thread.as_str();
        let (project, archived) = runtime
            .with_storage_reader(|db| Ok(sidebar.reminder_thread(db, thread)))
            .map_err(storage_error)?
            .flatten()
            .ok_or_else(|| error(ErrorCode::NotFound, "conversation not found in project"))?;
        if project != query.project.as_str() {
            return Err(error(
                ErrorCode::NotFound,
                "conversation not found in project",
            ));
        }
        let host = self.service.lane_delivery_host();
        // This is the read-only binding lookup, not `resolve`/`wake_chat`.
        let can_schedule = !archived
            && host.reminder_thread(thread, false).is_ok_and(|observed| {
                observed.project_id == project
                    && !observed.archived
                    && runtime.reminder_general_root(thread, &observed.owner) == Ok(true)
            });
        let scope = crate::queries::revision(&(&query.project, &query.thread, query.status));
        let bad_cursor = || error(ErrorCode::InvalidRequest, "invalid reminder page cursor");
        let after = query
            .page
            .cursor
            .as_ref()
            .map(|cursor| {
                let mut parts = cursor.as_str().splitn(3, ':');
                let prefix = parts.next().ok_or_else(bad_cursor)?;
                if prefix.parse::<u64>().ok() != Some(scope.get()) {
                    return Err(bad_cursor());
                }
                let time = parts
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(bad_cursor)?;
                let id = parts
                    .next()
                    .filter(|id| view::id(id).is_ok())
                    .ok_or_else(bad_cursor)?;
                Ok((time, id))
            })
            .transpose()?;
        let limit = query.page.limit.clamp(1, 20);
        let ids = [thread.to_owned()];
        let (counts, mut rows) = runtime
            .with_storage_reader(|db| {
                Ok((
                    db.reminder_counts(&ids)?.remove(thread).unwrap_or_default(),
                    db.reminder_page(
                        &project,
                        thread,
                        query.status == ReminderListStatus::Active,
                        after,
                        limit + 1,
                    )?,
                ))
            })
            .map_err(storage_error)?
            .ok_or_else(unavailable)?;
        let summary = view::summary(&counts, archived, can_schedule);
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let next_cursor = rows
            .last()
            .filter(|_| more)
            .map(|r| PageCursor::new(format!("{scope}:{}:{}", r.due_at_ns, r.id)))
            .transpose()
            .map_err(|_| unavailable())?;
        let items = rows
            .iter()
            .map(|r| view::view(r, summary.held, &project))
            .collect::<Result<Vec<_>, _>>()?;
        let snapshot_revision = crate::queries::revision(&(&summary, &items));
        Ok(ReminderPage {
            summary,
            reminders: Page {
                items,
                next_cursor,
                snapshot_revision,
            },
        })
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

    #[test]
    fn scheduled_reminder_project_change_exposes_reason_without_previous_project_text() {
        use workbench_protocol::conversation as wire;
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("store.db"),
            ..Default::default()
        };
        let db = storage::Database::open(&config).unwrap();
        let conn = rusqlite::Connection::open(&config.db_path).unwrap();
        for (id, project, thread, state, failure) in [
            ("moved", "old", "thread", "failed", Some("project_changed")),
            ("another", "old", "other", "failed", Some("project_changed")),
            ("cancelled", "old", "thread", "cancelled", None),
        ] {
            conn.execute(
                "INSERT INTO reminders(id, project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,failure_code,revision)
                 VALUES (?1,?2,?3,0,300000000000,'previous project text','human',?1,'{\"absolute\":300000000000}',?4,?5,3)",
                rusqlite::params![id, project, thread, state, failure],
            ).unwrap();
        }
        assert!(
            db.reminder_page("current", "thread", true, None, 10)
                .unwrap()
                .is_empty()
        );
        let history = db
            .reminder_page("current", "thread", false, None, 10)
            .unwrap();
        assert_eq!(history.len(), 1);
        let view = crate::queries::reminders::view(&history[0], None, "current").unwrap();
        assert_eq!(view.id.as_str(), "moved");
        assert_eq!(view.state, wire::ReminderState::Failed);
        assert_eq!(view.failure, Some(wire::ReminderFailure::ProjectChanged));
        assert!(!view.body.contains("previous project text"));
    }
}
