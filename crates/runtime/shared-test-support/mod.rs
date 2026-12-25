#![allow(dead_code)]

pub mod mock_openai;
pub mod review_policy;
pub mod single_question;
pub use single_question::{AnswerOutcome, SingleQuestion, SingleStorageQuestion};

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use agents::Role;
use async_trait::async_trait;
use event_bus::{Event, EventBus, EventKind, EventReceiver, ToolEvent};
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole, ToolSpec, Usage,
};
// Unit-test inclusion supplies the runtime alias; integration tests use the extern crate.
#[allow(unused_imports)]
use super::*;
use runtime::{
    AgentInvocationContext, AgentModel, ExecutionPolicy, RuntimeError, SandboxFactory,
    WorkspaceMounts,
};
#[allow(unused_imports)]
use runtime::{AgentRuntime, AnswerQuestionError, GroupAnswerOutcome, RunId};
use sandbox::{DirectSandbox, Sandbox, SandboxError};
use tempfile::TempDir;
use tokio::sync::{Mutex, Notify, watch};
use tokio::time::{Duration, timeout};

pub struct ScriptedModel {
    script: Mutex<VecDeque<Result<ChatResponse, RuntimeError>>>,
    keyed: Mutex<HashMap<String, VecDeque<Result<ChatResponse, RuntimeError>>>>,
    keyed_gates: Mutex<HashMap<String, Arc<Notify>>>,
    observed: Mutex<Vec<Vec<Message>>>,
    observed_tools: Mutex<Vec<Vec<ToolSpec>>>,
    observed_count: watch::Sender<usize>,
    gate: Option<Arc<Notify>>,
    selected_model: Option<String>,
    chain_models: Option<Vec<String>>,
}

struct RecordingSandboxFactory {
    mounts: Arc<std::sync::Mutex<Vec<WorkspaceMounts>>>,
}

impl SandboxFactory for RecordingSandboxFactory {
    fn build(
        &self,
        _policy: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        self.mounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(mounts.clone());
        Ok(Arc::new(DirectSandbox::new_unchecked()))
    }
}

impl ScriptedModel {
    pub fn new(script: impl IntoIterator<Item = Result<ChatResponse, RuntimeError>>) -> Self {
        Self {
            script: Mutex::new(script.into_iter().collect()),
            keyed: Mutex::new(HashMap::new()),
            keyed_gates: Mutex::new(HashMap::new()),
            observed: Mutex::new(Vec::new()),
            observed_tools: Mutex::new(Vec::new()),
            observed_count: watch::channel(0).0,
            gate: None,
            selected_model: None,
            chain_models: None,
        }
    }

    pub fn gated(
        script: impl IntoIterator<Item = Result<ChatResponse, RuntimeError>>,
        gate: Arc<Notify>,
    ) -> Self {
        Self {
            script: Mutex::new(script.into_iter().collect()),
            keyed: Mutex::new(HashMap::new()),
            keyed_gates: Mutex::new(HashMap::new()),
            observed: Mutex::new(Vec::new()),
            observed_tools: Mutex::new(Vec::new()),
            observed_count: watch::channel(0).0,
            gate: Some(gate),
            selected_model: None,
            chain_models: None,
        }
    }

    pub fn with_selected_model(mut self, model: &str) -> Self {
        self.selected_model = Some(model.to_owned());
        self
    }

    /// Declares the role's whole model chain, as a routed model would report it.
    pub fn with_chain_models(mut self, models: &[&str]) -> Self {
        self.chain_models = Some(models.iter().map(|model| (*model).to_owned()).collect());
        self
    }

    pub async fn add_keyed(
        &self,
        marker: &str,
        script: impl IntoIterator<Item = Result<ChatResponse, RuntimeError>>,
    ) {
        self.keyed
            .lock()
            .await
            .insert(marker.to_string(), script.into_iter().collect());
    }

    pub async fn gate_key(&self, marker: &str, gate: Arc<Notify>) {
        self.keyed_gates
            .lock()
            .await
            .insert(marker.to_string(), gate);
    }

    pub async fn observed(&self) -> Vec<Vec<Message>> {
        self.observed.lock().await.clone()
    }

    /// The tool definitions of every request, in request order.
    pub async fn observed_tools(&self) -> Vec<Vec<ToolSpec>> {
        self.observed_tools.lock().await.clone()
    }

    pub async fn wait_for_request(&self, index: usize) -> Vec<Message> {
        let mut count = self.observed_count.subscribe();
        count
            .wait_for(|count| *count > index)
            .await
            .expect("model remains alive while waiting for its request");
        self.observed.lock().await[index].clone()
    }
}

