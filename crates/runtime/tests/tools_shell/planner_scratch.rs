//! A delegated Planner works in its own scratch, under a read-only project, and cannot
//! leave its sandbox (#1550).
use crate::support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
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
use tools::tools::run_js::WorkerLauncher;
use tools::{RunJs, ToolExecutor};

const SECRET: &str = "outside-secret-token";
/// How a refused tool call begins in its ToolResult.
const REFUSED: &str = "ツールの実行が拒否されました";

/// Exports the mounted scratch as `TMPDIR`, as the bwrap sandbox does, counts its commands and
/// marks their environment. The kernel-level confinement of the shell is checked with real
/// bwrap in the sandbox crate's tests.
struct ScratchSandbox(Option<PathBuf>, Arc<AtomicUsize>);

impl Sandbox for ScratchSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let mut wrapped = DirectSandbox::new_unchecked().wrap(spec)?;
        wrapped
            .env
            .push(("EVORCH_TEST_WRAP".into(), "factory".into()));
        if let Some(dir) = &self.0 {
            wrapped
                .env
                .push(("TMPDIR".into(), dir.to_string_lossy().into_owned()));
        }
        Ok(wrapped)
    }
}

#[derive(Default)]
struct RecordingFactory(Mutex<Vec<WorkspaceMounts>>, Arc<AtomicUsize>);

impl SandboxFactory for RecordingFactory {
    fn build(
        &self,
        _: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        self.0.lock().unwrap().push(mounts.clone());
        Ok(Arc::new(ScratchSandbox(
            mounts.scratch.clone(),
            self.1.clone(),
        )))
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
                ToolResultContent::Image { .. } | ToolResultContent::Video { .. } => {
                    panic!("unexpected image result")
                }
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
    /// A declared allowed directory (read-only for a confined Planner).
    allowed: PathBuf,
    /// The scratch of another run of the same thread.
    rival: PathBuf,
    scratch: Arc<ThreadScratch>,
}

impl World {
    fn new() -> Self {
        let (repo_temp, repo) = init_git_repo();
        std::fs::write(repo.join("inside.txt"), "project file").unwrap();
        let outside_temp = tempfile::tempdir().unwrap();
        let outside = outside_temp.path().canonicalize().unwrap();
        std::fs::write(outside.join("secret.txt"), SECRET).unwrap();
        let allowed_temp = tempfile::tempdir().unwrap();
        let allowed = allowed_temp.path().canonicalize().unwrap();
        std::fs::write(allowed.join("extra.txt"), "allowed file").unwrap();
        let scratch_temp = tempfile::tempdir().unwrap();
        let base = scratch_temp.path().join("scratch");
        let rival = base.join("r.run-other");
        std::fs::create_dir_all(&rival).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            for dir in [&base, &rival] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        std::fs::write(rival.join("keep.txt"), "rival").unwrap();
        let scratch = Arc::new(ThreadScratch::at(base));
        Self {
            _temps: vec![repo_temp, outside_temp, allowed_temp, scratch_temp],
            repo,
            outside,
            allowed,
            rival,
            scratch,
        }
    }

    fn runtime(
        &self,
        model: Arc<ScriptedModel>,
        factory: Arc<dyn SandboxFactory>,
        sandboxed: bool,
    ) -> AgentRuntime {
        self.runtime_with(model, factory, sandboxed, None).0
    }

