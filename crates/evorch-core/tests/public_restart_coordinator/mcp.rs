use super::{fixture::*, result};
use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, ToolEvent};
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use std::{path::Path, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};
use tools::mcp::{
    approval::{ApprovalLedger, inspect_stdio},
    types::{ApprovalScope, ConfirmMcpApproval, McpApprovalStore},
};
use workbench_client::restart::view::holds_a_shell;
use workbench_host::admin::AdminFacade;
use workbench_protocol::namespaces::lifecycle::{LifecycleQuery, LifecycleReply, restart::*};

const TOOL: &str = "mcp__fixture__echo";
const CALL: &str = "held-mcp-call";
const SHELL_CALL: &str = "background-shell";
const PRIVATE_INPUT: &str = "private-tool-argument";
const OPERATION: &str = "natural-mcp-wait";

#[derive(Default)]
struct Model {
    checkpoint: model::Model,
    background_shell: bool,
}

#[async_trait::async_trait]
impl AgentModel for Model {
    fn selected_model(&self, role: Role, hint: Option<&str>) -> String {
        self.checkpoint.selected_model(role, hint)
    }
    fn requires_admission(&self) -> bool {
        false
    }
    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.checkpoint.checkpoint_provider_input(run)
    }
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        use providers::ContentBlock;
        let mut response = self
            .checkpoint
            .complete(invocation, role, messages, tools)
            .await?;
        let finished = |id: &str| {
            messages.iter().flat_map(|m| &m.content).any(
                |block| matches!(block, ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == id),
            )
        };
        let tool_request = if self.background_shell && !finished(SHELL_CALL) {
            Some(ContentBlock::ToolUse {
                id: SHELL_CALL.into(),
                name: "shell".into(),
                input: serde_json::json!({"command":"read value","yield_ms":0}),
            })
        } else if !finished(CALL) {
            assert!(tools.iter().any(|tool| tool.name == TOOL), "{tools:?}");
            Some(ContentBlock::ToolUse {
                id: CALL.into(),
                name: TOOL.into(),
                input: serde_json::json!({"marker": PRIVATE_INPUT}),
            })
        } else {
            None
        };
        if let Some(tool_request) = tool_request {
            response.message.content = vec![tool_request];
            response.finish_reason = providers::FinishReason::ToolUse;
        }
        Ok(response)
    }
}

fn install_mcp_peer(root: &Path) -> UnixListener {
    let control = root.join("mcp-control");
    let listener = UnixListener::bind(&control).unwrap();
    let executable =
        std::path::PathBuf::from(std::env::var("CARGO_BIN_EXE_core-mcp-test-peer").unwrap())
            .canonicalize()
            .unwrap();
    let dir = root.join(".agents/evorch");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mcp.toml"), format!(
        "version=1\n[servers.fixture]\ntype=\"stdio\"\ncommand={executable:?}\nargs=[{control:?}]\nroles=[\"worker\"]\n[servers.fixture.env]\nTOKEN=\"fixture-only\"\n"
    )).unwrap();
    let project = config::mcp::load_project(root).unwrap();
    let inspection = inspect_stdio(
        ApprovalScope {
            canonical_root: root.into(),
            server_id: "fixture".into(),
        },
        project.revision,
        project.servers["fixture"].definition.as_ref().unwrap(),
        &executable,
        root,
    )
    .unwrap();
    let ledger = ApprovalLedger::at_user_config_dir(root.into()).unwrap();
    let preview = ledger.preview(&inspection).unwrap();
    ledger
        .approve(
            &ConfirmMcpApproval {
                scope: preview.scope,
                preview_id: preview.id,
                expected_revision: preview.source_revision,
                expected_fingerprint: preview.fingerprint,
            },
            &inspection,
        )
        .unwrap();
    listener
}

async fn mcp_call(listener: &UnixListener) -> BufReader<UnixStream> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut peer = BufReader::new(stream);
    let mut line = String::new();
    for expected in ["started", "call"] {
        line.clear();
        assert_ne!(peer.read_line(&mut line).await.unwrap(), 0, "{expected}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap()["event"],
            expected
        );
    }
    peer
}

#[tokio::test]
async fn default_restart_reports_dispatched_mcp_during_wait_and_after_cancel() {
    check_wait_diagnostic(false).await;
}

#[tokio::test]
async fn default_restart_reports_both_background_shell_and_mcp_before_and_after_cancel() {
    check_wait_diagnostic(true).await;
}