#[async_trait]
impl AgentModel for ScriptedModel {
    async fn complete(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.observed_tools.lock().await.push(tools.to_vec());
        {
            let mut observed = self.observed.lock().await;
            observed.push(messages.to_vec());
            self.observed_count.send_replace(observed.len());
        }
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }

        let marker = messages
            .iter()
            .find(|message| message.role == MessageRole::User)
            .and_then(|message| {
                message.content.iter().find_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    ContentBlock::Compaction { .. } => {
                        tracing::warn!("この処理では compaction block をスキップします");
                        None
                    }
                    ContentBlock::Image { .. }
                    | ContentBlock::Reasoning { .. }
                    | ContentBlock::Anthropic { .. }
                    | ContentBlock::ResponsesReasoning { .. }
                    | ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. } => None,
                })
            });
        if let Some(marker) = marker {
            // ルーティングは先頭 User テキストの「prefix 一致」。部分一致 (contains) だと
            // compaction summarizer の要約要求 (本文に元 goal 文字列を含む) が誤ルーティング
            // され、run の scripted reply を消費してしまう (compaction_engine 回帰)。
            let gate = self
                .keyed_gates
                .lock()
                .await
                .iter()
                .find_map(|(key, gate)| marker.starts_with(key).then(|| Arc::clone(gate)));
            if let Some(gate) = gate {
                gate.notified().await;
            }
            let mut keyed = self.keyed.lock().await;
            let key = keyed
                .keys()
                .filter(|key| marker.starts_with(key.as_str()))
                .max_by_key(|key| key.len())
                .cloned();
            if let Some(script) = key.and_then(|key| keyed.get_mut(&key)) {
                return script.pop_front().unwrap_or_else(|| {
                    Err(RuntimeError::Model {
                        reason: format!("script exhausted for {marker}"),
                    })
                });
            }
        }

        self.script.lock().await.pop_front().unwrap_or_else(|| {
            Err(RuntimeError::Model {
                reason: "script exhausted".to_string(),
            })
        })
    }

    fn chain_models(&self, role: Role, category: Option<&str>) -> Vec<String> {
        self.chain_models
            .clone()
            .unwrap_or_else(|| vec![self.selected_model(role, category)])
    }

    fn selected_model(&self, role: Role, _category: Option<&str>) -> String {
        self.selected_model
            .clone()
            .unwrap_or_else(|| format!("scripted-{}", role.name().to_lowercase()))
    }
}

pub fn text_response(text: &str, finish_reason: FinishReason) -> ChatResponse {
    response(
        vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        finish_reason,
    )
}

pub fn reasoning_response(
    reasoning: &str,
    text: &str,
    finish_reason: FinishReason,
) -> ChatResponse {
    response(
        vec![
            ContentBlock::Reasoning {
                text: reasoning.into(),
                replay: None,
            },
            ContentBlock::Text { text: text.into() },
        ],
        finish_reason,
    )
}

pub fn tool_response(id: &str, name: &str, input: serde_json::Value) -> ChatResponse {
    response(
        vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input,
        }],
        FinishReason::ToolUse,
    )
}

pub fn tool_responses(
    uses: impl IntoIterator<Item = (&'static str, &'static str, serde_json::Value)>,
) -> ChatResponse {
    response(
        uses.into_iter()
            .map(|(id, name, input)| ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
            })
            .collect(),
        FinishReason::ToolUse,
    )
}

fn response(content: Vec<ContentBlock>, finish_reason: FinishReason) -> ChatResponse {
    ChatResponse {
        usage_reported: true,
        message: Message {
            role: MessageRole::Assistant,
            content,
        },
        usage: Usage::default(),
        finish_reason,
    }
}

pub async fn collect_events(receiver: &mut EventReceiver, count: usize) -> Vec<Event> {
    let mut events = Vec::with_capacity(count);
    while events.len() < count {
        let event = timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("event timeout")
            .expect("event receiver remains open");
        events.push(event);
    }
    events
}

/// run 完了後にバス上に残ったイベントをすべて回収する。
///
/// `wait` 完了後は Tool / Lifecycle イベントがすべて発行済みなので、
/// 短いタイムアウトで `recv` を枯渇させて presence/absence アサーションに使う。
/// イベント総数は実装詳細に依存するため固定カウントで回収しない。
pub async fn drain_events(receiver: &mut EventReceiver) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(Ok(event)) = timeout(Duration::from_millis(100), receiver.recv()).await {
        events.push(event);
    }
    events
}

