//! Human scheduling operations, distinct from model tools.
use super::*;
use runtime::lane_delivery::LaneDeliveryHost;
use storage::reminders::{
    NewReminder, NewReminderSeries, Reminder, ReminderCreator, ReminderEnd, ReminderPattern,
    ReminderSchedule, ReminderTime,
};
use workbench_protocol::{
    conversation::{ReminderEnd as WireEnd, ReminderTiming},
    envelope::Actor,
    ids::ProjectId,
};

impl CommandHost {
    pub(crate) fn schedule_human_reminder(
        &self,
        provenance: &Provenance,
        project: &ProjectId,
        thread: &ThreadId,
        operation: String,
        timing: ReminderTiming,
        body: String,
    ) -> Result<(Reminder, i64), WorkbenchError> {
        require_human(provenance)?;
        let timing = store_timing(timing)?;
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
        let now = host.now_ns();
        let writer = self.service.reminder_writer().ok_or_else(unavailable)?;
        let result = match timing {
            Timing::Once(time) => writer.create_reminder(
                NewReminder {
                    project_id: observed.project_id,
                    thread_id: thread.to_owned(),
                    creator: ReminderCreator::Human,
                    creation_key: operation,
                    time,
                    body,
                },
                now,
                observed.fence,
            ),
            Timing::Repeat {
                pattern,
                timezone,
                end,
            } => writer.create_reminder_series(
                NewReminderSeries {
                    project_id: observed.project_id,
                    thread_id: thread.to_owned(),
                    creator: ReminderCreator::Human,
                    creation_key: operation,
                    body,
                    pattern,
                    timezone,
                    host_zone: host.host_zone(),
                    end,
                },
                now,
                observed.fence,
            ),
        }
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
            default_zone: view::default_zone(host.host_zone().as_deref()),
            reminders: Page {
                items,
                next_cursor,
                snapshot_revision,
            },
        })
    }

    /// One registration of this thread, read for re-registering. It changes nothing: the
    /// original stays as it is until the person's own cancel and registration.
    pub(super) fn reminder_template(
        &self,
        query: &workbench_protocol::conversation::GetReminderTemplate,
    ) -> Result<workbench_protocol::conversation::ReminderTemplate, WorkbenchError> {
        self.project_root(&query.project)?;
        let runtime = self.service.runtime();
        let sidebar = self.sidebar_archive_reader().ok_or_else(unavailable)?;
        let thread = query.thread.as_str();
        let not_found = || error(ErrorCode::NotFound, "reminder or conversation not found");
        let (project, _) = runtime
            .with_storage_reader(|db| Ok(sidebar.reminder_thread(db, thread)))
            .map_err(storage_error)?
            .flatten()
            .ok_or_else(not_found)?;
        if project != query.project.as_str() {
            return Err(not_found());
        }
        let found = runtime
            .with_storage_reader(|db| db.reminder_template(&project, thread, query.id.as_str()))
            .map_err(storage_error)?
            .ok_or_else(unavailable)?
            .ok_or_else(not_found)?;
        crate::queries::reminders::template(&found)
    }

    /// What registering a recurring reminder now would register, read without registering
    /// anything. The rules are the registration's own, and the question is answered only for
    /// a conversation of this project.
    pub(super) fn preview_reminder_schedule(
        &self,
        query: &workbench_protocol::conversation::PreviewReminderSchedule,
    ) -> Result<workbench_protocol::conversation::ReminderSchedulePreview, WorkbenchError> {
        use workbench_protocol::conversation::{
            MAX_REMINDER_PREVIEW_UPCOMING, ReminderSchedulePreview as Preview,
        };
        self.project_root(&query.project)?;
        let runtime = self.service.runtime();
        let sidebar = self.sidebar_archive_reader().ok_or_else(unavailable)?;
        let thread = query.thread.as_str();
        let not_found = || error(ErrorCode::NotFound, "conversation not found in project");
        let (project, _) = runtime
            .with_storage_reader(|db| Ok(sidebar.reminder_thread(db, thread)))
            .map_err(storage_error)?
            .flatten()
            .ok_or_else(not_found)?;
        if project != query.project.as_str() {
            return Err(not_found());
        }
        let invalid = |code: &str, message: String| Preview::Invalid {
            code: code.to_owned(),
            message,
        };
        let pattern = match ReminderPattern::parse(&query.rule) {
            Ok(pattern) => pattern,
            Err(reason) => return Ok(invalid("invalid_rule", reason.to_string())),
        };
        let end = match query.end {
            WireEnd::Count { count } => ReminderEnd::Count(count),
            WireEnd::Until { until } => {
                let ns = i64::try_from(until.get())
                    .ok()
                    .and_then(|ms| ms.checked_mul(1_000_000));
                match ns {
                    Some(ns) => ReminderEnd::UntilNs(ns),
                    None => {
                        return Ok(invalid(
                            "schedule_overflow",
                            "the end time is out of range".to_owned(),
                        ));
                    }
                }
            }
        };
        let host = self.service.lane_delivery_host();
        let now = host.now_ns();
        let planned = ReminderSchedule::resolve(
            pattern,
            query.timezone.as_deref(),
            host.host_zone().as_deref(),
            end,
        )
        .and_then(|schedule| schedule.plan(now).map(|plan| (schedule, plan)));
        let (schedule, plan) = match planned {
            Ok(planned) => planned,
            Err(reason) => return Ok(invalid(reason.code(), reason.to_string())),
        };
        let millis = |ns: i64| {
            u64::try_from(ns / 1_000_000)
                .map(workbench_protocol::wire::UnixMillis)
                .map_err(|_| error(ErrorCode::InvalidRequest, "reminder time is out of range"))
        };
        // The first occurrences follow from the first one; each `aggregate` at its own time
        // consumes only that occurrence and names the next.
        let mut upcoming = vec![millis(plan.first_due_ns)?];
        let (mut index, mut due) = (1u32, plan.first_due_ns);
        while upcoming.len() < MAX_REMINDER_PREVIEW_UPCOMING && index < plan.occurrences {
            let Some(next) = schedule
                .aggregate(index, due, due)
                .ok()
                .and_then(|step| step.next)
            else {
                break;
            };
            (index, due) = (next.index, next.due_ns);
            upcoming.push(millis(due)?);
        }
        let zone = schedule.zone();
        Ok(Preview::Valid {
            rule: schedule.pattern().to_string(),
            timezone: zone.map(|zone| zone.name().to_owned()),
            zone_origin: zone.map(|zone| crate::queries::reminders::zone_origin(zone.origin)),
            occurrences: plan.occurrences,
            upcoming,
            last: millis(plan.last_due_ns)?,
            now: millis(now)?,
        })
    }
}

