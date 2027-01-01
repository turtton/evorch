//! compaction 発火ポリシー（T7 で実装）。

use std::collections::BTreeMap;

use config::{CompactionConfig, SummarizerKind};

use crate::prompt::ModelFamily;

const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 200_000;
const DEFAULT_THRESHOLD: f64 = 0.75;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SummarizerKindSel {
    Model,
    Structural,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactionSettings {
    pub enabled: bool,
    pub threshold: f64,
    pub context_window_tokens: u64,
    pub model_overrides: BTreeMap<String, u64>,
    /// Windows resolved from provider /models or models.dev for this runtime.
    pub catalog_windows: BTreeMap<String, u64>,
    pub keep_recent_tokens: u64,
    pub cooldown_turns: u32,
    pub failure_cooldown_turns: u32,
    pub summary_idle_timeout_secs: u64,
    pub summary_timeout_secs: u64,
    pub max_compactions_per_run: u64,
    pub max_summary_bytes: u64,
    pub summarizer: SummarizerKindSel,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: DEFAULT_THRESHOLD,
            context_window_tokens: DEFAULT_CONTEXT_WINDOW_TOKENS,
            model_overrides: BTreeMap::new(),
            catalog_windows: BTreeMap::new(),
            keep_recent_tokens: 20_000,
            cooldown_turns: 1,
            failure_cooldown_turns: 4,
            summary_idle_timeout_secs: 90,
            summary_timeout_secs: 600,
            max_compactions_per_run: 32,
            max_summary_bytes: 16_384,
            summarizer: SummarizerKindSel::Model,
        }
    }
}

impl From<&CompactionConfig> for CompactionSettings {
    fn from(config: &CompactionConfig) -> Self {
        let threshold = if config.threshold.is_nan() {
            DEFAULT_THRESHOLD
        } else {
            config.threshold.clamp(f64::MIN_POSITIVE, 1.0)
        };
        let context_window_tokens = match config.context_window_tokens {
            0 => DEFAULT_CONTEXT_WINDOW_TOKENS,
            window => window,
        };
        let summarizer = match config.summarizer {
            SummarizerKind::Model => SummarizerKindSel::Model,
            SummarizerKind::Structural => SummarizerKindSel::Structural,
        };

        let model_overrides = config
            .model_overrides
            .iter()
            // 0 の override は比率計算の 0 除算を招くため、baseline へ正規化する。
            .map(|(model, window)| {
                let window = match window {
                    0 => context_window_tokens,
                    window => *window,
                };
                (model.clone(), window)
            })
            .collect();

        Self {
            enabled: config.enabled,
            threshold,
            context_window_tokens,
            model_overrides,
            catalog_windows: BTreeMap::new(),
            keep_recent_tokens: config.keep_recent_tokens,
            cooldown_turns: config.cooldown_turns,
            failure_cooldown_turns: config.failure_cooldown_turns.max(1),
            summary_idle_timeout_secs: config.summary_idle_timeout_secs.max(1),
            summary_timeout_secs: config.summary_timeout_secs.max(1),
            // 0 は設定ミスとして既定値へ正規化する (上限 0 は圧縮の事実上の無効化を
            // 黙って意味してしまうため)。
            max_compactions_per_run: if config.max_compactions_per_run == 0 {
                32
            } else {
                config.max_compactions_per_run
            },
            max_summary_bytes: config.max_summary_bytes,
            summarizer,
        }
    }
}

