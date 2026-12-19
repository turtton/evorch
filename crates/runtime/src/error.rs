//! ランタイム層のエラー型を定義します。

use event_bus::AgentRunPhase;

use crate::RunId;

mod corrupt_context;
use corrupt_context::same_json_failure;
pub use corrupt_context::{CorruptContextError, CorruptContextKind};

/// エージェント実行ランタイムのエラー。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RuntimeError {
    #[error("graph control CAS conflict before application")]
    GraphControlConflict,
    #[error("graph control confirmed not applied")]
    GraphControlNotApplied,
    #[error("graph control acknowledgement unknown")]
    GraphControlUnknown,
    #[error("activation reservation unavailable: {reason:?}")]
    ActivationReservationUnavailable {
        reason: crate::ActivationReservationProblem,
    },
    #[error("runtime is busy preparing restart; retry the manual continuation after cancellation")]
    RestartBusy,
    /// An operator Stop named live descendants that are not what the run's subtree holds now.
    /// Nothing was stopped.
    #[error("the live descendants of {run_id} are not the ones the Stop was shown")]
    StopTargetChanged { run_id: RunId },
    #[error(
        "restart refused: {running} CLI invocation(s) are running and a restart cannot carry them over yet; wait for them to finish or stop them, then retry"
    )]
    RestartRefusedByInvocations { running: usize },
    #[error(
        "restart refused: {pending} approval request(s) are pending and a restart would lose them; approve or deny the pending approval(s), or stop the run, then retry"
    )]
    RestartRefusedByApprovals { pending: usize },
    /// The run set or its recipe metadata changed while a restart preparation was
    /// observing it. Nothing was committed: the observation may be taken again.
    #[error("restart preparation observed a changed run set")]
    RestartObservationChanged,
    #[error("restart thread or archive ledger changed")]
    RestartLedgerChanged,
    #[error("restart storage prerequisite failed: {reason}")]
    RestartStorage { reason: String },
    #[error("restart authority or membership changed for {run_id}")]
    RestartAuthorityChanged { run_id: RunId },
    /// A specific live member cannot supply safe restart evidence.
    #[error("restart unsupported: {run_id}: {reason}")]
    RestartRunUnavailable { run_id: RunId, reason: String },
    #[error("cannot withdraw follow-up: {0}")]
    FollowUpWithdrawal(#[from] crate::runtime::FollowUpWithdrawalError),
    #[error(transparent)]
    ThreadDeleted(#[from] crate::thread_retention::ThreadDeleted),
    #[error("review evidence for {run_id} is unavailable: {reason}")]
    ReviewEvidence { run_id: String, reason: String },
    #[error("実行 {run_id} の復元に失敗しました: {reason}")]
    RunRestoreFailed {
        run_id: String,
        #[source]
        reason: RunRestoreFailure,
    },
    /// A skill the user attached with `@name` could not be read. Nothing was
    /// recorded or sent for the message.
    #[error("skill @{name} could not be attached: {reason}")]
    SkillAttachment { name: String, reason: String },
    /// Orchestrator is a root-only role: a run with a parent may not hold it (ADR 0044 §2).
    #[error(
        "Orchestrator cannot be started as a child run (parent {parent}); it is root-only. Delegate single-role work to another role instead"
    )]
    OrchestratorChildDenied { parent: String },
    #[error("cannot durably cancel lane startup {run_id}: {reason}")]
    LaneCancellation { run_id: String, reason: String },
    /// 存在しない AgentRun が参照された。
    #[error("未知の AgentRun が指定されました: {run_id}")]
    UnknownRun {
        /// 参照された実行 ID。
        run_id: String,
    },

    /// ロールの capability boundary (ADR 0002) によりツール使用が拒否された。
    #[error("ロール '{role}' のツール '{tool}' が拒否されました: {reason}")]
    CapabilityDenied {
        /// 拒否されたロール名。
        role: String,
        /// 拒否されたツール名。
        tool: String,
        /// 拒否理由。
        reason: String,
    },

    /// AgentRun の位相状態機械として不正な遷移が要求された。
    #[error("不正な位相遷移です: {from:?} -> {to:?}")]
    InvalidTransition {
        /// 遷移元の位相。
        from: AgentRunPhase,
        /// 遷移先の位相。
        to: AgentRunPhase,
    },

    /// 既に終了した AgentRun へ操作が要求された。
    #[error("実行 {run_id} は既に終了しています")]
    RunTerminated {
        /// 終了済みの実行 ID。
        run_id: String,
    },

    /// チェーンの別のメンバーへ切り替わるため、送信せずに agent loop へ戻った (ADR 0030)。
    ///
    /// ルーティングは切り替え先へピンを移してから返す。agent loop は必要なら履歴を
    /// 要約し直し、切り替え先の context window に合わせて compaction してから送り直す。
    #[error("モデル {selected} へ切り替える前に履歴を整えます")]
    ModelSwitch {
        /// 切り替え先 (`profile/model`)。
        selected: String,
        /// 切り替え先が checkpoint の compaction ブロックを再送できず、要約し直しが必要か。
        resummarize: bool,
        /// Structured destination for an actual chain member, not an explicit override.
        member: Option<Box<routing::MemberKey>>,
        /// このリクエストで直前に観測した provider の失敗の要約 (profile・model と失敗の種別・HTTP ステータスだけで、upstream 本文は含まない)。
        /// 切り替えが上限に達したときの終了理由に使う。
        last_failure: Option<String>,
    },

    /// A request that waited for a resident SDK place left the queue because a quiesce wanted an
    /// acknowledgement. Nothing was sent, offered or recorded: the loop goes back to the top of its
    /// turn, where the safe point acknowledges, and asks again.
    #[error("left the resident-session queue for a safe point; nothing was sent")]
    ResidentWithdrawn,

    /// Typed control result: prepare a replay boundary before sending.
    #[error("Responses replay scope changed; context preparation required")]
    ResponsesScopeChanged {
        actual: Option<Box<providers::ResolvedResponsesScope>>,
        selected: String,
    },

    /// A tool input was rejected before dispatch, transmission or summarization.
    #[error("{reason}")]
    ToolInputSecretDetected {
        /// Safe diagnostics only; never the argument or matched bytes.
        reason: String,
    },

    /// モデル呼び出し (境界の実装側) の失敗。
    #[error("モデル呼び出しに失敗しました: {reason}")]
    Model {
        /// 失敗理由。
        reason: String,
    },

    #[error("the rejected SDK tool batch could not be safely released")]
    SdkRejectionReleaseFailed {
        #[source]
        cause: Box<RuntimeError>,
    },

    /// A run was refused before it started: the provider it would use is not set up and only the
    /// user can change that. Not a transient failure: never retried, and never moved to another
    /// member of a chain. `reason` is what the user is told.
    #[error("{}", event_bus::setup_required::run_refusal(.reason))]
    SetupRequired {
        /// The provider profile that is not set up.
        profile: String,
        /// Why the profile is not set up, with what to do (what the user is told).
        reason: String,
    },

    /// 会話や要約に会話用でないモデルが選ばれたため、送信せずに失敗した (ADR 0038)。
    ///
    /// 通常の読み込みが警告にとどめた設定 (画像生成のモデルを含むチェーンなど) を、
    /// プロンプトを送る前に止める。
    #[error(
        "{origin} の {profile}/{model} は {kind} のモデルのため送信しませんでした。会話と要約には chat のモデルだけを使えます"
    )]
    ModelKindMismatch {
        /// モデルを選んだ経路 (チェーンと route、または利用者が選んだモデル)。
        origin: String,
        /// プロファイル名。
        profile: String,
        /// モデル ID。
        model: String,
        /// モデルの実効の種別。
        kind: config::ModelKind,
    },

    /// ツール実行の失敗。
    #[error(transparent)]
    Tool(#[from] tools::ToolError),

    /// サンドボックス構築に失敗した (fail-closed, ADR 0021)。
    #[error("サンドボックス構築に失敗しました: {detail}")]
    Sandbox { detail: String },

    /// workspace project の初期化に失敗した。
    #[error("workspace の初期化に失敗しました: {detail}")]
    Workspace { detail: String },

    /// web ツールのネットワークガード初期化に失敗した (fail-closed)。
    #[error("web ツールのネットワークガード初期化に失敗しました: {detail}")]
    NetworkGuard { detail: String },

    /// 送信者と受信者の親子関係またはメッセージ種別のルールにより配送が拒否された。
    #[error("AgentRun {sender} から {recipient} へのメッセージが拒否されました: {detail}")]
    MessageDenied {
        /// 拒否されたメッセージの送信元 run ID。
        sender: RunId,
        /// 拒否されたメッセージの宛先 run ID。
        recipient: RunId,
        /// 拒否理由。
        detail: String,
    },

    /// 指定されたメッセージ ID に対応する相関関係が存在しない。
    #[error("未知のメッセージ ID です: {message_id}")]
    UnknownMessage {
        /// 存在しなかったメッセージ ID。
        message_id: String,
    },

    /// 受信者 run の mailbox が一杯である。
    #[error("AgentRun {run_id} の mailbox が一杯です")]
    MailboxFull {
        /// mailbox が一杯だった run ID。
        run_id: String,
    },

    /// 対象 run でコンテキスト圧縮が実行中である。
    #[error("AgentRun {run_id} で compaction が実行中です")]
    CompactionInFlight {
        /// compaction 実行中の run ID。
        run_id: String,
    },
    #[error("Could not compact saved AgentRun {run_id}: {reason}")]
    SavedCompactionFailed { run_id: String, reason: String },
    /// A saved conversation was refused before anything was written (ADR 0048 b2 A1).
    #[error("Could not compact saved AgentRun {run_id}: {reason}")]
    SavedCompactionRefused {
        run_id: String,
        #[source]
        reason: SavedCompactionRefusal,
    },
}