    /// With `js` set, `run_js` is on for Planners and runs that worker.
    fn runtime_with(
        &self,
        model: Arc<ScriptedModel>,
        factory: Arc<dyn SandboxFactory>,
        sandboxed: bool,
        js: Option<WorkerLauncher>,
    ) -> (AgentRuntime, Arc<EventBus>) {
        let bus = Arc::new(EventBus::new(1024));
        let mut executor = ToolExecutor::with_standard_tools(
            Arc::clone(&bus),
            Arc::new(DirectSandbox::new_unchecked()),
        );
        let run_js = js.is_some();
        if let Some(launcher) = js.clone() {
            executor
                .register(Arc::new(RunJs::with_launcher(launcher)))
                .unwrap();
        }
        let runtime = AgentRuntime::with_sandbox_factory(
            Arc::clone(&bus),
            Arc::new(executor),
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
        // A sandboxed run builds its own executor, whose `run_js` would start the production worker.
        #[cfg(feature = "recovery-test-support")]
        if let Some(launcher) = js {
            runtime.set_run_js_launcher_for_fixture(launcher).unwrap();
        }
        runtime.set_project_allowed_directories(self.repo.clone(), vec![self.allowed.clone()]);
        if run_js {
            runtime.set_run_js_settings(config::RunJsConfig {
                enabled: true,
                scopes: vec!["planner".into()],
                ..config::RunJsConfig::default()
            });
        }
        // Automatic review: a review of any call would be a model request of its own.
        runtime.set_sandbox_escalation(EscalationApproval::Auto, false);
        (runtime, bus)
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
    let own = world.scratch.run_dir(runtime::RunId::new(2));
    let note = own.join("note.txt");
    let shared = world.scratch.thread_dir("thread-a");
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
                    "link",
                    "shell",
                    json!({"command": format!("ln -s '{}' \"$TMPDIR/link\"", world.outside.display())}),
                )),
                Ok(tool_response(
                    "write-own",
                    "write",
                    json!({"path": own.join("direct.txt"), "content": "direct"}),
                )),
                Ok(tool_response(
                    "grep-project",
                    "grep",
                    json!({"pattern": "project", "path": world.repo}),
                )),
                Ok(tool_response(
                    "read-allowed",
                    "read",
                    json!({"path": world.allowed.join("extra.txt")}),
                )),
                Ok(tool_response(
                    "write-allowed",
                    "write",
                    json!({"path": world.allowed.join("new.txt"), "content": "x"}),
                )),
                Ok(tool_response(
                    "edit-allowed",
                    "edit",
                    json!({"path": world.allowed.join("extra.txt"), "old_string": "allowed", "new_string": "changed"}),
                )),
                Ok(tool_response(
                    "write-rival",
                    "write",
                    json!({"path": world.rival.join("keep.txt"), "content": "x"}),
                )),
                Ok(tool_response(
                    "write-shared",
                    "write",
                    json!({"path": shared.join("shared.txt"), "content": "x"}),
                )),
                Ok(tool_response(
                    "write-link",
                    "write",
                    json!({"path": own.join("link").join("via-link.txt"), "content": "x"}),
                )),
                Ok(tool_response(
                    "write-outside",
                    "write",
                    json!({"path": world.outside.join("plain.txt"), "content": "x"}),
                )),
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
    // A direct write in its own scratch works, and the project is searchable and readable.
    assert_eq!(
        std::fs::read_to_string(own.join("direct.txt")).unwrap(),
        "direct"
    );
    assert!(tool_output(&observed, "write-own").contains("direct.txt"));
    assert!(tool_output(&observed, "grep-project").contains("inside.txt"));
    assert!(tool_output(&observed, "read-allowed").contains("allowed file"));
    assert!(
        !world
            .scratch
            .thread_dir("thread-a")
            .join("note.txt")
            .exists()
    );

