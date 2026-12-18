use super::*;
use crate::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RuntimeError};
use event_bus::EventBus;
use providers::{ChatRequest, ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Notify, Semaphore, mpsc};
use tools::{Permissions, Tool, ToolError, ToolExecutionMode, ToolExecutor, ToolResult};

pub(super) struct GateModel {
    pub(super) admission: bool,
    pub(super) admission_calls: AtomicUsize,
    pub(super) admission_entered: Notify,
    pub(super) admission_release: Semaphore,
    pub(super) calls: AtomicUsize,
    pub(super) count: usize,
    pub(super) entered: Notify,
    pub(super) release: Semaphore,
    pub(super) input: Mutex<Option<ProviderInput>>,
    /// The registry whose stop of profile `test` holds a run's first request, when set.
    pub(super) quota: Mutex<Option<crate::ProviderCapacity>>,
    /// Calls of `prepare_replay_context`, which a run makes before compaction and every request.
    pub(super) prepare_calls: AtomicUsize,
    /// Whether preparation stops at `prepare_entered` until `prepare_release` has a permit.
    pub(super) gate_prepare: std::sync::atomic::AtomicBool,
    pub(super) prepare_entered: Notify,
    pub(super) prepare_release: Semaphore,
    /// What the next main calls do, in order, before the model answers as it always does.
    pub(super) script: Mutex<std::collections::VecDeque<ScriptStep>>,
    /// Signalled when a scripted call waits for a place.
    pub(super) script_entered: Notify,
    /// Route pins the model reports for every run.
    pub(super) pins: Mutex<Vec<crate::RoutePinRecord>>,
}

/// One scripted main call of [`GateModel`].
pub(super) enum ScriptStep {
    /// A routed call that asks the loop to switch before it sent anything.
    SwitchUnsent,
    /// A routed call that sent its request, stored its input, and asks the loop to switch.
    SwitchSent,
    /// A routed call that waits for a resident place until its yield fires, then leaves.
    Wait,
    /// A routed call that wrote a route pin and goes on to answer.
    Pin,
}
#[async_trait::async_trait]
impl AgentModel for GateModel {
    fn validate_checkpoint_compatibility(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        pins: &[crate::RoutePinRecord],
        input: Option<&ProviderInput>,
    ) -> Result<(), RuntimeError> {
        // This fixture has one immutable route and no router pins.
        if !pins.is_empty()
            || input.is_some_and(|i| {
                i.profile != "test"
                    || i.request.model != "test"
                    || i.protocol != model::ApiProtocol::OpenAiCompletions
                    || i.affinity_key != invocation.run_id
            })
        {
            return Err(RuntimeError::Model {
                reason: "incompatible test route".into(),
            });
        }
        Ok(())
    }

