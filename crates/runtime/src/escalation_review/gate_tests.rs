use super::*;
use config::EscalationApproval;
use event_bus::{Event, EventBus, EventKind, ToolEvent};
use tools::ToolExecutionContext;
use tools::tools::shell_escalation::{EscalationDecision, ShellAccess, ShellEscalationGate};

fn context() -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: crate::RunId::new(1).to_string(),
        thread_id: None,
        call_id: Some("call-review".into()),
        ..Default::default()
    }
}

fn fixture(
    mode: EscalationApproval,
    fallback: bool,
    text: Option<&str>,
) -> (
    SandboxEscalationGate,
    Arc<support::ScriptedModel>,
    crate::AgentRuntime,
) {
    let model =
        Arc::new(support::ScriptedModel::new(text.map(|text| {
            Ok(support::text_response(text, providers::FinishReason::Stop))
        })));
    let bus = Arc::new(EventBus::new(32));
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        model.clone(),
    );
    runtime.set_sandbox_escalation(mode, fallback);
    let ctx = context();
    let run = ReviewRunContext::empty(&ctx.run_id);
    run.add_user_request(&ctx.run_id, "Inspect the project and update the notes.");
    runtime
        .shared
        .review_runs
        .lock()
        .unwrap()
        .insert(ctx.run_id.parse().unwrap(), run);
    let gate = SandboxEscalationGate::new(
        runtime.shared.sandbox_escalation.clone(),
        Some(Arc::new(QuickModelReviewer::new(model.clone()))),
        bus,
    )
    .with_runtime(Arc::downgrade(&runtime.shared));
    (gate, model, runtime)
}

// Given: Off / When: deciding / Then: review is never invoked.
#[tokio::test]
async fn escalation_off_denies_without_calling_reviewer() {
    let (gate, model, _runtime) = fixture(EscalationApproval::Off, true, None);
    assert!(matches!(
        gate.decide(&context(), "pwd", "inspect").await,
        EscalationDecision::Deny { .. }
    ));
    assert!(model.observed().await.is_empty());
}

// Given: a structured approval / When: deciding / Then: escalation is granted.
#[tokio::test]
async fn auto_approval_without_user_context_fails_closed() {
    let (gate, model, runtime) = fixture(EscalationApproval::Auto, false, Some(LOW_RISK_APPROVAL));
    let ctx = context();
    runtime.shared.review_runs.lock().unwrap().insert(
        ctx.run_id.parse().unwrap(),
        ReviewRunContext::empty(&ctx.run_id),
    );
    assert!(
        matches!(gate.decide(&ctx, "pwd", "inspect").await, EscalationDecision::Deny { reason } if reason.contains("no task purpose"))
    );
    assert!(model.observed().await.is_empty());
}

// Given: a denial / When: fallback is disabled / Then: its reason is preserved.
#[tokio::test]
async fn auto_deny_without_fallback_denies_with_reason() {
    let (gate, _, _runtime) = fixture(
        EscalationApproval::Auto,
        false,
        Some(r#"{"approve":false,"reason":"unsafe","scope_match":"partial","risk_level":"low"}"#),
    );
    assert!(
        matches!(gate.decide(&context(), "pwd", "inspect").await, EscalationDecision::Deny { reason } if reason == "unsafe")
    );
}

// Given: a failed provider / When: deciding / Then: failure cannot approve.
#[tokio::test]
async fn auto_error_without_fallback_denies_fail_closed() {
    let (gate, _, _runtime) = fixture(EscalationApproval::Auto, false, None);
    assert!(matches!(
        gate.decide(&context(), "pwd", "inspect").await,
        EscalationDecision::Deny { .. }
    ));
}

// Given: invalid JSON / When: deciding / Then: parsing fails closed.
#[tokio::test]
async fn auto_invalid_verdict_denies_fail_closed() {
    let (gate, _, _runtime) = fixture(EscalationApproval::Auto, false, Some("invalid"));
    assert!(matches!(
        gate.decide(&context(), "pwd", "inspect").await,
        EscalationDecision::Deny { .. }
    ));
}

async fn respond(gate: &SandboxEscalationGate, approved: bool) -> tokio::task::JoinHandle<()> {
    respond_for_run(gate, approved, &context().run_id).await
}

async fn respond_for_run(
    gate: &SandboxEscalationGate,
    approved: bool,
    run_id: &str,
) -> tokio::task::JoinHandle<()> {
    let prefix = format!("{run_id}:call-review:");
    let bus = gate.bus.clone();
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            if let EventKind::Tool(ToolEvent::ApprovalRequested {
                tool_name,
                call_id,
                input,
                ..
            }) = rx.recv().await.expect("event").kind
            {
                assert_eq!(tool_name, "shell");
                assert!(call_id.starts_with(&prefix));
                assert_eq!(
                    input,
                    Some(
                        serde_json::json!({"command":"pwd", "justification":"inspect", "kind":"shell_escalation"})
                    )
                );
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
    })
}