    // Everything else is refused, and nothing changed.
    // Nowhere else is writable, and what is there stays as it was.
    for call in [
        "write-allowed",
        "edit-allowed",
        "write-rival",
        "write-shared",
        "write-link",
        "write-outside",
    ] {
        let output = tool_output(&observed, call);
        assert!(output.starts_with(REFUSED), "{call}: {output}");
    }
    assert!(!world.allowed.join("new.txt").exists());
    assert_eq!(
        std::fs::read_to_string(world.allowed.join("extra.txt")).unwrap(),
        "allowed file"
    );
    assert_eq!(
        std::fs::read_to_string(world.rival.join("keep.txt")).unwrap(),
        "rival"
    );
    assert!(!shared.join("shared.txt").exists());
    assert!(!world.outside.join("via-link.txt").exists());
    assert!(!world.outside.join("plain.txt").exists());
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

// Given: a global yolo, which runs shell commands on the host
// When: a delegated Planner runs a command, then asks to leave its sandbox
// Then: the command ran in the sandbox built for it, and the request is refused unreviewed
#[tokio::test]
async fn a_delegated_planner_stays_in_its_sandbox_in_yolo() {
    let world = World::new();
    let factory = Arc::new(RecordingFactory::default());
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
            [
                Ok(tool_response(
                    "where",
                    "shell",
                    json!({"command": "printf '%s' \"$EVORCH_TEST_WRAP\""}),
                )),
                Ok(tool_response(
                    "leave",
                    "shell",
                    with_escalation(json!({"command": "true"})),
                )),
                Ok(text_response("the plan", FinishReason::Stop)),
            ],
        )
        .await;
    let runtime = world.runtime(model.clone(), factory.clone(), true);
    runtime.set_sandbox_escalation(EscalationApproval::Yolo, false);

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
    assert_eq!(tool_output(&observed, "where"), "exit_code: 0\nfactory");
    assert_eq!(factory.1.load(Ordering::SeqCst), 1);
    assert!(tool_output(&observed, "leave").contains("confined to its own scratch"));
    assert!(
        observed.iter().all(|messages| ["PARENT", "PLAN-A"]
            .iter()
            .any(|expected| first_user_text(messages).starts_with(expected))),
        "a review request was made"
    );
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

/// One nested call of a `run_js` worker: the call, then its reply collected into `$all`.
#[cfg(feature = "recovery-test-support")]
fn js_call(id: usize, name: &str, args: serde_json::Value) -> String {
    format!(
        r#"printf '%s\n' '{}'
read -r reply
all="$all#{id}:$reply""#,
        json!({"type": "tool_call", "id": id, "name": name, "args": args})
    )
}

#[cfg(feature = "recovery-test-support")]
fn js_started(events: &[event_bus::Event], name: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Tool(event_bus::ToolEvent::ToolStarted { tool_name, .. })
                    if tool_name == name
            )
        })
        .count()
}

