//! AgentRun の識別子・設定、および表層用の DTO を定義します。

use std::fmt;
use std::path::PathBuf;

use event_bus::AgentRunPhase;
use serde::{Deserialize, Serialize};

/// ランタイム内の AgentRun を一意に識別する newtype。
///
/// 新規 run は ULID と同じ配置 (上位 48 bit が UNIX ミリ秒、残り 80 bit が乱数) で
/// 採番され、値の大小が作成順と一致する。[`Display`](std::fmt::Display) は
/// `run-{26 桁の小文字 Crockford base32}` を返す。旧形式の連番 `run-{n}` は
/// 時刻成分 0 の値として保持し、同じ形式で表示・解釈する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(u128);

const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const ENCODED_LEN: usize = 26;
const RANDOM_BITS: u32 = 80;

impl RunId {
    /// 旧形式の連番 ID を構築する。
    pub const fn new(id: u64) -> Self {
        Self(id as u128)
    }

    /// 指定時刻と乱数から時刻順の ID を構築する。乱数は下位 80 bit のみ使う。
    pub(crate) const fn from_parts(unix_ms: u64, random: u128) -> Self {
        let time = (unix_ms as u128 & ((1 << 48) - 1)) << RANDOM_BITS;
        Self(time | (random & ((1 << RANDOM_BITS) - 1)))
    }

    const fn is_sequential(self) -> bool {
        self.0 <= u64::MAX as u128
    }

    /// 旧形式の連番 ID であればその番号を返す。
    pub const fn sequential_value(self) -> Option<u64> {
        if self.is_sequential() {
            Some(self.0 as u64)
        } else {
            None
        }
    }

    /// 直後の ID を返す。同一ミリ秒内の単調増加に使う。
    pub(crate) const fn successor(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_sequential() {
            return write!(f, "run-{}", self.0);
        }
        let mut encoded = [0_u8; ENCODED_LEN];
        let mut value = self.0;
        for slot in encoded.iter_mut().rev() {
            *slot = CROCKFORD[(value & 0x1f) as usize];
            value >>= 5;
        }
        f.write_str("run-")?;
        // CROCKFORD は ASCII のみ。
        f.write_str(std::str::from_utf8(&encoded).map_err(|_| fmt::Error)?)
    }
}

/// `run-` 接頭辞付きの run ID として解釈できない文字列。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid run ID: {0}")]
pub struct ParseRunIdError(String);