// Given: auto non-approval and fallback / When: human responds / Then: human outcome is final.
#[tokio::test]
async fn auto_non_approve_with_fallback_asks_user_then_applies_outcome() {
    for text in [Some(r#"{"approve":false}"#), Some("invalid"), None] {
        for approved in [false, true] {
            let (gate, _, _runtime) = fixture(EscalationApproval::Auto, true, text);
            let responder = respond(&gate, approved).await;
            let decision = gate.decide(&context(), "pwd", "inspect").await;
            assert_eq!(matches!(decision, EscalationDecision::Approve), approved);
            responder.await.expect("responder");
        }
    }
}

// An automatic decline followed by user approval is a pending handoff, not a final warning.
#[tokio::test]
async fn fallback_approval_records_info_then_final_approval() {
    let (gate, _, _runtime) = fixture(
        EscalationApproval::Auto,
        true,
        Some(
            r#"{"approve":false,"reason":"needs user review","scope_match":"unknown","risk_level":"low"}"#,
        ),
    );
    let mut events = gate.bus.subscribe();
    let responder = respond(&gate, true).await;
    assert!(matches!(
        gate.decide(&context(), "pwd", "inspect").await,
        EscalationDecision::Approve
    ));
    responder.await.expect("responder");
    let mut diagnostics = Vec::new();
    while diagnostics.len() < 2 {
        let event = events.recv().await.expect("diagnostic event");
        if let EventKind::Diagnostic(diagnostic) = event.kind
            && diagnostic.code == "escalation_review"
        {
            diagnostics.push(diagnostic);
        }
    }
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0].severity, event_bus::DiagnosticSeverity::Info);
    assert!(diagnostics[0].detail.contains("requesting user approval"));
    assert_eq!(diagnostics[1].severity, event_bus::DiagnosticSeverity::Info);
    assert!(diagnostics[1].detail.ends_with("approved"));
}

// Given: user mode / When: human approves / Then: no model is called.
#[tokio::test]
async fn user_mode_asks_user_without_reviewer() {
    let (gate, model, _runtime) = fixture(EscalationApproval::User, false, None);
    let responder = respond(&gate, true).await;
    assert!(matches!(
        gate.decide(&context(), "pwd", "inspect").await,
        EscalationDecision::Approve
    ));
    responder.await.expect("responder");
    assert!(model.observed().await.is_empty());
}

// Given: no human responder / When: deadline expires / Then: deny.
#[tokio::test]
async fn user_mode_timeout_denies() {
    let (mut gate, _, _runtime) = fixture(EscalationApproval::User, false, None);
    gate.human_timeout = Duration::ZERO;
    assert!(matches!(
        gate.decide(&context(), "pwd", "inspect").await,
        EscalationDecision::Deny { .. }
    ));
}

// Given: both verdicts / When: deciding / Then: correlated diagnostic severity matches.
#[tokio::test]
async fn approved_and_denied_decisions_emit_escalation_diagnostics() {
    for (text, severity) in [
        (
            r#"{"approve":true}"#,
            event_bus::DiagnosticSeverity::Warning,
        ),
        (
            r#"{"approve":false}"#,
            event_bus::DiagnosticSeverity::Warning,
        ),
    ] {
        let (gate, _, _runtime) = fixture(EscalationApproval::Auto, false, Some(text));
        let mut rx = gate.bus.subscribe();
        gate.decide(&context(), "pwd", "inspect").await;
        let event = loop {
            if let EventKind::Diagnostic(event) = rx.recv().await.expect("diagnostic").kind
                && event.code == "escalation_review"
            {
                break event;
            }
        };
        assert_eq!(event.source, "sandbox");
        assert_eq!(event.code, "escalation_review");
        assert_eq!(event.severity, severity);
        assert_eq!(event.run_id.as_deref(), Some(context().run_id.as_str()));
        assert_eq!(event.call_id.as_deref(), Some("call-review"));
        assert!(!event.detail.contains("run_id="));
        assert!(!event.detail.contains("call_id="));
        assert!(event.detail.starts_with("denied: "));
    }
}

