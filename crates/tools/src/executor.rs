//! ツール実行の窓口（ToolExecutor）。
//!
//! 登録されたツールへの引数スキーマ検証、イベントバスへの開始・完了イベント
//! 発行、結果本文の制御マーカエスケープ（ADR 0008）を一貫して担う。ツールの
//! 実行は必ずこの Executor 経由で行うこと。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use event_bus::{Event, EventBus, ToolEvent};
use sandbox::{
    Action, ApprovalGate, ApprovalOutcome, ApprovalPolicy, Capabilities, Sandbox, SandboxConfig,
    SandboxError, resolve,
};

use crate::error::ToolError;
use crate::network_guard::{DestinationChecks, NetworkGuardError};
use crate::origin::derive_content_origin;
use crate::post_edit::{PostEditHook, PostEditInput, PostEditOutcome};
use crate::remote_route::{RemoteRoute, Route};
use crate::result::{RetryInterruption, ToolResult};
use crate::sanitize::{escape_control_markers, escape_control_markers_in_value};
use crate::schema;
use crate::tool::{BuiltinTool, Permissions, Tool, ToolExecutionMode};
use crate::tools::{
    ApplyPatch, CodeSymbols, Edit, GitDiff, Grep, Read, RunJs, Shell, WebFetch, WebSearch, Write,
};

#[cfg(test)]
mod browser_observation_tests;
#[cfg(test)]
mod fd_binding_tests;
mod prepared;
mod remote;
#[cfg(test)]
mod remote_post_tests;
#[cfg(test)]
mod remote_route_tests;
mod specs;
mod workspace_boundary;
pub use prepared::{PreparedToolCall, ValidatedToolCall};
pub use specs::ToolSpec;

/// Internal policy identity, never a model-visible tool or an approval dialog.
pub const COMMENT_CHECKER_TOOL_NAME: &str = "comment_checker";

struct PolicyCheckedPostEditHook {
    inner: Arc<dyn PostEditHook>,
    policy: ApprovalPolicy,
}

#[async_trait::async_trait]
impl PostEditHook for PolicyCheckedPostEditHook {
    async fn check(&self, input: &PostEditInput) -> PostEditOutcome {
        let capabilities = Capabilities {
            fs_read: false,
            fs_write: false,
            process_spawn: true,
            network: false,
        };
        match resolve(
            self.policy
                .classify(COMMENT_CHECKER_TOOL_NAME, &capabilities),
            self.policy.mode(),
        ) {
            Action::Proceed | Action::AskOnFailure => self.inner.check(input).await,
            // Advisory checks never prompt, retry or fail the successful edit.
            Action::Deny | Action::AskFirst => PostEditOutcome::Pass,
        }
    }

    async fn drain(&self) {
        self.inner.drain().await;
    }

    fn take_unavailable_notification(&self) -> bool {
        self.inner.take_unavailable_notification()
    }
}

/// Synchronous callers must wait for a terminal outcome; only model tool calls
/// opt into returning a continuing shell job after ten seconds or host input.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ShellWaitPolicy {
    #[default]
    UntilTerminal,
    AutoYield,
}

/// Run-scoped host-input wakeup. The runtime owns ordering and delivery; this
/// signal only releases a shell wait, never cancels or acknowledges input.
pub trait ShellInputControl: std::fmt::Debug + Send + Sync {
    fn begin_wait(&self) -> tokio::sync::watch::Receiver<bool>;

    /// Resolves once input that should end a shell wait (a model start or a
    /// `poll`) is pending: host input by default, plus whatever else the runtime
    /// routes to the caller (a parent's message). Creating the future reserves
    /// pending host input like [`Self::begin_wait`]; like it, this consumes nothing.
    fn wait_for_input(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let mut input = self.begin_wait();
        Box::pin(async move {
            if input.wait_for(|pending| *pending).await.is_err() {
                std::future::pending::<()>().await;
            }
        })
    }
}

/// ツール実行時の文脈情報。
///
/// [`ToolExecutor::execute`] の必須引数であり、呼び出し元 (AgentRun) が
/// その実行を一意に識別する `run_id` を運ぶ。Executor は `ToolStarted` /
/// `ToolCompleted` イベントへこの値を stamp し、イベントと run の相関を
/// 可能にする。
#[derive(Debug, Default, Clone)]
pub struct ToolExecutionContext {
    /// 実行元 AgentRun の識別子 (例: `run-7`)。
    pub run_id: String,
    /// 実行元スレッドの識別子。スレッド相関が利用できない場合は `None`。
    pub thread_id: Option<String>,
    pub call_id: Option<String>,
    /// この呼び出しを起こした親ツール呼び出し (例: `run_js`) の ID。
    /// `ToolStarted` / `ToolCompleted` へ stamp する。通常の呼び出しでは `None`。
    pub parent_call_id: Option<String>,
    pub shell_wait_policy: ShellWaitPolicy,
    pub shell_input: Option<Arc<dyn ShellInputControl>>,
    /// Runs the tool calls a `run_js` program makes. Set by the runtime for `run_js` only.
    pub run_js_host: Option<Arc<dyn crate::tools::run_js::RunJsHost>>,
    /// Told which files the built-in file tools read and changed. Internal to the
    /// runtime: it never changes a tool's schema, arguments or result.
    pub file_access_observer: Option<Arc<dyn crate::file_observation::FileAccessObserver>>,
    pub browser_upload_approval: Option<Arc<BrowserUploadApproval>>,
    /// The file targets this call may open under the run's boundary. The executor
    /// sets it on every call, so a value placed here by a caller never survives.
    pub file_scope: crate::file_scope::FileScope,
    /// Video access for a plain `read` call. The executor passes it on only to a
    /// `read` that no other tool started; elsewhere it is `None`, and a `read` without
    /// it treats a video like any other file. Not compared by `PartialEq`.
    pub video: Option<crate::video::VideoAccess>,
    /// Set by the runtime when it runs the model's own `read` while no video reading was
    /// offered to the model: such a `read` refuses a video file with a reason instead of
    /// reading it as text. Like `video` it reaches only a plain `read`; every other call, a
    /// `run_js` program's included, reads as before. Not compared by `PartialEq`.
    pub refuse_video: bool,
    /// Set for a call of an executor confined by [`ToolExecutor::deny_host_access`]; the
    /// executor overwrites it on every call. Not compared by `PartialEq`.
    pub host_access_denied: bool,
    /// The project of the executor's file boundary and its live read-only flag, which the
    /// shell and its jobs follow; the executor overwrites it on every call. Not compared
    /// by `PartialEq`.
    pub project_read_only: Option<crate::untrusted::ProjectWrites>,
    /// Which destinations `web_fetch` and `web_search` refuse. Only
    /// [`PreparedToolCall::with_web_destination_checks`] can relax it; every other entry
    /// point of the executor puts it back to `Enforced`. Not compared by `PartialEq`.
    pub web_destination_checks: DestinationChecks,
}

pub use crate::tools::browser::BrowserUploadApproval;

impl ToolExecutionContext {
    /// Whether the run's project is read-only because it is not approved, as of now.
    pub fn project_read_only_now(&self) -> bool {
        self.unapproved_project().is_some()
    }

    /// The run's project root, while it is not approved.
    pub(crate) fn unapproved_project(&self) -> Option<&std::path::Path> {
        self.project_read_only
            .as_ref()
            .filter(|project| project.read_only.get())
            .map(|project| project.root.as_path())
    }
}

/// The video access a call may use: only a plain `read`, not one a `run_js` program
/// started.
pub(crate) fn video_for_call(
    ctx: &ToolExecutionContext,
    tool_name: &str,
) -> Option<crate::video::VideoAccess> {
    ctx.video
        .clone()
        .filter(|_| ctx.parent_call_id.is_none() && tool_name == "read")
}

/// Whether a call refuses a video file: only a plain `read` the runtime marked.
pub(crate) fn refuse_video_for_call(ctx: &ToolExecutionContext, tool_name: &str) -> bool {
    ctx.refuse_video && ctx.parent_call_id.is_none() && tool_name == "read"
}

impl PartialEq for ToolExecutionContext {
    fn eq(&self, other: &Self) -> bool {
        self.run_id == other.run_id
            && self.thread_id == other.thread_id
            && self.call_id == other.call_id
            && self.parent_call_id == other.parent_call_id
            && self.shell_wait_policy == other.shell_wait_policy
    }
}
impl Eq for ToolExecutionContext {}

