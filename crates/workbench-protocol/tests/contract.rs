//! Negotiation, rejection of bad requests, provenance and size limits.

mod common;

use common::*;
use serde_json::json;
use workbench_protocol::commands::*;
use workbench_protocol::envelope::*;
use workbench_protocol::errors::*;
use workbench_protocol::events::*;
use workbench_protocol::framing::encode_frame;
use workbench_protocol::handshake::*;
use workbench_protocol::ids::*;
use workbench_protocol::limits::*;
use workbench_protocol::management::{
    ActionAvailability, ActionState, DenialReason, MemoryAction, MemoryState, MemoryStatus,
};
use workbench_protocol::namespaces::conversation::{
    CompactionLiveState, CompactionLiveView, CompactionPath,
};
use workbench_protocol::namespaces::diagnostics::ReadOutcome;
use workbench_protocol::namespaces::memory::{
    MAX_PREVIEW_BYTES, MemoryPage, MemoryReply, MemoryScope, MemorySummary,
};
use workbench_protocol::namespaces::{
    ConversationCommand, ConversationEvent, ConversationReply, ExecutionCommand, LifecycleReply,
    ProjectionQuery, ProjectionReply, QuestionsCommand, QuestionsEvent, QuestionsReply,
    WorkspaceEvent, WorkspaceQuery, WorkspaceReply,
};
use workbench_protocol::operation::{OperationState, OperationView};
use workbench_protocol::queries::*;
use workbench_protocol::validation::ValidationError;
use workbench_protocol::views::*;
use workbench_protocol::wire::*;

fn offer<'a>(
    core: &'a CoreIdentity,
    versions: &'a [ProtocolVersion],
    capabilities: &'a [Capability],
) -> ServerOffer<'a> {
    ServerOffer {
        core,
        versions,
        capabilities,
    }
}

fn core() -> CoreIdentity {
    CoreIdentity::new("core-abc").unwrap()
}

// --- handshake ---------------------------------------------------------

#[test]
fn negotiation_picks_the_highest_common_version_and_requested_capabilities() {
    let core = core();
    let versions = [ProtocolVersion(1), ProtocolVersion(2)];
    let mut hello = client_hello();
    hello.supported_versions = vec![ProtocolVersion(1), ProtocolVersion(2), ProtocolVersion(3)];
    hello.optional_capabilities = vec![
        Capability::SnapshotEvents.into(),
        CapabilityName::new("from_the_future.v9").unwrap(),
        Capability::SafeRestart.into(), // asked for but not offered: dropped, not fatal
    ];
    let offered = [
        Capability::Queries,
        Capability::Commands,
        Capability::SnapshotEvents,
    ];
    let negotiated = negotiate(&hello, &offer(&core, &versions, &offered)).unwrap();
    assert_eq!(negotiated.version, ProtocolVersion(2));
    assert_eq!(
        negotiated.capabilities,
        [
            Capability::Commands,
            Capability::Queries,
            Capability::SnapshotEvents
        ]
    );
}

#[test]
fn version_mismatch_is_rejected_with_a_direction() {
    let core = core();
    let hello = client_hello();
    let future_version = ProtocolVersion(ProtocolVersion::CURRENT.0 + 1);
    let newer_core =
        negotiate(&hello, &offer(&core, &[future_version], &Capability::ALL)).unwrap_err();
    assert_eq!(newer_core.reason, RejectReason::UnsupportedVersion);
    assert_eq!(
        newer_core.recommended_action,
        RecommendedAction::UpgradeClient
    );
    assert_eq!(newer_core.supported_versions, [future_version]);

    let mut newer_client = client_hello();
    newer_client.supported_versions = vec![future_version];
    let rejected = negotiate(
        &newer_client,
        &offer(&core, &[ProtocolVersion::CURRENT], &Capability::ALL),
    )
    .unwrap_err();
    assert_eq!(rejected.recommended_action, RecommendedAction::UpgradeCore);
}

#[test]
fn missing_and_unknown_required_capabilities_are_rejected_by_name() {
    let core = core();
    let mut hello = client_hello();
    hello.required_capabilities = vec![
        Capability::Commands.into(),
        Capability::Approvals.into(),
        CapabilityName::new("teleport.v1").unwrap(),
    ];
    let rejected = negotiate(
        &hello,
        &offer(&core, &[ProtocolVersion::CURRENT], &[Capability::Commands]),
    )
    .unwrap_err();
    assert_eq!(rejected.reason, RejectReason::MissingCapabilities);
    let names: Vec<&str> = rejected
        .missing_capabilities
        .iter()
        .map(CapabilityName::as_str)
        .collect();
    assert_eq!(names, ["approvals.v1", "teleport.v1"]);
}

#[test]
fn a_different_core_and_a_malformed_hello_are_rejected() {
    let other = CoreIdentity::new("core-other").unwrap();
    let rejected = negotiate(
        &client_hello(),
        &offer(&other, &[ProtocolVersion::CURRENT], &Capability::ALL),
    )
    .unwrap_err();
    assert_eq!(rejected.reason, RejectReason::CoreMismatch);

    let mut hello = client_hello();
    hello.supported_versions.clear();
    let rejected = negotiate(
        &hello,
        &offer(&core(), &[ProtocolVersion::CURRENT], &Capability::ALL),
    )
    .unwrap_err();
    assert_eq!(rejected.reason, RejectReason::InvalidHello);
}

#[test]
fn unknown_capability_in_a_server_hello_is_not_silently_accepted() {
    let mut wire = serde_json::to_value(server_hello()).unwrap();
    wire["capabilities"] = json!(["commands.v1", "teleport.v1"]);
    assert!(serde_json::from_value::<ServerHello>(wire).is_err());
}

#[test]
fn wire_limits_defaults_match_the_spec_and_bad_values_are_refused() {
    let limits = WireLimits::default();
    assert_eq!(limits.max_frame_bytes, 1024 * 1024);
    assert_eq!(limits.max_body_chunk_bytes, 64 * 1024);
    assert_eq!(limits.max_in_flight_requests, 64);
    limits.validate().unwrap();

    let broken: [fn(&mut WireLimits); 6] = [
        |l| l.max_frame_bytes = 0,
        |l| l.max_frame_bytes = HARD_MAX_FRAME_BYTES + 1,
        |l| l.max_body_chunk_bytes = l.max_frame_bytes,
        |l| l.max_in_flight_requests = 0,
        |l| l.subscription_queue_events = 0,
        |l| l.subscription_queue_bytes = 1,
    ];
    for mutate in broken {
        let mut l = WireLimits::default();
        mutate(&mut l);
        assert!(l.validate().is_err(), "{l:?}");
    }
}

// --- request decoding ---------------------------------------------------

