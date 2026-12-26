//! The learning jobs a thread's execution view reports: a stage per job, only for the
//! thread's own conversations, and nothing else of the internal run.
use crate::common;
use runtime::{AgentRuntime, Role, RunConfig};
use std::sync::Arc;
use storage::learning_jobs::LearningAttemptChange;
use workbench_host::areas::{Areas, execution::ExecutionArea};
use workbench_host::{CommandHost, commands::CommandService};
use workbench_protocol::ids::{SessionId, ThreadId};
use workbench_protocol::namespaces::execution::LearningStage;
use workbench_protocol::namespaces::{ExecutionQuery, ExecutionReply};
use workbench_protocol::queries::{Query, QueryReply};

struct Fixture {
    _storage: storage::Storage,
    _dir: test_socket_dir::SplitDir,
    runtime: AgentRuntime,
    host: CommandHost,
    root: String,
    other: String,
}

impl Fixture {
    async fn new() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(event_bus::EventBus::new(256));
        let model = Arc::new(common::HeldModel::default());
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            model.clone(),
        )
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap())
        .with_learning(runtime::memory_queue::LearningSettings {
            writer: storage.handle(),
            storage: config.clone(),
            project: "test".into(),
            quick: runtime::ModelPreference {
                profile: "quick".into(),
                model: None,
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            },
        });
        let mut roots = Vec::new();
        for thread in ["mine", "theirs"] {
            let root = runtime
                .delegate_chat(
                    thread,
                    Role::Worker,
                    "work".into(),
                    RunConfig {
                        conversation: true,
                        interactive: true,
                        keep_alive: true,
                        project_root: Some(dir.path().into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            model.reached.notified().await;
            roots.push(root.to_string());
        }
        storage
            .handle()
            .upsert_threads_host(
                &["mine", "theirs"].map(|id| storage::threads::ThreadUpsert {
                    thread_id: id.into(),
                    project_id: Some("project-1".into()),
                    project_root: Some(dir.path().to_string_lossy().into_owned()),
                    ..Default::default()
                }),
            )
            .unwrap();
        let host = CommandHost::new(CommandService::new(
            runtime.clone(),
            tokio::runtime::Handle::current(),
        ))
        .with_areas(Areas {
            execution: ExecutionArea::with_runtime(runtime.clone()),
            ..Areas::default()
        });
        Self {
            _storage: storage,
            _dir: dir,
            runtime,
            host,
            root: roots[0].clone(),
            other: roots[1].clone(),
        }
    }

    fn admit(&self, task: &str, source: &str) -> storage::learning_jobs::LearningAttemptKey {
        let queue = self.runtime.learning_job_queue().unwrap();
        let request = runtime::learning_jobs::AdmitRequest {
            task_id: task.into(),
            roots: vec![source.into()],
            goal: false,
            boundary: true,
            daily_limit: 20,
            project: "test".into(),
            source_run_id: source.into(),
            prompt: "prompt".into(),
            evidence_json: "{}".into(),
            progress: Vec::new(),
        };
        queue.admit(request).unwrap();
        queue.job(task).unwrap().unwrap().key()
    }

    fn stages(&self, thread: &str) -> Vec<(String, LearningStage)> {
        let QueryReply::Execution(ExecutionReply::ThreadExecution(execution)) = self
            .host
            .handle_query(
                &SessionId::new("wire").unwrap(),
                &Query::Execution(ExecutionQuery::GetThreadExecution(
                    workbench_protocol::commands::ThreadTarget {
                        thread: ThreadId::new(thread).unwrap(),
                    },
                )),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        else {
            panic!("thread execution expected");
        };
        execution.validate().unwrap();
        execution
            .learning
            .iter()
            .map(|job| (job.source_run.as_str().to_owned(), job.stage))
            .collect()
    }
}

#[tokio::test]
async fn a_job_shows_its_stage_from_admission_to_its_end_and_only_in_its_own_thread() {
    let f = Fixture::new().await;
    let queue = f.runtime.learning_job_queue().unwrap();
    assert!(f.stages("mine").is_empty());

    let key = f.admit("boundary-learning:mine:1", &f.root);
    f.admit("boundary-learning:theirs:1", &f.other);
    assert_eq!(f.stages("mine"), [(f.root.clone(), LearningStage::Waiting)]);

    let permit = f.runtime.producer_gate().try_enter().unwrap();
    let key = queue
        .start_attempt("boundary-learning:mine:1", &permit)
        .unwrap()
        .unwrap_or(key);
    assert_eq!(
        f.stages("mine"),
        [(f.root.clone(), LearningStage::Extracting)]
    );

    let key = queue
        .change(
            &key,
            LearningAttemptChange::BindRun {
                run: "run-extract".into(),
                review: false,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        f.stages("mine"),
        [(f.root.clone(), LearningStage::Extracting)]
    );
    let key = queue
        .change(
            &key,
            LearningAttemptChange::BindRun {
                run: "run-review".into(),
                review: true,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        f.stages("mine"),
        [(f.root.clone(), LearningStage::Reviewing)]
    );

    queue
        .change(
            &key,
            LearningAttemptChange::Fail(storage::learning_jobs::LearningEndReason::PipelineFailed),
        )
        .unwrap();
    assert_eq!(f.stages("mine"), [(f.root.clone(), LearningStage::Failed)]);
    assert_eq!(
        f.stages("theirs"),
        [(f.other.clone(), LearningStage::Waiting)],
        "another thread's job is its own"
    );
}