    fn requires_admission(&self) -> bool {
        self.admission
    }
    async fn admit(&self, _: &AgentInvocationContext, _: Role) -> Result<(), RuntimeError> {
        self.admission_calls.fetch_add(1, Ordering::SeqCst);
        self.admission_entered.notify_one();
        self.admission_release.acquire().await.unwrap().forget();
        Ok(())
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
    fn initial_quota_hold(&self, _: &AgentInvocationContext, _: Role) -> Option<crate::QuotaHold> {
        self.quota.lock().unwrap().as_ref()?.quota_hold("test")
    }
    fn initial_quota_refusal(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<RuntimeError> {
        let hold = self.initial_quota_hold(invocation, role)?;
        Some(RuntimeError::Model {
            reason: format!("stopped again: {}", hold.reason()),
        })
    }
    async fn prepare_replay_context(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
        _: &crate::ResponsesReplayState,
    ) -> Result<(), RuntimeError> {
        self.prepare_calls.fetch_add(1, Ordering::SeqCst);
        if self.gate_prepare.load(Ordering::SeqCst) {
            self.prepare_entered.notify_one();
            self.prepare_release.acquire().await.unwrap().forget();
        }
        Ok(())
    }
    fn checkpoint_provider_input(&self, _: &str) -> Option<ProviderInput> {
        self.input.lock().unwrap().clone()
    }
    fn route_pins(&self, _: &str) -> Vec<crate::RoutePinRecord> {
        self.pins.lock().unwrap().clone()
    }
    async fn complete_streaming_with_replay_reserved(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        _: &EventBus,
        _: &crate::ResponsesReplayState,
        reservation: Option<crate::ProviderReservation>,
        _: Option<&crate::SdkFirstRequest>,
        call: &crate::MainCall,
    ) -> Result<ChatResponse, RuntimeError> {
        drop(reservation);
        let step = self.script.lock().unwrap().pop_front();
        let Some(step) = step else {
            return self.complete(invocation, role, messages, tools).await;
        };
        call.send.mark_unsent();
        let switch = || RuntimeError::ModelSwitch {
            selected: "test/test".into(),
            resummarize: false,
            member: None,
            last_failure: None,
        };
        match step {
            ScriptStep::SwitchUnsent => Err(switch()),
            ScriptStep::SwitchSent => {
                call.send.mark_sent();
                self.record_input(invocation, messages, tools);
                Err(switch())
            }
            ScriptStep::Wait => {
                self.script_entered.notify_one();
                let resident_yield = call
                    .resident_yield
                    .as_ref()
                    .expect("a main call that may withdraw");
                resident_yield.requested().await;
                Err(RuntimeError::ResidentWithdrawn)
            }
            ScriptStep::Pin => {
                call.send.mark_sent();
                self.pins.lock().unwrap().push(crate::RoutePinRecord {
                    chain: "chain".into(),
                    position: 0,
                    profile: "test".into(),
                    model: "test".into(),
                    attributes: config::ModelAttributes::default(),
                });
                self.complete(invocation, role, messages, tools).await
            }
        }
    }
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.record_input(invocation, messages, tools);
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
        Ok(ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
                content: (0..self.count)
                    .map(|index| ContentBlock::ToolUse {
                        id: format!("call-{index}"),
                        name: "read".into(),
                        input: json!({"index":index}),
                    })
                    .collect(),
            },
            usage: Default::default(),
            usage_reported: true,
            finish_reason: FinishReason::ToolUse,
        })
    }
}
pub(super) struct GateRead {
    pub(super) entered: mpsc::UnboundedSender<usize>,
    pub(super) completed: mpsc::UnboundedSender<usize>,
    pub(super) release: Vec<Arc<Semaphore>>,
    execution_mode: ToolExecutionMode,
    delivery: Option<Arc<Semaphore>>,
}
#[async_trait::async_trait]
impl Tool for GateRead {
    fn name(&self) -> &str {
        "read"
    }
    fn schema(&self) -> Value {
        json!({"type":"object","required":["index"],"properties":{"index":{"type":"integer"}}})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    fn execution_mode(&self) -> ToolExecutionMode {
        self.execution_mode
    }
    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        let index = input["index"].as_u64().unwrap() as usize;
        self.entered.send(index).unwrap();
        self.release[index].acquire().await.unwrap().forget();
        let result = ToolResult::success(format!("result-{index}"));
        self.completed.send(index).unwrap();
        if let Some(delivery) = &self.delivery {
            delivery.acquire().await.unwrap().forget();
        }
        Ok(result)
    }
}
impl GateModel {
    /// What the provider's request stored for the checkpoint, as a sent request would.
    fn record_input(
        &self,
        invocation: &AgentInvocationContext,
        messages: &[Message],
        tools: &[ToolSpec],
    ) {
        *self.input.lock().unwrap() = Some(ProviderInput {
            profile: "test".into(),
            protocol: model::ApiProtocol::OpenAiCompletions,
            edit_tool: config::EditToolConfig::Edit,
            affinity_key: invocation.run_id.clone(),
            replay: None,
            request: ChatRequest {
                sdk_boundary: None,
                model: "test".into(),
                messages: messages.to_vec(),
                tools: tools.to_vec(),
                tool_choice: None,
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                output_schema: None,
                observation: None,
                responses_replay: None,
                access_program: None,
            },
        });
    }

    pub(super) fn new(admission: bool, count: usize) -> Self {
        Self {
            admission,
            admission_calls: AtomicUsize::new(0),
            admission_entered: Notify::new(),
            admission_release: Semaphore::new(0),
            calls: AtomicUsize::new(0),
            count,
            entered: Notify::new(),
            release: Semaphore::new(0),
            input: Mutex::default(),
            quota: Mutex::default(),
            prepare_calls: AtomicUsize::new(0),
            gate_prepare: std::sync::atomic::AtomicBool::new(false),
            prepare_entered: Notify::new(),
            prepare_release: Semaphore::new(0),
            script: Mutex::default(),
            script_entered: Notify::new(),
            pins: Mutex::default(),
        }
    }
}

