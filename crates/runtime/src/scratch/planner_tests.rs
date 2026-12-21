//! A Planner created with a dedicated scratch registers, uses and releases its own key,
//! next to a parent and a sibling that share the thread's scratch.
use super::usage::ScratchUser;
use super::*;
use crate::{ExecutionPolicy, RunConfig, RuntimeError, SandboxFactory, WorkspaceMounts};
use agents::Role;
use std::os::unix::fs::PermissionsExt;

struct HoldModel {
    entered: tokio::sync::mpsc::UnboundedSender<String>,
    release: tokio::sync::watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl crate::AgentModel for HoldModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "hold".into()
    }
    async fn complete(
        &self,
        invocation: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.entered.send(invocation.run_id.clone()).unwrap();
        self.release.clone().wait_for(|open| *open).await.unwrap();
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "done".into(),
                }],
            },
            usage: providers::Usage::default(),
            finish_reason: providers::FinishReason::Stop,
        })
    }
}

struct RecordingFactory(Arc<Mutex<Vec<WorkspaceMounts>>>);

impl SandboxFactory for RecordingFactory {
    fn build(
        &self,
        _: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        self.0.lock().unwrap().push(mounts.clone());
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

// Given: a parent bound to a thread and two Planners delegated with a dedicated scratch
// When: all three runs are executing and again after they finished
// Then: each Planner has its own private `r.<run>` directory and is the only user of that key,
//       the parent alone uses the thread's directory, each sandbox is built with the matching
//       scratch and confined writes (the parent's is not), and nothing stays registered
#[tokio::test]
async fn each_planner_registers_and_releases_only_its_own_scratch() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let scratch = Arc::new(ThreadScratch::at(temp.path().join("scratch")));
    let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let (release, release_rx) = tokio::sync::watch::channel(false);
    let mounts = Arc::new(Mutex::new(Vec::new()));
    let bus = Arc::new(event_bus::EventBus::new(256));
    let runtime = AgentRuntime::with_sandbox_factory(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(HoldModel {
            entered: entered_tx,
            release: release_rx,
        }),
        Arc::new(RecordingFactory(mounts.clone())),
    )
    .with_sequential_run_ids()
    .with_sandbox_root(repo);
    runtime.set_thread_scratch(scratch.clone());
    let parent = runtime.reserve_run_id();
    runtime.bind_thread_root("thread-p", parent).unwrap();
    runtime
        .spawn_reserved(
            parent,
            None,
            Role::Orchestrator,
            "parent",
            RunConfig::default(),
        )
        .unwrap();
    let planners: Vec<RunId> = ["plan a", "plan b"]
        .into_iter()
        .map(|prompt| {
            let run = runtime.reserve_child_run_id(parent).unwrap();
            let config = RunConfig {
                planner_scratch: true,
                ..RunConfig::default()
            };
            runtime
                .spawn_reserved_child(parent, run, Role::Planner, prompt, config)
                .unwrap()
        })
        .collect();
    for _ in 0..3 {
        entered.recv().await.unwrap();
    }

    let thread_key = ScratchKey::Thread("thread-p".into());
    let planner_keys: Vec<_> = planners.iter().map(|run| ScratchKey::Run(*run)).collect();
    let dirs: Vec<_> = planner_keys.iter().map(|key| scratch.dir(key)).collect();
    assert_ne!(dirs[0], dirs[1]);
    for (run, dir) in planners.iter().zip(&dirs) {
        assert_eq!(
            sandbox::ScratchRoot::name_of_entry(&dir.file_name().unwrap().to_string_lossy()),
            format!("r.{run}")
        );
        assert_eq!(dir.parent(), scratch.thread_dir("thread-p").parent());
        assert_eq!(
            std::fs::metadata(dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
    }
    {
        let state = scratch.lock();
        let users = |key: &ScratchKey| -> Vec<RunId> {
            state
                .usage
                .get(key)
                .map(|usage| {
                    usage
                        .users
                        .iter()
                        .map(|user| match user {
                            ScratchUser::Run { run, .. } => *run,
                            other => panic!("unexpected user {other:?}"),
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(users(&thread_key), [parent]);
        for (run, key) in planners.iter().zip(&planner_keys) {
            assert_eq!(users(key), [*run]);
        }
    }
    let recorded = mounts.lock().unwrap().clone();
    assert_eq!(recorded.len(), 3);
    let confined: Vec<_> = recorded
        .iter()
        .filter(|mounts| mounts.scratch_only_writes)
        .collect();
    assert_eq!(confined.len(), 2);
    for dir in &dirs {
        let mounts = confined
            .iter()
            .find(|mounts| mounts.scratch.as_ref() == Some(dir))
            .unwrap_or_else(|| panic!("no confined sandbox for {}", dir.display()));
        assert!(mounts.rw_binds.is_empty());
        assert_eq!(
            mounts.allowed.as_ref().map(|allowed| allowed.access),
            Some(sandbox::PathAccess::ReadOnly)
        );
    }
    let shared = recorded
        .iter()
        .find(|mounts| !mounts.scratch_only_writes)
        .unwrap();
    assert_eq!(shared.scratch, Some(scratch.dir(&thread_key)));

    release.send(true).unwrap();
    for run in planners.iter().copied().chain([parent]) {
        assert_eq!(
            runtime.wait(run).await.unwrap(),
            event_bus::AgentRunPhase::Done
        );
    }
    let state = scratch.lock();
    assert!(
        state.usage.values().all(|usage| usage.users.is_empty()),
        "no key keeps a user: {:?}",
        state.usage
    );
    assert!(state.execution_keys.is_empty());
}
