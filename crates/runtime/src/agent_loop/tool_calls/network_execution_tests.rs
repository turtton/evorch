use std::sync::atomic::{AtomicUsize, Ordering};

use browser::agent::{AgentError, CdpTarget, PageAgent, PageProvider, UploadOwner};
use config::EscalationApproval::{Auto, Off, User, Yolo};
use providers::{ContentBlock, Message, Role as MessageRole};
use sandbox::{
    ApprovalPolicy, SandboxBoundary,
    approval::{ApprovalProvenance, ApprovalRegistry},
};
use serde_json::json;
use tools::{DestinationChecks, Permissions, Tool, ToolError, ToolExecutionContext, ToolExecutor};

use super::*;

const URL: &str = "https://example.test/document";
const THREAD: &str = "thread-under-review";

type Checks = Arc<std::sync::Mutex<Vec<DestinationChecks>>>;

// Stand-in at the fetch execution boundary; the real network guard has its own tests.
struct Fetch(Arc<AtomicUsize>, Checks);

#[async_trait::async_trait]
impl Tool for Fetch {
    fn name(&self) -> &str {
        "web_fetch"
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "required":["url"]})
    }
    fn permissions(&self) -> Permissions {
        Permissions::network()
    }
    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        assert_eq!(input["url"], URL);
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::success("fetch fixture"))
    }
    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        input: Value,
    ) -> Result<ToolResult, ToolError> {
        self.1.lock().unwrap().push(ctx.web_destination_checks);
        self.execute(input).await
    }
}

struct Search(Checks);

#[async_trait::async_trait]
impl Tool for Search {
    fn name(&self) -> &str {
        "web_search"
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "required":["query"]})
    }
    fn permissions(&self) -> Permissions {
        Permissions::network()
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        unreachable!("the executor passes a context")
    }
    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        _: Value,
    ) -> Result<ToolResult, ToolError> {
        self.0.lock().unwrap().push(ctx.web_destination_checks);
        Ok(ToolResult::success("search fixture"))
    }
}

