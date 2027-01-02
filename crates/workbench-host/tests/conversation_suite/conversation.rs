use crate::common;

use base64::{Engine, engine::general_purpose::STANDARD};
use common::*;
use workbench_protocol::namespaces::ConversationCommand;
fn thread(value: &str) -> workbench_protocol::ids::ThreadId {
    workbench_protocol::ids::ThreadId::new(value).unwrap()
}
use std::path::Path;
use workbench_host::provenance::local_desktop;
use workbench_protocol::{
    commands::{Command, CommandDisposition, ComposerRole, ContinueChat},
    conversation::{ConversationCommand as Conversation, ConversationResult},
    errors::ErrorCode,
    ids::{RequestId, SessionId},
    queries::CommandReceiptState,
};

fn begin(filename: &str, byte_length: u64) -> Command {
    Command::Conversation(Conversation::BeginAttachment {
        project: project(),
        thread: thread("thread-1"),
        client_upload_id: uuid::Uuid::new_v4().to_string(),
        filename: filename.into(),
        media_type_hint: "application/octet-stream".into(),
        byte_length,
    })
}

#[test]
fn resolve_known_project_without_inventing_trust_or_registering_paths() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut host = host_with_project(&rt, runtime(), dir.path());
    let resolved = host
        .handle_command(
            Command::Conversation(Conversation::ResolveProject {
                root: dir.path().join(".").to_string_lossy().into_owned(),
            }),
            cli(),
        )
        .unwrap();
    assert_eq!(
        conversation_result(resolved),
        ConversationResult::ProjectResolved { project: project() }
    );
    for root in ["/not/a/project", "."] {
        assert!(
            host.handle_command(
                Command::Conversation(Conversation::ResolveProject { root: root.into() }),
                cli()
            )
            .is_err()
        );
    }
}

#[test]
fn thread_scoped_controls_preserve_the_shared_tombstone_fence() {
    use workbench_host::commands::{HostCommand, HostEvent, RejectKind};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime();
    let mut tombstones = storage::thread_retention::TombstoneSet::default();
    tombstones.threads.insert("thread-1".into());
    runtime
        .set_tombstone_guard(runtime::thread_retention::TombstoneGuard::new(tombstones))
        .unwrap();
    let mut host = host_with_project(&rt, runtime, dir.path());
    for command in [
        HostCommand::SetGoalReview {
            thread_id: "thread-1".into(),
            goal_id: "missing".into(),
            enabled: true,
        },
        HostCommand::SetGoalChecksPaused {
            thread_id: "thread-1".into(),
            goal_id: "missing".into(),
            paused: false,
        },
        HostCommand::CompactChat {
            thread_id: "thread-1".into(),
        },
        HostCommand::DeliverFollowUpsNextTurn {
            thread_id: "thread-1".into(),
        },
        HostCommand::ResumeLaneDeliveries {
            thread_id: "thread-1".into(),
        },
        HostCommand::AnswerUserQuestionGroup {
            thread_id: "thread-1".into(),
            group_id: "qgroup-missing".into(),
            answers: vec![workbench_host::commands::GroupAnswerInput {
                question_id: "question-missing-0".into(),
                answer: "must not be recorded".into(),
                expected_routing_revision: None,
            }],
        },
    ] {
        assert!(matches!(
            host.submit_local(command, &local_desktop()).as_slice(),
            [HostEvent::ChatRejected {
                kind: RejectKind::NotFound,
                ..
            }]
        ));
    }
}