/// Why a saved conversation is not compacted while it is saved, with nothing written.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SavedCompactionRefusal {
    /// The conversation's Claude Agent SDK session record is saved with it. A checkpoint
    /// written now would replace the history the record vouches for without the session
    /// boundary that moves the record along, and the next request would refuse to resume.
    #[error(
        "its Claude Agent SDK session is saved with it, and a checkpoint written while it is saved would no longer match that session. Nothing was changed. Continue the conversation: it can be compacted at its next turn boundary"
    )]
    SdkSessionRecord,
    /// Whether the record exists could not be told; an unreadable record is never "none".
    #[error(
        "whether its Claude Agent SDK session is saved with it could not be checked, so nothing was changed: {0}"
    )]
    SdkSessionRecordUnreadable(#[source] SdkRecordUnreadable),
}

/// The failure to look for a run's Claude Agent SDK session record, kept for the log.
#[derive(Debug, Clone)]
pub struct SdkRecordUnreadable(
    std::sync::Arc<providers::provider::claude_agent_sdk::RecordProbeError>,
);

impl SdkRecordUnreadable {
    pub(crate) fn new(error: providers::provider::claude_agent_sdk::RecordProbeError) -> Self {
        Self(std::sync::Arc::new(error))
    }
}

impl std::fmt::Display for SdkRecordUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.0.as_ref(), f)
    }
}