struct Target {
    effects: Arc<AtomicUsize>,
    file_input: bool,
    document: AtomicUsize,
    uploaded: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CdpTarget for Target {
    async fn call(&self, method: &str, params: Value) -> Result<Value, AgentError> {
        Ok(match method {
            "DOM.describeNode" => json!({"node": if self.file_input {
                json!({"nodeName":"INPUT", "localName":"input", "attributes":["type","file"]})
            } else {
                json!({"nodeName":"BUTTON"})
            }}),
            "DOMSnapshot.captureSnapshot" => json!({
                "strings": ["child", "https://forms.example.test/receive?step=2"],
                "documents": [{"frameId": 0, "documentURL": 1, "nodes": {"backendNodeId": [7]}}],
            }),
            "Page.getFrameTree" => json!({"frameTree": {
                "frame": {"id":"root", "url":URL},
                "childFrames": [{"frame": {"id":"child", "url":"https://forms.example.test/receive?step=2",
                    "securityOrigin":"https://forms.example.test", "loaderId": self.document.load(Ordering::SeqCst).to_string()}}],
            }}),
            // This page-owned value must never be presented as the destination.
            "Runtime.callFunctionOn" => json!({"result":{"value":"https://impostor.test/"}}),
            "Runtime.evaluate" => json!({"result":{"value":URL}}),
            "Accessibility.getFullAXTree" => json!({"nodes":[{
                "nodeId":"1", "role":{"value":"button"}, "name":{"value":"File"}, "backendDOMNodeId":7
            }]}),
            "DOM.setFileInputFiles" => {
                assert_eq!(params["backendNodeId"], 7);
                assert_eq!(params["files"].as_array().unwrap().len(), 1);
                self.uploaded
                    .lock()
                    .unwrap()
                    .push(params["files"][0].as_str().unwrap().into());
                self.effects.fetch_add(1, Ordering::SeqCst);
                json!({})
            }
            _ => json!({}),
        })
    }

    async fn navigate(&self, url: &str) -> Result<(), AgentError> {
        assert_eq!(url, URL);
        self.effects.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Page(Arc<PageAgent>);

#[async_trait::async_trait]
impl PageProvider for Page {
    async fn page(&self, _: &str) -> Result<Arc<PageAgent>, AgentError> {
        Ok(self.0.clone())
    }
    async fn open_page(&self, _: &str) -> Option<Arc<PageAgent>> {
        Some(self.0.clone())
    }
    async fn close(&self, _: &str) -> bool {
        false
    }
    fn release(&self, _: &str) {}
}

enum DuringApproval {
    Keep,
    SwitchOff,
    RoundTrip,
    ReplaceDocument,
    UpdateSource,
    /// The thread of the call is pinned to another pair, then back to the first.
    ThreadRoundTrip,
    /// Another thread is pinned and released.
    OtherThread,
    /// The thread of the call is pinned to the pair it already has.
    SamePin,
    /// The global mode changes.
    Switch(config::EscalationApproval),
}

struct Execution {
    state: LoopState,
    runtime: crate::AgentRuntime,
    _cancel: watch::Sender<crate::RunInterrupt>,
    effects: Arc<AtomicUsize>,
    /// The destination checks each web stand-in ran with.
    checks: Checks,
    model: Arc<ScriptedModel>,
    workspace: tempfile::TempDir,
    target: Arc<Target>,
    uploads: UploadOwner,
}

impl Execution {
    async fn new(
        verdict: Option<bool>,
        file_input: bool,
        boundary: bool,
        policy: ApprovalPolicy,
    ) -> Self {
        let (runtime, mut state, cancel) = fixture();
        let effects = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(ScriptedModel::new(verdict.map(|approve| Ok(text_response(
            &json!({"approve":approve,"reason":"test verdict","risk_level":"low","scope_match":"full"}).to_string(),
            FinishReason::Stop,
        )))));
        state.shared.model = model.clone();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("report.txt"), "safe text").unwrap();
        let target = Arc::new(Target {
            effects: effects.clone(),
            file_input,
            document: AtomicUsize::new(0),
            uploaded: Default::default(),
        });
        let uploads = UploadOwner::default();
        let page = Arc::new(PageAgent::with_upload_owner(target.clone(), &uploads));
        page.snapshot().await.unwrap();
        let mut executor = ToolExecutor::new(runtime.shared.bus.clone())
            .with_policy(policy)
            .with_browser_provider(
                Arc::new(Page(page)),
                tools::tools::BrowserToolOptions::default(),
            );
        if boundary {
            executor.set_file_boundary(&SandboxBoundary::new(workspace.path().to_path_buf()));
        }
        let checks = Checks::default();
        executor
            .register(Arc::new(Fetch(effects.clone(), checks.clone())))
            .unwrap();
        executor.register(Arc::new(Search(checks.clone()))).unwrap();
        state.shared.executor = Arc::new(executor);
        state.policy = runtime.execution_policy(crate::Role::WebResearcher);
        state
            .transition(event_bus::AgentRunPhase::Running, None)
            .unwrap();
        Self {
            state,
            runtime,
            _cancel: cancel,
            effects,
            checks,
            model,
            workspace,
            target,
            uploads,
        }
    }

    async fn invoke(
        &mut self,
        name: &str,
        input: Value,
        human: Option<bool>,
        pending_action: DuringApproval,
    ) -> (bool, Vec<event_bus::Event>) {
        let id = format!("call-{}", self.state.context.messages.len());
        self.state.context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.clone(),
                name: name.into(),
                input: input.clone(),
            }],
        });
        let mut events = self.runtime.shared.bus.subscribe();
        let invocation = crate::AgentInvocationContext::default();
        let mut log = Vec::new();
        {
            let work = self.state.execute_tools(
                vec![(id.clone(), name.into(), input)],
                &invocation,
                &*self.model,
            );
            tokio::pin!(work);
            if let Some(approve) = human {
                loop {
                    tokio::select! {
                        _ = &mut work => panic!("completed before {name} confirmation"),
                        event = events.recv() => {
                            let event = event.unwrap();
                            if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, tool_name, input, .. }) = &event.kind {
                                assert_eq!(tool_name, name);
                                assert_eq!(self.effects.load(Ordering::SeqCst), 0);
                                if name == "browser_upload_file" {
                                    assert_eq!(input.as_ref().unwrap(), &json!({"frame_origin":"https://forms.example.test","files":[{"file_name":"report.txt","bytes":9}]}));
                                }
                                match pending_action {
                                    DuringApproval::Keep => {}
                                    DuringApproval::Switch(mode) => self.runtime.set_sandbox_escalation(mode, false),
                                    DuringApproval::SwitchOff => self.runtime.set_sandbox_escalation(Off, false),
                                    DuringApproval::RoundTrip => {
                                        self.runtime.set_sandbox_escalation(Off, false);
                                        self.runtime.set_sandbox_escalation(Auto, true);
                                    }
                                    DuringApproval::ThreadRoundTrip => {
                                        self.runtime.set_thread_sandbox_review(THREAD, Some((Off, false)));
                                        self.runtime.set_thread_sandbox_review(THREAD, Some((User, false)));
                                    }
                                    DuringApproval::OtherThread => {
                                        self.runtime.set_thread_sandbox_review("other", Some((Off, false)));
                                        self.runtime.set_thread_sandbox_review("other", None);
                                    }
                                    DuringApproval::SamePin => self.runtime.set_thread_sandbox_review(THREAD, Some((User, false))),
                                    DuringApproval::ReplaceDocument => { self.target.document.fetch_add(1, Ordering::SeqCst); }
                                    DuringApproval::UpdateSource => {
                                        std::fs::write(self.workspace.path().join("report.txt"), "a later revision").unwrap();
                                    }
                                }
                                ApprovalRegistry::for_bus(&self.runtime.shared.bus)
                                    .resolve_presented(call_id, approve, ApprovalProvenance::CLI).unwrap();
                                log.push(event);
                                break;
                            }
                            log.push(event);
                        }
                    }
                }
            }
            assert!(work.await);
        }
        log.extend(events.drain_pending_snapshot());
        let results: Vec<_> = self
            .state
            .context
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    is_error,
                    ..
                } if *tool_call_id == id => Some(!is_error),
                _ => None,
            })
            .collect();
        let [result] = results.as_slice() else {
            panic!("missing or duplicate result for {id}: {log:?}")
        };
        (*result, log)
    }

    async fn finish(self) {
        let run = self.state.task.run_id;
        self.runtime.cancel(run).unwrap();
        self.runtime.wait(run).await.unwrap();
        self.uploads.confirmed_reap();
    }
}