pub(super) struct Fixture {
    pub(super) _dir: test_socket_dir::SplitDir,
    pub(super) config: storage::StorageConfig,
    pub(super) _storage: storage::Storage,
    pub(super) runtime: AgentRuntime,
    pub(super) model: Arc<GateModel>,
    pub(super) live: Option<crate::compose::SwitchableModel>,
    pub(super) entered: mpsc::UnboundedReceiver<usize>,
    pub(super) completed: mpsc::UnboundedReceiver<usize>,
    pub(super) release: Vec<Arc<Semaphore>>,
}
impl Fixture {
    pub(super) fn for_s2(count: usize, admission: bool) -> Self {
        let fixture = Self::with_admission(count, admission);
        fixture.model.admission_release.add_permits(128);
        fixture
    }
    pub(super) fn new(count: usize) -> Self {
        Self::with_admission(count, false)
    }
    pub(super) fn with_admission(count: usize, admission: bool) -> Self {
        Self::with_approval(count, admission, false)
    }
    pub(super) fn with_approval(count: usize, admission: bool, approval: bool) -> Self {
        Self::with_execution_mode(count, admission, approval, ToolExecutionMode::Shared)
    }
    pub(super) fn with_execution_mode(
        count: usize,
        admission: bool,
        approval: bool,
        execution_mode: ToolExecutionMode,
    ) -> Self {
        Self::with_outcome_delivery(count, admission, approval, execution_mode, None)
    }
    pub(super) fn with_outcome_delivery(
        count: usize,
        admission: bool,
        approval: bool,
        execution_mode: ToolExecutionMode,
        delivery: Option<Arc<Semaphore>>,
    ) -> Self {
        Self::build(count, admission, approval, execution_mode, delivery, false)
    }

    /// A fixture whose runtime runs on a model a reload can replace, over the same stub.
    pub(super) fn with_live_model(count: usize) -> Self {
        Self::build(count, false, false, ToolExecutionMode::Shared, None, true)
    }

    fn build(
        count: usize,
        admission: bool,
        approval: bool,
        execution_mode: ToolExecutionMode,
        delivery: Option<Arc<Semaphore>>,
        live: bool,
    ) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("runs.db"),
            // Keep buffered usage pending until a synchronous writer boundary.
            flush_interval: std::time::Duration::from_secs(86_400),
            flush_max_pending: usize::MAX,
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(256));
        let model = Arc::new(GateModel::new(admission, count));
        let (entered_tx, entered) = mpsc::unbounded_channel();
        let (completed_tx, completed) = mpsc::unbounded_channel();
        let release: Vec<_> = (0..count).map(|_| Arc::new(Semaphore::new(0))).collect();
        let mut executor = ToolExecutor::new(bus.clone());
        if approval {
            executor.set_policy(
                sandbox::ApprovalPolicy::standard(sandbox::ApprovalMode::OnRequest)
                    .with_override("read", sandbox::PolicyDecision::Ask),
            );
            executor.set_approval_gate(sandbox::ApprovalGate::new(
                bus.clone(),
                std::time::Duration::from_secs(300),
            ));
        }
        executor
            .register(Arc::new(GateRead {
                entered: entered_tx,
                completed: completed_tx,
                release: release.clone(),
                execution_mode,
                delivery,
            }))
            .unwrap();
        let switchable = live.then(|| crate::compose::SwitchableModel::new(model.clone()));
        let execution: Arc<dyn crate::AgentModel> = match &switchable {
            Some(live) => Arc::new(live.clone()),
            None => model.clone(),
        };
        let runtime = AgentRuntime::new(bus, Arc::new(executor), execution)
            .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
        Self {
            _dir: dir,
            config,
            _storage: storage,
            runtime,
            model,
            live: switchable,
            entered,
            completed,
            release,
        }
    }
    pub(super) fn start(&self) -> RunId {
        self.runtime.delegate_background(
            Role::Worker,
            "work".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
    }
    pub(super) async fn cleanup(&self, run: RunId) {
        match self.runtime.cancel(run) {
            Err(RuntimeError::RestartBusy) => {
                self.runtime
                    .fence_dispatch_shutdown(|| async { Ok::<_, String>(()) })
                    .await
                    .unwrap();
                self.runtime.cancel(run).unwrap();
            }
            result => result.unwrap(),
        }
        if let Err(error) = self.runtime.wait(run).await {
            assert!(matches!(error, RuntimeError::RunTerminated { .. }));
            assert!(!self.intent(run).active);
        }
    }
    pub(super) fn intent(&self, run: RunId) -> ResumeIntent {
        self.runtime
            .resume_intents()
            .unwrap()
            .into_iter()
            .find(|intent| intent.run_id == run)
            .unwrap()
    }
}