fn decode(value: serde_json::Value) -> Result<RequestEnvelope, RequestRejection> {
    decode_request(&serde_json::to_vec(&value).unwrap(), &WireLimits::default())
}

fn request_json(kind: &str, payload: serde_json::Value) -> serde_json::Value {
    json!({"request_id": "req-9", "session_id": "sess-1", "kind": kind, "payload": payload})
}

#[test]
fn unknown_command_query_and_control_types_are_refused_as_unsupported() {
    for (kind, ty) in [
        ("command", "launch_missiles"),
        ("query", "get_secrets"),
        ("control", "reboot"),
    ] {
        let rejection = decode(request_json(kind, json!({"type": ty, "payload": {}}))).unwrap_err();
        assert_eq!(
            rejection.error.code,
            ErrorCode::UnsupportedCapability,
            "{kind}/{ty}"
        );
        assert_eq!(rejection.request_id, Some(request(9)));
        assert_eq!(rejection.error.correlation_id, Some(request(9)));
        assert_eq!(rejection.error.retry, RetryAdvice::Never);
    }
}

#[test]
fn malformed_requests_are_invalid_not_unsupported() {
    let cases = [
        // missing thread
        request_json(
            "command",
            json!({"type": "execution", "payload": {"type": "stop_chat", "payload": {}}}),
        ),
        request_json(
            "command",
            json!({"type": "execution", "payload": {"type": "stop_chat", "payload": {"thread": "t", "expected_root": "r", "expected": {"type": "root_only"}, "x": 1}}}),
        ),
        request_json(
            "teleport",
            json!({"type": "execution", "payload": {"type": "stop_chat", "payload": {"thread": "t", "expected_root": "r", "expected": {"type": "root_only"}}}}),
        ),
        // a known namespace without any operation
        request_json("command", json!({"type": "execution"})),
        json!({"session_id": "s", "kind": "query", "payload": {"type": "lifecycle", "payload": {"type": "get_core_status"}}}),
    ];
    for case in cases {
        let rejection = decode(case.clone()).unwrap_err();
        assert_eq!(rejection.error.code, ErrorCode::InvalidRequest, "{case}");
    }
    let rejection = decode_request(b"\xff\xfenot json", &WireLimits::default()).unwrap_err();
    assert_eq!(rejection.error.code, ErrorCode::InvalidRequest);
    assert_eq!(rejection.request_id, None);
}

fn stop_chat_request(payload: serde_json::Value) -> serde_json::Value {
    request_json(
        "command",
        json!({"type": "execution", "payload": {"type": "stop_chat", "payload": payload}}),
    )
}

#[test]
fn a_stop_must_name_the_root_and_scope_it_showed_and_a_malformed_set_is_invalid() {
    // The shape of version 25 and a payload without the scope are refused, never defaulted.
    for payload in [
        json!({"thread": "t"}),
        json!({"thread": "t", "expected_root": "r"}),
        json!({"thread": "t", "expected": {"type": "root_only"}}),
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "subagents"}}),
        // A Stop of an automatic wake failure names the execution it showed.
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "automatic_wake_failure"}}),
        // A set that is empty, repeats a run or contains the root is not a Stop anybody saw.
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "subagents", "payload": {"live_descendants": []}}}),
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "subagents", "payload": {"live_descendants": ["a", "a"]}}}),
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "subagents", "payload": {"live_descendants": ["r"]}}}),
    ] {
        let rejection = decode(stop_chat_request(payload.clone())).unwrap_err();
        assert_eq!(rejection.error.code, ErrorCode::InvalidRequest, "{payload}");
    }
    let too_many: Vec<String> = (0..=MAX_STOP_DESCENDANTS)
        .map(|n| format!("run-{n}"))
        .collect();
    let payload = json!({"thread": "t", "expected_root": "r", "expected": {"type": "subagents", "payload": {"live_descendants": too_many}}});
    let rejection = decode(stop_chat_request(payload)).unwrap_err();
    assert_eq!(rejection.error.code, ErrorCode::LimitExceeded);
}

#[test]
fn a_stop_with_either_scope_round_trips_and_the_set_is_order_free() {
    for payload in [
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "root_only"}}),
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "subagents", "payload": {"live_descendants": ["b", "a"]}}}),
        json!({"thread": "t", "expected_root": "r", "expected": {"type": "automatic_wake_failure", "payload": {"execution": "e"}}}),
    ] {
        let request = decode(stop_chat_request(payload.clone())).expect("a valid Stop decodes");
        let RequestBody::Command(Command::Execution(ExecutionCommand::StopChat(stop))) =
            request.body
        else {
            panic!("not a stop_chat: {payload}");
        };
        assert_eq!(
            serde_json::to_value(&stop).unwrap(),
            payload,
            "the wire form does not change"
        );
    }
}

#[test]
fn clients_cannot_supply_provenance_or_automatic_continuation() {
    let mut send = serde_json::to_value(Command::Conversation(ConversationCommand::SendChat(
        send_chat(),
    )))
    .unwrap();
    send["payload"]["payload"]["payload"]["provenance"] =
        json!({"actor": "agent", "surface": "none", "agent_run_id": "run-1"});
    let rejection = decode(request_json("command", send)).unwrap_err();
    assert_eq!(rejection.error.code, ErrorCode::InvalidRequest);

    let rejection = decode(request_json(
        "command",
        json!({"type": "conversation", "payload": {"type": "continue_chat", "payload": {"project": "p", "thread": "t", "automatic": true}}}),
    ))
    .unwrap_err();
    assert_eq!(rejection.error.code, ErrorCode::InvalidRequest);
}

#[test]
fn provenance_must_describe_a_possible_actor() {
    human().validate().unwrap();
    agent().validate().unwrap();
    let bad = [
        Provenance {
            agent_run_id: None,
            ..agent()
        },
        Provenance {
            surface: Surface::Cli,
            ..agent()
        },
        Provenance {
            agent_run_id: Some(run()),
            ..human()
        },
        Provenance {
            surface: Surface::None,
            ..human()
        },
    ];
    for provenance in bad {
        assert!(provenance.validate().is_err(), "{provenance:?}");
    }
}

#[test]
fn invalid_field_values_map_to_structured_errors() {
    let mut chat = send_chat();
    chat.text = "x".repeat(MAX_TEXT_BYTES + 1);
    let rejection = decode(request_json(
        "command",
        serde_json::to_value(Command::Conversation(ConversationCommand::SendChat(chat))).unwrap(),
    ))
    .unwrap_err();
    assert_eq!(rejection.error.code, ErrorCode::LimitExceeded);
    assert_eq!(
        rejection.error.details,
        Some(ErrorDetails::Field {
            field: "text".into()
        })
    );

    let mut chat = send_chat();
    chat.text = "bell\u{7}".into();
    assert_eq!(
        Command::Conversation(ConversationCommand::SendChat(chat)).validate(),
        Err(ValidationError::InvalidChars { field: "text" })
    );
}

