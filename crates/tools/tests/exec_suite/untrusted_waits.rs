//! A project whose approval changes while a call waits for one (untrusted mode).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use event_bus::{EventBus, EventKind, ToolEvent};
use sandbox::approval::{ApprovalProvenance, ApprovalRegistry};
use sandbox::{
    ApprovalGate, ApprovalMode, ApprovalPolicy, DirectSandbox, LiveFlag, PolicyDecision,
    SandboxBoundary,
};
use serde_json::json;
use tools::tools::shell_escalation::{EscalationDecision, ShellEscalationGate};
use tools::{ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

const RECHECK: &str = "The approved request was not run";
const RETRY_NOT_RUN: &str = "The retry was not run: the project is no longer approved";

struct Project {
    _root: tempfile::TempDir,
    _scratch: tempfile::TempDir,
    project: PathBuf,
    scratch: PathBuf,
    flag: LiveFlag,
    bus: Arc<EventBus>,
    executor: ToolExecutor,
}

/// An executor that asks before (`OnRequest`) or after a failed (`OnFailure`) `tool` call,
/// in a project whose approval `flag` holds (on: not approved).
fn project(mode: ApprovalMode, tool: &str, unapproved: bool) -> Project {
    let (root, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let project = root.path().canonicalize().unwrap();
    let scratch_path = scratch.path().canonicalize().unwrap();
    let flag = LiveFlag::new(unapproved);
    let bus = Arc::new(EventBus::new(256));
    let mut executor = ToolExecutor::with_standard_tools_in(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(project.clone()),
    );
    executor.set_file_boundary(
        &SandboxBoundary::new(project.clone())
            .without_tool_caches()
            .with_scratch(&scratch_path)
            .with_read_only_project(flag.clone()),
    );
    executor.set_policy(ApprovalPolicy::standard(mode).with_override(tool, PolicyDecision::Ask));
    // The responder always answers; the limit only bounds a broken test.
    executor.set_approval_gate(ApprovalGate::new(
        Arc::clone(&bus),
        Duration::from_secs(3600),
    ));
    Project {
        _root: root,
        _scratch: scratch,
        project,
        scratch: scratch_path,
        flag,
        bus,
        executor,
    }
}

impl Project {
    /// Runs the call, setting the flag to `unapproved` while it waits for its approval,
    /// which is then granted.
    async fn call_changing(
        &self,
        tool: &str,
        args: serde_json::Value,
        unapproved: bool,
    ) -> Result<ToolResult, ToolError> {
        let mut events = self.bus.subscribe();
        let bus = Arc::clone(&self.bus);
        let flag = self.flag.clone();
        let responder = tokio::spawn(async move {
            loop {
                if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) =
                    events.recv().await.expect("event").kind
                {
                    flag.set(unapproved);
                    ApprovalRegistry::for_bus(&bus)
                        .resolve_presented(&call_id, true, ApprovalProvenance::CLI)
                        .expect("resolve the live approval");
                    break;
                }
            }
        });
        let context = ToolExecutionContext {
            run_id: "run-1".into(),
            ..Default::default()
        };
        let result = self.executor.execute(&context, tool, "call", args).await;
        responder.await.expect("an approval was requested");
        result
    }
}

// Given: a write that waits for approval / When: the project is revoked before the approval
// Then: the scope chosen before the wait is not used; a project approved during the wait
// still runs
#[tokio::test]
async fn an_approval_granted_after_a_revocation_writes_nothing() {
    let fixture = project(ApprovalMode::OnRequest, "write", false);
    let path = fixture.project.join("new.txt");
    let result = fixture
        .call_changing("write", json!({"path": path, "content": "x"}), true)
        .await;
    match result {
        Err(ToolError::ExecutionDenied { reason, .. }) => {
            assert!(reason.starts_with(RECHECK), "{reason}");
        }
        other => panic!("expected a denial, got {other:?}"),
    }
    assert!(!path.exists());

    let fixture = project(ApprovalMode::OnRequest, "write", true);
    let path = fixture.scratch.join("new.txt");
    let result = fixture
        .call_changing("write", json!({"path": path, "content": "x"}), false)
        .await
        .expect("an approved project's write runs");
    assert!(!result.is_error, "{}", result.content);
    assert!(path.exists());
}

// Given: a patch that fails after writing its first file, asking to retry / When: the project
// is revoked before the retry is approved / Then: the first outcome is kept, and no retry runs
#[tokio::test]
async fn a_revoked_retry_keeps_the_first_patch_outcome() {
    let fixture = project(ApprovalMode::OnFailure, "apply_patch", false);
    let input = "*** Begin Patch\n*** Add File: x\n+written\n*** Add File: x/y.txt\n+blocked\n*** End Patch";
    let result = fixture
        .call_changing("apply_patch", json!({"input": input}), true)
        .await
        .expect("the first attempt's result");
    assert!(result.is_error);
    assert!(
        result
            .content
            .ends_with("\nApplied before the failure:\nA x\n"),
        "{}",
        result.content
    );
    assert_eq!(
        result.detail.as_ref().unwrap()["apply_patch"]["committed"],
        json!([{"raw": "x", "path": fixture.project.join("x").to_string_lossy(), "change": "added"}])
    );
    let delivered = result.delivery_content();
    assert!(delivered.contains(RETRY_NOT_RUN), "{delivered}");
    assert!(delivered.contains("Approve project"), "{delivered}");
    assert!(
        !delivered.contains("Nothing was run or changed"),
        "{delivered}"
    );
    assert!(result.retry_interruption().is_none());
}

/// A shell gate that answers every review the same way and counts them.
struct Gate {
    approve: bool,
    requests: AtomicUsize,
}

#[async_trait::async_trait]
impl ShellEscalationGate for Gate {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.approve {
            EscalationDecision::Approve
        } else {
            EscalationDecision::Deny {
                reason: "reviewer declined".into(),
            }
        }
    }
}

