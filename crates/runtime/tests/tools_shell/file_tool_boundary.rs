//! Direct file tools in production runs are confined to the sandbox boundary
//! and leave it only through the shell escalation gate (ADR 0033).
use crate::support;

use std::path::PathBuf;
use std::sync::Arc;

use agents::Role;
use config::EscalationApproval;
use event_bus::{AgentRunPhase, EventBus, EventKind, ToolEvent};
use providers::{ContentBlock, FinishReason, Message, ToolResultContent};
use runtime::scratch::ThreadScratch;
use runtime::{
    AgentRuntime, ExecutionPolicy, ProjectTrust, RunConfig, SandboxFactory, WorkspaceMounts,
};
use sandbox::{CommandSpec, DirectSandbox, Sandbox, SandboxError, WrappedCommand};
use serde_json::json;
use support::{ScriptedModel, init_git_repo, text_response, tool_response};
use tools::ToolExecutor;

const SECRET: &str = "outside-secret-token";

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

struct ScratchFactory;

impl SandboxFactory for ScratchFactory {
    fn build(
        &self,
        _: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        Ok(Arc::new(ScratchSandbox(mounts.scratch.clone())))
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

struct Paths {
    _temps: Vec<tempfile::TempDir>,
    repo: PathBuf,
    outside: PathBuf,
    scratch: Arc<ThreadScratch>,
}

impl Paths {
    fn new() -> Self {
        let (repo_temp, repo) = init_git_repo();
        std::fs::write(repo.join("inside.txt"), "project file").unwrap();
        let outside_temp = tempfile::tempdir().unwrap();
        let outside = outside_temp.path().canonicalize().unwrap();
        std::fs::write(outside.join("secret.txt"), SECRET).unwrap();
        let scratch_temp = tempfile::tempdir().unwrap();
        let scratch = Arc::new(ThreadScratch::at(scratch_temp.path().join("scratch")));
        Self {
            _temps: vec![repo_temp, outside_temp, scratch_temp],
            repo,
            outside,
            scratch,
        }
    }

    fn runtime(
        &self,
        model: Arc<ScriptedModel>,
        approval: EscalationApproval,
    ) -> (AgentRuntime, Arc<EventBus>) {
        let bus = Arc::new(EventBus::new(512));
        let runtime = AgentRuntime::with_sandbox_factory(
            Arc::clone(&bus),
            Arc::new(ToolExecutor::with_standard_tools(
                Arc::clone(&bus),
                Arc::new(DirectSandbox::new_unchecked()),
            )),
            model,
            Arc::new(ScratchFactory),
        )
        .with_sequential_run_ids()
        .with_sandbox_root(self.repo.clone());
        runtime.set_thread_scratch(Arc::clone(&self.scratch));
        runtime.set_sandbox_escalation(approval, false);
        (runtime, bus)
    }
}

async fn run(runtime: &AgentRuntime, role: Role) -> AgentRunPhase {
    let run = runtime
        .delegate_chat("thread-a", role, "WORK".into(), RunConfig::default())
        .unwrap();
    runtime.wait(run).await.unwrap()
}

fn escalated(path: &std::path::Path) -> serde_json::Value {
    json!({"path": path, "sandbox_access": "unsandboxed", "justification": "the user asked for this file"})
}

fn assert_guided_denial(output: &str) {
    assert!(
        output.contains("sandbox_access: \"unsandboxed\""),
        "{output}"
    );
    assert!(output.contains("allowed directory"), "{output}");
    assert!(!output.contains(SECRET), "{output}");
}

const LOW_RISK: &str =
    r#"{"approve":true,"reason":"the user asked","risk_level":"low","scope_match":"full"}"#;

// Given: a Worker in a production-shaped run with automatic review
// When: it uses file tools inside, outside and on read-only parts of the boundary
// Then: only boundary paths work without review, and outside access needs an approval
#[tokio::test]
async fn worker_file_tools_follow_the_sandbox_boundary_and_reviewed_escalation() {
    let paths = Paths::new();
    let secret = paths.outside.join("secret.txt");
    let new_outside = paths.outside.join("new.txt");
    let denied_outside = paths.outside.join("denied.txt");
    let scratch_note = paths.scratch.thread_dir("thread-a").join("note.txt");
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "outside-read",
            "read",
            json!({"path": secret}),
        )),
        Ok(tool_response("escalated-read", "read", escalated(&secret))),
        Ok(text_response(LOW_RISK, FinishReason::Stop)),
        Ok(tool_response(
            "outside-write",
            "write",
            json!({"path": new_outside, "content": "x"}),
        )),
        Ok(tool_response(
            "declined-write",
            "write",
            json!({"path": denied_outside, "content": "x", "sandbox_access": "unsandboxed", "justification": "store notes"}),
        )),
        Ok(text_response(
            r#"{"approve":false,"reason":"not requested by the user","risk_level":"medium","scope_match":"full"}"#,
            FinishReason::Stop,
        )),
        Ok(tool_response(
            "escalated-write",
            "write",
            json!({"path": new_outside, "content": "approved", "sandbox_access": "unsandboxed", "justification": "the user asked for notes"}),
        )),
        Ok(text_response(LOW_RISK, FinishReason::Stop)),
        Ok(tool_response(
            "project-read",
            "read",
            json!({"path": "inside.txt"}),
        )),
        Ok(tool_response(
            "scratch-write",
            "shell",
            json!({"command": "printf scratch > \"$TMPDIR/note.txt\""}),
        )),
        Ok(tool_response(
            "scratch-read",
            "read",
            json!({"path": scratch_note}),
        )),
        Ok(tool_response(
            "system-read",
            "read",
            json!({"path": "/etc/passwd"}),
        )),
        Ok(tool_response(
            "readonly-write",
            "write",
            json!({"path": "/etc/evorch-boundary-probe", "content": "x"}),
        )),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, _) = paths.runtime(model.clone(), EscalationApproval::Auto);

    assert_eq!(run(&runtime, Role::Worker).await, AgentRunPhase::Done);

    let observed = model.observed().await;
    assert_guided_denial(&tool_output(&observed, "outside-read"));
    assert!(tool_output(&observed, "escalated-read").contains(SECRET));
    assert_guided_denial(&tool_output(&observed, "outside-write"));
    let declined = tool_output(&observed, "declined-write");
    assert!(declined.contains("not requested by the user"), "{declined}");
    assert!(!denied_outside.exists());
    assert_eq!(std::fs::read_to_string(&new_outside).unwrap(), "approved");
    assert!(tool_output(&observed, "project-read").contains("project file"));
    assert!(tool_output(&observed, "scratch-read").contains("scratch"));
    assert!(tool_output(&observed, "system-read").contains("root"));
    let read_only = tool_output(&observed, "readonly-write");
    assert!(read_only.contains("read-only"), "{read_only}");
    assert!(!PathBuf::from("/etc/evorch-boundary-probe").exists());
}