#[test]
fn command_collections_and_strings_are_bounded() {
    let too_many_skills = SendChat {
        skills: vec!["s".into(); MAX_SKILLS + 1],
        ..send_chat()
    };
    assert!(matches!(
        too_many_skills.validate(),
        Err(ValidationError::TooMany {
            field: "skills",
            ..
        })
    ));

    let too_many_attachments = SendChat {
        attachments: vec![AttachmentId::new("att").unwrap(); 33],
        ..send_chat()
    };
    assert!(too_many_attachments.validate().is_err());

    let empty = SendChat {
        text: String::new(),
        attachments: vec![],
        ..send_chat()
    };
    assert!(matches!(
        empty.validate(),
        Err(ValidationError::Empty { .. })
    ));
    let attachments_only = SendChat {
        text: String::new(),
        ..send_chat()
    };
    attachments_only.validate().unwrap();

    let goal = |objective: String, constraints: Vec<String>| SubmitGoal {
        project: project(),
        thread: thread(),
        objective,
        references: vec![],
        constraints,
        delegation: None,
        thread_review: None,
    };
    assert!(goal(String::new(), vec![]).validate().is_err());
    assert!(
        goal("x".repeat(MAX_OBJECTIVE_BYTES + 1), vec![])
            .validate()
            .is_err()
    );
    assert!(
        goal("o".into(), vec!["c".into(); MAX_CONSTRAINTS + 1])
            .validate()
            .is_err()
    );
    goal("o".into(), vec!["c".into(); MAX_CONSTRAINTS])
        .validate()
        .unwrap();

    let group = |answers: Vec<QuestionGroupAnswer>| {
        Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
            AnswerUserQuestionGroup {
                thread: thread(),
                group_id: QuestionGroupId::new("qgroup").unwrap(),
                answers,
            },
        ))
    };
    let one = |answer: &str| QuestionGroupAnswer {
        question_id: QuestionId::new("q").unwrap(),
        question_revision: Revision(1),
        answer: answer.into(),
    };
    assert!(group(vec![one("")]).validate().is_err());
    assert!(group(vec![]).validate().is_err());
    assert!(
        group(vec![one("a"); MAX_QUESTION_GROUP_SIZE + 1])
            .validate()
            .is_err()
    );
    assert!(
        group(vec![one(&"a".repeat(MAX_QUESTION_ANSWER_BYTES + 1))])
            .validate()
            .is_err()
    );
    group(vec![
        one(&"a".repeat(MAX_QUESTION_ANSWER_BYTES));
        MAX_QUESTION_GROUP_SIZE
    ])
    .validate()
    .unwrap();
}

#[test]
fn ids_reject_empty_oversized_and_control_characters_at_parse_time() {
    assert!(ThreadId::new("").is_err());
    assert!(ThreadId::new("a".repeat(MAX_ID_BYTES + 1)).is_err());
    assert!(ThreadId::new("a\nb").is_err());
    assert!(ThreadId::new("a".repeat(MAX_ID_BYTES)).is_ok());
    assert!(serde_json::from_value::<ThreadId>(json!("")).is_err());
    assert!(serde_json::from_value::<ThreadId>(json!(7)).is_err());
}

#[test]
fn only_a_lesson_id_may_be_longer_than_other_ids() {
    for length in [128, 129, 130, 132, 423, MAX_MEMORY_ID_BYTES] {
        let id = "a".repeat(length);
        assert!(MemoryId::new(&id).is_ok(), "{length}");
        assert!(
            serde_json::from_value::<MemoryId>(json!(id)).is_ok(),
            "{length}"
        );
    }
    for refused in [
        "a".repeat(MAX_MEMORY_ID_BYTES + 1),
        "a\nb".to_owned(),
        String::new(),
    ] {
        assert!(MemoryId::new(&refused).is_err(), "{refused:?}");
        assert!(serde_json::from_value::<MemoryId>(json!(refused)).is_err());
    }
    let long = "a".repeat(129);
    assert!(ThreadId::new(&long).is_err());
    assert!(ImprovementCandidateId::new(&long).is_err());
    assert!(serde_json::from_value::<ImprovementCandidateId>(json!(long)).is_err());
}

fn lesson_summary(id: String, preview: String) -> MemorySummary {
    let actions = [
        MemoryAction::SetFavorite,
        MemoryAction::ClearFavorite,
        MemoryAction::Validate,
        MemoryAction::Promote,
        MemoryAction::Reject,
    ]
    .into_iter()
    .map(|action| ActionAvailability {
        action,
        state: ActionState::Denied {
            reason: DenialReason::FavoriteMustBeCleared,
        },
    })
    .collect();
    MemorySummary {
        state: MemoryState {
            id: MemoryId::new(id).unwrap(),
            status: MemoryStatus::Candidate,
            favorite: false,
            revision: Revision(u64::MAX),
            actions,
        },
        scope: MemoryScope::Project,
        preview,
    }
}

fn lesson_list(items: Vec<MemorySummary>, unreadable_lessons: u32) -> MemoryReply {
    MemoryReply::List(Box::new(ReadOutcome {
        operation: OperationView {
            operation_id: OperationId::new("o".repeat(MAX_ID_BYTES)).unwrap(),
            state: OperationState::Ready,
            revision: Revision(u64::MAX),
            result: None,
        },
        data: Some(MemoryPage {
            items,
            next_cursor: Some(PageCursor::new("c".repeat(MAX_ID_BYTES)).unwrap()),
            snapshot_revision: Revision(u64::MAX),
            unreadable_lessons,
        }),
    }))
}

#[test]
fn a_lesson_list_carries_long_ids_and_says_what_it_left_out_only_when_it_did() {
    let item = lesson_summary("a".repeat(MAX_MEMORY_ID_BYTES), "preview".into());
    for (unreadable, sent) in [(0, false), (3, true)] {
        let reply = lesson_list(vec![item.clone()], unreadable);
        reply.validate(&WireLimits::default()).unwrap();
        let wire = serde_json::to_value(&reply).unwrap();
        assert_eq!(
            wire["payload"]["data"].get("unreadable_lessons").is_some(),
            sent,
            "{wire}"
        );
        // An absent field reads back as zero.
        assert_eq!(serde_json::from_value::<MemoryReply>(wire).unwrap(), reply);
    }
}

#[test]
fn the_largest_lesson_list_fits_the_default_frame() {
    let item = lesson_summary(
        "\"".repeat(MAX_MEMORY_ID_BYTES),
        "\"".repeat(MAX_PREVIEW_BYTES),
    );
    let reply = lesson_list(vec![item; MAX_PAGE_SIZE as usize], u32::MAX);
    reply.validate(&WireLimits::default()).unwrap();
    let bytes = serde_json::to_vec(&reply).unwrap().len();
    assert!(bytes < DEFAULT_FRAME_BYTES as usize, "{bytes}");
}

