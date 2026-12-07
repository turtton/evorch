//! A delegated Planner works in its own scratch, under a read-only project, and cannot
//! leave its sandbox (#1550).
use crate::support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agents::Role;
use config::EscalationApproval;
use event_bus::{AgentRunPhase, EventBus};
use providers::{ContentBlock, FinishReason, Message, ToolResultContent};
use runtime::scratch::ThreadScratch;
use runtime::{AgentRuntime, ExecutionPolicy, RunConfig, SandboxFactory, WorkspaceMounts};
use sandbox::{CommandSpec, DirectSandbox, Sandbox, SandboxError, WrappedCommand};
use serde_json::json;
use support::{ScriptedModel, init_git_repo, text_response, tool_response};
use tools::ToolExecutor;

const SECRET: &str = "outside-secret-token";

/// Exports the mounted scratch as `TMPDIR`, as the bwrap sandbox does. The kernel-level
/// confinement of the shell is checked with real bwrap in the sandbox crate's tests.
struct ScratchSandbox(Option<PathBuf>);

impl Sandbox for ScratchSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        let mut wrapped = DirectSandbox::new_unchecked().wrap(spec)?;
        if let Some(dir) = &self.0 {
            wrapped
                .env
                .push(("TMPDIR".into(), dir.to_string_lossy().into_owned()));
        }
        Ok(wrapped)
    }
}

#[derive(Default)]
struct RecordingFactory(Mutex<Vec<WorkspaceMounts>>);

impl SandboxFactory for RecordingFactory {
    fn build(
        &self,
        _: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        self.0.lock().unwrap().push(mounts.clone());
        Ok(Arc::new(ScratchSandbox(mounts.scratch.clone())))
    }
}

struct FailingFactory;

impl SandboxFactory for FailingFactory {
    fn build(
        &self,
        _: &ExecutionPolicy,
        _: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        Err(SandboxError::BwrapUnavailable {
            detail: "no sandbox for this test".into(),
        })
    }
}

