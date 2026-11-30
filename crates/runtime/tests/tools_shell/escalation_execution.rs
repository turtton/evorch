use std::{future::Future, sync::Arc};

use config::EscalationApproval::{self, Auto, Off, User, Yolo};
use event_bus::{EventBus, EventKind, ToolEvent};
use sandbox::{
    CommandSpec, DirectSandbox, Sandbox, SandboxBoundary, SandboxError, WrappedCommand,
    approval::{ApprovalOwner, ApprovalProvenance, ApprovalRegistry},
};
use serde_json::{Value, json};
use tools::{ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

use crate::support::{self, ScriptedModel, text_response};

const CASES: [(EscalationApproval, bool); 6] = [
    (Yolo, true),
    (Off, false),
    (User, true),
    (User, false),
    (Auto, true),
    (Auto, false),
];

struct NetworkFixture;

impl Sandbox for NetworkFixture {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        DirectSandbox::new_unchecked().wrap(spec)
    }
    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        Ok(Arc::new(Self))
    }
}

struct Fixture {
    bus: Arc<EventBus>,
    executor: Arc<ToolExecutor>,
    runtime: runtime::AgentRuntime,
    model: Arc<ScriptedModel>,
    context: ToolExecutionContext,
    _approval_owner: Arc<ApprovalOwner>,
    _project: tempfile::TempDir,
    outside: tempfile::TempDir,
}

impl Fixture {
    async fn new(approve: bool, review_count: usize) -> Self {
        let bus = Arc::new(EventBus::new(256));
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let executor = Arc::new(ToolExecutor::with_standard_tools_in(
            bus.clone(),
            Arc::new(NetworkFixture),
            Some(project.path().into()),
        ));
        executor.set_file_boundary(&SandboxBoundary::new(project.path().to_path_buf()));
        let verdict = json!({
            "approve":approve,"reason":"fixture verdict","risk_level":"low",
            "procedure_step":"none","authorization_basis":"ordinary_task","authorization_refs":[0],
            "scope_match":"full","authorization_level":"high",
        })
        .to_string();
        let model =
            Arc::new(ScriptedModel::new((0..review_count).map(|_| {
                Ok(text_response(&verdict, providers::FinishReason::Stop))
            })));
        let runtime = runtime::AgentRuntime::new(bus.clone(), executor.clone(), model.clone());
        executor.set_shell_escalation(runtime.shell_escalation_gate(), Arc::new(NetworkFixture));
        let run = support::review_host_run(&runtime);
        runtime.wait(run).await.unwrap();
        let approval_owner = Arc::new(ApprovalOwner::default());
        // The direct executor fixture owns approvals, not the stopped chat
        // that seeded its real user evidence.
        ApprovalRegistry::for_bus(&bus).bind_run(&run.to_string(), None, &approval_owner);
        let context = ToolExecutionContext {
            run_id: run.to_string(),
            ..Default::default()
        };
        Self {
            bus,
            executor,
            runtime,
            model,
            context,
            _approval_owner: approval_owner,
            _project: project,
            outside,
        }
    }

    async fn call(
        &self,
        tool: &str,
        id: &str,
        input: Value,
        human: Option<bool>,
        before_approval: impl FnOnce(),
    ) -> Result<ToolResult, ToolError> {
        let mut events = self.bus.subscribe();
        let call = self.execute(tool, id, input);
        tokio::pin!(call);
        if let Some(approve) = human {
            loop {
                tokio::select! {
                    res = &mut call => panic!("call completed before confirmation: {res:?}"),
                    event = events.recv() => {
                        if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, tool_name, .. }) = event.unwrap().kind {
                            assert_eq!(tool_name, tool);
                            before_approval();
                            ApprovalRegistry::for_bus(&self.bus).resolve_presented(&call_id, approve, ApprovalProvenance::CLI).unwrap();
                            break;
                        }
                    }
                }
            }
        }
        let result = call.await;
        assert!(
            !events.drain_pending_snapshot().iter().any(|event| matches!(
                event.kind,
                EventKind::Tool(ToolEvent::ApprovalRequested { .. })
            ))
        );
        result
    }

    fn execute(
        &self,
        tool: &str,
        id: &str,
        input: Value,
    ) -> impl Future<Output = Result<ToolResult, ToolError>> {
        self.executor.execute(&self.context, tool, id, input)
    }
}

