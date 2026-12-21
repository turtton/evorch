mod support;

#[path = "../../sandbox/shared-test-support/platform.rs"]
mod platform;

use event_bus::EventBus;
use runtime::AgentRuntime;
use serde_json::json;
use std::{process::Command, sync::Arc};
use tools::{ToolExecutionContext, ToolExecutor};

fn child(name: &str) -> bool {
    if std::env::var_os("EVORCH_SANDBOX_CHILD").is_some() {
        return true;
    }
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", name, "--nocapture", "--include-ignored"])
        .env("EVORCH_SANDBOX_CHILD", "1")
        .output()
        .expect("child");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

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
    if child("approved_escalation_reads_host_tmp_marker_outside_the_sandbox") {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(scenario(true));
    }
}

// Given: hidden host marker / When: denied escalation / Then: host contents never return.
#[test]
#[ignore = "needs the platform sandbox backend; re-execs with EVORCH_SANDBOX_CHILD"]
fn denied_escalation_never_reaches_host() {
    if child("denied_escalation_never_reaches_host") {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(scenario(false));
    }
}
