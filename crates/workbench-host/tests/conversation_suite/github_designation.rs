//! Answers to questions of a thread reserved for a GitHub intake: a new answer is refused
//! before it is saved or delivered, and a repeated one keeps its reply.

use crate::common;

use common::{answer_whole_group_command, cli, offline_group, project, runtime_with_store};
use workbench_host::CommandHost;
use workbench_host::commands::{
    CommandService, GroupAnswerInput, HostCommand, HostEvent, RejectKind,
};
use workbench_host::projects::StaticProjects;
use workbench_protocol::errors::ErrorCode;

const THREAD: &str = "thread-1";

fn host(
    rt: &tokio::runtime::Runtime,
    runtime: runtime::AgentRuntime,
    dir: &std::path::Path,
) -> CommandHost {
    // The resume after a saved answer resolves the project from the sidebar.
    let mut document = workspace_state::SidebarDocument::default();
    document
        .sidebar
        .add_project(
            workspace_state::ProjectId::new(project().as_str()),
            "Project",
            dir,
        )
        .unwrap();
    std::fs::write(
        dir.join("sidebar.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    let mut projects = StaticProjects::default();
    projects.insert(&project(), dir.to_path_buf());
    CommandHost::new(
        CommandService::new(runtime, rt.handle().clone())
            .with_sidebar_path(dir.join("sidebar.json")),
    )
    .with_projects(projects)
}

/// Names the thread as a GitHub intake in the core's `config.toml`.
fn reserve(dir: &std::path::Path) {
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[github.bindings.app]\nproject_root = \"/work/app\"\nintake_thread = \"{THREAD}\"\nrepos = [\"octo/app\"]\n"
        ),
    )
    .unwrap();
}

fn answers(group: &[event_bus::UserQuestion]) -> HostCommand {
    HostCommand::AnswerUserQuestionGroup {
        thread_id: THREAD.into(),
        group_id: group[0].group_id.clone(),
        answers: group
            .iter()
            .map(|question| GroupAnswerInput {
                question_id: question.id.clone(),
                answer: "JSON".into(),
                expected_routing_revision: None,
            })
            .collect(),
    }
}

#[test]
fn new_answer_on_designated_thread_is_neither_saved_nor_resumed() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, storage) = runtime_with_store(dir.path());
    let group = offline_group(&rt, dir.path(), &storage, 2);
    let mut host = host(&rt, runtime.clone(), dir.path());
    reserve(dir.path());

    let error = host
        .handle_command(
            answer_whole_group_command(THREAD, &group, &["JSON", "JSON"]),
            cli(),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PermissionDenied, "{error:?}");
    let events = host.submit_local(answers(&group), &cli());
    assert!(
        matches!(
            events.as_slice(),
            [HostEvent::CommandRejected {
                kind: RejectKind::Fenced,
                ..
            }]
        ),
        "{events:?}"
    );

    for question in &group {
        let stored = runtime.user_question(&question.id).unwrap().unwrap();
        assert!(!stored.is_answered(), "{stored:?}");
    }
    assert!(runtime.list_agents().is_empty());
}

#[test]
fn repeated_answer_after_designation_keeps_its_idempotent_reply() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, storage) = runtime_with_store(dir.path());
    let group = offline_group(&rt, dir.path(), &storage, 1);
    let mut host = host(&rt, runtime.clone(), dir.path());

    let first = host.submit_local(answers(&group), &cli());
    assert!(
        first
            .iter()
            .any(|event| matches!(event, HostEvent::ChatAccepted { .. })),
        "{first:?}"
    );
    let runs = runtime.list_agents().len();
    reserve(dir.path());

    let repeat = host.submit_local(answers(&group), &cli());
    assert!(
        matches!(
            repeat.as_slice(),
            [HostEvent::UserAnswerSaved {
                newly_saved: false,
                ..
            }]
        ),
        "{repeat:?}"
    );
    assert_eq!(runtime.list_agents().len(), runs);
}