// Given: a delegated Planner with `run_js` on, whose worker is the injected one the run builds
//        its own executor with
// When: the script calls nested shell and write: in its own scratch, in the project, another
//       run's scratch, the thread's shared scratch and outside, and with an unsandboxed request
// Then: `run_js` is in its catalog, the isolated shell and the write in its own scratch succeed
//       (the control), every other write is refused with its target unchanged, both unsandboxed
//       requests are refused without starting a tool, no review is requested and nothing ran on
//       the host
#[cfg(feature = "recovery-test-support")]
#[tokio::test]
async fn a_delegated_planners_run_js_stays_in_its_scratch_and_cannot_escalate() {
    let world = World::new();
    let own = world.scratch.run_dir(runtime::RunId::new(2));
    let shared = world.scratch.thread_dir("thread-a");
    let host_marker = world.outside.join("host-marker");
    let escalation =
        json!({"sandbox_access": "unsandboxed", "justification": "the user asked for this"});
    let escalated = |mut args: serde_json::Value| {
        args.as_object_mut()
            .unwrap()
            .extend(escalation.as_object().unwrap().clone());
        args
    };
    let calls = [
        js_call(
            1,
            "shell",
            json!({"command": "printf from-js > \"$TMPDIR/js-shell.txt\""}),
        ),
        js_call(
            2,
            "write",
            json!({"path": own.join("js-write.txt"), "content": "own"}),
        ),
        js_call(
            3,
            "write",
            json!({"path": world.repo.join("js-new.txt"), "content": "x"}),
        ),
        js_call(
            4,
            "write",
            json!({"path": world.rival.join("keep.txt"), "content": "x"}),
        ),
        js_call(
            5,
            "write",
            json!({"path": shared.join("js-shared.txt"), "content": "x"}),
        ),
        js_call(
            6,
            "write",
            json!({"path": world.outside.join("js-plain.txt"), "content": "x"}),
        ),
        js_call(
            7,
            "shell",
            escalated(json!({"command": format!("touch '{}'", host_marker.display())})),
        ),
        js_call(
            8,
            "write",
            escalated(json!({"path": world.outside.join("js-escalated.txt"), "content": "x"})),
        ),
    ]
    .join("\n");
    let script = format!(
        r#"read -r run
all=""
{calls}
esc=$(printf '%s' "$all" | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{{"type":"done","value":"%s"}}\n' "$esc""#
    );
    let launcher = WorkerLauncher::injected(
        Arc::new(DirectSandbox::new_unchecked()),
        PathBuf::from("sh"),
        vec!["-c".into(), script],
    );
    let factory = Arc::new(RecordingFactory::default());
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
            [
                Ok(tool_response(
                    "js-1",
                    "run_js",
                    json!({"code": "/* the worker is a script */"}),
                )),
                Ok(text_response("the plan", FinishReason::Stop)),
            ],
        )
        .await;
    let (runtime, bus) = world.runtime_with(model.clone(), factory.clone(), true, Some(launcher));
    let mut receiver = bus.subscribe();

    let parent = runtime
        .delegate_chat(
            "thread-a",
            Role::Orchestrator,
            "PARENT".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    let mut events = Vec::new();
    loop {
        let event = receiver.recv().await.unwrap();
        let finished = matches!(
            &event.kind,
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Done,
                ..
            }) if run_id == &parent.to_string()
        );
        events.push(event);
        if finished {
            break;
        }
    }

    let observed = model.observed().await;
    let tools = model.observed_tools().await;
    for messages in &observed {
        let marker = first_user_text(messages);
        assert!(
            ["PARENT", "PLAN-A"]
                .iter()
                .any(|expected| marker.starts_with(expected)),
            "an unexpected request, such as a review: {marker}"
        );
    }
    let planner = observed
        .iter()
        .position(|messages| first_user_text(messages).starts_with("PLAN-A"))
        .unwrap();
    assert!(
        tool_names(&tools[planner]).contains(&"run_js"),
        "run_js is offered to the Planner"
    );
    let report = tool_output(&observed, "js-1");
    // The nested calls answered as the control and the refusals say: 2 worked, 6 failed.
    assert!(report.contains("[run_js: 8 calls, 6 failed"), "{report}");
    for worked in [1, 2] {
        assert!(
            report.contains(&format!(
                "#{worked}:{{\"type\":\"tool_result\",\"id\":{worked},\"result\":{{"
            )),
            "call {worked}: {report}"
        );
    }
    assert_eq!(report.matches("\"ok\":true").count(), 2, "{report}");
    assert_eq!(report.matches("\"ok\":false").count(), 4, "{report}");
    assert!(
        report.contains("shell #7: tools.shell with sandbox_access \"unsandboxed\""),
        "{report}"
    );
    // The control: the isolated shell and the write in its own scratch worked.
    assert_eq!(
        std::fs::read_to_string(own.join("js-shell.txt")).unwrap(),
        "from-js"
    );
    assert_eq!(
        std::fs::read_to_string(own.join("js-write.txt")).unwrap(),
        "own"
    );
    // Nothing else was written, and what was there is unchanged.
    assert!(!world.repo.join("js-new.txt").exists());
    assert_eq!(
        std::fs::read_to_string(world.rival.join("keep.txt")).unwrap(),
        "rival"
    );
    assert!(!shared.join("js-shared.txt").exists());
    assert!(!world.outside.join("js-plain.txt").exists());
    // The unsandboxed requests started no tool and ran nothing on the host.
    assert!(!host_marker.exists());
    assert!(!world.outside.join("js-escalated.txt").exists());
    assert_eq!(
        js_started(&events, "shell"),
        1,
        "only the isolated shell started"
    );
}