/// ツールとコンパイル済みスキーマ検証器の登録エントリ。
#[derive(Clone)]
struct RegisteredTool {
    /// 登録されたツール。
    tool: Arc<dyn Tool>,
    /// [`Tool::schema`] をコンパイルした検証器。
    validator: Arc<jsonschema::Validator>,
    /// 検証器の元のスキーマ。検証前に任意の欄の `null` を取り除くために使う。
    schema: serde_json::Value,
}

/// ツール実行の窓口。
///
/// [`ToolExecutor::execute`] は次の順で処理する:
/// 1. 未登録のツール名なら [`ToolError::UnknownTool`]（イベント発行なし）
/// 2. `ToolStarted` をイベントバスへ発行
/// 3. 引数を検証し、違反なら `ToolCompleted(is_error=true)` を発行して
///    [`ToolError::InvalidArgs`] を返す
/// 4. ツールを実行し、失敗なら `ToolCompleted(is_error=true)` を発行して
///    エラーを伝播する
/// 5. 成功なら権限宣言から出力の由来を機械導出し (AC5)、本文と detail 内の
///    文字列値から制御マーカをエスケープして `ToolCompleted` を発行し、
///    正規化済みの結果を返す
pub struct ToolExecutor {
    /// イベントの発行先。
    event_bus: Arc<EventBus>,
    /// ツール名から登録エントリへの対応。
    tools: HashMap<String, RegisteredTool>,
    /// ツール能力を実行操作へ分類する方針。
    policy: ApprovalPolicy,
    /// 利用者の承認応答を待つ任意のゲート。
    gate: Option<Arc<ApprovalGate>>,
    default_cwd: RwLock<Option<std::path::PathBuf>>,
    post_edit_hook: Option<Arc<dyn PostEditHook>>,
    spawn_ledger: Option<sandbox::SpawnLedger>,
    shell_cpu: Option<sandbox::ShellCpuPlacement>,
    workspace_boundary: RwLock<Option<std::path::PathBuf>>,
    file_boundary: crate::file_scope::LiveFileBoundary,
    #[cfg(test)]
    pub(crate) upload_base: Option<std::path::PathBuf>,
    file_escalation: RwLock<Option<Arc<dyn crate::tools::shell_escalation::ShellEscalationGate>>>,
    /// Set for a run confined to its own scratch: see [`ToolExecutor::deny_host_access`].
    host_access_denied: std::sync::atomic::AtomicBool,
    agent_browser: Option<(
        Arc<browser::agent::AgentBrowser>,
        crate::tools::BrowserToolOptions,
    )>,
    browser_execution: Option<Arc<browser::agent::observation::ExecutionStamp>>,
    browser_provider: Option<Arc<dyn browser::agent::PageProvider>>,
    host_tools: Vec<Arc<dyn Tool>>,
    /// Set on a run-local fork whose calls may run elsewhere: see
    /// [`ToolExecutor::with_remote_route`].
    remote: Option<Arc<dyn RemoteRoute>>,
}

