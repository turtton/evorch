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
use workbench_protocol::namespaces::lifecycle::restart::*;

const TOOL: &str = "mcp__fixture__echo";
const CALL: &str = "held-mcp-call";
const PRIVATE_INPUT: &str = "private-tool-argument";
const OPERATION: &str = "natural-mcp-wait";

#[derive(Default)]
struct Model(model::Model);

#[async_trait::async_trait]
impl AgentModel for Model {
    fn selected_model(&self, role: Role, hint: Option<&str>) -> String {
        self.0.selected_model(role, hint)
    }
    fn requires_admission(&self) -> bool {
        false
    }
    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.0.checkpoint_provider_input(run)
    }
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        use providers::ContentBlock;
        let mut response = self.0.complete(invocation, role, messages, tools).await?;
        if !messages.iter().flat_map(|m| &m.content).any(
            |block| matches!(block, ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == CALL),
        ) {
            assert!(tools.iter().any(|tool| tool.name == TOOL), "{tools:?}");
            response.message.content = vec![ContentBlock::ToolUse {
                id: CALL.into(),
                name: TOOL.into(),
                input: serde_json::json!({"marker": PRIVATE_INPUT}),
            }];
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
    let (f, listener) = Fixture::with_project(Arc::new(Model::default()), install_mcp_peer).await;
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
    let call = mcp_call(&listener);
    tokio::pin!(call);
    let mut peer = loop {
        tokio::select! {
            peer = &mut call => break peer,
            event = events.recv() => match event.unwrap().kind {
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id: id, to, .. })
                    if id == run_id && matches!(to, AgentRunPhase::Waiting | AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped) =>
                    panic!("run reached {to:?} before the fixture MCP call"),
                _ => {}
            }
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
    let assert_tool = |diag: &RestartDiagnostic| {
        assert_eq!(diag.operation_id, Some(id(OPERATION)));
        assert_eq!(diag.stage, RestartStage::SafePoints);
        let cause = diag
            .causes
            .iter()
            .find(|c| c.run.as_ref().is_some_and(|r| r.as_str() == run_id))
            .unwrap();
        assert_eq!(cause.blocker, Some(RestartBlockerKind::UnfinishedToolBatch));
        let tool = cause.tool.as_ref().unwrap();
        assert_eq!(tool.name, Some(id(TOOL)));
        assert_eq!(tool.call_id, Some(id(CALL)));
        assert_eq!(tool.job_id, None);
        assert_eq!(
            tool.not_interruptible,
            Some(NotInterruptibleReason::TeardownUnconfirmed)
        );
        assert!(!serde_json::to_string(diag).unwrap().contains(PRIVATE_INPUT));
    };
    let live = loop {
        let observed = f.status_for(OPERATION).await;
        let diagnostic = observed
            .diagnostic
            .expect("accepted restart must be observable");
        assert!(diagnostic.reason.is_none(), "{diagnostic:?}");
        if diagnostic.causes.iter().any(|cause| cause.tool.is_some()) {
            break diagnostic;
        }
        changes.changed().await.unwrap();
    };
    assert_tool(&live);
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
    assert_tool(&saved);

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