impl ParseRunIdError {
    /// The text that was not a run ID.
    pub(crate) fn input(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for RunId {
    type Err = ParseRunIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || ParseRunIdError(value.to_owned());
        let body = value.strip_prefix("run-").ok_or_else(invalid)?;
        if body.len() == ENCODED_LEN {
            let mut decoded = 0_u128;
            for (index, byte) in body.bytes().enumerate() {
                let digit = CROCKFORD
                    .iter()
                    .position(|candidate| *candidate == byte.to_ascii_lowercase())
                    .ok_or_else(invalid)? as u128;
                // 26 桁 x 5 bit = 130 bit のため、先頭桁は 0..=7 に限る。
                if index == 0 && digit > 7 {
                    return Err(invalid());
                }
                decoded = (decoded << 5) | digit;
            }
            let id = Self(decoded);
            return if id.is_sequential() {
                Err(invalid())
            } else {
                Ok(id)
            };
        }
        if body.is_empty() || !body.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        body.parse::<u64>().map(Self::new).map_err(|_| invalid())
    }
}

impl Serialize for RunId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RunId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = RunId;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a run ID string or a legacy numeric run ID")
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<RunId, E> {
                Ok(RunId::new(value))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<RunId, E> {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Internal learning stages are assigned by the runtime, never by delegate arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunPurpose {
    #[default]
    General,
    /// Setup assistant root, bound by the host before registration.
    Setup {
        binding: uuid::Uuid,
    },
    /// Dedicated Discord intake root, bound by the host to one connection. The runtime
    /// accepts it only through the declared host authority.
    DiscordIntake {
        generation: config::IntakeGeneration,
    },
    /// Dedicated GitHub intake root, bound by the host to one intake. The runtime accepts
    /// it only through the declared host authority.
    GithubIntake {
        generation: config::GithubGeneration,
    },
    /// Runtime-issued, read-only review of a generic thread objective.
    ThreadGoalReview {
        root_run_id: RunId,
        epoch: u64,
    },
    /// Runtime-issued independent lane review; never accepted from delegate arguments.
    LaneVerification {
        verification_id: event_bus::lane::VerificationId,
        lead_root: RunId,
    },
    LessonExtract {
        source_run_id: RunId,
    },
    LessonReview {
        source_run_id: RunId,
        extraction_run_id: RunId,
    },
}

impl RunPurpose {
    pub fn setup_binding(self) -> Option<uuid::Uuid> {
        match self {
            Self::Setup { binding } => Some(binding),
            _ => None,
        }
    }

    /// The service whose intake conversation the run is.
    pub fn intake_kind(self) -> Option<IntakeKind> {
        match self {
            Self::DiscordIntake { .. } => Some(IntakeKind::Discord),
            Self::GithubIntake { .. } => Some(IntakeKind::Github),
            _ => None,
        }
    }

    /// Whether the run is an intake of any service: it reads outside text, and is sealed
    /// off from what an ordinary conversation may reach.
    pub fn is_intake(self) -> bool {
        self.intake_kind().is_some()
    }
}

/// Which service an intake conversation reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeKind {
    Discord,
    Github,
}

impl IntakeKind {
    /// What the intake check of this service answers when it refuses.
    pub(crate) const fn refusal(self) -> &'static str {
        match self {
            Self::Discord => crate::discord_intake::REFUSED,
            Self::Github => crate::github_intake::REFUSED,
        }
    }
}

/// What a user typed, when the prompt a run received also holds the bodies of
/// the skills they attached with `@name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOrigin {
    pub typed: String,
    pub skills: Vec<String>,
}

/// Frozen routing input for an explicitly delegated final Reviewer, not execution authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewBasis {
    pub worker: RunId,
    pub models: Vec<config::ChainEntryConfig>,
}

/// AgentRun の実行設定。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunConfig {
    /// Explicit host /goal input, consumed before starting a chat root.
    pub initial_thread_goal: Option<(String, Vec<String>)>,
    /// The host's submission ID for this run's new prompt. When set, the
    /// runtime records the prompt's delivery receipt under this ID. Consumed
    /// when the run starts, so delegated children never inherit it.
    pub initial_prompt_id: Option<String>,
    /// Names of the skills the user attached to this run's new prompt with
    /// `@name`. The runtime reads their bodies and appends them to the prompt
    /// the agent sees, keeping the user's own words and the skill bodies apart
    /// in review evidence. Consumed when the prompt is accepted, so delegated
    /// children never inherit it.
    pub skill_mentions: Vec<String>,
    /// Set by the runtime when it expanded `skill_mentions` into a new chat's
    /// first prompt, so the run's published instruction can name what the
    /// user typed. Hosts leave it empty; consumed when the run starts.
    pub prompt_origin: Option<PromptOrigin>,
    /// Immutable runtime execution scope; never accepted from model arguments.
    pub lane_scope: Option<event_bus::lane::LaneScope>,
    pub spawn_credits: crate::budget_tracker::SpawnCredits,
    pub budget: crate::budget_tracker::BudgetSettings,
    /// Durable task identity when this run is attached to a task.
    pub task_id: Option<String>,
    /// Runtime-prepared final input for output attachments, already size-checked.
    /// Hosts leave this empty; consumed at registration instead of augmenting twice.
    #[doc(hidden)]
    pub prepared_initial_prompt: Option<String>,
    pub memory: Option<crate::memory::MemoryBoundary>,
    pub learning_internal: bool,
    /// Trusted runtime authority for direct conversation roots; never accepted by
    /// model-facing delegation tools. Defaults to false; category alone grants nothing.
    pub conversation: bool,
    /// Trusted runtime authority; not accepted by model-facing delegation tools.
    pub purpose: RunPurpose,
    /// Bounded non-secret summary from the host, only used for the first System.
    pub setup_summary: Option<String>,
    /// Set by the runtime at final-review delegation, never copied from the parent.
    #[doc(hidden)]
    pub review_basis: Option<ReviewBasis>,
    /// Set by the runtime when it delegates a Planner that gets a dedicated scratch with
    /// read-only access to everything else. Never inherited, never taken from delegate
    /// arguments or settings; a restored run takes it only from its saved descriptor.
    #[doc(hidden)]
    pub planner_scratch: bool,
    /// Explicit model selection for this run; absent means normal routing.
    pub model_preference: Option<crate::ModelPreference>,
    /// ユーザー入力を待ち受ける対話モードか。既定は `false` (非対話)。
    pub interactive: bool,
    /// Interactive run keeps waiting after each Stop until cancel/inbox close (chat session).
    pub keep_alive: bool,
    /// run の表示名。`None` の場合はロール名へフォールバックする。
    pub name: Option<String>,
    /// Worker 専用の実行プロファイル。システムプロンプトの category overlay と
    /// カテゴリにバインドされた論理モデルの選択に使う。
    /// `None` の場合は overlay を挿入しない。
    pub category: Option<String>,
    /// 委譲時に子 run の初期 System メッセージへ本文を注入する skill 名。既定は空。
    pub load_skills: Vec<String>,
    /// Allowed directories whose skills `load_skills` names, so the child can load them.
    pub allowed_skill_roots: Vec<std::path::PathBuf>,
    /// Project this run works in. Children always inherit their parent's;
    /// `None` binds a root run to the runtime's active project at registration.
    pub project_root: Option<PathBuf>,
}

