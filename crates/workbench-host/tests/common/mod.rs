//! Shared fixtures: a real `AgentRuntime` whose model never answers, so a run
//! stays in flight until a test cancels it.

#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use event_bus::EventBus;
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RuntimeError};
use tools::ToolExecutor;
use workbench_host::CommandHost;
use workbench_host::commands::CommandService;
use workbench_host::projects::StaticProjects;
use workbench_protocol::commands::{ComposerRole, SendChat};
use workbench_protocol::envelope::{Provenance, Surface};
use workbench_protocol::ids::{ClientId, ProjectId, SubmissionId, ThreadId};

/// Never answers. `reached` is notified when a request arrives, so a test can wait for
/// the run to be inside its first model call instead of guessing how long that takes.
#[derive(Default)]
pub struct HeldModel {
    pub reached: tokio::sync::Notify,
}

#[async_trait]
impl AgentModel for HeldModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.reached.notify_one();
        std::future::pending().await
    }

    fn selected_model(&self, role: Role, _: Option<&str>) -> String {
        format!("test-{}", role.name().to_lowercase())
    }
}

pub fn runtime() -> AgentRuntime {
    runtime_with_bus_capacity(64)
}

pub fn runtime_with_bus_capacity(capacity: usize) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(capacity));
    AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(HeldModel::default()),
    )
}

pub fn project() -> ProjectId {
    ProjectId::new("project-1").unwrap()
}

/// A host whose directory knows `project()` at `root`.
pub fn host_with_project(
    rt: &tokio::runtime::Runtime,
    runtime: AgentRuntime,
    root: &Path,
) -> CommandHost {
    let mut projects = StaticProjects::default();
    projects.insert(&project(), root.to_path_buf());
    CommandHost::new(CommandService::new(runtime, rt.handle().clone())).with_projects(projects)
}

pub fn web() -> Provenance {
    Provenance::human(Surface::Web, ClientId::new("web-1").unwrap())
}

pub fn cli() -> Provenance {
    Provenance::human(Surface::Cli, ClientId::new("cli-1").unwrap())
}

