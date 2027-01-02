//! Old wait catalog -> unified wait is a tool-only, one-request cache boundary.
//! All five affected old ToolSpecs are copied unchanged from mixed.intent.json,
//! produced by main 2eec1163e225272b2722f4796d1522fce758bfa0 (wait-fixtures/README).
//! Only catalog selection is emulated: request encoding, HTTP, input-derived cache,
//! checkpoint capture, handoff evidence and recovery activation remain production paths.
//! The retired call intentionally receives an error from the current runtime: this
//! test protects sent history, not old handler execution (covered by recovery fixtures).
use super::*;
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{AgentInvocationContext, RuntimeError};
use std::sync::Mutex;
use storage::recovery::restart::tools::RestartToolsEvidence;

#[derive(Default)]
pub(super) struct PredecessorCatalog {
    pub successor_tools: Mutex<Vec<ToolSpec>>,
    pub plan: bool,
    pub output_attachments: bool,
    pub review_of: bool,
    pub plan_review_verdict: bool,
    pub question_listing: bool,
    pub ask_user: bool,
    /// The previous build's `ask_user`, without `refs` and `supersedes`.
    pub ask_user_refs: bool,
    pub lane_send: bool,
    pub lane_revisions: bool,
    pub planner_delegate: bool,
    pub lane_answer: bool,
    pub lane_close: bool,
    /// The previous build's `lane_report`, whose `artifact_refs` were strings.
    pub lane_report_refs: bool,
    /// The previous build's `lane_report`, whose description did not count sizes in bytes.
    pub lane_report_bytes: bool,
    pub lane_detach: bool,
    pub candidate_send: bool,
    /// The previous build's `delegate` before the `module-fix` category, for this model family.
    pub module_fix: Option<crate::module_fix_delegate_fixture::Effective>,
    /// The previous build's `delegate` before a call without `plan_task_id` stopped creating a leaf.
    pub plan_omit: Option<crate::module_fix_delegate_fixture::Effective>,
    pub lane_list_closed: bool,
    pub reminder_tools: bool,
    /// Besides the reminder tools, the old build also lacked `history_read`, which no role
    /// grant of this change explains.
    pub reminder_tools_unnamed: bool,
    /// The predecessor differs only by a role grant, not by the independent Codex schema mark.
    pub isolate_role_grants: bool,
    pub reminder_recurrence: bool,
    pub categories: bool,
    pub wait_liveness: bool,
    pub wait_union: bool,
    pub child_completion: bool,
    pub evaluation_wait: bool,
    pub code_symbols: bool,
    pub apply_patch_description: bool,
    pub apply_patch_description_override: bool,
    pub shell_poll: bool,
    pub shell_wake: bool,
    pub evaluator_start_description: bool,
    /// The build before `eval_start` told of `[eval_candidate]`.
    pub evaluator_start_candidate: bool,
    pub evaluator_report: bool,
    pub plan_description: bool,
    pub plan_link: bool,
    pub lane_open_plan_link: bool,
    pub investigator_common_tools: bool,
    pub investigator_unnamed_removal: bool,
    pub donor: Mutex<Vec<ToolSpec>>,
    pub codex_nullable: bool,
    /// The build before video reading: it never declared the tool nor projected the history.
    pub video: bool,
    /// Changes nothing: keeps the catalog each run was offered first, by run ID.
    pub record_only: bool,
    pub recorded: Mutex<std::collections::BTreeMap<String, Vec<ToolSpec>>>,
}
impl PredecessorCatalog {
    fn offered(
        &self,
        invocation: &AgentInvocationContext,
        successor: &[ToolSpec],
    ) -> Vec<ToolSpec> {
        if !self.record_only {
            return self.tools(successor);
        }
        self.recorded
            .lock()
            .unwrap()
            .entry(invocation.run_id.clone())
            .or_insert_with(|| successor.to_vec());
        successor.to_vec()
    }
    fn invocation(&self, invocation: &AgentInvocationContext) -> AgentInvocationContext {
        let mut invocation = invocation.clone();
        if self.video {
            invocation.video_history = providers::message::video::HistoryVideo::Unavailable;
        }
        invocation
    }
    /// What the build before this change offered: the same catalog without the Codex mark.
    fn tools(&self, successor: &[ToolSpec]) -> Vec<ToolSpec> {
        // The build before video reading differed from this one only in that.
        if self.video {
            *self.successor_tools.lock().unwrap() = successor.to_vec();
            return successor.to_vec();
        }
        // This fixture isolates role grants, not the independent Codex schema update.
        if self.investigator_common_tools || self.isolate_role_grants {
            return self.catalog_before_the_mark(successor);
        }
        // The build before this change already marked its tools; only a description differs.
        if self.lane_answer
            || self.lane_close
            || self.lane_report_refs
            || self.lane_report_bytes
            || self.ask_user_refs
            || self.lane_detach
            || self.candidate_send
            || self.evaluator_start_candidate
            || self.module_fix.is_some()
            || self.plan_omit.is_some()
        {
            return self.catalog_before_the_mark(successor);
        }
        super::nullable_oracle::predecessor(self.catalog_before_the_mark(successor))
    }
    fn catalog_before_the_mark(&self, successor: &[ToolSpec]) -> Vec<ToolSpec> {
        *self.successor_tools.lock().unwrap() = successor.to_vec();
        if self.investigator_common_tools {
            return super::investigator_catalog::old_tools(
                successor,
                &self.donor,
                self.investigator_unnamed_removal,
            );
        }
        if self.codex_nullable {
            return super::codex_nullable_optionals::old_tools(successor);
        }
        if self.code_symbols {
            return super::code_symbols::old_tools(successor);
        }
        if self.lane_open_plan_link {
            return super::lane_open_plan_link::old_tools(successor);
        }
        if self.plan_link {
            return super::plan_link_tools::old_tools(successor);
        }
        if self.plan_description {
            return super::plan_description::old_tools(successor);
        }
        if self.evaluator_start_description {
            return super::evaluator_start_description::old_tools(successor);
        }
        if self.evaluator_start_candidate {
            return crate::evaluator_start_candidate_fixture::old_tools(successor);
        }
        if self.evaluator_report {
            return super::evaluator_report::old_tools(successor);
        }
        if self.shell_wake {
            return super::shell_poll_schema::old_wake_tools(successor);
        }
        if self.shell_poll {
            return super::shell_poll_schema::old_tools(successor);
        }
        if self.apply_patch_description {
            let mut old = successor.to_vec();
            let patch = old
                .iter_mut()
                .find(|tool| tool.name == "apply_patch")
                .unwrap_or_else(|| {
                    panic!(
                        "apply_patch missing from successor catalog: {:?}",
                        successor.iter().map(|tool| &tool.name).collect::<Vec<_>>()
                    )
                });
            patch.description = super::apply_patch_description::predecessor_tool_description(
                self.apply_patch_description_override,
            )
            .into();
            patch.description_overridden = false;
            return old;
        }
        if self.evaluation_wait {
            return super::evaluation_wait::old_tools(successor);
        }
        if self.child_completion {
            return super::child_completion::old_tools(successor);
        }
        if self.wait_union {
            return super::wait_union::old_tools(successor);
        }
        if self.wait_liveness {
            return super::wait_liveness::old_tools(successor);
        }
        if self.lane_send {
            return super::lane_send_schema::old_tools(successor);
        }
        if self.lane_list_closed {
            return super::lane_list_closed_schema::old_tools(successor);
        }
        if self.reminder_tools {
            let old = super::reminder_tools_schema::old_tools(successor);
            return if self.reminder_tools_unnamed {
                old.into_iter()
                    .filter(|tool| tool.name != "history_read")
                    .collect()
            } else {
                old
            };
        }
        if self.reminder_recurrence {
            return super::reminder_recurrence_schema::old_tools(successor);
        }
        if self.planner_delegate {
            return super::planner_delegate_description::old_tools(successor);
        }
        if self.lane_answer {
            return super::lane_answer_description::old_tools(successor);
        }
        if self.lane_close {
            return super::lane_close_archive_description::old_tools(successor);
        }
        if self.ask_user_refs {
            return super::ask_user_refs::old_tools(successor);
        }
        if self.lane_report_bytes {
            return super::lane_report_bytes::old_tools(successor);
        }
        if self.lane_report_refs {
            return super::lane_report_refs::old_tools(successor);
        }
        if self.lane_detach {
            return super::lane_detach_description::old_tools(successor);
        }
        if self.candidate_send {
            return super::candidate_send_description::old_tools(successor);
        }
        if let Some(family) = self.module_fix {
            return crate::module_fix_delegate_fixture::old_effective(successor, family);
        }
        if let Some(family) = self.plan_omit {
            return crate::module_fix_delegate_fixture::plan_omit::old_effective(successor, family);
        }
        if self.lane_revisions {
            return super::lane_revision_description::old_tools(successor);
        }
        if self.categories {
            return super::category_schema::old_tools(successor);
        }
        if self.ask_user {
            return super::ask_user_schema::old_tools(successor);
        }
        if self.question_listing {
            return super::question_listing_schema::old_tools(successor);
        }
        if self.review_of {
            return super::review_of_schema::old_tools(successor);
        }
        if self.plan_review_verdict {
            return super::plan_review_verdict_schema::old_tools(successor);
        }
        if self.output_attachments {
            return super::output_attachment_schema::old_tools(successor);
        }
        if self.plan {
            return super::plan_schema::old_tools(successor);
        }
        old_tools(successor)
    }
}

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-wait-tools.json");
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut tools = successor.to_vec();
    for tool in &mut tools {
        if let Some(predecessor) = old.iter().find(|old| old.name == tool.name) {
            *tool = predecessor.clone();
        }
    }
    tools.push(
        old.into_iter()
            .find(|tool| tool.name == "wait_reply")
            .unwrap(),
    );
    tools
}

