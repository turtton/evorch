//! No later turn of an intake run is told an allowed directory or a scratch path (#2292); an
//! ordinary conversation is still told both.
use std::path::Path;

use event_bus::{CompactionEvent, EventKind, EventReceiver, LifecycleEvent, RequestPurpose};
use providers::{ChatResponse, ContentBlock, Message, ToolSpec};
use tokio::sync::mpsc;

use super::*;
use crate::discord_intake::tests as discord;
use crate::github_intake::tests as github;
use crate::scratch::{ScratchKey, ThreadScratch};

const CHAT: &str = "chat-thread";

/// The text of every request of a turn, without the compaction requests.
struct Recorder(mpsc::UnboundedSender<String>);

#[async_trait::async_trait]
impl AgentModel for Recorder {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        if context.purpose == RequestPurpose::Agent {
            let text = messages
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let _ = self.0.send(text);
        }
        CompletingModel
            .complete(context, role, messages, tools)
            .await
    }
}

struct Project {
    root: std::path::PathBuf,
    first: std::path::PathBuf,
    second: std::path::PathBuf,
    scratch: Arc<ThreadScratch>,
    scratch_parent: std::path::PathBuf,
    storage: storage::Storage,
    database: storage::StorageConfig,
    _dirs: [tempfile::TempDir; 4],
    _database_dir: test_socket_dir::SplitDir,
}

impl Project {
    fn new() -> Self {
        let dirs = std::array::from_fn(|_| tempfile::tempdir().unwrap());
        let path = |index: usize| {
            let dir: &tempfile::TempDir = &dirs[index];
            dir.path().canonicalize().unwrap()
        };
        let scratch_parent = path(3).join("scratch");
        let database_dir = test_socket_dir::SplitDir::new();
        let database = storage::StorageConfig {
            db_path: database_dir.path().join("goal.sqlite3"),
            ..storage::StorageConfig::default()
        };
        Self {
            root: path(0),
            first: path(1),
            second: path(2),
            scratch: Arc::new(ThreadScratch::at(scratch_parent.clone())),
            scratch_parent,
            storage: storage::Storage::open(database.clone()).unwrap(),
            database,
            _dirs: dirs,
            _database_dir: database_dir,
        }
    }

    /// A runtime that declares both intake authorities and, like the other GitHub intake
    /// tests, registers the GitHub stubs so that a saved intake can be restored.
    fn runtime(&self) -> (AgentRuntime, mpsc::UnboundedReceiver<String>) {
        let (sender, requests) = mpsc::unbounded_channel();
        let bus = Arc::new(EventBus::new(1024));
        let executor = Arc::new(github::stub_executor(bus.clone()));
        let runtime = AgentRuntime::new(bus, executor, Arc::new(Recorder(sender)))
            .with_run_store(crate::RunStore::open(&self.database, self.storage.handle()).unwrap())
            .with_project_rules(Arc::new(crate::RulesSource::new(
                crate::ProjectTrust::Approved,
                crate::RulesSettings::from(&config::RulesConfig::default()),
                None,
                Some(self.root.clone()),
                None,
            )))
            .with_compaction(config::CompactionConfig {
                context_window_tokens: 1_000_000,
                keep_recent_tokens: 1,
                ..Default::default()
            });
        runtime.set_thread_scratch(self.scratch.clone());
        runtime.set_project_allowed_directories(self.root.clone(), vec![self.first.clone()]);
        runtime.declare_discord_intake(Arc::new(discord::Authority(AtomicBool::new(true))));
        runtime.declare_github_intake(Arc::new(github::Authority(AtomicBool::new(true))));
        (runtime, requests)
    }

    fn told_paths(&self, text: &str) -> Vec<&Path> {
        [&self.first, &self.second, &self.scratch_parent]
            .into_iter()
            .map(std::path::PathBuf::as_path)
            .filter(|path| text.contains(path.to_str().unwrap()))
            .collect()
    }
}

/// Waits for the end of the current turn; says whether the history was compacted before it.
async fn turn_end(events: &mut EventReceiver, run: RunId) -> bool {
    let run = run.to_string();
    let mut compacted = false;
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::Compaction(CompactionEvent::Compacted { run_id, .. }) if run_id == run => {
                compacted = true;
            }
            EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. }) if run_id == run => {
                return compacted;
            }
            _ => {}
        }
    }
}

