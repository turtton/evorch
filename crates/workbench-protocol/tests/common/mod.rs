//! Sample values for every wire variant, shared by the integration tests.
#![allow(dead_code)]

pub mod areas;

use workbench_protocol::commands::*;
use workbench_protocol::envelope::*;
use workbench_protocol::errors::*;
use workbench_protocol::events::*;
use workbench_protocol::handshake::*;
use workbench_protocol::ids::*;
use workbench_protocol::namespaces::conversation::{
    CancelReminder, CompactionLiveState, CompactionLiveView, CompactionPath, ComposingPreview,
    GetReminderTemplate, ListReminders, PreparingTool, PreviewReminderSchedule, ReasoningPreview,
    ReminderCreator, ReminderDefaultZone, ReminderEnd, ReminderListStatus, ReminderPage,
    ReminderSchedulePreview, ReminderTemplate, ReminderTiming, ReminderZoneOrigin,
    ScheduleReminder,
};
use workbench_protocol::namespaces::{
    ApprovalsCommand, ApprovalsEvent, ApprovalsQuery, ApprovalsReply, ConversationCommand,
    ConversationEvent, ConversationQuery, ConversationReply, ExecutionCommand, ExecutionEvent,
    ExecutionQuery, ExecutionReply, LanesCommand, LanesQuery, LanesReply, LegacyPendingQuery,
    LifecycleEvent, LifecycleQuery, LifecycleReply, ProjectionEvent, ProjectionQuery,
    ProjectionReply, QuestionGroupContextQuery, QuestionsCommand, QuestionsEvent, QuestionsQuery,
    QuestionsReply, WorkspaceEvent, WorkspaceQuery, WorkspaceReply,
};
use workbench_protocol::queries::*;
use workbench_protocol::views::*;
use workbench_protocol::wire::*;

pub fn project() -> ProjectId {
    ProjectId::new("proj-1").unwrap()
}
pub fn thread() -> ThreadId {
    ThreadId::new("thr-1").unwrap()
}
pub fn run() -> RunId {
    RunId::new("run-1").unwrap()
}
pub fn request(n: u32) -> RequestId {
    RequestId::new(format!("req-{n}")).unwrap()
}
pub fn session() -> SessionId {
    SessionId::new("sess-1").unwrap()
}
pub fn sub() -> SubscriptionId {
    SubscriptionId::new("sub-1").unwrap()
}
pub fn client() -> ClientId {
    ClientId::new("client-1").unwrap()
}
pub fn human() -> Provenance {
    Provenance::human(Surface::Web, client())
}
pub fn agent() -> Provenance {
    Provenance::agent(run())
}
pub fn cursor(epoch: u64, sequence: u64) -> EventCursor {
    EventCursor {
        core_epoch: InstanceEpoch(epoch),
        sequence: Sequence(sequence),
    }
}

pub fn status() -> CoreStatus {
    CoreStatus {
        tool_sandbox: workbench_protocol::handshake::ToolSandbox::Unavailable,
        state: CoreState::Ready,
        retention_reasons: vec![
            RetentionReason::ActiveTurn,
            RetentionReason::ConnectedClients,
        ],
        running: ActivityCounts {
            turns: 1,
            tool_calls: 2,
            waiting_lanes: 0,
            shell_jobs: 1,
            clients: 3,
        },
    }
}

pub fn build() -> BuildInfo {
    BuildInfo {
        name: "evorch".into(),
        version: "0.1.0".into(),
        revision: Some("abc1234".into()),
    }
}

pub fn client_hello() -> ClientHello {
    ClientHello {
        supported_versions: vec![ProtocolVersion::CURRENT],
        required_capabilities: vec![Capability::Commands.into(), Capability::Queries.into()],
        optional_capabilities: vec![Capability::SnapshotEvents.into()],
        client_build: build(),
        client_instance_id: client(),
        desired_core: Some(CoreIdentity::new("core-abc").unwrap()),
        local_surface: None,
    }
}

pub fn server_hello() -> ServerHello {
    ServerHello {
        protocol_version: ProtocolVersion::CURRENT,
        capabilities: Capability::ALL.to_vec(),
        server_build: build(),
        core: CoreIdentity::new("core-abc").unwrap(),
        instance_epoch: InstanceEpoch(7),
        limits: WireLimits::default(),
        status: status(),
    }
}

pub fn rejected() -> HandshakeRejected {
    HandshakeRejected {
        reason: RejectReason::MissingCapabilities,
        message: "missing".into(),
        supported_versions: vec![ProtocolVersion::CURRENT],
        missing_capabilities: vec![CapabilityName::new("approvals.v2").unwrap()],
        recommended_action: RecommendedAction::UpgradeCore,
    }
}