#[test]
fn the_largest_valid_command_fits_the_default_frame() {
    // Quotes escape to two bytes, the worst case the text rules allow.
    let worst = "\"".repeat(MAX_TEXT_BYTES);
    let chat = SendChat {
        text: worst.clone(),
        skills: vec!["\"".repeat(MAX_NAME_BYTES); MAX_SKILLS],
        attachments: vec![AttachmentId::new("a".repeat(MAX_ID_BYTES)).unwrap(); 32],
        ..send_chat()
    };
    chat.validate().unwrap();
    let goal = SubmitGoal {
        project: project(),
        thread: thread(),
        objective: "\"".repeat(MAX_OBJECTIVE_BYTES),
        references: vec![
            PacketReference {
                kind: ReferenceKind::Packet,
                value: "\"".repeat(MAX_REFERENCE_BYTES)
            };
            MAX_REFERENCES
        ],
        constraints: vec!["\"".repeat(MAX_CONSTRAINT_BYTES); MAX_CONSTRAINTS],
        delegation: Some(Delegation::Reference {
            value: "\"".repeat(MAX_REFERENCE_BYTES),
        }),
        thread_review: None,
    };
    goal.validate().unwrap();
    let answer = Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
        AnswerUserQuestionGroup {
            thread: thread(),
            group_id: QuestionGroupId::new("g".repeat(MAX_ID_BYTES)).unwrap(),
            answers: vec![
                QuestionGroupAnswer {
                    question_id: QuestionId::new("q".repeat(MAX_ID_BYTES)).unwrap(),
                    question_revision: Revision(1),
                    answer: "\"".repeat(MAX_QUESTION_ANSWER_BYTES),
                };
                MAX_QUESTION_GROUP_SIZE
            ],
        },
    ));
    answer.validate().unwrap();

    for command in [
        Command::Conversation(ConversationCommand::SendChat(chat)),
        Command::Execution(ExecutionCommand::SubmitGoal(goal)),
        answer,
    ] {
        let frame = encode_frame(
            &envelope(1, RequestBody::Command(command)),
            DEFAULT_FRAME_BYTES,
        )
        .expect("fits the default frame");
        assert!(frame.len() < DEFAULT_FRAME_BYTES as usize);
    }
}

// --- queries ------------------------------------------------------------

#[test]
fn page_and_body_requests_are_bounded() {
    let limits = WireLimits::default();
    let page = |limit| {
        Query::Workspace(WorkspaceQuery::ListProjects(PageRequest {
            cursor: None,
            limit,
        }))
    };
    page(1).validate(&limits).unwrap();
    page(MAX_PAGE_SIZE).validate(&limits).unwrap();
    assert!(page(0).validate(&limits).is_err());
    assert!(page(MAX_PAGE_SIZE + 1).validate(&limits).is_err());

    let read = |max_bytes| {
        Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: BodyId::new("b").unwrap(),
            offset: ByteOffset(0),
            max_bytes,
        }))
    };
    read(limits.max_body_chunk_bytes).validate(&limits).unwrap();
    read(MIN_BODY_CHUNK_BYTES).validate(&limits).unwrap();
    assert!(
        read(limits.max_body_chunk_bytes + 1)
            .validate(&limits)
            .is_err()
    );
    assert!(read(0).validate(&limits).is_err());
    // A smaller negotiated chunk limit applies.
    let small = WireLimits {
        max_body_chunk_bytes: 1024,
        ..limits
    };
    assert!(read(2048).validate(&small).is_err());
}

#[test]
fn page_request_defaults_apply_when_fields_are_omitted() {
    let query: Query =
        serde_json::from_value(json!({"type": "workspace", "payload": {"type": "list_threads", "payload": {"project": "p"}}}))
            .unwrap();
    let Query::Workspace(WorkspaceQuery::ListThreads(list)) = query else {
        panic!()
    };
    assert_eq!(list.page.limit, DEFAULT_PAGE_SIZE);
    assert_eq!(list.page.cursor, None);
}