pub(super) struct PredecessorModel {
    pub inner: Arc<dyn AgentModel>,
    pub catalog: Arc<PredecessorCatalog>,
}
#[async_trait::async_trait]
impl AgentModel for PredecessorModel {
    fn narrows_edit_tools(&self) -> bool {
        self.inner.narrows_edit_tools()
    }
    fn edit_tool_for_run(
        &self,
        run: &str,
        role: Role,
        category: Option<&str>,
    ) -> Option<config::EditToolConfig> {
        self.inner.edit_tool_for_run(run, role, category)
    }
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.inner
            .complete(
                &self.catalog.invocation(invocation),
                role,
                messages,
                &self.catalog.offered(invocation, tools),
            )
            .await
    }
    async fn complete_streaming(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &EventBus,
    ) -> Result<ChatResponse, RuntimeError> {
        self.inner
            .complete_streaming(
                &self.catalog.invocation(invocation),
                role,
                messages,
                &self.catalog.offered(invocation, tools),
                bus,
            )
            .await
    }
    fn tool_description_identity(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Result<Option<routing::ResolvedRoute>, RuntimeError> {
        self.inner.tool_description_identity(invocation, role)
    }
    fn selected_model(&self, role: Role, category: Option<&str>) -> String {
        self.inner.selected_model(role, category)
    }
    fn selected_model_for_run(&self, run: &str, role: Role, category: Option<&str>) -> String {
        self.inner.selected_model_for_run(run, role, category)
    }
    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.inner.checkpoint_provider_input(run)
    }
    fn route_pins(&self, run: &str) -> Vec<runtime::RoutePinRecord> {
        self.inner.route_pins(run)
    }
}