pub fn pref() -> ModelPreference {
    ModelPreference {
        profile: "default".into(),
        model: Some("gpt".into()),
        reasoning_effort: Some("high".into()),
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

pub fn send_chat() -> SendChat {
    SendChat {
        project: project(),
        thread: thread(),
        submission_id: SubmissionId::new("sub-a").unwrap(),
        composer_role: ComposerRole::Orchestrator,
        text: "hello\nworld".into(),
        skills: vec!["git".into()],
        attachments: vec![AttachmentId::new("att-1").unwrap()],
        model_preference: Some(pref()),
        fork_seed: Some(ForkSeed {
            source_run_id: RunId::new("run-0").unwrap(),
            context_len: MessageCount(9_007_199_254_740_993),
        }),
        thread_review: Some(
            workbench_protocol::namespaces::workspace::NewThreadReview::Inherit {
                expected_default: Some(
                    workbench_protocol::namespaces::settings::SandboxEscalationFeature {
                        mode: workbench_protocol::namespaces::settings::SandboxEscalationMode::Yolo,
                        escalate_to_user_on_deny: false,
                    },
                ),
            },
        ),
    }
}

pub fn target() -> ThreadTarget {
    ThreadTarget { thread: thread() }
}

/// One sample per command operation of every namespace.
pub fn commands() -> Vec<Command> {
    vec![
        Command::Conversation(ConversationCommand::SendChat(send_chat())),
        Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
            project: project(),
            thread: thread(),
            composer_role: ComposerRole::Worker,
            model_preference: None,
        })),
        Command::Conversation(ConversationCommand::CompactChat(target())),
        Command::Execution(ExecutionCommand::StopChat(StopChat {
            thread: thread(),
            expected_root: run(),
            expected: ObservedStop::RootOnly,
        })),
        Command::Execution(ExecutionCommand::StopRun(StopRun {
            thread: thread(),
            run: run(),
        })),
        Command::Conversation(ConversationCommand::DeliverFollowUpsNextTurn(target())),
        Command::Conversation(ConversationCommand::WithdrawFollowUp(WithdrawFollowUp {
            thread: thread(),
            run: run(),
            submission_id: SubmissionId::new("sub-a").unwrap(),
        })),
        Command::Conversation(ConversationCommand::ScheduleReminder(ScheduleReminder {
            project: project(), thread: thread(), client_operation_id: "operation-1".into(),
            timing: ReminderTiming::Once { due_at: UnixMillis(1_793_799_134_000) },
            body: "Review the results".into(),
        })),
        Command::Conversation(ConversationCommand::CancelReminder(CancelReminder {
            project: project(), thread: thread(), id: ReminderId::new("reminder-1").unwrap(),
        })),
        Command::Execution(ExecutionCommand::SubmitGoal(SubmitGoal {
            project: project(),
            thread: thread(),
            objective: "ship it".into(),
            references: vec![PacketReference {
                kind: ReferenceKind::Issue,
                value: "#12".into(),
            }],
            constraints: vec!["no network".into()],
            delegation: Some(Delegation::Reference {
                value: "packet-3".into(),
            }),
            thread_review: Some(workbench_protocol::namespaces::workspace::NewThreadReview::Reset),
        })),
        Command::Execution(ExecutionCommand::SetGoalReview(SetGoalReview {
            thread: thread(),
            goal: GoalId::new("goal-1").unwrap(),
            enabled: true,
        })),
        Command::Execution(ExecutionCommand::SetGoalChecksPaused(SetGoalChecksPaused {
            thread: thread(),
            goal: GoalId::new("goal-1").unwrap(),
            paused: false,
        })),
        Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
            AnswerUserQuestionGroup {
                thread: thread(),
                group_id: QuestionGroupId::new("qgroup-1").unwrap(),
                answers: vec![
                    QuestionGroupAnswer {
                        question_id: QuestionId::new("q-1").unwrap(),
                        question_revision: Revision(4),
                        answer: "yes".into(),
                    },
                    QuestionGroupAnswer {
                        question_id: QuestionId::new("q-2").unwrap(),
                        question_revision: Revision(4),
                        answer: "no".into(),
                    },
                ],
            },
        )),
        Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
            approval_id: ApprovalId::new("ap-1").unwrap(),
            core_epoch: InstanceEpoch(7),
            approval_revision: Revision(2),
            decision: ApprovalDecision::Deny,
        })),
        Command::Execution(ExecutionCommand::SetAgentWebToolsEnabled(SetAgentWebToolsEnabled { enabled: true })),
        Command::Execution(ExecutionCommand::StartInvocation(
            workbench_protocol::namespaces::execution::StartInvocation {
                invocation: workbench_protocol::ids::InvocationId::new("inv-1").unwrap(),
                project_root: "/work/project".into(),
                role: workbench_protocol::namespaces::execution::invocation::InvocationRole::Worker,
                prompt: "fix the failing test".into(),
                thread: None,
            },
        )),
        Command::Execution(ExecutionCommand::EndInvocation(
            workbench_protocol::namespaces::execution::EndInvocation {
                invocation: workbench_protocol::ids::InvocationId::new("inv-1").unwrap(),
                reason: workbench_protocol::namespaces::execution::invocation::EndReason::Interrupted,
            },
        )),
        Command::Conversation(ConversationCommand::ResolveProject {
            root: "/work/project".into(),
        }),
        Command::Conversation(ConversationCommand::CreateExecution(send_chat())),
        Command::Conversation(ConversationCommand::BranchThread {
            project: project(),
            thread: ThreadId::new("thr-fork").unwrap(),
            fork_seed: fork_point(),
        }),
        Command::Conversation(ConversationCommand::CreateGoal(SubmitGoal {
            project: project(),
            thread: thread(),
            objective: "ship it".into(),
            references: Vec::new(),
            constraints: Vec::new(),
            delegation: Some(Delegation::Direct),
            thread_review: Some(workbench_protocol::namespaces::workspace::NewThreadReview::Set {
                value: workbench_protocol::namespaces::settings::SandboxEscalationFeature {
                    mode: workbench_protocol::namespaces::settings::SandboxEscalationMode::User,
                    escalate_to_user_on_deny: true,
                },
            }),
        })),
        Command::Conversation(ConversationCommand::BeginAttachment {
            project: project(),
            thread: thread(),
            client_upload_id: "draft-1".into(),
            filename: "picture.png".into(),
            media_type_hint: "image/png".into(),
            byte_length: 1,
        }),
        Command::Conversation(ConversationCommand::AppendAttachment {
            upload_id: AttachmentId::new("att-1").unwrap(),
            offset: 0,
            data_base64: "AA==".into(),
        }),
        Command::Conversation(ConversationCommand::FinishAttachment {
            upload_id: AttachmentId::new("att-1").unwrap(),
        }),
        Command::Conversation(ConversationCommand::DiscardAttachment {
            attachment_id: AttachmentId::new("att-1").unwrap(),
        }),
        Command::Lanes(LanesCommand::ManageLane(workbench_protocol::lane_management::ManageLane { request: serde_json::from_value(serde_json::json!({"operation_id":"manage-1","lane_id":"lane-1","expected_management_revision":"1","action":{"type":"set_policy","payload":{"policy":"summary"}}})).unwrap(), expected_family_revision: None })),
        Command::Lanes(LanesCommand::CloseLane(workbench_protocol::lane_management::CloseLane {
            lane_id: workbench_protocol::lane_attention::LaneId::new("lane-1").unwrap(),
            kind: workbench_protocol::lane_management::HumanLaneCloseKind::Discard,
            ready_seq: Some(workbench_protocol::wire::Sequence(3)),
            expected_management_revision: Revision(1),
            expected_request_revision: Revision(2),
            note: "superseded by another lane".into(),
        })),
    ]
}