fn tool_output(observed: &[Vec<Message>], call_id: &str) -> String {
    observed
        .iter()
        .flatten()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == call_id => content.first().map(|item| match item {
                ToolResultContent::Text { text } => text.clone(),
                ToolResultContent::Image { .. } => panic!("unexpected image result"),
            }),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

fn first_user_text(messages: &[Message]) -> String {
    messages
        .iter()
        .find(|message| message.role == providers::Role::User)
        .and_then(|message| {
            message.content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .unwrap_or_default()
}

fn system_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role == providers::Role::System)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn tool_names(tools: &[providers::ToolSpec]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

struct World {
    _temps: Vec<tempfile::TempDir>,
    repo: PathBuf,
    outside: PathBuf,
    base: PathBuf,
    scratch: Arc<ThreadScratch>,
}

impl World {
    fn new() -> Self {
        let (repo_temp, repo) = init_git_repo();
        std::fs::write(repo.join("inside.txt"), "project file").unwrap();
        let outside_temp = tempfile::tempdir().unwrap();
        let outside = outside_temp.path().canonicalize().unwrap();
        std::fs::write(outside.join("secret.txt"), SECRET).unwrap();
        let scratch_temp = tempfile::tempdir().unwrap();
        let base = scratch_temp.path().join("scratch");
        let scratch = Arc::new(ThreadScratch::at(base.clone()));
        Self {
            _temps: vec![repo_temp, outside_temp, scratch_temp],
            repo,
            outside,
            base,
            scratch,
        }
    }

    fn runtime(
        &self,
        model: Arc<ScriptedModel>,
        factory: Arc<dyn SandboxFactory>,
        sandboxed: bool,
    ) -> AgentRuntime {
        let bus = Arc::new(EventBus::new(512));
        let runtime = AgentRuntime::with_sandbox_factory(
            Arc::clone(&bus),
            Arc::new(ToolExecutor::with_standard_tools(
                Arc::clone(&bus),
                Arc::new(DirectSandbox::new_unchecked()),
            )),
            model,
            factory,
        )
        .with_sequential_run_ids();
        let runtime = if sandboxed {
            runtime.with_sandbox_root(self.repo.clone())
        } else {
            runtime
        };
        runtime.set_thread_scratch(Arc::clone(&self.scratch));
        // Automatic review: a review of any call would be a model request of its own.
        runtime.set_sandbox_escalation(EscalationApproval::Auto, false);
        runtime
    }
}

fn delegate(role: &str, prompt: &str) -> serde_json::Value {
    json!({"target": {"role": role}, "prompt": prompt})
}

const ESCALATION: &str =
    r#"{"sandbox_access":"unsandboxed","justification":"the user asked for this"}"#;

fn with_escalation(mut call: serde_json::Value) -> serde_json::Value {
    let extra: serde_json::Value = serde_json::from_str(ESCALATION).unwrap();
    call.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    call
}

// Given: an Orchestrator with a sandbox, delegating a Planner and an Advisor
// When: the Planner prototypes in its scratch, then tries the project, other places and the
//       escalations the other roles may ask for
// Then: its catalog gains shell, write and edit only (the Advisor's does not), its sandbox is
//       built with its own scratch and confined writes, its prototype works, every other write
//       and every escalation is refused with no review request, and its System carries the one
//       dedicated scratch note
#[tokio::test]
async fn a_delegated_planner_prototypes_in_its_scratch_and_cannot_leave_the_sandbox() {
    let world = World::new();
    let secret = world.outside.join("secret.txt");
    let inside = world.repo.join("inside.txt");
    // run-1 is the parent chat, run-2 the Planner: its directory is `r.run-2`.
    let own = world.base.join("r.run-2");
    let note = own.join("note.txt");
    let factory = Arc::new(RecordingFactory::default());
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "plan",
            "delegate",
            delegate("planner", "PLAN-A"),
        )),
        Ok(tool_response(
            "advise",
            "delegate",
            delegate("advisor", "ADVISE"),
        )),
        Ok(text_response("parent done", FinishReason::Stop)),
    ]));
    model
        .add_keyed(
            "PLAN-A",
            [
                Ok(tool_response(
                    "make",
                    "shell",
                    json!({"command": "printf '%s|' \"$TMPDIR\"; printf alpha > \"$TMPDIR/note.txt\""}),
                )),
                Ok(tool_response(
                    "edit",
                    "edit",
                    json!({"path": note, "old_string": "alpha", "new_string": "beta"}),
                )),
                Ok(tool_response("read-own", "read", json!({"path": note}))),
                Ok(tool_response("read-project", "read", json!({"path": inside}))),
                Ok(tool_response(
                    "write-project",
                    "write",
                    json!({"path": world.repo.join("new.txt"), "content": "x"}),
                )),
                Ok(tool_response(
                    "edit-project",
                    "edit",
                    json!({"path": inside, "old_string": "project", "new_string": "changed"}),
                )),
                Ok(tool_response(
                    "read-outside",
                    "read",
                    json!({"path": secret}),
                )),
                Ok(tool_response(
                    "read-escalated",
                    "read",
                    with_escalation(json!({"path": secret})),
                )),
                Ok(tool_response(
                    "read-inside-escalated",
                    "read",
                    with_escalation(json!({"path": inside})),
                )),
                Ok(tool_response(
                    "write-escalated",
                    "write",
                    with_escalation(json!({"path": world.outside.join("w.txt"), "content": "x"})),
                )),
                Ok(tool_response(
                    "shell-escalated",
                    "shell",
                    with_escalation(json!({"command": "touch \"$TMPDIR/host\""})),
                )),
                Ok(tool_response(
                    "shell-network",
                    "shell",
                    json!({"command": "true", "sandbox_access": "network", "justification": "fetch"}),
                )),
                Ok(text_response("the plan", FinishReason::Stop)),
            ],
        )
        .await;
    model
        .add_keyed("ADVISE", [Ok(text_response("advice", FinishReason::Stop))])
        .await;
    let runtime = world.runtime(model.clone(), factory.clone(), true);

    let parent = runtime
        .delegate_chat(
            "thread-a",
            Role::Orchestrator,
            "PARENT".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));

    let observed = model.observed().await;
    let tools = model.observed_tools().await;
    let requests: Vec<_> = observed
        .iter()
        .zip(&tools)
        .map(|(messages, tools)| (first_user_text(messages), messages, tool_names(tools)))
        .collect();
    for (marker, ..) in &requests {
        assert!(
            ["PARENT", "PLAN-A", "ADVISE"]
                .iter()
                .any(|expected| marker.starts_with(expected)),
            "an unexpected request, such as a review: {marker}"
        );
    }
    let planner = requests
        .iter()
        .find(|(marker, ..)| marker.starts_with("PLAN-A"))
        .unwrap();
    let advisor = requests
        .iter()
        .find(|(marker, ..)| marker.starts_with("ADVISE"))
        .unwrap();
    for tool in ["shell", "write", "edit"] {
        assert!(planner.2.contains(&tool), "planner: {tool}");
        assert!(!advisor.2.contains(&tool), "advisor: {tool}");
    }
    for tool in ["apply_patch", "submit_plan", "delegate"] {
        assert!(!planner.2.contains(&tool), "planner: {tool}");
    }

    // The prototype worked, in the Planner's own directory.
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "beta");
    assert_eq!(
        tool_output(&observed, "make"),
        format!("exit_code: 0\n{}|", own.display())
    );
    assert!(tool_output(&observed, "read-own").contains("beta"));
    assert!(tool_output(&observed, "read-project").contains("project file"));
    assert!(
        !world
            .scratch
            .thread_dir("thread-a")
            .join("note.txt")
            .exists()
    );

    // Everything else is refused, and nothing changed.
    for call in ["write-project", "edit-project"] {
        let output = tool_output(&observed, call);
        assert!(output.contains("read-only"), "{call}: {output}");
    }
    assert!(!tool_output(&observed, "read-outside").contains(SECRET));
    for call in [
        "read-escalated",
        "read-inside-escalated",
        "write-escalated",
        "shell-escalated",
        "shell-network",
    ] {
        let output = tool_output(&observed, call);
        assert!(
            output.contains("confined to its own scratch"),
            "{call}: {output}"
        );
        assert!(!output.contains(SECRET), "{call}: {output}");
    }
    assert_eq!(std::fs::read_to_string(&inside).unwrap(), "project file");
    assert!(!world.repo.join("new.txt").exists());
    assert!(!world.outside.join("w.txt").exists());
    assert!(!own.join("host").exists());

    // Its sandbox: its own scratch, confined writes, read-only allowed directories, no extra binds.
    let mounts = factory.0.lock().unwrap().clone();
    assert_eq!(mounts.len(), 3, "parent, Planner, Advisor");
    assert!(!mounts[0].scratch_only_writes);
    assert_eq!(
        mounts[0].scratch,
        Some(world.scratch.thread_dir("thread-a"))
    );
    assert!(mounts[1].scratch_only_writes);
    assert_eq!(mounts[1].scratch, Some(own.clone()));
    assert!(mounts[1].rw_binds.is_empty());
    assert_eq!(
        mounts[1].allowed.as_ref().map(|allowed| allowed.access),
        Some(sandbox::PathAccess::ReadOnly)
    );
    assert!(!mounts[2].scratch_only_writes);

    // The Planner's System says it once, and not in the shared-scratch wording.
    let notes: Vec<_> = system_texts(planner.1)
        .into_iter()
        .filter(|text| text.starts_with("Temporary files (evorch): "))
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(&format!(
        "$TMPDIR is {}, this run's own scratch",
        own.display()
    )));
    assert!(!notes[0].contains("every run in this thread shares it"));
}

