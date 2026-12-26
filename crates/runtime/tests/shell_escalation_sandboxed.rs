mod support;

#[path = "../../sandbox/shared-test-support/platform.rs"]
mod platform;

use event_bus::EventBus;
use runtime::AgentRuntime;
use serde_json::json;
use std::sync::Arc;
use tools::{ToolExecutionContext, ToolExecutor};

async fn scenario(approved: bool) {
    let workspace =
        tempfile::tempdir_in(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
            .expect("workspace");
    let sandbox = platform::detect_at(&workspace.path().canonicalize().unwrap());
    let bus = Arc::new(EventBus::new(64));
    let executor = Arc::new(ToolExecutor::with_standard_tools(bus.clone(), sandbox));
    // The first response finishes the run that holds the user's request; the reviewer, which
    // decides from that stored request, gets the second.
    let model = Arc::new(support::ScriptedModel::new([
        Ok(support::text_response(
            "finished",
            providers::FinishReason::Stop,
        )),
        Ok(support::text_response(
            &json!({"approve":approved,"reason":"denied","risk_level":"low","scope_match":"full"})
                .to_string(),
            providers::FinishReason::Stop,
        )),
    ]));
    let runtime = AgentRuntime::new(bus, executor.clone(), model);
    runtime.set_sandbox_escalation(config::EscalationApproval::Auto, false);
    executor.set_shell_escalation(
        runtime.shell_escalation_gate(),
        sandbox::composition::unsandboxed(),
    );
    let marker = tempfile::NamedTempFile::new_in("/tmp").expect("host marker");
    std::fs::write(marker.path(), "host-escalation-marker").expect("marker");
    let run = runtime
        .delegate_chat(
            "sandboxed-escalation",
            runtime::Role::Worker,
            "Read the host marker in /tmp.".into(),
            Default::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(run).await, Ok(event_bus::AgentRunPhase::Done));
    let ctx = ToolExecutionContext {
        run_id: run.to_string(),
        ..Default::default()
    };
    let command = format!("cat '{}'", marker.path().display());
    let control = executor
        .execute(&ctx, "shell", "control", json!({"command":command}))
        .await
        .expect("control");
    assert!(control.is_error);
    assert!(!control.content.contains("host-escalation-marker"));
    let result = executor
        .execute(
            &ctx,
            "shell",
            "escalated",
            json!({"command":command,"sandbox_access":"unsandboxed","justification":"read host marker"}),
        )
        .await
        .expect("escalation");
    assert_eq!(!result.is_error, approved);
    if approved {
        assert_eq!(result.content, "exit_code: 0\nhost-escalation-marker");
    } else {
        assert!(result.content.starts_with("denied\n"), "{}", result.content);
    }
}

// Given: hidden host marker / When: approved escalation / Then: only escalated shell reads it.
#[test]
#[ignore = "needs the platform sandbox backend; re-execs with EVORCH_SANDBOX_CHILD"]
fn approved_escalation_reads_host_tmp_marker_outside_the_sandbox() {
    if platform::in_child(
        "approved_escalation_reads_host_tmp_marker_outside_the_sandbox",
        &[],
    ) {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(scenario(true));
    }
}

// Given: hidden host marker / When: denied escalation / Then: host contents never return.
#[test]
#[ignore = "needs the platform sandbox backend; re-execs with EVORCH_SANDBOX_CHILD"]
fn denied_escalation_never_reaches_host() {
    if platform::in_child("denied_escalation_never_reaches_host", &[]) {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(scenario(false));
    }
}

/// One isolated shell call of a run under `mode`, against a marker in the host's `/tmp` and a
/// loopback listener of the host. Returns whether the command read the marker and whether it
/// reached the listener.
async fn isolated_reach(mode: config::EscalationApproval) -> (bool, bool) {
    let workspace =
        tempfile::tempdir_in(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
            .expect("workspace");
    let sandbox = platform::detect_at(&workspace.path().canonicalize().unwrap());
    let bus = Arc::new(EventBus::new(64));
    let executor = Arc::new(ToolExecutor::with_standard_tools(bus.clone(), sandbox));
    // The script is empty: a review or any other model request would fail the call.
    let model = Arc::new(support::ScriptedModel::new([]));
    let runtime = AgentRuntime::new(bus, executor.clone(), model);
    runtime.set_sandbox_escalation(mode, false);
    executor.set_shell_escalation(
        runtime.shell_escalation_gate(),
        sandbox::composition::unsandboxed(),
    );
    let marker = tempfile::NamedTempFile::new_in("/tmp").expect("host marker");
    std::fs::write(marker.path(), "host-escalation-marker").expect("marker");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let command = format!(
        "cat '{}'; perl -MIO::Socket::INET -e 'IO::Socket::INET->new(PeerAddr => \"127.0.0.1\", PeerPort => {}, Proto => \"tcp\"); print \"tried\"'",
        marker.path().display(),
        listener.local_addr().expect("address").port(),
    );
    let ctx = ToolExecutionContext {
        run_id: "run".into(),
        ..Default::default()
    };
    let result = executor
        .execute(&ctx, "shell", "call", json!({"command":command}))
        .await
        .expect("shell");
    assert!(
        result.content.contains("tried"),
        "the client must try the listener: {}",
        result.content
    );
    // The command has exited, so a connection it made is already queued.
    let reached = match listener.accept() {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(error) => panic!("{error}"),
    };
    (result.content.contains("host-escalation-marker"), reached)
}

// Given: yolo / When: a command asks for no escalation
// Then: it reads the host's /tmp and reaches the host's loopback
#[test]
#[ignore = "needs the platform sandbox backend; re-execs with EVORCH_SANDBOX_CHILD"]
fn yolo_isolated_shell_reaches_host_tmp_marker_and_loopback() {
    if platform::in_child(
        "yolo_isolated_shell_reaches_host_tmp_marker_and_loopback",
        &[],
    ) {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                assert_eq!(
                    isolated_reach(config::EscalationApproval::Yolo).await,
                    (true, true)
                );
            });
    }
}

// Given: any other mode / When: the same command runs
// Then: the sandbox hides both
#[test]
#[ignore = "needs the platform sandbox backend; re-execs with EVORCH_SANDBOX_CHILD"]
fn non_yolo_isolated_shell_reaches_neither_marker_nor_host_loopback() {
    if platform::in_child(
        "non_yolo_isolated_shell_reaches_neither_marker_nor_host_loopback",
        &[],
    ) {
        use config::EscalationApproval::{Auto, Off, User};
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                for mode in [Auto, User, Off] {
                    assert_eq!(isolated_reach(mode).await, (false, false), "{mode:?}");
                }
            });
    }
}