enum Timing {
    Once(ReminderTime),
    Repeat {
        pattern: ReminderPattern,
        timezone: Option<String>,
        end: ReminderEnd,
    },
}

/// The wire timing as the writer takes it. A rule that does not parse is an invalid
/// request that names a correct example; milliseconds that overflow nanoseconds are
/// out of range.
fn store_timing(timing: ReminderTiming) -> Result<Timing, WorkbenchError> {
    let nanos = |ms: u64, what: &str| {
        i64::try_from(ms)
            .ok()
            .and_then(|ms| ms.checked_mul(1_000_000))
            .ok_or_else(|| error(ErrorCode::InvalidRequest, what))
    };
    Ok(match timing {
        ReminderTiming::Once { due_at } => Timing::Once(ReminderTime::Absolute(nanos(
            due_at.get(),
            "reminder deadline is out of range",
        )?)),
        ReminderTiming::Repeat {
            rule,
            timezone,
            end,
        } => Timing::Repeat {
            pattern: ReminderPattern::parse(&rule)
                .map_err(|reason| error(ErrorCode::InvalidRequest, &reason.to_string()))?,
            timezone,
            end: match end {
                WireEnd::Count { count } => ReminderEnd::Count(count),
                WireEnd::Until { until } => {
                    ReminderEnd::UntilNs(nanos(until.get(), "reminder end time is out of range")?)
                }
            },
        },
    })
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
        StorageError::ReminderRejected("schedule_no_occurrence") => error(
            ErrorCode::InvalidRequest,
            "no occurrence falls inside the requested range",
        ),
        StorageError::ReminderRejected("schedule_too_many_occurrences") => error(
            ErrorCode::InvalidRequest,
            "a recurring reminder has at most 30 scheduled occurrences",
        ),
        StorageError::ReminderRejected("schedule_beyond_horizon") => error(
            ErrorCode::InvalidRequest,
            "the last occurrence must be within 180 days from now",
        ),
        StorageError::ReminderRejected("invalid_zone") => error(
            ErrorCode::InvalidRequest,
            "the time zone is not an IANA zone name, for example Asia/Tokyo",
        ),
        StorageError::ReminderRejected("zone_not_applicable") => error(
            ErrorCode::InvalidRequest,
            "a time zone only applies to weekday rules, not to `every N` intervals",
        ),
        StorageError::ReminderRejected("schedule_overflow") => {
            error(ErrorCode::InvalidRequest, "reminder time is out of range")
        }
        StorageError::ReminderRejected("invalid_schedule") => {
            error(ErrorCode::InvalidRequest, "the recurring rule is not valid")
        }
        StorageError::ReminderRejected("invalid_recurrence") => error(
            ErrorCode::Conflict,
            storage::reminders::INVALID_REMINDER_DATA,
        ),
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

    struct Rig {
        _storage: storage::Storage,
        dir: tempfile::TempDir,
        config: storage::StorageConfig,
        store: workspace_state::SidebarStore,
        doc: workspace_state::SidebarDocument,
        host: CommandHost,
        project: ProjectId,
        /// A second project of the same host that owns no conversation of this rig yet.
        other: ProjectId,
        thread: ThreadId,
        human: Provenance,
        agent: Provenance,
    }

    /// A host over a real runtime and storage with one Orchestrator conversation `t` in
    /// project `p`. `zone` is what the host reports as its own time zone.
    async fn rig(zone: Option<&'static str>) -> Rig {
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
        let other = ProjectId::new("q").unwrap();
        let other_dir = dir.path().join("q");
        std::fs::create_dir(&other_dir).unwrap();
        doc.sidebar.add_project(p.clone(), "p", dir.path()).unwrap();
        doc.sidebar
            .add_project(workspace_state::ProjectId::new("q"), "q", &other_dir)
            .unwrap();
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
        projects.insert(&other, other_dir);
        let mut service = CommandService::new(runtime, tokio::runtime::Handle::current())
            .with_reminder_writer(writer.clone())
            .with_sidebar_path(store.path().to_path_buf())
            .with_host_zone(move || zone.map(str::to_owned));
        service.bindings.chat_runs.insert("t".into(), root);
        service.publish_lane_bindings();
        let area = WorkspaceArea::with_store(store.clone(), None, vec![], None, |_| false);
        let host = CommandHost::new(service)
            .with_projects(projects)
            .with_areas(Areas {
                workspace: area,
                ..Default::default()
            });
        Rig {
            _storage: storage,
            human: Provenance::human(Surface::Desktop, ClientId::new("fixture").unwrap()),
            agent: Provenance::agent(
                workbench_protocol::ids::RunId::new(root.to_string()).unwrap(),
            ),
            dir,
            config,
            store,
            doc,
            host,
            project,
            other,
            thread,
        }
    }

    impl Rig {
        fn schedule(
            &self,
            operation: &str,
            timing: ReminderTiming,
            body: &str,
        ) -> Result<(Reminder, i64), WorkbenchError> {
            self.host.schedule_human_reminder(
                &self.human,
                &self.project,
                &self.thread,
                operation.into(),
                timing,
                body.into(),
            )
        }

        fn repeat(rule: &str, timezone: Option<&str>, count: u32) -> ReminderTiming {
            ReminderTiming::Repeat {
                rule: rule.into(),
                timezone: timezone.map(str::to_owned),
                end: WireEnd::Count { count },
            }
        }

        fn list(
            &self,
            status: workbench_protocol::conversation::ReminderListStatus,
        ) -> workbench_protocol::conversation::ReminderPage {
            self.host
                .list_reminders(&workbench_protocol::conversation::ListReminders {
                    project: self.project.clone(),
                    thread: self.thread.clone(),
                    status,
                    page: Default::default(),
                })
                .unwrap()
        }

        fn template(
            &self,
            id: &str,
        ) -> Result<workbench_protocol::conversation::ReminderTemplate, WorkbenchError> {
            self.host
                .reminder_template(&workbench_protocol::conversation::GetReminderTemplate {
                    project: self.project.clone(),
                    thread: self.thread.clone(),
                    id: workbench_protocol::ids::ReminderId::new(id).unwrap(),
                })
        }

        fn sql(&self) -> rusqlite::Connection {
            rusqlite::Connection::open(&self.config.db_path).unwrap()
        }
    }

    #[tokio::test]
    async fn scheduled_reminder_ingress_refuses_agent_secret_and_effectively_archived_thread() {
        let mut r = rig(Some("UTC")).await;
        let secret = format!("key {}{}", "AKIA", "IOSFODNN7EXAMPLE");
        let once = ReminderTiming::Once {
            due_at: workbench_protocol::wire::UnixMillis(0),
        };
        let attempt = |r: &Rig, author: &Provenance, body: &str| {
            r.host
                .schedule_human_reminder(
                    author,
                    &r.project,
                    &r.thread,
                    "op".into(),
                    once.clone(),
                    body.into(),
                )
                .unwrap_err()
        };
        assert_eq!(
            attempt(&r, &r.agent, &secret).code,
            ErrorCode::PermissionDenied
        );
        let rejected = attempt(&r, &r.human, &secret);
        assert_eq!(rejected.code, ErrorCode::InvalidRequest);
        assert_eq!(rejected.message, "reminder contains a secret");
        assert!(!rejected.message.contains(&secret));
        // No SQLite archive projection: the sidebar wins immediately.
        let t = workspace_state::ThreadId::new("t");
        r.doc.sidebar.set_family_archived(&t, true, 1).unwrap();
        r.store.write(&r.store.lock().unwrap(), &r.doc).unwrap();
        let archived = attempt(&r, &r.human, "normal");
        assert_eq!(archived.code, ErrorCode::Conflict);
        let conn = r.sql();
        for table in ["reminders", "lane_notifications"] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
        drop(r.dir);
    }

    #[tokio::test]
    async fn a_person_registers_lists_and_cancels_a_series_in_the_core_hosts_zone() {
        use workbench_protocol::conversation as wire;
        let r = rig(Some("Asia/Tokyo")).await;
        let (series, _) = r
            .schedule(
                "op-series",
                Rig::repeat("0 9 * * 1-5", None, 5),
                "weekday check",
            )
            .unwrap();
        let Some(storage::reminders::ReminderSeries::Valid(row)) = &series.series else {
            panic!("a readable series")
        };
        let zone = row.schedule.zone().unwrap();
        assert_eq!(
            (zone.name(), zone.origin),
            ("Asia/Tokyo", storage::reminders::ZoneOrigin::Host)
        );
        assert_eq!(row.schedule.pattern().to_string(), "Mon-Fri 09:00");
        // The same request again is the original registration.
        let (again, _) = r
            .schedule(
                "op-series",
                Rig::repeat("0 9 * * 1-5", None, 5),
                "weekday check",
            )
            .unwrap();
        assert_eq!(again.id, series.id);

        let page = r.list(wire::ReminderListStatus::Active);
        assert_eq!(
            page.default_zone,
            wire::ReminderDefaultZone {
                name: "Asia/Tokyo".into(),
                origin: wire::ReminderZoneOrigin::Host
            }
        );
        let [item] = page.reminders.items.as_slice() else {
            panic!("one open row")
        };
        assert_eq!(item.management_id.as_str(), series.id);
        assert_eq!(
            item.repeat,
            Some(wire::ReminderRepeatView::Valid {
                rule: "Mon-Fri 09:00".into(),
                timezone: Some("Asia/Tokyo".into()),
                zone_origin: Some(wire::ReminderZoneOrigin::Host),
                end: wire::ReminderEnd::Count { count: 5 },
                occurrence: 1,
            })
        );
        assert_eq!(item.body, "weekday check");

        let cancelled = r
            .host
            .cancel_human_reminder(&r.human, &r.project, &r.thread, series.id.clone())
            .unwrap();
        assert_eq!(
            cancelled.state,
            storage::reminders::ReminderState::Cancelled
        );
        assert!(
            r.list(wire::ReminderListStatus::Active)
                .reminders
                .items
                .is_empty()
        );
    }

    #[tokio::test]
    async fn without_a_readable_host_zone_a_weekday_rule_uses_utc_and_the_list_says_so() {
        use workbench_protocol::conversation as wire;
        for zone in [None, Some("Not/AZone")] {
            let r = rig(zone).await;
            let expected = wire::ReminderDefaultZone {
                name: "UTC".into(),
                origin: wire::ReminderZoneOrigin::UtcFallback,
            };
            // Even with no reminder yet, the form's basis is already the fallback.
            assert_eq!(
                r.list(wire::ReminderListStatus::Active).default_zone,
                expected
            );
            let (series, _) = r
                .schedule("op", Rig::repeat("daily 09:00", None, 2), "x")
                .unwrap();
            let view = crate::queries::reminders::view(&series, None, "p").unwrap();
            assert_eq!(
                view.repeat,
                Some(wire::ReminderRepeatView::Valid {
                    rule: "daily 09:00".into(),
                    timezone: Some("UTC".into()),
                    zone_origin: Some(wire::ReminderZoneOrigin::UtcFallback),
                    end: wire::ReminderEnd::Count { count: 2 },
                    occurrence: 1,
                })
            );
            // A zone the person names is never replaced by the fallback.
            let invalid = r
                .schedule("op2", Rig::repeat("daily 09:00", Some("Mars/Base"), 2), "x")
                .unwrap_err();
            assert_eq!(invalid.code, ErrorCode::InvalidRequest);
        }
    }

    #[tokio::test]
    async fn a_malformed_rule_or_end_is_an_invalid_request_that_registers_nothing() {
        let r = rig(Some("UTC")).await;
        for (timing, hint) in [
            (Rig::repeat("*/5 * * * *", None, 3), "0 9 * * 1-5"),
            (Rig::repeat("every 30m", None, 3), "every 1h"),
            (Rig::repeat("every 3h", Some("UTC"), 3), "weekday"),
            (Rig::repeat("every 3h", None, 0), "occurrence"),
            (Rig::repeat("every 3h", None, 31), "30"),
            (Rig::repeat("every 7d", None, 30), "180"),
        ] {
            let error = r.schedule("op", timing, "x").unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest);
            assert!(error.message.contains(hint), "{hint}: {}", error.message);
        }
        let overflow = r
            .schedule(
                "op",
                ReminderTiming::Repeat {
                    rule: "every 3h".into(),
                    timezone: None,
                    end: WireEnd::Until {
                        until: workbench_protocol::wire::UnixMillis(u64::MAX),
                    },
                },
                "x",
            )
            .unwrap_err();
        assert_eq!(overflow.code, ErrorCode::InvalidRequest);
        let count: i64 = r
            .sql()
            .query_row("SELECT COUNT(*) FROM reminders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn an_unreadable_row_is_listed_as_invalid_data_and_cannot_be_re_registered() {
        use workbench_protocol::conversation as wire;
        let r = rig(Some("UTC")).await;
        let (good, _) = r
            .schedule(
                "once",
                ReminderTiming::Once {
                    due_at: workbench_protocol::wire::UnixMillis(
                        u64::try_from(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_millis(),
                        )
                        .unwrap()
                            + 3_600_000,
                    ),
                },
                "fine",
            )
            .unwrap();
        let (bad, _) = r
            .schedule("series", Rig::repeat("every 3h", None, 3), "rule text")
            .unwrap();
        r.sql()
            .execute(
                "UPDATE reminders SET recurrence='not json' WHERE id=?1",
                [&bad.id],
            )
            .unwrap();
        let page = r.list(wire::ReminderListStatus::Active);
        assert_eq!(
            page.reminders.items.len(),
            2,
            "the row does not fail the page"
        );
        let invalid = page
            .reminders
            .items
            .iter()
            .find(|item| item.id.as_str() == bad.id)
            .unwrap();
        assert_eq!(invalid.body, "Invalid reminder data");
        assert_eq!(invalid.repeat, Some(wire::ReminderRepeatView::Invalid));
        let fine = page
            .reminders
            .items
            .iter()
            .find(|item| item.id.as_str() == good.id)
            .unwrap();
        assert_eq!(fine.body, "fine");
        assert_eq!(fine.repeat, None);
        let refused = r.template(&bad.id).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Conflict);
        assert_eq!(refused.message, "Invalid reminder data");
        assert!(
            r.template(&good.id).is_ok(),
            "an ordinary row is unaffected"
        );
    }

    #[tokio::test]
    async fn a_template_is_read_only_and_stays_inside_the_threads_current_project() {
        use workbench_protocol::conversation as wire;
        let mut r = rig(Some("Asia/Tokyo")).await;
        let (series, _) = r
            .schedule(
                "series",
                Rig::repeat("Mon,Wed 09:00", None, 4),
                "weekly note",
            )
            .unwrap();
        let before: Vec<(String, i64)> = r
            .sql()
            .prepare("SELECT id,revision FROM reminders ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let template = r.template(&series.id).unwrap();
        assert_eq!(template.id.as_str(), series.id);
        assert!(template.active);
        assert_eq!(template.creator, wire::ReminderCreator::Human);
        assert_eq!(template.body, "weekly note");
        assert_eq!(
            template.timing,
            ReminderTiming::Repeat {
                rule: "Mon,Wed 09:00".into(),
                timezone: Some("Asia/Tokyo".into()),
                end: WireEnd::Count { count: 4 },
            }
        );
        assert_eq!(template.zone_origin, Some(wire::ReminderZoneOrigin::Host));
        let after: Vec<(String, i64)> = r
            .sql()
            .prepare("SELECT id,revision FROM reminders ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(after, before, "asking for a template changes nothing");

        // Another thread, a later delivery row and an unknown id are not registrations here.
        let elsewhere = r.host.reminder_template(&wire::GetReminderTemplate {
            project: r.project.clone(),
            thread: ThreadId::new("no-such-thread").unwrap(),
            id: workbench_protocol::ids::ReminderId::new(&series.id).unwrap(),
        });
        assert_eq!(elsewhere.unwrap_err().code, ErrorCode::NotFound);
        assert_eq!(
            r.template("no-such-id").unwrap_err().code,
            ErrorCode::NotFound
        );
        assert_eq!(
            r.template(&format!("{}-2", series.id)).unwrap_err().code,
            ErrorCode::NotFound
        );
        // Both projects are served by this host. Project B does not get project A's
        // registration through A's conversation, and a missing reminder is the same answer.
        let ask = |r: &Rig, project: &ProjectId| {
            r.host.reminder_template(&wire::GetReminderTemplate {
                project: project.clone(),
                thread: r.thread.clone(),
                id: workbench_protocol::ids::ReminderId::new(&series.id).unwrap(),
            })
        };
        assert!(ask(&r, &r.project).is_ok());
        let from_other = ask(&r, &r.other).unwrap_err();
        assert_eq!(from_other.code, ErrorCode::NotFound);
        // A project this host does not serve is refused before anything is read.
        assert!(ask(&r, &ProjectId::new("unserved").unwrap()).is_err());

        // The conversation moves to project B in the sidebar while its reminder rows stay
        // project A's. Neither the old project nor the current one is served the text or the
        // rule.
        r.doc.sidebar.threads[0].project_id = workspace_state::ProjectId::new("q");
        r.store.write(&r.store.lock().unwrap(), &r.doc).unwrap();
        for project in [&r.project, &r.other] {
            let refused = ask(&r, project).unwrap_err();
            assert_eq!(refused.code, ErrorCode::NotFound, "{project:?}");
            let shown = format!("{refused:?}");
            assert!(
                !shown.contains("weekly note") && !shown.contains("Mon,Wed"),
                "{shown}"
            );
        }
    }

    #[tokio::test]
    async fn a_schedule_preview_applies_the_registrations_rules_and_changes_nothing() {
        use workbench_protocol::conversation as wire;
        let r = rig(Some("Asia/Tokyo")).await;
        let ask = |r: &Rig, rule: &str, zone: Option<&str>, end: WireEnd| {
            r.host
                .preview_reminder_schedule(&wire::PreviewReminderSchedule {
                    project: r.project.clone(),
                    thread: r.thread.clone(),
                    rule: rule.into(),
                    timezone: zone.map(str::to_owned),
                    end,
                })
        };
        let count = |n| WireEnd::Count { count: n };
        let wire::ReminderSchedulePreview::Valid {
            rule,
            timezone,
            zone_origin,
            occurrences,
            upcoming,
            last,
            now,
        } = ask(&r, "0 9 * * 1-5", None, count(5)).unwrap()
        else {
            panic!("a rule the registration accepts")
        };
        // The cron form is read as the weekday rule it stands for, in the core host's zone.
        assert_eq!(rule, "Mon-Fri 09:00");
        assert_eq!(timezone.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(zone_origin, Some(wire::ReminderZoneOrigin::Host));
        assert_eq!((occurrences, upcoming.len()), (5, 3));
        assert!(upcoming.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(upcoming[0] > now && last >= upcoming[2]);
        // A registration with the same input registers what was shown.
        let (series, _) = r
            .schedule("op", Rig::repeat("0 9 * * 1-5", None, 5), "weekday check")
            .unwrap();
        assert_eq!(
            series.due_at_ns / 1_000_000,
            i64::try_from(upcoming[0].get()).unwrap()
        );
        let Some(storage::reminders::ReminderSeries::Valid(row)) = &series.series else {
            panic!("a readable series")
        };
        let planned = row.schedule.plan(series.created_at_ns).unwrap();
        assert_eq!(planned.occurrences, occurrences);
        assert_eq!(
            planned.last_due_ns / 1_000_000,
            i64::try_from(last.get()).unwrap()
        );

        // The registration's own refusals come back as a message to correct.
        for (rule, zone, end, code) in [
            ("every 30m", None, count(3), "invalid_rule"),
            ("*/5 9 * * *", None, count(3), "invalid_rule"),
            ("every 2h", None, count(31), "schedule_too_many_occurrences"),
            ("every 2h", None, count(0), "schedule_no_occurrence"),
            ("Mon 09:00", Some("Nowhere/City"), count(3), "invalid_zone"),
            ("every 2h", Some("UTC"), count(3), "zone_not_applicable"),
            ("every 7d", None, count(30), "schedule_beyond_horizon"),
            (
                "every 2h",
                None,
                WireEnd::Until {
                    until: workbench_protocol::wire::UnixMillis(1),
                },
                "schedule_no_occurrence",
            ),
        ] {
            let wire::ReminderSchedulePreview::Invalid { code: got, message } =
                ask(&r, rule, zone, end).unwrap()
            else {
                panic!("{rule} {zone:?} is refused by a registration")
            };
            assert_eq!(got, code, "{rule} {message}");
            assert!(!message.is_empty());
            // A registration says no to the same input.
            let timing = ReminderTiming::Repeat {
                rule: rule.into(),
                timezone: zone.map(str::to_owned),
                end,
            };
            assert!(r.schedule(&format!("refused-{rule}"), timing, "x").is_err());
        }

        // Another project, an unserved project and another thread are refused.
        for (project, thread, code) in [
            (&r.other, &r.thread, ErrorCode::NotFound),
            (
                &r.project,
                &ThreadId::new("no-such-thread").unwrap(),
                ErrorCode::NotFound,
            ),
        ] {
            let refused = r
                .host
                .preview_reminder_schedule(&wire::PreviewReminderSchedule {
                    project: project.clone(),
                    thread: thread.clone(),
                    rule: "every 3h".into(),
                    timezone: None,
                    end: count(3),
                })
                .unwrap_err();
            assert_eq!(refused.code, code);
        }
        assert!(
            r.host
                .preview_reminder_schedule(&wire::PreviewReminderSchedule {
                    project: ProjectId::new("unserved").unwrap(),
                    thread: r.thread.clone(),
                    rule: "every 3h".into(),
                    timezone: None,
                    end: count(3),
                })
                .is_err()
        );

        // Only the one registration above is stored: no preview left a row or a notification.
        let conn = r.sql();
        for (table, expected) in [("reminders", 1), ("lane_notifications", 0)] {
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(rows, expected, "{table}");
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