fn respond_to_file_access(
    bus: &Arc<EventBus>,
    answers: Vec<bool>,
) -> tokio::task::JoinHandle<Vec<serde_json::Value>> {
    let bus = Arc::clone(bus);
    let mut events = bus.subscribe();
    tokio::spawn(async move {
        let mut seen = Vec::new();
        for approved in answers {
            loop {
                let event = events.recv().await.expect("approval request");
                if let EventKind::Tool(ToolEvent::ApprovalRequested {
                    call_id,
                    input: Some(input),
                    ..
                }) = event.kind
                    && input["kind"] == "file_access"
                {
                    seen.push(input);
                    sandbox::approval::ApprovalRegistry::for_bus(&bus)
                        .resolve_presented(
                            &(call_id),
                            approved,
                            sandbox::approval::ApprovalProvenance::CLI,
                        )
                        .expect("resolve live approval");
                    break;
                }
            }
        }
        seen
    })
}

// Given: user approval mode / When: the user rejects and then approves outside reads
// Then: only the approved call returns content, and the request names tool, path and reason
#[tokio::test]
async fn user_mode_decides_each_outside_access_from_the_approval_answer() {
    let paths = Paths::new();
    let secret = paths.outside.join("secret.txt");
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response("rejected", "read", escalated(&secret))),
        Ok(tool_response("approved", "read", escalated(&secret))),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, bus) = paths.runtime(model.clone(), EscalationApproval::User);
    let responder = respond_to_file_access(&bus, vec![false, true]);

    assert_eq!(run(&runtime, Role::Worker).await, AgentRunPhase::Done);

    let requests = responder.await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["tool"], "read");
    assert_eq!(requests[0]["access"], "read");
    assert_eq!(requests[0]["path"], secret.to_string_lossy().as_ref());
    assert_eq!(requests[0]["justification"], "the user asked for this file");
    let observed = model.observed().await;
    let rejected = tool_output(&observed, "rejected");
    assert!(
        rejected.contains("denied by user") && !rejected.contains(SECRET),
        "{rejected}"
    );
    assert!(tool_output(&observed, "approved").contains(SECRET));
}