pub(crate) fn resolve_window(
    settings: &CompactionSettings,
    model_id: &str,
    catalog_window: Option<u64>,
) -> (u64, event_bus::WindowSource) {
    if let Some(window) = settings.model_overrides.get(model_id) {
        return (*window, event_bus::WindowSource::Override);
    }
    if let Some(window) = settings
        .catalog_windows
        .get(model_id)
        .copied()
        .or(catalog_window)
    {
        return (window, event_bus::WindowSource::Catalog);
    }
    (
        settings.context_window_tokens,
        event_bus::WindowSource::Default,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerDecision {
    Trigger,
    BelowThreshold,
    Disabled,
    Cooldown,
    AlreadyThisBoundary,
    InFlight,
    /// 直前の圧縮成功後にまだ閾値未満の境界を観測していない (自動のみ)。
    Suspended,
    /// run あたりの圧縮回数上限に達した。
    BudgetExhausted,
    /// A restart's summary was committed and the request from its checkpoint (B) is not answered
    /// yet.
    AwaitingFirstRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuardDecision {
    Disabled,
    InFlight,
    AlreadyThisBoundary,
    Cooldown,
    /// run あたりの圧縮回数上限に達した。
    BudgetExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThresholdDecision {
    Trigger,
    BelowThreshold,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CompactionLoopState {
    pub last_handled_gen: u64,
    pub turn_counter: u64,
    pub last_compaction_turn: Option<u64>,
    pub compacted_this_boundary: bool,
    /// Summary attempts, including failures (run budget).
    pub compaction_count: u64,
    /// 自動トリガの一時停止。圧縮成功時に立ち、閾値未満の境界観測で解除される
    /// (圧縮後も閾値超過が続く場合の自動連鎖を止めるラチェット)。
    pub auto_suspended: bool,
    pub checkpoint_seq: u32,
    pub in_flight: bool,
    pub last_estimated_tokens: u64,
    /// Heuristic of visible history immediately after the last model response.
    pub last_usage_estimated_tokens: Option<u64>,
    /// An automatic compaction already reported that it found nothing to cut. Cleared
    /// when a compaction commits, so a stuck run is reported once, not at every boundary.
    pub nothing_to_compact_reported: bool,
    pub consecutive_failures: u32,
    pub retry_after_turn: u64,
    /// Build checkpoints with the SDK projection (1B-b2 H-2). Off by default; a compaction of the
    /// run's own turns it on only when its destination resolves to the resident SDK backend.
    pub sdk_projection: bool,
    /// The compaction in flight is the summary of a restarted run's sealed tool wait, not one of
    /// the run's own compactions: the rules that hold compactions back (the setting, the
    /// cooldown, the same-boundary and per-run limits) and the per-run count do not apply to it.
    pub restart_summary: bool,
    /// The restart summary in flight is of a batch whose results the host cannot prove never
    /// reached the old SDK session: its checkpoint says so to the new one.
    pub batch_return_unknown: bool,
    /// A restart summary has been committed and the request that starts from its checkpoint (B)
    /// has not been answered yet: no other compaction may replace the history before it.
    pub restart_b_pending: bool,
    /// The compaction in flight is one of the run's own (manual, automatic, an agent's) made for
    /// a run served by the resident SDK backend.
    pub sdk_own_summary: bool,
    /// The raw index of the assistant message of the tool batch the SDK session of that
    /// compaction waits on, when the history ends in one. The cut then ends before that batch,
    /// which the host draws once it is complete (see [`crate::context::AfterBatch`]).
    pub sdk_open_batch: Option<usize>,
    /// Set only while the compaction in flight completes a boundary that stopped the run's SDK
    /// session and was not committed. The boundary was approved when it began, so none of the
    /// rules that hold a new compaction back (the setting, the cooldown, the per-run limit, the
    /// same-boundary rule, the threshold, the pause of automatic compaction) applies to it.
    pub sdk_recovery: Option<SdkRecoveryExpectation>,
    /// Set only while the compaction in flight is the host summary that continues a finished SDK
    /// run: its cut keeps the user input the run has not answered raw, and carries the input
    /// since the last point the host proved a turn complete into the checkpoint.
    pub finished: Option<crate::sdk_finished::FinishedPlan>,
}

/// What the completion of a stopped boundary was prepared for: the first request that follows it
/// (the one the candidate session was started for) and the configuration generation that proved
/// it, both checked again right before the checkpoint is committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SdkRecoveryExpectation {
    pub first: crate::SdkFirstRequest,
    pub generation: usize,
    /// The raw index where input saved after the boundary stopped begins, when the boundary is
    /// rebuilt without it (see `sdk_stopped::tail_of`). Not part of what drift compares.
    pub tail: Option<usize>,
}

impl CompactionLoopState {
    pub(crate) fn record_failure(&mut self, settings: &CompactionSettings) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let multiplier = 1_u64 << self.consecutive_failures.saturating_sub(1).min(6);
        let delay = u64::from(settings.failure_cooldown_turns.max(1)).saturating_mul(multiplier);
        self.retry_after_turn = self.turn_counter.saturating_add(delay);
        self.compacted_this_boundary = true;
    }
}

/// 全理由共通の抑制条件を Disabled、InFlight、境界、Cooldown の順に判定する。
pub(crate) fn guard_decision(
    state: &CompactionLoopState,
    settings: &CompactionSettings,
) -> Option<GuardDecision> {
    if !settings.enabled {
        return Some(GuardDecision::Disabled);
    }
    if state.in_flight {
        return Some(GuardDecision::InFlight);
    }
    if state.compacted_this_boundary {
        return Some(GuardDecision::AlreadyThisBoundary);
    }
    if state.turn_counter < state.retry_after_turn {
        return Some(GuardDecision::Cooldown);
    }
    if state.last_compaction_turn.is_some_and(|last_turn| {
        state.turn_counter.saturating_sub(last_turn) < u64::from(settings.cooldown_turns)
    }) {
        return Some(GuardDecision::Cooldown);
    }
    if state.compaction_count >= settings.max_compactions_per_run {
        return Some(GuardDecision::BudgetExhausted);
    }
    None
}

/// 共通抑制条件の後に自動発火の使用率を判定する。
pub(crate) fn should_trigger(
    state: &CompactionLoopState,
    settings: &CompactionSettings,
    estimated_tokens: u64,
    window_tokens: u64,
) -> TriggerDecision {
    if let Some(decision) = guard_decision(state, settings) {
        return match decision {
            GuardDecision::Disabled => TriggerDecision::Disabled,
            GuardDecision::InFlight => TriggerDecision::InFlight,
            GuardDecision::AlreadyThisBoundary => TriggerDecision::AlreadyThisBoundary,
            GuardDecision::Cooldown => TriggerDecision::Cooldown,
            GuardDecision::BudgetExhausted => TriggerDecision::BudgetExhausted,
        };
    }

    if state.auto_suspended {
        return TriggerDecision::Suspended;
    }
    if state.restart_b_pending {
        return TriggerDecision::AwaitingFirstRequest;
    }
    match threshold_decision(settings, estimated_tokens, window_tokens) {
        ThresholdDecision::Trigger => TriggerDecision::Trigger,
        ThresholdDecision::BelowThreshold => TriggerDecision::BelowThreshold,
    }
}

pub(crate) fn threshold_decision(
    settings: &CompactionSettings,
    estimated_tokens: u64,
    window_tokens: u64,
) -> ThresholdDecision {
    let ratio = estimated_tokens as f64 / window_tokens as f64;
    if ratio >= settings.threshold {
        ThresholdDecision::Trigger
    } else {
        ThresholdDecision::BelowThreshold
    }
}

pub(crate) fn compaction_policy_text(settings: &CompactionSettings, family: ModelFamily) -> String {
    let cache_guidance = match family {
        ModelFamily::Claude => {
            "Preserve Claude prompt-cache prefix stability; do not break the stable prompt prefix unnecessarily."
        }
        ModelFamily::OpenAiReasoning
        | ModelFamily::Gpt
        | ModelFamily::Gemini
        | ModelFamily::Kimi
        | ModelFamily::Unknown => {
            "Preserve provider cache reuse; do not break the stable prompt prefix unnecessarily."
        }
    };
    let threshold_percent = settings.threshold * 100.0;

    format!(
        "Compaction becomes eligible when context usage reaches {threshold_percent}% of the context window.\n\
{cache_guidance}\n\
call the `compact` tool at meaningful task boundaries when compaction is eligible.\n\
avoid consecutive compaction; cooldown {} turn(s) applies.",
        settings.cooldown_turns
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::ModelFamily;
    use config::{CompactionConfig, SummarizerKind};
    use std::collections::BTreeMap;

    fn state() -> CompactionLoopState {
        CompactionLoopState {
            last_handled_gen: 0,
            turn_counter: 0,
            last_compaction_turn: None,
            compacted_this_boundary: false,
            compaction_count: 0,
            auto_suspended: false,
            checkpoint_seq: 0,
            in_flight: false,
            last_estimated_tokens: 0,
            last_usage_estimated_tokens: None,
            nothing_to_compact_reported: false,
            consecutive_failures: 0,
            retry_after_turn: 0,
            sdk_projection: false,
            restart_summary: false,
            batch_return_unknown: false,
            restart_b_pending: false,
            sdk_own_summary: false,
            sdk_open_batch: None,
            sdk_recovery: None,
            finished: None,
        }
    }

    #[test]
    fn failed_attempts_back_off_even_without_success() {
        let settings = CompactionSettings::default();
        let mut state = CompactionLoopState {
            turn_counter: 10,
            ..Default::default()
        };
        state.record_failure(&settings);
        assert_eq!(state.retry_after_turn, 14);
        assert_eq!(
            guard_decision(&state, &settings),
            Some(GuardDecision::AlreadyThisBoundary)
        );
        state.compacted_this_boundary = false;
        for turn in 11..14 {
            state.turn_counter = turn;
            assert_eq!(
                guard_decision(&state, &settings),
                Some(GuardDecision::Cooldown)
            );
        }
        state.turn_counter = 14;
        assert_eq!(guard_decision(&state, &settings), None);
        state.record_failure(&settings);
        assert_eq!(state.retry_after_turn, 22);
        state.compacted_this_boundary = false;
        state.turn_counter = 15;
        assert_eq!(
            guard_decision(&state, &settings),
            Some(GuardDecision::Cooldown)
        );
    }

    // Given: 75% 閾値と 1000 token window
    // When: 閾値直前・一致・直後の推定値を判定する
    // Then: 749 は未達、750 と 751 は発火する
    #[test]
    fn trigger_boundary_at_seventy_five_percent_is_inclusive() {
        let settings = CompactionSettings::default();
        let state = state();
        let cases = [
            (749, TriggerDecision::BelowThreshold),
            (750, TriggerDecision::Trigger),
            (751, TriggerDecision::Trigger),
        ];
        for (estimate, expected) in cases {
            assert_eq!(should_trigger(&state, &settings, estimate, 1_000), expected);
        }
    }

    // Given: 75% 閾値と既定の 200000 token window
    // When: 150000 token を判定する
    // Then: 比率一致を発火として扱う
    #[test]
    fn trigger_boundary_equality_scales_to_default_window() {
        assert_eq!(
            should_trigger(&state(), &CompactionSettings::default(), 150_000, 200_000),
            TriggerDecision::Trigger
        );
    }

    // Given: a restart's summary committed whose first request (B) is not answered, at, below and
    //        above the threshold, then B answered
    // When: the automatic trigger is judged
    // Then: it never fires before B, whatever the estimate, and judges as usual afterwards
    #[test]
    fn no_automatic_compaction_triggers_before_the_restart_summarys_first_request() {
        let settings = CompactionSettings::default();
        let mut state = state();
        state.restart_b_pending = true;
        for estimate in [0, 749, 750, 1_000, 5_000] {
            assert_eq!(
                should_trigger(&state, &settings, estimate, 1_000),
                TriggerDecision::AwaitingFirstRequest,
                "{estimate}"
            );
        }
        state.restart_b_pending = false;
        assert_eq!(
            should_trigger(&state, &settings, 750, 1_000),
            TriggerDecision::Trigger
        );
    }

    // Given: cooldown=1 で同じターンに圧縮済み
    // When: 同一ターンと次ターンを判定する
    // Then: 同一ターンだけ抑制し、次ターンは再び発火可能になる
    #[test]
    fn cooldown_blocks_current_turn_and_expires_on_next_turn() {
        let settings = CompactionSettings::default();
        let mut state = state();
        state.turn_counter = 8;
        state.last_compaction_turn = Some(8);
        assert_eq!(
            should_trigger(&state, &settings, 750, 1_000),
            TriggerDecision::Cooldown
        );
        state.turn_counter = 9;
        assert_eq!(
            should_trigger(&state, &settings, 750, 1_000),
            TriggerDecision::Trigger
        );
    }

    // Given: 個別の抑制条件が有効
    // When: 閾値超過を判定する
    // Then: 各条件に対応する決定を返す
    #[test]
    fn trigger_guards_return_their_specific_decisions() {
        let settings = CompactionSettings::default();
        let mut boundary_state = state();
        boundary_state.compacted_this_boundary = true;
        assert_eq!(
            should_trigger(&boundary_state, &settings, 750, 1_000),
            TriggerDecision::AlreadyThisBoundary
        );
        let mut in_flight_state = state();
        in_flight_state.in_flight = true;
        assert_eq!(
            should_trigger(&in_flight_state, &settings, 750, 1_000),
            TriggerDecision::InFlight
        );
        let disabled_settings = CompactionSettings {
            enabled: false,
            ..CompactionSettings::default()
        };
        assert_eq!(
            should_trigger(&state(), &disabled_settings, 750, 1_000),
            TriggerDecision::Disabled
        );
    }

    // Given: 全抑制条件が同時に成立
    // When: 発火可否を判定する
    // Then: Disabled, InFlight, AlreadyThisBoundary, Cooldown の順で先の条件が勝つ
    #[test]
    fn check_order_prefers_disabled_then_in_flight_then_boundary_then_cooldown() {
        let mut settings = CompactionSettings {
            enabled: false,
            ..CompactionSettings::default()
        };
        let mut state = state();
        state.in_flight = true;
        state.compacted_this_boundary = true;
        state.last_compaction_turn = Some(0);
        assert_eq!(
            should_trigger(&state, &settings, 750, 1_000),
            TriggerDecision::Disabled
        );
        settings.enabled = true;
        assert_eq!(
            should_trigger(&state, &settings, 750, 1_000),
            TriggerDecision::InFlight
        );
        state.in_flight = false;
        assert_eq!(
            should_trigger(&state, &settings, 750, 1_000),
            TriggerDecision::AlreadyThisBoundary
        );
        state.compacted_this_boundary = false;
        assert_eq!(
            should_trigger(&state, &settings, 750, 1_000),
            TriggerDecision::Cooldown
        );
    }

    // Given: baseline と完全一致するモデル override
    // When: 既知・未知モデルの window を解決する
    // Then: 既知モデルは override、未知モデルは baseline を使う
    #[test]
    fn resolve_window_prefers_exact_override_and_falls_back_to_baseline() {
        let settings = CompactionSettings {
            context_window_tokens: 128_000,
            model_overrides: BTreeMap::from([(String::from("claude-sonnet-4-5"), 180_000)]),
            ..CompactionSettings::default()
        };
        assert_eq!(
            resolve_window(&settings, "claude-sonnet-4-5", None).0,
            180_000
        );
        assert_eq!(resolve_window(&settings, "unknown-model", None).0, 128_000);
    }

    // Given: window=0 の override を含む config
    // When: runtime settings へ変換する
    // Then: 0 の override は baseline window へ正規化され、非 0 は保持される
    #[test]
    fn settings_from_config_normalizes_zero_model_overrides_to_baseline() {
        let config = CompactionConfig {
            context_window_tokens: 128_000,
            model_overrides: BTreeMap::from([
                (String::from("model-zero"), 0),
                (String::from("model-kept"), 99_000),
            ]),
            ..CompactionConfig::default()
        };
        let settings = CompactionSettings::from(&config);
        assert_eq!(resolve_window(&settings, "model-zero", None).0, 128_000);
        assert_eq!(resolve_window(&settings, "model-kept", None).0, 99_000);
    }

    // Given: 全項目を既定値と異なる値にした config
    // When: runtime settings に変換する
    // Then: 全項目と summarizer 変種が保持される
    #[test]
    fn settings_from_config_maps_all_fields() {
        let config = CompactionConfig {
            enabled: false,
            threshold: 0.8,
            context_window_tokens: 128_000,
            model_overrides: BTreeMap::from([(String::from("model-a"), 99_000)]),
            keep_recent_tokens: 12_000,
            cooldown_turns: 3,
            failure_cooldown_turns: 6,
            summary_idle_timeout_secs: 120,
            summary_timeout_secs: 420,
            max_compactions_per_run: 7,
            max_summary_bytes: 8_192,
            summarizer: SummarizerKind::Structural,
            idle: Default::default(),
        };
        let settings = CompactionSettings::from(&config);
        assert_eq!(
            settings,
            CompactionSettings {
                enabled: false,
                threshold: 0.8,
                context_window_tokens: 128_000,
                model_overrides: BTreeMap::from([(String::from("model-a"), 99_000)]),
                catalog_windows: BTreeMap::new(),
                keep_recent_tokens: 12_000,
                cooldown_turns: 3,
                failure_cooldown_turns: 6,
                summary_idle_timeout_secs: 120,
                summary_timeout_secs: 420,
                max_compactions_per_run: 7,
                max_summary_bytes: 8_192,
                summarizer: SummarizerKindSel::Structural,
            }
        );
    }

    // Given: 範囲外 threshold と zero window
    // When: runtime settings に変換する
    // Then: threshold を有効範囲へ clamp し、window は既定値へ戻す
    #[test]
    fn settings_from_config_clamps_threshold_and_falls_back_from_zero_window() {
        let zero = CompactionConfig {
            threshold: 0.0,
            context_window_tokens: 0,
            ..CompactionConfig::default()
        };
        let high = CompactionConfig {
            threshold: 1.5,
            ..CompactionConfig::default()
        };
        let zero_settings = CompactionSettings::from(&zero);
        let high_settings = CompactionSettings::from(&high);
        assert!(zero_settings.threshold > 0.0);
        assert_eq!(zero_settings.context_window_tokens, 200_000);
        assert_eq!(high_settings.threshold, 1.0);
    }

    // Given: 75% threshold と全 ModelFamily 変種
    // When: compaction policy 文を生成する
    // Then: 必須4条項が全ファミリに含まれ、Claude は prefix cache を明示する
    #[test]
    fn policy_text_contains_required_clauses_for_every_model_family() {
        let settings = CompactionSettings::default();
        let families = [
            ModelFamily::Claude,
            ModelFamily::OpenAiReasoning,
            ModelFamily::Gpt,
            ModelFamily::Gemini,
            ModelFamily::Kimi,
            ModelFamily::Unknown,
        ];
        for family in families {
            let text = compaction_policy_text(&settings, family);
            assert!(text.contains("75"), "family={family:?}");
            for clause in [
                "do not break the stable prompt prefix unnecessarily",
                "call the `compact` tool at meaningful task boundaries",
                "avoid consecutive compaction; cooldown 1 turn(s)",
            ] {
                assert!(text.contains(clause), "family={family:?}, clause={clause}");
            }
            assert!(text.lines().count() <= 12, "family={family:?}");
        }
        let claude = compaction_policy_text(&settings, ModelFamily::Claude);
        let generic = compaction_policy_text(&settings, ModelFamily::Gpt);
        assert!(claude.contains("Claude prompt-cache prefix stability"));
        assert!(generic.contains("provider cache reuse"));
        assert_ne!(claude, generic);
    }

    // Given: 圧縮試行回数が予算上限に達した state
    // When: 自動トリガを判定する
    // Then: 閾値超過でも BudgetExhausted で抑止される
    #[test]
    fn exhausted_budget_blocks_trigger_above_threshold() {
        let settings = CompactionSettings {
            max_compactions_per_run: 2,
            ..CompactionSettings::default()
        };
        let state = CompactionLoopState {
            compaction_count: 2,
            ..CompactionLoopState::default()
        };

        assert_eq!(
            should_trigger(&state, &settings, 900, 1_000),
            TriggerDecision::BudgetExhausted
        );
    }

    // Given: 圧縮成功直後 (auto_suspended=true) の state
    // When: 閾値超過のまま自動トリガを判定する
    // Then: Suspended で抑止され、解除後は再発火する
    #[test]
    fn suspended_state_blocks_automatic_trigger_until_rearmed() {
        let settings = CompactionSettings::default();
        let suspended = CompactionLoopState {
            auto_suspended: true,
            ..CompactionLoopState::default()
        };

        assert_eq!(
            should_trigger(&suspended, &settings, 900, 1_000),
            TriggerDecision::Suspended
        );
        assert_eq!(
            should_trigger(&CompactionLoopState::default(), &settings, 900, 1_000),
            TriggerDecision::Trigger
        );
    }
}