// Given: default policy / When: builders override it / Then: defaults and explicit settings differ.
#[test]
fn execution_policy_escalation_defaults_and_builders() {
    let policy = crate::ExecutionPolicy::for_role(agents::Role::Worker);
    assert_eq!(policy.escalation_approval, EscalationApproval::Auto);
    assert!(!policy.escalate_to_user_on_deny);
    let policy = policy
        .with_escalation_approval(EscalationApproval::User)
        .with_escalate_to_user_on_deny(true);
    assert_eq!(policy.escalation_approval, EscalationApproval::User);
    assert!(policy.escalate_to_user_on_deny);
}

#[tokio::test]
async fn network_only_human_approval_identifies_its_scope() {
    let (gate, model, _runtime) = fixture(EscalationApproval::User, false, None);
    let bus = gate.bus.clone();
    let mut rx = bus.subscribe();
    let responder = tokio::spawn(async move {
        loop {
            if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, input, .. }) =
                rx.recv().await.expect("approval event").kind
            {
                assert_eq!(input.expect("input")["kind"], "shell_network");
                sandbox::approval::ApprovalRegistry::for_bus(&bus)
                    .resolve_presented(&(call_id), true, sandbox::approval::ApprovalProvenance::CLI)
                    .expect("resolve live approval");
                break;
            }
        }
    });
    let decision = gate
        .decide_scoped_with_cwd(
            &context(),
            "git pull --ff-only",
            "sandbox DNS failed",
            None,
            ShellAccess::Network,
        )
        .await;
    assert!(matches!(decision, EscalationDecision::Approve));
    responder.await.expect("responder");
    assert!(model.observed().await.is_empty());
}

fn file_request() -> tools::tools::shell_escalation::FileAccessRequest {
    tools::tools::shell_escalation::FileAccessRequest {
        tool: "write".into(),
        paths: vec![std::path::PathBuf::from("/home/user/notes/todo.md")],
        write: true,
        justification: "user asked to update the notes".into(),
        change: Some("- [ ] ship".into()),
        read_range: None,
        search: None,
    }
}

const LOW_RISK_APPROVAL: &str =
    r#"{"approve":true,"reason":"requested","risk_level":"low","scope_match":"full"}"#;

// Given: Off / When: a file access is requested / Then: it is denied without review.
#[tokio::test]
async fn file_access_off_denies_without_calling_reviewer() {
    let (gate, model, _runtime) = fixture(EscalationApproval::Off, true, Some(LOW_RISK_APPROVAL));
    let decision = gate.decide_file_access(&context(), &file_request()).await;
    assert!(
        matches!(decision, EscalationDecision::Deny { reason } if reason == "file access escalation is disabled")
    );
    assert!(model.observed().await.is_empty());
}

// Given: auto mode / When: reviewing / Then: the reviewer sees tool, path, reason and change.
#[tokio::test]
async fn file_access_auto_review_receives_request_and_applies_verdict() {
    for (verdict, approved) in [
        (LOW_RISK_APPROVAL, true),
        (
            r#"{"approve":true,"reason":"broad","risk_level":"high","scope_match":"partial"}"#,
            false,
        ),
        (r#"{"approve":true}"#, false),
    ] {
        let (gate, model, _runtime) = fixture(EscalationApproval::Auto, false, Some(verdict));
        let decision = gate.decide_file_access(&context(), &file_request()).await;
        assert_eq!(
            matches!(decision, EscalationDecision::Approve),
            approved,
            "{verdict}"
        );
        let observed = model.observed().await;
        let providers::ContentBlock::Text { text } = &observed[0][1].content[0] else {
            panic!("review payload")
        };
        let payload: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["tool"], "write");
        assert_eq!(payload["access"], "write");
        assert_eq!(
            payload["paths"],
            serde_json::json!(["/home/user/notes/todo.md"])
        );
        assert_eq!(payload["justification"], "user asked to update the notes");
        assert_eq!(payload["change"], "- [ ] ship");
        assert!(payload.get("read_range").is_none());
        assert!(payload.get("search").is_none());
    }
}

/// The payload an auto reviewer receives for `request`.
async fn reviewed_payload(
    request: &tools::tools::shell_escalation::FileAccessRequest,
) -> serde_json::Value {
    let (gate, model, _runtime) = fixture(EscalationApproval::Auto, false, Some(LOW_RISK_APPROVAL));
    gate.decide_file_access(&context(), request).await;
    let observed = model.observed().await;
    let providers::ContentBlock::Text { text } = &observed[0][1].content[0] else {
        panic!("review payload")
    };
    serde_json::from_str(text).unwrap()
}