/// AgentRun に割り当てられた workspace の検査用 DTO。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceInspection {
    /// run 開始時に決定した作業 root。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_root: Option<PathBuf>,
}

/// Occupancy of the most recent model request in the current execution.
/// This is a display observation, not part of the run summary sent to agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunContextUsage {
    pub used_tokens: u64,
    pub window_tokens: u64,
}

/// AgentRun の要約 (一覧表示用 DTO)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentSummary {
    /// 実行 ID。
    pub run_id: RunId,
    /// 親 run の ID。ルート run では `None`。
    pub parent_run_id: Option<RunId>,
    /// 表示名。`RunConfig::name` 未指定時はロール名。
    pub name: String,
    /// ロール名識別子。
    pub role_name: String,
    /// 現在の位相。
    pub phase: AgentRunPhase,
    /// 選択済みモデル識別子。
    pub model: String,
    /// ワーカーに指定されたカテゴリ。
    pub category: Option<String>,
    /// `Waiting` の間はその型付き理由が表示対象の二種のときに、`Running` の間は推論要求が
    /// provider の空き枠か Claude Agent SDK の常駐セッションの空きを待っているときだけ入る。
    /// GUI 向けの観測値であり、agent へ返す JSON には含めない。
    #[serde(skip)]
    pub waiting: Option<WaitingObservation>,
    /// The incarnation of a root run that an automatic wake restarted and that ended in
    /// `Error` again, until a Stop completes. In-memory only, for the GUI: never in the JSON
    /// returned to an agent.
    #[serde(skip)]
    pub automatic_wake_failure: Option<String>,
}

/// 利用者向けの表示が区別する待ち。`TurnCompleted` と `BlockingQuestions` は `Waiting` の
/// 型付き理由で、それ以外の理由 (`wait` ツール・同期 delegate・入力境界) は観測しない。
/// `ProviderCapacity` と `ResidentSession` だけは `Running` の run が持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitingObservation {
    /// interactive ターンを終えて次の入力を待っている。
    TurnCompleted,
    /// 回答必須の質問への回答を待っている。
    BlockingQuestions,
    /// 実行中の run の推論要求が、provider の同時実行上限の空き枠を待っている。
    ProviderCapacity,
    /// 実行中の run の推論要求が、Claude Agent SDK の常駐セッションの空き (`max_resident_sessions`) を
    /// 順番待ちしている。
    ResidentSession,
}

impl WaitingObservation {
    pub(crate) fn from_cause(cause: &event_bus::WaitingCause) -> Option<Self> {
        match cause {
            event_bus::WaitingCause::TurnCompleted => Some(Self::TurnCompleted),
            event_bus::WaitingCause::BlockingQuestions => Some(Self::BlockingQuestions),
            event_bus::WaitingCause::WaitTool { .. }
            | event_bus::WaitingCause::Delegates { .. }
            | event_bus::WaitingCause::InputBoundary => None,
        }
    }
}

