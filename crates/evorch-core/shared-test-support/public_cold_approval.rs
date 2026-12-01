use super::{
    product_exec::{artifact::ProductArtifact, env::IsolatedEnv, launch::KEY_ENV, wire},
    public_clean_stop::{boot, observe_exit},
    public_restart_product::{connect, until_waiting},
};
use mock_openai::ScriptedResponse;
use rustix::process::Signal;
use workbench_client::{ClientError, Subscription, restart::session::RestartAdmin};
use workbench_protocol::{
    commands::{ApprovalDecision, Command, ComposerRole, DecideToolApproval},
    errors::ErrorCode,
    events::{SnapshotItem, UiEvent},
    handshake::LocalSurface,
    namespaces::{ApprovalsCommand, ApprovalsEvent, lifecycle::RestartPhase},
    views::{ApprovalState, ApprovalView},
};

async fn pending(events: &mut Subscription) -> ApprovalView {
    if let Some(approval) = events.started().initial_page.as_ref().and_then(|page| {
        page.items.iter().find_map(|item| match item {
            SnapshotItem::Approval(approval) if approval.state == ApprovalState::Pending => {
                Some(approval.clone())
            }
            _ => None,
        })
    }) {
        return approval;
    }
    while let Some(event) = events.next().await {
        if let UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) = event.event
            && approval.state == ApprovalState::Pending
        {
            return approval;
        }
    }
    panic!("connection ended before approval: {:?}", events.end());
}

fn decide(view: ApprovalView, decision: ApprovalDecision) -> Command {
    Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
        approval_id: view.id,
        core_epoch: view.core_epoch,
        approval_revision: view.revision,
        decision,
    }))
}

pub(super) fn drive(artifact: &ProductArtifact) {
    let env = IsolatedEnv::new();
    let marker = env.project_dir().join("must-not-execute");
    let arguments = serde_json::json!({
        "command": format!("touch '{}'", marker.display()),
        "sandbox_access": "unsandboxed",
        "justification": "Test whether a fresh operator decision is required"
    });
    let call = |request, id| {
        ScriptedResponse::tool_call(
            request,
            "mock-model",
            0,
            id,
            "shell",
            [arguments.to_string()],
        )
    };
    let provider = wire::MockProvider::scripted(vec![
        call("before-recovery", "approval-before"),
        call("after-recovery", "approval-after"),
        ScriptedResponse::text_stream("denied", "mock-model", ["No action taken"]),
    ]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let path = env.config_dir().join("config.toml");
    let mut config = std::fs::read_to_string(&path).unwrap();
    config.push_str("\n[sandbox]\nescalation_approval = \"user\"\n");
    std::fs::write(path, config).unwrap();
    super::public_restart_lanes::shell::trust(&env);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (old, ready) = boot(artifact, &env);
    let (previous, clients) = rt.block_on(async {
        let desktop = connect(
            &ready.socket,
            "desktop-before-review",
            LocalSurface::Desktop,
        )
        .await;
        let mut events = wire::subscribe_all(&desktop).await;
        let run = desktop
            .command(wire::send_chat_as(
                ComposerRole::Worker,
                "approval-chat",
                "first-request",
                "Request operator approval",
            ))
            .await
            .unwrap()
            .run_id
            .unwrap();
        let approval = pending(&mut events).await;
        assert_eq!(approval.run, run);
        assert!(!marker.exists());
        let cli = connect(&ready.socket, "cli-before-review", LocalSurface::Cli).await;
        let admin = RestartAdmin::new(&cli);
        assert!(old.process.signal(Signal::TERM));
        loop {
            match admin.status().await.unwrap().status.phase {
                RestartPhase::Running => tokio::task::yield_now().await,
                RestartPhase::ShuttingDown => break,
                phase => panic!("not an operator shutdown: {phase:?}"),
            }
        }
        assert!(old.process.signal(Signal::INT));
        (approval, (desktop, events, cli))
    });
    observe_exit(old);
    drop(clients);
    let (new, ready) = boot(artifact, &env);
    rt.block_on(async {
        let desktop = connect(&ready.socket, "desktop-after-review", LocalSurface::Desktop).await;
        let mut events = wire::subscribe_all(&desktop).await;
        let fresh = pending(&mut events).await;
        assert_ne!(fresh.id, previous.id);
        assert_ne!(fresh.core_epoch, previous.core_epoch);
        assert_eq!(fresh.run, previous.run);
        assert!(!marker.exists());
        let stale = desktop
            .command(decide(previous, ApprovalDecision::Approve))
            .await;
        assert!(
            matches!(&stale, Err(ClientError::Server(error)) if error.code == ErrorCode::Conflict),
            "{stale:?}"
        );
        desktop
            .command(decide(fresh.clone(), ApprovalDecision::Deny))
            .await
            .unwrap();
        until_waiting(&desktop, &mut events, fresh.run.as_str()).await;
    });
    assert!(!marker.exists());
    let requests = provider.chat_requests();
    assert_eq!(requests.len(), 3);
    let original_outputs = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool" && message["tool_call_id"] == "approval-before")
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(original_outputs, [tools::result::BEFORE_EFFECT]);
    assert!(new.process.signal(Signal::TERM));
    observe_exit(new);
}
