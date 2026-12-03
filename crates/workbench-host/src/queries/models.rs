use super::{protected_text, revision};
use event_bus::{AgentRunPhase, UserQuestion};
use runtime::AgentRuntime;
use sandbox::approval::{ApprovalSnapshot, ApprovalState as RegistryState};
use std::{collections::BTreeMap, path::PathBuf};
use workbench_protocol::{
    envelope::{Actor, Provenance, Surface},
    handshake::{ActivityCounts, CoreState, CoreStatus},
    ids::*,
    limits::MAX_QUESTION_TITLE_BYTES,
    views::*,
    wire::*,
};

#[derive(Clone, Default)]
pub(crate) struct Models {
    pub projects: BTreeMap<String, ProjectSummary>,
    pub threads: BTreeMap<String, ThreadView>,
    pub runs: BTreeMap<String, RunSummary>,
    pub questions: BTreeMap<String, QuestionView>,
    pub approvals: BTreeMap<String, ApprovalView>,
    pub receipts: BTreeMap<String, InputReceipt>,
}
impl Models {
    pub fn status(&self) -> CoreStatus {
        CoreStatus {
            state: CoreState::Ready,
            retention_reasons: vec![],
            running: ActivityCounts {
                turns: self
                    .runs
                    .values()
                    .filter(|r| r.phase == RunPhase::Running)
                    .count() as u32,
                ..Default::default()
            },
        }
    }
}
/// The reason a live run waits, carried from the runtime's typed cause. `None` unless the run is
/// still `Waiting` for one of the two causes the user sees apart.
pub(crate) fn waiting_kind(agent: &runtime::AgentSummary) -> Option<RunWaitingKind> {
    agent.waiting.map(|waiting| match waiting {
        runtime::WaitingObservation::TurnCompleted => RunWaitingKind::TurnCompleted,
        runtime::WaitingObservation::BlockingQuestions => RunWaitingKind::BlockingQuestions,
    })
}
pub(crate) fn phase(phase: AgentRunPhase) -> RunPhase {
    match phase {
        AgentRunPhase::Pending => RunPhase::Pending,
        AgentRunPhase::Running => RunPhase::Running,
        AgentRunPhase::Waiting => RunPhase::WaitingForUser,
        AgentRunPhase::Stopped => RunPhase::Cancelled,
        AgentRunPhase::Done => RunPhase::Done,
        AgentRunPhase::Error => RunPhase::Failed,
    }
}
fn saved_phase(value: &str) -> RunPhase {
    match value.to_ascii_lowercase().as_str() {
        "pending" => RunPhase::Pending,
        "running" => RunPhase::Running,
        "waiting" => RunPhase::WaitingForUser,
        "done" => RunPhase::Done,
        "stopped" => RunPhase::Cancelled,
        _ => RunPhase::Failed,
    }
}
pub(crate) fn collect(
    runtime: &AgentRuntime,
    reader: Option<&storage::Database>,
    projects: &[(ProjectId, PathBuf)],
    names: &BTreeMap<String, String>,
    reminder_archive: Option<&crate::areas::workspace::SidebarArchiveReader>,
) -> Result<Models, storage::StorageError> {
    let mut m = Models::default();
    let live = runtime.list_agents();
    // Each query finishes its own read. Do not wrap the full collection in a
    // transaction: an old WAL snapshot can block the writer's FULL checkpoint.
    let mut read = |db: &storage::Database| {
        let archived = reminder_archive.and_then(|reader| reader.effective_archived(db).ok());
        for (project, root) in projects {
            let mut cursor = None;
            loop {
                let page = db.threads_in_project(&root.to_string_lossy(), cursor.as_ref(), 200)?;
                let page_ids: Vec<String> = page
                    .threads
                    .iter()
                    .map(|row| row.thread_id.clone())
                    .collect();
                let plan_counts = db.conversation_plan_leaf_counts(&page_ids)?;
                let reminder_counts = db.reminder_counts(&page_ids)?;
                for row in page.threads {
                    let Some(project_id) = row
                        .project_id
                        .as_deref()
                        .filter(|id| *id == project.as_str())
                        .or(Some(project.as_str()))
                    else {
                        continue;
                    };
                    let Ok(id) = ThreadId::new(&row.thread_id) else {
                        continue;
                    };
                    let lane = db.lane_by_thread(&row.thread_id)?;
                    let lead_thread = lane
                        .as_ref()
                        .and_then(|l| l.lead_thread_id.as_deref())
                        .and_then(|id| ThreadId::new(id).ok());
                    let is_lane = crate::lane::belongs_to_lane(lane.is_some(), row.lineage_kind);
                    let branch_origin = (|| {
                        if row.lineage_kind != Some(storage::threads::ThreadLineageKind::Fork)
                            || is_lane
                            || row.escalation_source_run_id.is_some()
                        {
                            return None;
                        }
                        let context_len = row.fork_point_context_len.filter(|count| *count > 0)?;
                        Some(BranchOrigin {
                            parent_thread: ThreadId::new(row.parent_thread_id.as_deref()?).ok()?,
                            point: workbench_protocol::commands::ForkSeed {
                                source_run_id: RunId::new(row.fork_point_run_id.as_deref()?)
                                    .ok()?,
                                context_len: MessageCount(context_len),
                            },
                        })
                    })();
                    let mut summary = ThreadSummary {
                        id,
                        project: ProjectId::new(project_id).unwrap(),
                        // Masked: the Web client puts the title in `document.title`, which
                        // reaches the browser history, outside the owner's own display.
                        title: protected_text(row.title.as_deref().unwrap_or("Untitled"), 1024),
                        state: ThreadState::Idle,
                        lead_thread,
                        branch_origin,
                        lane: is_lane,
                        lane_delivery_scan_stalled: runtime
                            .lane_delivery_scan_stalled(&row.thread_id),
                        plan_progress: plan_counts.get(&row.thread_id).map(|counts| {
                            ThreadPlanProgress {
                                completed: counts.completed,
                                total: counts.total,
                            }
                        }),
                        reminders: reminder_counts
                            .get(&row.thread_id)
                            .filter(|c| c.active > 0 || c.history)
                            .map(|counts| {
                                super::reminders::summary(
                                    counts,
                                    archived
                                        .as_ref()
                                        .and_then(|states| states.get(&row.thread_id))
                                        .copied()
                                        .unwrap_or(false),
                                    false,
                                )
                            })
                            .map(Box::new),
                        revision: Revision(0),
                        updated_at: UnixMillis((row.updated_at_ns.max(0) / 1_000_000) as u64),
                    };
                    summary.revision = revision(&summary);
                    let root_run = row.root_run_id.as_ref().and_then(|id| RunId::new(id).ok());
                    m.threads.insert(
                        row.thread_id.clone(),
                        ThreadView {
                            summary,
                            root_run,
                            active_run: None,
                            pending_questions: 0,
                            pending_approvals: 0,
                            queued_follow_ups: 0,
                        },
                    );
                    for run in db.runs_of_thread(&row.thread_id)? {
                        if let Some(meta) = db.run_context_meta(&run.run_id)?
                            && let Ok(id) = RunId::new(&run.run_id)
                        {
                            let mut summary = RunSummary {
                                id,
                                thread: ThreadId::new(&row.thread_id).unwrap(),
                                parent_run: meta.parent_run_id.and_then(|id| RunId::new(id).ok()),
                                role: role(&meta.role),
                                phase: saved_phase(&meta.terminal_phase),
                                waiting_kind: None,
                                idle_compact_due_at: None,
                                context: None,
                                revision: Revision(0),
                            };
                            summary.revision = revision(&summary);
                            m.runs.insert(run.run_id.clone(), summary);
                        }
                        for (sequence, question) in
                            db.user_questions_with_order_for_run(&run.run_id)?
                        {
                            if let Some(view) =
                                question_view(db, &question, sequence, &row.thread_id)?
                            {
                                m.questions.insert(question.id, view);
                            }
                        }
                        let receipts = db.host_input_receipt_headers(&run.run_id)?;
                        let ids: Vec<_> = receipts.iter().map(|r| r.prompt_id.clone()).collect();
                        let submissions = db.host_chat_submissions(&ids)?;
                        // Only inputs a person can still edit or restore show a preview;
                        // no other state, and no word of any input, is selected here.
                        let queued: Vec<_> = receipts
                            .iter()
                            .filter(|r| super::input_draft::is_queued(r.status))
                            .map(|r| r.prompt_id.clone())
                            .collect();
                        let previews = db.host_input_previews(&queued)?;
                        for receipt in receipts {
                            let Some(sent_by) = submissions.iter().find_map(|s| match s {
                                storage::HostChatSubmissionState::Live(s)
                                    if s.submission_id == receipt.prompt_id =>
                                {
                                    serde_json::from_str::<Provenance>(&s.provenance_json)
                                        .ok()
                                        .filter(|p| p.validate().is_ok())
                                }
                                _ => None,
                            }) else {
                                continue;
                            };
                            if let (Ok(submission_id), Ok(run)) = (
                                SubmissionId::new(&receipt.prompt_id),
                                RunId::new(&receipt.run_id),
                            ) {
                                let mut view = InputReceipt {
                                    submission_id,
                                    thread: ThreadId::new(&row.thread_id).unwrap(),
                                    run: Some(run),
                                    state: match receipt.status {
                                        storage::HostInputStatus::Accepted => {
                                            InputReceiptState::Accepted
                                        }
                                        storage::HostInputStatus::Withdrawn => {
                                            InputReceiptState::Withdrawn
                                        }
                                        storage::HostInputStatus::Delivered => {
                                            InputReceiptState::Delivered
                                        }
                                        storage::HostInputStatus::Dropped => {
                                            InputReceiptState::Dropped
                                        }
                                        storage::HostInputStatus::Unknown => {
                                            InputReceiptState::Unknown
                                        }
                                    },
                                    revision: Revision(0),
                                    sent_by,
                                    preview: previews
                                        .iter()
                                        .find(|p| p.submission_id == receipt.prompt_id)
                                        .map(super::input_draft::preview_view),
                                };
                                view.revision = revision(&view);
                                m.receipts.insert(receipt.prompt_id, view);
                            }
                        }
                    }
                }
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
        }
        // Include live runs even before their first context snapshot.
        for agent in &live {
            let id = agent.run_id.to_string();
            if !db.tombstoned_runs(std::slice::from_ref(&id))?.is_empty() {
                continue;
            }
            let thread = db.thread_of_run(&id)?.map(|r| r.thread_id).or_else(|| {
                storage::threads::parse_chat_run_name(&agent.name).map(|(_, t)| t.to_owned())
            });
            if let Some(thread) = thread.filter(|t| m.threads.contains_key(t)) {
                let mut summary = RunSummary {
                    id: RunId::new(&id).unwrap(),
                    thread: ThreadId::new(thread).unwrap(),
                    parent_run: agent
                        .parent_run_id
                        .and_then(|r| RunId::new(r.to_string()).ok()),
                    role: role(&agent.role_name),
                    phase: phase(agent.phase),
                    waiting_kind: waiting_kind(agent),
                    idle_compact_due_at: runtime.run_idle_compact_due(agent.run_id).map(UnixMillis),
                    context: runtime
                        .run_context_usage(agent.run_id)
                        .map(|usage| RunContextUsage {
                            used_tokens: usage.used_tokens,
                            window_tokens: usage.window_tokens,
                        }),
                    revision: Revision(0),
                };
                summary.revision = revision(&summary);
                m.runs.insert(id, summary);
            }
        }
        Ok(())
    };
    if let Some(db) = reader {
        read(db)?;
    } else {
        runtime.with_storage_reader(read)?;
    }
    for (id, _) in projects {
        let mut project = ProjectSummary {
            id: id.clone(),
            // Masked: the Web client puts the name in `document.title`, and it can be
            // taken from a directory name.
            display_name: protected_text(
                names.get(id.as_str()).map_or(id.as_str(), String::as_str),
                256,
            ),
            thread_count: m
                .threads
                .values()
                .filter(|t| &t.summary.project == id)
                .count() as u32,
            revision: Revision(0),
        };
        project.revision = revision(&project);
        m.projects.insert(id.as_str().to_owned(), project);
    }
    for thread in m.threads.values_mut() {
        let runs: Vec<_> = m
            .runs
            .values()
            .filter(|r| r.thread == thread.summary.id)
            .collect();
        thread.active_run = runs
            .iter()
            .find(|r| {
                matches!(
                    r.phase,
                    RunPhase::Running | RunPhase::WaitingForUser | RunPhase::WaitingForApproval
                )
            })
            .map(|r| r.id.clone());
        if thread.active_run.is_some() {
            thread.summary.state = ThreadState::Running;
        }
        thread.pending_questions = m
            .questions
            .values()
            .filter(|q| {
                q.requester.thread == thread.summary.id
                    && q.is_pending()
                    && q.target == QuestionTarget::User
            })
            .count() as u32;
        if thread.pending_questions > 0 {
            thread.summary.state = ThreadState::WaitingForUser;
        }
        thread.queued_follow_ups = thread
            .root_run
            .as_ref()
            .and_then(|id| id.as_str().parse::<runtime::RunId>().ok())
            .and_then(|run| runtime.follow_up_status(run).ok())
            .map_or(0, |s| s.pending as u32);
        thread.summary.revision = Revision(0);
        thread.summary.revision = revision(&thread.summary);
    }
    Ok(m)
}
fn role(value: &str) -> RunRole {
    match value.to_ascii_lowercase().as_str() {
        "worker" => RunRole::Worker,
        "orchestrator" => RunRole::Orchestrator,
        "planner" => RunRole::Planner,
        "reviewer" => RunRole::Reviewer,
        "advisor" | "oracle" => RunRole::Advisor,
        _ => RunRole::Other,
    }
}
fn question_view(
    db: &storage::Database,
    q: &UserQuestion,
    sequence: u64,
    thread: &str,
) -> Result<Option<QuestionView>, storage::StorageError> {
    if !db
        .tombstoned_runs(&[q.run_id.clone(), q.root_run_id.clone()])?
        .is_empty()
    {
        return Ok(None);
    }
    let target = match &q.responder {
        Some(event_bus::lane::QuestionResponder::Lead { thread_id }) => {
            let Some(lead_run) = db
                .thread(thread_id)?
                .and_then(|t| t.root_run_id)
                .and_then(|id| RunId::new(id).ok())
            else {
                return Ok(None);
            };
            QuestionTarget::Lead {
                lead_thread: match ThreadId::new(thread_id) {
                    Ok(id) => id,
                    Err(_) => return Ok(None),
                },
                lead_run,
            }
        }
        _ if q.is_user_visible() => QuestionTarget::User,
        _ => return Ok(None),
    };
    let requester_thread = db
        .thread_of_run(&q.run_id)?
        .map(|r| r.thread_id)
        .unwrap_or_else(|| thread.to_owned());
    let (Ok(id), Ok(run), Ok(root_run), Ok(thread)) = (
        QuestionId::new(&q.id),
        RunId::new(&q.run_id),
        RunId::new(&q.root_run_id),
        ThreadId::new(requester_thread),
    ) else {
        return Ok(None);
    };
    let raised_by = Provenance::agent(run.clone());
    let answer = q.answer.as_ref().map(|answer| QuestionAnswer {
        // Masked: an answer given by another agent is not shown as the owner's own text.
        text: protected_text(answer, 256 * 1024),
        answered_by: match &q.answer_origin {
            Some(event_bus::AnswerOrigin::ParentAgent { answered_by_run_id }) => {
                RunId::new(answered_by_run_id).ok().map(Provenance::agent)
            }
            Some(event_bus::AnswerOrigin::LaneLead { run_id, .. }) => {
                RunId::new(run_id).ok().map(Provenance::agent)
            }
            Some(event_bus::AnswerOrigin::Host { .. }) => None,
            _ => None, // An unknown source is never fabricated as human approval.
        },
    });
    Ok(Some(QuestionView {
        id,
        requester: QuestionRequester {
            run,
            thread,
            root_run,
        },
        target,
        management_revision: Revision(q.management_revision.unwrap_or(0)),
        routing_revision: Revision(q.routing_revision),
        blocking: q.blocking,
        // Masked: the CLI `--no-wait` prints the title as a diagnostic, and an
        // option is sent back as the answer, so neither is a display-only text.
        title: protected_text(&q.title, MAX_QUESTION_TITLE_BYTES),
        options: q
            .options
            .iter()
            .take(32)
            .map(|o| protected_text(o, 1024))
            .collect(),
        answer,
        cancelled: q.cancelled,
        revision: Revision(q.routing_revision),
        sequence: QuestionOrder(sequence),
        raised_by,
    }))
}
pub(crate) fn approval_view(a: &ApprovalSnapshot) -> Option<ApprovalView> {
    use sandbox::approval::{ApprovalActor, ApprovalSurface};
    // Masked: the CLI prints the summary, the full input and the tool name on
    // stderr, which is a log, not the owner's display.
    let summary = protected_text(&a.summary, 1024);
    let summary_truncated =
        a.summary.len() < a.input_bytes || summary.len() < super::masked(&a.summary).len();
    Some(ApprovalView {
        id: ApprovalId::new(&a.id.value).ok()?,
        core_epoch: InstanceEpoch(a.id.core_epoch),
        revision: Revision(a.revision),
        thread: ThreadId::new(a.thread_id.as_ref()?).ok()?,
        run: RunId::new(&a.run_id).ok()?,
        tool_name: protected_text(&a.tool_name, 256),
        summary,
        summary_truncated,
        input_bytes: ByteOffset(a.input_bytes as u64),
        state: match a.state {
            RegistryState::Pending => ApprovalState::Pending,
            RegistryState::Approved => ApprovalState::Approved,
            RegistryState::Denied => ApprovalState::Denied,
            RegistryState::Expired | RegistryState::Cancelled | RegistryState::Shutdown => {
                ApprovalState::Expired
            }
        },
        decided_by: a
            .decided_by
            .filter(|p| p.actor == ApprovalActor::Human && p.surface != ApprovalSurface::None)
            .map(|p| Provenance {
                actor: match p.actor {
                    ApprovalActor::Human => Actor::Human,
                    ApprovalActor::Agent => Actor::Agent,
                },
                surface: match p.surface {
                    ApprovalSurface::Desktop => Surface::Desktop,
                    ApprovalSurface::Web => Surface::Web,
                    ApprovalSurface::Cli => Surface::Cli,
                    ApprovalSurface::None => Surface::None,
                },
                client_id: None,
                agent_run_id: None,
            }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::areas::workspace::SidebarArchiveReader;
    use runtime::{AgentModel, Role};
    use std::sync::Arc;
    use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
    use storage::lanes::{LaneBrief, LanePolicy, NewLane};
    use workbench_protocol::conversation::ReminderHold;

    struct Idle;
    #[async_trait::async_trait]
    impl AgentModel for Idle {
        async fn complete(
            &self,
            _: &runtime::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
            Err(runtime::RuntimeError::RestartBusy)
        }
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "idle".into()
        }
    }

    // Given: an open lead and an attached lane that carries a scheduled reminder each, then the
    //        lane is closed in the ledger while the sidebar file still lists it unarchived
    // When: the Projects collection reads the threads' reminder summaries
    // Then: the closed lane is held as archived, as its popover is, and the open lead is not
    #[tokio::test]
    async fn a_closed_lane_reminder_is_held_archived_in_the_projects_collection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let handle = storage.handle();
        handle
            .upsert_run_context(&storage::RunContextRecord {
                run_id: "run-1".into(),
                role: "Orchestrator".into(),
                name: "chat:Orchestrator:lead".into(),
                parent_run_id: None,
                config_json: "{}".into(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "Done".into(),
                restorable: true,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
        handle
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "lead".into(),
                project_id: Some("p1".into()),
                project_root: Some(root.to_string_lossy().into_owned()),
                root_run_id: Some("run-1".into()),
                chat_role: Some("Orchestrator".into()),
                ..Default::default()
            }])
            .unwrap();
        let lane = handle
            .create_lane(NewLane {
                lane_id: "lane".into(),
                thread_id: "lane-thread".into(),
                origin_thread_id: "lead".into(),
                origin_run_id: "run-1".into(),
                creation_key: "open".into(),
                brief: LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "implement".into(),
                    inputs: vec![],
                    deliverables: vec!["patch".into()],
                    acceptance_criteria: vec!["tests".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
                start_seed: "seed".into(),
                project_id: None,
                project_root: Some(root.to_string_lossy().into_owned()),
                title: Some("lane".into()),
                at_ns: 1,
            })
            .unwrap()
            .lane;
        let store = workspace_state::SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = workspace_state::SidebarDocument::default();
        let project = workspace_state::ProjectId::new("p1");
        document
            .sidebar
            .add_project(project.clone(), "repo", &root)
            .unwrap();
        for id in ["lead", "lane-thread"] {
            document
                .sidebar
                .threads
                .push(workspace_state::ThreadRecord::new(
                    workspace_state::ThreadId::new(id),
                    project.clone(),
                    id,
                ));
        }
        document
            .sidebar
            .set_lane_link(
                &workspace_state::ThreadId::new("lane-thread"),
                workspace_state::LaneLink {
                    lane_id: lane.lane_id.clone(),
                    origin_thread_id: workspace_state::ThreadId::new("lead"),
                    lead_thread_id: Some(workspace_state::ThreadId::new("lead")),
                    policy: workspace_state::LanePolicy::Attached,
                    management_revision: lane.management_revision,
                    detached_since_management_revision: None,
                    close_archive: None,
                },
            )
            .unwrap();
        document.sidebar.refresh_derived();
        store.write(&store.lock().unwrap(), &document).unwrap();
        let context = handle.lane_close_context(lane.lane_id.clone()).unwrap();
        handle
            .close_lane(CloseLane {
                closer: LaneCloser::Human {
                    surface: "web".into(),
                    client_id: None,
                },
                kind: LaneCloseKind::Discarded,
                lane_id: lane.lane_id.clone(),
                ready_seq: None,
                expected_management_revision: context.management_revision,
                expected_request_revision: context.request_revision,
                note: "ending this lane".into(),
                verification_id: None,
                at_ns: 30_000_000_000,
            })
            .unwrap();
        let sql = rusqlite::Connection::open(&config.db_path).unwrap();
        for thread in ["lead", "lane-thread"] {
            sql.execute(
                "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,revision)
                 VALUES (?1,'p1',?1,0,300000000000,'work','human',?1,'{\"absolute\":300000000000}','scheduled',1)",
                [thread],
            )
            .unwrap();
        }

        let bus = Arc::new(event_bus::EventBus::new(16));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Idle),
        );
        let db = storage::Database::open(&config).unwrap();
        let reader = SidebarArchiveReader::at_path(store.path());
        let models = collect(
            &runtime,
            Some(&db),
            &[(ProjectId::new("p1").unwrap(), root.clone())],
            &BTreeMap::new(),
            Some(&reader),
        )
        .unwrap();

        let summary = |id: &str| {
            models.threads[id]
                .summary
                .reminders
                .as_deref()
                .unwrap_or_else(|| panic!("{id} has a reminder summary"))
        };
        assert_eq!(summary("lane-thread").active_count, 1);
        assert_eq!(summary("lane-thread").held, Some(ReminderHold::Archived));
        assert_eq!(summary("lane-thread").held_count, 1);
        assert_eq!(summary("lead").active_count, 1);
        assert_eq!(summary("lead").held, None);
        storage.close();
    }
}