fn page<T>(items: Vec<T>) -> Page<T> {
    Page {
        items,
        next_cursor: Some(PageCursor::new("cur-2").unwrap()),
        snapshot_revision: Revision(100),
    }
}

pub fn page_req() -> PageRequest {
    PageRequest {
        cursor: Some(PageCursor::new("cur-1").unwrap()),
        limit: 25,
    }
}

pub fn pending() -> PendingQuery {
    PendingQuery {
        thread: Some(thread()),
        pending_only: true,
        page: page_req(),
    }
}

/// One sample per query operation of every namespace.
pub fn queries() -> Vec<Query> {
    let mut values = vec![
        Query::Lifecycle(LifecycleQuery::GetCoreStatus),
        Query::Workspace(WorkspaceQuery::ListProjects(page_req())),
        Query::Workspace(WorkspaceQuery::ListThreads(ListThreads {
            project: project(),
            page: PageRequest::default(),
        })),
        Query::Workspace(WorkspaceQuery::GetThread(target())),
        Query::Execution(ExecutionQuery::ListRuns(ThreadQuery {
            thread: thread(),
            page: page_req(),
        })),
        Query::Questions(QuestionsQuery::ListQuestions(pending())),
        Query::Questions(QuestionsQuery::GetQuestionGroupContext(
            QuestionGroupContextQuery {
                thread: thread(),
                group_id: QuestionGroupId::new("qgroup-1").unwrap(),
            },
        )),
        Query::Questions(QuestionsQuery::GetLegacyPendingQuestions(
            LegacyPendingQuery {
                thread: Some(thread()),
                page: page_req(),
            },
        )),
        Query::Approvals(ApprovalsQuery::ListApprovals(pending())),
        Query::Conversation(ConversationQuery::GetInputReceipts(ThreadQuery {
            thread: thread(),
            page: page_req(),
        })),
        Query::Projection(ProjectionQuery::GetCommandReceipt {
            request_id: request(3),
        }),
        Query::Conversation(ConversationQuery::ReadCommittedHistory(
            ReadCommittedHistory {
                direction: Default::default(),
                thread: thread(),
                run: Some(run()),
                page: page_req(),
            },
        )),
        Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: BodyId::new("body-1").unwrap(),
            offset: ByteOffset(65_536),
            max_bytes: 65_536,
        })),
        Query::Approvals(ApprovalsQuery::GetApprovalInput(GetApprovalInput {
            approval_id: ApprovalId::new("ap-1").unwrap(),
            core_epoch: InstanceEpoch(7),
            approval_revision: Revision(2),
            offset: ByteOffset(0),
            max_bytes: 65_536,
        })),
        Query::Projection(ProjectionQuery::ReadSnapshot(ReadSnapshot {
            snapshot_id: SnapshotId::new("snap-1").unwrap(),
            page: page_req(),
        })),
    ];
    values.push(Query::Execution(ExecutionQuery::ReadShellOutput(
        workbench_protocol::namespaces::execution::shell::ReadShellOutput {
            thread: thread(),
            run: run(),
            job_uid: "shell-uid".into(),
            offset: 0,
            max_bytes: 65536,
        },
    )));
    values.push(Query::Lanes(LanesQuery::GetLaneManagement {
        lane_id: workbench_protocol::lane_attention::LaneId::new("lane-1").unwrap(),
    }));
    values.push(Query::Lanes(LanesQuery::GetThreadLaneManagement {
        thread_id: thread(),
    }));
    values.push(Query::Conversation(ConversationQuery::ListReminders(
        ListReminders {
            project: project(),
            thread: thread(),
            status: ReminderListStatus::Active,
            page: page_req(),
        },
    )));
    values.push(Query::Conversation(ConversationQuery::GetReminderTemplate(
        GetReminderTemplate {
            project: project(),
            thread: thread(),
            id: ReminderId::new("reminder-1").unwrap(),
        },
    )));
    values.push(Query::Conversation(
        ConversationQuery::PreviewReminderSchedule(PreviewReminderSchedule {
            project: project(),
            thread: thread(),
            rule: "Mon-Fri 09:00".into(),
            timezone: Some("Asia/Tokyo".into()),
            end: ReminderEnd::Count { count: 10 },
        }),
    ));
    values
}