/// 単一 AgentRun の詳細検査 (検査用 DTO)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentInspection {
    /// 実行 ID。
    pub run_id: RunId,
    /// ロール名識別子。
    pub role_name: String,
    /// 現在の位相。
    pub phase: AgentRunPhase,
    /// 保持するメッセージ数。
    pub message_count: usize,
    /// 割り当て済み workspace の検査情報。常に `Some`。
    pub workspace: Option<WorkspaceInspection>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_inspection_serializes_only_active_root() {
        let workspace = WorkspaceInspection {
            active_root: Some(PathBuf::from("/project")),
        };

        assert_eq!(
            serde_json::to_value(workspace).expect("serialize WorkspaceInspection"),
            serde_json::json!({ "active_root": "/project" }),
        );
    }

    #[test]
    fn workspace_inspection_omits_absent_active_root() {
        let workspace = WorkspaceInspection { active_root: None };

        assert_eq!(
            serde_json::to_value(workspace).expect("serialize WorkspaceInspection"),
            serde_json::json!({}),
        );
    }

    // Given: 数値 7 と 0 の RunId / When: Display / Then: "run-{n}" 形式 (イベント run_id と同一形式)
    #[test]
    fn run_id_displays_as_run_prefixed() {
        assert_eq!(RunId::new(7).to_string(), "run-7");
        assert_eq!(RunId::new(0).to_string(), "run-0");
    }

    // Given: 旧形式と時刻順の RunId / When: JSON 往復 / Then: 表示形式の文字列で保存し、旧数値形式も読める
    #[test]
    fn run_id_serializes_as_display_string_and_reads_legacy_numbers() {
        let timed = RunId::from_parts(1_700_000_000_000, 0xabc);
        let json = serde_json::to_value(timed).expect("serialize RunId");

        assert_eq!(json, serde_json::json!(timed.to_string()));
        assert_eq!(serde_json::from_value::<RunId>(json).unwrap(), timed);
        assert_eq!(
            serde_json::from_value::<RunId>(serde_json::json!(42)).unwrap(),
            RunId::new(42)
        );
    }

    // Given: 時刻順 ID の文字列 / When: 解釈 / Then: 26 桁 base32 のみ受理し旧連番と衝突しない
    #[test]
    fn run_id_parse_accepts_only_canonical_forms() {
        let timed = RunId::from_parts(1_700_000_000_000, u128::MAX);
        let text = timed.to_string();

        assert_eq!(text.len(), "run-".len() + 26);
        assert_eq!(text.parse::<RunId>(), Ok(timed));
        assert_eq!(
            text.to_uppercase().replace("RUN-", "run-").parse::<RunId>(),
            Ok(timed)
        );
        assert_eq!("run-7".parse::<RunId>(), Ok(RunId::new(7)));
        for invalid in [
            "7",
            "run-",
            "run-+7",
            "run-7x",
            "run-00000000000000000000000007",
            "run-8zzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert!(invalid.parse::<RunId>().is_err(), "{invalid}");
        }
        assert!(RunId::new(u64::MAX) < timed);
    }

    // Given: RunConfig / When: Default / Then: interactive は false (非対話が既定)
    #[test]
    fn run_config_defaults_to_non_interactive() {
        assert!(!RunConfig::default().interactive);
    }

    // Given: RunConfig / When: Default / Then: name は None (表示名未指定が既定)
    #[test]
    fn run_config_default_has_no_name() {
        assert!(RunConfig::default().name.is_none());
    }

    // Given: RunConfig / When: Default / Then: category は None (overlay 選択なし)
    #[test]
    fn run_config_default_has_no_category() {
        assert!(RunConfig::default().category.is_none());
    }

    // Given: RunConfig / When: Default / Then: load_skills は空 (skill 注入なし)
    #[test]
    fn run_config_default_has_no_load_skills() {
        assert!(RunConfig::default().load_skills.is_empty());
    }
}
