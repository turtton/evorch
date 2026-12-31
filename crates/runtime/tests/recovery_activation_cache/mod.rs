//! Real RoutedModel + HTTP recovery, independently checking the recorded wire prefix.
use super::*;
use runtime::quiesce::{RecoveryRecipe, ResumePolicy};
use runtime::{AgentModel, CurrentRecoveryAuthority};
use std::collections::BTreeMap;

mod apply_patch_description;
mod ask_user_catalogs;
mod ask_user_refs;
mod ask_user_schema;

/// See [`ask_user_refs::take_current`].
pub(super) fn take_current_ask_user(wire: Wire, tools: &mut Value) {
    ask_user_refs::take_current(wire, tools);
}

/// See [`ask_user_schema::put_back_predecessor_wire`].
pub(super) fn question_tools_put_back(wire: Wire, tools: &mut Value) -> Value {
    ask_user_schema::put_back_predecessor_wire(wire, tools)
}

mod candidate_send_description;
mod category_schema;
mod child_completion;
mod code_symbols;
mod codex_null_wait_resume;
mod codex_nullable_optionals;
mod codex_nullable_record;
#[cfg(target_os = "linux")]
mod cold_chat;
#[cfg(target_os = "linux")]
mod cold_reviewer;
mod decision_ledger_preset;
mod delegate_plan_omit;
mod evaluation_wait;
mod evaluator_report;
mod evaluator_start_description;
mod investigator_catalog;
mod lane_answer_description;
mod lane_brief_description;
mod lane_close_archive_description;
mod lane_detach_description;
mod lane_list_closed_schema;
mod lane_open_plan_link;
mod lane_report_bytes;
mod lane_report_refs;
mod lane_revision_description;
mod lane_send_schema;
mod module_fix_category;
mod nullable_oracle;
mod output_attachment_schema;
mod plan_description;
mod plan_link_tools;
mod plan_reminder_due;
mod plan_review_verdict_schema;
mod plan_schema;
mod planner_delegate_description;
mod planner_scratch;
mod question_listing_schema;
#[cfg(target_os = "linux")]
mod quota_hold;
mod reasoning_replay;
mod reminder_recurrence_schema;
mod reminder_tools_schema;
mod reminder_worker_grant;
mod review_of_schema;
mod run_js_settings;
mod shell_poll_schema;
mod team_removal;
mod video;
mod wait_liveness;
mod wait_schema;
mod wait_union;
mod web_tools_settings;

#[derive(Clone, Copy)]
enum SchemaCase {
    None,
    Wait,
    WaitLiveness,
    WaitLivenessUnchanged,
    WaitUnion,
    ChildCompletion,
    ChildCompletionUnchanged,
    EvaluationWait,
    EvaluationWaitUnchanged,
    /// The Evaluator's catalog, where `eval_start` and `eval_report` change with `wait`.
    EvaluationWaitEvaluator,
    EvaluationWaitEvaluatorUnchanged,
    EvaluatorReport,
    EvaluatorReportUnchanged,
    Plan,
    PlanUnchanged,
    PlanRetry,
    OutputAttachments,
    OutputAttachmentsUnchanged,
    ReviewOf,
    ReviewOfUnchanged,
    PlanReviewVerdict,
    PlanReviewVerdictUnchanged,
    QuestionListing,
    AskUser,
    AskUserUnchanged,
    /// The catalog of a lane root, which has `lane_forward_question` and not the lead's lane tools.
    AskUserLaneRoot,
    AskUserLaneRootUnchanged,
    QuestionListingUnchanged,
    LaneSend,
    LaneSendUnchanged,
    LaneRevisions,
    LaneRevisionsUnchanged,
    /// The `delegate` description of the Planner branch changed (#1550).
    PlannerDelegate,
    PlannerDelegateUnchanged,
    /// The lane lead's `lane_answer` description changed (#1641).
    LaneAnswer,
    LaneAnswerUnchanged,
    /// The lane lead's `lane_close` description changed: an explicit close starts a grace period.
    LaneClose,
    LaneCloseUnchanged,
    /// The lane lead's `lane_detach` description changed: a person can move a lane to another lead.
    LaneDetach,
    LaneDetachUnchanged,
    /// The `send` of a conversation root gained the Discord candidate note (ADR 0049, P5/P6).
    CandidateSend,
    CandidateSendUnchanged,
    /// The Worker branch of `delegate` gained the `module-fix` category.
    ModuleFix,
    /// The same on a GPT-family model, whose `delegate` also carries the subagent context note.
    ModuleFixGpt,
    /// The same on the catalog of a lane root.
    ModuleFixLaneRoot,
    ModuleFixUnchanged,
    /// A `delegate` without `plan_task_id` stopped creating a plan leaf: two strings of `delegate` changed.
    PlanOmit,
    /// The same on a GPT-family model, whose `delegate` also carries the subagent context note.
    PlanOmitGpt,
    /// The same on the catalog of a lane root.
    PlanOmitLaneRoot,
    PlanOmitUnchanged,
    /// `ask_user` gained `refs` and `supersedes`, on a conversation root.
    AskUserRefs,
    /// The same on the catalog of a lane root.
    AskUserRefsLane,
    AskUserRefsUnchanged,
    /// The `lane_report` of a lane root took typed `artifact_refs` instead of strings.
    LaneReportRefs,
    LaneReportRefsUnchanged,
    /// The `lane_report` of a lane root got a description that counts sizes in UTF-8 bytes.
    LaneReportBytes,
    LaneListClosed,
    Categories,
    CategoriesUnchanged,
    ApplyPatchDescription,
    ApplyPatchDescriptionUnchanged,
    ShellPoll,
    ShellWake,
    PlanDescription,
    /// The plan-description boundary of a root whose plan reminder is already due when it
    /// is restored.
    PlanReminderDue,
    PlanLink,
    CodeSymbols,
    CodeSymbolsUnchanged,
    LaneOpenPlanLink,
    /// The Codex tool schemas of this build are strict compatible; the predecessor's were not.
    CodexNullable,
    CodexNullableLite,
    /// A Chat Completions reasoning with a recorded replay decision crosses a planned handoff.
    ReasoningReplay,
}

std::thread_local! {
    /// The in-flight request registry the next routed model of this test thread counts in, when
    /// a test needs to reach it (quota stops). Otherwise each model builds its own.
    static CAPACITY: std::cell::RefCell<Option<runtime::ProviderCapacity>> =
        const { std::cell::RefCell::new(None) };
}