pub fn controls() -> Vec<Control> {
    vec![
        Control::Subscribe(Subscribe {
            scope: SubscriptionScope::Thread { thread: thread() },
            after: Some(cursor(7, 41)),
        }),
        Control::Unsubscribe {
            subscription_id: sub(),
        },
        Control::Ping { nonce: Nonce(1) },
        Control::Pong { nonce: Nonce(1) },
    ]
}

pub fn thread_summary() -> ThreadSummary {
    ThreadSummary {
        archived: false,
        pinned: false,
        tree: None,
        id: thread(),
        project: project(),
        title: "Fix login".into(),
        state: ThreadState::WaitingForUser,
        lead_thread: Some(ThreadId::new("thr-lead").unwrap()),
        branch_origin: None,
        lane: false,
        lane_delivery_scan_stalled: false,
        plan_progress: None,
        reminders: None,
        revision: Revision(12),
        updated_at: UnixMillis(1_793_799_134_000),
    }
}

pub fn fork_point() -> ForkSeed {
    ForkSeed {
        source_run_id: run(),
        context_len: MessageCount(2),
    }
}

pub fn branched_thread() -> ThreadSummary {
    ThreadSummary {
        archived: false,
        pinned: false,
        tree: None,
        id: ThreadId::new("thr-fork").unwrap(),
        lead_thread: None,
        branch_origin: Some(BranchOrigin {
            parent_thread: thread(),
            point: fork_point(),
        }),
        ..thread_summary()
    }
}

/// A detached lane's thread: no lead is known, yet it is a lane.
pub fn lane_thread() -> ThreadSummary {
    ThreadSummary {
        id: ThreadId::new("thr-lane").unwrap(),
        lead_thread: None,
        lane: true,
        ..thread_summary()
    }
}

/// A thread whose lane delivery attempts have failed repeatedly.
pub fn stalled_thread() -> ThreadSummary {
    ThreadSummary {
        id: ThreadId::new("thr-stalled").unwrap(),
        lane_delivery_scan_stalled: true,
        ..thread_summary()
    }
}

pub fn run_summary() -> RunSummary {
    RunSummary {
        id: run(),
        thread: thread(),
        parent_run: Some(RunId::new("run-0").unwrap()),
        role: RunRole::Worker,
        phase: RunPhase::WaitingForUser,
        waiting_kind: Some(RunWaitingKind::BlockingQuestions),
        idle_compact_due_at: Some(UnixMillis(1_793_799_734_000)),
        automatic_wake_failure: None,
        context: Some(RunContextUsage {
            used_tokens: 3_000,
            window_tokens: 12_000,
        }),
        revision: Revision(3),
    }
}

/// A question whose group was replaced: cancelled, unanswered, and naming the replacement.
fn superseded_question() -> QuestionView {
    let mut view = question(QuestionTarget::User);
    view.id = QuestionId::new("q-old").unwrap();
    view.group.id = QuestionGroupId::new("qgroup-0").unwrap();
    view.group.superseded_by = Some(QuestionGroupId::new("qgroup-1").unwrap());
    view.answer = None;
    view.cancelled = true;
    view
}

/// A question of the group that replaced it.
fn replacing_question() -> QuestionView {
    let mut view = question(QuestionTarget::User);
    view.group.replaces = Some(QuestionReplacement {
        group: QuestionGroupId::new("qgroup-0").unwrap(),
        asked_at: UnixMillis(1_700_000_000_000),
    });
    view.answer = None;
    view
}

pub fn question(target: QuestionTarget) -> QuestionView {
    QuestionView {
        id: QuestionId::new("q-1").unwrap(),
        requester: QuestionRequester {
            run: run(),
            thread: thread(),
            root_run: RunId::new("run-root").unwrap(),
        },
        target,
        management_revision: Revision(2),
        routing_revision: Revision(1),
        blocking: true,
        group: QuestionGroupInfo {
            id: QuestionGroupId::new("qgroup-1").unwrap(),
            title: "Release plan".into(),
            index: 0,
            size: 2,
            superseded_by: None,
            replaces: None,
        },
        heading: "Proceed".into(),
        body: "Proceed?".into(),
        options: vec!["yes".into(), "no".into()],
        routed_by_lead: false,
        lead_note: None,
        answer: Some(QuestionAnswer {
            text: "yes".into(),
            answered_by: Some(human()),
        }),
        cancelled: false,
        revision: Revision(5),
        sequence: QuestionOrder(1),
        raised_by: agent(),
    }
}