#[test]
fn turn_boundary_metadata_is_reserved_for_bodyless_boundary_rows() {
    let boundary = boundary_message();
    boundary.validate().unwrap();
    for bad in [
        CommittedMessage {
            context_len: None,
            ..boundary.clone()
        },
        CommittedMessage {
            context_len: Some(MessageCount(0)),
            ..boundary.clone()
        },
        CommittedMessage {
            role: MessageRole::Assistant,
            ..boundary.clone()
        },
        CommittedMessage {
            content: MessageContent::Inline {
                text: "not metadata".into(),
            },
            ..boundary.clone()
        },
        CommittedMessage {
            tool: Some(tool_call()),
            ..boundary.clone()
        },
        CommittedMessage {
            presentation: artifacts_message().presentation,
            ..boundary
        },
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}

#[test]
fn branch_requires_a_positive_decimal_turn_count() {
    let command = ConversationCommand::BranchThread {
        project: project(),
        thread: thread(),
        fork_seed: fork_point(),
    };
    assert_eq!(command.required_capability(), Capability::Conversation);
    let mut zero = serde_json::to_value(command).unwrap();
    zero["payload"]["fork_seed"]["context_len"] = json!("0");
    assert!(
        serde_json::from_value::<ConversationCommand>(zero.clone())
            .unwrap()
            .validate()
            .is_err()
    );
    zero["payload"]["fork_seed"]
        .as_object_mut()
        .unwrap()
        .remove("context_len");
    assert!(serde_json::from_value::<ConversationCommand>(zero.clone()).is_err());
    zero["payload"]["fork_seed"]["context_len"] = json!(2);
    assert!(serde_json::from_value::<ConversationCommand>(zero).is_err());
}

#[test]
fn a_lane_thread_is_marked_without_a_lead_and_an_ordinary_one_carries_no_marker() {
    let lane = serde_json::to_value(lane_thread()).unwrap();
    assert_eq!(lane["lane"], json!(true));
    assert!(lane.get("lead_thread").is_none());
    let ordinary = serde_json::to_value(thread_summary()).unwrap();
    assert!(ordinary.get("lane").is_none(), "{ordinary}");
    let decoded: ThreadSummary = serde_json::from_value(ordinary).unwrap();
    assert!(!decoded.lane);
    assert_eq!(
        serde_json::from_value::<ThreadSummary>(lane).unwrap(),
        lane_thread()
    );
}

#[test]
fn a_stalled_delivery_flag_is_omitted_when_false_and_denies_unknown_fields_otherwise() {
    let ordinary = serde_json::to_value(thread_summary()).unwrap();
    assert!(
        ordinary.get("lane_delivery_scan_stalled").is_none(),
        "{ordinary}"
    );
    let stalled = serde_json::to_value(stalled_thread()).unwrap();
    assert_eq!(stalled["lane_delivery_scan_stalled"], json!(true));
    assert_eq!(
        serde_json::from_value::<ThreadSummary>(stalled.clone()).unwrap(),
        stalled_thread()
    );
    assert!(
        !serde_json::from_value::<ThreadSummary>(ordinary)
            .unwrap()
            .lane_delivery_scan_stalled
    );
    let mut extra = stalled;
    extra["another_flag"] = json!(true);
    assert!(serde_json::from_value::<ThreadSummary>(extra).is_err());
}

#[test]
fn plan_progress_is_omitted_when_absent_and_carries_only_the_two_counts() {
    let ordinary = serde_json::to_value(thread_summary()).unwrap();
    assert!(ordinary.get("plan_progress").is_none(), "{ordinary}");
    let planned = serde_json::to_value(planned_thread()).unwrap();
    assert_eq!(
        planned["plan_progress"],
        json!({"completed": 3, "total": 7})
    );
    assert_eq!(
        serde_json::from_value::<ThreadSummary>(planned.clone()).unwrap(),
        planned_thread()
    );
    let mut extra = planned;
    extra["plan_progress"]["weighted_ppm"] = json!(1);
    assert!(serde_json::from_value::<ThreadSummary>(extra).is_err());
}

#[test]
fn plan_progress_must_have_a_total_and_not_exceed_it() {
    let with = |completed, total| ThreadSummary {
        plan_progress: Some(workbench_protocol::views::ThreadPlanProgress { completed, total }),
        ..thread_summary()
    };
    for valid in [(0, 1), (3, 7), (7, 7)] {
        assert!(with(valid.0, valid.1).validate().is_ok(), "{valid:?}");
    }
    for invalid in [(0, 0), (1, 0), (8, 7)] {
        assert!(
            with(invalid.0, invalid.1).validate().is_err(),
            "{invalid:?}"
        );
    }
}

// --- capability gating ---------------------------------------------------

#[test]
fn requests_name_the_capability_they_need() {
    let capability = |body: RequestBody| body.required_capability();
    assert_eq!(
        capability(RequestBody::Command(
            commands()
                .into_iter()
                .find(|command| matches!(command, Command::Questions(_)))
                .unwrap(),
        )),
        Some(Capability::Questions)
    );
    assert_eq!(
        capability(RequestBody::Command(
            commands()
                .into_iter()
                .find(|command| matches!(command, Command::Approvals(_)))
                .unwrap(),
        )),
        Some(Capability::Approvals)
    );
    assert_eq!(
        capability(RequestBody::Query(
            queries()
                .into_iter()
                .find(|query| matches!(query, Query::Projection(ProjectionQuery::ReadBody(_))))
                .unwrap(),
        )),
        Some(Capability::CommittedBodies)
    );
    assert_eq!(
        capability(RequestBody::Control(controls().remove(0))),
        Some(Capability::SnapshotEvents)
    );
    assert_eq!(capability(RequestBody::Control(controls().remove(2))), None);
}

#[test]
fn every_sample_request_validates() {
    let limits = WireLimits::default();
    for command in commands() {
        command.validate().unwrap();
        let bytes = serde_json::to_vec(&envelope(1, RequestBody::Command(command))).unwrap();
        decode_request(&bytes, &limits).unwrap();
    }
    for query in queries() {
        let bytes = serde_json::to_vec(&envelope(1, RequestBody::Query(query))).unwrap();
        decode_request(&bytes, &limits).unwrap();
    }
    for control in controls() {
        let bytes = serde_json::to_vec(&envelope(1, RequestBody::Control(control))).unwrap();
        decode_request(&bytes, &limits).unwrap();
    }
}

// --- received frames ---------------------------------------------------------

fn reply_frame(payload: ReplyPayload) -> ServerFrame {
    ServerFrame::Reply(ReplyEnvelope {
        request_id: request(1),
        result: ReplyResult::Success(payload),
    })
}

#[test]
fn every_sample_server_frame_passes_validation() {
    let limits = WireLimits::default();
    for payload in reply_payloads() {
        reply_frame(payload).validate(&limits).unwrap();
    }
    for reply in query_replies() {
        reply_frame(ReplyPayload::Query(reply))
            .validate(&limits)
            .unwrap();
    }
    for event in ui_events() {
        ServerFrame::Event(Box::new(event_envelope(event)))
            .validate(&limits)
            .unwrap();
    }
    ServerFrame::Reply(ReplyEnvelope {
        request_id: request(1),
        result: ReplyResult::Error(error()),
    })
    .validate(&limits)
    .unwrap();
}

fn messages(n: usize, text: String) -> QueryReply {
    QueryReply::Conversation(ConversationReply::CommittedHistory(Page {
        items: vec![message(MessageContent::Inline { text }); n],
        next_cursor: None,
        snapshot_revision: Revision(1),
    }))
}

#[test]
fn received_pages_chunks_and_text_over_their_bounds_fail_validation() {
    let limits = WireLimits::default();
    let invalid = |payload: ReplyPayload| {
        assert!(reply_frame(payload).validate(&limits).is_err());
    };
    let valid = |payload: ReplyPayload| reply_frame(payload).validate(&limits).unwrap();

    // Page size: 200 items pass, 201 do not.
    valid(ReplyPayload::Query(messages(
        MAX_PAGE_SIZE as usize,
        "x".into(),
    )));
    invalid(ReplyPayload::Query(messages(
        MAX_PAGE_SIZE as usize + 1,
        "x".into(),
    )));
    // Inline message: the limit passes, one byte more does not.
    valid(ReplyPayload::Query(messages(
        1,
        "x".repeat(MAX_INLINE_MESSAGE_BYTES),
    )));
    invalid(ReplyPayload::Query(messages(
        1,
        "x".repeat(MAX_INLINE_MESSAGE_BYTES + 1),
    )));
    // Body chunk against the negotiated chunk size.
    let chunk = |len: usize| {
        ReplyPayload::Query(QueryReply::Projection(ProjectionReply::Body(BodyChunk {
            body_id: BodyId::new("b").unwrap(),
            offset: ByteOffset(0),
            text: "x".repeat(len),
            total_bytes: ByteOffset(len as u64),
            next_offset: None,
        })))
    };
    valid(chunk(limits.max_body_chunk_bytes as usize));
    invalid(chunk(limits.max_body_chunk_bytes as usize + 1));
    // A subscribe answer's snapshot page is bounded like any other page.
    let started = |items: usize| {
        let mut started = SubscriptionStarted {
            subscription_id: sub(),
            snapshot_id: None,
            high_water: cursor(7, 1),
            initial_page: None,
        };
        started.initial_page = Some(Page {
            items: vec![SnapshotItem::Thread(thread_summary()); items],
            next_cursor: None,
            snapshot_revision: Revision(1),
        });
        ReplyPayload::SubscriptionStarted(started)
    };
    valid(started(MAX_PAGE_SIZE as usize));
    invalid(started(MAX_PAGE_SIZE as usize + 1));
    // Text fields of views and errors.
    let mut long_title = thread_summary();
    long_title.title = "t".repeat(MAX_TITLE_BYTES + 1);
    invalid(ReplyPayload::Query(QueryReply::Workspace(
        WorkspaceReply::Thread(Box::new(ThreadView {
            summary: long_title.clone(),
            root_run: None,
            active_run: None,
            pending_questions: 0,
            pending_approvals: 0,
            queued_follow_ups: 0,
        })),
    )));
    let event = ServerFrame::Event(Box::new(event_envelope(UiEvent::Workspace(
        WorkspaceEvent::ThreadChanged { thread: long_title },
    ))));
    assert!(event.validate(&limits).is_err());
    let mut huge_error = error();
    huge_error.message = "e".repeat(9 * 1024);
    assert!(
        ServerFrame::Reply(ReplyEnvelope {
            request_id: request(1),
            result: ReplyResult::Error(huge_error),
        })
        .validate(&limits)
        .is_err()
    );
    let mut busy = status();
    busy.retention_reasons = vec![RetentionReason::ActiveTurn; 17];
    invalid(ReplyPayload::Query(QueryReply::Lifecycle(
        LifecycleReply::CoreStatus(busy),
    )));
    // Incoherent provenance in a relayed view.
    let mut bad_receipt = receipt();
    bad_receipt.sent_by = Provenance {
        agent_run_id: None,
        ..agent()
    };
    invalid(ReplyPayload::Query(QueryReply::Conversation(
        ConversationReply::InputReceipts(Page {
            items: vec![bad_receipt],
            next_cursor: None,
            snapshot_revision: Revision(1),
        }),
    )));
}

#[test]
fn agent_authored_question_text_may_contain_control_characters() {
    let mut q = question(QuestionTarget::User);
    q.group.title = "line one\nline two\u{1b}[0m".into();
    q.options = vec!["a\tb".into()];
    q.validate().unwrap();
}

// --- closed request shapes -------------------------------------------------------

#[test]
fn unknown_fields_are_refused_at_every_level_of_a_request() {
    let cases = [
        // Envelope level: a client-supplied provenance must not be ignored.
        json!({"request_id": "req-9", "session_id": "s", "kind": "query",
               "payload": {"type": "lifecycle", "payload": {"type": "get_core_status"}},
               "provenance": {"actor": "agent"}}),
        // Struct-like enum variants.
        request_json(
            "control",
            json!({"type": "ping", "payload": {"nonce": "1", "extra": 1}}),
        ),
        request_json(
            "control",
            json!({"type": "unsubscribe", "payload": {"subscription_id": "s", "extra": 1}}),
        ),
        request_json(
            "query",
            json!({"type": "projection", "payload": {"type": "get_command_receipt", "payload": {"request_id": "r", "extra": 1}}}),
        ),
        request_json(
            "command",
            json!({"type": "execution", "payload": {"type": "submit_goal", "payload": {
            "project": "p", "thread": "t", "objective": "o",
            "delegation": {"type": "reference", "payload": {"value": "v", "extra": 1}}}}}),
        ),
        // The namespace and operation levels are closed shapes too.
        request_json(
            "query",
            json!({"type": "lifecycle", "payload": {"type": "get_core_status"}, "extra": 1}),
        ),
        request_json(
            "query",
            json!({"type": "lifecycle", "payload": {"type": "get_core_status", "extra": 1}}),
        ),
    ];
    for case in cases {
        let rejection = decode(case.clone()).unwrap_err();
        assert_eq!(rejection.error.code, ErrorCode::InvalidRequest, "{case}");
    }
}

// --- answers and handshake replies --------------------------------------------------

fn answered(text: String) -> QuestionView {
    let mut q = question(QuestionTarget::User);
    q.answer = Some(QuestionAnswer {
        text,
        answered_by: Some(human()),
    });
    q
}

#[test]
fn a_question_answer_is_bounded_on_every_received_path() {
    let limits = WireLimits::default();
    let frames = |q: QuestionView| {
        vec![
            reply_frame(ReplyPayload::Query(QueryReply::Questions(
                QuestionsReply::Questions(one_page(q.clone())),
            ))),
            reply_frame(ReplyPayload::SubscriptionStarted(SubscriptionStarted {
                subscription_id: sub(),
                snapshot_id: None,
                high_water: cursor(7, 1),
                initial_page: Some(one_page(SnapshotItem::Question(q.clone()))),
            })),
            ServerFrame::Event(Box::new(event_envelope(UiEvent::Questions(
                QuestionsEvent::QuestionChanged { question: q },
            )))),
        ]
    };
    for frame in frames(answered("x".repeat(MAX_TEXT_BYTES))) {
        frame.validate(&limits).unwrap();
    }
    for frame in frames(answered("x".repeat(MAX_TEXT_BYTES + 1))) {
        assert!(frame.validate(&limits).is_err());
    }
    let mut incoherent = answered("ok".into());
    incoherent.answer.as_mut().unwrap().answered_by = Some(Provenance {
        agent_run_id: None,
        ..agent()
    });
    assert!(incoherent.validate().is_err());
}

// Given: a question title the core stores (up to 4,096 bytes), ending in a Japanese word
// When: it travels in a query reply, a snapshot or an event, at and past the limit
// Then: titles beyond the 1,024-byte general title limit up to 4,096 bytes are carried
//       whole on every path, and 4,097 bytes is refused on every path. A body is carried
//       up to 4,096 bytes too
#[test]
fn a_question_title_up_to_the_stored_maximum_is_carried_on_every_received_path() {
    let limits = WireLimits::default();
    let frames = |q: QuestionView| {
        vec![
            reply_frame(ReplyPayload::Query(QueryReply::Questions(
                QuestionsReply::Questions(one_page(q.clone())),
            ))),
            reply_frame(ReplyPayload::SubscriptionStarted(SubscriptionStarted {
                subscription_id: sub(),
                snapshot_id: None,
                high_water: cursor(7, 1),
                initial_page: Some(one_page(SnapshotItem::Question(q.clone()))),
            })),
            ServerFrame::Event(Box::new(event_envelope(UiEvent::Questions(
                QuestionsEvent::QuestionChanged { question: q },
            )))),
        ]
    };
    let titled = |title: String| {
        let mut q = question(QuestionTarget::User);
        q.group.title = title;
        q
    };
    let word = "終端";
    const { assert!(MAX_QUESTION_TITLE_BYTES > MAX_TITLE_BYTES) };
    for len in [MAX_TITLE_BYTES + 1, MAX_QUESTION_TITLE_BYTES] {
        let ascii = format!("{}{word}", "x".repeat(len - word.len()));
        // Mostly Japanese, three bytes a character, ending in an ASCII ID and the word.
        let tail = format!("ID{word}");
        let japanese = format!(
            "{}{}{tail}",
            "あ".repeat((len - tail.len()) / 3),
            "x".repeat((len - tail.len()) % 3)
        );
        for title in [ascii, japanese] {
            assert_eq!(title.len(), len);
            for frame in frames(titled(title)) {
                frame.validate(&limits).unwrap();
            }
        }
    }
    let too_long = format!(
        "{}{word}",
        "x".repeat(MAX_QUESTION_TITLE_BYTES + 1 - word.len())
    );
    for frame in frames(titled(too_long)) {
        assert!(frame.validate(&limits).is_err());
    }
    let bodied = |body: String| {
        let mut q = question(QuestionTarget::User);
        q.body = body;
        q
    };
    for body in [
        "x".repeat(MAX_QUESTION_BODY_BYTES),
        "あ".repeat(MAX_QUESTION_BODY_BYTES / 3) + "a",
    ] {
        assert_eq!(body.len(), 4096);
        for frame in frames(bodied(body.clone())) {
            frame.validate(&limits).unwrap();
        }
        for frame in frames(bodied(body + "a")) {
            assert!(frame.validate(&limits).is_err());
        }
    }
}

#[test]
fn a_server_hello_is_checked_field_by_field() {
    server_hello().validate().unwrap();
    type Mutate = fn(&mut ServerHello);
    let broken: Vec<(&str, Mutate)> = vec![
        ("build name", |h| {
            h.server_build.name = "n".repeat(MAX_NAME_BYTES + 1)
        }),
        ("build version", |h| {
            h.server_build.version = "v".repeat(MAX_NAME_BYTES + 1)
        }),
        ("build revision", |h| {
            h.server_build.revision = Some("r".repeat(MAX_NAME_BYTES + 1))
        }),
        ("build control char", |h| {
            h.server_build.name = "a\nb".into()
        }),
        ("status reasons", |h| {
            h.status.retention_reasons = vec![RetentionReason::ActiveTurn; 17]
        }),
        ("limits", |h| h.limits.max_frame_bytes = 0),
        ("capabilities", |h| {
            h.capabilities = vec![Capability::Commands; Capability::ALL.len() + 1]
        }),
    ];
    for (name, mutate) in broken {
        let mut hello = server_hello();
        mutate(&mut hello);
        assert!(hello.validate().is_err(), "{name}");
    }
    let mut at_limit = server_hello();
    at_limit.server_build.name = "n".repeat(MAX_NAME_BYTES);
    at_limit.status.retention_reasons = vec![RetentionReason::ActiveTurn; 16];
    at_limit.validate().unwrap();
}

#[test]
fn a_handshake_rejection_is_bounded() {
    rejected().validate().unwrap();
    let mut long = rejected();
    long.message = "m".repeat(8 * 1024 + 1);
    assert!(long.validate().is_err());
    let mut many = rejected();
    many.missing_capabilities = vec![CapabilityName::new("x").unwrap(); 33];
    assert!(many.validate().is_err());
    let mut versions = rejected();
    versions.supported_versions = vec![ProtocolVersion(1); 17];
    assert!(versions.validate().is_err());
}

fn one_page<T>(item: T) -> Page<T> {
    Page {
        items: vec![item],
        next_cursor: None,
        snapshot_revision: Revision(1),
    }
}

#[test]
fn request_diagnostics_do_not_reflect_client_tokens() {
    let marker = "[REDACTED:openai-style-key]";
    let mut extra = request_json("query", json!({"type":"get_core_status"}));
    extra[marker] = json!(true);
    let mut nested = request_json(
        "command",
        json!({"type":"stop_chat", "payload":{"thread":"t", "expected_root":"r", "expected":{"type":"root_only"}}}),
    );
    nested["payload"]["payload"][marker] = json!(1);
    let cases = [
        extra,
        nested,
        request_json("query", json!({"type":marker})),
        request_json(marker, json!({"type":"get_core_status"})),
        request_json(
            "query",
            json!({"type":"list_projects", "payload":{"limit":marker}}),
        ),
    ];
    for value in cases {
        let rejection = decode(value).unwrap_err();
        let wire = serde_json::to_string(&rejection.error).unwrap();
        assert!(!wire.contains("sk-proj-"), "{wire}");
        assert_eq!(rejection.request_id, Some(request(9)));
        assert_eq!(rejection.error.correlation_id, Some(request(9)));
    }
    let invalid_json = format!("{{\"{marker}\" x}}");
    let rejection = decode_request(invalid_json.as_bytes(), &WireLimits::default()).unwrap_err();
    assert!(!rejection.error.message.contains(marker));
    assert_eq!(rejection.request_id, None);
}

fn run_with(phase: RunPhase, waiting_kind: Option<RunWaitingKind>) -> RunSummary {
    RunSummary {
        phase,
        waiting_kind,
        ..run_summary()
    }
}

// Given: a run that waits, with each reason the core can carry, and one with none
// When: it is put on the wire and read back
// Then: the reason is named by snake_case values and left out when there is none, an
//       unknown reason is refused, and the phase names (the approval's too) are unchanged
#[test]
fn a_waiting_reason_is_a_named_value_and_absent_otherwise() {
    for (kind, name) in [
        (RunWaitingKind::TurnCompleted, "turn_completed"),
        (RunWaitingKind::BlockingQuestions, "blocking_questions"),
        (RunWaitingKind::ProviderCapacity, "provider_capacity"),
        (RunWaitingKind::ResidentSession, "resident_session"),
    ] {
        let run = run_with(RunPhase::WaitingForUser, Some(kind));
        let wire = serde_json::to_value(&run).unwrap();
        assert_eq!(wire["waiting_kind"], json!(name));
        assert_eq!(serde_json::from_value::<RunSummary>(wire).unwrap(), run);
    }
    let plain = serde_json::to_value(run_with(RunPhase::WaitingForUser, None)).unwrap();
    assert!(plain.get("waiting_kind").is_none(), "{plain}");
    let mut unknown = plain;
    unknown["waiting_kind"] = json!("input_boundary");
    assert!(serde_json::from_value::<RunSummary>(unknown).is_err());
    for (phase, name) in [
        (RunPhase::WaitingForUser, "waiting_for_user"),
        (RunPhase::WaitingForApproval, "waiting_for_approval"),
    ] {
        assert_eq!(serde_json::to_value(phase).unwrap(), json!(name));
    }
}

// Given: an agent input row
// Then: the source is carried exactly on that role, its texts are bounded, and a kind a newer
//       build writes is read as `other`
#[test]
fn an_agent_input_row_carries_exactly_its_source() {
    let row = agent_input_message();
    row.validate().unwrap();
    let wire = serde_json::to_value(&row).unwrap();
    assert_eq!(wire["role"], "agent_input");
    assert_eq!(
        serde_json::from_value::<CommittedMessage>(wire).unwrap(),
        row
    );
    let with = |edit: &dyn Fn(&mut AgentInputView)| {
        let mut row = row.clone();
        edit(row.agent_input.as_mut().unwrap());
        row
    };
    for bad in [
        CommittedMessage {
            agent_input: None,
            ..row.clone()
        },
        CommittedMessage {
            role: MessageRole::User,
            ..row.clone()
        },
        with(&|view| view.summary = Some("s".repeat(MAX_TITLE_BYTES + 1))),
        with(&|view| view.topic = Some("t".repeat(MAX_NAME_BYTES + 1))),
        with(&|view| view.item_id = Some(String::new())),
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
    let newer: AgentInputView = serde_json::from_value(json!({"kind":"from_the_future"})).unwrap();
    assert_eq!(newer.kind, AgentInputKind::Other);
}

// Given: compaction rows of every origin
// When: they are validated and put on the wire
// Then: they carry the origin, the sizes, the operation and the summary as their content, and a
//       row that is not a compaction row cannot carry the data, nor can a compaction row lack it,
//       carry anything else, or carry an id longer than a name may be
#[test]
fn a_compaction_row_carries_exactly_its_data_and_its_summary() {
    for origin in [
        CompactionOrigin::Automatic,
        CompactionOrigin::Manual,
        CompactionOrigin::Agent,
        CompactionOrigin::ModelSwitch,
        CompactionOrigin::Idle { delay_minutes: 55 },
    ] {
        let row = compaction_message(origin);
        row.validate().unwrap();
        let wire = serde_json::to_value(&row).unwrap();
        assert_eq!(wire["role"], "compaction");
        assert_eq!(wire["compaction"]["tokens_before"], 182_000);
        assert_eq!(wire["compaction"]["operation"], "compaction-7");
        assert_eq!(wire["compaction"]["threshold_percent"], 80);
        let back: CommittedMessage = serde_json::from_value(wire).unwrap();
        assert_eq!(back, row);
    }
    let idle = serde_json::to_value(compaction_message(CompactionOrigin::Idle {
        delay_minutes: 55,
    }))
    .unwrap();
    assert_eq!(idle["compaction"]["origin"]["type"], "idle");
    assert_eq!(idle["compaction"]["origin"]["payload"]["delay_minutes"], 55);

    // A summary kept apart is the row's content too.
    CommittedMessage {
        content: MessageContent::Body(body_ref()),
        ..compaction_message(CompactionOrigin::Manual)
    }
    .validate()
    .unwrap();

    let row = compaction_message(CompactionOrigin::Manual);
    let with = |edit: &dyn Fn(&mut CompactionView)| {
        let mut row = row.clone();
        edit(row.compaction.as_mut().unwrap());
        row
    };
    for bad in [
        CommittedMessage {
            compaction: None,
            ..row.clone()
        },
        CommittedMessage {
            role: MessageRole::Assistant,
            ..row.clone()
        },
        CommittedMessage {
            context_len: Some(MessageCount(1)),
            ..row.clone()
        },
        CommittedMessage {
            tool: Some(tool_call()),
            ..row.clone()
        },
        with(&|view| view.operation = Some("o".repeat(257))),
        with(&|view| view.checkpoint_id = "c".repeat(257)),
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}

// Given: the live state of a compaction in each shape, well and badly formed
// When: it is validated and put on the wire
// Then: only a model summary has text, a truncated preview has text, and the operation is named
#[test]
fn a_live_compaction_is_bounded_and_only_a_model_summary_has_text() {
    let live = |state| {
        let view = compaction_live(state);
        let wire = serde_json::to_value(&view).unwrap();
        assert_eq!(
            serde_json::from_value::<CompactionLiveView>(wire).unwrap(),
            view
        );
        view.validate()
    };
    let running = |mode, preview: &str, truncated| CompactionLiveState::Running {
        mode,
        preview: preview.into(),
        preview_truncated: truncated,
    };
    live(running(None, "", false)).unwrap();
    live(running(Some(CompactionPath::Official), "", false)).unwrap();
    live(running(Some(CompactionPath::ModelSummary), "text", true)).unwrap();
    live(CompactionLiveState::Completed).unwrap();
    live(CompactionLiveState::DidNotComplete).unwrap();
    assert!(live(running(Some(CompactionPath::Structural), "text", false)).is_err());
    assert!(live(running(None, "text", false)).is_err());
    assert!(live(running(Some(CompactionPath::ModelSummary), "", true)).is_err());
    let huge = "x".repeat(16 * 1024 + 1);
    assert!(live(running(Some(CompactionPath::ModelSummary), &huge, false)).is_err());
    let unnamed = CompactionLiveView {
        operation: String::new(),
        ..compaction_live(CompactionLiveState::Completed)
    };
    assert!(unnamed.validate().is_err());
    let event =
        ConversationEvent::CompactionChanged(compaction_live(CompactionLiveState::Completed));
    event.validate().unwrap();
    SnapshotItem::Compaction(compaction_live(CompactionLiveState::Completed))
        .validate()
        .unwrap();
}

// Given: a run with a planned compaction and one without
// When: they are put on the wire
// Then: the planned moment is there, and its absence writes nothing
#[test]
fn the_planned_compaction_time_is_optional_on_the_wire() {
    let planned = run_summary();
    let wire = serde_json::to_value(&planned).unwrap();
    assert_eq!(wire["idle_compact_due_at"], "1793799734000");
    let none = RunSummary {
        idle_compact_due_at: None,
        ..planned
    };
    assert!(
        serde_json::to_value(&none)
            .unwrap()
            .get("idle_compact_due_at")
            .is_none()
    );
}

// Given: the startup steps a starting core reports
// When: they are validated and put on the wire
// Then: only 1 <= current <= total is accepted, and each step reads back as itself
#[test]
fn a_startup_step_counts_from_one_and_reads_back_from_its_wire_form() {
    let step = |current, total| StartupStep::RestoringWork { current, total };
    for valid in [
        StartupStep::PreparingRecovery,
        StartupStep::StartingServices,
        step(1, 1),
        step(3, 12),
    ] {
        valid.validate().unwrap();
        let reply = HandshakeReply::Starting(valid);
        let wire = serde_json::to_value(&reply).unwrap();
        assert_eq!(wire["type"], "starting");
        assert_eq!(
            serde_json::from_value::<HandshakeReply>(wire).unwrap(),
            reply
        );
    }
    for invalid in [step(0, 1), step(0, 0), step(2, 1)] {
        assert!(invalid.validate().is_err(), "{invalid:?}");
    }
}