std::thread_local! {
    /// Whether the next process of this test thread runs on a `SwitchableModel` (a model that a
    /// reload replaces), and the one it ran on with the bus it was composed over.
    static LIVE_WANTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LIVE_MODEL: std::cell::RefCell<Option<(runtime::compose::SwitchableModel, Arc<EventBus>)>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn settings(h: &Harness) -> Config {
    let root = h._directory.path();
    let mut current = Config::load(&LoadOptions {
        project_dir: Some(root.into()),
        user_config_dir: Some(root.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    current.agents.worker.base.generation.temperature = Some(0.25);
    current.agents.worker.base.generation.max_tokens = Some(321);
    current
        .providers
        .insert("fallback".into(), current.providers["local"].clone());
    current
        .routing
        .routes
        .get_mut("worker")
        .unwrap()
        .push(config::RouteCandidateConfig {
            profile: "fallback".into(),
            model: None,
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        });
    current
        .routing
        .routes
        .get_mut("orchestrator")
        .unwrap()
        .push(config::RouteCandidateConfig {
            profile: "fallback".into(),
            model: None,
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        });
    current.agents.orchestrator.generation.temperature = Some(0.25);
    current.agents.orchestrator.generation.max_tokens = Some(321);
    current.agents.roles.planner.generation.temperature = Some(0.25);
    current.agents.roles.planner.generation.max_tokens = Some(321);
    super::model_tool_descriptions_cache::configure(&mut current);
    current
}

pub(super) fn process_with_read(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    read: Arc<dyn Tool>,
) -> (AgentRuntime, Arc<dyn AgentModel>, EventReceiver) {
    process_with_catalog(h, current, storage, config, read, None)
}

fn process_with_catalog(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    read: Arc<dyn Tool>,
    predecessor: Option<Arc<wait_schema::PredecessorCatalog>>,
) -> (AgentRuntime, Arc<dyn AgentModel>, EventReceiver) {
    process_with_tools_and_catalog(h, current, storage, config, read, Vec::new(), predecessor)
}

pub(super) fn process_with_rule_tools(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    read: Arc<dyn Tool>,
    extra_tools: Vec<Arc<dyn Tool>>,
) -> (AgentRuntime, Arc<dyn AgentModel>, EventReceiver) {
    process_with_tools_and_catalog(h, current, storage, config, read, extra_tools, None)
}

fn process_with_tools_and_catalog(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    read: Arc<dyn Tool>,
    extra_tools: Vec<Arc<dyn Tool>>,
    predecessor: Option<Arc<wait_schema::PredecessorCatalog>>,
) -> (AgentRuntime, Arc<dyn AgentModel>, EventReceiver) {
    process_with_prompts(
        h,
        current,
        storage,
        config,
        read,
        extra_tools,
        predecessor,
        contract_prompts(),
    )
}

/// The process of the build a restart moves to: its catalog carries other system text than the
/// build that sent the history, so what a restored run sends shows which of them it used.
pub(super) fn successor_process_with_read(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    read: Arc<dyn Tool>,
) -> (AgentRuntime, Arc<dyn AgentModel>, EventReceiver) {
    process_with_prompts(
        h,
        current,
        storage,
        config,
        read,
        Vec::new(),
        None,
        successor_prompts(),
    )
}

#[allow(clippy::too_many_arguments)]
fn process_with_prompts(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    read: Arc<dyn Tool>,
    extra_tools: Vec<Arc<dyn Tool>>,
    predecessor: Option<Arc<wait_schema::PredecessorCatalog>>,
    prompts: Arc<SystemPromptCatalog>,
) -> (AgentRuntime, Arc<dyn AgentModel>, EventReceiver) {
    build_process(
        h,
        current,
        storage,
        config,
        read,
        extra_tools,
        predecessor,
        prompts,
        None,
        false,
    )
}

/// A project root and sandbox factory, for a run that needs a sandbox (a Planner with a dedicated scratch).
struct Sandboxed {
    root: std::path::PathBuf,
    factory: Arc<dyn runtime::SandboxFactory>,
}

#[allow(clippy::too_many_arguments)]
fn build_process(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    read: Arc<dyn Tool>,
    extra_tools: Vec<Arc<dyn Tool>>,
    predecessor: Option<Arc<wait_schema::PredecessorCatalog>>,
    prompts: Arc<SystemPromptCatalog>,
    sandboxed: Option<Sandboxed>,
    standard_base: bool,
) -> (AgentRuntime, Arc<dyn AgentModel>, EventReceiver) {
    let bus = Arc::new(EventBus::new(1024));
    let receiver = bus.subscribe();
    let mut executor = if standard_base {
        ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        )
        .with_web_tools()
        .unwrap()
    } else {
        ToolExecutor::new(bus.clone())
    };
    executor.register(read).unwrap();
    for tool in extra_tools {
        executor.register(tool).unwrap();
    }
    let credentials =
        Arc::new(FileCredentialStore::open(h._directory.path().join("credentials")).unwrap());
    let model: Arc<dyn AgentModel> = if matches!(h.wire, Wire::Codex) {
        codex_model(current, &credentials, &bus, &h.mock.codex_base_url())
    } else {
        runtime::compose::compose_routed_model_shared(
            current,
            routing::ComposeDeps {
                credential_store: credentials,
                event_bus: Some(bus.clone()),
                env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
                catalog: model::ModelCatalog::new(),
                factory: routing::factory::FactoryOptions::default(),
            },
            Some(test_support::model_catalog_dir()),
            CAPACITY
                .with(|slot| slot.borrow().clone())
                .unwrap_or_else(|| runtime::ProviderCapacity::from_config(current)),
        )
        .unwrap()
    };
    let execution: Arc<dyn AgentModel> = match predecessor {
        Some(catalog) => Arc::new(wait_schema::PredecessorModel {
            inner: model.clone(),
            catalog,
        }),
        None => model.clone(),
    };
    let execution: Arc<dyn AgentModel> = if LIVE_WANTED.with(std::cell::Cell::get) {
        let live = runtime::compose::SwitchableModel::new(execution);
        LIVE_MODEL.with(|slot| *slot.borrow_mut() = Some((live.clone(), bus.clone())));
        Arc::new(live)
    } else {
        execution
    };
    let runtime = match sandboxed {
        Some(sandboxed) => AgentRuntime::with_sandbox_factory(
            bus,
            Arc::new(executor),
            execution,
            sandboxed.factory,
        )
        .with_sandbox_root(sandboxed.root),
        None => AgentRuntime::new(bus, Arc::new(executor), execution),
    }
    .with_run_store(runtime::RunStore::open(config, storage.handle()).unwrap())
    .with_system_prompts(prompts)
    .with_compaction(current.compaction.clone());
    runtime.reload_model_settings(current);
    runtime.set_thread_scratch(Arc::new(runtime::scratch::ThreadScratch::at(
        h._directory.path().join("attachment-scratch"),
    )));
    (runtime, model, receiver)
}

#[tokio::test]
async fn routed_recovery_activation_cache_keeps_fallback_pin_and_wire_prefix() {
    recover(false).await;
}

#[tokio::test]
async fn routed_recovery_same_model_changed_temperature_blocks_before_ack_or_http() {
    recover(true).await;
}

async fn recover(changed_settings: bool) {
    recover_case(
        changed_settings,
        false,
        false,
        false,
        Wire::ChatCompletions,
        SchemaCase::None,
    )
    .await;
}

#[tokio::test]
async fn planned_tool_schema_boundary_preserves_sent_history_and_reuses_the_new_prefix() {
    for (different_build, changed_tool) in
        [(false, false), (true, false), (true, true), (false, true)]
    {
        recover_case(
            false,
            true,
            different_build,
            changed_tool,
            Wire::ChatCompletions,
            SchemaCase::None,
        )
        .await;
    }
}

struct RecoveryRead {
    path: std::path::PathBuf,
    changed: bool,
}
#[async_trait::async_trait]
impl Tool for RecoveryRead {
    fn name(&self) -> &'static str {
        BulkRead.name()
    }
    fn schema(&self) -> Value {
        if self.changed {
            changed_schema()
        } else {
            BulkRead.schema()
        }
    }
    fn permissions(&self) -> Permissions {
        BulkRead.permissions()
    }
    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        if input["index"] == 7 {
            tools::Read.execute(json!({"path": self.path})).await
        } else {
            BulkRead.execute(input).await
        }
    }
}
fn changed_schema() -> Value {
    let mut schema = BulkRead.schema();
    schema["properties"]["offset"] = json!({"type":"integer"});
    schema
}

async fn recover_case(
    changed_settings: bool,
    tools_case: bool,
    different_build: bool,
    changed_tool: bool,
    wire: Wire,
    schema_case: SchemaCase,
) {
    let wait_schema = matches!(schema_case, SchemaCase::Wait);
    let wait_liveness = matches!(schema_case, SchemaCase::WaitLiveness);
    let codex_nullable = matches!(
        schema_case,
        SchemaCase::CodexNullable | SchemaCase::CodexNullableLite
    );
    let lite = matches!(schema_case, SchemaCase::CodexNullableLite);
    let wait_union = matches!(schema_case, SchemaCase::WaitUnion);
    let child_completion = matches!(schema_case, SchemaCase::ChildCompletion);
    let evaluation_wait = matches!(
        schema_case,
        SchemaCase::EvaluationWait | SchemaCase::EvaluationWaitEvaluator
    );
    let evaluator_report = matches!(schema_case, SchemaCase::EvaluatorReport);
    let evaluator = matches!(
        schema_case,
        SchemaCase::EvaluationWaitEvaluator
            | SchemaCase::EvaluationWaitEvaluatorUnchanged
            | SchemaCase::EvaluatorReport
            | SchemaCase::EvaluatorReportUnchanged
    );
    let code_symbols = matches!(schema_case, SchemaCase::CodeSymbols);
    let code_symbols_registered = matches!(
        schema_case,
        SchemaCase::CodeSymbols | SchemaCase::CodeSymbolsUnchanged
    );
    let output_attachments = matches!(schema_case, SchemaCase::OutputAttachments);
    let review_of = matches!(schema_case, SchemaCase::ReviewOf);
    let plan_review_verdict = matches!(schema_case, SchemaCase::PlanReviewVerdict);
    let question_listing = matches!(schema_case, SchemaCase::QuestionListing);
    let ask_user = matches!(
        schema_case,
        SchemaCase::AskUser | SchemaCase::AskUserLaneRoot
    );
    let lane_scope = matches!(
        schema_case,
        SchemaCase::AskUserLaneRoot
            | SchemaCase::AskUserLaneRootUnchanged
            | SchemaCase::ModuleFixLaneRoot
            | SchemaCase::PlanOmitLaneRoot
            | SchemaCase::LaneReportRefs
            | SchemaCase::LaneReportRefsUnchanged
            | SchemaCase::LaneReportBytes
            | SchemaCase::AskUserRefsLane
    )
    .then_some(event_bus::LaneScope::Lane);
    let lane_send = matches!(schema_case, SchemaCase::LaneSend);
    let lane_revisions = matches!(schema_case, SchemaCase::LaneRevisions);
    let planner_delegate = matches!(schema_case, SchemaCase::PlannerDelegate);
    let lane_answer = matches!(schema_case, SchemaCase::LaneAnswer);
    let lane_close = matches!(schema_case, SchemaCase::LaneClose);
    let lane_report_refs = matches!(schema_case, SchemaCase::LaneReportRefs);
    let lane_report_bytes = matches!(schema_case, SchemaCase::LaneReportBytes);
    let ask_user_refs = matches!(
        schema_case,
        SchemaCase::AskUserRefs | SchemaCase::AskUserRefsLane
    );
    let ask_user_refs_scenario =
        ask_user_refs || matches!(schema_case, SchemaCase::AskUserRefsUnchanged);
    let ask_user_refs_root = matches!(schema_case, SchemaCase::AskUserRefs);
    let lane_report_refs_scenario = matches!(
        schema_case,
        SchemaCase::LaneReportRefs
            | SchemaCase::LaneReportRefsUnchanged
            | SchemaCase::LaneReportBytes
    );
    // The call the previous build made, and the one tool call whose dispatch is audited.
    let audited_call = if ask_user_refs_scenario {
        ask_user_refs::AUDITED
    } else if lane_report_refs_scenario {
        lane_report_refs::AUDITED
    } else {
        module_fix_category::AUDITED
    };
    let lane_detach = matches!(schema_case, SchemaCase::LaneDetach);
    let candidate_send = matches!(schema_case, SchemaCase::CandidateSend);
    let module_fix_change = matches!(
        schema_case,
        SchemaCase::ModuleFix | SchemaCase::ModuleFixGpt | SchemaCase::ModuleFixLaneRoot
    );
    let plan_omit_change = matches!(
        schema_case,
        SchemaCase::PlanOmit | SchemaCase::PlanOmitGpt | SchemaCase::PlanOmitLaneRoot
    );
    // Both change only `delegate`, and the call the old build made is not made again by either.
    let module_fix = module_fix_change
        || plan_omit_change
        || matches!(
            schema_case,
            SchemaCase::ModuleFixUnchanged | SchemaCase::PlanOmitUnchanged
        );
    let module_fix_family = if matches!(
        schema_case,
        SchemaCase::ModuleFixGpt | SchemaCase::PlanOmitGpt
    ) {
        module_fix_delegate_fixture::Effective::Gpt
    } else {
        module_fix_delegate_fixture::Effective::Generic
    };
    let model_id = module_fix_category::model_id(module_fix_family);
    let lane_list_closed = matches!(schema_case, SchemaCase::LaneListClosed);
    let categories = matches!(schema_case, SchemaCase::Categories);
    let apply_patch_description = matches!(
        schema_case,
        SchemaCase::ApplyPatchDescription | SchemaCase::ApplyPatchDescriptionUnchanged
    );
    let apply_patch_description_change = matches!(schema_case, SchemaCase::ApplyPatchDescription);
    let reasoning_replay = matches!(schema_case, SchemaCase::ReasoningReplay);
    let plan_schema = matches!(
        schema_case,
        SchemaCase::Plan | SchemaCase::PlanUnchanged | SchemaCase::PlanRetry
    );
    let retry_boundary = matches!(schema_case, SchemaCase::PlanRetry);
    let shell_wake = matches!(schema_case, SchemaCase::ShellWake);
    let shell_poll = shell_wake || matches!(schema_case, SchemaCase::ShellPoll);
    let plan_link = matches!(schema_case, SchemaCase::PlanLink);
    let lane_open_link = matches!(schema_case, SchemaCase::LaneOpenPlanLink);
    let plan_description = matches!(
        schema_case,
        SchemaCase::PlanDescription | SchemaCase::PlanReminderDue
    ) || plan_link
        || lane_open_link;
    let reminder_due = matches!(schema_case, SchemaCase::PlanReminderDue);
    // Both plan scenarios need a conversation root with its trusted thread binding.
    let plan_conversation =
        plan_schema || plan_description || lane_scope.is_some() || ask_user_refs_root;
    let schema_change = child_completion
        || evaluation_wait
        || evaluator_report
        || codex_nullable
        || shell_poll
        || plan_description
        || wait_liveness
        || wait_union
        || wait_schema
        || output_attachments
        || review_of
        || plan_review_verdict
        || question_listing
        || ask_user
        || lane_send
        || planner_delegate
        || lane_close
        || lane_report_refs
        || lane_report_bytes
        || ask_user_refs
        || lane_detach
        || lane_answer
        || candidate_send
        || module_fix_change
        || plan_omit_change
        || lane_revisions
        || lane_list_closed
        || categories
        || code_symbols
        || apply_patch_description_change
        || matches!(schema_case, SchemaCase::Plan | SchemaCase::PlanRetry);
    // lane_send is offered to a lane-external root Orchestrator only, so its unchanged
    // control must run as one too or it would not carry the tool at all.
    let orchestrator = (schema_change && !apply_patch_description && !shell_poll)
        || matches!(
            schema_case,
            SchemaCase::LaneSendUnchanged
                | SchemaCase::LaneRevisionsUnchanged
                | SchemaCase::PlannerDelegateUnchanged
                | SchemaCase::LaneAnswerUnchanged
                | SchemaCase::LaneCloseUnchanged
                | SchemaCase::LaneReportRefsUnchanged
                | SchemaCase::AskUserRefsUnchanged
                | SchemaCase::LaneDetachUnchanged
                | SchemaCase::CandidateSendUnchanged
                | SchemaCase::ModuleFixUnchanged
                | SchemaCase::PlanOmitUnchanged
                | SchemaCase::CategoriesUnchanged
                | SchemaCase::ReviewOfUnchanged
                | SchemaCase::PlanReviewVerdictUnchanged
                | SchemaCase::ChildCompletionUnchanged
                | SchemaCase::EvaluationWaitUnchanged
                | SchemaCase::AskUserUnchanged
                | SchemaCase::AskUserLaneRootUnchanged
                | SchemaCase::CodeSymbolsUnchanged
        );
    let mut script = if tools_case {
        vec![
            read_response(0),
            text_response("completed"),
            text_response("followup"),
            text_response("reuse"),
        ]
    } else {
        vec![text_response("completed"), text_response("followup")]
    };
    if reasoning_replay {
        let first = script.remove(0).with_chat_reasoning(["HANDOFF_R1"]);
        script.insert(0, first);
    }
    if apply_patch_description {
        script.insert(0, apply_patch_description::legacy_call());
    }
    if shell_poll {
        script.insert(0, shell_poll_schema::legacy_call());
    }
    if code_symbols {
        script.insert(0, code_symbols::sent_call());
    }
    if plan_description {
        script.insert(0, plan_description::sent_call());
    }
    if reminder_due {
        // 26 responses before the restart, 24 of them after the plan was made: due at the
        // first request of the successor, which must not carry it.
        script.splice(1..1, plan_reminder_due::predecessor_responses());
    }
    // Retain all original turns, then read the same path on the successor and
    // check reuse on one more turn after that read.
    script.extend([
        read_response(7),
        text_response("attachment read"),
        text_response("reuse after read"),
    ]);
    if wait_liveness || child_completion || evaluation_wait || wait_union || codex_nullable {
        script.insert(0, wait_liveness::legacy_call());
    }
    if output_attachments || review_of || plan_review_verdict {
        script.insert(0, output_attachment_schema::legacy_call());
    }
    if evaluator_report {
        script.insert(0, evaluator_report::legacy_call());
    }
    if question_listing {
        script.insert(0, question_listing_schema::legacy_call());
    }
    if ask_user {
        script.insert(0, ask_user_schema::legacy_call());
    }
    if lane_send {
        script.insert(0, lane_send_schema::legacy_call());
    }
    if lane_revisions {
        script.insert(0, lane_revision_description::legacy_call());
    }
    if planner_delegate {
        script.insert(0, planner_delegate_description::legacy_call());
    }
    if lane_answer {
        script.insert(0, lane_answer_description::legacy_call());
    }
    if lane_close {
        script.insert(0, lane_close_archive_description::legacy_call());
    }
    if ask_user_refs_scenario {
        script.insert(0, ask_user_refs::legacy_call());
    }
    if lane_report_refs_scenario {
        script.insert(0, lane_report_refs::legacy_call());
    }
    if lane_detach {
        script.insert(0, lane_detach_description::legacy_call());
    }
    if candidate_send {
        script.insert(0, candidate_send_description::legacy_call());
    }
    if module_fix {
        script.insert(0, module_fix_category::legacy_call());
    }
    if lane_list_closed {
        script.insert(0, lane_list_closed_schema::legacy_call());
    }
    if categories {
        script.insert(0, category_schema::legacy_call());
    }
    if wait_schema {
        // The successor rejects this retired call, but its historical name, input,
        // call ID and error result must still remain byte-for-byte in the prefix.
        script.insert(
            0,
            ScriptedResponse::tool_call(
                "legacy-response",
                MODEL,
                0,
                "legacy-wait-reply",
                "wait_reply",
                [json!({"message_id":"msg-old", "timeout_ms":0}).to_string()],
            ),
        );
    }
    let (response_gate, response_arrived) = mock_openai::ResponseGate::new();
    if plan_schema {
        if schema_change {
            script.insert(0, plan_schema::legacy_call());
        }
        let boundary = if schema_change { 3 } else { 2 };
        script[boundary] = super::plan_cache::read("boundary-plan-read");
        if retry_boundary {
            script.insert(
                boundary,
                super::plan_cache::read("boundary-plan-read").with_gate(response_gate.clone()),
            );
        }
    }
    let h = harness_with_catalog(
        wire,
        model_id,
        lite.then(lite_capabilities),
        script,
        1_000_000,
        Arc::new(BulkRead),
        if apply_patch_description {
            vec![Arc::new(tools::ApplyPatch::new())]
        } else if shell_poll {
            vec![shell_poll_schema::shell()]
        } else if code_symbols_registered {
            vec![Arc::new(tools::CodeSymbols::default())]
        } else {
            Vec::new()
        },
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    if reasoning_replay {
        reasoning_replay::record_decisions(&mut current, model_id);
    }
    if evaluator {
        let route = current.routing.routes["orchestrator"].clone();
        current.routing.routes.insert("evaluator".into(), route);
        current.agents.roles.evaluator.generation.temperature = Some(0.25);
        current.agents.roles.evaluator.generation.max_tokens = Some(321);
    }
    if apply_patch_description {
        if apply_patch_description_change {
            apply_patch_description::configure(&mut current);
        } else {
            apply_patch_description::configure_default(&mut current);
        }
    }
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("activation.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = (schema_change || apply_patch_description).then(|| {
        Arc::new(wait_schema::PredecessorCatalog {
            plan: plan_schema,
            output_attachments,
            review_of,
            plan_review_verdict,
            question_listing,
            ask_user,
            lane_send,
            lane_revisions,
            planner_delegate,
            lane_answer,
            lane_close,
            lane_report_refs,
            lane_report_bytes,
            ask_user_refs,
            lane_detach,
            candidate_send,
            module_fix: module_fix_change.then_some(module_fix_family),
            plan_omit: plan_omit_change.then_some(module_fix_family),
            lane_list_closed,
            categories,
            wait_liveness,
            wait_union,
            child_completion,
            evaluation_wait,
            evaluator_report,
            codex_nullable,
            code_symbols,
            apply_patch_description,
            apply_patch_description_override: apply_patch_description_change,
            shell_poll: shell_poll && !shell_wake,
            shell_wake,
            plan_description: plan_description && !plan_link && !lane_open_link,
            plan_link,
            lane_open_plan_link: lane_open_link,
            ..Default::default()
        })
    });
    let extra_tools = if evaluator {
        evaluation_wait::evaluator_tools(&h, &storage, &config)
    } else if apply_patch_description {
        vec![Arc::new(tools::ApplyPatch::new()) as Arc<dyn Tool>]
    } else if shell_poll {
        vec![shell_poll_schema::shell()]
    } else if code_symbols_registered {
        vec![Arc::new(tools::CodeSymbols::default()) as Arc<dyn Tool>]
    } else {
        Vec::new()
    };
    let (old, old_model, mut events) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        extra_tools.clone(),
        predecessor.clone(),
    );
    let mut old_dispatch_audit =
        (module_fix || lane_report_refs_scenario || ask_user_refs_scenario)
            .then(|| old.event_bus().subscribe());
    let attachment = CacheAttachment::new(&old, "wire-recovery-thread");
    let prompt = attachment.prompt("Keep original task");
    // Current-thread test: pin is installed before the admitted task is polled.
    let run = old
        .delegate_chat(
            "wire-recovery-thread",
            if evaluator {
                Role::Evaluator
            } else if orchestrator {
                Role::Orchestrator
            } else {
                Role::Worker
            },
            prompt.clone(),
            RunConfig {
                conversation: plan_conversation,
                interactive: true,
                keep_alive: true,
                lane_scope,
                ..RunConfig::default()
            },
        )
        .unwrap();
    let pin = runtime::RoutePinRecord {
        chain: if evaluator {
            "evaluator"
        } else if orchestrator {
            "orchestrator"
        } else {
            "worker"
        }
        .into(),
        position: 1,
        profile: "fallback".into(),
        model: model_id.into(),
        attributes: Default::default(),
    };
    // Persist a real fallback pin. Its production creation path is independently
    // covered by compose::tests::checkpoint::recovery_validates_fallback_pin… .
    old_model.restore_route_pins(&run.to_string(), std::slice::from_ref(&pin));
    let mut all_events = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    if plan_schema {
        old.stop(run, runtime::StopScope::SelfOnly).unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Stopped).await);
        old.wait(run).await.unwrap();
        super::plan_cache::age_record(&config, run);
        old.resume_chat(
            run,
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }
    use storage::recovery::restart::RestartMutation;
    let recipes = BTreeMap::from([(
        run,
        RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: lane_scope,
            descriptor: None,
        },
    )]);
    old.begin_planned_restart_quiesce(&recipes).unwrap();
    old.wait_quiesced().await.unwrap();
    let fence = old.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(&old, 1, fence).await.unwrap();
    let old_input = old
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|i| i.run_id == run)
        .unwrap()
        .provider_input
        .unwrap();
    let mut metadata = support::fixture_restart_metadata("routed-wire");
    if tools_case {
        metadata.old_builtin_tool_names = old_input
            .request
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect();
        if different_build {
            metadata.planned_target_mut().unwrap().successor_build =
                "different-fixture-build".into();
        }
    }
    let tx = storage
        .handle()
        .mutate_restart(
            "routed-wire".into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut session = sealed.begin_capture(&old, &tx, recipes).unwrap();
    old.persist_restart_capture_expected(&mut session).unwrap();
    if tools_case {
        old.persist_restart_tool_snapshot(
            &mut session,
            run,
            &old_input.request.tools,
            "fixture-permissions",
        )
        .unwrap();
    }
    let committed = old.commit_restart_capture(&mut session).unwrap();
    if codex_nullable {
        // The snapshot the handoff will read holds exactly the raw arrays the previous build saved.
        let member = committed
            .expected
            .iter()
            .find(|member| member.run_id == run.to_string())
            .unwrap();
        let captured = storage::Database::open(&config)
            .unwrap()
            .restart_tool_snapshot("routed-wire", &member.run_id, &member.incarnation)
            .unwrap()
            .unwrap();
        let (effective, builtins) = codex_nullable_optionals::recorded_snapshot();
        assert_eq!(captured.effective, effective);
        assert_eq!(captured.builtins, builtins);
        assert!(
            captured
                .effective
                .iter()
                .all(|tool| { tool.get("codex_nullable_closed_v1").is_none() })
        );
    }
    if apply_patch_description {
        let member = committed
            .expected
            .iter()
            .find(|member| member.run_id == run.to_string())
            .unwrap();
        let captured = storage::Database::open(&config)
            .unwrap()
            .restart_tool_snapshot("routed-wire", &member.run_id, &member.incarnation)
            .unwrap()
            .unwrap();
        let captured_tools = old_input
            .request
            .tools
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            captured.effective, captured_tools,
            "predecessor capture must retain the ToolSpec representation for exact storage validation"
        );
        assert!(
            captured
                .effective
                .iter()
                .any(|tool| tool["name"] == "apply_patch"
                    && tool.get("input_schema").is_some()
                    && tool.get("format").is_none()),
            "the persisted predecessor must be the legacy ToolSpec, not its Responses projection"
        );
        let patch = captured
            .effective
            .iter()
            .find(|tool| tool["name"] == "apply_patch")
            .unwrap();
        assert_eq!(
            patch["description"],
            apply_patch_description::predecessor_tool_description(apply_patch_description_change)
        );
        assert!(
            patch.get("description_overridden").is_none(),
            "the predecessor snapshot must retain the old format without override provenance"
        );
    }
    storage
        .handle()
        .mutate_restart(
            "routed-wire".into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();
    let before = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == h.wire.path())
        .collect::<Vec<_>>();
    assert_eq!(
        before.len(),
        if reminder_due {
            plan_reminder_due::PREDECESSOR_REQUESTS
        } else if schema_change
            || apply_patch_description
            || module_fix
            || lane_report_refs_scenario
            || ask_user_refs_scenario
        {
            3
        } else if tools_case {
            2
        } else {
            1
        }
    );
    let after_index = before.len();
    let original = flat_tools_body(before.last().unwrap().body.clone());
    if reasoning_replay {
        reasoning_replay::assert_recorded(&old_input.request.messages, &original, model_id);
    }
    for models in current.model_tool_descriptions.values_mut() {
        for tools in models.values_mut() {
            for text in tools.values_mut() {
                *text = "Must not reselect during restart".into();
            }
        }
    }
    if changed_settings {
        current.agents.worker.base.generation.temperature = Some(0.75);
    }
    let (mut restarted, model, mut events) = process_with_prompts(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(RecoveryRead {
            path: attachment.path.clone(),
            changed: changed_tool,
        }),
        extra_tools,
        None,
        successor_prompts(),
    );
    let mut new_dispatch_audit =
        (module_fix || lane_report_refs_scenario || ask_user_refs_scenario)
            .then(|| restarted.event_bus().subscribe());
    let fixture_db = storage::Database::open(&config).unwrap();
    let proof = support::inherited_fixture_proof(&fixture_db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    let mut expected_wire_tools = original["tools"].clone();
    let mut tools_boundary_applied = false;
    // A Codex request built before this change has no strict-compatible tool schemas, so
    // the handoff to this build is a boundary there even when apply_patch is unchanged.
    let marks_boundary =
        apply_patch_description && !apply_patch_description_change && matches!(h.wire, Wire::Codex);
    if tools_case {
        let tx = fixture_db
            .restart_transaction("routed-wire")
            .unwrap()
            .unwrap();
        let incarnation = &tx
            .expected
            .iter()
            .find(|m| m.run_id == run.to_string())
            .unwrap()
            .incarnation;
        let mut candidate = old_input.clone();
        if let Some(predecessor) = &predecessor {
            candidate.request.tools = predecessor.successor_tools.lock().unwrap().clone();
        }
        if changed_tool {
            candidate
                .request
                .tools
                .iter_mut()
                .find(|t| t.name == "read")
                .unwrap()
                .input_schema = changed_schema();
        }
        let new_catalog = restarted.restart_builtin_tool_catalog(&candidate.request.tools);
        let comparison = restarted.prepare_restart_tool_evidence(
            run,
            incarnation,
            &candidate,
            &new_catalog,
            "fixture-permissions",
        );
        if (changed_tool || schema_change) && !different_build {
            assert!(comparison.is_err());
            assert!(restarted.list_agents().is_empty());
            assert_eq!(
                h.mock
                    .recorded_requests()
                    .iter()
                    .filter(|r| r.path == h.wire.path())
                    .count(),
                before.len()
            );
            if module_fix || lane_report_refs_scenario || ask_user_refs_scenario {
                module_fix_category::assert_dispatched_once_before_for(
                    audited_call,
                    run,
                    old_dispatch_audit.as_mut().unwrap(),
                    new_dispatch_audit.as_mut().unwrap(),
                );
            }
            return;
        }
        let evidence = comparison.unwrap();
        tools_boundary_applied = evidence.boundary;
        assert_eq!(
            evidence.boundary,
            changed_tool || schema_change || marks_boundary
        );
        if wait_schema
            || wait_liveness
            || wait_union
            || child_completion
            || evaluation_wait
            || evaluator_report
            || codex_nullable
            || code_symbols
            || question_listing
            || ask_user
            || lane_send
            || lane_revisions
            || planner_delegate
            || lane_answer
            || lane_close
            || lane_report_refs
            || lane_report_bytes
            || lane_detach
            || candidate_send
            || module_fix_change
            || plan_omit_change
            || lane_list_closed
            || categories
            || review_of
            || plan_review_verdict
            || shell_poll
            || plan_description
        {
            wait_schema::assert_evidence(&evidence);
        }
        if plan_schema && schema_change {
            plan_schema::assert_evidence(&evidence);
        }
        if apply_patch_description {
            if apply_patch_description_change {
                assert_ne!(
                    evidence.old_effective_fingerprint, evidence.new_effective_fingerprint,
                    "effective fingerprint must reflect the custom Responses tool text"
                );
            } else if marks_boundary {
                assert_ne!(
                    evidence.old_effective_fingerprint, evidence.new_effective_fingerprint,
                    "the strict-compatible Codex schemas are the boundary"
                );
            } else {
                assert_eq!(
                    evidence.old_effective_fingerprint, evidence.new_effective_fingerprint,
                    "the legacy freeform tool projection is unchanged"
                );
            }
        }
        if changed_tool || schema_change || marks_boundary {
            assert!(
                restarted
                    .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
                    .is_err(),
                "Ready required"
            );
        }
        let tx = fixture_db
            .restart_transaction("routed-wire")
            .unwrap()
            .unwrap();
        storage
            .handle()
            .mutate_restart(
                "routed-wire".into(),
                Some(tx.revision),
                RestartMutation::Ready { at_ms: 123 },
            )
            .unwrap();
        let boundary = restarted
            .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
            .unwrap();
        let permitted = if changed_tool || schema_change || marks_boundary {
            let permitted = boundary.unwrap().apply(&old_input).unwrap();
            assert_eq!(permitted, candidate);
            assert!(
                restarted
                    .consume_restart_tool_boundary(evidence, candidate.clone())
                    .unwrap()
                    .is_none()
            );
            permitted
        } else {
            assert!(boundary.is_none());
            candidate.clone()
        };
        expected_wire_tools = if apply_patch_description {
            apply_patch_description::wire_tools(h.wire, &permitted.request.tools)
        } else {
            wait_schema::wire_tools(h.wire, &permitted.request.tools)
        };
        if schema_change {
            let (saved, consumed) = fixture_db
                .restart_tools_evidence("routed-wire", &run.to_string(), incarnation)
                .unwrap()
                .unwrap();
            if wait_schema
                || wait_liveness
                || wait_union
                || child_completion
                || evaluation_wait
                || evaluator_report
                || code_symbols
                || question_listing
                || ask_user
                || lane_send
                || lane_revisions
                || planner_delegate
                || lane_answer
                || lane_close
                || lane_report_refs
                || lane_report_bytes
                || lane_detach
                || candidate_send
                || module_fix_change
                || plan_omit_change
                || lane_list_closed
                || categories
                || shell_poll
                || plan_description
            {
                wait_schema::assert_evidence(&saved);
            }
            if plan_schema {
                plan_schema::assert_evidence(&saved);
            }
            assert!(
                consumed,
                "schema boundary evidence must be durably consumed"
            );
        }
        let mut changed_permissions = candidate.clone();
        changed_permissions.request.temperature = Some(0.99);
        assert!(
            restarted
                .prepare_restart_tool_evidence(
                    run,
                    incarnation,
                    &changed_permissions,
                    &new_catalog,
                    "fixture-permissions"
                )
                .is_err()
        );
        assert!(
            restarted
                .prepare_restart_tool_evidence(
                    run,
                    incarnation,
                    &candidate,
                    &new_catalog,
                    "changed-permissions"
                )
                .is_err()
        );
    }
    assert!(model.route_pins(&run.to_string()).is_empty());
    let ownership = h._directory.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let plan = restarted.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let mut paused = restarted
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    restarted
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = CurrentRecoveryAuthority {
        members: BTreeMap::from([(
            run,
            RunConfig {
                conversation: plan_conversation,
                interactive: true,
                keep_alive: true,
                lane_scope,
                ..Default::default()
            },
        )]),
    };
    if plan_conversation {
        // The core renews the trusted thread binding before activation
        // (recovery_startup.rs); saved metadata alone is not that binding.
        restarted
            .bind_thread_root("wire-recovery-thread", run)
            .unwrap();
    }
    let result = {
        let reservation = restarted
            .reserve_automatic_activation(&paused.claim().manifest_id)
            .unwrap();
        restarted.activate_component(paused, authority, reservation)
    };
    if changed_settings {
        assert!(
            result.is_err(),
            "same model with changed settings must block"
        );
        assert!(restarted.list_agents().is_empty());
        assert!(model.route_pins(&run.to_string()).is_empty());
        assert_eq!(
            storage::Database::open(&config)
                .unwrap()
                .recovery_claims()
                .unwrap()[0]
                .state,
            storage::recovery::RecoveryClaimState::Prepared
        );
        assert_eq!(
            h.mock
                .recorded_requests()
                .iter()
                .filter(|r| r.path == h.wire.path())
                .count(),
            1
        );
        return;
    }
    let (activated, publication) = result.unwrap();
    assert_eq!(activated, [run]);
    publication.release();
    assert_eq!(model.route_pins(&run.to_string()), [pin]);
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted
        .send_message(run, "Actual followup".into())
        .unwrap();
    if retry_boundary {
        tokio::task::spawn_blocking(move || response_arrived.recv().unwrap())
            .await
            .unwrap();
        restarted.stop(run, runtime::StopScope::SelfOnly).unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Stopped).await);
        restarted.wait(run).await.unwrap();
        response_gate.release();
        let saved = storage::Database::open(&config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap();
        let descriptor: Value = serde_json::from_str(&saved.config_json).unwrap();
        assert_eq!(descriptor["plan_notice"], "deferred");
        let (fresh, _, fresh_events) = successor_process_with_read(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(RecoveryRead {
                path: attachment.path.clone(),
                changed: changed_tool,
            }),
        );
        restarted = fresh;
        events = fresh_events;
        restarted
            .resume_chat(
                run,
                RunConfig {
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
    }
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    if tools_case && !plan_schema {
        restarted
            .send_message(run, "After schema boundary".into())
            .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }
    attachment.assert_readable(&restarted).await;
    restarted
        .send_message(run, "Read the original attachment path".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted
        .send_message(run, "Reuse after attachment read".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted.cancel(run).unwrap();
    restarted.wait(run).await.unwrap();
    let mut requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == h.wire.path())
        .map(|r| flat_tools_body(r.body))
        .collect::<Vec<_>>();
    assert_eq!(
        requests.len(),
        after_index + if tools_case { 2 } else { 1 } + 3 + usize::from(retry_boundary)
    );
    if retry_boundary {
        assert_eq!(
            requests[after_index],
            requests[after_index + 1],
            "interrupted boundary must retry without adding a notice"
        );
        requests.remove(after_index);
    }
    for request in &requests[after_index..] {
        if lite {
            // Lite sends its definitions inside `input`; the shape of each is asserted against
            // the predecessor's by `codex_nullable_optionals::assert_transition`.
            assert_eq!(
                wait_liveness::sent_tools(request, true),
                wait_liveness::sent_tools(&requests[after_index], true),
                "one definition set after the boundary"
            );
            continue;
        }
        assert_eq!(
            request["tools"], expected_wire_tools,
            "wire tools must exactly match the permitted candidate, including order"
        );
    }
    let after = &requests[after_index];
    if reasoning_replay {
        reasoning_replay::assert_sent_unchanged(&original, after);
    }
    if lite {
        assert_ne!(
            wait_liveness::sent_tools(&original, true),
            wait_liveness::sent_tools(after, true)
        );
    } else if changed_tool || schema_change || marks_boundary {
        assert_ne!(original["tools"], after["tools"]);
    } else {
        assert_append_only(h.wire.protocol(), &original, after).unwrap();
    }
    if tools_case {
        assert_append_only(h.wire.protocol(), after, &requests[after_index + 1]).unwrap();
    }
    // Independent assertions, not the mock cache's comparison algorithm.
    let history_key = if matches!(h.wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    assert!(
        original[history_key]
            .to_string()
            .contains(&attachment.path.display().to_string())
    );
    for pair in requests[after_index..].windows(2) {
        assert_append_only(h.wire.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[1]["prompt_cache_key"], original["prompt_cache_key"]);
    }
    let diagnoses = support::agent_diagnoses(&all_events);
    support::assert_no_unexpected_input(&all_events);
    assert_eq!(
        diagnoses.len(),
        requests.len() + usize::from(retry_boundary),
        "every Agent request carries a diagnosis"
    );
    for (index, diagnosis) in diagnoses.iter().enumerate().skip(after_index) {
        let diagnosis = diagnosis.as_ref().expect("diagnosed");
        let tools_boundary = index == after_index && tools_boundary_applied;
        assert_eq!(
            diagnosis.outcome,
            if tools_boundary {
                event_bus::CacheInputOutcome::Expected
            } else {
                event_bus::CacheInputOutcome::Stable
            },
            "request {index}: {diagnosis:?}"
        );
        if tools_boundary {
            assert_eq!(
                diagnosis.boundaries,
                [event_bus::CacheBoundary::HandoffTools]
            );
            assert_eq!(diagnosis.changed, [event_bus::CacheInputComponent::Tools]);
        }
    }
    assert!(
        requests.last().unwrap()[history_key]
            .to_string()
            .contains("persistent attachment cache fixture"),
        "the successor must return the contents from the original attachment path"
    );
    // Lite leads `input` with the definitions, which are not conversation history.
    let skip = usize::from(lite);
    let prefix = &original[history_key].as_array().unwrap()[skip..];
    assert_eq!(
        &after[history_key].as_array().unwrap()[skip..skip + prefix.len()],
        prefix
    );
    // Affinity and already-sent ToolResults are independent wire assertions.
    assert_eq!(after["prompt_cache_key"], original["prompt_cache_key"]);
    if tools_case {
        assert!(
            original[history_key]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "tool" || m["type"] == "function_call_output")
        );
    }
    if matches!(schema_case, SchemaCase::LaneRevisionsUnchanged) {
        for request in &requests {
            let tools = request["tools"].to_string();
            assert!(
                tools.contains("\"lane_list\"") && tools.contains("\"lane_close\""),
                "the unchanged control must carry lane_list and lane_close"
            );
        }
    }
    if matches!(schema_case, SchemaCase::PlannerDelegateUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"delegate\""),
                "the unchanged control must carry delegate"
            );
        }
    }
    if matches!(schema_case, SchemaCase::CandidateSendUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"send\""),
                "the unchanged control must carry send"
            );
        }
    }
    if matches!(schema_case, SchemaCase::LaneAnswerUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"lane_answer\""),
                "the unchanged control must carry lane_answer"
            );
        }
    }
    if matches!(schema_case, SchemaCase::LaneCloseUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"lane_close\""),
                "the unchanged control must carry lane_close"
            );
        }
    }
    if matches!(schema_case, SchemaCase::AskUserRefsUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"ask_user\""),
                "the unchanged control must carry ask_user"
            );
        }
    }
    if matches!(schema_case, SchemaCase::LaneReportRefsUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"lane_report\""),
                "the unchanged control must carry lane_report"
            );
        }
    }
    if matches!(schema_case, SchemaCase::LaneDetachUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"lane_detach\""),
                "the unchanged control must carry lane_detach"
            );
        }
    }
    if matches!(schema_case, SchemaCase::LaneSendUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"lane_send\""),
                "the unchanged control must carry lane_send"
            );
        }
    }
    if matches!(schema_case, SchemaCase::CategoriesUnchanged) {
        for request in &requests {
            let tools = request["tools"].to_string();
            assert!(
                tools.contains("\"delegate\"") && tools.contains("focused"),
                "the unchanged control must carry the current delegate categories"
            );
        }
    }
    if categories {
        category_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if wait_schema {
        wait_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if wait_union {
        wait_union::assert_transition(
            h.wire,
            false,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if codex_nullable {
        codex_nullable_optionals::assert_transition(
            h.wire,
            lite,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if wait_liveness {
        wait_liveness::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if code_symbols {
        code_symbols::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if matches!(schema_case, SchemaCase::CodeSymbolsUnchanged) {
        for request in &requests {
            assert!(
                request["tools"].to_string().contains("\"code_symbols\""),
                "the unchanged control must carry code_symbols"
            );
        }
    }
    if child_completion {
        child_completion::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if evaluation_wait {
        evaluation_wait::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
        let offered = |name: &str| old_input.request.tools.iter().any(|tool| tool.name == name);
        assert_eq!(
            [offered("eval_start"), offered("eval_report")],
            [evaluator; 2],
            "only the Evaluator's catalog carries the evaluation tools"
        );
    }
    if evaluator_report {
        evaluator_report::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if question_listing {
        question_listing_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if ask_user {
        ask_user_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if lane_list_closed {
        lane_list_closed_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if planner_delegate {
        planner_delegate_description::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if lane_close {
        lane_close_archive_description::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if ask_user_refs {
        ask_user_refs::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    // A lane root's question needs a lane, which this synthetic scope has none of.
    if ask_user_refs_root {
        ask_user_refs::assert_question_kept(&config, run, &requests[after_index]);
    }
    if lane_report_refs {
        lane_report_refs::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if lane_report_bytes {
        lane_report_bytes::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if lane_detach {
        lane_detach_description::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if candidate_send {
        candidate_send_description::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if lane_answer {
        lane_answer_description::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if lane_revisions {
        lane_revision_description::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if lane_send {
        lane_send_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if review_of {
        review_of_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if plan_review_verdict {
        plan_review_verdict_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if output_attachments {
        output_attachment_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if plan_schema && schema_change {
        plan_schema::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
            true,
        );
    }
    if shell_wake {
        shell_poll_schema::assert_wake_transition(&requests, after_index);
    } else if shell_poll {
        shell_poll_schema::assert_transition(&requests, after_index);
    }
    if lane_open_link {
        lane_open_plan_link::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    } else if plan_link {
        plan_link_tools::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    } else if plan_description {
        plan_description::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
        );
    }
    if reminder_due {
        plan_reminder_due::assert_due_after_the_boundary(h.wire, &requests, after_index);
    }
    if apply_patch_description {
        if apply_patch_description_change {
            apply_patch_description::assert_transition(&requests, after_index);
        } else {
            apply_patch_description::assert_unchanged(h.wire, &requests, after_index);
        }
    }
    if module_fix_change {
        module_fix_category::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
            module_fix_family,
        );
    }
    if plan_omit_change {
        delegate_plan_omit::assert_transition(
            h.wire,
            &requests,
            after_index,
            &old_input.request.tools,
            &predecessor
                .as_ref()
                .unwrap()
                .successor_tools
                .lock()
                .unwrap(),
            module_fix_family,
        );
    }
    if module_fix || lane_report_refs_scenario || ask_user_refs_scenario {
        module_fix_category::assert_reexecution_absent_for(
            audited_call,
            h.wire,
            &requests,
            run,
            old_dispatch_audit.as_mut().unwrap(),
            new_dispatch_audit.as_mut().unwrap(),
            h.mock.remaining_scripts(),
        );
    }
    if matches!(
        schema_case,
        SchemaCase::ModuleFixUnchanged | SchemaCase::PlanOmitUnchanged
    ) {
        module_fix_category::assert_unchanged(h.wire, &requests, after_index);
    }
    assert_system_kept(&requests);
    for key in [
        "model",
        "temperature",
        "max_tokens",
        "max_output_tokens",
        "tool_choice",
        "instructions",
        "reasoning",
        "service_tier",
    ] {
        assert_eq!(after[key], original[key], "changed {key}");
    }
    if plan_schema && !schema_change {
        plan_schema::assert_same_build_notice(h.wire, &requests, after_index);
    }
    let usage: Vec<_> = all_events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), requests.len());
    assert!(usage[0].0 > 0);
    for pair in usage[..after_index].windows(2) {
        assert_eq!(pair[1].1, pair[0].0);
    }
    if retry_boundary {
        // The input-derived mock has seen the interrupted boundary request,
        // so its identical replay reuses that new-schema prefix in full.
        assert_eq!(usage[after_index].1, usage[after_index].0);
    } else if changed_tool || schema_change || marks_boundary {
        assert!(usage[after_index].1 < usage[after_index - 1].0);
    } else {
        assert_eq!(usage[after_index].1, usage[after_index - 1].0);
    }
    if tools_case {
        assert_eq!(usage[after_index + 1].1, usage[after_index].0);
    }
    for pair in usage[after_index..].windows(2) {
        assert_eq!(
            pair[1].1, pair[0].0,
            "successor must reuse the path-bearing prefix, including the real read result"
        );
    }
}

/// Every request, before and after the restart, carries the system text the sent history was
/// built with; the successor build's text is on none of them.
pub(super) fn assert_system_kept(requests: &[Value]) {
    for request in requests {
        let wire = request.to_string();
        assert!(
            wire.contains(CONTRACT_BASELINE),
            "the sent system text is kept"
        );
        assert!(
            !wire.contains(SUCCESSOR_BASELINE),
            "the successor build's system text must not reach a restored run"
        );
    }
}

pub(super) use crate::support::flat_tools_body;