/// What a run is told in the turns after its first: after an allowed-directory change, after a
/// compaction and after a restore that follows a scratch cleanup.
struct LaterTurns {
    first: String,
    changed: String,
    compacted: String,
    cleaned: String,
}

async fn later_turns(project: &Project, thread: &str, config: RunConfig) -> LaterTurns {
    let config = RunConfig {
        project_root: Some(project.root.clone()),
        ..config
    };
    let (runtime, mut requests) = project.runtime();
    let mut events = runtime.shared.bus.subscribe();
    let run = runtime
        .delegate_chat(thread, Role::Orchestrator, "first".into(), config.clone())
        .unwrap();
    turn_end(&mut events, run).await;
    let first = requests.recv().await.unwrap();

    runtime.set_project_allowed_directories(
        project.root.clone(),
        vec![project.first.clone(), project.second.clone()],
    );
    runtime.send_message(run, "second".into()).unwrap();
    turn_end(&mut events, run).await;
    let changed = requests.recv().await.unwrap();

    runtime.compact(run).unwrap();
    runtime.send_message(run, "third".into()).unwrap();
    assert!(turn_end(&mut events, run).await, "nothing was compacted");
    let compacted = requests.recv().await.unwrap();

    runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Stopped);
    project
        .scratch
        .prepare(&ScratchKey::Thread(thread.into()))
        .unwrap();
    project.scratch.reset_thread(thread);
    let (runtime, mut requests) = project.runtime();
    // Only a run with its own sandbox has a scratch. Set after the first incarnation,
    // because the sandboxed registry has no GitHub stubs to save in the catalog.
    let runtime = runtime.with_sandbox_root(project.root.clone());
    let mut events = runtime.shared.bus.subscribe();
    runtime.resume_chat(run, config).unwrap();
    runtime.send_message(run, "fourth".into()).unwrap();
    turn_end(&mut events, run).await;
    let cleaned = requests.recv().await.unwrap();

    LaterTurns {
        first,
        changed,
        compacted,
        cleaned,
    }
}

// Given: an ordinary conversation with an allowed directory and a thread scratch
// When: the directories change, its history is compacted and its scratch is cleaned up
// Then: it is told each of these
#[tokio::test]
async fn an_ordinary_run_is_told_paths_on_later_turns() {
    let project = Project::new();
    let turns = later_turns(
        &project,
        CHAT,
        RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    )
    .await;
    let added = format!("+ {} (read-only)", project.second.display());
    assert!(
        turns
            .changed
            .contains("[workspace update] Allowed directories changed")
            && turns.changed.contains(&added),
        "{}",
        turns.changed
    );
    assert!(
        turns
            .compacted
            .contains("[workspace update] Current allowed directories"),
        "{}",
        turns.compacted
    );
    for notice in [
        "[runtime temporary files] Temporary files (evorch): $TMPDIR is ",
        "was emptied during exclusive cold-start cleanup",
    ] {
        assert!(turns.cleaned.contains(notice), "{}", turns.cleaned);
    }
}

// Given: a Discord intake and a GitHub intake, each in the same project
// When: the same happens to them
// Then: no request of theirs ever names an allowed directory or a scratch path
#[tokio::test]
async fn an_intake_run_is_told_no_path_on_any_turn() {
    for (thread, config) in [
        (discord::THREAD, discord::intake_config()),
        (github::THREAD, github::github_config()),
    ] {
        let project = Project::new();
        let turns = later_turns(&project, thread, config).await;
        // Outside the compaction, what was already sent is only appended to.
        assert!(turns.changed.starts_with(&turns.first), "{thread}");
        assert!(turns.cleaned.starts_with(&turns.compacted), "{thread}");
        for (turn, text) in [
            ("first", &turns.first),
            ("after a directory change", &turns.changed),
            ("after a compaction", &turns.compacted),
            ("after a scratch cleanup", &turns.cleaned),
        ] {
            assert_eq!(
                project.told_paths(text),
                Vec::<&Path>::new(),
                "{thread} {turn}: {text}"
            );
        }
    }
}
