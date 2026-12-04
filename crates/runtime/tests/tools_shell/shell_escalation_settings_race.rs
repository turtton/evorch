use crate::support;

use config::EscalationApproval;
use event_bus::{DiagnosticSeverity, EventBus, EventKind, ToolEvent};
use providers::{ChatResponse, FinishReason, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RuntimeError};
use sandbox::{CommandSpec, DirectSandbox, Sandbox, SandboxError, WrappedCommand};
use std::sync::{Arc, Mutex};
use tokio::sync::Barrier;
use tools::{ToolExecutionContext, ToolExecutor};

struct PausedReviewer {
    entered: Barrier,
    release: Barrier,
}

#[async_trait::async_trait]
impl AgentModel for PausedReviewer {
    async fn complete(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.entered.wait().await;
        self.release.wait().await;
        Ok(support::text_response(
            r#"{"approve":true,"reason":"requested action","risk_level":"low","scope_match":"full"}"#,
            FinishReason::Stop,
        ))
    }

    fn selected_model(&self, _role: Role, _category: Option<&str>) -> String {
        "paused-reviewer".into()
    }
}

#[derive(Default)]
struct ProbeSandbox(Mutex<usize>);

impl Sandbox for ProbeSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        *self.0.lock().expect("probe") += 1;
        DirectSandbox::new_unchecked().wrap(spec)
    }
}

async fn review_with_settings(next: (EscalationApproval, bool), round_trip: bool) {
    let changed = round_trip || next != (EscalationApproval::Auto, false);
    review_with(
        None,
        |_| {},
        move |runtime| {
            runtime.set_sandbox_escalation(next.0, next.1);
            if round_trip {
                runtime.set_sandbox_escalation(EscalationApproval::Auto, false);
            }
        },
        changed,
    )
    .await;
}

/// The review of one `shell` call made for `thread` (none: the run has no thread) under a global
/// Auto, with `setup` applied before it starts and `during` applied while the reviewer is
/// suspended. `denied` says whether the approval may no longer be used.
async fn review_with(
    thread: Option<&str>,
    setup: impl FnOnce(&AgentRuntime),
    during: impl FnOnce(&AgentRuntime),
    denied: bool,
) {
    // Given: a shell executor whose approving reviewer pauses after taking the settings snapshot.
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    let host = Arc::new(ProbeSandbox::default());
    let executor = Arc::new(ToolExecutor::with_standard_tools(bus.clone(), host.clone()));
    let model = Arc::new(PausedReviewer {
        entered: Barrier::new(2),
        release: Barrier::new(2),
    });
    let runtime = AgentRuntime::new(bus, executor.clone(), model.clone());
    executor.set_shell_escalation(runtime.shell_escalation_gate(), host.clone());
    setup(&runtime);
    let run = support::review_host_run(&runtime);
    runtime.wait(run).await.unwrap();
    let ctx = ToolExecutionContext {
        run_id: run.to_string(),
        thread_id: thread.map(str::to_owned),
        call_id: None,
        ..Default::default()
    };
    // When: settings are applied while review is suspended, then approval is released.
    let execution = executor.execute(
        &ctx,
        "shell",
        "call",
        serde_json::json!({
            "command":"printf approved", "sandbox_access":"unsandboxed", "justification":"inspect"
        }),
    );
    let update = async {
        model.entered.wait().await;
        during(&runtime);
        model.release.wait().await;
    };
    let (result, ()) = async { tokio::join!(execution, update) }.await;
    let result = result.expect("execute");
    // Then: only an unchanged snapshot may reach unsandboxed execution.
    let changed = denied;
    assert_eq!(result.is_error, changed);
    assert_eq!(*host.0.lock().expect("probe"), usize::from(!changed));
    let diagnostic = async {
        loop {
            if let EventKind::Diagnostic(event) = events.recv().await.expect("event").kind
                && event.code == "escalation_review"
            {
                break event;
            }
        }
    }
    .await;
    assert_eq!(
        diagnostic.severity,
        if changed {
            DiagnosticSeverity::Warning
        } else {
            DiagnosticSeverity::Info
        }
    );
    if changed {
        assert!(diagnostic.detail.contains("settings changed during review"));
    }
}

#[tokio::test]
async fn escalation_approved_but_settings_flipped_to_off_during_review_is_denied() {
    review_with_settings((EscalationApproval::Off, false), false).await;
}

#[tokio::test]
async fn escalation_approved_with_mode_changed_during_review_is_denied() {
    review_with_settings((EscalationApproval::User, false), false).await;
}

#[tokio::test]
async fn escalation_approve_with_unchanged_settings_still_approves() {
    review_with_settings((EscalationApproval::Auto, false), false).await;
}

#[tokio::test]
async fn escalation_approved_with_fallback_changed_during_review_is_denied() {
    review_with_settings((EscalationApproval::Auto, true), false).await;
}

#[tokio::test]
async fn escalation_approval_does_not_revive_after_round_trip() {
    review_with_settings((EscalationApproval::User, false), true).await;
}