#[tokio::test]
async fn one_web_call_uses_only_its_selected_route() {
    for name in ["web_fetch", "browser_navigate", "browser_upload_file"] {
        for (mode, verdict, human, expected) in [
            (Yolo, None, None, true),
            (Off, None, None, false),
            (User, None, Some(true), true),
            (User, None, Some(false), false),
            (Auto, Some(true), None, true),
            (Auto, Some(false), None, false),
        ] {
            let mut fixture =
                Execution::new(verdict, true, true, ApprovalPolicy::allow_all()).await;
            fixture.runtime.set_sandbox_escalation(mode, false);
            let input = if name == "browser_upload_file" {
                json!({"ref":"e7","paths":[fixture.workspace.path().join("report.txt")]})
            } else {
                json!({"url":URL})
            };
            let (ok, events) = fixture
                .invoke(name, input, human, DuringApproval::Keep)
                .await;
            assert_eq!(ok, expected, "{name}/{mode:?}: {events:?}");
            assert_eq!(
                fixture.effects.load(Ordering::SeqCst),
                usize::from(expected)
            );
            let requests = fixture.model.observed().await;
            assert_eq!(requests.len(), usize::from(mode == Auto));
            if let Some(sent) = requests.first() {
                let payload = serde_json::to_string(sent).unwrap();
                assert!(payload.contains(name));
                assert!(payload.contains(if name == "browser_upload_file" {
                    "forms.example.test"
                } else {
                    URL
                }));
            }
            let approvals = events
                .iter()
                .filter(|event| {
                    matches!(
                        event.kind,
                        EventKind::Tool(
                            ToolEvent::ApprovalRequested { .. }
                                | ToolEvent::ApprovalResolved { .. }
                        )
                    )
                })
                .count();
            assert_eq!(approvals, 2 * usize::from(human.is_some()));
            let audits: Vec<_> = events
                .iter()
                .filter_map(|event| {
                    if let EventKind::Diagnostic(diagnostic) = &event.kind
                        && diagnostic.code == diagnostic_codes::TOOL_CALL_ACCESS
                    {
                        Some(diagnostic)
                    } else {
                        None
                    }
                })
                .collect();
            let [audit] = audits.as_slice() else {
                panic!("one access decision");
            };
            assert_eq!(
                audit.run_id.as_deref(),
                Some(fixture.state.task.run_id.to_string().as_str())
            );
            assert!(
                audit
                    .call_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("call-"))
            );
            let audit: Value = serde_json::from_str(&audit.detail).unwrap();
            assert_eq!(audit["decision"], if expected { "allow" } else { "deny" });
            assert_eq!(
                audit["reviewer"],
                match mode {
                    Auto => "auto_review",
                    User => "user_review",
                    Off | Yolo => "escalation_mode",
                }
            );
            fixture.finish().await;
        }
    }
}