async fn check_wait_diagnostic(background_shell: bool) {
    let model = Model {
        background_shell,
        ..Default::default()
    };
    let (f, listener) = Fixture::with_project(Arc::new(model), install_mcp_peer).await;
    let mut events = f.host.runtime.event_bus().subscribe();
    let run = f
        .host
        .runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "call MCP".into(),
            runtime::RunConfig {
                project_root: Some(f.root().into()),
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let run_id = run.to_string();
    let assert_not_ended = |event: &EventKind| {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id: id, to, .. }) =
            event
            && id == &run_id
            && matches!(
                to,
                AgentRunPhase::Waiting
                    | AgentRunPhase::Done
                    | AgentRunPhase::Error
                    | AgentRunPhase::Stopped
            )
        {
            panic!("run reached {to:?} before the fixture MCP call");
        }
    };
    let shell_job = if background_shell {
        Some(loop {
            let event = events.recv().await.unwrap();
            assert_not_ended(&event.kind);
            if let EventKind::Tool(ToolEvent::ToolCompleted {
                call_id,
                is_error,
                detail,
                ..
            }) = event.kind
                && call_id == SHELL_CALL
            {
                assert!(!is_error, "the fixture shell must have yielded a live job");
                let detail = detail.unwrap();
                assert_eq!(detail["shell_job"]["status"], "running");
                // The diagnostic uses the job's identity, not the handle used for polls.
                break id(detail["shell_job"]["job_uid"].as_str().unwrap());
            }
        })
    } else {
        None
    };
    let call = mcp_call(&listener);
    tokio::pin!(call);
    let mut peer = loop {
        tokio::select! {
            peer = &mut call => break peer,
            event = events.recv() => assert_not_ended(&event.unwrap().kind),
        }
    };
    f.recipes.0.lock().unwrap().insert(
        run,
        runtime::quiesce::RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: runtime::quiesce::ResumePolicy::CoreOwned,
            goal_id: None,
            team: None,
            lane: None,
            descriptor: None,
        },
    );
    let mut changes = f.host.runtime.subscribe_restart_state();
    let request = f.request(OPERATION).await;
    assert!(!request.binding.interrupt_on_timeout);
    result(&f, request).await.unwrap();
    let assert_tools = |diag: &RestartDiagnostic| {
        assert_eq!(diag.operation_id, Some(id(OPERATION)));
        assert_eq!(diag.stage, RestartStage::SafePoints);
        assert_eq!(diag.total, 1 + u64::from(background_shell));
        assert_eq!(diag.omitted, 0);
        assert_eq!(holds_a_shell(diag), background_shell);
        for cause in &diag.causes {
            assert_eq!(cause.run.as_ref().unwrap().as_str(), run_id);
        }
        let cause = diag
            .causes
            .iter()
            .find(|c| c.blocker == Some(RestartBlockerKind::UnfinishedToolBatch))
            .unwrap();
        let tool = cause.tool.as_ref().unwrap();
        assert_eq!(tool.name, Some(id(TOOL)));
        assert_eq!(tool.call_id, Some(id(CALL)));
        assert_eq!(tool.job_id, None);
        assert_eq!(
            tool.not_interruptible,
            Some(NotInterruptibleReason::TeardownUnconfirmed)
        );
        if let Some(job) = &shell_job {
            let shell = diag
                .causes
                .iter()
                .find(|c| c.blocker == Some(RestartBlockerKind::ShellRunning))
                .and_then(|cause| cause.tool.as_ref())
                .unwrap();
            assert_eq!(shell.name, Some(id("shell")));
            assert_eq!(shell.call_id, Some(id(SHELL_CALL)));
            assert_eq!(shell.job_id.as_ref(), Some(job));
            assert_eq!(
                shell.not_interruptible,
                Some(NotInterruptibleReason::ShellDescendantsUnconfirmed)
            );
        }
        assert!(!serde_json::to_string(diag).unwrap().contains(PRIVATE_INPUT));
    };
    let live = loop {
        let observed = f.status_for(OPERATION).await;
        let diagnostic = observed
            .diagnostic
            .expect("accepted restart must be observable");
        assert!(diagnostic.reason.is_none(), "{diagnostic:?}");
        if diagnostic.causes.iter().any(|cause| {
            cause
                .tool
                .as_ref()
                .and_then(|tool| tool.name.as_ref())
                .is_some_and(|name| name.as_str() == TOOL)
        }) {
            break diagnostic;
        }
        changes.changed().await.unwrap();
    };
    assert_tools(&live);
    if background_shell {
        let LifecycleReply::Restart(RestartReply::ShellBlockers(shells)) = f
            .leaf
            .query(
                &LifecycleQuery::Restart(RestartQuery::ShellBlockers),
                &f.connection.verified,
            )
            .await
            .unwrap()
        else {
            panic!("expected shell interrupt bindings");
        };
        assert_eq!(shells.blockers.len(), 1);
        assert_eq!(shells.blockers[0].run.as_str(), run_id);
        assert!(!shells.blockers[0].teardown_confirmed);
        assert!(!shells.blockers[0].observed);
        assert_eq!(
            shells.blockers[0].binding.restart_id.as_str(),
            live.restart_id.as_str()
        );
    }
    f.submit(f.cancel("cancel-mcp-wait"))
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let attempt = f.core.snapshot().id;
    if let Some(attempt) = attempt {
        assert!(f.core.wait_sealed(attempt).await.is_err());
    }
    let status = f.status_for(OPERATION).await;
    assert_eq!(status.status.phase, RestartPhase::Running);
    let saved = status.diagnostic.unwrap();
    assert_eq!(saved.restart_id, live.restart_id);
    assert_eq!(saved.reason, Some(RestartFailureReason::Cancelled));
    assert!(saved.admission_reopened);
    assert_tools(&saved);

    peer.get_mut().write_all(b"continue\n").await.unwrap();
    loop {
        if let EventKind::Tool(ToolEvent::ToolCompleted {
            call_id, is_error, ..
        }) = events.recv().await.unwrap().kind
            && call_id == CALL
        {
            assert!(!is_error, "the original MCP call should still complete");
            break;
        }
    }
    f.shutdown().await;
}