/// ApprovalRequested を待って ApprovalResolved で応答するタスクを起動する。
///
/// `receiver` は呼び出し側が `delegate_background` の前に subscribe したものを
/// 受け取る (承認要求の取りこぼしを防ぐため)。最初の 1 件の承認要求に応答すると
/// 終了する。
pub fn spawn_approval_responder(
    bus: Arc<EventBus>,
    mut receiver: EventReceiver,
    approved: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let event = receiver.recv().await.expect("承認要求を受信できるはずです");
            if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) = event.kind {
                sandbox::approval::ApprovalRegistry::for_bus(&bus)
                    .resolve_presented(
                        &(call_id),
                        approved,
                        sandbox::approval::ApprovalProvenance::CLI,
                    )
                    .expect("resolve live approval");
                return;
            }
        }
    })
}

/// run スコープ相関キー (`{run_id}:{call_id}`) を待って 1 件だけ承認する応答者。
///
/// `prefix` (例: `format!("{run_id}:")`) に一致する要求だけを承認し、他 run の
/// 要求には応答しない。相関キーが run スコープ化される前の実装では 2 run の要求が
/// 同一生 call_id になり接頭辞一致しないため、prefix 不一致の要求を 2 件観測した
/// 時点で先頭の要求を 1 回だけ resolve する。このとき単一の ApprovalResolved が
/// 両 gate に受理されてしまい、横取り回帰がタイムアウトなしで失敗として顕在化する
/// (run スコープ化後は 2 run の要求が必ず異なる key のため、この分岐に到達しない)。
pub fn spawn_run_scoped_approval_responder(
    bus: Arc<EventBus>,
    mut receiver: EventReceiver,
    prefix: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut unmatched: Option<String> = None;
        loop {
            let event = receiver.recv().await.expect("承認要求を受信できるはずです");
            if let EventKind::Tool(ToolEvent::ApprovalRequested { call_id, .. }) = event.kind {
                if call_id.starts_with(&prefix) {
                    sandbox::approval::ApprovalRegistry::for_bus(&bus)
                        .resolve_presented(
                            &(call_id),
                            true,
                            sandbox::approval::ApprovalProvenance::CLI,
                        )
                        .expect("resolve live approval");
                    return;
                }
                if let Some(stored) = unmatched {
                    sandbox::approval::ApprovalRegistry::for_bus(&bus)
                        .resolve_presented(
                            &(stored),
                            true,
                            sandbox::approval::ApprovalProvenance::CLI,
                        )
                        .expect("resolve live approval");
                    return;
                }
                unmatched = Some(call_id);
            }
        }
    })
}

pub fn recording_factory() -> (
    Arc<dyn SandboxFactory>,
    Arc<std::sync::Mutex<Vec<WorkspaceMounts>>>,
) {
    let mounts = Arc::new(std::sync::Mutex::new(Vec::new()));
    (
        Arc::new(RecordingSandboxFactory {
            mounts: Arc::clone(&mounts),
        }),
        mounts,
    )
}

struct GatedSandboxFactory {
    entered: std::sync::mpsc::Sender<()>,
    proceed: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl SandboxFactory for GatedSandboxFactory {
    fn build(
        &self,
        _policy: &ExecutionPolicy,
        _mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn Sandbox>, SandboxError> {
        let _ = self.entered.send(());
        let _ = self
            .proceed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv();
        Ok(Arc::new(DirectSandbox::new_unchecked()))
    }
}

/// build 開始を通知し、proceed 送信まで build を停止する factory を返す。
pub fn gated_factory() -> (
    Arc<dyn SandboxFactory>,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    (
        Arc::new(GatedSandboxFactory {
            entered: entered_tx,
            proceed: std::sync::Mutex::new(proceed_rx),
        }),
        entered_rx,
        proceed_tx,
    )
}

pub fn init_git_repo() -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).expect("リポジトリ用ディレクトリを作成できる");
    assert!(git(&repo, &["init"]).status.success());
    assert!(
        git(&repo, &["config", "user.name", "Evorch Test"])
            .status
            .success()
    );
    assert!(
        git(&repo, &["config", "user.email", "evorch@example.invalid"])
            .status
            .success()
    );
    fs::write(repo.join("README.md"), "# test\n").expect("初期ファイルを書き込める");
    assert!(git(&repo, &["add", "README.md"]).status.success());
    assert!(git(&repo, &["commit", "-m", "initial"]).status.success());
    (temp, repo)
}

pub fn git(repo: &Path, args: &[&str]) -> Output {
    let mut command = Command::new("git");
    // Hooks export repository-local Git variables; fixtures must never use that repository.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git を実行できる")
}