// Given: escalation disabled / When: a Worker asks for an outside read / Then: it is denied
#[tokio::test]
async fn off_mode_denies_every_outside_access() {
    let paths = Paths::new();
    let secret = paths.outside.join("secret.txt");
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response("off", "read", escalated(&secret))),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, _) = paths.runtime(model.clone(), EscalationApproval::Off);

    assert_eq!(run(&runtime, Role::Worker).await, AgentRunPhase::Done);

    let output = tool_output(&model.observed().await, "off");
    assert!(
        output.contains("disabled") && !output.contains(SECRET),
        "{output}"
    );
}

// Given: a read-only role and an approving reviewer / When: it requests an escalated write
// Then: role capabilities still refuse the tool, and the reviewer is never consulted
#[tokio::test]
async fn escalation_never_grants_a_tool_the_role_lacks() {
    let paths = Paths::new();
    let target = paths.repo.join("explorer.txt");
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "explorer-write",
            "write",
            json!({"path": target, "content": "x", "sandbox_access": "unsandboxed", "justification": "need it"}),
        )),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, _) = paths.runtime(model.clone(), EscalationApproval::Auto);

    assert_eq!(run(&runtime, Role::Explorer).await, AgentRunPhase::Done);

    let observed = model.observed().await;
    assert_eq!(observed.len(), 2, "no reviewer request was made");
    let output = tool_output(&observed, "explorer-write");
    assert!(!output.contains("file access escalation"), "{output}");
    assert!(!target.exists());
}

// Given: yolo mode and a scripted model that would fail the run if a reviewer were asked
// When: a Worker reads and greps outside the boundary with `sandbox_access: "unsandboxed"`
// Then: both succeed, only the agent's own requests reach the model, no approval is requested,
// and each decision is recorded as an unreviewed yolo approval
#[tokio::test]
async fn yolo_mode_allows_outside_reads_without_review_or_approval_request() {
    let paths = Paths::new();
    let secret = paths.outside.join("secret.txt");
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response("yolo-read", "read", escalated(&secret))),
        Ok(tool_response(
            "yolo-grep",
            "grep",
            json!({
                "pattern": "outside-secret",
                "path": paths.outside,
                "sandbox_access": "unsandboxed",
                "justification": "the user asked to search this directory",
            }),
        )),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, bus) = paths.runtime(model.clone(), EscalationApproval::Yolo);
    let mut events = bus.subscribe();

    assert_eq!(run(&runtime, Role::Worker).await, AgentRunPhase::Done);

    let observed = model.observed().await;
    assert_eq!(
        observed.len(),
        3,
        "only the read, grep and final agent turns reached the model; no reviewer request"
    );
    assert!(tool_output(&observed, "yolo-read").contains(SECRET));
    assert!(tool_output(&observed, "yolo-grep").contains(SECRET));

    // The run is over, so every event it emitted is already buffered on the bus.
    let mut verdicts = Vec::new();
    for event in events.drain_pending_snapshot() {
        match event.kind {
            EventKind::Tool(ToolEvent::ApprovalRequested { .. }) => {
                panic!("yolo must not request an approval")
            }
            EventKind::Diagnostic(diagnostic)
                if diagnostic.source == "sandbox" && diagnostic.code == "escalation_review" =>
            {
                verdicts.push((diagnostic.call_id, diagnostic.severity, diagnostic.detail));
            }
            _ => {}
        }
    }
    assert_eq!(
        verdicts,
        ["yolo-read", "yolo-grep"].map(|call| (
            Some(call.to_owned()),
            event_bus::DiagnosticSeverity::Info,
            event_bus::event::ESCALATION_VERDICT_YOLO.to_owned()
        ))
    );
}

const NOT_APPROVED: &str = "is read-only: the project";

