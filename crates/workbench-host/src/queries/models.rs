use super::skips::{Lookup, SkipKind, lookup};
use super::{ReadSkips, protected_text, revision};
use crate::areas::execution::run_role as role;
use event_bus::{AgentRunPhase, UserQuestion};
use runtime::AgentRuntime;
use sandbox::approval::{ApprovalSnapshot, ApprovalState as RegistryState};
use std::{collections::BTreeMap, path::PathBuf};
use workbench_protocol::{
    envelope::{Actor, Provenance, Surface},
    handshake::{ActivityCounts, CoreState, CoreStatus},
    ids::*,
    limits::{
        MAX_LEAD_NOTE_BYTES, MAX_QUESTION_BODY_BYTES, MAX_QUESTION_HEADING_BYTES,
        MAX_QUESTION_TITLE_BYTES,
    },
    namespaces::workspace::LineageType,
    views::*,
    wire::*,
};

#[derive(Clone, Default)]
pub(crate) struct Models {
    pub projects: BTreeMap<String, ProjectSummary>,
    pub threads: BTreeMap<String, ThreadView>,
    pub runs: BTreeMap<String, RunSummary>,
    /// Saved Checkpoints not yet superseded by a live run in this cut.
    pub saved_checkpoints: std::collections::BTreeSet<String>,
    pub questions: BTreeMap<String, QuestionView>,
    pub approvals: BTreeMap<String, ApprovalView>,
    pub receipts: BTreeMap<String, InputReceipt>,
    /// Live runs of lane threads that wait for something (an answer, a delivery).
    pub waiting_lanes: u32,
    /// Shell jobs the live runs still have running.
    pub shell_jobs: u32,
}
impl Models {
    pub fn status(&self) -> CoreStatus {
        CoreStatus {
            tool_sandbox: tool_sandbox(),
            state: CoreState::Ready,
            retention_reasons: vec![],
            running: ActivityCounts {
                turns: self
                    .runs
                    .values()
                    .filter(|r| r.phase == RunPhase::Running)
                    .count() as u32,
                waiting_lanes: self.waiting_lanes,
                shell_jobs: self.shell_jobs,
                ..Default::default()
            },
        }
    }
}
/// The reason a live run waits, carried from the runtime's typed cause. `None` unless the run is
/// still `Waiting` for one of the two causes the user sees apart, or `Running` with its model
/// request blocked on a provider slot.
pub(crate) fn waiting_kind(agent: &runtime::AgentSummary) -> Option<RunWaitingKind> {
    agent.waiting.map(|waiting| match waiting {
        runtime::WaitingObservation::TurnCompleted => RunWaitingKind::TurnCompleted,
        runtime::WaitingObservation::BlockingQuestions => RunWaitingKind::BlockingQuestions,
        runtime::WaitingObservation::ProviderCapacity => RunWaitingKind::ProviderCapacity,
        runtime::WaitingObservation::ResidentSession => RunWaitingKind::ResidentSession,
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
/// The name a project is listed under: the saved name, or the id for a project the
/// sidebar does not hold. Shared by `list_projects` and the project layout, so the two
/// order projects by the same text.
pub(crate) fn project_display_name(id: &str, names: &BTreeMap<String, String>) -> String {
    protected_text(names.get(id).map_or(id, String::as_str), 256)
}

/// The models as stored, and what could not be read. A stored row whose value does not
/// decode hides only what depends on it, and is counted in the returned [`ReadSkips`];
/// any other storage failure fails the whole collection.
pub(crate) fn collect(
    runtime: &AgentRuntime,
    reader: Option<&storage::Database>,
    projects: &[(ProjectId, PathBuf)],
    names: &BTreeMap<String, String>,
    reminder_archive: Option<&crate::areas::workspace::SidebarArchiveReader>,
) -> Result<(Models, ReadSkips), storage::StorageError> {
    let mut m = Models::default();
    let mut skips = ReadSkips::default();
    let live = runtime.list_agents();
    // Each query finishes its own read. Do not wrap the full collection in a
    // transaction: an old WAL snapshot can block the writer's FULL checkpoint.
    let mut read = |db: &storage::Database| {
        let sidebar = reminder_archive.and_then(|reader| reader.effective_thread_views(db).ok());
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
                let reminder_counts = db.reminder_counts_lenient(&page_ids)?;
                skips.add(SkipKind::Reminder, None, reminder_counts.skipped);
                let reminder_counts = reminder_counts.value;
                let root_starts = db.thread_root_starts_of_lenient(&page_ids)?;
                skips.add(SkipKind::ThreadRuns, None, root_starts.skipped);
                let mut root_starts = root_starts.value;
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
                    // `handoff_origin`: a handoff's lane that has no lead is listed under the
                    // thread it came from (ADR 0044 §10). Display only: no stored record names
                    // that parent, so its family and management stay its own.
                    let (in_ledger, lead_thread, handoff_origin) = match lookup(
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
                            // Only a handoff records an escalation source on a lane.
                            (lane.lead_thread_id.is_none()
                                && row.escalation_source_run_id.is_some())
                            .then(|| ThreadId::new(&lane.origin_thread_id).ok())
                            .flatten(),
                        ),
                        Lookup::Absent => (false, None, None),
                        Lookup::Unreadable => (true, None, None),
                    };
                    let is_lane = crate::lane::belongs_to_lane(in_ledger, row.lineage_kind);
                    // The sidebar owns these flags. Without it (or for a thread it
                    // cannot resolve), keep the GUI's old no-detail defaults.
                    let effective = sidebar.as_ref().and_then(|states| states.get(thread_key));
                    let archived = effective.as_ref().is_some_and(|view| view.archived);
                    let pinned = effective.as_ref().is_some_and(|view| view.pinned);
                    let root_run = row.root_run_id.as_ref().and_then(|id| RunId::new(id).ok());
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
                    let summary = ThreadSummary {
                        id,
                        project: ProjectId::new(project_id).unwrap(),
                        // Masked: the Web client puts the title in `document.title`, which
                        // reaches the browser history, outside the owner's own display.
                        title: protected_text(row.title.as_deref().unwrap_or("Untitled"), 1024),
                        state: ThreadState::Idle,
                        archived,
                        pinned,
                        tree: effective.map(|view| {
                            let mut tree = view.tree.clone();
                            // The runtime records a thread's current root on the stored row
                            // only; the sidebar record's value is what an earlier writer left.
                            tree.root_run = root_run.clone().or(tree.root_run);
                            if let Some(origin) = handoff_origin {
                                tree.parent_thread = Some(origin);
                                tree.lineage = Some(LineageType::Escalation);
                            }
                            Box::new(tree)
                        }),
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
                                    effective.is_some_and(|view| view.reminders_held),
                                    false,
                                )
                            })
                            .map(Box::new),
                        revision: Revision(0),
                        updated_at: UnixMillis((row.updated_at_ns.max(0) / 1_000_000) as u64),
                    };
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
                    let saved: std::collections::HashSet<String> =
                        runs.value.iter().map(|run| run.run_id.clone()).collect();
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
                                automatic_wake_failure: None,
                                context: None,
                                revision: Revision(0),
                            };
                            summary.revision = revision(&summary);
                            if meta.terminal_phase.eq_ignore_ascii_case("Checkpoint") {
                                m.saved_checkpoints.insert(run.run_id.clone());
                            }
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
                        collect_receipts(db, &mut skips, &mut m, thread_key, &run.run_id, false)?;
                    }
                    // A refused input's run that no saved record names is attributed to the thread
                    // by the record of how its roots began (U0b-B02). That is attribution only:
                    // it holds no words of the input and shows no way to restore it (U0b-B08).
                    for run in root_starts.remove(thread_key).unwrap_or_default() {
                        if !saved.contains(&run) {
                            collect_receipts(db, &mut skips, &mut m, thread_key, &run, true)?;
                        }
                    }
                }
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
        }
        link_supersessions(db, &mut m, &mut skips)?;
        // Questions of the old format cannot be read, so nobody can answer the pending ones:
        // they are reported per conversation, and the answered or cancelled ones are only
        // history that is no longer readable, which needs no one to act.
        for legacy in db.legacy_pending_questions()? {
            skips.add_legacy_pending(legacy.thread_id.as_deref(), legacy.count);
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
                    automatic_wake_failure: agent
                        .automatic_wake_failure
                        .as_deref()
                        .and_then(|execution| RunId::new(execution).ok()),
                    context: runtime
                        .run_context_usage(agent.run_id)
                        .map(|usage| RunContextUsage {
                            used_tokens: usage.used_tokens,
                            window_tokens: usage.window_tokens,
                        }),
                    revision: Revision(0),
                };
                summary.revision = revision(&summary);
                let lane = m
                    .threads
                    .get(summary.thread.as_str())
                    .is_some_and(|t| t.summary.lane);
                if lane && summary.phase == RunPhase::WaitingForUser {
                    m.waiting_lanes += 1;
                }
                m.shell_jobs += runtime
                    .shell_job_snapshots(agent.run_id)
                    .iter()
                    .filter(|job| job.state == tools::ShellJobState::Running)
                    .count() as u32;
                m.saved_checkpoints.remove(&id);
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
            display_name: project_display_name(id.as_str(), names),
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
    // One pass over the runs and one over the questions, not one pass of each per thread.
    // `m.runs` is in run id order, so the first live run of a thread seen is the one the
    // per-thread scan used to find; a count does not depend on the order.
    let mut active: BTreeMap<&str, &RunId> = BTreeMap::new();
    for run in m.runs.values() {
        if matches!(
            run.phase,
            RunPhase::Running | RunPhase::WaitingForUser | RunPhase::WaitingForApproval
        ) {
            active.entry(run.thread.as_str()).or_insert(&run.id);
        }
    }
    let mut pending: BTreeMap<&str, usize> = BTreeMap::new();
    for question in m.questions.values() {
        if question.is_pending() && question.target == QuestionTarget::User {
            *pending
                .entry(question.requester.thread.as_str())
                .or_default() += 1;
        }
    }
    for thread in m.threads.values_mut() {
        thread.active_run = active
            .get(thread.summary.id.as_str())
            .map(|id| (*id).clone());
        if thread.active_run.is_some() {
            thread.summary.state = ThreadState::Running;
        }
        thread.pending_questions = pending
            .get(thread.summary.id.as_str())
            .copied()
            .unwrap_or_default() as u32;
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
/// Marks the listed questions of a group that replaced another, and of the group it replaced.
///
/// The listing is not one snapshot, so a replacement committed during it can be newer than a
/// view read before: a record is applied to all of its views or to none. One whose replaced
/// group was read as pending waits for the next refresh, which the commit itself causes.
fn link_supersessions(
    db: &storage::Database,
    m: &mut Models,
    skips: &mut ReadSkips,
) -> Result<(), storage::StorageError> {
    let mut groups: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for (id, view) in &m.questions {
        groups
            .entry(view.requester.thread.as_str().to_owned())
            .or_default()
            .entry(view.group.id.as_str().to_owned())
            .or_default()
            .push(id.clone());
    }
    for (thread, groups) in groups {
        let rows = db.question_supersessions_lenient(&thread)?;
        skips.add(SkipKind::Question, Some(&thread), rows.skipped);
        for row in rows.value {
            let members = |group: &str| groups.get(group).map(Vec::as_slice).unwrap_or_default();
            let replaced = members(&row.old_group);
            if row.old_group == row.new_group
                || replaced.iter().any(|id| m.questions[id].answer.is_some())
            {
                skips.add(SkipKind::Question, Some(&thread), 1);
                continue;
            }
            if replaced.iter().any(|id| m.questions[id].is_pending()) {
                continue;
            }
            let (Ok(old), Ok(new)) = (
                QuestionGroupId::new(row.old_group.as_str()),
                QuestionGroupId::new(row.new_group.as_str()),
            ) else {
                skips.add(SkipKind::Question, Some(&thread), 1);
                continue;
            };
            for id in replaced {
                if let Some(view) = m.questions.get_mut(id) {
                    view.group.superseded_by = Some(new.clone());
                }
            }
            let replacement = QuestionReplacement {
                group: old,
                asked_at: UnixMillis((row.replaced_created_at_ns.max(0) / 1_000_000) as u64),
            };
            for id in members(&row.new_group) {
                if let Some(view) = m.questions.get_mut(id) {
                    view.group.replaces = Some(replacement.clone());
                }
            }
        }
    }
    Ok(())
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
    // A question that waits on a lane lead is not shown to a person: its text and the way
    // to answer it appear only once the lead routes it to the user. A requester that
    // cannot be read is left out with its question, never replaced by the user or by the
    // thread the question was listed under.
    let target = if q.is_user_visible() {
        QuestionTarget::User
    } else {
        return Ok(None);
    };
    let routing = match q.responder {
        Some(_) => db.lane_question_routing(&q.id)?,
        None => None,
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
    let (Ok(id), Ok(group_id), Ok(run), Ok(root_run), Ok(thread)) = (
        QuestionId::new(&q.id),
        QuestionGroupId::new(&q.group_id),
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
        group: QuestionGroupInfo {
            id: group_id,
            title: protected_text(&q.group_title, MAX_QUESTION_TITLE_BYTES),
            index: q.group_index,
            size: q.group_size,
            // Set over the whole listing by `link_supersessions`.
            superseded_by: None,
            replaces: None,
        },
        heading: protected_text(&q.heading, MAX_QUESTION_HEADING_BYTES),
        body: protected_text(&q.body, MAX_QUESTION_BODY_BYTES),
        routed_by_lead: routing.as_ref().is_some_and(|route| route.routed_by_lead),
        lead_note: routing
            .as_ref()
            .and_then(|route| route.lead_note.as_deref())
            .map(|note| protected_text(note, MAX_LEAD_NOTE_BYTES)),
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

/// Adds the receipts of `run_id`, a run of `thread_key`, to `m`.
///
/// With `refused_only` the run is one that the thread's saved runs do not name: it is
/// attributed to the thread by the record of how the thread's roots began, which names no
/// membership, so no words of it are read and only an input the intake check refused is
/// shown (U0b-B02, U0b-B08).
fn collect_receipts(
    db: &storage::Database,
    skips: &mut ReadSkips,
    m: &mut Models,
    thread_key: &str,
    run_id: &str,
    refused_only: bool,
) -> Result<(), storage::StorageError> {
    let receipts = db.host_input_receipt_headers_lenient(run_id)?;
    skips.add(SkipKind::Receipt, Some(thread_key), receipts.skipped);
    let mut receipts = receipts.value;
    if refused_only {
        receipts.retain(refused_by_intake);
    }
    let ids: Vec<_> = receipts.iter().map(|r| r.prompt_id.clone()).collect();
    // A submission that cannot be read leaves its receipt without the
    // provenance it is shown with, so the receipt is not shown.
    let submissions = db.host_chat_submissions_lenient(&ids)?;
    skips.add(SkipKind::Submission, Some(thread_key), submissions.skipped);
    let submissions = submissions.value;
    // Only inputs a person can still edit or restore show a preview;
    // no other state, and no word of any input, is selected here.
    let queued: Vec<_> = if refused_only {
        Vec::new()
    } else {
        receipts
            .iter()
            .filter(|r| super::input_draft::is_queued(r.status))
            .map(|r| r.prompt_id.clone())
            .collect()
    };
    let previews = db.host_input_previews_lenient(&queued)?;
    skips.add(SkipKind::Preview, Some(thread_key), previews.skipped);
    let previews = previews.value;
    for receipt in receipts {
        let Some(sent_by) = submissions.iter().find_map(|s| match s {
            storage::HostChatSubmissionState::Live(s) if s.submission_id == receipt.prompt_id => {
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
                thread: ThreadId::new(thread_key).unwrap(),
                run: Some(run),
                state: match receipt.status {
                    storage::HostInputStatus::Accepted => InputReceiptState::Accepted,
                    storage::HostInputStatus::Withdrawn => InputReceiptState::Withdrawn,
                    storage::HostInputStatus::Delivered => InputReceiptState::Delivered,
                    storage::HostInputStatus::Dropped => InputReceiptState::Dropped,
                    storage::HostInputStatus::Unknown => InputReceiptState::Unknown,
                },
                revision: Revision(0),
                sent_by,
                preview: previews
                    .iter()
                    .find(|p| p.submission_id == receipt.prompt_id)
                    .map(super::input_draft::preview_view),
                not_delivered: refused_by_intake(&receipt)
                    .then_some(NotDeliveredReason::IntakeUnverified),
            };
            view.revision = revision(&view);
            m.receipts.insert(receipt.prompt_id, view);
        }
    }
    Ok(())
}

/// Whether the input never started because the Discord intake check refused its run.
fn refused_by_intake(receipt: &storage::host_input::HostInputReceiptHeader) -> bool {
    receipt.status == storage::HostInputStatus::Dropped
        && receipt.reason.as_deref() == Some(storage::INTAKE_UNVERIFIED)
}

/// The tool sandbox backend this core uses, as the core status names it (ADR 0052).
pub fn tool_sandbox() -> workbench_protocol::handshake::ToolSandbox {
    use workbench_protocol::handshake::ToolSandbox;
    match sandbox::platform::backend() {
        Some(sandbox::platform::Backend::Bubblewrap) => ToolSandbox::Bubblewrap,
        Some(sandbox::platform::Backend::Seatbelt) => ToolSandbox::Seatbelt,
        None => ToolSandbox::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: the platform this core runs on / When: the core status names its tool sandbox / Then: it is the backend the platform function selects
    #[test]
    fn core_status_names_the_platform_tool_sandbox() {
        use workbench_protocol::handshake::ToolSandbox;
        let expected = if cfg!(target_os = "linux") {
            ToolSandbox::Bubblewrap
        } else if cfg!(target_os = "macos") {
            ToolSandbox::Seatbelt
        } else {
            ToolSandbox::Unavailable
        };
        assert_eq!(tool_sandbox(), expected);
    }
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

    #[tokio::test]
    async fn an_unreadable_unlisted_lane_does_not_hide_healthy_sidebar_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let writer = storage.handle();
        let project = workspace_state::ProjectId::new("p1");
        let lead = workspace_state::ThreadId::new("lead");
        let archived = workspace_state::ThreadId::new("old");
        let store = workspace_state::SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = workspace_state::SidebarDocument::default();
        document
            .sidebar
            .add_project(project.clone(), "repo", &root)
            .unwrap();
        for id in [&lead, &archived] {
            document
                .sidebar
                .create_thread(id.clone(), project.clone(), id.to_string())
                .unwrap();
            writer
                .upsert_threads_host(&[storage::threads::ThreadUpsert {
                    thread_id: id.to_string(),
                    project_id: Some("p1".into()),
                    project_root: Some(root.to_string_lossy().into_owned()),
                    ..Default::default()
                }])
                .unwrap();
        }
        document.sidebar.set_family_pinned(&lead, true).unwrap();
        document
            .sidebar
            .set_family_archived(&archived, true, 10)
            .unwrap();
        store.write(&store.lock().unwrap(), &document).unwrap();

        for (id, thread) in [("broken", "broken-thread"), ("healthy", "healthy-thread")] {
            writer
                .create_lane(NewLane {
                    lane_id: id.into(),
                    thread_id: thread.into(),
                    origin_thread_id: lead.to_string(),
                    origin_run_id: "run-1".into(),
                    creation_key: id.into(),
                    brief: LaneBrief {
                        verification_requirements: Default::default(),
                        objective: "Review the fixture".into(),
                        inputs: vec![],
                        deliverables: vec![],
                        acceptance_criteria: vec!["Verify membership".into()],
                        constraints: vec![],
                        workspace: Default::default(),
                        report_policy: LanePolicy::Attached,
                    },
                    start_seed: "seed".into(),
                    project_id: Some("p1".into()),
                    project_root: Some(root.to_string_lossy().into_owned()),
                    title: Some("Review".into()),
                    at_ns: 1,
                })
                .unwrap();
        }
        let sql = rusqlite::Connection::open(&config.db_path).unwrap();
        assert_eq!(
            sql.execute(
                "UPDATE lanes SET brief_json='[invalid' WHERE lane_id='broken'",
                []
            )
            .unwrap(),
            1
        );
        assert!(
            writer
                .unlisted_lane_threads(vec![])
                .unwrap_err()
                .is_data_decode_error(),
            "the writer must still reject a damaged lane"
        );

        let bus = Arc::new(event_bus::EventBus::new(16));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Idle),
        );
        let db = storage::Database::open(&config).unwrap();
        let reader = SidebarArchiveReader::at_path(store.path());
        let (models, skips) = collect(
            &runtime,
            Some(&db),
            &[(ProjectId::new("p1").unwrap(), root)],
            &BTreeMap::new(),
            Some(&reader),
        )
        .unwrap();

        let lead = &models.threads["lead"].summary;
        let old = &models.threads["old"].summary;
        let lane = &models.threads["healthy-thread"].summary;
        assert!(lead.pinned);
        assert!(old.archived);
        assert!(old.tree.is_some());
        assert_eq!(
            lane.tree.as_ref().unwrap().family,
            lead.tree.as_ref().unwrap().family
        );
        assert_eq!(
            lane.tree
                .as_ref()
                .unwrap()
                .family
                .as_ref()
                .unwrap()
                .as_str(),
            "lead"
        );
        assert!(models.threads["broken-thread"].summary.tree.is_none());
        let announcements = skips.announcements_after(&ReadSkips::default());
        let [skip] = announcements.as_slice() else {
            panic!("{announcements:?}")
        };
        assert_eq!(skip.detail, "kind=lane count=1");
        assert_eq!(skip.thread_id.as_deref(), Some("broken-thread"));
        storage.close();
    }

    // Given: stored records of a handoff's lane and of a `lane_open` lane without a lead, both
    //        opened from one thread
    // When: the Projects collection is read, then again while a lead manages the handoff's lane
    //       and after it is detached
    // Then: only the handoff's lane names its origin as parent, as an escalation and in its own
    //       family, and only while it has no lead; the stored row still names no parent
    #[tokio::test]
    async fn a_handoff_lane_without_a_lead_is_projected_under_its_origin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let writer = storage.handle();
        let store = workspace_state::SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = workspace_state::SidebarDocument::default();
        let project = workspace_state::ProjectId::new("p1");
        document
            .sidebar
            .add_project(project.clone(), "repo", &root)
            .unwrap();
        for id in ["source", "lead"] {
            document
                .sidebar
                .create_thread(
                    workspace_state::ThreadId::new(id),
                    project.clone(),
                    id.to_string(),
                )
                .unwrap();
            writer
                .upsert_threads_host(&[storage::threads::ThreadUpsert {
                    thread_id: id.into(),
                    project_id: Some("p1".into()),
                    project_root: Some(root.to_string_lossy().into_owned()),
                    ..Default::default()
                }])
                .unwrap();
        }
        store.write(&store.lock().unwrap(), &document).unwrap();
        for id in ["handoff", "opened"] {
            writer
                .create_lane(NewLane {
                    lane_id: id.into(),
                    thread_id: id.into(),
                    origin_thread_id: "source".into(),
                    origin_run_id: "run-1".into(),
                    creation_key: id.into(),
                    brief: LaneBrief {
                        verification_requirements: Default::default(),
                        objective: "Carry on".into(),
                        inputs: vec![],
                        deliverables: vec![],
                        acceptance_criteria: vec!["Done".into()],
                        constraints: vec![],
                        workspace: Default::default(),
                        report_policy: LanePolicy::Detached,
                    },
                    start_seed: "seed".into(),
                    project_id: Some("p1".into()),
                    project_root: Some(root.to_string_lossy().into_owned()),
                    title: Some(id.into()),
                    at_ns: 1,
                })
                .unwrap();
        }
        writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "handoff".into(),
                lineage_kind: Some(storage::threads::ThreadLineageKind::Lane),
                escalation_source_run_id: Some("run-1".into()),
                ..Default::default()
            }])
            .unwrap();

        let bus = Arc::new(event_bus::EventBus::new(16));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Idle),
        );
        let db = storage::Database::open(&config).unwrap();
        let reader = SidebarArchiveReader::at_path(store.path());
        let tree_of = |thread: &str| {
            let (models, _) = collect(
                &runtime,
                Some(&db),
                &[(ProjectId::new("p1").unwrap(), root.clone())],
                &BTreeMap::new(),
                Some(&reader),
            )
            .unwrap();
            *models.threads[thread].summary.tree.clone().unwrap()
        };
        let parent = |thread: &str| {
            tree_of(thread)
                .parent_thread
                .map(|id| id.as_str().to_owned())
        };

        let handoff = tree_of("handoff");
        assert_eq!(parent("handoff").as_deref(), Some("source"));
        assert_eq!(handoff.lineage, Some(LineageType::Escalation));
        assert_eq!(
            handoff.family.as_ref().map(|id| id.as_str()),
            Some("handoff")
        );
        assert_eq!(parent("opened"), None);
        assert_eq!(
            db.thread("handoff").unwrap().unwrap().parent_thread_id,
            None
        );

        let sql = rusqlite::Connection::open(&config.db_path).unwrap();
        for (lead, policy, expected) in [
            (Some("lead"), "attached", None),
            (None, "detached", Some("source")),
        ] {
            assert_eq!(
                sql.execute(
                    "UPDATE lanes SET lead_thread_id=?1, policy=?2 WHERE lane_id='handoff'",
                    rusqlite::params![lead, policy],
                )
                .unwrap(),
                1
            );
            assert_eq!(parent("handoff").as_deref(), expected, "{policy}");
        }
        storage.close();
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
        let (models, _skips) = collect(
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

    // Given: a thread whose runs are, by id, done, waiting and running (stored in another
    //        order), a thread with only a pending question, and one with an answered question
    // When: the Projects collection derives each thread's active run and pending questions
    // Then: the active run is the first live one by id; a pending question is counted for its
    //       requester's thread only and outranks Running; an answered one is not counted
    #[tokio::test]
    async fn the_derived_thread_fields_follow_its_runs_and_pending_questions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let handle = storage.handle();
        let sql = rusqlite::Connection::open(&config.db_path).unwrap();
        for (thread, runs) in [
            (
                "busy",
                &[
                    ("run-3", "running"),
                    ("run-2", "waiting"),
                    ("run-1", "done"),
                ][..],
            ),
            ("asking", &[("run-4", "done")][..]),
            ("answered", &[("run-5", "done")][..]),
        ] {
            sql.execute(
                "INSERT INTO threads(thread_id,project_id,project_root,title,created_at_ns,\
                 updated_at_ns,source) VALUES(?1,'p1',?2,?1,0,0,'host')",
                rusqlite::params![thread, root.to_string_lossy()],
            )
            .unwrap();
            for (run, phase) in runs {
                sql.execute(
                    "INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,\
                     terminal_phase,restorable,updated_at_ns) VALUES(?1,'worker',?1,'{}','[]',?2,0,0)",
                    rusqlite::params![run, phase],
                )
                .unwrap();
                sql.execute(
                    "INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth) VALUES(?1,?2,?1,0)",
                    rusqlite::params![run, thread],
                )
                .unwrap();
            }
        }
        let ask = |nonce: &str, run: &str| {
            let question = event_bus::UserQuestion::new_single(
                nonce,
                run,
                run,
                run,
                "which?",
                vec!["A".into()],
                true,
            );
            handle.create_user_question(&question).unwrap();
            question
        };
        ask("openbusy", "run-3");
        ask("openasking", "run-4");
        let done = ask("done", "run-5");
        handle
            .answer_user_question_group(
                &done.group_id,
                &[storage::GroupAnswerItem {
                    question_id: done.id.clone(),
                    answer: "A".into(),
                    expected_routing_revision: None,
                }],
                &event_bus::AnswerOrigin::Host {
                    channel: Default::default(),
                },
                &[],
            )
            .unwrap();

        let bus = Arc::new(event_bus::EventBus::new(16));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Idle),
        );
        let db = storage::Database::open(&config).unwrap();
        let (models, _skips) = collect(
            &runtime,
            Some(&db),
            &[(ProjectId::new("p1").unwrap(), root.clone())],
            &BTreeMap::new(),
            None,
        )
        .unwrap();

        let thread = |id: &str| &models.threads[id];
        let active = |id: &str| thread(id).active_run.as_ref().map(|run| run.as_str());
        assert_eq!(active("busy"), Some("run-2"));
        assert_eq!(thread("busy").pending_questions, 1);
        assert_eq!(thread("busy").summary.state, ThreadState::WaitingForUser);
        assert_eq!(active("asking"), None);
        assert_eq!(thread("asking").pending_questions, 1);
        assert_eq!(thread("asking").summary.state, ThreadState::WaitingForUser);
        assert_eq!(active("answered"), None);
        assert_eq!(thread("answered").pending_questions, 0);
        assert_ne!(
            thread("answered").summary.state,
            ThreadState::WaitingForUser
        );
        storage.close();
    }
}

#[cfg(test)]
#[path = "models/supersession_tests.rs"]
mod supersession_tests;
