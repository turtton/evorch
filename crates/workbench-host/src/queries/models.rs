use super::skips::{Lookup, SkipKind, lookup};
use super::{ReadSkips, protected_text, revision};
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
/// The models as stored, and what could not be read. A stored row whose value does not
/// decode hides only what depends on it, and is counted in the returned [`ReadSkips`];
/// any other storage failure fails the whole collection.
pub(crate) fn collect(
    runtime: &AgentRuntime,
    reader: Option<&storage::Database>,
    projects: &[(ProjectId, PathBuf)],
    names: &BTreeMap<String, String>,
) -> Result<(Models, ReadSkips), storage::StorageError> {
    let mut m = Models::default();
    let mut skips = ReadSkips::default();
    let live = runtime.list_agents();
    // Each query finishes its own read. Do not wrap the full collection in a
    // transaction: an old WAL snapshot can block the writer's FULL checkpoint.
    let mut read = |db: &storage::Database| {
        for (project, root) in projects {
            let mut cursor = None;
            loop {
                let page =
                    db.threads_in_project_lenient(&root.to_string_lossy(), cursor.as_ref(), 200)?;
                skips.add(SkipKind::Thread, None, page.skipped);
                let page = page.value;
                let page_ids: Vec<String> = page
                    .threads
                    .iter()
                    .map(|row| row.thread_id.clone())
                    .collect();
                let plan_counts = db.conversation_plan_leaf_counts_lenient(&page_ids)?;
                skips.add(SkipKind::PlanProgress, None, plan_counts.skipped);
                let plan_counts = plan_counts.value;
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
                    let thread_key = row.thread_id.as_str();
                    // A lane row that exists but cannot be read still makes the thread a
                    // lane; only its lead, which the row names, is unknown.
                    let (in_ledger, lead_thread) = match lookup(
                        db.lane_by_thread(thread_key),
                        &mut skips,
                        SkipKind::Lane,
                        Some(thread_key),
                    )? {
                        Lookup::Found(lane) => (
                            true,
                            lane.lead_thread_id
                                .as_deref()
                                .and_then(|id| ThreadId::new(id).ok()),
                        ),
                        Lookup::Absent => (false, None),
                        Lookup::Unreadable => (true, None),
                    };
                    let is_lane = crate::lane::belongs_to_lane(in_ledger, row.lineage_kind);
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
                    let runs = db.runs_of_thread_lenient(thread_key)?;
                    skips.add(SkipKind::ThreadRuns, Some(thread_key), runs.skipped);
                    for run in runs.value {
                        // A run whose saved row cannot be read has no stored summary; its
                        // questions and inputs are read on their own.
                        if let Lookup::Found(meta) = lookup(
                            db.run_context_meta(&run.run_id),
                            &mut skips,
                            SkipKind::RunContext,
                            Some(thread_key),
                        )? && let Ok(id) = RunId::new(&run.run_id)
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
                        let questions =
                            db.user_questions_with_order_for_run_lenient(&run.run_id)?;
                        skips.add(SkipKind::Question, Some(thread_key), questions.skipped);
                        for (sequence, question) in questions.value {
                            if let Some(view) =
                                question_view(db, &question, sequence, thread_key, &mut skips)?
                            {
                                m.questions.insert(question.id, view);
                            }
                        }
                        let receipts = db.host_input_receipt_headers_lenient(&run.run_id)?;
                        skips.add(SkipKind::Receipt, Some(thread_key), receipts.skipped);
                        let receipts = receipts.value;
                        let ids: Vec<_> = receipts.iter().map(|r| r.prompt_id.clone()).collect();
                        // A submission that cannot be read leaves its receipt without the
                        // provenance it is shown with, so the receipt is not shown.
                        let submissions = db.host_chat_submissions_lenient(&ids)?;
                        skips.add(SkipKind::Submission, Some(thread_key), submissions.skipped);
                        let submissions = submissions.value;
                        // Only inputs a person can still edit or restore show a preview;
                        // no other state, and no word of any input, is selected here.
                        let queued: Vec<_> = receipts
                            .iter()
                            .filter(|r| super::input_draft::is_queued(r.status))
                            .map(|r| r.prompt_id.clone())
                            .collect();
                        let previews = db.host_input_previews_lenient(&queued)?;
                        skips.add(SkipKind::Preview, Some(thread_key), previews.skipped);
                        let previews = previews.value;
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
            // A binding that cannot be read is not "no binding": the run's thread is
            // unknown, so its overlay is left out and not placed by its name.
            let thread =
                match lookup(db.thread_of_run(&id), &mut skips, SkipKind::RunThread, None)? {
                    Lookup::Found(bound) => Some(bound.thread_id),
                    Lookup::Absent => storage::threads::parse_chat_run_name(&agent.name)
                        .map(|(_, t)| t.to_owned()),
                    Lookup::Unreadable => continue,
                };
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
    Ok((m, skips))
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
    skips: &mut ReadSkips,
) -> Result<Option<QuestionView>, storage::StorageError> {
    if !db
        .tombstoned_runs(&[q.run_id.clone(), q.root_run_id.clone()])?
        .is_empty()
    {
        return Ok(None);
    }
    // A lead or requester that cannot be read is left out with its question, never
    // replaced by the user or by the thread the question was listed under.
    let target = match &q.responder {
        Some(event_bus::lane::QuestionResponder::Lead { thread_id }) => {
            let Lookup::Found(lead) = lookup(
                db.thread(thread_id),
                skips,
                SkipKind::LeadThread,
                Some(thread),
            )?
            else {
                return Ok(None);
            };
            let Some(lead_run) = lead.root_run_id.and_then(|id| RunId::new(id).ok()) else {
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
    let requester_thread = match lookup(
        db.thread_of_run(&q.run_id),
        skips,
        SkipKind::RunThread,
        Some(thread),
    )? {
        Lookup::Found(bound) => bound.thread_id,
        Lookup::Absent => thread.to_owned(),
        Lookup::Unreadable => return Ok(None),
    };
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