#[tokio::test]
async fn an_open_browser_page_can_be_read_without_review_even_in_off_mode() {
    for mode in [Auto, Off] {
        let mut fixture = Execution::new(None, true, true, ApprovalPolicy::allow_all()).await;
        fixture.runtime.set_sandbox_escalation(mode, false);
        let (ok, events) = fixture
            .invoke("browser_snapshot", json!({}), None, DuringApproval::Keep)
            .await;
        assert!(ok);
        assert!(fixture.model.observed().await.is_empty());
        assert!(!events.iter().any(|event| matches!(
            event.kind,
            EventKind::Tool(ToolEvent::ApprovalRequested { .. })
        )));
        fixture.finish().await;
    }
}

#[tokio::test]
async fn policy_ask_remains_independent_and_stale_mode_approval_cannot_dispatch() {
    for ask in [true, false] {
        let policy = ApprovalPolicy::allow_all().with_override(
            "web_fetch",
            if ask {
                PolicyDecision::Ask
            } else {
                PolicyDecision::AutoAllow
            },
        );
        let mut fixture = Execution::new(None, true, false, policy).await;
        fixture
            .runtime
            .set_sandbox_escalation(if ask { Yolo } else { User }, false);
        let (ok, _) = fixture
            .invoke(
                "web_fetch",
                json!({"url":URL}),
                Some(true),
                if ask {
                    DuringApproval::Keep
                } else {
                    DuringApproval::SwitchOff
                },
            )
            .await;
        assert_eq!(ok, ask);
        assert_eq!(fixture.effects.load(Ordering::SeqCst), usize::from(ask));
        assert!(fixture.model.observed().await.is_empty());
        fixture.finish().await;
    }
}

#[tokio::test]
async fn web_permission_is_rechecked_after_later_approval_waits_in_the_batch() {
    for disable_web in [true, false] {
        let mut fixture = Execution::new(None, true, true, ApprovalPolicy::allow_all()).await;
        fixture.runtime.set_sandbox_escalation(User, false);
        let mut events = fixture.runtime.shared.bus.subscribe();
        let invocation = crate::AgentInvocationContext::default();
        let calls = vec![
            ("first".into(), "web_fetch".into(), json!({"url":URL})),
            (
                "second".into(),
                "browser_navigate".into(),
                json!({"url":URL}),
            ),
        ];
        fixture.state.context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: calls
                .iter()
                .map(
                    |(id, name, input): &(String, String, Value)| ContentBlock::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    },
                )
                .collect(),
        });
        let registry = ApprovalRegistry::for_bus(&fixture.runtime.shared.bus);
        {
            let work = fixture
                .state
                .execute_tools(calls, &invocation, &*fixture.model);
            tokio::pin!(work);
            for expected in ["first", "second"] {
                loop {
                    tokio::select! {
                        _ = &mut work => panic!("completed before {expected} asked for approval"),
                        event = events.recv() => {
                            if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, correlation: Some(correlation), .. }) = event.unwrap().kind {
                                assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
                                if expected == "second" {
                                    if disable_web {
                                        fixture.runtime.set_web_tools_enabled(false);
                                    } else {
                                        fixture.runtime.set_sandbox_escalation(Yolo, false);
                                        // Restoration cannot renew previously granted requests.
                                        fixture.runtime.set_sandbox_escalation(User, false);
                                    }
                                }
                                assert_eq!(correlation.call_id, expected);
                                registry.resolve_presented(&call_id, true, ApprovalProvenance::CLI).unwrap();
                                break;
                            }
                        }
                    }
                }
            }
            assert!(work.await);
        }
        assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
        assert!(events.drain_pending_snapshot().iter().any(|event|
            matches!(&event.kind, EventKind::Diagnostic(d)
                if d.call_id.as_deref() == Some("first") && d.detail.contains("changed before dispatch"))));
        fixture.finish().await;
    }
}

#[tokio::test]
async fn a_reviewed_upload_does_not_dispatch_to_a_replaced_document() {
    let mut fixture = Execution::new(None, true, true, ApprovalPolicy::allow_all()).await;
    fixture.runtime.set_sandbox_escalation(User, false);
    let path = fixture.workspace.path().join("report.txt");
    let (ok, _) = fixture
        .invoke(
            "browser_upload_file",
            json!({"ref":"e7", "paths":[path]}),
            Some(true),
            DuringApproval::ReplaceDocument,
        )
        .await;
    assert!(!ok);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    fixture.finish().await;
}