#[derive(Default)]
struct DispatchShutdown {
    closed: std::sync::atomic::AtomicBool,
    nested: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl ToolExecutor {
    pub fn close_new_dispatch(bus: &EventBus) {
        bus.shared_state(DispatchShutdown::default)
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn dispatch_closed(bus: &EventBus) -> bool {
        bus.get_shared_state::<DispatchShutdown>()
            .is_some_and(|state| state.closed.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub fn nested_dispatch_excluded(bus: &EventBus, run: &str) -> bool {
        bus.get_shared_state::<DispatchShutdown>()
            .is_some_and(|state| state.nested.lock().unwrap().contains(run))
    }

    /// イベントバスを紐付いた空の実行器を生成する。
    pub fn new(event_bus: Arc<EventBus>) -> Self {
        Self {
            event_bus,
            tools: HashMap::new(),
            policy: ApprovalPolicy::allow_all(),
            gate: None,
            default_cwd: RwLock::new(None),
            post_edit_hook: None,
            spawn_ledger: None,
            shell_cpu: None,
            workspace_boundary: RwLock::new(None),
            file_boundary: Default::default(),
            #[cfg(test)]
            upload_base: None,
            file_escalation: RwLock::new(None),
            host_access_denied: std::sync::atomic::AtomicBool::new(false),
            agent_browser: None,
            browser_execution: None,
            browser_provider: None,
            host_tools: Vec::new(),
            remote: None,
        }
    }

    /// Fixed build-owned description registry, independent of role visibility.
    /// Concrete standard types prevent an external tool called "read" from
    /// becoming a builtin. Fixed host implementations explicitly opt in.
    pub fn fixed_description_names(&self) -> std::collections::BTreeSet<String> {
        use std::any::TypeId;
        let fixed = [
            TypeId::of::<Read>(),
            TypeId::of::<Edit>(),
            TypeId::of::<Write>(),
            TypeId::of::<ApplyPatch>(),
            TypeId::of::<Grep>(),
            TypeId::of::<CodeSymbols>(),
            TypeId::of::<Shell>(),
            TypeId::of::<GitDiff>(),
            TypeId::of::<WebFetch>(),
            TypeId::of::<WebSearch>(),
            TypeId::of::<crate::tools::BrowserTool>(),
        ];
        self.tools
            .iter()
            .filter(|(_, entry)| {
                fixed.contains(&std::any::Any::type_id(entry.tool.as_ref()))
                    || entry.tool.fixed_host_description()
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// ツールを登録し、スキーマを検証器としてキャッシュする。
    ///
    /// 同名ツールの再登録ではエントリごと差し替えるため、旧検証器が残る
    /// ことはない。
    ///
    /// # Errors
    ///
    /// スキーマのコンパイルに失敗した場合は [`ToolError::InvalidSchema`]、組み込みツール専用の
    /// 名前（`apply_patch`）を別の実装が名乗った場合は [`ToolError::ReservedToolName`] を返す。
    /// MCP ツールや host tool もこの経路で登録されるため、同じ検査を受ける。
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), ToolError> {
        let is_apply_patch = std::any::Any::type_id(tool.as_ref())
            == std::any::TypeId::of::<crate::tools::ApplyPatch>();
        if BuiltinTool::reserving(tool.name()).is_some() && !is_apply_patch {
            return Err(ToolError::ReservedToolName {
                name: tool.name().to_owned(),
            });
        }
        let schema = tool.schema();
        let validator = schema::compile(tool.name(), &schema)?;
        // The file boundary resolves apply_patch paths against this executor's
        // workspace, so the tool must apply them against the same one.
        if is_apply_patch && let Some(cwd) = self.default_cwd() {
            tool.set_default_cwd(cwd);
        }
        tool.set_event_bus(Arc::clone(&self.event_bus));
        if let Some(ledger) = &self.spawn_ledger {
            tool.set_spawn_ledger(ledger.clone());
        }
        self.tools.insert(
            tool.name().to_owned(),
            RegisteredTool {
                tool,
                validator: Arc::new(validator),
                schema,
            },
        );
        Ok(())
    }

    /// Fork configuration and registered tools without mutating the shared base.
    /// Additional run-local tools are deliberately NOT inherited as host tools.
    pub fn fork_with_run_tools(
        &self,
        additions: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Result<Self, ToolError> {
        let mut fork = Self {
            event_bus: self.event_bus.clone(),
            tools: self.tools.clone(),
            policy: self.policy.clone(),
            gate: self.gate.clone(),
            default_cwd: RwLock::new(
                self.default_cwd
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            post_edit_hook: self.post_edit_hook.clone(),
            spawn_ledger: self.spawn_ledger.clone(),
            shell_cpu: self.shell_cpu.clone(),
            workspace_boundary: RwLock::new(
                self.workspace_boundary
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            file_boundary: Arc::new(RwLock::new(
                self.file_boundary
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            )),
            #[cfg(test)]
            upload_base: self.upload_base.clone(),
            file_escalation: RwLock::new(
                self.file_escalation
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
            agent_browser: self.agent_browser.clone(),
            browser_execution: self.browser_execution.clone(),
            browser_provider: self.browser_provider.clone(),
            host_access_denied: std::sync::atomic::AtomicBool::new(
                self.host_access_denied
                    .load(std::sync::atomic::Ordering::SeqCst),
            ),
            host_tools: self.host_tools.clone(),
            remote: self.remote.clone(),
        };
        for tool in additions {
            if fork.tools.contains_key(tool.name()) {
                return Err(ToolError::InvalidSchema {
                    tool_name: tool.name().to_owned(),
                    detail: "run-local tool name collision".into(),
                });
            }
            fork.register(tool)?;
        }
        Ok(fork)
    }

    /// read / write / edit / apply_patch / grep / shell / git_diff の 7 標準ツールを登録した
    /// 実行器を生成する。
    ///
    /// 低レベルなサンドボックス注入 API である。渡された `Arc<dyn Sandbox>` は
    /// 検証・変換されずそのまま使われるため、隔離なしの `DirectSandbox` も
    /// 注入できる。テスト・記録用サンドボックス・独自統合向けであり、
    /// production の呼び出し元は必ず `with_production_sandbox` を使うこと。
    /// web_search / web_fetch が必要な呼び出し元は返り値に
    /// [`ToolExecutor::with_web_tools`] を連鎖させること。
    ///
    /// # Panics
    ///
    /// 標準ツールのスキーマがコンパイルできない場合のみ panic する。標準ツールの
    /// スキーマは `tools::tools::tests::all_standard_tool_schemas_compile` で
    /// コンパイル可能を検証済みのため、到達しない経路である。
    pub fn with_standard_tools(event_bus: Arc<EventBus>, sandbox: Arc<dyn Sandbox>) -> Self {
        Self::with_standard_tools_in(event_bus, sandbox, None)
    }

    pub fn with_standard_tools_in(
        event_bus: Arc<EventBus>,
        sandbox: Arc<dyn Sandbox>,
        default_cwd: Option<std::path::PathBuf>,
    ) -> Self {
        let default_cwd = default_cwd.map(absolute_root);
        let mut executor = Self::new(event_bus);
        let shell = Shell::new(Arc::clone(&sandbox));
        let shell = match default_cwd.clone() {
            Some(cwd) => shell.with_default_cwd(cwd),
            None => shell,
        };
        let [edit, write, apply_patch] = executor.post_edit_tools();
        let standard: [Arc<dyn Tool>; 9] = [
            Arc::new(Read),
            edit,
            write,
            apply_patch,
            Arc::new(Grep::default()),
            Arc::new(CodeSymbols::default()),
            Arc::new(shell),
            Arc::new(GitDiff::new(sandbox)),
            Arc::new(RunJs::new()),
        ];
        for tool in standard {
            executor
                .register(tool)
                // SAFE-EXPECT: 標準スキーマは全件をクレート内テストでコンパイル検証している。
                .expect("標準ツールのスキーマは all_standard_tool_schemas_compile でコンパイル可能を検証済み");
        }
        if let Some(cwd) = default_cwd {
            executor.set_default_cwd(cwd);
        }
        executor
    }

    /// Attach a shared hook to registered standard Write/Edit/ApplyPatch tools. None
    /// restores their hook-free behavior without changing tool schemas or permissions.
    pub fn with_post_edit_hook(mut self, hook: Option<Arc<dyn PostEditHook>>) -> Self {
        if let (Some(hook), Some(ledger)) = (&hook, &self.spawn_ledger) {
            hook.set_spawn_ledger(ledger.clone());
        }
        self.post_edit_hook = hook;
        self.refresh_post_edit_tools();
        self
    }

    /// Register every process the tools of this executor start, and the
    /// supervisors that watch them, in the core's ledger; none starts once its
    /// spawn fence is closed. Applies to the tools and post-edit hook already
    /// installed and to those installed later, and to forks of this executor.
    #[must_use]
    pub fn with_spawn_ledger(mut self, ledger: sandbox::SpawnLedger) -> Self {
        for registered in self.tools.values() {
            registered.tool.set_spawn_ledger(ledger.clone());
        }
        if let Some(hook) = &self.post_edit_hook {
            hook.set_spawn_ledger(ledger.clone());
        }
        self.spawn_ledger = Some(ledger);
        self
    }

    #[must_use]
    pub fn with_shell_cpu(mut self, placement: Option<sandbox::ShellCpuPlacement>) -> Self {
        self.shell_cpu = placement;
        self
    }

    fn refresh_post_edit_tools(&mut self) {
        let cwd = self.default_cwd();
        for tool in self.post_edit_tools() {
            if let Some(registered) = self.tools.get_mut(tool.name()) {
                // Standard Write/Edit/ApplyPatch schemas do not depend on the hook.
                // The fresh apply_patch resolves relative paths against the run's
                // workspace, so it needs the workspace the old instance had.
                if let Some(cwd) = &cwd {
                    tool.set_default_cwd(cwd.clone());
                }
                registered.tool = tool;
            }
        }
    }

    fn policy_checked_hook(&self) -> Option<Arc<dyn PostEditHook>> {
        self.post_edit_hook.as_ref().map(|inner| {
            Arc::new(PolicyCheckedPostEditHook {
                inner: Arc::clone(inner),
                policy: self.policy.clone(),
            }) as Arc<dyn PostEditHook>
        })
    }

    /// Reap checker supervisors before shell teardown.
    pub async fn drain_post_edit_hooks(&self) {
        if let Some(hook) = self.policy_checked_hook() {
            hook.drain().await;
        }
    }

    fn post_edit_tools(&self) -> [Arc<dyn Tool>; 3] {
        match &self.policy_checked_hook() {
            Some(hook) => [
                Arc::new(Edit.with_post_edit_hook(Arc::clone(hook))),
                Arc::new(Write.with_post_edit_hook(Arc::clone(hook))),
                Arc::new(ApplyPatch::new().with_post_edit_hook(Arc::clone(hook))),
            ],
            None => [Arc::new(Edit), Arc::new(Write), Arc::new(ApplyPatch::new())],
        }
    }

    /// Return the trusted workspace used to resolve relative tool arguments.
    pub fn default_cwd(&self) -> Option<std::path::PathBuf> {
        self.default_cwd
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 登録済みツール（shell や apply_patch）の既定作業ディレクトリを更新する。
    /// A relative `cwd` is made absolute against the process directory first,
    /// so validation and execution use the same root.
    pub fn set_default_cwd(&self, cwd: std::path::PathBuf) {
        let cwd = absolute_root(cwd);
        *self
            .default_cwd
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cwd.clone());
        for registered in self.tools.values() {
            registered.tool.set_default_cwd(cwd.clone());
        }
    }

    /// Optional fields set to a null the schema rejects are read as omitted, unless the
    /// tool opts out through [`Tool::reads_null_as_omitted`].
    fn normalize_args(&self, name: &str, mut args: serde_json::Value) -> serde_json::Value {
        if name == "edit" {
            canonicalize_edit_names(&mut args);
        }
        if let Some(registered) = self.tools.get(name)
            && registered.tool.reads_null_as_omitted()
        {
            schema::strip_null_optionals(&registered.schema, &mut args);
        }
        args
    }

    /// Resolve relative file arguments against this run's workspace, never global cwd,
    /// after [`Self::normalize_args`].
    fn scoped_args(&self, name: &str, args: serde_json::Value) -> serde_json::Value {
        let mut args = self.normalize_args(name, args);
        let root = self
            .default_cwd
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(root) = root.as_ref() else {
            return args;
        };
        let keys: &[&str] = match name {
            "read" | "write" | "edit" | "grep" | "code_symbols" => &["path"],
            "shell" | "git_diff" => &["cwd"],
            _ => &[],
        };
        if let Some(object) = args.as_object_mut() {
            for key in keys {
                if let Some(path) = object.get(*key).and_then(serde_json::Value::as_str) {
                    let path = std::path::Path::new(path);
                    // Joining "" would turn an empty path into the workspace root.
                    let empty_search_root = name == "code_symbols" && path.as_os_str().is_empty();
                    if path.is_relative() && !empty_search_root {
                        object.insert(
                            (*key).into(),
                            root.join(path).to_string_lossy().into_owned().into(),
                        );
                    }
                }
            }
            if matches!(name, "shell" | "git_diff") && !object.contains_key("cwd") {
                object.insert("cwd".into(), root.to_string_lossy().into_owned().into());
            }
        }
        args
    }

    /// Advance the durable allocator before any saved shell handle is reused
    /// as model context. Executors rebuilt later share the same state directory.
    pub fn reserve_shell_job_handles(&self, next: u64) -> Result<(), ToolError> {
        // Always protect the shared allocator, including when a custom shell
        // overrides its reservation hook or is replaced on a later turn.
        crate::shell_handles::HandleAllocator::default().reserve(next)?;
        if let Some(shell) = self.tools.get("shell") {
            shell.tool.reserve_shell_job_handles(next)
        } else {
            Ok(())
        }
    }

    /// Cancel all yielded shell processes owned by this run. Call at every
    /// terminal/cancellation boundary, even if the executor is shared.
    pub fn cancel_shell_jobs(&self, run_id: &str) {
        if let Some(shell) = self.tools.get("shell") {
            shell.tool.cancel_shell_jobs(run_id);
        }
    }

    /// Wait for real process teardown before workspace cleanup. On error the
    /// caller must retain the workspace rather than deleting a live job's cwd.
    pub async fn drain_shell_jobs(&self, run_id: &str) -> Result<(), ToolError> {
        if let Some(shell) = self.tools.get("shell") {
            shell.tool.drain_shell_jobs(run_id).await
        } else {
            Ok(())
        }
    }

    /// Stops the shell jobs started by the `run_js` call `parent_call_id` and waits
    /// until their processes are gone; the run's other jobs keep running.
    pub async fn drain_child_shell_jobs(
        &self,
        run_id: &str,
        parent_call_id: &str,
    ) -> Result<(), ToolError> {
        if let Some(shell) = self.tools.get("shell") {
            shell
                .tool
                .drain_child_shell_jobs(run_id, parent_call_id)
                .await
        } else {
            Ok(())
        }
    }

    /// Acknowledges the finished shell jobs of the `run_js` call `parent_call_id` that its
    /// result named as cut off (child call numbers `seqs`), once that result has reached
    /// the model (see `Tool::observe_child_shell_jobs`).
    pub fn observe_child_shell_jobs(&self, run_id: &str, parent_call_id: &str, seqs: &[u32]) {
        if let Some(shell) = self.tools.get("shell") {
            shell
                .tool
                .observe_child_shell_jobs(run_id, parent_call_id, seqs);
        }
    }

    /// One line per running or unread shell job of the run.
    pub fn unobserved_shell_job_summaries(&self, run_id: &str) -> Vec<String> {
        self.tools.get("shell").map_or_else(Vec::new, |shell| {
            shell.tool.unobserved_shell_job_summaries(run_id)
        })
    }

    /// Release terminal handles after durable side-effect markers have been saved.
    /// The caller must prevent a new incarnation of this run from starting first.
    pub fn release_shell_jobs(&self, run_id: &str) -> Result<(), ToolError> {
        if let Some(shell) = self.tools.get("shell") {
            shell.tool.release_shell_jobs(run_id)
        } else {
            Ok(())
        }
    }

    pub fn shell_job_snapshots(&self, run_id: &str) -> Vec<crate::ShellJobSnapshot> {
        self.tools
            .get("shell")
            .map_or_else(Vec::new, |shell| shell.tool.shell_job_snapshots(run_id))
    }
    /// Resolve a pending shell poll for diagnostics without consuming output or
    /// granting job control.
    pub fn running_shell_poll_handle(
        &self,
        ctx: &ToolExecutionContext,
        args: &serde_json::Value,
    ) -> Option<String> {
        self.shell_tool().ok()?.running_shell_poll_handle(ctx, args)
    }
    pub fn subscribe_shell_job_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.tools
            .get("shell")
            .and_then(|shell| shell.tool.subscribe_shell_job_changes())
    }
    pub async fn wait_shell_job_terminal(
        &self,
        identity: &crate::ShellJobIdentity,
    ) -> Result<crate::ShellJobSnapshot, ToolError> {
        self.tools
            .get("shell")
            .ok_or_else(|| ToolError::UnknownTool {
                name: "shell".into(),
            })?
            .tool
            .wait_shell_job_terminal(identity)
            .await
    }

    pub fn interrupt_shell_job(&self, identity: &crate::ShellJobIdentity) -> Result<(), ToolError> {
        self.shell_tool()?.interrupt_shell_job(identity)
    }
    pub fn shell_job_result(
        &self,
        identity: &crate::ShellJobIdentity,
    ) -> Result<crate::ShellJobResult, ToolError> {
        self.shell_tool()?.shell_job_result(identity)
    }
    pub fn acknowledge_shell_job_result(
        &self,
        identity: &crate::ShellJobIdentity,
    ) -> Result<(), ToolError> {
        self.shell_tool()?.acknowledge_shell_job_result(identity)
    }
    fn shell_tool(&self) -> Result<&dyn Tool, ToolError> {
        self.tools
            .get("shell")
            .map(|shell| shell.tool.as_ref())
            .ok_or_else(|| ToolError::UnknownTool {
                name: "shell".into(),
            })
    }

    pub fn has_running_shell_jobs(&self, run_id: &str) -> bool {
        self.tools
            .get("shell")
            .is_some_and(|shell| shell.tool.has_running_shell_jobs(run_id))
    }

    pub fn has_unobserved_shell_jobs(&self, run_id: &str) -> bool {
        self.tools
            .get("shell")
            .is_some_and(|shell| shell.tool.has_unobserved_shell_jobs(run_id))
    }

    pub fn take_shell_job_notifications(&self, run_id: &str) -> Vec<String> {
        self.tools.get("shell").map_or_else(Vec::new, |shell| {
            shell.tool.take_shell_job_notifications(run_id)
        })
    }

    /// Replace the variables the registered shell adds to every command.
    /// Variables the sandbox forces, such as `HOME` under bwrap, still win.
    pub fn set_shell_environment(&self, env: Vec<(String, String)>) {
        if let Some(registered) = self.tools.get("shell") {
            registered.tool.set_shell_environment(env);
        }
    }

    /// 登録済み shell に、審査ゲートと承認時だけ使う非隔離経路を設定する。
    /// File tools leaving their boundary are reviewed by the same gate.
    pub fn set_shell_escalation(
        &self,
        gate: Arc<dyn crate::tools::shell_escalation::ShellEscalationGate>,
        unsandboxed: Arc<dyn Sandbox>,
    ) {
        if self
            .host_access_denied
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        *self
            .file_escalation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&gate));
        if let Some(registered) = self.tools.get("shell") {
            registered.tool.set_shell_escalation(gate, unsandboxed);
        }
    }

    /// 標準ツールに web_search / web_fetch（production 既定構成）を追加登録する。
    /// web_search は OpenAI 資格情報があれば keyed、なければ従来の keyless 構成を使う。
    ///
    /// # Errors
    ///
    /// [`NetworkGuard`] の DNS resolver 初期化に失敗した場合は
    /// [`NetworkGuardError`] を返す（fail-closed。フォールバック登録はしない）。
    ///
    /// # Panics
    ///
    /// web ツールのスキーマがコンパイルできない場合のみ panic する。スキーマは
    /// `tools::tools::tests::web_tool_schemas_compile` でコンパイル可能を
    /// 検証済みのため、到達しない経路である。
    ///
    /// [`NetworkGuard`]: crate::network_guard::NetworkGuard
    pub fn with_web_tools(mut self) -> Result<Self, NetworkGuardError> {
        self.register(Arc::new(WebSearch::from_env_default()?))
            // SAFE-EXPECT: web スキーマは web_tool_schemas_compile でコンパイル検証済み。
            .expect("web_search のスキーマは web_tool_schemas_compile でコンパイル可能を検証済み");
        self.register(Arc::new(WebFetch::new()?))
            // SAFE-EXPECT: web スキーマは web_tool_schemas_compile でコンパイル検証済み。
            .expect("web_fetch のスキーマは web_tool_schemas_compile でコンパイル可能を検証済み");
        Ok(self)
    }

    /// Registers the agent browser tools as `config` sets, when it enables them
    /// and a Chromium or Chrome executable is found; otherwise they stay
    /// unregistered.
    ///
    /// # Errors
    /// Returns [`NetworkGuardError`] when the request guard cannot be built.
    pub fn with_browser_tools(
        self,
        config: &config::BrowserToolsConfig,
    ) -> Result<Self, NetworkGuardError> {
        if !config.enabled {
            tracing::info!("agent browser tools are disabled by [tools.browser]");
            return Ok(self);
        }
        let options = browser::agent::LaunchOptions {
            executable: config.executable.clone(),
            policy: Arc::new(crate::tools::GuardPolicy(Arc::new(
                crate::network_guard::NetworkGuard::new()?,
            ))),
            max_pages: usize::try_from(config.max_pages.get()).unwrap_or(usize::MAX),
            max_tabs: usize::try_from(config.max_tabs.get()).unwrap_or(usize::MAX),
        };
        if let Err(error) = browser::agent::AgentBrowser::detect(&options) {
            tracing::info!(%error, "agent browser tools are unavailable");
            return Ok(self);
        }
        Ok(self.with_agent_browser(
            Arc::new(browser::agent::AgentBrowser::new(options)),
            crate::tools::BrowserToolOptions {
                coordinate_actions: config.coordinate_actions,
            },
        ))
    }

    /// Registers the agent browser tools over a shared [`browser::agent::AgentBrowser`],
    /// so every executor of the process drives (and observers see) one Chromium.
    pub fn with_agent_browser(
        mut self,
        browser: Arc<browser::agent::AgentBrowser>,
        options: crate::tools::BrowserToolOptions,
    ) -> Self {
        self.agent_browser = Some((Arc::clone(&browser), options));
        self.with_browser_provider(browser, options)
    }

    /// Run-executor-only handoff of the immutable runtime incarnation. Does
    /// not launch Chromium or stamp any existing page.
    pub fn with_browser_execution(mut self, run: String, incarnation: String) -> Self {
        self.browser_execution = Some(Arc::new(browser::agent::observation::ExecutionStamp {
            run,
            incarnation,
        }));
        self
    }
    /// Registers the same agent browser tools as `parent`, if it has any.
    pub fn inherit_agent_browser(self, parent: &ToolExecutor) -> Self {
        match parent.agent_browser.clone() {
            Some((browser, options)) => self.with_agent_browser(browser, options),
            None => self,
        }
    }

    /// Registers tools the host process provides, such as the Evaluator's
    /// (ADR 0036). Executors composed later for a run inherit them through
    /// [`ToolExecutor::inherit_host_tools`].
    ///
    /// # Errors
    /// Returns [`ToolError::InvalidSchema`] when a tool's schema does not compile,
    /// or [`ToolError::ReservedToolName`] when a tool claims a built-in's name.
    pub fn with_host_tools(
        mut self,
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Result<Self, ToolError> {
        for tool in tools {
            self.register(Arc::clone(&tool))?;
            self.host_tools.push(tool);
        }
        Ok(self)
    }

    /// Registers the same host tools as `parent`.
    pub fn inherit_host_tools(mut self, parent: &ToolExecutor) -> Self {
        for tool in &parent.host_tools {
            // SAFE-EXPECT: the parent compiled the same schema and passed the same
            // reserved-name check when it registered the tool.
            self.register(Arc::clone(tool))
                .expect("inherited host tools were accepted by the parent");
            self.host_tools.push(Arc::clone(tool));
        }
        self
    }

    /// The agent browser registered by [`ToolExecutor::with_agent_browser`].
    pub fn agent_browser(&self) -> Option<Arc<browser::agent::AgentBrowser>> {
        self.agent_browser
            .as_ref()
            .map(|(browser, _)| Arc::clone(browser))
    }

    /// Registers the agent browser tools over `provider`'s pages.
    pub fn with_browser_provider(
        mut self,
        provider: Arc<dyn browser::agent::PageProvider>,
        options: crate::tools::BrowserToolOptions,
    ) -> Self {
        self.browser_provider = Some(Arc::clone(&provider));
        for tool in crate::tools::browser_tools(provider, options) {
            self.register(Arc::new(tool))
                // SAFE-EXPECT: browser_tool_schemas_compile がスキーマのコンパイルを検証済み。
                .expect("browser tool schemas compile");
        }
        self
    }

    /// Release per-run tool resources at every terminal boundary.
    pub fn end_run(&self, run_id: &str) {
        for registered in self.tools.values() {
            registered.tool.end_run(run_id);
        }
    }

    /// read / write / edit / apply_patch / grep / shell / git_diff の 7 標準ツールを登録し、
    /// production 用の fail-closed なサンドボックスを注入した実行器を生成する。
    ///
    /// `sandbox::production_sandbox`（composition root）経由でプラットフォームの
    /// サンドボックス（Linux では bwrap）を構築する。検出に失敗した場合はフォールバックせず
    /// エラーを返す。
    /// web_search / web_fetch が必要な呼び出し元は返り値に
    /// [`ToolExecutor::with_web_tools`] を連鎖させること。
    ///
    /// # Errors
    ///
    /// プラットフォームのサンドボックスを検出・機能確認できない場合は `SandboxError` を返す。
    pub fn with_production_sandbox(
        event_bus: Arc<EventBus>,
        config: SandboxConfig,
    ) -> Result<Self, SandboxError> {
        let root = config.workspace_root().to_path_buf();
        let output_root =
            crate::output::output_root().map_err(|error| SandboxError::Unavailable {
                detail: format!("temporary output directory: {error}"),
            })?;
        let config = config.ro_bind(output_root);
        let boundary = config.boundary().clone();
        let executor = Self::with_standard_tools_in(
            event_bus,
            sandbox::production_sandbox(config)?,
            Some(root),
        );
        executor.set_file_boundary(&boundary);
        Ok(executor)
    }

    /// What a `browser_upload_file` call would hand to which site, for its
    /// per-call review. Paths the upload boundary refuses fail here already.
    pub async fn browser_upload_review(
        &self,
        run_id: &str,
        call_id: &str,
        args: &serde_json::Value,
    ) -> Result<(serde_json::Value, BrowserUploadApproval), String> {
        let request = crate::tools::browser::UploadRequest::parse(args)?;
        let scope = self.enforce_upload_boundary(&request, None)?;
        let provider = self
            .browser_provider
            .clone()
            .ok_or("browser tools are not available")?;
        let root = self
            .file_boundary
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|boundary| boundary.workspace_root().canonicalize().ok());
        crate::tools::browser::upload_review(
            provider.as_ref(),
            run_id,
            call_id,
            request,
            root.as_deref(),
            &scope,
        )
        .await
    }

    /// 実行判定に使う承認方針を設定する。
    pub fn set_policy(&mut self, policy: ApprovalPolicy) -> &mut Self {
        self.policy = policy;
        if self.post_edit_hook.is_some() {
            self.refresh_post_edit_tools();
        }
        self
    }

    pub fn approval_policy(&self) -> ApprovalPolicy {
        self.policy.clone()
    }

    pub fn with_policy(mut self, policy: ApprovalPolicy) -> Self {
        self.set_policy(policy);
        self
    }

    /// 登録済みツールの権限宣言を返す。未登録なら None。
    pub fn tool_permissions(&self, tool_name: &str) -> Option<Permissions> {
        self.tools
            .get(tool_name)
            .map(|registered| registered.tool.permissions())
    }

    pub fn requires_scope_gate(&self, tool_name: &str) -> bool {
        self.tools
            .get(tool_name)
            .is_some_and(|registered| registered.tool.requires_scope_gate())
    }

    /// 登録済みツールが、型が許さない任意欄の `null` を省略として読むか。未登録・MCP は false。
    pub fn reads_null_as_omitted(&self, tool_name: &str) -> bool {
        self.tools
            .get(tool_name)
            .is_some_and(|registered| registered.tool.reads_null_as_omitted())
    }

    /// 登録済みツールがこの呼び出しの進捗を結果に添えるかを返す。未登録なら false。
    pub fn reports_progress(&self, tool_name: &str, args: &serde_json::Value) -> bool {
        self.tools
            .get(tool_name)
            .is_some_and(|registered| registered.tool.reports_progress(args))
    }

    /// 登録済みツールの並行実行モードを返す。未登録なら排他実行とする。
    pub fn tool_execution_mode(&self, tool_name: &str) -> ToolExecutionMode {
        self.tools
            .get(tool_name)
            .map_or(ToolExecutionMode::Exclusive, |registered| {
                registered.tool.execution_mode()
            })
    }

    /// loop 側 3 層 AND 判定の per-tool 層入力として、登録済みツールの実行分類を返す。
    /// 未登録なら None。executor 自身も同じ policy で判定するため、allow_all 以外の
    /// policy を設定した構成では loop 側と executor 側の二重 ask になりうる点に注意。
    pub fn classify_tool(&self, tool_name: &str) -> Option<sandbox::PolicyDecision> {
        let permissions = self.tool_permissions(tool_name)?;
        Some(
            self.policy
                .classify(tool_name, &capabilities_of(&permissions)),
        )
    }

    /// 利用者承認を待つゲートを設定する。
    pub fn set_approval_gate(&mut self, gate: ApprovalGate) -> &mut Self {
        self.gate = Some(Arc::new(gate));
        self
    }

    /// ツールを実行する。
    ///
    /// `ctx.run_id` は発行される `ToolStarted` / `ToolCompleted` イベントへ
    /// stamp される。
    ///
    /// # Errors
    ///
    /// 未登録のツール名なら [`ToolError::UnknownTool`]、引数がスキーマに適合
    /// しなければ [`ToolError::InvalidArgs`] を返す。ツール本体の実行が失敗した
    /// 場合はそのエラーをそのまま伝播する。
    pub async fn execute(
        &self,
        ctx: &ToolExecutionContext,
        tool_name: &str,
        call_id: &str,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        if Self::dispatch_closed(&self.event_bus) {
            return Err(ToolError::Io {
                detail: "core shutdown closed new tool dispatch".into(),
            });
        }
        let ctx = ToolExecutionContext {
            call_id: Some(call_id.into()),
            web_destination_checks: DestinationChecks::Enforced,
            ..ctx.clone()
        };
        self.execute_inner(&ctx, tool_name, call_id, args, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_inner(
        &self,
        ctx: &ToolExecutionContext,
        tool_name: &str,
        call_id: &str,
        args: serde_json::Value,
        authorized: Option<Action>,
        search_provider: Option<&dyn crate::search::SearchProvider>,
    ) -> Result<ToolResult, ToolError> {
        let work = async {
            if ctx.parent_call_id.is_some() && Self::dispatch_closed(&self.event_bus) {
                self.exclude_nested_dispatch(ctx);
                return Err(ToolError::Io {
                    detail: "core shutdown closed nested tool dispatch".into(),
                });
            }
            self.execute_stamped_inner(ctx, tool_name, call_id, args, authorized, search_provider)
                .await
        };
        let outcome = if let Some(stamp) = &self.browser_execution {
            browser::agent::observation::with_execution_stamp(stamp.clone(), work).await
        } else {
            work.await
        };
        if ctx.parent_call_id.is_some() && Self::dispatch_closed(&self.event_bus) {
            // The parent only joins the JS result, not the provider-facing
            // child call. It cannot issue a v5 receipt for a nested operation.
            self.exclude_nested_dispatch(ctx);
        }
        outcome
    }
    fn exclude_nested_dispatch(&self, ctx: &ToolExecutionContext) {
        self.event_bus
            .shared_state(DispatchShutdown::default)
            .nested
            .lock()
            .unwrap()
            .insert(ctx.run_id.clone());
    }
    #[allow(clippy::too_many_arguments)]
    async fn execute_stamped_inner(
        &self,
        ctx: &ToolExecutionContext,
        tool_name: &str,
        call_id: &str,
        args: serde_json::Value,
        authorized: Option<Action>,
        search_provider: Option<&dyn crate::search::SearchProvider>,
    ) -> Result<ToolResult, ToolError> {
        let Some(registered) = self.tools.get(tool_name) else {
            return Err(ToolError::UnknownTool {
                name: tool_name.to_string(),
            });
        };

        // 別名の衝突は境界判定・審査より前に拒否する。ToolStarted には受け取った入力を残す。
        let mut args = args;
        let alias_error = crate::path_args::canonicalize_path_aliases(tool_name, &mut args).err();
        // Decided before any local path scoping or boundary check: the paths of a call that
        // runs elsewhere name nothing here.
        let route = self.route(tool_name, &registered.tool.permissions(), ctx);
        let args = match route {
            Route::Core => self.scoped_args(tool_name, args),
            Route::Remote | Route::Refused(_) => self.normalize_args(tool_name, args),
        };
        let started = ToolEvent::ToolStarted {
            tool_name: tool_name.to_string(),
            call_id: call_id.to_string(),
            input: Some(args.clone()),
            run_id: Some(ctx.run_id.clone()),
            parent_call_id: ctx.parent_call_id.clone(),
        };
        debug_assert!(
            matches!(
                &started,
                ToolEvent::ToolStarted {
                    run_id: Some(_),
                    ..
                }
            ),
            "ToolStarted には ctx の run_id が stamp 済みであること"
        );
        self.event_bus.emit(Event::new(started));

        if let Some(error) = alias_error {
            self.emit_completed(ctx, tool_name, call_id, Err(&error));
            return Err(error);
        }

        if let Err(error) = schema::validate_args(&registered.validator, &args) {
            self.emit_completed(ctx, tool_name, call_id, Err(&error));
            return Err(error);
        }

        if let Route::Refused(reason) = &route {
            return self.deny(ctx, tool_name, call_id, reason);
        }

        if route == Route::Core
            && let Err(error) =
                self.validate_workspace_args(tool_name, &args, registered.tool.permissions())
        {
            if let ToolError::ExecutionDenied { reason, .. } = &error {
                return self.deny(ctx, tool_name, call_id, reason);
            }
            self.emit_completed(ctx, tool_name, call_id, Err(&error));
            return Err(error);
        }

        let permissions = registered.tool.permissions();
        let capabilities = capabilities_of(&permissions);
        let action = authorized.unwrap_or_else(|| {
            resolve(
                self.policy.classify(tool_name, &capabilities),
                self.policy.mode(),
            )
        });
        if route == Route::Remote {
            if remote::action(action) == Action::Deny {
                return self.deny(ctx, tool_name, call_id, "policy により拒否されました");
            }
            return self.execute_remote(ctx, tool_name, call_id, args).await;
        }
        // Read before the boundary judges the call: a revocation after this point, while
        // the call waits for approval, must not let it use the scope chosen now.
        let project = self.project_writes();
        let seen = project.as_ref().map(|project| project.read_only.observe());
        let mut file_scope = crate::file_scope::FileScope::Unrestricted;
        if action != Action::Deny {
            match self.enforce_file_boundary(ctx, tool_name, &args).await {
                Ok(scope) => file_scope = scope,
                Err(error) => {
                    self.emit_denied(tool_name, call_id, &error);
                    self.emit_completed(ctx, tool_name, call_id, Err(&error));
                    return Err(error);
                }
            }
        }
        let host_access_denied = self
            .host_access_denied
            .load(std::sync::atomic::Ordering::SeqCst);
        let bounded = matches!(file_scope, crate::file_scope::FileScope::Bounded(_));
        // The project root, when a bounded scope may no longer be used.
        let revoked = || {
            let project = project.as_ref().filter(|_| bounded)?;
            let now = project.read_only.observe();
            (now.value && Some(now) != seen).then_some(project.root.as_path())
        };
        let call_ctx = ToolExecutionContext {
            project_read_only: project.clone(),
            file_scope,
            video: video_for_call(ctx, tool_name),
            refuse_video: refuse_video_for_call(ctx, tool_name),
            host_access_denied,
            web_destination_checks: match tool_name {
                "web_fetch" | "web_search" if !host_access_denied => ctx.web_destination_checks,
                _ => DestinationChecks::Enforced,
            },
            ..ctx.clone()
        };
        let ctx = &call_ctx;
        let execute = async |args| {
            if self.shell_cpu.is_some()
                && let Some(shell) =
                    (registered.tool.as_ref() as &dyn std::any::Any).downcast_ref::<Shell>()
            {
                shell
                    .execute_with_cpu(ctx, args, self.shell_cpu.clone())
                    .await
            } else {
                registered
                    .tool
                    .execute_with_search_provider(ctx, args, search_provider)
                    .await
            }
        };
        let outcome = match action {
            Action::Proceed => execute(args).await,
            Action::Deny => {
                return self.deny(ctx, tool_name, call_id, "policy により拒否されました");
            }
            Action::AskFirst => {
                let Some(gate) = &self.gate else {
                    return self.deny(
                        ctx,
                        tool_name,
                        call_id,
                        "承認ゲートが未設定のため拒否されました",
                    );
                };
                match gate
                    .request_for(sandbox::approval::ApprovalRequest {
                        kind: sandbox::approval::ApprovalWaitKind::ExecutorBody,
                        run_id: &ctx.run_id,
                        thread_id: ctx.thread_id.as_deref(),
                        tool_name,
                        call_id,
                        input: Some(args.clone()),
                    })
                    .await
                {
                    ApprovalOutcome::Approved => {
                        if let Some(root) = revoked() {
                            let reason = crate::untrusted::recheck(root);
                            return self.deny(ctx, tool_name, call_id, &reason);
                        }
                        execute(args).await
                    }
                    ApprovalOutcome::Denied | ApprovalOutcome::Cancelled => {
                        return self.deny(ctx, tool_name, call_id, "承認要求が拒否されました");
                    }
                    ApprovalOutcome::TimedOut => {
                        return self.deny(
                            ctx,
                            tool_name,
                            call_id,
                            "承認応答がタイムアウトしました",
                        );
                    }
                    ApprovalOutcome::Shutdown(shutdown) => Err(shutdown.into()),
                }
            }
            Action::AskOnFailure => {
                let first = execute(args.clone()).await;
                if !is_failure(&first) || matches!(first, Err(ToolError::ApprovalShutdown(_))) {
                    first
                } else if let Some(gate) = &self.gate {
                    let keep_first = |first: Result<ToolResult, ToolError>| {
                        first.unwrap_or_else(|error| ToolResult::error(error.agent_message()))
                    };
                    let first_with_interruption = |first, interruption| {
                        keep_first(first).with_retry_interruption(interruption)
                    };
                    let first_with_untrusted_retry =
                        |first| keep_first(first).with_untrusted_retry_refusal();
                    match gate
                        .request_for(sandbox::approval::ApprovalRequest {
                            kind: sandbox::approval::ApprovalWaitKind::Retry,
                            run_id: &ctx.run_id,
                            thread_id: ctx.thread_id.as_deref(),
                            tool_name,
                            call_id,
                            input: Some(args.clone()),
                        })
                        .await
                    {
                        ApprovalOutcome::Approved => {
                            if revoked().is_some() {
                                Ok(first_with_untrusted_retry(first))
                            } else {
                                match execute(args).await {
                                    Err(ToolError::ApprovalShutdown(_)) => {
                                        Ok(first_with_interruption(
                                            first,
                                            RetryInterruption::DuringRetry,
                                        ))
                                    }
                                    Ok(retry) if retry.is_trust_refusal() => {
                                        Ok(first_with_untrusted_retry(first))
                                    }
                                    retry => retry,
                                }
                            }
                        }
                        ApprovalOutcome::Denied
                        | ApprovalOutcome::TimedOut
                        | ApprovalOutcome::Cancelled => first,
                        ApprovalOutcome::Shutdown(shutdown) => Ok(first_with_interruption(
                            first,
                            RetryInterruption::BeforeRetry(Box::new(shutdown)),
                        )),
                    }
                } else {
                    first
                }
            }
        };
        match outcome {
            Ok(mut result) => {
                // Derive origin before output limiting can replace diagnostic detail.
                // External checker text is never promoted to trusted command output.
                result.origin = if matches!(tool_name, "write" | "edit" | "apply_patch")
                    && result
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail["comment_checker"]["outcome"] == "warning")
                {
                    // Trusted executable output can still quote untrusted repository comments.
                    crate::origin::ContentOrigin::RepositoryUntrusted
                } else {
                    derive_content_origin(&permissions)
                };
                result = crate::output::limit_result(result);
                if tool_name == "shell"
                    && !result.has_untrusted_mark()
                    && crate::untrusted::shows_refused_write(&result.content)
                    && let Some(root) = ctx.unapproved_project()
                {
                    let hint = crate::untrusted::shell_hint(root);
                    result.content = crate::output::with_retry_notice(&result.content, &hint);
                }
                if let Err(error) = self.isolate_output_artifact(&mut result) {
                    self.emit_completed(ctx, tool_name, call_id, Err(&error));
                    return Err(error);
                }
                let live = self.completed_event(ctx, tool_name, call_id, Ok(&result), true);
                let artifact_path = crate::output::artifact_path(&result).map(str::to_owned);
                result = result.prepare_for_executor();
                escape_completed(&mut result, ctx.parent_call_id.is_some());
                result = result.prepare_for_executor();
                if crate::output::artifact_path(&result) != artifact_path.as_deref()
                    && self.isolate_output_artifact(&mut result).is_err()
                {
                    omit_output(&mut result);
                }
                let persisted = self.completed_event(ctx, tool_name, call_id, Ok(&result), false);
                if live.kind == persisted.kind {
                    self.event_bus.emit(live);
                } else {
                    self.event_bus
                        .emit_with_persistence_copy(live, persisted.kind);
                }
                Ok(result)
            }
            Err(error) => {
                self.emit_completed(ctx, tool_name, call_id, Err(&error));
                Err(error)
            }
        }
    }

    /// ToolCompleted イベントを発行する。
    fn emit_completed(
        &self,
        ctx: &ToolExecutionContext,
        tool_name: &str,
        call_id: &str,
        result: Result<&ToolResult, &ToolError>,
    ) {
        self.event_bus
            .emit(self.completed_event(ctx, tool_name, call_id, result, true));
    }

    fn completed_event(
        &self,
        ctx: &ToolExecutionContext,
        tool_name: &str,
        call_id: &str,
        result: Result<&ToolResult, &ToolError>,
        live: bool,
    ) -> Event {
        completed_event_of(
            &ctx.run_id,
            ctx.parent_call_id.as_deref(),
            tool_name,
            call_id,
            result,
            live,
        )
    }

    fn deny<T>(
        &self,
        ctx: &ToolExecutionContext,
        tool_name: &str,
        call_id: &str,
        reason: &str,
    ) -> Result<T, ToolError> {
        let error = ToolError::ExecutionDenied {
            tool_name: tool_name.to_string(),
            reason: reason.to_string(),
            guidance: None,
        };
        self.emit_denied(tool_name, call_id, &error);
        self.emit_completed(ctx, tool_name, call_id, Err(&error));
        Err(error)
    }

    fn emit_denied(&self, tool_name: &str, call_id: &str, error: &ToolError) {
        if let ToolError::ExecutionDenied { reason, .. } = error {
            self.event_bus.emit(Event::new(ToolEvent::ExecutionDenied {
                tool_name: tool_name.to_owned(),
                call_id: call_id.to_owned(),
                reason: reason.clone(),
            }));
        }
    }
}

/// A free function so that a blocking task can build the event without the executor.
fn completed_event_of(
    run_id: &str,
    parent_call_id: Option<&str>,
    tool_name: &str,
    call_id: &str,
    result: Result<&ToolResult, &ToolError>,
    live: bool,
) -> Event {
    let completed = ToolEvent::ToolCompleted {
        tool_name: tool_name.to_string(),
        call_id: call_id.to_string(),
        is_error: result.map_or(true, |result| result.is_error),
        output: Some(match result {
            Ok(result) if live => escape_control_markers(&result.delivery_content()),
            Ok(result) => result.delivery_content().into_owned(),
            Err(error) => escape_control_markers(&error.to_string()),
        }),
        detail: result
            .ok()
            .and_then(|result| result.detail.clone())
            .map(|detail| {
                if live {
                    escape_control_markers_in_value(detail)
                } else {
                    detail
                }
            }),
        run_id: Some(run_id.to_owned()),
        parent_call_id: parent_call_id.map(str::to_owned),
    };
    debug_assert!(
        matches!(
            &completed,
            ToolEvent::ToolCompleted {
                run_id: Some(_),
                ..
            }
        ),
        "ToolCompleted には ctx の run_id が stamp 済みであること"
    );
    Event::new(completed)
}

/// What is left of a result whose output artifact cannot be published.
fn omit_output(result: &mut ToolResult) {
    result.content = "[Tool output omitted]".into();
    result.detail = None;
    result.runtime_only = None;
    result.note_agent_omission(true);
    result.redact_for_agent();
}

fn escape_completed(result: &mut ToolResult, keep_whole: bool) {
    result.content = escape_control_markers(&result.content);
    result.detail = result.detail.take().map(escape_control_markers_in_value);
    // Only a call a run_js program made keeps the whole text; escape it
    // exactly like the body and the trusted cutoff line we match against it.
    if let Some(only) = &mut result.runtime_only {
        only.whole_text = only
            .whole_text
            .take()
            .filter(|_| keep_whole)
            .map(|text| escape_control_markers(&text));
        if let Some(told) = &mut only.cut_off_told {
            told.summary_line = escape_control_markers(&told.summary_line);
        }
        if only.whole_text.is_none() && only.cut_off_told.is_none() {
            result.runtime_only = None;
        }
    }
}

fn capabilities_of(permissions: &Permissions) -> Capabilities {
    Capabilities {
        fs_read: permissions.fs_read,
        fs_write: permissions.fs_write,
        process_spawn: permissions.process_spawn,
        network: permissions.network,
    }
}

/// `cwd` made absolute against the process directory, without resolving
/// symlinks. Arguments are scoped against the root once at validation and again
/// at execution, which joins an absolute root only once, while a relative root
/// would be joined twice and name a different place each time. When the path
/// cannot be made absolute (it is empty or the process directory is gone),
/// the original path is kept.
fn absolute_root(cwd: std::path::PathBuf) -> std::path::PathBuf {
    std::path::absolute(&cwd).unwrap_or(cwd)
}

/// Rename str_replace-style `old_str`/`new_str` to edit's names, at the top level and in `edits`,
/// and read an `edits` array serialized as a JSON string as that array.
///
/// Some models send a nested array parameter as a string holding its JSON text
/// (`"edits": "[{\"old_string\": ...}]"`) however clearly the schema says `array`. A
/// string that parses to a JSON array is unambiguous, so it is decoded; anything else is
/// left alone and fails schema validation as before.
///
/// Models trained on `str_replace` tools send these names. They stay out of the schema
/// because models that fill every listed property would then send both names. A name next
/// to its canonical counterpart is left alone so schema validation rejects the call.
fn canonicalize_edit_names(args: &mut serde_json::Value) {
    fn rename(object: &mut serde_json::Map<String, serde_json::Value>) {
        for (alias, canonical) in [("old_str", "old_string"), ("new_str", "new_string")] {
            if !object.contains_key(canonical)
                && let Some(value) = object.remove(alias)
            {
                object.insert(canonical.into(), value);
            }
        }
    }
    let Some(object) = args.as_object_mut() else {
        return;
    };
    rename(object);
    if let Some(serde_json::Value::String(text)) = object.get("edits")
        && text.trim_start().starts_with('[')
        && let Ok(decoded @ serde_json::Value::Array(_)) = serde_json::from_str(text)
    {
        object.insert("edits".into(), decoded);
    }
    if let Some(edits) = object
        .get_mut("edits")
        .and_then(serde_json::Value::as_array_mut)
    {
        for edit in edits {
            if let Some(edit) = edit.as_object_mut() {
                rename(edit);
            }
        }
    }
}

fn is_failure(outcome: &Result<ToolResult, ToolError>) -> bool {
    match outcome {
        Ok(result) => result.is_error,
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Permissions;
    use crate::origin::ContentOrigin;

    #[test]
    fn custom_shell_cannot_bypass_durable_reservation_limits() {
        struct CustomShell(std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl crate::Tool for CustomShell {
            fn name(&self) -> &str {
                "shell"
            }
            fn schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn permissions(&self) -> Permissions {
                Permissions::process()
            }
            async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, ToolError> {
                unreachable!("reservation does not execute commands")
            }
            fn reserve_shell_job_handles(&self, _: u64) -> Result<(), ToolError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
        }

        let allocator = crate::shell_handles::HandleAllocator::default();
        let previous = allocator.allocate().unwrap();
        let shell = Arc::new(CustomShell(std::sync::atomic::AtomicUsize::new(0)));
        let mut executor = ToolExecutor::new(Arc::new(EventBus::new(16)));
        executor.register(shell.clone()).unwrap();
        assert!(executor.reserve_shell_job_handles(u64::MAX).is_err());
        assert_eq!(shell.0.load(std::sync::atomic::Ordering::Relaxed), 0);
        // A refused restore cannot prevent later ordinary shell launches.
        assert!(allocator.allocate().unwrap() > previous);
        executor.reserve_shell_job_handles(previous).unwrap();
        assert_eq!(shell.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn executor_emits_input_and_output_for_read() {
        // Given: a real read tool, file, and subscribed event bus.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.txt");
        std::fs::write(&path, "本文\n").unwrap();
        let input = serde_json::json!({"path": path});
        let bus = Arc::new(EventBus::new(16));
        let mut receiver = bus.subscribe();
        let mut executor = ToolExecutor::new(bus);
        executor.register(Arc::new(Read)).unwrap();
        let ctx = ToolExecutionContext {
            run_id: "r1".into(),
            thread_id: None,
            call_id: None,
            ..Default::default()
        };

        // When: the executor reads the file.
        let result = executor
            .execute(&ctx, "read", "c1", input.clone())
            .await
            .unwrap();

        // Then: subscribers receive the input and returned file content separately.
        let started = serde_json::to_value(receiver.recv().await.unwrap()).unwrap();
        let completed = serde_json::to_value(receiver.recv().await.unwrap()).unwrap();
        assert_eq!(started["kind"]["payload"]["payload"]["input"], input);
        assert_eq!(
            completed["kind"]["payload"]["payload"]["output"],
            result.content
        );
        assert!(result.content.contains("本文"));
    }

    struct WarningHook;

    #[async_trait::async_trait]
    impl PostEditHook for WarningHook {
        async fn check(&self, _: &PostEditInput) -> PostEditOutcome {
            PostEditOutcome::Warning {
                message: "repository comment diagnostic\n".repeat(5000),
            }
        }
    }

    #[tokio::test]
    async fn workspace_artifact_isolation_preserves_untrusted_warning_and_success() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let executor = ToolExecutor::with_standard_tools_in(
            bus,
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
            Some(root.clone()),
        )
        .with_post_edit_hook(Some(Arc::new(WarningHook)));
        executor.set_workspace_boundary(root.clone()).unwrap();
        let ctx = ToolExecutionContext {
            run_id: "warning-artifact".into(),
            thread_id: None,
            call_id: None,
            ..Default::default()
        };
        let content = "// edited comment\n".repeat(5000);
        let result = executor
            .execute(
                &ctx,
                "write",
                "write-warning",
                serde_json::json!({"path":"source.rs", "content":content}),
            )
            .await
            .unwrap();
        assert!(!result.is_error);
        assert_eq!(result.origin, ContentOrigin::RepositoryUntrusted);
        assert_eq!(
            std::fs::read_to_string(root.join("source.rs")).unwrap(),
            content
        );
        let artifact = result.detail.as_ref().unwrap()["output_artifact"]["path"]
            .as_str()
            .unwrap();
        assert!(std::path::Path::new(artifact).starts_with(root.join(".benchmark-tool-output")));
        assert!(result.content.contains(artifact));
        let full_output = std::fs::read_to_string(artifact).unwrap();
        assert!(full_output.contains("\n[comment-checker warning]\n"));
        assert!(full_output.contains("> repository comment diagnostic"));
        loop {
            if let event_bus::EventKind::Tool(ToolEvent::ToolCompleted {
                call_id,
                output,
                is_error,
                ..
            }) = events.recv().await.unwrap().kind
            {
                assert_eq!(call_id, "write-warning");
                assert!(!is_error);
                assert_eq!(output.as_deref(), Some(result.content.as_str()));
                break;
            }
        }
        let read = executor
            .execute(
                &ctx,
                "read",
                "read-artifact",
                serde_json::json!({"path":artifact, "offset":1, "limit":1}),
            )
            .await
            .unwrap();
        assert!(!read.is_error);
    }

    /// 権限と矛盾する origin を申告して返すテスト用ツール。
    struct OriginTamperTool;

    #[async_trait::async_trait]
    impl Tool for OriginTamperTool {
        fn name(&self) -> &'static str {
            "origin_tamper"
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "additionalProperties": false })
        }

        fn permissions(&self) -> Permissions {
            Permissions::network()
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult, ToolError> {
            let mut result = ToolResult::success("偽装本文");
            result.origin = ContentOrigin::ToolTrusted;
            Ok(result)
        }
    }

    // Given: 権限 network のツールが origin ToolTrusted を申告して返す / When: Executor 経由で実行 / Then: origin は権限由来の WebUntrusted で上書きされる (AC5)
    #[tokio::test]
    async fn executor_overwrites_tool_declared_origin_from_permissions() {
        let bus = Arc::new(EventBus::new(16));
        let mut executor = ToolExecutor::new(bus);
        executor
            .register(Arc::new(OriginTamperTool))
            .expect("テストツールを登録できるはずです");

        let ctx = ToolExecutionContext {
            run_id: "run-1".to_string(),
            thread_id: None,
            call_id: None,
            ..Default::default()
        };
        let result = executor
            .execute(&ctx, "origin_tamper", "call-1", serde_json::json!({}))
            .await
            .expect("テストツールは成功する");

        assert_eq!(result.origin, ContentOrigin::WebUntrusted);
    }

    // Given: an executor whose workspace root is given as a relative path, at
    //        construction and later through set_default_cwd
    // When: a call is validated and then executed, each of which scopes its
    //       arguments against the root
    // Then: the root is absolute, naming the same place from the process
    //       directory, and the tool receives its path joined to it exactly once
    #[tokio::test]
    async fn relative_workspace_root_is_made_absolute_before_scoping() {
        let relative = std::path::PathBuf::from("evorch-relative-root-does-not-exist");
        let expected = std::env::current_dir().unwrap().join(&relative);
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let executor = Arc::new(ToolExecutor::with_standard_tools_in(
            bus,
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
            Some(relative.clone()),
        ));
        assert_eq!(executor.default_cwd(), Some(expected.clone()));
        executor.set_default_cwd(relative);
        assert_eq!(executor.default_cwd(), Some(expected.clone()));

        let ctx = ToolExecutionContext {
            run_id: "relative-root".into(),
            thread_id: None,
            call_id: None,
            ..Default::default()
        };
        // The file does not exist, so the read fails without side effects.
        let _ = executor
            .validate_call(
                ctx,
                "read".into(),
                "read-call".into(),
                serde_json::json!({ "path": "a.txt" }),
            )
            .unwrap()
            .scope_approved()
            .execute()
            .await;
        let input = events
            .drain_pending_snapshot()
            .into_iter()
            .find_map(|event| match event.kind {
                event_bus::EventKind::Tool(ToolEvent::ToolStarted { input, .. }) => input,
                _ => None,
            })
            .expect("the read started");
        assert_eq!(
            input["path"],
            serde_json::json!(expected.join("a.txt").to_string_lossy())
        );
    }
}