pub fn approval() -> ApprovalView {
    ApprovalView {
        id: ApprovalId::new("ap-1").unwrap(),
        core_epoch: InstanceEpoch(7),
        revision: Revision(2),
        thread: thread(),
        run: run(),
        tool_name: "shell".into(),
        summary: "rm -rf build".into(),
        summary_truncated: false,
        input_bytes: ByteOffset(22),
        state: ApprovalState::Pending,
        decided_by: Some(human()),
    }
}

pub fn receipt() -> InputReceipt {
    InputReceipt {
        submission_id: SubmissionId::new("sub-a").unwrap(),
        thread: thread(),
        run: Some(run()),
        state: InputReceiptState::Delivered,
        revision: Revision(8),
        sent_by: human(),
        preview: None,
        not_delivered: None,
    }
}

pub fn message(content: MessageContent) -> CommittedMessage {
    CommittedMessage {
        agent_input: None,
        thread: thread(),
        run: run(),
        index: Sequence(17),
        role: MessageRole::Assistant,
        content,
        tool: None,
        submission_id: None,
        context_len: None,
        compaction: None,
        reminder: None,
        presentation: None,
    }
}

pub fn presented_artifact(
    id: u8,
    title: &str,
    media_type: &str,
) -> workbench_protocol::namespaces::artifacts::PresentedArtifactView {
    workbench_protocol::namespaces::artifacts::PresentedArtifactView {
        artifact_id: format!("artifact-{id:032x}"),
        digest: format!("{id:064x}"),
        title: title.into(),
        caption: None,
        media_type: media_type.into(),
    }
}

pub fn artifacts_message() -> CommittedMessage {
    use workbench_protocol::namespaces::artifacts::ArtifactPresentationView;
    CommittedMessage {
        role: MessageRole::Artifacts,
        presentation: Some(Box::new(ArtifactPresentationView {
            title: Some("Compare".into()),
            caption: Some("two\nlines".into()),
            artifacts: vec![
                presented_artifact(1, "Before", "image/png"),
                workbench_protocol::namespaces::artifacts::PresentedArtifactView {
                    caption: Some("report".into()),
                    ..presented_artifact(2, "After", "text/html")
                },
            ],
        })),
        ..message(MessageContent::Inline {
            text: String::new(),
        })
    }
}

pub fn boundary_message() -> CommittedMessage {
    CommittedMessage {
        role: MessageRole::TurnBoundary,
        index: Sequence(18),
        context_len: Some(MessageCount(2)),
        ..message(MessageContent::Inline {
            text: String::new(),
        })
    }
}

pub fn agent_input_message() -> CommittedMessage {
    CommittedMessage {
        role: MessageRole::AgentInput,
        index: Sequence(20),
        agent_input: Some(Box::new(AgentInputView {
            kind: AgentInputKind::CompletionNotice,
            topic: None,
            summary: Some("finished: parser fixed".into()),
            sender_run: Some(RunId::new("run-2").unwrap()),
            sender_thread: None,
            lane: None,
            item_id: Some("msg-4".into()),
            truncated_from_bytes: None,
        })),
        ..message(MessageContent::Inline {
            text: "[agent-message id=msg-4]\nparser fixed".into(),
        })
    }
}

pub fn compaction_message(origin: CompactionOrigin) -> CommittedMessage {
    CommittedMessage {
        role: MessageRole::Compaction,
        index: Sequence(19),
        compaction: Some(CompactionView {
            origin,
            tokens_before: 182_000,
            tokens_after: 24_000,
            operation: Some("compaction-7".into()),
            context_window_tokens: 200_000,
            threshold_percent: 80,
            range_start: 12,
            range_end: 40,
            checkpoint_id: "ckpt-7".into(),
            checkpoint_id_truncated: false,
        }),
        ..message(MessageContent::Inline {
            text: "The work so far, in short.".into(),
        })
    }
}

pub fn body_ref() -> BodyRef {
    BodyRef {
        body_id: BodyId::new("body-1").unwrap(),
        total_bytes: ByteOffset(1 << 40),
    }
}

pub fn command_reply() -> CommandReply {
    CommandReply {
        disposition: CommandDisposition::Accepted,
        submission_id: Some(SubmissionId::new("sub-a").unwrap()),
        run_id: Some(run()),
        thread_revision: Some(Revision(13)),
        result: None,
    }
}