#[tokio::test]
async fn escalation_is_denied_when_settings_change_during_human_approval() {
    // Given: User approval or Auto denial followed by human fallback.
    for mode in [EscalationApproval::User, EscalationApproval::Auto] {
        let bus = Arc::new(EventBus::new(32));
        let mut events = bus.subscribe();
        let executor = Arc::new(ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(DirectSandbox::new_unchecked()),
        ));
        let model = Arc::new(support::ScriptedModel::new([Ok(support::text_response(
            r#"{"approve":false}"#,
            FinishReason::Stop,
        ))]));
        let runtime = AgentRuntime::new(bus.clone(), executor, model);
        runtime.set_sandbox_escalation(mode, true);
        let gate = runtime.shell_escalation_gate();
        let ctx = ToolExecutionContext {
            run_id: "human".into(),
            thread_id: None,
            call_id: Some("call".into()),
            ..Default::default()
        };
        // When: the operator disables escalation before resolving the human approval.
        let update = async {
            loop {
                if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) =
                    events.recv().await.expect("event").kind
                {
                    runtime.set_sandbox_escalation(EscalationApproval::Off, false);
                    sandbox::approval::ApprovalRegistry::for_bus(&bus)
                        .resolve_presented(
                            &(call_id),
                            true,
                            sandbox::approval::ApprovalProvenance::CLI,
                        )
                        .expect("resolve live approval");
                    break;
                }
            }
        };
        use tools::tools::shell_escalation::{EscalationDecision, ShellEscalationGate};
        let (decision, ()) =
            async { tokio::join!(gate.decide(&ctx, "pwd", "inspect"), update) }.await;
        // Then: stale human approval is denied as well.
        assert!(matches!(decision, EscalationDecision::Deny { .. }));
    }
}

const AUTO: (EscalationApproval, bool) = (EscalationApproval::Auto, false);
const OFF: (EscalationApproval, bool) = (EscalationApproval::Off, false);

// Given: a call of thread t1 whose approval is in review under Auto
// When: the same thread's own setting changes, or changes and changes back
// Then: the approval is void, even though the pair is the same again
#[tokio::test]
async fn a_change_of_the_threads_own_setting_voids_the_approval_even_when_it_comes_back() {
    review_with(
        Some("t1"),
        |runtime| runtime.set_thread_sandbox_review("t1", Some(AUTO)),
        |runtime| runtime.set_thread_sandbox_review("t1", Some(OFF)),
        true,
    )
    .await;
    review_with(
        Some("t1"),
        |runtime| runtime.set_thread_sandbox_review("t1", Some(AUTO)),
        |runtime| {
            runtime.set_thread_sandbox_review("t1", Some(OFF));
            runtime.set_thread_sandbox_review("t1", Some(AUTO));
        },
        true,
    )
    .await;
}

// Given: a thread that follows the global setting / When: the global setting changes
// Then: the approval is void, because that thread's effective pair changed
#[tokio::test]
async fn a_global_change_voids_the_approval_of_a_thread_that_follows_it() {
    review_with(
        Some("t1"),
        |_| {},
        |runtime| runtime.set_sandbox_escalation(OFF.0, OFF.1),
        true,
    )
    .await;
}

// Given: a thread with its own setting / When: another thread changes, or the global setting
// changes under the pin / Then: the approval stands
#[tokio::test]
async fn another_threads_edit_and_a_global_change_under_a_pin_do_not_void_the_approval() {
    review_with(
        Some("t1"),
        |runtime| runtime.set_thread_sandbox_review("t1", Some(AUTO)),
        |runtime| {
            runtime.set_thread_sandbox_review("t2", Some(OFF));
            runtime.set_thread_sandbox_review("t2", None);
        },
        false,
    )
    .await;
    review_with(
        Some("t1"),
        |runtime| runtime.set_thread_sandbox_review("t1", Some(AUTO)),
        |runtime| {
            runtime.set_sandbox_escalation(OFF.0, OFF.1);
            runtime.set_sandbox_escalation(EscalationApproval::User, true);
        },
        false,
    )
    .await;
}

// Given: a thread that follows an Auto global setting
// When: it is pinned to the same pair, or a pin of that pair is reset / Then: the approval stands
#[tokio::test]
async fn pinning_or_resetting_to_the_same_pair_does_not_void_the_approval() {
    review_with(
        Some("t1"),
        |_| {},
        |runtime| runtime.set_thread_sandbox_review("t1", Some(AUTO)),
        false,
    )
    .await;
    review_with(
        Some("t1"),
        |runtime| runtime.set_thread_sandbox_review("t1", Some(AUTO)),
        |runtime| runtime.set_thread_sandbox_review("t1", None),
        false,
    )
    .await;
}

// Given: a global Yolo and a thread pinned to Off / When: the thread's shell asks to leave the
// sandbox / Then: it is refused and nothing runs; once the thread's own setting allows it, it runs
#[tokio::test]
async fn a_threads_own_setting_judges_its_calls_whatever_the_global_setting_says() {
    for (pin, runs) in [
        (Some(OFF), false),
        (Some((EscalationApproval::Yolo, false)), true),
    ] {
        let bus = Arc::new(EventBus::new(32));
        let host = Arc::new(ProbeSandbox::default());
        let executor = Arc::new(ToolExecutor::with_standard_tools(bus.clone(), host.clone()));
        let model = Arc::new(support::ScriptedModel::new([]));
        let runtime = AgentRuntime::new(bus, executor.clone(), model);
        executor.set_shell_escalation(runtime.shell_escalation_gate(), host.clone());
        runtime.set_sandbox_escalation(EscalationApproval::Yolo, false);
        runtime.set_thread_sandbox_review("t1", pin);
        let ctx = ToolExecutionContext {
            run_id: "run".into(),
            thread_id: Some("t1".into()),
            call_id: None,
            ..Default::default()
        };
        let result = executor
            .execute(
                &ctx,
                "shell",
                "call",
                serde_json::json!({
                    "command":"printf ok", "sandbox_access":"unsandboxed", "justification":"inspect"
                }),
            )
            .await
            .expect("execute");
        assert_eq!(!result.is_error, runs);
        assert_eq!(*host.0.lock().expect("probe"), usize::from(runs));
    }
}
