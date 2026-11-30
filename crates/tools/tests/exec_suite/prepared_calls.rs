use event_bus::{EventBus, EventKind, ToolEvent};
use sandbox::{ApprovalGate, ApprovalMode, ApprovalPolicy, PolicyDecision};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tools::{Permissions, Tool, ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

struct Counter(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Tool for Counter {
    fn name(&self) -> &'static str {
        "counter"
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "required":["valid"]})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(ToolResult::error("first attempt"))
        } else {
            Ok(ToolResult::success("second attempt"))
        }
    }
}

#[tokio::test]
async fn prepared_on_failure_defers_approval_until_failed_execution() {
    // Given: an OnFailure policy and a tool that fails its first attempt.
    let bus = Arc::new(EventBus::new(64));
    let count = Arc::new(AtomicUsize::new(0));
    let mut executor = ToolExecutor::new(bus.clone());
    executor
        .register(Arc::new(Counter(count.clone())))
        .expect("register");
    executor.set_policy(
        ApprovalPolicy::standard(ApprovalMode::OnFailure)
            .with_override("counter", PolicyDecision::Ask),
    );
    executor.set_approval_gate(ApprovalGate::new(bus.clone(), Duration::from_secs(2)));
    let executor = Arc::new(executor);
    let ctx = ToolExecutionContext {
        run_id: "run-2".into(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    };
    assert!(
        executor
            .validate_call(ctx.clone(), "counter".into(), "bad".into(), json!({}))
            .is_err()
    );
    let prepared = executor
        .validate_call(
            ctx,
            "counter".into(),
            "call-1".into(),
            json!({"valid":true}),
        )
        .expect("validate")
        .authorize()
        .await
        .expect("authorize");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let mut events = bus.subscribe();
    let responder = tokio::spawn(async move {
        loop {
            if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) =
                events.recv().await.expect("event").kind
            {
                assert_eq!(count.load(Ordering::SeqCst), 1);
                assert_approval_id_format(&call_id);
                sandbox::approval::ApprovalRegistry::for_bus(&bus)
                    .resolve_presented(&(call_id), true, sandbox::approval::ApprovalProvenance::CLI)
                    .expect("resolve live approval");
                break;
            }
        }
    });
    // When: execute the token after preflight.
    let result = prepared.execute().await.expect("execute");
    responder.await.expect("responder");
    // Then: failure-time approval still enables the retry.
    assert!(!result.is_error);
    assert_eq!(result.content, "second attempt");
}

fn assert_approval_id_format(call_id: &str) {
    let attempt = call_id
        .strip_prefix("run-2:call-1:")
        .expect("run and call scope");
    let (attempt, nonce) = attempt.split_once(':').expect("attempt and opaque nonce");
    assert!(attempt.parse::<u64>().is_ok());
    assert!(!nonce.is_empty());
}