/// One sample per event of every namespace.
pub fn ui_events() -> Vec<UiEvent> {
    vec![
        UiEvent::Lifecycle(LifecycleEvent::CoreStatusChanged { status: status() }),
        UiEvent::Workspace(WorkspaceEvent::ThreadChanged {
            thread: thread_summary(),
        }),
        UiEvent::Execution(ExecutionEvent::ShellJobChanged { job: shell_job() }),
        UiEvent::Execution(ExecutionEvent::ShellJobOutput {
            thread: thread(),
            run: run(),
            job_uid: "shell-uid".into(),
            offset: 7,
            chunk: "tail\n".into(),
        }),
        UiEvent::Execution(ExecutionEvent::RunChanged { run: run_summary() }),
        UiEvent::Execution(ExecutionEvent::ToolStarted {
            tool: tool_activity(),
        }),
        UiEvent::Execution(ExecutionEvent::ToolFinished {
            thread: thread(),
            run: run(),
            call_id: "call-1".into(),
            status: workbench_protocol::namespaces::execution::ToolActivityStatus::Succeeded,
            duration_ms: Some(1240),
        }),
        UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt: receipt() }),
        UiEvent::Conversation(ConversationEvent::ReminderChanged {
            thread: thread(),
            id: ReminderId::new("reminder-1").unwrap(),
            revision: Revision(2),
        }),
        UiEvent::Conversation(ConversationEvent::HistoryInvalidated { thread: thread() }),
        UiEvent::Questions(QuestionsEvent::QuestionChanged {
            question: question(QuestionTarget::Lead {
                lead_thread: ThreadId::new("thr-lead").unwrap(),
                lead_run: RunId::new("run-lead").unwrap(),
            }),
        }),
        UiEvent::Approvals(ApprovalsEvent::ApprovalChanged {
            approval: approval(),
        }),
        UiEvent::Conversation(ConversationEvent::MessageCommitted {
            message: message(MessageContent::Body(body_ref())),
        }),
        UiEvent::Conversation(ConversationEvent::ComposingChanged {
            thread: thread(),
            run: run(),
            preview: Some(ComposingPreview {
                text: Some("Working on it…".into()),
                reasoning: Some(ReasoningPreview {
                    text: "Checking the plan".into(),
                    truncated: false,
                }),
                tools: vec![PreparingTool {
                    index: 1,
                    call_id: Some("call-1".into()),
                    name: "shell".into(),
                    received_bytes: ReceivedBytes(42),
                    arguments_tail: "{\"command\":\"ls".into(),
                }],
            }),
        }),
        UiEvent::Conversation(ConversationEvent::CompactionChanged(compaction_live(
            CompactionLiveState::Running {
                mode: Some(CompactionPath::ModelSummary),
                preview: "The goal is".into(),
                preview_truncated: true,
            },
        ))),
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::SlowSubscriber,
        }),
        UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::CoreShuttingDown,
        }),
    ]
}

pub fn event_envelope(event: UiEvent) -> EventEnvelope {
    EventEnvelope {
        subscription_id: sub(),
        cursor: cursor(7, 42),
        caused_by_request_id: Some(request(1)),
        event,
    }
}

pub fn error() -> WorkbenchError {
    WorkbenchError::stale_revision(Revision(1), Revision(2)).for_request(request(1))
}