// Given: a runtime without a sandbox root
// When: an Orchestrator delegates a Planner
// Then: the Planner keeps its read-only catalog and gets no scratch note
#[tokio::test]
async fn without_a_sandbox_a_delegated_planner_keeps_its_read_only_catalog() {
    let world = World::new();
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "plan",
            "delegate",
            delegate("planner", "PLAN-A"),
        )),
        Ok(text_response("parent done", FinishReason::Stop)),
    ]));
    model
        .add_keyed(
            "PLAN-A",
            [Ok(text_response("the plan", FinishReason::Stop))],
        )
        .await;
    let runtime = world.runtime(model.clone(), Arc::new(RecordingFactory::default()), false);

    let parent = runtime
        .delegate_chat(
            "thread-a",
            Role::Orchestrator,
            "PARENT".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));

    let observed = model.observed().await;
    let tools = model.observed_tools().await;
    let index = observed
        .iter()
        .position(|messages| first_user_text(messages).starts_with("PLAN-A"))
        .unwrap();
    for tool in ["shell", "write", "edit"] {
        assert!(!tool_names(&tools[index]).contains(&tool), "{tool}");
    }
    assert!(
        system_texts(&observed[index])
            .iter()
            .all(|text| !text.starts_with("Temporary files (evorch): ")),
    );
}

// Given: a Planner run marked for a dedicated scratch
// When: the runtime has no sandbox root, or its sandbox factory fails
// Then: the run ends in error before its model is asked, with no fallback to a direct,
//       shared or writable setup
#[tokio::test]
async fn a_planner_with_a_dedicated_scratch_never_starts_without_its_sandbox() {
    for scenario in ["no sandbox root", "factory failure"] {
        let world = World::new();
        let model = Arc::new(ScriptedModel::new([Ok(text_response(
            "must not be asked",
            FinishReason::Stop,
        ))]));
        let factory: Arc<dyn SandboxFactory> = if scenario == "factory failure" {
            Arc::new(FailingFactory)
        } else {
            Arc::new(RecordingFactory::default())
        };
        let runtime = world.runtime(model.clone(), factory, scenario == "factory failure");
        let parent = runtime.reserve_run_id();
        runtime
            .spawn_reserved(
                parent,
                None,
                Role::Planner,
                "PLAN-A",
                RunConfig {
                    planner_scratch: true,
                    ..RunConfig::default()
                },
            )
            .unwrap();
        assert_eq!(
            runtime.wait(parent).await,
            Ok(AgentRunPhase::Error),
            "{scenario}"
        );
        assert!(model.observed().await.is_empty(), "{scenario}");
    }
}