#[tokio::test]
async fn chat_planned_wait_schema_change_from_the_same_build_is_refused() {
    check(Wire::ChatCompletions).await;
}
#[tokio::test]
async fn responses_planned_wait_schema_change_from_the_same_build_is_refused() {
    check(Wire::Responses).await;
}
#[tokio::test]
async fn codex_planned_wait_schema_change_from_the_same_build_is_refused() {
    check(Wire::Codex).await;
}
async fn check(wire: Wire) {
    recover_case(false, true, false, false, wire, SchemaCase::Wait).await;
}

pub(super) fn assert_evidence(e: &RestartToolsEvidence) {
    assert!(e.boundary);
    assert_ne!(e.old_build, e.new_build);
    assert_ne!(e.old_catalog_fingerprint, e.new_catalog_fingerprint);
    assert_ne!(e.old_effective_fingerprint, e.new_effective_fingerprint);
    assert_eq!(e.old.stable_context, e.new.stable_context);
}

/// Independent protocol projection: never use the production encoder or sort the
/// captured request. The protocol's declared name order is part of the assertion.
/// What the Chat Completions wire sends: the schema without the top-level combinators OpenAI rejects.
fn chat_parameters(schema: &Value) -> Value {
    let mut schema = schema.clone();
    if let Some(object) = schema.as_object_mut() {
        for keyword in ["oneOf", "allOf", "anyOf", "not"] {
            object.remove(keyword);
        }
    }
    schema
}