#[test]
fn generic_attachments_are_scoped_and_commands_are_correlatable_by_receipt() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut host = host_with_project(&rt, runtime(), dir.path());
    for filename in ["../bad", "bad\nname", ""] {
        assert_eq!(
            host.handle_command(begin(filename, 1), web())
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
    }
    let session = SessionId::new("desktop-session").unwrap();
    let request = RequestId::new("upload-1").unwrap();
    let reply = host
        .handle_request(&session, &request, begin("opaque.bin", 5), local_desktop())
        .unwrap();
    assert!(matches!(
        host.command_receipt(&session, &request).unwrap().state,
        CommandReceiptState::Applied { .. }
    ));
    let ConversationResult::AttachmentBegun { upload_id, .. } = conversation_result(reply) else {
        panic!()
    };
    host.handle_command(
        Command::Conversation(Conversation::AppendAttachment {
            upload_id: upload_id.clone(),
            offset: 0,
            data_base64: STANDARD.encode(b"hello"),
        }),
        web(),
    )
    .unwrap();
    let reply = host
        .handle_command(
            Command::Conversation(Conversation::FinishAttachment { upload_id }),
            web(),
        )
        .unwrap();
    let ConversationResult::AttachmentFinished(reference) = conversation_result(reply) else {
        panic!()
    };
    let mut chat = send("thread-1", "image-input", "");
    chat.attachments.push(reference.id.clone());
    let mut other = chat.clone();
    other.thread = thread("thread-2");
    assert_eq!(
        host.handle_command(
            Command::Conversation(ConversationCommand::SendChat(other)),
            web()
        )
        .unwrap_err()
        .code,
        ErrorCode::NotFound
    );
    let first = host
        .handle_command(
            Command::Conversation(Conversation::CreateExecution(chat.clone())),
            local_desktop(),
        )
        .unwrap();
    let repeated = host
        .handle_command(
            Command::Conversation(ConversationCommand::SendChat(chat)),
            web(),
        )
        .unwrap();
    assert_eq!(repeated.disposition, CommandDisposition::AlreadyApplied);
    assert_eq!(repeated.run_id, first.run_id);
    assert_eq!(
        host.submission_provenance("image-input"),
        Some(local_desktop())
    );
    host.handle_command(
        Command::Conversation(Conversation::DiscardAttachment {
            attachment_id: reference.id,
        }),
        web(),
    )
    .unwrap();
}

/// Hands the first request's user text to the test and never answers.
struct UserText(tokio::sync::mpsc::UnboundedSender<String>);

#[async_trait::async_trait]
impl runtime::AgentModel for UserText {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        let text = messages
            .iter()
            .filter(|message| message.role == providers::Role::User)
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                providers::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        let _ = self.0.send(text);
        std::future::pending().await
    }

    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "recording-model".into()
    }
}

