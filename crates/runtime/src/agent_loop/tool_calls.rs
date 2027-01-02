// allow: SIZE_OK — tool-call 実行・terminal 網羅 match・標準ツール定義・その unit
// tests が一体の契約 (dispatch seam) を構成する。250 超過の分割 (tool_specs 抽出)
// は後続タスク候補。本タスクの変更前は 249 行で境界線上にあった。
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use event_bus::{
    DiagnosticEvent, DiagnosticSeverity, Event, LifecycleEvent, event::diagnostic_codes,
};
use providers::ToolSpec;
use sandbox::{ApprovalGate, ApprovalOutcome, PolicyDecision};
use serde_json::Value;
use tools::executor::PreparedToolCall;
use tools::{ToolExecutionContext, ToolExecutionMode, ToolResult};

use super::{LoopState, video};
use crate::escalation::detector::{
    EscalationDetector, ToolErrorClass, ToolObservation, patch_rewrite_paths,
};
use crate::network::{NetworkAccessDecision, judge_web_network_access};
#[cfg(test)]
use crate::runtime::HookPoint;
use crate::{ExecutionPolicy, InterruptKind, META_OPS, is_meta_op, meta, rules};

mod ledger_events;
mod lifecycle;
mod mcp_scope;
mod network_gate;

#[cfg(test)]
mod finish_tests;
#[cfg(test)]
mod interrupt_classification_tests;
#[cfg(test)]
mod network_review_tests;
#[cfg(test)]
mod shutdown_tests;

#[cfg(test)]
mod rework_tests {
    use super::*;
    use crate::{AgentRuntime, EscalationSettings, Role, RunConfig};
    use event_bus::{AgentRunPhase, EventKind, ToolEvent};
    use serde_json::json;