pub fn query_replies() -> Vec<QueryReply> {
    vec![
        QueryReply::Lanes(LanesReply::LaneManagement(
            workbench_protocol::lane_management::LaneManagementState {
                lane_id: workbench_protocol::lane_attention::LaneId::new("lane-1").unwrap(),
                thread_id: thread(),
                lead_thread_id: None,
                policy: workbench_protocol::lane_management::LaneManagementPolicy::Detached,
                management_revision: Revision(2),
                detached_since_management_revision: Some(Revision(2)),
                family_revision: None,
                lead_execution: Some(workbench_protocol::lane_management::LeadExecution::Live),
            },
        )),
        QueryReply::Lifecycle(LifecycleReply::CoreStatus(status())),
        QueryReply::Workspace(WorkspaceReply::Projects(page(vec![ProjectSummary {
            id: project(),
            display_name: "evorch".into(),
            thread_count: 4,
            revision: Revision(1),
        }]))),
        QueryReply::Workspace(WorkspaceReply::Threads(page(vec![thread_summary()]))),
        QueryReply::Workspace(WorkspaceReply::Thread(Box::new(ThreadView {
            summary: thread_summary(),
            root_run: Some(run()),
            active_run: None,
            pending_questions: 1,
            pending_approvals: 0,
            queued_follow_ups: 2,
        }))),
        QueryReply::Execution(ExecutionReply::Runs(page(vec![run_summary()]))),
        QueryReply::Execution(ExecutionReply::ShellOutput(
            workbench_protocol::namespaces::execution::shell::ShellOutput {
                thread: thread(),
                run: run(),
                job_uid: "shell-uid".into(),
                available_from: 7,
                offset: 7,
                chunk: "tail\n".into(),
                output_end: 12,
            },
        )),
        QueryReply::Questions(QuestionsReply::Questions(page(vec![
            question(QuestionTarget::User),
            superseded_question(),
            replacing_question(),
        ]))),
        QueryReply::Questions(QuestionsReply::GroupContext(QuestionGroupContextView {
            group: QuestionGroupId::new("qgroup-1").unwrap(),
            reports: vec![QuestionContextReport {
                lane_thread: thread(),
                seq: Sequence(3),
                placement: QuestionContextPlacement::Before,
                explicit: true,
                summary: "Two environments exist".into(),
                created_at: UnixMillis(1_700_000_000_000),
                // Every resolution state and every reason a reference can be unavailable for.
                refs: serde_json::from_value(serde_json::json!([
                    {"claim": {"kind": "artifact", "id": "artifact-0123456789abcdef0123456789abcdef"},
                        "resolution": {"state": "unavailable", "reason": "not_found"}},
                    {"claim": {"kind": "pull_request", "repo": "turtton/evorch", "number": "7"},
                        "resolution": {"state": "unavailable", "reason": "unlinked"}},
                    {"claim": {"kind": "artifact", "id": "artifact-0123456789abcdef0123456789abcdef"},
                        "resolution": {"state": "unavailable", "reason": "denied"}},
                    {"claim": {"kind": "artifact", "id": "artifact-0123456789abcdef0123456789abcdef"},
                        "resolution": {"state": "unavailable", "reason": "unverified"}},
                    {"claim": {"kind": "pull_request", "repo": "turtton/evorch", "number": "8"},
                        "resolution": {"state": "unavailable", "reason": "unreadable"}},
                    {"claim": {"kind": "pull_request", "repo": "turtton/evorch", "number": "9"},
                        "resolution": {"state": "pull_request", "card": {
                            "pull_request": {"provider": "github", "host": "github.com",
                                "repository": "turtton/evorch", "number": "9"},
                            "link_revision": "1"}}},
                    {"claim": {"kind": "path", "path": "out/report.html"}}
                ]))
                .unwrap(),
                unreadable_refs: 1,
            }],
            unreadable_reports: 2,
            // Every kind of claim a question group makes and every resolution only it has.
            refs: serde_json::from_value(serde_json::json!([
                {"claim": {"kind": "lane_report", "lane_id": "lane-1", "seq": "3"}, "origin": "lead",
                    "resolution": {"state": "lane_report", "lane_thread": "thread-2",
                        "status": "ready", "summary": "Two environments exist",
                        "created_at": "1700000000000"}},
                {"claim": {"kind": "artifact", "id": "artifact-0123456789abcdef0123456789abcdef"},
                    "origin": "lead",
                    "resolution": {"state": "unavailable", "reason": "denied"}},
                {"claim": {"kind": "pull_request", "repo": "turtton/evorch", "number": "9"},
                    "origin": "lead",
                    "resolution": {"state": "pull_request", "card": {
                        "pull_request": {"provider": "github", "host": "github.com",
                            "repository": "turtton/evorch", "number": "9"},
                        "link_revision": "1"}}},
                {"claim": {"kind": "plan_task", "task_id": "task-1"}, "origin": "lead",
                    "resolution": {"state": "plan_task", "title": "Ship the release",
                        "status": "in_progress"}},
                {"claim": {"kind": "plan_task", "task_id": "task-2"}, "origin": "lead",
                    "resolution": {"state": "plan_task", "title": "Announce it"}},
                {"claim": {"kind": "run", "run": "run-7"}, "origin": "lead",
                    "resolution": {"state": "run", "thread": "thread-2"}},
                {"claim": {"kind": "run", "run": "run-9"}, "origin": "lead_and_wake",
                    "resolution": {"state": "run", "thread": "thread-2"}},
                {"claim": {"kind": "lane_report", "lane_id": "lane-2", "seq": "1"}, "origin": "wake",
                    "resolution": {"state": "unavailable", "reason": "not_found"}},
                {"claim": {"kind": "reminder", "id": "reminder-1"}, "origin": "wake",
                    "resolution": {"state": "reminder", "due_at": "1700000000000",
                        "summary": "Check the deployment"}}
            ]))
            .unwrap(),
            unreadable_refs: 1,
            wake: Some(workbench_protocol::QuestionWakeView {
                omitted: 3,
                total: 6,
                overflow: true,
                incomplete: true,
            }),
        })),
        QueryReply::Questions(QuestionsReply::LegacyPending(page(vec![
            LegacyPendingQuestionsEntry {
                thread: Some(thread()),
                lane: true,
                count: 2,
            },
        ]))),
        QueryReply::Approvals(ApprovalsReply::Approvals(page(vec![approval()]))),
        QueryReply::Conversation(ConversationReply::InputReceipts(page(vec![receipt()]))),
        QueryReply::Conversation(ConversationReply::Reminders(ReminderPage {
            summary: Default::default(),
            default_zone: ReminderDefaultZone {
                name: "Asia/Tokyo".into(),
                origin: ReminderZoneOrigin::Host,
            },
            reminders: page(vec![]),
        })),
        QueryReply::Conversation(ConversationReply::ReminderTemplate(ReminderTemplate {
            id: ReminderId::new("reminder-1").unwrap(),
            active: true,
            creator: ReminderCreator::Human,
            body: "Review the results".into(),
            timing: ReminderTiming::Repeat {
                rule: "Mon-Fri 09:00".into(),
                timezone: Some("Asia/Tokyo".into()),
                end: ReminderEnd::Count { count: 10 },
            },
            zone_origin: Some(ReminderZoneOrigin::Host),
        })),
        QueryReply::Conversation(ConversationReply::ReminderSchedulePreview(
            ReminderSchedulePreview::Invalid {
                code: "invalid_rule".into(),
                message: "the shortest interval is 60 minutes".into(),
            },
        )),
        QueryReply::Projection(ProjectionReply::CommandReceipt(CommandReceipt {
            request_id: request(3),
            state: CommandReceiptState::Applied {
                reply: command_reply(),
            },
        })),
        QueryReply::Conversation(ConversationReply::CommittedHistory(page(vec![
            message(MessageContent::Inline { text: "hi".into() }),
            message(MessageContent::Body(body_ref())),
            boundary_message(),
        ]))),
        QueryReply::Projection(ProjectionReply::Body(BodyChunk {
            body_id: BodyId::new("body-1").unwrap(),
            offset: ByteOffset(0),
            text: "héllo".into(),
            total_bytes: ByteOffset(10),
            next_offset: Some(ByteOffset(6)),
        })),
        QueryReply::Approvals(ApprovalsReply::ApprovalInput(ApprovalInputChunk {
            approval_id: ApprovalId::new("ap-1").unwrap(),
            core_epoch: InstanceEpoch(7),
            approval_revision: Revision(2),
            offset: ByteOffset(0),
            text: "héllo".into(),
            total_bytes: ByteOffset(10),
            next_offset: Some(ByteOffset(6)),
        })),
        QueryReply::Projection(ProjectionReply::Snapshot(SnapshotPage {
            snapshot_id: SnapshotId::new("snap-1").unwrap(),
            high_water: cursor(7, 40),
            page: page(vec![SnapshotItem::CoreStatus(status())]),
        })),
    ]
}