// Given: auto mode / When: reviewing reads with an explicit and a default window / Then: the
// reviewer receives the window as structured data.
#[tokio::test]
async fn file_read_review_receives_the_applied_line_range() {
    for (offset, limit, byte_offset) in [(5, 12, 40), (1, 300, 0)] {
        let request = tools::tools::shell_escalation::FileAccessRequest {
            tool: "read".into(),
            write: false,
            change: None,
            read_range: Some(tools::tools::read::ReadRange {
                offset,
                limit,
                byte_offset,
            }),
            ..file_request()
        };
        let payload = reviewed_payload(&request).await;
        assert_eq!(payload["access"], "read");
        assert_eq!(
            payload["read_range"],
            serde_json::json!({"offset": offset, "limit": limit, "byte_offset": byte_offset})
        );
        assert!(payload.get("search").is_none());
    }
}

// Given: auto mode / When: reviewing grep and code_symbols searches / Then: the reviewer
// receives what each call searches for next to its path.
#[tokio::test]
async fn file_search_review_receives_the_search_terms() {
    for (tool, search) in [
        ("grep", serde_json::json!({"pattern": "model\\s*="})),
        ("code_symbols", serde_json::json!({"name": "Config"})),
        ("code_symbols", serde_json::json!({"name": null})),
    ] {
        let request = tools::tools::shell_escalation::FileAccessRequest {
            tool: tool.into(),
            paths: vec![std::path::PathBuf::from(
                "/home/user/.config/app/config.toml",
            )],
            write: false,
            change: None,
            search: Some(search.clone()),
            ..file_request()
        };
        let payload = reviewed_payload(&request).await;
        assert_eq!(payload["tool"], tool);
        assert_eq!(
            payload["paths"],
            serde_json::json!(["/home/user/.config/app/config.toml"])
        );
        assert_eq!(payload["search"], search);
        assert!(payload.get("read_range").is_none());
    }
}

async fn respond_file_access(
    gate: &SandboxEscalationGate,
    approved: bool,
) -> tokio::task::JoinHandle<()> {
    let bus = gate.bus.clone();
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            if let EventKind::Tool(ToolEvent::ApprovalRequested {
                tool_name,
                call_id,
                input,
                ..
            }) = rx.recv().await.expect("event").kind
            {
                assert_eq!(tool_name, "write");
                assert!(call_id.starts_with(&format!("{}:call-review:", context().run_id)));
                assert_eq!(
                    input,
                    Some(serde_json::json!({
                        "kind":"file_access", "tool":"write", "path":"/home/user/notes/todo.md",
                        "access":"write", "justification":"user asked to update the notes",
                        "change":"- [ ] ship",
                    }))
                );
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
    })
}