impl std::error::Error for SdkRecordUnreadable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl PartialEq for SdkRecordUnreadable {
    fn eq(&self, other: &Self) -> bool {
        self.0.run_id() == other.0.run_id() && self.0.kind() == other.0.kind()
    }
}

/// The original serde failure for a descriptor rejected by the current type.
#[derive(Debug, Clone)]
pub struct DescriptorFormatMismatch(std::sync::Arc<serde_json::Error>);

impl std::fmt::Display for DescriptorFormatMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.0.as_ref(), f)
    }
}

impl std::error::Error for DescriptorFormatMismatch {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl PartialEq for DescriptorFormatMismatch {
    fn eq(&self, other: &Self) -> bool {
        same_json_failure(&self.0, &other.0)
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RunRestoreFailure {
    #[error("{}", storage::resume_intent::REPLAY_SECRET_REASON)]
    ReplaySecretDetected,
    #[error("lane delivery wake was fenced: {0:?}")]
    LaneDeliveryFenced(storage::lane_delivery::LaneDeliveryNack),
    /// A delivery wake of a lane root stopped by a saved wait that only the chat's
    /// Resume continues. `cause` is the ordinary loader's own failure, kept for the log.
    #[error("the saved wait needs the lane chat's Resume ({cause})")]
    ChatResumeRequired {
        #[source]
        cause: Box<RunRestoreFailure>,
    },
    /// A delivery wake of a lane root whose current execution an `Activated` recovery claim
    /// names: never woken automatically, only the lane chat's Resume (or a human message in
    /// it) continues it.
    #[error(
        "an activated recovery claim names this execution; only the lane chat's Resume continues it"
    )]
    ActivatedClaimRequiresChatResume,
    #[error("run storage が設定されていません")]
    StorageNotConfigured,
    #[error("復元用コンテキストの消費を保存できません: {0}")]
    SnapshotConsumeFailed(String),
    #[error("復元用コンテキストがありません")]
    MissingContext,
    #[error("復元用コンテキストが破損しています: {0}")]
    CorruptContext(#[source] CorruptContextError),
    #[error(
        "保存形式の不一致のため復元できません（ビルド更新などで保存形式が変わった可能性があります）: {0}"
    )]
    DescriptorFormatMismatch(#[source] DescriptorFormatMismatch),
    #[error("復元できない実行設定です: {0}")]
    UnsupportedConfig(String),
    /// A saved Orchestrator with a parent predates ADR 0044 §2 and is never revived.
    /// The original snapshot is left untouched as evidence.
    #[error(
        "保存済みの子 Orchestrator run（親 {parent}、thread {thread}）は ADR 0044 により復元しません。元の snapshot は保持されます。必要な作業は brief にまとめて新しい run で再開してください"
    )]
    NestedOrchestrator { parent: String, thread: String },
    /// The operator stopped the run; only resuming its thread root lifts the stop.
    #[error(
        "ユーザーが停止した実行のため継続しません。作業がまだ必要なら新しい run に委譲するか、ユーザーに確認してください"
    )]
    StoppedByOperator,
    /// Cancellation discards the run, so nothing may continue it.
    #[error("取り消された実行のため継続しません。作業がまだ必要なら新しい run に委譲してください")]
    Cancelled,
    /// Retention deleted the thread (or the thread of the run); nothing may restore it.
    #[error("{0}")]
    ThreadDeleted(crate::thread_retention::ThreadDeleted),
}