pub fn reply_payloads() -> Vec<ReplyPayload> {
    vec![
        ReplyPayload::Command(command_reply()),
        ReplyPayload::Query(QueryReply::Lifecycle(LifecycleReply::CoreStatus(status()))),
        ReplyPayload::SubscriptionStarted(SubscriptionStarted {
            subscription_id: sub(),
            snapshot_id: Some(SnapshotId::new("snap-1").unwrap()),
            high_water: cursor(7, 40),
            initial_page: Some(Page {
                items: vec![
                    SnapshotItem::CoreStatus(status()),
                    SnapshotItem::Thread(thread_summary()),
                    SnapshotItem::ToolActivity(tool_activity()),
                    SnapshotItem::Compaction(compaction_live(CompactionLiveState::Running {
                        mode: None,
                        preview: String::new(),
                        preview_truncated: false,
                    })),
                    SnapshotItem::ShellJob(shell_job()),
                ],
                next_cursor: None,
                snapshot_revision: Revision(99),
            }),
        }),
        ReplyPayload::Unsubscribed {
            subscription_id: sub(),
        },
        ReplyPayload::Pong { nonce: Nonce(1) },
        ReplyPayload::Ack,
    ]
}

pub fn envelope(n: u32, body: RequestBody) -> RequestEnvelope {
    RequestEnvelope {
        request_id: request(n),
        session_id: session(),
        body,
    }
}

/// Every command sample: the ones in this module and those of the areas (see
/// [`areas`]). Use these where the whole protocol is meant.
pub fn all_commands() -> Vec<Command> {
    commands().into_iter().chain(areas::commands()).collect()
}

pub fn all_queries() -> Vec<Query> {
    queries().into_iter().chain(areas::queries()).collect()
}

pub fn all_ui_events() -> Vec<UiEvent> {
    ui_events().into_iter().chain(areas::ui_events()).collect()
}

pub fn all_query_replies() -> Vec<QueryReply> {
    query_replies()
        .into_iter()
        .chain(areas::query_replies())
        .collect()
}

pub fn compaction_live(state: CompactionLiveState) -> CompactionLiveView {
    CompactionLiveView {
        thread: thread(),
        run: run(),
        operation: "compaction-7".into(),
        state,
    }
}

pub fn tool_activity() -> workbench_protocol::namespaces::execution::ToolActivityView {
    workbench_protocol::namespaces::execution::ToolActivityView {
        thread: thread(),
        run: run(),
        call_id: "call-1".into(),
        parent_call_id: Some("call-0".into()),
        tool_name: "shell".into(),
        input_summary: Some("cargo test".into()),
        input: Some(MessageContent::Inline {
            text: "command: cargo test".into(),
        }),
        shell_poll_handle: Some("job-7".into()),
        elapsed_ms: 1200,
    }
}
pub fn tool_call() -> ToolCallView {
    ToolCallView {
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        parent_call_id: Some("call-0".into()),
        input_summary: Some("cargo test".into()),
        input: Some(MessageContent::Inline {
            text: "command: cargo test".into(),
        }),
        status: ToolCallStatus::Failed,
        duration_ms: Some(1240),
        detail: Some(MessageContent::Body(body_ref())),
    }
}

pub fn tool_message() -> CommittedMessage {
    CommittedMessage {
        role: MessageRole::Tool,
        tool: Some(tool_call()),
        ..message(MessageContent::Inline {
            text: "exit code 1".into(),
        })
    }
}

pub fn shell_job() -> workbench_protocol::namespaces::execution::shell::ShellJobView {
    use workbench_protocol::namespaces::execution::shell::*;
    ShellJobView {
        thread: thread(),
        run: run(),
        job_uid: "shell-uid".into(),
        handle: "job-1".into(),
        source_call_id: Some("call-1".into()),
        command: Some("cargo check".into()),
        state: ShellJobState::Running,
        exit_code: None,
        observed_seq: 7,
    }
}

/// A thread whose plan has 3 of 7 tasks without subtasks completed.
pub fn planned_thread() -> ThreadSummary {
    ThreadSummary {
        archived: false,
        pinned: false,
        tree: None,
        id: ThreadId::new("thr-planned").unwrap(),
        plan_progress: Some(ThreadPlanProgress {
            completed: 3,
            total: 7,
        }),
        ..thread_summary()
    }
}