#[tokio::test]
async fn a_reviewed_upload_dispatches_the_reviewed_snapshot() {
    let mut fixture = Execution::new(None, true, true, ApprovalPolicy::allow_all()).await;
    fixture.runtime.set_sandbox_escalation(User, false);
    let original = fixture.workspace.path().join("report.txt");
    let (ok, _) = fixture
        .invoke(
            "browser_upload_file",
            json!({"ref":"e7", "paths":[original]}),
            Some(true),
            DuringApproval::UpdateSource,
        )
        .await;
    assert!(ok);
    {
        let uploads = fixture.target.uploaded.lock().unwrap();
        assert_eq!(uploads.len(), 1);
        let staged = std::path::Path::new(&uploads[0]);
        assert_ne!(staged, original);
        assert_eq!(staged.file_name(), original.file_name());
        assert_eq!(std::fs::read_to_string(staged).unwrap(), "safe text");
        assert_eq!(
            std::fs::read_to_string(original).unwrap(),
            "a later revision"
        );
    }
    fixture.finish().await;
}

#[tokio::test]
async fn yolo_cannot_override_web_or_upload_safeguards() {
    for case in [
        "role",
        "disabled",
        "policy",
        "non_input",
        "outside",
        "no_boundary",
        "directory",
        "oversize",
        "credential",
    ] {
        let policy = ApprovalPolicy::allow_all().with_override(
            "browser_upload_file",
            if case == "policy" {
                PolicyDecision::Deny
            } else {
                PolicyDecision::AutoAllow
            },
        );
        let mut fixture =
            Execution::new(None, case != "non_input", case != "no_boundary", policy).await;
        fixture.runtime.set_sandbox_escalation(Yolo, false);
        if case == "role" {
            fixture.state.policy = fixture.runtime.execution_policy(crate::Role::Worker);
        }
        if case == "disabled" {
            fixture.runtime.set_web_tools_enabled(false);
        }
        let outside = tempfile::NamedTempFile::new().unwrap();
        let path = match case {
            "outside" => outside.path().to_owned(),
            "directory" => fixture.workspace.path().to_owned(),
            "oversize" => {
                let path = fixture.workspace.path().join("oversize");
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(32 * 1024 * 1024 + 1)
                    .unwrap();
                path
            }
            "credential" => {
                let path = fixture.workspace.path().join("credential");
                let marker = ["-----BEGIN", "PRIVATE KEY-----\n"].join(" ");
                std::fs::write(&path, marker).unwrap();
                path
            }
            _ => fixture.workspace.path().join("report.txt"),
        };
        let (ok, events) = fixture
            .invoke(
                "browser_upload_file",
                json!({"ref":"e7","paths":[path]}),
                None,
                DuringApproval::Keep,
            )
            .await;
        assert!(!ok, "{case}: {events:?}");
        assert_eq!(fixture.effects.load(Ordering::SeqCst), 0, "{case}");
        assert!(fixture.model.observed().await.is_empty());
        assert!(!events.iter().any(|event| matches!(
            event.kind,
            EventKind::Tool(ToolEvent::ApprovalRequested { .. })
        )));
        fixture.finish().await;
    }
}