    struct ScriptedModel {
        responses: tokio::sync::Mutex<std::collections::VecDeque<providers::ChatResponse>>,
        observed: tokio::sync::Mutex<Vec<Vec<providers::Message>>>,
    }
    impl ScriptedModel {
        fn new(responses: impl IntoIterator<Item = providers::ChatResponse>) -> Self {
            Self {
                responses: tokio::sync::Mutex::new(responses.into_iter().collect()),
                observed: tokio::sync::Mutex::new(Vec::new()),
            }
        }
        async fn observed(&self) -> Vec<Vec<providers::Message>> {
            self.observed.lock().await.clone()
        }
    }
    #[async_trait::async_trait]
    impl crate::AgentModel for ScriptedModel {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "test".into()
        }
        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
            messages: &[providers::Message],
            _: &[ToolSpec],
        ) -> Result<providers::ChatResponse, crate::RuntimeError> {
            self.observed.lock().await.push(messages.to_vec());
            Ok(self.responses.lock().await.pop_front().expect("response"))
        }
    }
    fn tool_response(id: &str, name: &str, input: Value) -> providers::ChatResponse {
        let mut response = text_response("", providers::FinishReason::ToolUse);
        response.message.content = vec![providers::ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }];
        response
    }
    fn text_response(
        text: &str,
        finish_reason: providers::FinishReason,
    ) -> providers::ChatResponse {
        providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text { text: text.into() }],
            },
            finish_reason,
            usage: providers::Usage::default(),
        }
    }
    async fn drain_events(receiver: &mut event_bus::EventReceiver) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(Ok(event)) =
            tokio::time::timeout(Duration::from_millis(10), receiver.recv()).await
        {
            events.push(event);
        }
        events
    }

    struct Panics;
    struct Waits;
    #[async_trait::async_trait]
    impl tools::Tool for Waits {
        fn name(&self) -> &'static str {
            "read"
        }
        fn schema(&self) -> Value {
            json!({})
        }
        fn permissions(&self) -> tools::Permissions {
            tools::Permissions::read_only()
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Shared
        }
        async fn execute(&self, _: Value) -> Result<ToolResult, tools::ToolError> {
            std::future::pending().await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancellation_while_wave_starts_drains_all_terminal_results() {
        let bus = Arc::new(event_bus::EventBus::new(4096));
        let mut events = bus.subscribe();
        let mut executor = tools::ToolExecutor::new(bus.clone());
        executor.register(Arc::new(Waits)).expect("register");
        let mut batch = tool_response("0", "read", json!({}));
        for index in 1..256 {
            batch.message.content.extend(
                tool_response(&index.to_string(), "read", json!({}))
                    .message
                    .content,
            );
        }
        let model = Arc::new(ScriptedModel::new([batch]));
        let runtime = AgentRuntime::new(bus, Arc::new(executor), model);
        let run = runtime.delegate_background(
            Role::Worker,
            "cancel".into(),
            RunConfig {
                budget: crate::budget_tracker::BudgetSettings {
                    max_identical_tool_call_repeats: 257,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        loop {
            if matches!(
                events.recv().await.expect("event").kind,
                EventKind::Tool(ToolEvent::ToolStarted { .. })
            ) {
                break;
            }
        }
        runtime.cancel(run).expect("cancel");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), runtime.wait(run))
                .await
                .expect("drain")
                .expect("wait"),
            AgentRunPhase::Error
        );
        let events = drain_events(&mut events).await;
        let completed: std::collections::HashSet<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Tool(ToolEvent::ToolCompleted {
                    call_id,
                    is_error: true,
                    ..
                }) => Some(call_id),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 256);
    }
    #[async_trait::async_trait]
    impl tools::Tool for Panics {
        fn name(&self) -> &'static str {
            "grep"
        }
        fn schema(&self) -> Value {
            json!({})
        }
        fn permissions(&self) -> tools::Permissions {
            tools::Permissions::read_only()
        }
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Shared
        }
        async fn execute(&self, _: Value) -> Result<ToolResult, tools::ToolError> {
            panic!("injected panic")
        }
    }

    async fn scenario(kind: &str) -> (Vec<Event>, Arc<ScriptedModel>, AgentRunPhase) {
        let temp = tempfile::tempdir().expect("temp");
        let root = temp.path().join("project");
        std::fs::create_dir(&root).expect("root");
        let file = root.join("data");
        std::fs::write(&file, "data").expect("file");
        let bus = Arc::new(event_bus::EventBus::new(128));
        let mut events = bus.subscribe();
        let mut executor = tools::ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        );
        executor.register(Arc::new(Panics)).expect("register");
        executor.set_policy(
            sandbox::ApprovalPolicy::allow_all()
                .with_override("shell", sandbox::PolicyDecision::Deny),
        );
        if kind == "terminal" {
            executor.set_policy(
                sandbox::ApprovalPolicy::standard(sandbox::ApprovalMode::OnRequest)
                    .with_override("read", sandbox::PolicyDecision::Ask),
            );
            executor.set_approval_gate(ApprovalGate::new(bus.clone(), Duration::from_millis(10)));
        }
        let mut batch = tool_response("first", "read", json!({"path":file}));
        let second = match kind {
            "panic" => tool_response("second", "grep", json!({})),
            "invalid" => tool_response("second", "edit", json!({})),
            "terminal" => {
                batch = tool_response("finish", "finish", json!({"result":"done"}));
                tool_response("second", "read", json!({"path":file}))
            }
            _ => tool_response("second", "shell", json!({"command":"true"})),
        };
        batch.message.content.extend(second.message.content);
        let model = Arc::new(ScriptedModel::new([
            batch,
            text_response("done", providers::FinishReason::Stop),
        ]));
        let runtime = AgentRuntime::new(bus, Arc::new(executor), model.clone())
            .with_escalation_settings(EscalationSettings {
                consecutive_edit_failures: 1,
                same_file_rewrites: 100,
                tool_call_threshold: 100,
            });
        let role = if kind == "terminal" {
            Role::Orchestrator
        } else {
            Role::Worker
        };
        let run = runtime.delegate_background(role, "test".into(), RunConfig::default());
        let phase = runtime.wait(run).await.expect("wait");
        (drain_events(&mut events).await, model, phase)
    }

    #[tokio::test]
    async fn rejected_preflight_emits_lifecycle_at_original_position() {
        let (events, _, _) = scenario("denied").await;
        let order: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Tool(ToolEvent::ToolStarted { call_id, .. }) => {
                    Some(format!("start:{call_id}"))
                }
                EventKind::Tool(ToolEvent::ExecutionDenied { call_id, .. }) => {
                    Some(format!("deny:{call_id}"))
                }
                EventKind::Tool(ToolEvent::ToolCompleted { call_id, .. }) => {
                    Some(format!("end:{call_id}"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            order,
            [
                "start:first",
                "end:first",
                "start:second",
                "deny:second",
                "end:second"
            ]
        );
    }

    #[tokio::test]
    async fn invalid_edit_is_observed_by_escalation() {
        let (events, _, _) = scenario("invalid").await;
        assert!(events.iter().any(|e| matches!(
            e.kind,
            EventKind::Lifecycle(LifecycleEvent::EscalationProposed { .. })
        )));
    }

    #[tokio::test]
    async fn panic_preserves_every_wave_result_in_context() {
        let (_, model, phase) = scenario("panic").await;
        assert_eq!(phase, AgentRunPhase::Done);
        let observed = model.observed().await;
        let results: Vec<_> = observed
            .last()
            .expect("request")
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                providers::ContentBlock::ToolResult {
                    tool_call_id,
                    is_error,
                    ..
                } => Some((tool_call_id.as_str(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(results, [("first", false), ("second", true)]);
    }

    #[tokio::test]
    async fn file_escalation_denial_reaches_agent_once_without_polluting_events() {
        struct Deny;
        #[async_trait::async_trait]
        impl tools::tools::shell_escalation::ShellEscalationGate for Deny {
            async fn decide(
                &self,
                _: &ToolExecutionContext,
                _: &str,
                _: &str,
            ) -> tools::tools::shell_escalation::EscalationDecision {
                unreachable!("only file access")
            }
            async fn decide_file_access(
                &self,
                _: &ToolExecutionContext,
                _: &tools::tools::shell_escalation::FileAccessRequest,
            ) -> tools::tools::shell_escalation::EscalationDecision {
                tools::tools::shell_escalation::EscalationDecision::Deny {
                    reason: "policy denial".into(),
                }
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let bus = Arc::new(event_bus::EventBus::new(128));
        let mut events = bus.subscribe();
        let executor = tools::ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        );
        executor.set_file_boundary(&sandbox::SandboxBoundary::new(project));
        executor.set_shell_escalation(
            Arc::new(Deny),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        );
        let model = Arc::new(ScriptedModel::new([
            tool_response(
                "denied",
                "read",
                json!({"path":temp.path().join("outside"), "sandbox_access":"unsandboxed", "justification":"inspect"}),
            ),
            text_response("done", providers::FinishReason::Stop),
        ]));
        let runtime = AgentRuntime::new(bus, Arc::new(executor), model.clone());
        let run = runtime.delegate_background(Role::Worker, "inspect".into(), RunConfig::default());
        assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
        let observed = model.observed().await;
        let results: Vec<_> = observed
            .last()
            .unwrap()
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                providers::ContentBlock::ToolResult {
                    content, is_error, ..
                } => {
                    assert!(*is_error);
                    Some(
                        content
                            .iter()
                            .map(|part| part.text_or_image_note())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                }
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1);
        assert!(results[0].contains("file access escalation denied: policy denial"));
        assert_eq!(
            results[0]
                .matches(crate::escalation_review::DENIAL_GUIDANCE)
                .count(),
            1
        );
        let mut denied = 0;
        for event in events.drain_pending_snapshot() {
            match event.kind {
                EventKind::Tool(ToolEvent::ExecutionDenied { reason, .. }) => {
                    denied += 1;
                    assert_eq!(reason, "file access escalation denied: policy denial");
                }
                EventKind::Diagnostic(diagnostic) => assert!(
                    !diagnostic
                        .detail
                        .contains(crate::escalation_review::DENIAL_GUIDANCE)
                ),
                _ => {}
            }
        }
        assert_eq!(denied, 1);
    }

    #[tokio::test]
    async fn terminal_barrier_skips_tail_preflight_events() {
        let (events, _, _) = scenario("terminal").await;
        assert!(!events.iter().any(|e| matches!(&e.kind, EventKind::Tool(ToolEvent::ToolCompleted { call_id, .. } | ToolEvent::ExecutionDenied { call_id, .. } | ToolEvent::ApprovalRequested { call_id, .. }) if call_id.contains("second"))));
    }

    /// A Worker runtime whose standard tools apply patches inside `root` without
    /// asking, scripted to make `calls` in one batch each and then stop.
    fn patch_runtime(
        root: &std::path::Path,
        calls: Vec<providers::ChatResponse>,
        escalation: EscalationSettings,
    ) -> (AgentRuntime, Arc<ScriptedModel>, event_bus::EventReceiver) {
        let bus = Arc::new(event_bus::EventBus::new(256));
        let events = bus.subscribe();
        let mut executor = tools::ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        );
        executor.set_policy(sandbox::ApprovalPolicy::allow_all());
        executor.set_default_cwd(root.to_path_buf());
        let model = Arc::new(ScriptedModel::new(
            calls
                .into_iter()
                .chain([text_response("done", providers::FinishReason::Stop)]),
        ));
        let runtime = AgentRuntime::new(bus, Arc::new(executor), model.clone())
            .with_escalation_settings(escalation);
        (runtime, model, events)
    }

    fn patch_call(id: &str, patch: &str) -> providers::ChatResponse {
        tool_response(id, "apply_patch", json!({ "input": patch }))
    }

    fn proposals(events: &[Event]) -> Vec<event_bus::EscalationTrigger> {
        events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Lifecycle(LifecycleEvent::EscalationProposed { trigger, .. }) => {
                    Some(trigger.clone())
                }
                _ => None,
            })
            .collect()
    }

    // Given: rules in three directories and a patch that moves a file out of the
    //        first into the second and deletes one in the third
    // When: the patch succeeds in a Worker run
    // Then: the rules of all three directories reach the next request, so every
    //       path the patch names, move source and deletion included, selected rules
    #[tokio::test]
    async fn successful_apply_patch_selects_rules_for_every_named_path() {
        let temp = tempfile::tempdir().expect("temp");
        let root = temp.path().join("project");
        for (directory, marker) in [("a", "RULE-A"), ("b", "RULE-B"), ("c", "RULE-C")] {
            std::fs::create_dir_all(root.join(directory)).expect("directory");
            std::fs::write(root.join(directory).join("AGENTS.md"), marker).expect("rules");
        }
        std::fs::write(root.join("a/old.rs"), "old\n").expect("source");
        std::fs::write(root.join("c/gone.rs"), "gone\n").expect("deleted");
        let (runtime, model, _events) = patch_runtime(
            &root,
            vec![patch_call(
                "patch",
                "*** Begin Patch\n*** Update File: a/old.rs\n*** Move to: b/new.rs\n@@\n-old\n+new\n*** Delete File: c/gone.rs\n*** End Patch",
            )],
            EscalationSettings::default(),
        );
        let runtime = runtime.with_project_rules(Arc::new(crate::RulesSource::new(
            crate::ProjectTrust::Approved,
            crate::RulesSettings {
                context_window_tokens: 200_000,
                response_headroom_tokens: 16_384,
                max_injection_bytes: 65_536,
            },
            None,
            Some(root.clone()),
            None,
        )));

        let run = runtime.delegate_background(Role::Worker, "patch".into(), RunConfig::default());
        assert_eq!(runtime.wait(run).await.expect("wait"), AgentRunPhase::Done);

        assert_eq!(
            std::fs::read_to_string(root.join("b/new.rs")).expect("moved"),
            "new\n"
        );
        let observed = model.observed().await;
        let texts = |messages: &[providers::Message]| -> String {
            messages
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|block| match block {
                    providers::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        };
        let before = texts(&observed[0]);
        let after = texts(observed.last().expect("request"));
        for marker in ["RULE-A", "RULE-B", "RULE-C"] {
            assert!(!before.contains(marker), "{marker} before the patch");
            assert!(after.contains(marker), "{marker} after the patch: {after}");
        }
    }

    // Given: a threshold of two consecutive edit failures
    // When: a Worker sends a patch that does not parse and then one whose
    //       context does not match the file
    // Then: both count as edit failures, and the no-progress evidence names the
    //       patch's own failure class instead of guessing from its text
    #[tokio::test]
    async fn failing_patches_propose_consecutive_edit_failures_with_their_class() {
        let temp = tempfile::tempdir().expect("temp");
        std::fs::write(temp.path().join("lib.rs"), "actual\n").expect("file");
        let (runtime, _model, mut events) = patch_runtime(
            temp.path(),
            vec![
                patch_call("parse", "garbage"),
                patch_call(
                    "match",
                    "*** Begin Patch\n*** Update File: lib.rs\n@@\n-expected\n+new\n*** End Patch",
                ),
            ],
            EscalationSettings {
                consecutive_edit_failures: 2,
                same_file_rewrites: 1,
                tool_call_threshold: 100,
            },
        );

        let run = runtime.delegate_background(Role::Worker, "patch".into(), RunConfig::default());
        assert_eq!(runtime.wait(run).await.expect("wait"), AgentRunPhase::Done);

        let events = drain_events(&mut events).await;
        assert_eq!(
            proposals(&events),
            [event_bus::EscalationTrigger::ConsecutiveEditFailures { count: 2 }],
            "{events:?}"
        );
        let detail = events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.code == diagnostic_codes::NO_PROGRESS =>
                {
                    Some(diagnostic.detail.clone())
                }
                _ => None,
            })
            .expect("no-progress diagnostic");
        assert!(
            detail.lines().any(|line| line == "tool=apply_patch"),
            "{detail}"
        );
        assert!(
            detail
                .lines()
                .any(|line| line == "error=edit_target_not_found"),
            "{detail}"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("lib.rs")).expect("file"),
            "actual\n"
        );
    }

    // Given: a threshold of two rewrites of one file
    // When: a Worker patches the same relative path twice, the first time naming
    //       it twice in one patch
    // Then: the second call proposes a repeated rewrite of the file resolved in
    //       the workspace
    #[tokio::test]
    async fn patching_one_file_twice_proposes_a_repeated_rewrite() {
        let temp = tempfile::tempdir().expect("temp");
        std::fs::write(temp.path().join("lib.rs"), "one\n").expect("file");
        let (runtime, _model, mut events) = patch_runtime(
            temp.path(),
            vec![
                patch_call(
                    "first",
                    "*** Begin Patch\n*** Update File: lib.rs\n@@\n-one\n+two\n*** Update File: ./lib.rs\n@@\n-two\n+three\n*** End Patch",
                ),
                patch_call(
                    "second",
                    "*** Begin Patch\n*** Update File: lib.rs\n@@\n-three\n+four\n*** End Patch",
                ),
            ],
            EscalationSettings {
                consecutive_edit_failures: 100,
                same_file_rewrites: 2,
                tool_call_threshold: 100,
            },
        );

        let run = runtime.delegate_background(Role::Worker, "patch".into(), RunConfig::default());
        assert_eq!(runtime.wait(run).await.expect("wait"), AgentRunPhase::Done);

        let events = drain_events(&mut events).await;
        let completed: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Tool(ToolEvent::ToolCompleted {
                    call_id, is_error, ..
                }) => Some((call_id.as_str(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(completed, [("first", false), ("second", false)]);
        assert_eq!(
            proposals(&events),
            [event_bus::EscalationTrigger::RepeatedFileRewrite {
                path: temp.path().join("lib.rs").to_string_lossy().into_owned(),
                count: 2,
            }],
            "{events:?}"
        );
    }
}

/// 承認待ちの上限。TimedOut は error result として run を継続する。
const WEB_APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// [`LoopState::gate_network_tool`] の判定結果。
enum NetworkGate {
    /// ツール実行へ進む。
    Proceed(Option<Box<WebDispatch>>),
    /// 実行せず、エラー結果をツール結果として履歴に積む。
    Reject(Box<ToolResult>),
    /// run がキャンセル済み (`finish_cancelled` 呼び出し済み)。
    Cancelled,
    Shutdown(sandbox::approval::ApprovalShutdown),
}

/// Returned for a tool call whose arguments were not valid JSON; the tool is not run.
pub(crate) const MALFORMED_ARGUMENTS: &str = "The tool call arguments were not valid JSON, so the tool was not run. Call it again with a JSON object that matches the tool's input schema.";

struct WebDispatch {
    settings: crate::sandbox_settings::EscalationSnapshot,
    upload: Option<tools::executor::BrowserUploadApproval>,
}

#[derive(Clone, Copy)]
struct WebSettings {
    /// Scope policy decisions need the global enable check, but do not depend
    /// on the escalation mode. Per-call review decisions depend on both.
    escalation: Option<crate::sandbox_settings::EscalationSnapshot>,
}

enum ReadyCall {
    Tool(PreparedToolCall, Option<WebSettings>),
    Local,
    Rejected(ToolResult),
    LifecycleSkipped(crate::quiesce::LifecycleInterrupt),
    Executed(ToolResult),
    /// The executor returned a typed error; kept typed so diagnostics can classify it
    /// without reading the error text, which may echo invalid input values.
    Failed(tools::ToolError),
    Invalid(tools::ToolError),
    ApprovalShutdown {
        proof: Box<sandbox::approval::ApprovalShutdown>,
        joined: Option<lifecycle::JoinedToolTask>,
    },
    UnprovenShutdown(ToolResult),
    /// A reserved native video call the run confirmed; it runs through the run's video
    /// access and never through the executor or the policy of a tool.
    NativeVideo,
}

impl ReadyCall {
    fn joined(self, id: tokio::task::Id, original_call_digest: Option<String>) -> Self {
        match self {
            Self::Failed(error) => match &error {
                tools::ToolError::ApprovalShutdown(proof) => Self::ApprovalShutdown {
                    proof: proof.clone(),
                    joined: Some(lifecycle::JoinedToolTask {
                        id,
                        original_call_digest,
                        result: ToolResult::error(error.agent_message()),
                    }),
                },
                _ => Self::Failed(error),
            },
            Self::Executed(result) => {
                use tools::result::RetryInterruption;
                match result.retry_interruption() {
                    Some(RetryInterruption::BeforeRetry(proof)) => Self::ApprovalShutdown {
                        proof: proof.clone(),
                        joined: Some(lifecycle::JoinedToolTask {
                            id,
                            original_call_digest,
                            result,
                        }),
                    },
                    Some(RetryInterruption::DuringRetry) => Self::UnprovenShutdown(result),
                    None => Self::Executed(result),
                }
            }
            other => other,
        }
    }
}

struct BatchCall {
    id: String,
    name: String,
    input: Value,
    ready: ReadyCall,
}

impl BatchCall {
    fn awaited_delegate(&self) -> bool {
        self.name == "delegate"
            && matches!(self.ready, ReadyCall::Local)
            && self
                .input
                .get("background")
                .is_none_or(|value| value == &Value::Bool(false))
    }

    fn pending_agent_delivery(&self) -> Option<&str> {
        (matches!(self.ready, ReadyCall::Local)
            && matches!(
                self.name.as_str(),
                "send" | "send_message" | "answer_subagent_question"
            ))
        .then_some(self.name.as_str())
    }
}

impl LoopState {
    pub(super) async fn finish_tool_batch(
        &mut self,
        result: &str,
        remaining: impl Iterator<Item = (String, String, Value)>,
    ) -> bool {
        // A new answer or goal can keep this run alive after finish dispatch.
        // Close the unexecuted tail before any final text or follow-up input.
        for (id, _, _) in remaining {
            self.context.push_tool_result(
                id,
                ToolResult::error("Not executed because an earlier finish call ended this tool batch. Submit a new call if the work is still needed."),
            );
        }
        self.push_final_result(result);
        // A shell handoff belongs to this completed batch even when finish is
        // in the same response and this run has no thread goal. Resolve its cut
        // before considering normal completion; never drop reserved host input.
        if self.flush_scheduled_user_messages() || self.has_pending_user_messages() {
            return true;
        }
        if self
            .runtime()
            .is_some_and(|runtime| runtime.goal_for_root(self.task.run_id).is_some())
        {
            if self.flush_aside() || self.thread_goal_boundary().await {
                return true;
            }
            if let Some(kind) = self.interrupted() {
                self.finish_interrupted(kind);
                return false;
            }
            if self.flush_aside() {
                return true;
            }
            if self.task.config.keep_alive {
                return self.wait_for_input_boundary(true).await;
            }
        }
        !self.finish_success()
    }

    pub(super) async fn execute_tools(
        &mut self,
        tool_uses: Vec<(String, String, serde_json::Value)>,
        invocation: &crate::AgentInvocationContext,
        invocation_model: &dyn crate::AgentModel,
    ) -> bool {
        self.verification_dispatch(
            tool_uses
                .iter()
                .map(|(id, name, _)| (id.as_str(), name.as_str())),
        );
        // One access serves the batch: the model's own reads and its native calls spend the
        // same data URL budget.
        let video_access = self.video.access(&self.context.messages);
        let ctx = ToolExecutionContext {
            run_id: self.task.run_id.to_string(),
            thread_id: self.thread_id.clone(),
            call_id: None,
            shell_wait_policy: tools::executor::ShellWaitPolicy::AutoYield,
            shell_input: Some(Arc::new(crate::runtime::user_inbox::RunShellInput {
                inbox: self.channels.user_inbox.clone(),
                mailbox: Arc::clone(&self.task.mailbox),
                parent: self.task.parent.map(|parent| parent.to_string()),
            })),
            parent_call_id: None,
            run_js_host: None,
            file_access_observer: self.file_touch.as_ref().map(|tracking| tracking.observer()),
            browser_upload_approval: None,
            file_scope: tools::file_scope::FileScope::default(),
            // A run that was offered video reading lets its `read` open a video; any other
            // run refuses a video `read` the model makes, with a reason.
            video: video_access.clone().filter(|_| self.video.declared),
            refuse_video: !self.video.declared,
            // The executor sets these on every call.
            host_access_denied: false,
            project_read_only: None,
            web_destination_checks: tools::DestinationChecks::Enforced,
        };
        if self.stop_for_run_js_unconfirmed() {
            return false;
        }
        let js_host = self.run_js_host(&ctx);
        let ctx = ToolExecutionContext {
            run_js_host: js_host
                .clone()
                .map(|host| host as Arc<dyn tools::tools::run_js::RunJsHost>),
            ..ctx
        };
        let mut repeated_child = None;
        let mut rule_targets = Vec::new();
        let mut shell_cwds = Vec::new();
        let provider_batch = self
            .context
            .messages
            .iter()
            .rposition(|message| message.role == providers::Role::Assistant);
        let mut remaining = tool_uses.into_iter().peekable();
        while remaining.peek().is_some() {
            if self.interrupted().is_none()
                && let Some(reason) = self
                    .active_lifecycle_interrupt()
                    .map(|request| request.reason)
            {
                for (id, name, _) in remaining.by_ref() {
                    self.record_skipped_lifecycle_call(id, &name, reason);
                }
                break;
            }
            match self.publish_budget() {
                crate::budget_tracker::BudgetDecision::Continue => {}
                crate::budget_tracker::BudgetDecision::Exhausted(_) => return false,
            }
            let mut segment = Vec::new();
            let capacity = self
                .task
                .config
                .budget
                .max_tool_calls
                .remaining(self.escalation_detector.tool_calls())
                .map_or(usize::MAX, |left| {
                    usize::try_from(left).unwrap_or(usize::MAX)
                });
            for call in remaining.by_ref().take(capacity) {
                let terminal = matches!(call.1.as_str(), "finish" | "handoff_to_lane");
                segment.push(call);
                if terminal {
                    break;
                }
            }
            let mut validated = Vec::with_capacity(segment.len());
            for (id, name, mut input) in segment {
                let normalization = meta::drop_ignored_arguments(&name, &mut input);
                #[cfg(test)]
                self.tool_mutation_hook(HookPoint::BeforeToolBatchValidation);
                let validation = self.validate_execution_mutation().await;
                if let Some(kind) = self.interrupted() {
                    self.finish_interrupted(kind);
                    return false;
                }
                if let Err(error) = validation {
                    self.finish_error(error.to_string());
                    return false;
                }
                // Outside every catalog, yet it must reach the fixed refusal below
                // rather than an unknown-tool rejection.
                let retired = name == crate::conversation_plan::RETIRED_TODO_TOOL;
                let local = retired || is_meta_op(&name);
                let mut permission = normalization.and_then(|()| {
                    if self.shared.executor.requires_scope_gate(&name) {
                        Ok(())
                    } else {
                        self.policy.authorize(&name).map_err(|e| e.to_string())
                    }
                });
                if retired {
                    permission = Ok(());
                }
                if name == tools::tools::run_js::NAME && !self.run_js_offered() {
                    permission = permission
                        .and_then(|()| Err("run_js is not enabled for this run".to_owned()));
                }
                // Unparsable streamed arguments remain null for execution. Arrays and
                // scalars are also invalid: the replay copy's {} must not authorize them.
                if !input.is_object() {
                    permission = Err(MALFORMED_ARGUMENTS.into());
                }
                // Delegate's parser preserves case-insensitive roles and structured domain errors.
                if local
                    && name != "delegate"
                    && let Some(spec) = self.tool_specs.iter().find(|spec| spec.name == name)
                {
                    permission = permission.and_then(|()| {
                        // A ref names a target, so a refused one is not echoed back.
                        if name == "ask_user" && input.get("refs").is_some() {
                            tools::ToolExecutor::validate_schema_paths(
                                &name,
                                &spec.input_schema,
                                &input,
                            )
                            .map_err(|paths| meta::ask_schema_refusal(&paths))
                        } else {
                            tools::ToolExecutor::validate_schema(&name, &spec.input_schema, &input)
                                .map_err(|error| error.to_string())
                        }
                    });
                }
                // A confirmed native call is none of the tools the executor knows.
                let native = self.video.is_native(&id, &name);
                if native {
                    permission = Ok(());
                }
                let validation = if local || native {
                    None
                } else {
                    Some(self.shared.executor.validate_call(
                        ctx.clone(),
                        name.clone(),
                        id.clone(),
                        input.clone(),
                    ))
                };
                validated.push((id, name, input, permission, validation));
            }
            let mut calls = std::collections::VecDeque::new();
            for (id, name, input, permission, validation) in validated {
                if let Some(kind) = self.interrupted() {
                    self.finish_interrupted(kind);
                    return false;
                }
                if let Some(request) = self.active_lifecycle_interrupt() {
                    calls.push_back(BatchCall {
                        id,
                        name,
                        input,
                        ready: ReadyCall::LifecycleSkipped(request.reason),
                    });
                    continue;
                }
                let ready = match permission {
                    Err(error) => ReadyCall::Rejected(ToolResult::error(error)),
                    Ok(()) => match validation {
                        None if self.video.is_native(&id, &name) => ReadyCall::NativeVideo,
                        None => ReadyCall::Local,
                        Some(Err(error)) => ReadyCall::Invalid(error),
                        Some(Ok(call)) => match self.gate_network_tool(&name, &id, &input).await {
                            NetworkGate::Cancelled => return false,
                            NetworkGate::Reject(result) => ReadyCall::Rejected(*result),
                            NetworkGate::Shutdown(proof) => ReadyCall::ApprovalShutdown {
                                proof: Box::new(proof),
                                joined: None,
                            },
                            NetworkGate::Proceed(web_review) => {
                                let mcp_scope = self.shared.executor.requires_scope_gate(&name);
                                let network = self
                                    .shared
                                    .executor
                                    .tool_permissions(&name)
                                    .is_some_and(|permissions| permissions.network);
                                if mcp_scope || network {
                                    let web = (!mcp_scope).then(|| WebSettings {
                                        escalation: web_review
                                            .as_ref()
                                            .map(|review| review.settings),
                                    });
                                    let mut call = call.scope_approved();
                                    if let Some(approval) =
                                        web_review.and_then(|review| review.upload)
                                    {
                                        call = call.with_browser_upload_approval(approval);
                                    }
                                    calls.push_back(BatchCall {
                                        id,
                                        name,
                                        input,
                                        ready: ReadyCall::Tool(call, web),
                                    });
                                    continue;
                                }
                                let mut cancel = self.channels.cancel_rx.clone();
                                let authorized = tokio::select! {
                                    biased;
                                    _ = cancel.wait_for(|interrupt| interrupt.is_interrupted()) => {
                                        if let Some(kind) = self.interrupted() {
                                            self.finish_interrupted(kind);
                                        }
                                        return false;
                                    }
                                    result = call.authorize() => result,
                                };
                                match authorized {
                                    Ok(call) => ReadyCall::Tool(call, None),
                                    Err(tools::ToolError::ApprovalShutdown(proof)) => {
                                        ReadyCall::ApprovalShutdown {
                                            proof,
                                            joined: None,
                                        }
                                    }
                                    Err(error) => ReadyCall::Invalid(error),
                                }
                            }
                        },
                    },
                };
                calls.push_back(BatchCall {
                    id,
                    name,
                    input,
                    ready,
                });
            }
            while let Some(first) = calls.pop_front() {
                if self.interrupted().is_none()
                    && let Some(reason) = self
                        .active_lifecycle_interrupt()
                        .map(|request| request.reason)
                {
                    for call in std::iter::once(first).chain(calls.drain(..)) {
                        self.record_skipped_lifecycle_call(call.id, &call.name, reason);
                    }
                    break;
                }
                if let Some(runtime) = self.runtime() {
                    runtime.goal_tool_activity(self.task.run_id, &first.name);
                }
                match self.publish_budget() {
                    crate::budget_tracker::BudgetDecision::Continue => {}
                    crate::budget_tracker::BudgetDecision::Exhausted(_) => return false,
                }
                let mut wave = vec![first];
                if wave[0].awaited_delegate() {
                    self.identical_calls.end_stalled();
                    while calls.front().is_some_and(BatchCall::awaited_delegate) {
                        if let Some(call) = calls.pop_front() {
                            wave.push(call);
                        }
                    }
                    let Some(runtime) = self.runtime() else {
                        for call in wave {
                            let result = ToolResult::error("runtime is unavailable");
                            self.ledger_tool_started(&call.name, &call.id, &call.input);
                            self.ledger_tool_completed(&call.name, &call.id, &result);
                            self.context.push_tool_result(call.id, result);
                            self.publish_message_count();
                        }
                        continue;
                    };
                    let mut ids = Vec::with_capacity(wave.len());
                    let mut children = Vec::with_capacity(wave.len());
                    let mut spawned = Vec::with_capacity(wave.len());
                    let mut skipped = Vec::new();
                    let mut wave = wave.into_iter();
                    while let Some(call) = wave.next() {
                        #[cfg(test)]
                        if !spawned.is_empty() {
                            self.tool_mutation_hook(HookPoint::BeforeNextDelegateValidation);
                        }
                        let validation = self.validate_execution_mutation().await;
                        // A Stop can reject validation without authorizing cancellation
                        // of previously spawned children (e.g. StopScope::SelfOnly).
                        if let Some(kind) = self.interrupted() {
                            if kind == InterruptKind::Cancel {
                                meta::cleanup_delegates(&runtime, spawned).await;
                            }
                            self.finish_interrupted(kind);
                            return false;
                        }
                        if let Err(error) = validation {
                            meta::cleanup_delegates(&runtime, spawned).await;
                            self.finish_error(error.to_string());
                            return false;
                        }
                        if let Some(reason) = self
                            .active_lifecycle_interrupt()
                            .map(|request| request.reason)
                        {
                            // These trailing results must not precede results for
                            // already dispatched delegates, even while their wait parks.
                            skipped.extend(
                                std::iter::once(call)
                                    .chain(wave)
                                    .map(|call| (call.id, reason)),
                            );
                            break;
                        }
                        // Each awaited delegate is its own call in the transcript, so it
                        // reports its lifecycle like any other runtime-owned operation.
                        self.ledger_tool_started(&call.name, &call.id, &call.input);
                        let child = match self.policy.authorize(&call.name) {
                            Ok(()) => meta::spawn_delegate(self, &runtime, call.input),
                            Err(error) => Err(meta::DispatchResult {
                                observations: Default::default(),
                                result: ToolResult::error(error.to_string()),
                                live_content: None,
                                terminal: meta::Terminal::Continue,
                            }),
                        };
                        if let Ok(child) = &child {
                            spawned.push(*child);
                        }
                        ids.push(call.id);
                        children.push(child);
                    }
                    self.delegate_wait_calls = ids
                        .iter()
                        .zip(&children)
                        .filter_map(|(id, child)| {
                            child
                                .as_ref()
                                .ok()
                                .map(|child| crate::quiesce::DelegateWaitCall {
                                    tool_call_id: id.clone(),
                                    child: *child,
                                })
                        })
                        .collect();
                    let dispatched = meta::wait_delegates(self, &runtime, children).await;
                    if self.clean_retired
                        || dispatched.iter().any(meta::DispatchResult::ends_run_loop)
                    {
                        return false;
                    }
                    self.finish_delegate_wave(ids.into_iter().zip(dispatched), skipped);
                    #[cfg(test)]
                    self.tool_mutation_hook(HookPoint::BeforeDelegateWaveExitValidation);
                    let validation = self.validate_execution_mutation().await;
                    if let Some(kind) = self.interrupted() {
                        self.finish_interrupted(kind);
                        return false;
                    }
                    if let Err(error) = validation {
                        self.finish_error(error.to_string());
                        return false;
                    }
                    continue;
                }
                if self.shared_call(&wave[0]) {
                    while calls.front().is_some_and(|call| self.shared_call(call)) {
                        if let Some(call) = calls.pop_front() {
                            wave.push(call);
                        }
                    }
                }
                let mut completed = Vec::new();
                let mut tasks = tokio::task::JoinSet::new();
                let mut pending = std::collections::HashMap::new();
                let mut verification_candidates = std::collections::HashMap::new();
                let mut prepared_wave = Vec::with_capacity(wave.len());
                let search_usage = Arc::new(std::sync::Mutex::new(Vec::<providers::Usage>::new()));
                for (index, call) in wave.into_iter().enumerate() {
                    let validation = self.validate_execution_mutation().await;
                    // The fence also rejects an accepted Stop/Cancel. Check the
                    // interrupt after validation but before treating it as an error.
                    if let Some(kind) = self.interrupted() {
                        self.finish_interrupted(kind);
                        return false;
                    }
                    if let Err(error) = validation {
                        self.finish_error(error.to_string());
                        return false;
                    }
                    let BatchCall {
                        id,
                        name,
                        input,
                        ready,
                    } = call;
                    match ready {
                        ReadyCall::Tool(mut call, web) => {
                            // Every schema/role/global/network gate has passed. Freeze
                            // this call's capability from the chat invocation, never the
                            // preference receiver (which may change while chat streams).
                            if name == "web_search" {
                                let usage = Arc::clone(&search_usage);
                                let sink = Arc::new(move |value| {
                                    usage
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .push(value);
                                });
                                match invocation_model.web_search_provider(
                                    invocation,
                                    self.task.role,
                                    &self.tool_specs,
                                    sink,
                                ) {
                                    Ok(Some(provider)) => {
                                        call = call.with_search_provider(provider)
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        completed.push((
                                            index,
                                            id,
                                            name,
                                            input,
                                            ReadyCall::Rejected(ToolResult::error(
                                                error.to_string(),
                                            )),
                                        ));
                                        continue;
                                    }
                                }
                            }
                            prepared_wave.push((index, id, name, input, call, web));
                        }
                        ReadyCall::Invalid(error) => {
                            completed.push((index, id, name, input, ReadyCall::Invalid(error)));
                        }
                        ready => completed.push((index, id, name, input, ready)),
                    }
                }
                // Once the first task starts, every exit must join the wave and
                // drain its completed usage. A mid-spawn elapsed-budget check
                // could otherwise drop a sibling's already received usage.
                match self.publish_budget() {
                    crate::budget_tracker::BudgetDecision::Continue => {}
                    crate::budget_tracker::BudgetDecision::Exhausted(_) => return false,
                }
                let mut lifecycle = lifecycle::WaveInterrupts::new(self);
                for (index, id, name, input, call, web) in prepared_wave {
                    let args = call.normalized_args();
                    // The paths of an environment call name nothing on this machine.
                    let environment = self.runs_in_environment(&name);
                    if !environment
                        && let Some(candidate) = crate::escalation_review::candidate(&name, args)
                    {
                        verification_candidates.insert(index, candidate);
                    }
                    // A program's calls run there too, so an interrupted one may have.
                    let interrupt_in_environment =
                        environment || self.makes_environment_calls(&name);
                    let metadata = lifecycle::PendingCall {
                        index,
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        shell_poll: (name == "shell"
                            && args.get("action").and_then(Value::as_str) == Some("poll"))
                        .then(|| args.clone()),
                        original_call_digest: provider_batch
                            .and_then(|batch| self.original_tool_use(batch, &id))
                            .and_then(|call| storage::recovery::restart::restart_digest(call).ok()),
                        environment: interrupt_in_environment,
                    };
                    let mut cancel = self.channels.cancel_rx.clone();
                    let bus = Arc::clone(&self.shared.bus);
                    let run_id = ctx.run_id.clone();
                    let thread_id = ctx.thread_id.clone();
                    let parent_call_id = ctx.parent_call_id.clone();
                    let runtime = self.runtime();
                    let owner = self.task.run_id;
                    let incarnation = self.task.publication.incarnation();
                    let handle = tasks.spawn(async move {
                            let ready = tokio::select! {
                                biased;
                                interrupt = cancel.wait_for(|interrupt| interrupt.is_interrupted()) => {
                                    let reason = match interrupt.ok().and_then(|value| value.kind()) {
                                        // Dropping the call only asks the environment to
                                        // cancel it; nothing says it has stopped.
                                        _ if interrupt_in_environment => {
                                            crate::cloud_exec::ENVIRONMENT_INTERRUPTED
                                        }
                                        Some(InterruptKind::Stop) => "stopped",
                                        _ => "cancelled",
                                    };
                                    bus.emit(Event::new(event_bus::ToolEvent::ToolCompleted {
                                        tool_name: name.clone(), call_id: id.clone(), is_error: true,
                                        output: Some(reason.into()), detail: None, run_id: Some(run_id.clone()),
                                        parent_call_id: parent_call_id.clone(),
                                    }));
                                    ReadyCall::Executed(ToolResult::error(reason))
                                },
                                result = async {
                                    if runtime.as_ref().is_some_and(|runtime| runtime.clean_dispatch_closed()) {
                                        return ReadyCall::LifecycleSkipped(crate::quiesce::LifecycleInterrupt::Shutdown);
                                    }
                                    if let Some(request) = runtime.as_ref().and_then(|runtime| runtime.lifecycle_interrupt_for(owner, &incarnation)) {
                                        return ReadyCall::LifecycleSkipped(request.reason);
                                    }
                                    // A later call in this batch may have waited for review
                                    // after this call was allowed. Discard that stale grant.
                                    let mut call = call;
                                    if let Some(web) = web {
                                        if !network_gate::web_dispatch_current(runtime.as_ref(), web.escalation) {
                                            return ReadyCall::Rejected(network_gate::stale_web_dispatch(
                                                &bus, &run_id, &name, &id, &input,
                                            ));
                                        }
                                        if matches!(name.as_str(), "web_fetch" | "web_search") {
                                            call = call.with_web_destination_checks(
                                                network_gate::web_destination_checks(
                                                    runtime.as_ref(),
                                                    thread_id.as_deref(),
                                                    web.escalation,
                                                ),
                                            );
                                        }
                                    }
                                    match call.execute().await {
                                    Ok(result) => ReadyCall::Executed(result),
                                    Err(error) => ReadyCall::Failed(error),
                                    }
                                } => result,
                            };
                            (index, id, name, input, ready)
                        });
                    pending.insert(handle.id(), metadata);
                }
                while !tasks.is_empty() {
                    lifecycle.observe(self, &ctx, pending.values());
                    // Always drain real task results through the original join.
                    let result = tokio::select! {
                        biased;
                        result = tasks.join_next_with_id() => result,
                        () = lifecycle.changed() => {
                            lifecycle.observe(self, &ctx, pending.values());
                            continue;
                        }
                    };
                    let Some(result) = result else {
                        break;
                    };
                    match result {
                        Ok((task_id, (index, id, name, input, ready))) => {
                            let original_call_digest = pending
                                .remove(&task_id)
                                .filter(|call| call.index == index && call.id == id)
                                .and_then(|call| call.original_call_digest);
                            completed.push((
                                index,
                                id,
                                name,
                                input,
                                ready.joined(task_id, original_call_digest),
                            ));
                        }
                        Err(error) => {
                            if let Some(lifecycle::PendingCall {
                                index,
                                id,
                                name,
                                input,
                                environment,
                                ..
                            }) = pending.remove(&error.id())
                            {
                                tracing::warn!(%error, %id, "tool task failed to return a result");
                                // No normal result or teardown proof was returned by this task.
                                let result = ToolResult::error(if environment {
                                    crate::cloud_exec::ENVIRONMENT_INTERRUPTED
                                } else {
                                    "cancelled"
                                });
                                self.shared.bus.emit(Event::new(
                                    event_bus::ToolEvent::ToolCompleted {
                                        tool_name: name.clone(),
                                        call_id: id.clone(),
                                        is_error: true,
                                        output: Some(result.content.clone()),
                                        detail: None,
                                        run_id: Some(ctx.run_id.clone()),
                                        parent_call_id: ctx.parent_call_id.clone(),
                                    },
                                ));
                                completed.push((
                                    index,
                                    id,
                                    name,
                                    input,
                                    ReadyCall::Executed(result),
                                ));
                            }
                        }
                    }
                }
                // Drain every completed request in the wave before any individual
                // result can exhaust a budget or terminate this run. The sidecar
                // survives tool formatting failures, panic, and cancellation.
                let mut goal_usage_error = None;
                for usage in std::mem::take(
                    &mut *search_usage
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ) {
                    self.budget.usage(usage);
                    if let Some(runtime) = self.runtime()
                        && let Err(error) =
                            runtime.goal_usage(self.task.run_id, self.task.config.purpose, usage)
                    {
                        goal_usage_error.get_or_insert(error);
                    }
                }
                completed.sort_by_key(|(index, ..)| *index);
                // The first call that stalls too often stops the run once the
                // wave's results are recorded.
                let mut stalled = None;
                for (index, id, name, input, ready) in completed {
                    if let ReadyCall::UnprovenShutdown(result) = ready {
                        self.context.unproven_shutdown = true;
                        self.context.push_tool_result(id, result);
                        self.publish_message_count();
                        continue;
                    }
                    if let ReadyCall::ApprovalShutdown { proof, joined } = ready {
                        self.record_shutdown_approval(id, &name, &proof, provider_batch, joined);
                        continue;
                    }
                    if let ReadyCall::LifecycleSkipped(reason) = ready {
                        self.record_skipped_lifecycle_call(id, &name, reason);
                        continue;
                    }
                    if matches!(ready, ReadyCall::Local | ReadyCall::NativeVideo)
                        && self.interrupted().is_none()
                        && let Some(reason) = self
                            .active_lifecycle_interrupt()
                            .map(|request| request.reason)
                    {
                        self.record_skipped_lifecycle_call(id, &name, reason);
                        continue;
                    }
                    let reports_progress = self.reports_progress(&name, &input);
                    if !reports_progress {
                        self.identical_calls.end_stalled();
                    }
                    if matches!(&ready, ReadyCall::Local | ReadyCall::NativeVideo) {
                        #[cfg(test)]
                        self.tool_mutation_hook(HookPoint::BeforeLocalToolValidation);
                        let validation = self.validate_execution_mutation().await;
                        if let Some(kind) = self.interrupted() {
                            self.finish_interrupted(kind);
                            return false;
                        }
                        if let Err(error) = validation {
                            self.finish_error(error.to_string());
                            return false;
                        }
                        if self.runtime().is_some_and(|rt| rt.clean_dispatch_closed()) {
                            self.record_skipped_lifecycle_call(
                                id,
                                &name,
                                crate::quiesce::LifecycleInterrupt::Shutdown,
                            );
                            continue;
                        }
                    }
                    // Preflight rejections still report a lifecycle, except malformed
                    // envelopes: no tool (including runtime-owned tools) was started.
                    let malformed_arguments = !input.is_object();
                    if !malformed_arguments {
                        self.ledger_tool_started(&name, &id, &input);
                    }
                    let observed = matches!(
                        &ready,
                        ReadyCall::Executed(_)
                            | ReadyCall::Failed(_)
                            | ReadyCall::Invalid(_)
                            | ReadyCall::NativeVideo
                    );
                    let typed_error_class = match &ready {
                        ReadyCall::Failed(error) | ReadyCall::Invalid(error) => {
                            Some(ToolErrorClass::from_tool_error(error))
                        }
                        _ => None,
                    };
                    let result = if let ReadyCall::Rejected(result) | ReadyCall::Executed(result) =
                        ready
                    {
                        result
                    } else if let ReadyCall::Failed(error) = ready {
                        ToolResult::error(error.agent_message())
                    } else if let ReadyCall::Invalid(error) = ready {
                        self.shared.executor.report_invalid_call(
                            &ctx,
                            &name,
                            &id,
                            input.clone(),
                            &error,
                        );
                        ToolResult::error(error.agent_message())
                    } else if name == crate::conversation_plan::RETIRED_TODO_TOOL {
                        ToolResult::error(crate::conversation_plan::RETIRED_TODO_WRITE)
                    } else if matches!(ready, ReadyCall::NativeVideo) {
                        let mut cancel = self.channels.cancel_rx.clone();
                        video::execute_native_until_interrupted(
                            &mut cancel,
                            video_access.as_ref(),
                            &id,
                            &name,
                            &input,
                        )
                        .await
                    } else if let Err(error) = self.policy.authorize(&name) {
                        ToolResult::error(error.to_string())
                    } else if is_meta_op(&name) {
                        // A meta wait holds the loop; the peer may need this
                        // segment's pending delivery before it can wake the wait.
                        // Reject the wait rather than moving the delivery earlier.
                        // Reject it too when an earlier delivery of this batch failed:
                        // parked, the model would not see that error.
                        let refusal = if name == "wait" {
                            calls
                                .iter()
                                .find_map(BatchCall::pending_agent_delivery)
                                .map(|delivery| {
                                    format!(
                                        "Cannot wait before {delivery} in the same tool batch. Call {delivery} before wait, or call wait in a later turn."
                                    )
                                })
                                .or_else(|| {
                                    super::wait_refusal::failed_delivery_before(
                                        &self.context.messages,
                                        &id,
                                    )
                                    .map(|(call, failed)| {
                                        super::wait_refusal::refusal(&call, &failed)
                                    })
                                })
                        } else {
                            None
                        };
                        let progress_input =
                            (reports_progress && refusal.is_none()).then(|| input.clone());
                        self.meta_call_id = Some(id.clone());
                        let dispatch = if let Some(refusal) = refusal {
                            // Refused waits never ran. Do not let them trip the
                            // stalled-wait guard before the delivery can run.
                            self.identical_calls.end_stalled();
                            meta::error(refusal)
                        } else {
                            meta::dispatch(self, &name, input).await
                        };
                        if self.clean_retired || dispatch.ends_run_loop() {
                            return false;
                        }
                        self.meta_call_id = None;
                        self.ledger_meta_completed(&name, &id, &dispatch);
                        let error_class = self.record_tool_outcome(&name, &dispatch.result, None);
                        if let Some(input) = progress_input
                            && self.interrupted().is_none()
                            && self.observe_progress(&name, &input, &dispatch.result)
                            && stalled.is_none()
                        {
                            stalled = Some((id.clone(), name.clone(), input, error_class));
                        }
                        // A live wait may have projected recovery state while parked.
                        // Retire only this completed call, not other restored waits.
                        self.recovery_waits.retain(|wait| wait.tool_call_id != id);
                        dispatch
                            .observations
                            .present_result(self, id, dispatch.result);
                        self.publish_message_count();
                        match dispatch.terminal {
                            meta::Terminal::ExitRunLoop => return false,
                            meta::Terminal::Continue => continue,
                            meta::Terminal::Finish(result) => {
                                return self.finish_tool_batch(&result, remaining).await;
                            }
                            meta::Terminal::Escalate(memo) => {
                                // 終端指示を返した時点で残りのバッチ tool call は
                                // 実行しない (新規 tool call 受付の停止)。
                                self.finish_escalated(*memo);
                                return false;
                            }
                        }
                    } else {
                        ToolResult::error("invalid prepared local call")
                    };
                    let mut result = meta::bound_thread_result(&name, result);
                    if !malformed_arguments {
                        self.ledger_tool_completed(&name, &id, &result);
                    }
                    // Child provenance must be known before bounding the final body
                    // used by the cut-off and budget checks below.
                    let children = match (&js_host, name == tools::tools::run_js::NAME) {
                        (Some(host), true) => host.take_records(&id),
                        _ => Vec::new(),
                    };
                    result.note_agent_redactions(children.iter().any(|child| child.redacted));
                    let result = result.prepare_for_agent();
                    self.verification_settle(
                        &name,
                        &id,
                        verification_candidates.get(&index).copied(),
                        &result,
                    );
                    let error_class = self.record_tool_outcome(&name, &result, typed_error_class);
                    if result.idle_wait_ms > 0 {
                        self.budget
                            .exclude_idle(Duration::from_millis(result.idle_wait_ms));
                    }
                    if reports_progress
                        && self.observe_progress(&name, &input, &result)
                        && stalled.is_none()
                    {
                        stalled = Some((id.clone(), name.clone(), input.clone(), error_class));
                    }
                    let environment = self.runs_in_environment(&name);
                    let rule_targets_for_call = if environment {
                        Vec::new()
                    } else {
                        call_rule_targets(&name, &input)
                    };
                    // 停滞検出は観測専用。提案は履歴へ注入せず EscalationProposed
                    // イベントの発行だけを行う (メタ操作分岐は観測対象外)。
                    let observation_paths = match name.as_str() {
                        _ if !observed => Vec::new(),
                        "edit" | "write" => rule_targets_for_call.clone(),
                        // The tool resolves the patch against the executor's workspace.
                        "apply_patch" if !environment => patch_rewrite_paths(
                            &input,
                            self.shared.executor.default_cwd().as_deref(),
                        ),
                        _ => Vec::new(),
                    };
                    if observed
                        && let Some(trigger) = self.escalation_detector.observe(
                            &ToolObservation {
                                tool: name.as_str(),
                                paths: observation_paths,
                                is_error: result.is_error,
                            },
                            &self.shared.escalation,
                        )
                    {
                        self.propose_escalation(trigger, &name, &input, &id, error_class);
                    }
                    // Calls a run_js program made count like calls made directly: the
                    // detector sees them (edit loops, error streaks), the budget and the
                    // repeat guard too. They come from the host's own record, which the
                    // result's detail (owned by the interface, replaceable by the output
                    // limiter) cannot change.
                    let mut accounting = super::run_js_accounting::ChildAccounting::new();
                    for child in &children {
                        let accounted = accounting.observe(child);
                        let paths = if matches!(child.name.as_str(), "edit" | "write")
                            && !self.runs_in_environment(&child.name)
                        {
                            child.paths.clone()
                        } else {
                            Vec::new()
                        };
                        if let Some(trigger) = self.escalation_detector.observe_weighted(
                            &ToolObservation {
                                tool: child.name.as_str(),
                                paths,
                                is_error: child.is_error,
                            },
                            &self.shared.escalation,
                            accounted.weight,
                        ) {
                            self.propose_escalation(trigger, &child.name, &child.input, &id, None);
                        }
                        let limit = self.task.config.budget.max_identical_tool_call_repeats;
                        if self
                            .identical_calls
                            .observe_child(&child.name, &child.input, limit)
                            && repeated_child.is_none()
                        {
                            repeated_child = Some((
                                format!("{id}/{}", child.seq),
                                child.name.clone(),
                                child.input.clone(),
                            ));
                        }
                        if !child.is_error {
                            // The paths of an environment call name nothing on this machine.
                            let local = !self.runs_in_environment(&child.name);
                            if accounted.counts_as_read
                                && local
                                && let Some(path) = child.paths.first()
                            {
                                self.budget.read(path);
                            }
                            if child.name == "read" {
                                self.budget.mark_read_progress();
                            } else {
                                self.budget.mark_progress();
                            }
                            if local && matches!(child.name.as_str(), "read" | "edit" | "write") {
                                rule_targets.extend(child.paths.iter().cloned());
                            }
                        }
                    }
                    if observed && !result.is_error {
                        if name == "read"
                            && let Some(path) = rule_targets_for_call.first()
                        {
                            self.budget.read_result(path, &input, &result);
                        }
                        if name == "read" {
                            self.budget.mark_read_progress();
                        } else if !is_meta_op(&name) && children.is_empty() {
                            self.budget.mark_progress();
                        }
                    }
                    if observed && !result.is_error {
                        rule_targets.extend(rule_targets_for_call);
                    }
                    if observed
                        && !result.is_error
                        && name == "shell"
                        && !environment
                        && let Some(cwd) = input.get("cwd").and_then(Value::as_str)
                    {
                        shell_cwds.push(PathBuf::from(cwd));
                    }
                    // The cut-off commands a run_js result names are acknowledged when that
                    // result goes into the history: the model has then been told they may
                    // have partly run. Only what the tool itself recorded counts: the commands
                    // it named on its summary line, if the result still ends with that line.
                    // Text a program or a file name could fill is not looked at. A run that
                    // was stopped or cancelled, a failed task or an error in handling the
                    // output has no such record and leaves them unobserved, as does a command
                    // that could not be confirmed stopped.
                    if name == tools::tools::run_js::NAME {
                        let seqs = tools::tools::run_js::acknowledged_cut_off(&result);
                        if !seqs.is_empty() {
                            self.shared.executor.observe_child_shell_jobs(
                                &self.task.run_id.to_string(),
                                &id,
                                &seqs,
                            );
                        }
                    }
                    self.context.push_tool_result(id, result);
                    self.publish_message_count();
                }
                // Results are recorded first, so the model-facing history keeps the
                // run_js text; then nothing else runs.
                if let Some(error) = goal_usage_error {
                    self.finish_error(error);
                    return false;
                }
                if self.stop_for_run_js_unconfirmed() {
                    return false;
                }
                // A parked wait records an error to close the batch on Stop or
                // Cancel. That error must not replace the accepted interrupt
                // with a stall or budget failure after the results are saved.
                if let Some(kind) = self.interrupted() {
                    self.finish_interrupted(kind);
                    return false;
                }
                if let Some((id, name, input, error)) = stalled {
                    self.stop_identical_calls(&id, &name, &input, error, true);
                    return false;
                }
                if let Some((id, name, input)) = repeated_child.take() {
                    self.stop_identical_calls(&id, &name, &input, None, false);
                    return false;
                }
                // A completed parallel wave belongs to one assistant tool batch.
                // Preserve all its results before a token budget can stop the run.
                match self.publish_budget() {
                    crate::budget_tracker::BudgetDecision::Continue => {}
                    crate::budget_tracker::BudgetDecision::Exhausted(_) => return false,
                }
                #[cfg(test)]
                self.tool_mutation_hook(HookPoint::BeforeToolWaveExitValidation);
                let validation = self.validate_execution_mutation().await;
                if let Some(kind) = self.interrupted() {
                    self.finish_interrupted(kind);
                    return false;
                }
                if let Err(error) = validation {
                    self.finish_error(error.to_string());
                    return false;
                }
            }
        }
        let routed = self.route_rule_targets(rule_targets, shell_cwds);
        if !routed.project.is_empty()
            && let Some(session) = &mut self.rules_session
            && let Some(prepared) = rules::prepare_after_successful_tools(
                session,
                &routed.project,
                &self.project_rule_injections,
            )
        {
            self.context.push_generated_user(&prepared.text);
            self.project_rule_injections.commit(prepared);
            self.publish_message_count();
        }
        if !routed.allowed.is_empty() {
            self.append_allowed_instructions(routed.allowed);
        }
        true
    }

    fn propose_escalation(
        &mut self,
        trigger: event_bus::EscalationTrigger,
        name: &str,
        input: &Value,
        call_id: &str,
        error_class: Option<ToolErrorClass>,
    ) {
        let run_id = self.caller_run_id().to_string();
        if EscalationDetector::is_no_progress_trigger(&trigger) {
            self.shared.bus.emit(Event::new(DiagnosticEvent {
                source: "escalation_detector".into(),
                severity: DiagnosticSeverity::Warning,
                code: diagnostic_codes::NO_PROGRESS.into(),
                detail: crate::escalation::detector::no_progress_detail(
                    &trigger,
                    name,
                    input,
                    error_class,
                ),
                run_id: Some(run_id.clone()),
                thread_id: None,
                call_id: Some(call_id.to_owned()),
            }));
        }
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::EscalationProposed {
                run_id,
                trigger,
            }));
    }

    fn shared_call(&self, call: &BatchCall) -> bool {
        shares_wave(&self.shared.executor, &call.name)
    }
}

/// Paths of one call that select project rules once it succeeds: the `path` of
/// read, write, edit, grep and code_symbols, and every path an apply_patch input names, as
/// written and including move sources and deleted files.
fn call_rule_targets(name: &str, input: &Value) -> Vec<PathBuf> {
    match name {
        "read" | "write" | "edit" | "grep" | "code_symbols" => input
            .get("path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .into_iter()
            .collect(),
        "apply_patch" => input
            .get("input")
            .and_then(Value::as_str)
            .and_then(|patch| apply_patch::targets_raw(patch).ok())
            .map(|targets| targets.into_iter().map(|(raw, _)| raw).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Whether a call to `name` may run in one wave with its neighbors. File
/// writers, apply_patch included, and exclusive tools always run alone.
pub(super) fn shares_wave(executor: &tools::ToolExecutor, name: &str) -> bool {
    !is_meta_op(name)
        && !executor
            .tool_permissions(name)
            .is_some_and(|permissions| permissions.fs_write)
        && executor.tool_execution_mode(name) == ToolExecutionMode::Shared
}

/// 標準ツール定義を返す。
/// Web tools are filtered by role and the current Web tool switch.
pub(crate) fn standard_tool_specs(executor: &tools::ToolExecutor) -> Vec<ToolSpec> {
    let mut specs: Vec<_> = executor
        .tool_specs()
        .into_iter()
        .map(|spec| {
            let spec = ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: spec.name,
                description: spec.description,
                input_schema: spec.input_schema,
            };
            if executor.reads_null_as_omitted(&spec.name) {
                spec.with_codex_nullable_closed_mark()
            } else {
                spec
            }
        })
        .collect();
    specs.extend(META_OPS.iter().map(|name| crate::meta::tool_spec(name)));
    specs
}

/// Drops `inspect_artifact` unless the runtime has pages to open artifacts in,
/// so builds without CEF never offer it.
pub(crate) fn retain_backed_tools(specs: &mut Vec<ToolSpec>, artifact_pages: bool) {
    if !artifact_pages {
        specs.retain(|spec| spec.name != crate::artifacts::INSPECT_ARTIFACT);
    }
}

pub(crate) fn append_subagent_context_note(specs: &mut [ToolSpec], family: crate::ModelFamily) {
    if !matches!(
        family,
        crate::ModelFamily::Gpt | crate::ModelFamily::OpenAiReasoning
    ) {
        return;
    }
    for spec in specs {
        if spec.name == "delegate" {
            spec.description.push_str(crate::SUBAGENT_CONTEXT_NOTE);
        }
    }
}

/// モデルに見せるツール定義を決定する。
///
/// role の capability filter を適用した上で、skill レジストリが未接続の
/// ランタイムからは `skill_load` を除く。`skill_load` は capability 上
/// Orchestrator/Worker に許可されているが、レジストリなしでは呼び出しが
/// 必ず失敗するため、失敗前提の定義をモデルに見せない (model only sees
/// tools that can work)。子 run では Direct 専用の handoff_to_lane も除く。
pub(crate) fn visible_tool_specs(
    specs: Vec<ToolSpec>,
    policy: &ExecutionPolicy,
    skills_configured: bool,
    is_child: bool,
    web_tools_enabled: bool,
) -> Vec<ToolSpec> {
    policy
        .filter_tool_specs(specs)
        .into_iter()
        .filter(|spec| skills_configured || spec.name != "skill_load")
        .filter(|spec| !is_child || spec.name != "handoff_to_lane")
        .filter(|spec| {
            web_tools_enabled || !matches!(spec.name.as_str(), "web_search" | "web_fetch")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use agents::Role;

    use super::*;
    use crate::ExecutionPolicy;

    fn standard_tool_specs() -> Vec<ToolSpec> {
        let executor = tools::ToolExecutor::with_standard_tools(
            Arc::new(event_bus::EventBus::new(16)),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        )
        .with_web_tools()
        .unwrap();
        super::standard_tool_specs(&executor)
    }

    fn names(specs: &[ToolSpec]) -> Vec<&str> {
        specs.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn standard_tool_specs_preserve_read_and_edit_schemas() {
        // Given: the real standard tool schemas.
        use tools::Tool;
        let expected = [
            ("read", tools::Read.schema()),
            ("edit", tools::Edit.schema()),
            ("write", tools::Write.schema()),
            ("apply_patch", tools::ApplyPatch::new().schema()),
        ];

        // When: runtime builds the model-facing definitions.
        let specs = standard_tool_specs();

        // Then: every parameter schema reaches the model unchanged.
        for (name, schema) in expected {
            let spec = specs.iter().find(|spec| spec.name == name).unwrap();
            assert_eq!(spec.input_schema, schema);
        }
    }

    // Given: 標準ツール定義
    // When: standard_tool_specs を呼ぶ
    // Then: web_search と web_fetch の定義が含まれる
    #[test]
    fn standard_tool_specs_include_web_search_and_web_fetch() {
        let specs = standard_tool_specs();
        let tool_names = names(&specs);

        assert!(tool_names.contains(&"web_search"));
        assert!(tool_names.contains(&"web_fetch"));
    }

    // Given: WebResearcher のポリシーと skills 未設定
    // When: visible_tool_specs を呼ぶ
    // Then: web_search と web_fetch がモデルに見える
    #[test]
    fn visible_tool_specs_exposes_both_web_tools_for_web_researcher() {
        let policy = ExecutionPolicy::for_role(Role::WebResearcher);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, true);
        let tool_names = names(&specs);

        assert!(tool_names.contains(&"web_search"));
        assert!(tool_names.contains(&"web_fetch"));
    }

    // Given: Orchestrator のポリシーと skills 未設定
    // When: visible_tool_specs を呼ぶ
    // Then: web_fetch のみがモデルに見える
    #[test]
    fn visible_tool_specs_exposes_only_web_fetch_for_orchestrator() {
        let policy = ExecutionPolicy::for_role(Role::Orchestrator);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, true);
        let tool_names = names(&specs);

        assert!(tool_names.contains(&"web_fetch"));
        assert!(!tool_names.contains(&"web_search"));
    }

    // Given: Explorer、Worker、Reviewer のポリシーと skills 未設定
    // When: 各ロールで visible_tool_specs を呼ぶ
    // Then: web_search と web_fetch はモデルに見えない
    #[test]
    fn visible_tool_specs_hides_web_tools_for_explorer_worker_reviewer() {
        for role in [Role::Explorer, Role::Worker, Role::Reviewer] {
            let policy = ExecutionPolicy::for_role(role);

            let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, true);
            let tool_names = names(&specs);

            assert!(!tool_names.contains(&"web_search"));
            assert!(!tool_names.contains(&"web_fetch"));
        }
    }

    #[test]
    fn visible_tool_specs_exposes_conversation_web_tools_only_when_enabled() {
        let policy = ExecutionPolicy::for_role(Role::Worker).for_run_config(
            &crate::RunConfig {
                conversation: true,
                category: Some("conversation".into()),
                ..Default::default()
            },
            true,
        );
        for enabled in [true, false] {
            let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, enabled);
            let tool_names = names(&specs);
            assert_eq!(tool_names.contains(&"web_search"), enabled);
            assert_eq!(tool_names.contains(&"web_fetch"), enabled);
            for tool in [
                "read",
                "write",
                "edit",
                "apply_patch",
                "shell",
                "grep",
                "git_diff",
            ] {
                assert!(tool_names.contains(&tool), "worker baseline keeps {tool}");
            }
            assert!(!tool_names.contains(&"delegate"));
        }
    }

    // Given: Worker のポリシー (skill_load は capability 内) と skills 設定あり
    // When: visible_tool_specs を呼ぶ
    // Then: skill_load はモデルに見せる定義に残る
    #[test]
    fn visible_tool_specs_keeps_skill_load_for_worker_when_skills_configured() {
        let policy = ExecutionPolicy::for_role(Role::Worker);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, true, false, true);

        assert!(names(&specs).contains(&"skill_load"));
    }

    // Given: Worker のポリシー
    // When: visible_tool_specs を呼ぶ
    // Then: handoff_to_lane がモデルに見える
    #[test]
    fn visible_tool_specs_exposes_escalate_for_worker() {
        let policy = ExecutionPolicy::for_role(Role::Worker);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, true);

        assert!(names(&specs).contains(&"handoff_to_lane"));
    }

    // A child Worker cannot hand off into another Orchestrator root.
    #[test]
    fn visible_tool_specs_hides_escalate_for_child_worker() {
        let policy = ExecutionPolicy::for_role(Role::Worker);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, false, true, true);

        assert!(!names(&specs).contains(&"handoff_to_lane"));
        assert!(names(&specs).contains(&"shell"));
    }

    // Given: Worker のポリシーと skills 未設定
    // When: visible_tool_specs を呼ぶ
    // Then: skill_load は除去され、capability 内の通常ツールは保持される
    #[test]
    fn visible_tool_specs_drops_skill_load_for_worker_when_skills_not_configured() {
        let policy = ExecutionPolicy::for_role(Role::Worker);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, true);

        assert!(!names(&specs).contains(&"skill_load"));
        assert!(names(&specs).contains(&"edit"));
        assert!(names(&specs).contains(&"write"));
        assert!(names(&specs).contains(&"apply_patch"));
    }

    // Given: the standard tools and every role's policy
    // When: visible_tool_specs builds each role's definitions
    // Then: apply_patch is shown exactly where edit and write are, to the Worker
    #[test]
    fn visible_tool_specs_expose_apply_patch_only_with_edit_and_write() {
        for role in [
            Role::Orchestrator,
            Role::Explorer,
            Role::Worker,
            Role::Reviewer,
            Role::WebResearcher,
            Role::Planner,
            Role::Advisor,
            Role::MultimodalLooker,
            Role::Evaluator,
        ] {
            let policy = ExecutionPolicy::for_role(role);
            let specs = visible_tool_specs(standard_tool_specs(), &policy, true, false, true);
            let tool_names = names(&specs);
            assert_eq!(
                tool_names.contains(&"apply_patch"),
                tool_names.contains(&"edit") && tool_names.contains(&"write"),
                "{}",
                role.name()
            );
            assert_eq!(
                tool_names.contains(&"apply_patch"),
                role == Role::Worker,
                "{}",
                role.name()
            );
        }
    }

    // Given: calls to file tools, an apply_patch that adds, updates, moves and
    //        deletes, an unparseable patch and a shell command
    // When: their rule targets are collected
    // Then: file tools give their path, the patch gives every path as written,
    //       and the others give none
    #[test]
    fn rule_targets_cover_every_path_a_patch_names() {
        let patch = "\
*** Begin Patch
*** Add File: docs/new.md
+x
*** Update File: src/lib.rs
@@
-a
+b
*** Update File: src/old.rs
*** Move to: src/new.rs
@@
-a
+b
*** Delete File: ./src/gone.rs
*** End Patch";
        assert_eq!(
            call_rule_targets("apply_patch", &serde_json::json!({ "input": patch })),
            [
                "docs/new.md",
                "src/lib.rs",
                "src/old.rs",
                "src/new.rs",
                "./src/gone.rs",
            ]
            .map(PathBuf::from)
        );
        for name in ["read", "write", "edit", "grep", "code_symbols"] {
            assert_eq!(
                call_rule_targets(name, &serde_json::json!({ "path": "src/lib.rs" })),
                [PathBuf::from("src/lib.rs")],
                "{name}"
            );
        }
        for (name, input) in [
            ("apply_patch", serde_json::json!({ "input": "garbage" })),
            ("apply_patch", serde_json::json!({ "path": "src/lib.rs" })),
            ("shell", serde_json::json!({ "command": "cat src/lib.rs" })),
            ("read", serde_json::json!({})),
        ] {
            assert!(call_rule_targets(name, &input).is_empty(), "{name} {input}");
        }
    }

    // Given: the standard tools
    // When: deciding which calls may share a parallel wave
    // Then: read-only shared tools may, while apply_patch, like every file
    //       writer, runs alone
    #[test]
    fn apply_patch_never_shares_a_wave() {
        let executor = tools::ToolExecutor::with_standard_tools(
            Arc::new(event_bus::EventBus::new(16)),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        );
        for (name, shared) in [
            ("read", true),
            ("grep", true),
            ("code_symbols", true),
            ("apply_patch", false),
            ("edit", false),
            ("write", false),
            ("shell", false),
            ("finish", false),
        ] {
            assert_eq!(shares_wave(&executor, name), shared, "{name}");
        }
    }

    // Given: every role's policy over the full standard + meta tool definitions
    // When: visible_tool_specs builds what the model sees
    // Then: Explorer and WebResearcher see ask_user and none of the other common tools, while
    //       every other role still sees all of them
    #[test]
    fn visible_tool_specs_omit_common_tools_only_for_explorer_and_web_researcher() {
        for role in [
            Role::Orchestrator,
            Role::Explorer,
            Role::Worker,
            Role::Reviewer,
            Role::WebResearcher,
            Role::Planner,
            Role::Advisor,
            Role::MultimodalLooker,
            Role::Evaluator,
        ] {
            let policy = ExecutionPolicy::for_role(role);
            let specs = visible_tool_specs(standard_tool_specs(), &policy, true, false, true);
            let tool_names = names(&specs);
            let investigator = matches!(role, Role::Explorer | Role::WebResearcher);
            for tool in agents::COMMON_TOOLS {
                let withheld = investigator && tool != "ask_user";
                assert_eq!(
                    tool_names.contains(&tool),
                    !withheld,
                    "{} {tool}",
                    role.name()
                );
            }
        }
    }

    // Given: Explorer のポリシー (skill_load は capability 外) と skills 設定あり
    // When: visible_tool_specs を呼ぶ
    // Then: capability filter により skill_load は除去される
    #[test]
    fn visible_tool_specs_drops_skill_load_for_explorer_even_when_skills_configured() {
        let policy = ExecutionPolicy::for_role(Role::Explorer);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, true, false, true);

        assert!(!names(&specs).contains(&"skill_load"));
    }

    // Given: Orchestrator のポリシー (skill_load は capability 内) と skills 設定あり
    // When: visible_tool_specs を呼ぶ
    // Then: skill_load はモデルに見せる定義に残る
    #[test]
    fn visible_tool_specs_keeps_skill_load_for_orchestrator_when_skills_configured() {
        let policy = ExecutionPolicy::for_role(Role::Orchestrator);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, true, false, true);

        assert!(names(&specs).contains(&"skill_load"));
    }

    #[test]
    fn visible_tool_specs_hides_web_tools_when_disabled() {
        let policy = ExecutionPolicy::for_role(Role::WebResearcher);
        let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, false);
        let tool_names = names(&specs);
        assert!(!tool_names.contains(&"web_search"));
        assert!(!tool_names.contains(&"web_fetch"));
    }

    // Given: Orchestrator のポリシーと skills 未設定
    // When: visible_tool_specs を呼ぶ
    // Then: capability 内でも skill_load は除去される
    #[test]
    fn visible_tool_specs_drops_skill_load_for_orchestrator_when_skills_not_configured() {
        let policy = ExecutionPolicy::for_role(Role::Orchestrator);

        let specs = visible_tool_specs(standard_tool_specs(), &policy, false, false, true);

        assert!(!names(&specs).contains(&"skill_load"));
    }

    // Given: GPT-family モデル
    // When: delegate 系のツール定義を組み立てる
    // Then: subagent context note が含まれる
    #[test]
    fn delegate_specs_include_context_note_for_gpt_family() {
        for family in [crate::ModelFamily::Gpt, crate::ModelFamily::OpenAiReasoning] {
            let mut specs = standard_tool_specs();
            append_subagent_context_note(&mut specs, family);

            let spec = specs.iter().find(|spec| spec.name == "delegate").unwrap();
            assert!(spec.description.contains(crate::SUBAGENT_CONTEXT_NOTE));
        }
    }

    // Given: Claude と Kimi モデル
    // When: delegate 系のツール定義を組み立てる
    // Then: subagent context note は含まれない
    #[test]
    fn delegate_specs_exclude_context_note_for_non_gpt_families() {
        for family in [crate::ModelFamily::Claude, crate::ModelFamily::Kimi] {
            let mut specs = standard_tool_specs();
            append_subagent_context_note(&mut specs, family);

            let spec = specs.iter().find(|spec| spec.name == "delegate").unwrap();
            assert!(!spec.description.contains(crate::SUBAGENT_CONTEXT_NOTE));
        }
    }
}