#[tokio::test]
async fn each_review_mode_controls_shell_start_stdin_and_close() {
    for access in ["network", "unsandboxed"] {
        for (mode, approve) in CASES {
            let f = Fixture::new(approve, 3 * usize::from(mode == Auto)).await;
            let output = f.outside.path().join("stdin-output");
            let command = format!(
                "printf start >> '{}'; cat >> '{}'",
                output.display(),
                output.display()
            );
            let input = json!({
                "command":command, "sandbox_access":access, "justification":"exercise requested access", "yield_ms":0
            });
            f.runtime.set_sandbox_escalation(mode, false);
            let human = (mode == User).then_some(approve);
            let start = f
                .call("shell", "start", input.clone(), human, || {
                    assert!(!output.exists())
                })
                .await
                .unwrap();
            assert_eq!(start.is_error, !approve, "{access}/{mode:?}: {start:?}");
            let running = if approve {
                start
            } else {
                assert!(!output.exists(), "denied start executed");
                // Seed a real escalated job, then restore the tested mode.
                f.runtime.set_sandbox_escalation(Yolo, false);
                let running = f.call("shell", "seed", input, None, || {}).await.unwrap();
                assert!(!running.is_error);
                f.runtime.set_sandbox_escalation(mode, false);
                running
            };
            let detail = running.detail.unwrap();
            let id = detail["shell_job"]["job_id"].as_str().unwrap();
            let stdin = f
                .call(
                    "shell",
                    "stdin",
                    json!({"action":"stdin","job_id":id,"input":"from-tested-mode"}),
                    human,
                    || {},
                )
                .await
                .unwrap();
            assert_eq!(stdin.is_error, !approve, "{stdin:?}");
            let close = f
                .call(
                    "shell",
                    "close",
                    json!({"action":"stdin","job_id":id,"close_stdin":true}),
                    human,
                    || {},
                )
                .await
                .unwrap();
            assert_eq!(close.is_error, !approve, "{close:?}");
            if !approve {
                f.runtime.set_sandbox_escalation(Yolo, false);
                let cleanup = f
                    .call(
                        "shell",
                        "finish-input",
                        json!({
                            "action":"stdin","job_id":id,"input":"after-denial","close_stdin":true
                        }),
                        None,
                        || {},
                    )
                    .await
                    .unwrap();
                assert!(!cleanup.is_error, "refused close must not close stdin");
            }
            let poll = f
                .call(
                    "shell",
                    "poll",
                    json!({"action":"poll","job_id":id}),
                    None,
                    || {},
                )
                .await
                .unwrap();
            assert!(!poll.is_error, "{poll:?}");
            assert_eq!(
                std::fs::read_to_string(output).unwrap(),
                if approve {
                    "startfrom-tested-mode"
                } else {
                    "startafter-denial"
                }
            );
            let requests = f.model.observed().await;
            assert_eq!(requests.len(), 3 * usize::from(mode == Auto));
            if !requests.is_empty() {
                let wire = serde_json::to_string(&requests).unwrap();
                assert!(wire.contains(&command));
                assert!(wire.contains("from-tested-mode"));
                assert!(wire.contains("close_stdin=true"));
            }
        }
    }
}

#[tokio::test]
async fn each_review_mode_controls_outside_reads_searches_writes_and_edits() {
    for (mode, approve) in CASES {
        for tool in ["read", "grep", "write", "edit"] {
            // Isolate each call so the three-denial breaker cannot mask the fourth verdict.
            let f = Fixture::new(approve, usize::from(mode == Auto)).await;
            let dir = f.outside.path();
            let original = dir.join("original.txt");
            let new_path = dir.join("new.txt");
            std::fs::write(&original, "original-marker\n").unwrap();
            f.runtime.set_sandbox_escalation(mode, false);
            let mut input = match tool {
                "read" => json!({"path":original}),
                "grep" => json!({"path":dir,"pattern":"original-marker"}),
                "write" => json!({"path":new_path,"content":"one write"}),
                "edit" => {
                    json!({"path":original,"edits":[{"old_string":"original-marker","new_string":"edited-marker"}]})
                }
                _ => unreachable!(),
            };
            input["sandbox_access"] = json!("unsandboxed");
            input["justification"] = json!("the requested fixture file");
            let result = f
                .call(tool, tool, input, (mode == User).then_some(approve), || {
                    if tool == "write" {
                        assert!(!new_path.exists());
                    }
                    assert_eq!(
                        std::fs::read_to_string(&original).unwrap(),
                        "original-marker\n"
                    );
                })
                .await;
            let success = result.as_ref().is_ok_and(|result| !result.is_error);
            assert_eq!(success, approve, "{tool}/{mode:?}: {result:?}");
            if matches!(tool, "read" | "grep") {
                let shown = result.map_or_else(|error| error.to_string(), |result| result.content);
                assert_eq!(shown.contains("original-marker"), approve, "{shown}");
            }
            assert_eq!(new_path.exists(), tool == "write" && approve);
            if tool == "write" && approve {
                assert_eq!(std::fs::read_to_string(&new_path).unwrap(), "one write");
            }
            assert_eq!(
                std::fs::read_to_string(original).unwrap(),
                if tool == "edit" && approve {
                    "edited-marker\n"
                } else {
                    "original-marker\n"
                }
            );
            let requests = f.model.observed().await;
            assert_eq!(requests.len(), usize::from(mode == Auto));
            if let Some(request) = requests.first() {
                let [providers::ContentBlock::Text { text }] = request[1].content.as_slice() else {
                    panic!("expected one reviewer payload");
                };
                assert_eq!(serde_json::from_str::<Value>(text).unwrap()["tool"], tool);
            }
        }
    }
}