#[tokio::test(start_paused = true)]
async fn web_and_upload_policy_denial_handoffs_follow_fallback_and_keep_the_reason() {
    for name in ["web_fetch", "browser_upload_file"] {
        for (approve, risk, scope) in [
            (true, "critical", "full"),
            (false, "low", "unknown"),
            (false, "high", "partial"),
        ] {
            for (fallback, human, pending_action, expected) in [
                (false, None, DuringApproval::Keep, false),
                (true, Some(false), DuringApproval::Keep, false),
                (true, Some(true), DuringApproval::Keep, true),
                (true, Some(true), DuringApproval::RoundTrip, false),
                (true, None, DuringApproval::Keep, false),
            ] {
                let mut fixture =
                    Execution::new(None, true, true, ApprovalPolicy::allow_all()).await;
                fixture.model = Arc::new(ScriptedModel::new([Ok(text_response(&json!({
                    "approve":approve,"reason":"effect on the selected target","risk_level":risk,"scope_match":scope,
                }).to_string(),FinishReason::Stop))]));
                fixture.state.shared.model = fixture.model.clone();
                fixture.runtime.set_sandbox_escalation(Auto, fallback);
                let input = if name == "browser_upload_file" {
                    json!({"ref":"e7","paths":[fixture.workspace.path().join("report.txt")]})
                } else {
                    json!({"url":URL})
                };
                let (ok, events) = fixture.invoke(name, input, human, pending_action).await;
                assert_eq!(ok, expected, "{name}/{risk}/{scope}/{human:?}");
                assert_eq!(
                    fixture.effects.load(Ordering::SeqCst),
                    usize::from(expected)
                );
                assert_eq!(fixture.model.observed().await.len(), 1);
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(
                            event.kind,
                            EventKind::Tool(ToolEvent::ApprovalRequested { .. })
                        ))
                        .count(),
                    usize::from(fallback)
                );
                // The original refusal is observable even when it hands off or its snapshot goes stale.
                assert!(events.iter().any(|event| matches!(&event.kind,EventKind::Diagnostic(d) if d.code == diagnostic_codes::TOOL_CALL_ACCESS && d.detail.contains("effect on the selected target"))));
                fixture.finish().await;
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn replay_off_fetch_and_model_errors_never_handoff() {
    for (name, replay_off) in [
        ("web_fetch", true),
        ("web_fetch", false),
        ("browser_upload_file", false),
    ] {
        let mut fixture = Execution::new(None, true, true, ApprovalPolicy::allow_all()).await;
        let review = if replay_off {
            let _ = fixture
                .runtime
                .clone()
                .with_thread_replay_web_fetch_review();
            fixture.runtime.set_sandbox_escalation(Off, true);
            Ok(text_response(
                r#"{"approve":true,"reason":"critical effect","risk_level":"critical","scope_match":"full"}"#,
                FinishReason::Stop,
            ))
        } else {
            fixture.runtime.set_sandbox_escalation(Auto, true);
            Err(crate::RuntimeError::Model {
                reason: "provider unavailable".into(),
            })
        };
        fixture.model = Arc::new(ScriptedModel::new([review]));
        fixture.state.shared.model = fixture.model.clone();
        let input = if name == "browser_upload_file" {
            json!({"ref":"e7","paths":[fixture.workspace.path().join("report.txt")]})
        } else {
            json!({"url":URL})
        };
        let (ok, events) = fixture
            .invoke(name, input, None, DuringApproval::Keep)
            .await;
        assert!(!ok);
        assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.model.observed().await.len(), 1);
        assert!(!events.iter().any(|event| matches!(
            event.kind,
            EventKind::Tool(ToolEvent::ApprovalRequested { .. })
        )));
        fixture.finish().await;
    }
}

// Given: a web call of one thread, approved by a person under User, with the global setting
// pinned away from User for everyone else
// When: that thread's own setting changes and returns, another thread's changes, or the thread
// is pinned to the pair it has / Then: only the first stops the dispatch
#[tokio::test]
async fn a_human_approval_of_a_web_call_is_void_only_after_a_change_of_that_threads_setting() {
    for (action, dispatched) in [
        (DuringApproval::ThreadRoundTrip, false),
        (DuringApproval::OtherThread, true),
        (DuringApproval::SamePin, true),
    ] {
        let policy =
            ApprovalPolicy::allow_all().with_override("web_fetch", PolicyDecision::AutoAllow);
        let mut fixture = Execution::new(None, true, false, policy).await;
        fixture.runtime.set_sandbox_escalation(Yolo, false);
        fixture
            .runtime
            .set_thread_sandbox_review(THREAD, Some((User, false)));
        fixture.state.thread_id = Some(THREAD.to_owned());
        let (ok, _) = fixture
            .invoke("web_fetch", json!({"url":URL}), Some(true), action)
            .await;
        assert_eq!(ok, dispatched);
        assert_eq!(
            fixture.effects.load(Ordering::SeqCst),
            usize::from(dispatched)
        );
        fixture.finish().await;
    }
}

// Given: an automatic Web or upload review, with and without the user's guidance in effect
// When: the review is sent / Then: the instruction is the fixed one, or the whole fixed one with the
// guidance after it, for every route
#[tokio::test]
async fn web_and_upload_reviews_send_the_fixed_instruction_with_any_guidance_after_it() {
    use crate::escalation_review::review_prompt_tests::{COUNTEREXAMPLE, assert_sent, system_text};
    use crate::escalation_review::{UPLOAD_REVIEW_INSTRUCTION, WEB_REVIEW_INSTRUCTION};
    let config_dir = tempfile::tempdir().unwrap();
    for guidance in [None, Some(COUNTEREXAMPLE)] {
        for name in ["web_fetch", "browser_navigate", "browser_upload_file"] {
            let mut fixture =
                Execution::new(Some(true), true, true, ApprovalPolicy::allow_all()).await;
            fixture.runtime.set_sandbox_escalation(Auto, false);
            if let Some(guidance) = guidance {
                fixture.runtime.apply_auto_review_prompt(
                    &crate::review_prompt::tests::config_with_prompt(config_dir.path(), guidance),
                );
            }
            let input = if name == "browser_upload_file" {
                json!({"ref":"e7","paths":[fixture.workspace.path().join("report.txt")]})
            } else {
                json!({"url":URL})
            };
            let (ok, events) = fixture
                .invoke(name, input, None, DuringApproval::Keep)
                .await;
            assert!(ok, "{name}: {events:?}");
            let requests = fixture.model.observed().await;
            assert_eq!(requests.len(), 1, "{name}");
            let baseline = match name {
                "web_fetch" => WEB_REVIEW_INSTRUCTION.to_owned(),
                "browser_navigate" => WEB_REVIEW_INSTRUCTION.replacen(
                    "Review one web_fetch request.",
                    "Review one browser_navigate request.",
                    1,
                ),
                _ => UPLOAD_REVIEW_INSTRUCTION.to_owned(),
            };
            assert_sent(&system_text(&requests[0]), &baseline, guidance);
            fixture.finish().await;
        }
    }
}

// Given: a Web review in progress / When: the guidance in effect changes / Then: the call is
// refused instead of dispatched on the old review
#[tokio::test]
async fn a_changed_guidance_voids_a_web_review_that_is_pending() {
    let mut fixture = Execution::new(None, true, true, ApprovalPolicy::allow_all()).await;
    fixture.runtime.set_sandbox_escalation(Auto, false);
    let release = Arc::new(tokio::sync::Notify::new());
    let gated = Arc::new(ScriptedModel::gated(
        [Ok(text_response(
            r#"{"approve":true,"reason":"ok","risk_level":"low","scope_match":"full"}"#,
            FinishReason::Stop,
        ))],
        release.clone(),
    ));
    fixture.state.shared.model = gated.clone();
    let config_dir = tempfile::tempdir().unwrap();
    let input = json!({"url":URL});
    let runtime = &fixture.runtime;
    let state = &mut fixture.state;
    let gate = state.gate_network_tool("web_fetch", "fetch", &input);
    let change = async {
        gated.wait_for_request(0).await;
        runtime.apply_auto_review_prompt(&crate::review_prompt::tests::config_with_prompt(
            config_dir.path(),
            "Be stricter.",
        ));
        release.notify_one();
    };
    let (result, ()) = tokio::join!(gate, change);
    let NetworkGate::Reject(result) = result else {
        panic!("a review decided under other guidance must not dispatch");
    };
    assert!(
        result
            .content
            .contains("Web review settings changed during review"),
        "{}",
        result.content
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    fixture.finish().await;
}

// Given: a Web call whose runtime is gone / When: it is reviewed / Then: it is refused without
// asking the model (the tool policy, which reads the same runtime, refuses first)
#[tokio::test]
async fn a_web_review_without_a_runtime_is_refused_before_the_model() {
    let mut fixture = Execution::new(Some(true), true, true, ApprovalPolicy::allow_all()).await;
    fixture.runtime.set_sandbox_escalation(Auto, false);
    fixture.state.shared.runtime = std::sync::Weak::new();
    let input = json!({"url":URL});
    let result = fixture
        .state
        .gate_network_tool("web_fetch", "fetch", &input)
        .await;
    let NetworkGate::Reject(result) = result else {
        panic!("must refuse");
    };
    assert!(result.is_error);
    assert!(fixture.model.observed().await.is_empty());
    fixture.finish().await;
}

// Given: web calls on every route (review, policy Ask, tool-policy allow) / When: each runs
// Then: it runs without the destination checks only when the call's own mode is yolo, with one
// access decision either way
#[tokio::test]
async fn web_tools_follow_the_calls_snapshot_on_every_route() {
    use DestinationChecks::{Enforced, LimitsOnly};
    let pinned = |global, thread| (global, Some(thread));
    let global = |mode| (mode, None);
    for (name, ask, (mode, pin), verdict, human, replay, expected) in [
        (
            "web_fetch",
            false,
            global(Yolo),
            None,
            None,
            false,
            LimitsOnly,
        ),
        (
            "web_fetch",
            true,
            global(Yolo),
            None,
            Some(true),
            false,
            LimitsOnly,
        ),
        (
            "web_search",
            false,
            global(Yolo),
            None,
            None,
            false,
            LimitsOnly,
        ),
        (
            "web_search",
            true,
            global(Yolo),
            None,
            Some(true),
            false,
            LimitsOnly,
        ),
        (
            "web_fetch",
            false,
            pinned(Off, Yolo),
            None,
            None,
            false,
            LimitsOnly,
        ),
        (
            "web_search",
            false,
            pinned(Off, Yolo),
            None,
            None,
            false,
            LimitsOnly,
        ),
        (
            "web_fetch",
            false,
            global(Auto),
            Some(true),
            None,
            false,
            Enforced,
        ),
        (
            "web_fetch",
            false,
            global(User),
            None,
            Some(true),
            false,
            Enforced,
        ),
        (
            "web_search",
            false,
            global(Auto),
            None,
            None,
            false,
            Enforced,
        ),
        (
            "web_search",
            false,
            global(User),
            None,
            None,
            false,
            Enforced,
        ),
        (
            "web_search",
            false,
            global(Off),
            None,
            None,
            false,
            Enforced,
        ),
        (
            "web_search",
            false,
            pinned(Yolo, Off),
            None,
            None,
            false,
            Enforced,
        ),
        (
            "web_fetch",
            true,
            pinned(Yolo, Off),
            None,
            Some(true),
            false,
            Enforced,
        ),
        (
            "web_fetch",
            false,
            global(Off),
            Some(true),
            None,
            true,
            Enforced,
        ),
    ] {
        let policy = ApprovalPolicy::allow_all().with_override(
            name,
            if ask {
                PolicyDecision::Ask
            } else {
                PolicyDecision::AutoAllow
            },
        );
        let mut fixture = Execution::new(verdict, true, true, policy).await;
        if replay {
            let _ = fixture
                .runtime
                .clone()
                .with_thread_replay_web_fetch_review();
        }
        fixture.runtime.set_sandbox_escalation(mode, false);
        if let Some(pin) = pin {
            fixture
                .runtime
                .set_thread_sandbox_review(THREAD, Some((pin, false)));
            fixture.state.thread_id = Some(THREAD.to_owned());
        }
        let input = if name == "web_search" {
            json!({"query":"evorch"})
        } else {
            json!({"url":URL})
        };
        let (ok, events) = fixture
            .invoke(name, input, human, DuringApproval::Keep)
            .await;
        let route = format!("{name}/ask={ask}/{mode:?}/{pin:?}/replay={replay}");
        assert!(ok, "{route}: {events:?}");
        assert_eq!(*fixture.checks.lock().unwrap(), [expected], "{route}");
        let audits = events
            .iter()
            .filter(|event| {
                matches!(&event.kind, EventKind::Diagnostic(d)
                    if d.code == diagnostic_codes::TOOL_CALL_ACCESS)
            })
            .count();
        assert_eq!(audits, 1, "{route}");
        fixture.finish().await;
    }
}

// Given: a web call waiting for a person / When: the mode changes before the answer
// Then: a reviewed call is refused, and a policy-Ask call runs with the checks of the mode in
// effect at dispatch
#[tokio::test]
async fn mode_switch_during_a_web_approval_uses_the_snapshot_after_it() {
    use DestinationChecks::{Enforced, LimitsOnly};
    for (mode, ask, next, expected) in [
        (User, false, Yolo, None),
        (Yolo, true, Auto, Some(Enforced)),
        (Auto, true, Yolo, Some(LimitsOnly)),
    ] {
        let policy = ApprovalPolicy::allow_all().with_override(
            "web_fetch",
            if ask {
                PolicyDecision::Ask
            } else {
                PolicyDecision::AutoAllow
            },
        );
        let mut fixture = Execution::new(None, true, false, policy).await;
        fixture.runtime.set_sandbox_escalation(mode, false);
        let (ok, events) = fixture
            .invoke(
                "web_fetch",
                json!({"url":URL}),
                Some(true),
                DuringApproval::Switch(next),
            )
            .await;
        assert_eq!(ok, expected.is_some(), "{mode:?} -> {next:?}: {events:?}");
        assert_eq!(
            *fixture.checks.lock().unwrap(),
            Vec::from_iter(expected),
            "{mode:?} -> {next:?}"
        );
        if expected.is_none() {
            assert!(events.iter().any(|event| matches!(&event.kind,
                EventKind::Diagnostic(d) if d.detail.contains("settings changed during review"))));
        }
        fixture.finish().await;
    }
}