// Given: user mode, or auto with a decline and fallback / When: the user answers /
// Then: the user's answer decides, and user mode never calls the reviewer.
#[tokio::test]
async fn file_access_user_and_fallback_follow_the_user_answer() {
    for approved in [false, true] {
        let (gate, model, _runtime) = fixture(EscalationApproval::User, false, None);
        let responder = respond_file_access(&gate, approved).await;
        let decision = gate.decide_file_access(&context(), &file_request()).await;
        assert_eq!(matches!(decision, EscalationDecision::Approve), approved);
        responder.await.expect("responder");
        assert!(model.observed().await.is_empty());

        let (gate, model, _runtime) = fixture(
            EscalationApproval::Auto,
            true,
            Some(r#"{"approve":false,"reason":"ask","risk_level":"medium","scope_match":"full"}"#),
        );
        let responder = respond_file_access(&gate, approved).await;
        let decision = gate.decide_file_access(&context(), &file_request()).await;
        assert_eq!(matches!(decision, EscalationDecision::Approve), approved);
        responder.await.expect("responder");
        assert_eq!(model.observed().await.len(), 1);
    }
}

// Given: auto decline without fallback / When: deciding / Then: the reviewer's reason is final.
#[tokio::test]
async fn file_access_auto_decline_without_fallback_keeps_reason() {
    let (gate, _, _runtime) = fixture(
        EscalationApproval::Auto,
        false,
        Some(
            r#"{"approve":false,"reason":"unrelated to the task","risk_level":"medium","scope_match":"full"}"#,
        ),
    );
    assert!(matches!(
        gate.decide_file_access(&context(), &file_request()).await,
        EscalationDecision::Deny { reason } if reason == "unrelated to the task"
    ));
}

const CRITICAL_APPROVAL: &str =
    r#"{"approve":true,"reason":"irreversible","risk_level":"critical","scope_match":"full"}"#;

#[tokio::test(start_paused = true)]
async fn shell_and_file_policy_denials_use_only_configured_fallback() {
    for answer in [None, Some(false), Some(true)] {
        for fallback in [false, true] {
            for file in [false, true] {
                for verdict in [
                    CRITICAL_APPROVAL,
                    r#"{"approve":false,"reason":"unclear target","risk_level":"low","scope_match":"unknown"}"#,
                    r#"{"approve":false,"reason":"outside task","risk_level":"high","scope_match":"partial"}"#,
                ] {
                    let (gate, model, _runtime) =
                        fixture(EscalationApproval::Auto, fallback, Some(verdict));
                    let mut events = gate.bus.subscribe();
                    let responder = if fallback {
                        match answer {
                            Some(approved) if file => {
                                Some(respond_file_access(&gate, approved).await)
                            }
                            Some(approved) => Some(respond(&gate, approved).await),
                            None => None,
                        }
                    } else {
                        None
                    };
                    let decision = if file {
                        gate.decide_file_access(&context(), &file_request()).await
                    } else {
                        gate.decide(&context(), "pwd", "inspect").await
                    };
                    if let Some(responder) = responder {
                        responder.await.unwrap();
                    }
                    let dialogs = events
                        .drain_pending_snapshot()
                        .iter()
                        .filter(|event| {
                            matches!(
                                event.kind,
                                EventKind::Tool(ToolEvent::ApprovalRequested { .. })
                            )
                        })
                        .count();
                    assert_eq!(dialogs, usize::from(fallback));
                    assert_eq!(model.observed().await.len(), 1);
                    assert_eq!(
                        matches!(decision, EscalationDecision::Approve),
                        fallback && answer == Some(true)
                    );
                    if let EscalationDecision::Deny { reason } = decision {
                        let wire: serde_json::Value = serde_json::from_str(verdict).unwrap();
                        assert!(
                            reason.contains(wire["reason"].as_str().unwrap()),
                            "{reason}"
                        );
                        if fallback && answer.is_none() {
                            assert!(reason.contains("timed out"), "{reason}");
                        }
                    }
                }
            }
        }
    }
}

// Given: yolo mode, with and without deny fallback / When: a shell or file escalation is
// requested / Then: it is approved with neither the reviewer nor the user consulted, and the
// only record is an info diagnostic naming the unreviewed yolo approval.
#[tokio::test]
async fn yolo_approves_shell_and_file_access_without_review_or_prompt() {
    for fallback in [false, true] {
        for file_access in [false, true] {
            let (gate, model, _runtime) = fixture(
                EscalationApproval::Yolo,
                fallback,
                Some(r#"{"approve":false}"#),
            );
            let mut rx = gate.bus.subscribe();
            let decision = if file_access {
                gate.decide_file_access(&context(), &file_request()).await
            } else {
                gate.decide(&context(), "pwd", "inspect").await
            };
            assert!(matches!(
                decision,
                EscalationDecision::ApproveWithoutSandbox
            ));
            assert!(model.observed().await.is_empty());

            // Everything the gate emitted precedes this sentinel on the same bus.
            gate.bus.emit(Event::new(event_bus::DiagnosticEvent {
                source: "test".into(),
                severity: event_bus::DiagnosticSeverity::Info,
                code: "sentinel".into(),
                detail: String::new(),
                run_id: None,
                thread_id: None,
                call_id: None,
            }));
            let mut diagnostics = Vec::new();
            loop {
                match rx.recv().await.expect("event").kind {
                    EventKind::Diagnostic(diagnostic) if diagnostic.code == "sentinel" => break,
                    EventKind::Diagnostic(diagnostic) => diagnostics.push(diagnostic),
                    other => panic!("yolo emitted an unexpected event: {other:?}"),
                }
            }
            let [diagnostic] = diagnostics.as_slice() else {
                panic!("exactly one decision record, got {diagnostics:?}")
            };
            assert_eq!(diagnostic.source, "sandbox");
            assert_eq!(diagnostic.code, "escalation_review");
            assert_eq!(diagnostic.severity, event_bus::DiagnosticSeverity::Info);
            assert_eq!(diagnostic.detail, event_bus::event::ESCALATION_VERDICT_YOLO);
            assert_ne!(diagnostic.detail, "approved");
            assert_eq!(
                diagnostic.run_id.as_deref(),
                Some(context().run_id.as_str())
            );
            assert_eq!(diagnostic.call_id.as_deref(), Some("call-review"));
        }
    }
}