/// Loads the long coding-session fixture used by compaction fidelity (AC3)
/// and continuation (AC9) tests of issue #63.
///
/// Provenance: the fixture shape is derived from opencode (sst/opencode)
/// compaction summary+tail layout, senpi/pi-mono `CompactionEntry` +
/// `firstKeptEntryId` cut-point rules (a tail cut must not sever an open tool
/// pair), and the omo compress section model (Goal / Tasks / Decisions /
/// Files / Verification / Open items) mapped onto assistant text and user
/// tool results.
pub fn load_compaction_fixture() -> Vec<Message> {
    let raw = include_str!("compaction_long_session.json");
    serde_json::from_str(raw)
        .expect("compaction long-session fixture must parse as Vec<providers::Message>")
}

/// Keeps a durable writer alive for host-input tests that previously used only RAM.
pub struct ReviewStorage {
    storage: storage::Storage,
    config: storage::StorageConfig,
    _directory: TempDir,
}

impl ReviewStorage {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: directory.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).expect("review storage");
        Self {
            storage,
            config,
            _directory: directory,
        }
    }

    pub fn attach(&self, runtime: &runtime::AgentRuntime) {
        // An explicitly configured test store wins; never replace its failure modes.
        runtime.clone().with_run_store(
            runtime::RunStore::open(&self.config, self.storage.handle()).expect("review run store"),
        );
    }
}

/// Host provenance without allowing the unrelated chat loop to consume reviewer scripts.
pub fn review_host_run(runtime: &runtime::AgentRuntime) -> runtime::RunId {
    let run = runtime
        .delegate_chat(
            "review-fixture",
            Role::Worker,
            "Inspect the requested host command".into(),
            runtime::RunConfig::default(),
        )
        .expect("host submission");
    runtime
        .cancel(run)
        .expect("cancel unrelated agent loop before it starts");
    run
}

/// Every Agent request in `events` is explained: no legitimate boundary of a scenario may be
/// reported as unexpected.
pub fn assert_no_unexpected_input(events: &[Event]) {
    for diagnosis in agent_diagnoses(events).into_iter().flatten() {
        assert_ne!(
            diagnosis.outcome,
            event_bus::CacheInputOutcome::Unexpected,
            "a legitimate boundary must not be reported as unexpected: {diagnosis:?}"
        );
    }
}

/// What a role-chain switch to another provider or resolved model still keeps (AGENTS.md cache
/// gate): the first request to the new member may be rebuilt, but no tool call is started twice,
/// so a call completed before the switch is never dispatched again.
pub fn assert_no_tool_call_redispatched(events: &[Event]) {
    let mut started: HashMap<(Option<&str>, &str), usize> = HashMap::new();
    for event in events {
        if let EventKind::Tool(ToolEvent::ToolStarted {
            call_id, run_id, ..
        }) = &event.kind
        {
            *started
                .entry((run_id.as_deref(), call_id.as_str()))
                .or_default() += 1;
        }
    }
    assert!(!started.is_empty(), "no tool call was started");
    for ((run, call), count) in started {
        assert_eq!(
            count, 1,
            "tool call {call} of run {run:?} started {count} times"
        );
    }
}

/// The run's canonical host record (its persisted context) keeps the calls it held before a
/// role-chain switch exactly as they were, whatever the provider request after the switch shows
/// of them: `after` starts its calls and results with those of `before`, each call with its
/// input and each result with its body. `calls` names calls that `before` must hold as
/// completed, so the comparison is never vacuous.
pub fn assert_host_record_keeps_calls(before: &[Message], after: &[Message], calls: &[&str]) {
    let tool_blocks = |messages: &[Message]| -> Vec<ContentBlock> {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| {
                matches!(
                    block,
                    ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
                )
            })
            .cloned()
            .collect()
    };
    let kept = tool_blocks(before);
    for call in calls {
        assert!(
            kept.iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { id, .. } if id == call)),
            "the record before the switch has no call {call}"
        );
        assert!(
            kept.iter().any(|block| matches!(
                block,
                ContentBlock::ToolResult { tool_call_id, is_error: false, .. } if tool_call_id == call
            )),
            "the record before the switch has no completed result of {call}"
        );
    }
    let now = tool_blocks(after);
    assert!(
        now.len() >= kept.len() && now[..kept.len()] == kept[..],
        "the host record changed or lost calls completed before the switch:\nbefore: {kept:?}\nafter: {now:?}"
    );
}

/// The input diagnosis of every Agent request in `events`, in send order. An Agent request
/// without a diagnosis (no observation handle) is `None`.
pub fn agent_diagnoses(events: &[Event]) -> Vec<Option<event_bus::CacheInputDiagnosis>> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(event_bus::ProviderEvent::RequestStarted {
                purpose: Some(event_bus::RequestPurpose::Agent),
                cache_input,
                ..
            }) => Some(cache_input.clone()),
            _ => None,
        })
        .collect()
}