// Given: a Worker in a project that is not approved / When: the project is approved, and then
// revoked, between its file writes / Then: each write follows the approval of that moment in
// the same run
#[tokio::test]
async fn approval_and_revocation_reach_a_running_worker() {
    let paths = Paths::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    let write = |id: &str, name: &str| {
        Ok(tool_response(
            id,
            "write",
            json!({"path": name, "content": "x"}),
        ))
    };
    let model = Arc::new(ScriptedModel::gated(
        [
            write("unapproved", "first.txt"),
            write("approved", "second.txt"),
            write("revoked", "third.txt"),
            Ok(text_response("done", FinishReason::Stop)),
        ],
        Arc::clone(&gate),
    ));
    let (runtime, _) = paths.runtime(model.clone(), EscalationApproval::Auto);
    runtime.set_project_trust(paths.repo.clone(), ProjectTrust::Unapproved);
    let run = runtime
        .delegate_chat(
            "thread-a",
            Role::Worker,
            "WORK".into(),
            RunConfig::default(),
        )
        .unwrap();

    for (request, declared) in [
        None,
        Some(ProjectTrust::Approved),
        Some(ProjectTrust::Unapproved),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        model.wait_for_request(request).await;
        if let Some(trust) = declared {
            runtime.set_project_trust(paths.repo.clone(), trust);
        }
        gate.notify_one();
    }

    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    let observed = model.observed().await;
    assert!(tool_output(&observed, "unapproved").contains(NOT_APPROVED));
    assert!(tool_output(&observed, "revoked").contains(NOT_APPROVED));
    assert!(!paths.repo.join("first.txt").exists());
    assert!(paths.repo.join("second.txt").exists());
    assert!(!paths.repo.join("third.txt").exists());
}

// Given: a project that is not approved / When: an Orchestrator delegates a Worker that
// writes / Then: the child is refused too, and its sandbox follows the same approval as its
// parent's
#[tokio::test]
async fn a_delegated_child_shares_the_project_approval() {
    let paths = Paths::new();
    let bus = Arc::new(EventBus::new(512));
    let model = Arc::new(ScriptedModel::new([]));
    model
        .add_keyed(
            "ORCH",
            [
                Ok(tool_response(
                    "delegate",
                    "delegate",
                    json!({"target": {"role": "worker"}, "prompt": "CHILD"}),
                )),
                Ok(text_response("parent done", FinishReason::Stop)),
            ],
        )
        .await;
    model
        .add_keyed(
            "CHILD",
            [
                Ok(tool_response(
                    "child-write",
                    "write",
                    json!({"path": "child.txt", "content": "x"}),
                )),
                Ok(text_response("child done", FinishReason::Stop)),
            ],
        )
        .await;
    let (factory, mounts) = support::recording_factory();
    let runtime = AgentRuntime::with_sandbox_factory(
        Arc::clone(&bus),
        Arc::new(ToolExecutor::with_standard_tools(
            Arc::clone(&bus),
            Arc::new(DirectSandbox::new_unchecked()),
        )),
        model.clone(),
        factory,
    )
    .with_sequential_run_ids()
    .with_sandbox_root(paths.repo.clone());
    runtime.set_thread_scratch(Arc::clone(&paths.scratch));
    runtime.set_project_trust(paths.repo.clone(), ProjectTrust::Unapproved);

    let parent =
        runtime.delegate_background(Role::Orchestrator, "ORCH".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    let child = runtime
        .list_agents()
        .into_iter()
        .map(|agent| agent.run_id)
        .find(|run| *run != parent)
        .expect("a child run");
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);

    let observed = model.observed().await;
    assert!(tool_output(&observed, "child-write").contains(NOT_APPROVED));
    assert!(!paths.repo.join("child.txt").exists());
    let flags: Vec<_> = mounts
        .lock()
        .unwrap()
        .iter()
        .map(|mounts| mounts.read_only_project.clone().expect("a project flag"))
        .collect();
    assert_eq!(flags.len(), 2);
    for (trust, read_only) in [
        (ProjectTrust::Approved, false),
        (ProjectTrust::Unapproved, true),
    ] {
        runtime.set_project_trust(paths.repo.clone(), trust);
        assert!(flags.iter().all(|flag| flag.get() == read_only));
    }
}