pub(super) fn wire_tools(wire: Wire, tools: &[ToolSpec]) -> Value {
    let mut ordered = tools.iter().collect::<Vec<_>>();
    ordered.sort_by(|a, b| a.name.cmp(&b.name));
    Value::Array(
        ordered
            .into_iter()
            .map(|tool| match wire {
                Wire::ChatCompletions => json!({"type":"function", "function":{
            "name":tool.name, "description":tool.description, "parameters":chat_parameters(&tool.input_schema)}}),
                Wire::Responses => json!({"type":"function", "name":tool.name,
            "description":tool.description, "parameters":tool.input_schema, "strict":false}),
                Wire::Codex => json!({"type":"function", "name":tool.name,
                "description":tool.description, "parameters":if tool.codex_nullable_closed_v1 {
                    super::nullable_oracle::project(&tool.input_schema)
                } else {
                    tool.input_schema.clone()
                }}),
            })
            .collect(),
    )
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    let before = &requests[boundary - 1];
    let after = &requests[boundary];
    assert_eq!(before["tools"], wire_tools(wire, old));
    assert_eq!(after["tools"], wire_tools(wire, new));
    // Only the expectation carries the mark the current build gives these tools.
    let mut old = super::nullable_oracle::expected_all(old);
    // The note on a root's `send` came later; it is proven against its own predecessor.
    super::candidate_send_description::take_rewritten(&mut old);
    let old = &old;
    let old_wait = old.iter().find(|tool| tool.name == "wait").unwrap();
    let new_wait = new.iter().find(|tool| tool.name == "wait").unwrap();
    assert_ne!(old_wait.input_schema, new_wait.input_schema);
    assert!(old.iter().any(|tool| tool.name == "wait_reply"));
    assert!(!new.iter().any(|tool| tool.name == "wait_reply"));
    // Reproduce the complete old -> new catalog delta, including descriptions.
    for name in ["run_output", "inbox"] {
        let before = old.iter().find(|tool| tool.name == name).unwrap();
        let after = new.iter().find(|tool| tool.name == name).unwrap();
        assert_ne!(before.description, after.description);
        assert_eq!(before.input_schema, after.input_schema);
    }
    let before_send = old.iter().find(|tool| tool.name == "send").unwrap();
    let after_send = new.iter().find(|tool| tool.name == "send").unwrap();
    assert_ne!(before_send.input_schema, after_send.input_schema);
    let mut normalized_send = after_send.clone();
    normalized_send.input_schema["properties"]["reply_to"]["description"] =
        before_send.input_schema["properties"]["reply_to"]["description"].clone();
    assert_eq!(&normalized_send, before_send);
    // All unrelated definitions and their relative order must survive; this is
    // stronger than checking tool-name membership.
    let unrelated = |tools: &[ToolSpec]| {
        tools
            .iter()
            .filter(|tool| {
                !["wait", "wait_reply", "run_output", "inbox", "send"].contains(&tool.name.as_str())
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(unrelated(old), unrelated(new));
    for pair in requests[..boundary].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let prefix = before[history].as_array().unwrap();
    for request in &requests[boundary..] {
        assert_eq!(
            &request[history].as_array().unwrap()[..prefix.len()],
            prefix
        );
        // Prefix equality includes exact function argument/output strings, not
        // just their parsed JSON meaning. Renaming or reformatting them fails.
        let stable = |v: &Value| {
            let mut v = v.as_object().unwrap().clone();
            v.remove("tools");
            v.remove(history);
            v
        };
        assert_eq!(stable(before), stable(request));
    }
    if matches!(wire, Wire::ChatCompletions) {
        let call = prefix
            .iter()
            .find_map(|m| {
                m["tool_calls"]
                    .as_array()?
                    .iter()
                    .find(|c| c["id"] == "legacy-wait-reply")
            })
            .unwrap();
        assert_eq!(call["function"]["name"], "wait_reply");
        assert_eq!(
            serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap()).unwrap(),
            json!({"message_id":"msg-old", "timeout_ms":0})
        );
        assert_eq!(
            prefix
                .iter()
                .filter(|m| m["role"] == "tool" && m["tool_call_id"] == "legacy-wait-reply")
                .count(),
            1
        );
    } else {
        let call = prefix
            .iter()
            .find(|m| m["type"] == "function_call" && m["call_id"] == "legacy-wait-reply")
            .unwrap();
        assert_eq!(call["name"], "wait_reply");
        assert_eq!(
            serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
            json!({"message_id":"msg-old", "timeout_ms":0})
        );
        assert_eq!(
            prefix
                .iter()
                .filter(
                    |m| m["type"] == "function_call_output" && m["call_id"] == "legacy-wait-reply"
                )
                .count(),
            1
        );
    }
    assert_append_only(wire.protocol(), after, &requests[boundary + 1]).unwrap();
}

/// Applies to a recorded Chat Completions `tools` array what the current wire does to each
/// definition: the top-level combinators OpenAI rejects are not sent.
pub(super) fn strip_chat_combinators(wire: Wire, tools: &mut Value) {
    if !matches!(wire, Wire::ChatCompletions) {
        return;
    }
    for tool in tools.as_array_mut().unwrap() {
        let parameters = tool["function"]["parameters"].take();
        tool["function"]["parameters"] = chat_parameters(&parameters);
    }
}