pub fn send(thread: &str, submission: &str, text: &str) -> SendChat {
    SendChat {
        project: project(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new(submission).unwrap(),
        composer_role: ComposerRole::Worker,
        text: text.into(),
        skills: Vec::new(),
        attachments: Vec::new(),
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    }
}

/// A runtime with a run store in `dir`; follow-ups and question lookups need one.
/// Keep the returned storage alive as long as the runtime is used.
pub fn runtime_with_store(dir: &Path) -> (AgentRuntime, storage::Storage) {
    runtime_with_store_and_bus_capacity(dir, 64)
}

pub fn runtime_with_store_and_bus_capacity(
    dir: &Path,
    capacity: usize,
) -> (AgentRuntime, storage::Storage) {
    let config = storage::StorageConfig {
        db_path: dir.join("host.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let runtime = runtime_with_bus_capacity(capacity)
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    (runtime, storage)
}

/// Like [`runtime_with_store`], keeping the model so a test can wait for a run to reach it.
pub fn runtime_with_held_model(dir: &Path) -> (AgentRuntime, Arc<HeldModel>, storage::Storage) {
    let config = storage::StorageConfig {
        db_path: dir.join("host.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(64));
    let model = Arc::new(HeldModel::default());
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    (runtime, model, storage)
}

/// Another runtime over the same store, as a second incarnation of the host would be.
pub fn runtime_on_store(dir: &Path, storage: &storage::Storage) -> AgentRuntime {
    let config = storage::StorageConfig {
        db_path: dir.join("host.db"),
        ..Default::default()
    };
    runtime().with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap())
}

/// A question another incarnation asked and nobody is waiting for, on `thread-1`.
///
/// The requester is cancelled only once it is inside its first model request, by which
/// point its prepared context is stored; a conversation resumed later restores it.
pub fn offline_question(
    rt: &tokio::runtime::Runtime,
    dir: &Path,
    storage: &storage::Storage,
) -> event_bus::UserQuestion {
    offline_group(rt, dir, storage, 1).remove(0)
}

/// Like [`offline_question`], for one group of `size` blocking questions.
pub fn offline_group(
    rt: &tokio::runtime::Runtime,
    dir: &Path,
    storage: &storage::Storage,
    size: usize,
) -> Vec<event_bus::UserQuestion> {
    let config = storage::StorageConfig {
        db_path: dir.join("host.db"),
        ..Default::default()
    };
    let model = Arc::new(HeldModel::default());
    let bus = Arc::new(EventBus::new(64));
    let requester = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    rt.block_on(async {
        let run = requester
            .delegate_chat(
                "thread-1",
                Role::Worker,
                "Prepare the output".into(),
                runtime::RunConfig {
                    project_root: Some(dir.to_path_buf()),
                    ..Default::default()
                },
            )
            .unwrap();
        model.reached.notified().await;
        let questions = if size == 1 {
            vec![
                requester
                    .request_user_question(run, "Which format?".into(), vec!["JSON".into()], true)
                    .unwrap(),
            ]
        } else {
            let prompts = (0..size)
                .map(|index| event_bus::QuestionPrompt {
                    heading: format!("Topic {index}"),
                    body: format!("Which choice {index}?"),
                    options: Vec::new(),
                    blocking: true,
                })
                .collect();
            match requester
                .request_user_questions(run, "Decide together".into(), prompts)
                .unwrap()
            {
                storage::lane_delivery::LaneQuestionCreated::Created(questions) => questions,
                storage::lane_delivery::LaneQuestionCreated::CapacityBlocked(_) => {
                    panic!("a fresh store has capacity")
                }
            }
        };
        requester.cancel(run).unwrap();
        requester.wait(run).await.unwrap();
        questions
    })
}

pub fn other_project() -> ProjectId {
    ProjectId::new("project-2").unwrap()
}

/// A host that knows `project()` at `root` and `other_project()` at `other_root`.
pub fn host_with_two_projects(
    rt: &tokio::runtime::Runtime,
    runtime: AgentRuntime,
    root: &Path,
    other_root: &Path,
) -> CommandHost {
    let mut projects = StaticProjects::default();
    projects.insert(&project(), root.to_path_buf());
    projects.insert(&other_project(), other_root.to_path_buf());
    CommandHost::new(CommandService::new(runtime, rt.handle().clone())).with_projects(projects)
}

/// `send(thread, submission, text)` changed in exactly one field, once per field the
/// host treats as part of the message's identity.
pub fn differing_messages(
    thread: &str,
    submission: &str,
    text: &str,
) -> Vec<(&'static str, SendChat)> {
    use workbench_protocol::commands::{ForkSeed, ModelPreference};
    use workbench_protocol::ids::RunId;
    use workbench_protocol::wire::MessageCount;
    let changed = |edit: &dyn Fn(&mut SendChat)| {
        let mut message = send(thread, submission, text);
        edit(&mut message);
        message
    };
    vec![
        (
            "thread",
            changed(&|m| m.thread = ThreadId::new("another-thread").unwrap()),
        ),
        ("project", changed(&|m| m.project = other_project())),
        (
            "composer role",
            changed(&|m| m.composer_role = ComposerRole::Orchestrator),
        ),
        ("text", changed(&|m| m.text = format!("{text} (edited)"))),
        ("skills", changed(&|m| m.skills = vec!["review".into()])),
        (
            "model preference",
            changed(&|m| {
                m.model_preference = Some(ModelPreference {
                    profile: "fast".into(),
                    model: None,
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                })
            }),
        ),
        (
            "fork seed",
            changed(&|m| {
                m.fork_seed = Some(ForkSeed {
                    source_run_id: RunId::new("run-1").unwrap(),
                    context_len: MessageCount(1),
                })
            }),
        ),
    ]
}

/// The protocol command that answers every question of `group`, one answer text each.
pub fn answer_whole_group_command(
    thread: &str,
    group: &[event_bus::UserQuestion],
    texts: &[&str],
) -> workbench_protocol::commands::Command {
    use workbench_protocol::commands::{AnswerUserQuestionGroup, Command, QuestionGroupAnswer};
    use workbench_protocol::ids::{QuestionGroupId, QuestionId};
    use workbench_protocol::namespaces::QuestionsCommand;
    use workbench_protocol::wire::Revision;
    Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
        AnswerUserQuestionGroup {
            thread: ThreadId::new(thread).unwrap(),
            group_id: QuestionGroupId::new(group[0].group_id.clone()).unwrap(),
            answers: group
                .iter()
                .zip(texts)
                .map(|(question, text)| QuestionGroupAnswer {
                    question_id: QuestionId::new(question.id.clone()).unwrap(),
                    question_revision: Revision(0),
                    answer: (*text).into(),
                })
                .collect(),
        },
    ))
}

/// The protocol command that answers the whole group of a question asked on its own.
pub fn answer_group_command(
    thread: &str,
    question: &event_bus::UserQuestion,
    text: &str,
) -> workbench_protocol::commands::Command {
    use workbench_protocol::commands::{AnswerUserQuestionGroup, Command, QuestionGroupAnswer};
    use workbench_protocol::ids::{QuestionGroupId, QuestionId};
    use workbench_protocol::namespaces::QuestionsCommand;
    use workbench_protocol::wire::Revision;
    Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
        AnswerUserQuestionGroup {
            thread: ThreadId::new(thread).unwrap(),
            group_id: QuestionGroupId::new(question.group_id.clone()).unwrap(),
            answers: vec![QuestionGroupAnswer {
                question_id: QuestionId::new(question.id.clone()).unwrap(),
                question_revision: Revision(0),
                answer: text.into(),
            }],
        },
    ))
}

/// The same answer as a host command.
pub fn answer_host_command(
    thread: &str,
    question: &event_bus::UserQuestion,
    text: &str,
) -> workbench_host::commands::HostCommand {
    workbench_host::commands::HostCommand::AnswerUserQuestionGroup {
        thread_id: thread.into(),
        group_id: question.group_id.clone(),
        answers: vec![workbench_host::commands::GroupAnswerInput {
            question_id: question.id.clone(),
            answer: text.into(),
            expected_routing_revision: None,
        }],
    }
}

/// Answers a question asked on its own straight on the runtime, as the host.
pub fn answer_directly(
    runtime: &AgentRuntime,
    question: &event_bus::UserQuestion,
    text: &str,
) -> Result<runtime::GroupAnswerOutcome, runtime::AnswerQuestionError> {
    runtime.answer_user_question_group_from_host(
        &question.group_id,
        &[storage::GroupAnswerItem {
            question_id: question.id.clone(),
            answer: text.into(),
            expected_routing_revision: None,
        }],
    )
}