#[test]
fn a_video_above_8_mib_is_uploaded_over_ipc_and_sent_as_a_path() {
    use workbench_protocol::conversation::{AttachmentLimits, VIDEO_ATTACHMENT_FILE_BYTES};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (texts, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let bus = std::sync::Arc::new(event_bus::EventBus::new(64));
    let runtime = runtime::AgentRuntime::new(
        bus.clone(),
        std::sync::Arc::new(tools::ToolExecutor::new(bus)),
        std::sync::Arc::new(UserText(texts)),
    );
    let mut host = host_with_project(&rt, runtime, dir.path());
    let mut upload = |filename: &str, bytes: &[u8]| {
        let reply = host
            .handle_command(begin(filename, bytes.len() as u64), web())
            .unwrap();
        let ConversationResult::AttachmentBegun { upload_id, limits } = conversation_result(reply)
        else {
            panic!("the upload begins")
        };
        for (index, chunk) in bytes.chunks(256 * 1024).enumerate() {
            host.handle_command(
                Command::Conversation(Conversation::AppendAttachment {
                    upload_id: upload_id.clone(),
                    offset: (index * 256 * 1024) as u64,
                    data_base64: STANDARD.encode(chunk),
                }),
                web(),
            )
            .unwrap();
        }
        host.handle_command(
            Command::Conversation(Conversation::FinishAttachment {
                upload_id: upload_id.clone(),
            }),
            web(),
        )
        .unwrap();
        (upload_id, limits)
    };
    // What a file that is no video is told did not change.
    assert_eq!(
        upload("notes.txt", b"notes").1,
        AttachmentLimits {
            file_bytes: 8 * 1024 * 1024,
            chunk_bytes: 256 * 1024,
            thread_pending_count: 32,
            thread_pending_bytes: 64 * 1024 * 1024,
            store_pending_count: 256,
            store_pending_bytes: 256 * 1024 * 1024,
            thread_sent_bytes: 512 * 1024 * 1024,
        }
    );
    let (video, limits) = upload("clip.mp4", &vec![1; 8 * 1024 * 1024 + 1]);
    assert_eq!(limits.file_bytes, VIDEO_ATTACHMENT_FILE_BYTES);
    let mut chat = send("thread-1", "video-input", "Look at it");
    chat.attachments.push(video.clone());
    host.handle_command(
        Command::Conversation(Conversation::CreateExecution(chat)),
        local_desktop(),
    )
    .unwrap();
    let text = rt.block_on(requests.recv()).unwrap();
    assert!(text.contains(&format!("{video}.mp4\"")), "{text}");
}

fn save_access(path: &Path, root: &Path, trust: &str) {
    let mut document = workspace_state::SidebarDocument::default();
    let project = workspace_state::ProjectId::new(project().as_str());
    document
        .sidebar
        .add_project(project.clone(), "Project", root)
        .unwrap();
    document
        .sidebar
        .set_project_trust(
            &project,
            if trust == "approved" {
                workspace_state::TrustState::Approved
            } else {
                workspace_state::TrustState::Unapproved
            },
        )
        .unwrap();
    std::fs::write(path, serde_json::to_vec(&document).unwrap()).unwrap();
}

#[test]
fn unapproved_conversations_allow_send_and_continue_but_preserve_the_project_binding() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = test_socket_dir::SplitDir::new();
    let other = tempfile::tempdir().unwrap();
    let other_project = workbench_protocol::ids::ProjectId::new("other-project").unwrap();
    let (_, store) = runtime_with_store(dir.path());
    let question = offline_question(&rt, dir.path(), &store);
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread-1".into(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            root_run_id: Some(question.run_id.clone()),
            ..Default::default()
        }])
        .unwrap();
    let runtime = runtime_on_store(dir.path(), &store);
    let access = dir.path().join("sidebar.json");
    let service =
        workbench_host::commands::CommandService::new(runtime.clone(), rt.handle().clone())
            .with_sidebar_path(access.clone());
    let mut projects = workbench_host::projects::StaticProjects::default();
    projects.insert(&project(), dir.path().into());
    projects.insert(&other_project, other.path().into());
    let mut host = workbench_host::CommandHost::new(service).with_projects(projects);
    let continuation = || {
        Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
            project: project(),
            thread: thread("thread-1"),
            composer_role: ComposerRole::Worker,
            model_preference: None,
        }))
    };
    let wrong_project = || {
        Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
            project: other_project.clone(),
            thread: thread("thread-1"),
            composer_role: ComposerRole::Worker,
            model_preference: None,
        }))
    };
    save_access(&access, dir.path(), "unapproved");
    for previous in [None, Some(project().to_string())] {
        host.service_mut().bindings.goal_projects.remove("thread-1");
        if let Some(previous) = &previous {
            host.service_mut()
                .bindings
                .goal_projects
                .insert("thread-1".into(), previous.clone());
        }
        let wrong_goal = Command::Execution(
            workbench_protocol::namespaces::ExecutionCommand::SubmitGoal(
                workbench_protocol::commands::SubmitGoal {
                    project: other_project.clone(),
                    thread: thread("thread-1"),
                    objective: "must not replace the goal binding".into(),
                    references: Vec::new(),
                    constraints: Vec::new(),
                    delegation: Some(workbench_protocol::commands::Delegation::Direct),
                    thread_review: None,
                },
            ),
        );
        assert_eq!(
            host.handle_command(wrong_goal, web()).unwrap_err().code,
            ErrorCode::PermissionDenied
        );
        assert_eq!(
            host.service().bindings.goal_projects.get("thread-1"),
            previous.as_ref()
        );
    }
    let mut wrong_send = send("thread-1", "wrong-project", "Must not change the binding");
    wrong_send.project = other_project.clone();
    for command in [
        wrong_project(),
        Command::Conversation(ConversationCommand::SendChat(wrong_send)),
    ] {
        assert_eq!(
            host.handle_command(command, web()).unwrap_err().code,
            ErrorCode::PermissionDenied
        );
    }
    assert!(
        !host
            .service()
            .bindings
            .thread_roots
            .contains_key("thread-1")
    );
    let reply = host.handle_command(continuation(), web()).unwrap();
    assert_eq!(reply.run_id.unwrap().as_str(), question.run_id);
    let sent = host
        .handle_command(
            Command::Conversation(ConversationCommand::SendChat(send(
                "thread-1",
                "unapproved-existing",
                "Continue in the unapproved project",
            ))),
            web(),
        )
        .unwrap();
    assert_eq!(sent.run_id.unwrap().as_str(), question.run_id);
    let run = question.run_id.parse().unwrap();
    runtime.cancel(run).unwrap();
    rt.block_on(runtime.wait(run)).unwrap();
    let root = host.service().bindings.thread_roots["thread-1"].clone();
    assert_eq!(
        host.handle_command(wrong_project(), web())
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(host.service().bindings.thread_roots["thread-1"], root);
    let mut tombstones = storage::thread_retention::TombstoneSet::default();
    tombstones.threads.insert("thread-1".into());
    runtime
        .set_tombstone_guard(runtime::thread_retention::TombstoneGuard::new(tombstones))
        .unwrap();
    for command in [
        continuation(),
        Command::Conversation(ConversationCommand::SendChat(send(
            "thread-1",
            "deleted-existing",
            "Must not revive the deleted thread",
        ))),
    ] {
        assert_eq!(
            host.handle_command(command, web()).unwrap_err().code,
            ErrorCode::NotFound
        );
    }
}