async fn shutdown_approval_case(kind: sandbox::approval::ApprovalWaitKind) {
    use sandbox::approval::{
        ApprovalError, ApprovalProvenance, ApprovalRegistry, ApprovalState, ApprovalWaitKind,
    };

    let (prepare, retry) = match kind {
        ApprovalWaitKind::Prepared => (true, false),
        ApprovalWaitKind::ExecutorBody => (false, false),
        ApprovalWaitKind::Retry => (true, true),
        _ => panic!("not an executor-policy wait"),
    };

    for already_fenced in [false, true] {
        let bus = Arc::new(EventBus::new(64));
        let approvals = ApprovalRegistry::for_bus(&bus);
        let mut changes = approvals.subscribe();
        let mut events = bus.subscribe();
        let count = Arc::new(AtomicUsize::new(0));
        let mut executor = ToolExecutor::new(bus.clone());
        executor.register(Arc::new(Counter(count.clone()))).unwrap();
        let mode = if retry {
            ApprovalMode::OnFailure
        } else {
            ApprovalMode::OnRequest
        };
        executor.set_policy(
            ApprovalPolicy::standard(mode).with_override("counter", PolicyDecision::Ask),
        );
        executor.set_approval_gate(ApprovalGate::new(bus.clone(), Duration::from_secs(60)));
        let ctx = ToolExecutionContext {
            run_id: "run-2".into(),
            ..Default::default()
        };
        let executor = Arc::new(executor);
        let work = async {
            if prepare {
                executor
                    .validate_call(
                        ctx.clone(),
                        "counter".into(),
                        "call-1".into(),
                        json!({"valid":true}),
                    )?
                    .authorize()
                    .await?
                    .execute()
                    .await
            } else {
                executor
                    .execute(&ctx, "counter", "call-1", json!({"valid":true}))
                    .await
            }
        };
        let result = if already_fenced {
            let _ = approvals.fence_for_shutdown();
            work.await
        } else {
            tokio::pin!(work);
            let pending = tokio::select! {
                result = &mut work => panic!("completed before approval: {result:?}"),
                pending = changes.recv() => pending.unwrap(),
            };
            assert_eq!(pending.state, ApprovalState::Pending);
            assert_eq!(count.load(Ordering::SeqCst), usize::from(retry));
            let _ = approvals.fence_for_shutdown();
            assert_eq!(
                approvals
                    .resolve_presented(&pending.id.value, true, ApprovalProvenance::CLI)
                    .unwrap_err(),
                ApprovalError::Shutdown,
            );
            assert_eq!(changes.recv().await.unwrap().state, ApprovalState::Shutdown);
            work.await
        };
        let proof = if retry {
            let result = result.unwrap();
            assert!(result.is_error);
            assert!(result.content.contains("first attempt"));
            assert!(
                result
                    .delivery_content()
                    .lines()
                    .any(|line| line == tools::result::BEFORE_RETRY)
            );
            let Some(tools::result::RetryInterruption::BeforeRetry(proof)) =
                result.retry_interruption()
            else {
                panic!("expected retry evidence");
            };
            proof.clone()
        } else {
            let ToolError::ApprovalShutdown(proof) = result.unwrap_err() else {
                panic!("expected typed shutdown");
            };
            proof
        };
        assert_eq!(proof.kind(), kind);
        assert_eq!(count.load(Ordering::SeqCst), usize::from(retry));
        assert!(changes.try_recv().is_err());

        let events = events.drain_pending_snapshot();
        assert!(!events.iter().any(|event| matches!(
            &event.kind,
            EventKind::Tool(ToolEvent::ApprovalResolved { .. } | ToolEvent::ExecutionDenied { .. })
        )));
        let completions: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Tool(ToolEvent::ToolCompleted {
                    call_id, is_error, ..
                }) => Some((call_id.as_str(), *is_error)),
                _ => None,
            })
            .collect();
        if kind == ApprovalWaitKind::Prepared {
            assert!(completions.is_empty(), "the preflight never dispatched");
        } else {
            assert_eq!(completions, [("call-1", true)]);
        }
    }
}

#[tokio::test]
async fn shutdown_prepared_askfirst() {
    shutdown_approval_case(sandbox::approval::ApprovalWaitKind::Prepared).await;
}

#[tokio::test]
async fn shutdown_executor_askfirst() {
    shutdown_approval_case(sandbox::approval::ApprovalWaitKind::ExecutorBody).await;
}

#[tokio::test]
async fn retry_approval_keeps_first_attempt_without_retry() {
    shutdown_approval_case(sandbox::approval::ApprovalWaitKind::Retry).await;
}

#[tokio::test]
async fn prepared_ask_first_emits_scoped_attempt_id_before_tool_started() {
    // Given: an AskFirst call with the same run and call IDs used by GUI fixtures.
    let bus = Arc::new(EventBus::new(64));
    let mut events = bus.subscribe();
    let count = Arc::new(AtomicUsize::new(0));
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Counter(count.clone()))).unwrap();
    executor.set_policy(
        ApprovalPolicy::standard(ApprovalMode::OnRequest)
            .with_override("counter", PolicyDecision::Ask),
    );
    executor.set_approval_gate(ApprovalGate::new(bus.clone(), Duration::from_secs(2)));
    let validated = Arc::new(executor)
        .validate_call(
            ToolExecutionContext {
                run_id: "run-2".into(),
                thread_id: None,
                call_id: None,
                ..Default::default()
            },
            "counter".into(),
            "call-1".into(),
            json!({"valid":true}),
        )
        .unwrap();
    // When: authorization runs before any execution.
    let task = tokio::spawn(validated.authorize());
    let event = events.recv().await.unwrap();
    // Then: the first event is a scoped approval request and no tool has executed.
    assert_eq!(
        serde_json::to_value(&event).expect("event JSON")["kind"]["payload"]["payload"]["input"],
        json!({"valid": true})
    );
    let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) = event.kind else {
        panic!("expected approval before ToolStarted");
    };
    assert_approval_id_format(&call_id);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    sandbox::approval::ApprovalRegistry::for_bus(&bus)
        .resolve_presented(&(call_id), true, sandbox::approval::ApprovalProvenance::CLI)
        .expect("resolve live approval");
    let _prepared = task.await.unwrap().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 0);
}