impl RunRestoreFailure {
    /// Classify a persisted descriptor decode error without retrying with an older type.
    pub fn from_descriptor_decode(source: serde_json::Error) -> Self {
        use serde_json::error::Category;
        match source.classify() {
            Category::Data => {
                Self::DescriptorFormatMismatch(DescriptorFormatMismatch(source.into()))
            }
            Category::Syntax | Category::Eof | Category::Io => {
                Self::CorruptContext(CorruptContextError::descriptor_json(source))
            }
        }
    }

    /// The fixed, content-free class of the failure for structured logs.
    #[must_use]
    pub fn kind(&self) -> RunRestoreFailureKind {
        match self {
            Self::ReplaySecretDetected => RunRestoreFailureKind::ReplaySecretDetected,
            Self::LaneDeliveryFenced(_) => RunRestoreFailureKind::LaneDeliveryFenced,
            Self::ChatResumeRequired { .. } => RunRestoreFailureKind::ChatResumeRequired,
            Self::ActivatedClaimRequiresChatResume => {
                RunRestoreFailureKind::ActivatedClaimRequiresChatResume
            }
            Self::StorageNotConfigured => RunRestoreFailureKind::StorageNotConfigured,
            Self::SnapshotConsumeFailed(_) => RunRestoreFailureKind::SnapshotConsumeFailed,
            Self::MissingContext => RunRestoreFailureKind::MissingContext,
            Self::CorruptContext(cause) => RunRestoreFailureKind::CorruptContext(cause.kind()),
            Self::DescriptorFormatMismatch(_) => RunRestoreFailureKind::DescriptorFormatMismatch,
            Self::UnsupportedConfig(_) => RunRestoreFailureKind::UnsupportedConfig,
            Self::NestedOrchestrator { .. } => RunRestoreFailureKind::NestedOrchestrator,
            Self::StoppedByOperator => RunRestoreFailureKind::StoppedByOperator,
            Self::Cancelled => RunRestoreFailureKind::Cancelled,
            Self::ThreadDeleted(_) => RunRestoreFailureKind::ThreadDeleted,
        }
    }
}

/// The class of a [`RunRestoreFailure`]; [`Self::as_str`] is its log name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunRestoreFailureKind {
    ReplaySecretDetected,
    LaneDeliveryFenced,
    ChatResumeRequired,
    ActivatedClaimRequiresChatResume,
    StorageNotConfigured,
    SnapshotConsumeFailed,
    MissingContext,
    CorruptContext(CorruptContextKind),
    DescriptorFormatMismatch,
    UnsupportedConfig,
    NestedOrchestrator,
    StoppedByOperator,
    Cancelled,
    ThreadDeleted,
}

impl RunRestoreFailureKind {
    /// A fixed literal: never a path, a saved text or a lower error's message.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReplaySecretDetected => "replay_secret_detected",
            Self::LaneDeliveryFenced => "lane_delivery_fenced",
            Self::ChatResumeRequired => "chat_resume_required",
            Self::ActivatedClaimRequiresChatResume => "activated_claim_requires_chat_resume",
            Self::StorageNotConfigured => "storage_not_configured",
            Self::SnapshotConsumeFailed => "snapshot_consume_failed",
            Self::MissingContext => "missing_context",
            Self::CorruptContext(kind) => kind.as_str(),
            Self::DescriptorFormatMismatch => "descriptor_format_mismatch",
            Self::UnsupportedConfig => "unsupported_config",
            Self::NestedOrchestrator => "nested_orchestrator",
            Self::StoppedByOperator => "stopped_by_operator",
            Self::Cancelled => "cancelled",
            Self::ThreadDeleted => "thread_deleted",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::RuntimeError;

    #[test]
    fn sdk_rejection_release_error_hides_display_but_retains_typed_source() {
        let cause = RuntimeError::Model {
            reason: "sensitive upstream detail".to_owned(),
        };
        let error = RuntimeError::SdkRejectionReleaseFailed {
            cause: Box::new(cause.clone()),
        };

        assert_eq!(
            error.to_string(),
            "the rejected SDK tool batch could not be safely released"
        );
        assert!(
            !error.to_string().contains("sensitive upstream detail"),
            "source text is never part of the fixed refusal message"
        );
        let source = error
            .source()
            .expect("the typed cause is exposed as source");
        let source = source
            .downcast_ref::<Box<RuntimeError>>()
            .expect("thiserror retains the boxed runtime error as the source type");
        assert_eq!(source.as_ref(), &cause);
    }
}