#[test]
fn new_unapproved_conversations_start_with_a_reserved_thread_row() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, store) = runtime_with_store(dir.path());
    // Sidebar registration reserves the thread's metadata before its first run.
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "new-thread".into(),
            project_id: Some(project().to_string()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    let sidebar = dir.path().join("sidebar.json");
    save_access(&sidebar, dir.path(), "unapproved");
    let service =
        workbench_host::commands::CommandService::new(runtime.clone(), rt.handle().clone())
            .with_sidebar_path(sidebar);
    let mut projects = workbench_host::projects::StaticProjects::default();
    projects.insert(&project(), dir.path().into());
    let mut host = workbench_host::CommandHost::new(service).with_projects(projects);
    let reply = host
        .handle_command(
            Command::Conversation(ConversationCommand::SendChat(send(
                "new-thread",
                "new-unapproved",
                "Start the first conversation",
            ))),
            web(),
        )
        .unwrap();
    let run: runtime::RunId = reply.run_id.unwrap().as_str().parse().unwrap();
    assert_eq!(
        runtime.thread_of_live_run(run).as_deref(),
        Some("new-thread")
    );
    assert_eq!(
        host.service().bindings.thread_roots["new-thread"],
        dir.path().canonicalize().unwrap()
    );
    runtime.cancel(run).unwrap();
    rt.block_on(runtime.wait(run)).unwrap();
}

/// The conversation result a command answered with.
fn conversation_result(reply: workbench_protocol::commands::CommandReply) -> ConversationResult {
    match reply.result.map(|result| *result) {
        Some(workbench_protocol::commands::CommandResult::Conversation(result)) => result,
        other => panic!("expected a conversation result, got {other:?}"),
    }
}

#[test]
fn ordinary_continue_does_not_open_or_modify_a_corrupt_legacy_registry() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = test_socket_dir::SplitDir::new();
    let (_, store) = runtime_with_store(dir.path());
    let question = offline_question(&rt, dir.path(), &store);
    let legacy = dir.path().join("owners.db");
    std::fs::write(&legacy, b"legacy corrupt registry").unwrap();
    let runtime = runtime_on_store(dir.path(), &store);
    let mut host = host_with_project(&rt, runtime.clone(), dir.path());
    let reply = host
        .handle_command(
            Command::Conversation(ConversationCommand::ContinueChat(ContinueChat {
                project: project(),
                thread: thread("thread-1"),
                composer_role: ComposerRole::Worker,
                model_preference: None,
            })),
            web(),
        )
        .unwrap();
    assert_eq!(reply.run_id.unwrap().as_str(), question.run_id);
    assert_eq!(std::fs::read(legacy).unwrap(), b"legacy corrupt registry");
    let run = question.run_id.parse().unwrap();
    runtime.cancel(run).unwrap();
    rt.block_on(runtime.wait(run)).unwrap();
}