fn shell_gate(fixture: &Project, approve: bool) -> Arc<Gate> {
    let gate = Arc::new(Gate {
        approve,
        requests: AtomicUsize::new(0),
    });
    fixture
        .executor
        .set_shell_escalation(gate.clone(), Arc::new(DirectSandbox::new_unchecked()));
    gate
}

fn unsandboxed(command: &str) -> serde_json::Value {
    json!({"command": command, "sandbox_access": "unsandboxed", "justification": "needed"})
}

// Given: an unsandboxed command that waits for approval / When: the project is revoked
// before the approval / Then: it is refused before the escalation review
#[tokio::test]
async fn a_revoked_shell_start_is_refused_before_its_review() {
    let fixture = project(ApprovalMode::OnRequest, "shell", false);
    let gate = shell_gate(&fixture, true);
    let marker = fixture.scratch.join("ran");
    let result = fixture
        .call_changing(
            "shell",
            unsandboxed(&format!("touch '{}'", marker.display())),
            true,
        )
        .await
        .expect("a refusal result");
    assert!(
        result
            .content
            .starts_with("sandbox_access \"unsandboxed\" is not available"),
        "{}",
        result.content
    );
    assert!(!result.delivery_content().contains(RETRY_NOT_RUN));
    assert_eq!(gate.requests.load(Ordering::SeqCst), 0);
    assert!(!marker.exists());
}

// Given: an unsandboxed command whose review refused it, asking to retry / When: the project
// is revoked before the retry is approved / Then: the refusal is kept, with the reason the
// retry was not run
#[tokio::test]
async fn a_revoked_retry_keeps_the_first_shell_refusal() {
    let fixture = project(ApprovalMode::OnFailure, "shell", false);
    let gate = shell_gate(&fixture, false);
    let result = fixture
        .call_changing("shell", unsandboxed("true"), true)
        .await
        .expect("the first attempt's result");
    assert!(
        result.content.starts_with("reviewer declined"),
        "{}",
        result.content
    );
    assert!(result.delivery_content().contains(RETRY_NOT_RUN));
    assert_eq!(gate.requests.load(Ordering::SeqCst), 1);
}

// Given: an unsandboxed command that ran and failed, asking to retry / When: the project is
// revoked before the retry is approved / Then: its output and status are kept, and it does
// not run again
#[tokio::test]
async fn a_revoked_retry_keeps_the_first_shell_run() {
    let fixture = project(ApprovalMode::OnFailure, "shell", false);
    let gate = shell_gate(&fixture, true);
    let count = fixture.scratch.join("count");
    let command = format!("echo first >> '{}'; echo first; exit 3", count.display());
    let result = fixture
        .call_changing("shell", unsandboxed(&command), true)
        .await
        .expect("the first attempt's result");
    assert!(result.is_error);
    assert!(result.content.contains("first"), "{}", result.content);
    assert!(
        result.content.contains("exit_code: 3"),
        "{}",
        result.content
    );
    let delivered = result.delivery_content();
    assert!(delivered.contains(RETRY_NOT_RUN), "{delivered}");
    assert!(delivered.contains("Approve project"), "{delivered}");
    assert!(!delivered.contains("Nothing was run."), "{delivered}");
    assert_eq!(std::fs::read_to_string(count).unwrap(), "first\n");
    assert_eq!(gate.requests.load(Ordering::SeqCst), 1);
    assert!(result.retry_interruption().is_none());
}

// Given: a project that is not approved / When: an unsandboxed command is asked for, with no
// retry to refuse / Then: the refusal stands alone
#[tokio::test]
async fn a_first_refusal_carries_no_retry_notice() {
    // Asking first, and proceeding at once.
    for asks in [true, false] {
        let mut fixture = project(ApprovalMode::OnRequest, "shell", true);
        if !asks {
            fixture.executor.set_policy(ApprovalPolicy::allow_all());
        }
        let gate = shell_gate(&fixture, true);
        let context = ToolExecutionContext {
            run_id: "run-1".into(),
            ..Default::default()
        };
        let result = fixture
            .executor
            .execute(&context, "shell", "call", unsandboxed("true"))
            .await;
        match result {
            Err(ToolError::ExecutionDenied { reason, .. }) => {
                assert!(
                    reason.starts_with("sandbox_access \"unsandboxed\" is not available"),
                    "{reason}"
                );
                assert!(!reason.contains("first attempt"), "{reason}");
            }
            other => panic!("expected a denial, got {other:?}"),
        }
        assert_eq!(gate.requests.load(Ordering::SeqCst), 0);
    }
}
