//! コンテキスト圧縮に関する設定型を定義します。

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::idle_compaction::IdleCompactionConfig;

/// Context compaction settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    /// Flag that enables context compaction.
    pub enabled: bool,
    /// Context usage ratio threshold at which compaction starts.
    pub threshold: f64,
    /// Default maximum number of context window tokens.
    pub context_window_tokens: u64,
    /// Maximum number of context window tokens per model ID.
    pub model_overrides: BTreeMap<String, u64>,
    /// Target number of recent tokens to keep after compaction. Without a safe boundary, less than this may be kept.
    pub keep_recent_tokens: u64,
    /// Number of turns after compaction during which recompaction is suppressed.
    pub cooldown_turns: u32,
    /// Base turn cooldown after summary failures; doubles after each failure.
    pub failure_cooldown_turns: u32,
    /// Maximum silence between summary text/reasoning updates.
    pub summary_idle_timeout_secs: u64,
    /// Overall deadline for one summary attempt (including provider retries).
    pub summary_timeout_secs: u64,
    /// Maximum number of compactions per run (guards against DoS/runaway).
    pub max_compactions_per_run: u64,
    /// Maximum size of the summary text in bytes.
    pub max_summary_bytes: u64,
    /// Method used for summarization.
    pub summarizer: SummarizerKind,
    /// Settings for compacting ahead of time, during idle input wait, before the prompt cache expires.
    pub idle: IdleCompactionConfig,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 0.75,
            context_window_tokens: 200_000,
            model_overrides: BTreeMap::new(),
            keep_recent_tokens: 20_000,
            cooldown_turns: 1,
            failure_cooldown_turns: 4,
            summary_idle_timeout_secs: 90,
            summary_timeout_secs: 600,
            max_compactions_per_run: 32,
            max_summary_bytes: 16_384,
            summarizer: SummarizerKind::Model,
            idle: IdleCompactionConfig::default(),
        }
    }
}

/// Method of context summarization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SummarizerKind {
    /// Summarize with a model.
    #[default]
    Model,
    /// Summarize from structural information.
    Structural,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{
        CompactionConfig, Config, IdleCompactionConfig, IdleDelay, IdleProviderConfig,
        SummarizerKind,
    };

    // Given: 既定の Config / When: compaction 設定を参照する / Then: 仕様どおりの既定値である
    #[test]
    fn defaults_use_documented_compaction_values() {
        let config = Config::default();

        assert!(config.compaction.enabled);
        assert_eq!(config.compaction.threshold, 0.75);
        assert_eq!(config.compaction.context_window_tokens, 200_000);
        assert!(config.compaction.model_overrides.is_empty());
        assert_eq!(config.compaction.keep_recent_tokens, 20_000);
        assert_eq!(config.compaction.cooldown_turns, 1);
        assert_eq!(config.compaction.summary_idle_timeout_secs, 90);
        assert_eq!(config.compaction.summary_timeout_secs, 600);
        assert_eq!(config.compaction.max_compactions_per_run, 32);
        assert_eq!(config.compaction.max_summary_bytes, 16_384);
        assert_eq!(config.compaction.summarizer, SummarizerKind::Model);
    }

    // Given: 全項目を指定した compaction テーブル / When: Config にパースする
    // Then: 指定値がすべて読み取られる
    #[test]
    fn parses_populated_compaction_section_from_toml() {
        let config: Config = toml::from_str(
            r#"
[compaction]
enabled = false
threshold = 0.9
context_window_tokens = 128000
keep_recent_tokens = 12000
cooldown_turns = 3
summary_idle_timeout_secs = 45
summary_timeout_secs = 420
max_summary_bytes = 8192
summarizer = "structural"

[compaction.model_overrides]
"gpt-5.2" = 150000
"claude-sonnet-4-5" = 180000
"#,
        )
        .expect("compaction 設定をパースできる");

        assert!(!config.compaction.enabled);
        assert_eq!(config.compaction.threshold, 0.9);
        assert_eq!(config.compaction.context_window_tokens, 128_000);
        assert_eq!(config.compaction.keep_recent_tokens, 12_000);
        assert_eq!(config.compaction.cooldown_turns, 3);
        assert_eq!(config.compaction.summary_idle_timeout_secs, 45);
        assert_eq!(config.compaction.summary_timeout_secs, 420);
        assert_eq!(config.compaction.max_summary_bytes, 8_192);
        assert_eq!(config.compaction.summarizer, SummarizerKind::Structural);
        assert_eq!(config.compaction.model_overrides["gpt-5.2"], 150_000);
        assert_eq!(
            config.compaction.model_overrides["claude-sonnet-4-5"],
            180_000
        );
    }

    // Given: compaction セクションに未知キーを含む TOML / When: Config にパースする
    // Then: 拒否される
    #[test]
    fn rejects_unknown_compaction_field() {
        let result = toml::from_str::<Config>("[compaction]\nunknown = 1\n");

        assert!(result.is_err(), "compaction の未知フィールドは拒否される");
    }

    // Given: 既定値と異なる compaction 設定 / When: TOML に直列化して再パースする
    // Then: 設定値が完全に保持される
    #[test]
    fn compaction_config_round_trips_through_toml() {
        let config = CompactionConfig {
            enabled: false,
            threshold: 0.8,
            context_window_tokens: 100_000,
            model_overrides: BTreeMap::from([(String::from("model-a"), 90_000)]),
            keep_recent_tokens: 10_000,
            cooldown_turns: 2,
            failure_cooldown_turns: 5,
            summary_idle_timeout_secs: 120,
            summary_timeout_secs: 420,
            max_compactions_per_run: 12,
            max_summary_bytes: 4_096,
            summarizer: SummarizerKind::Structural,
            idle: IdleCompactionConfig {
                enabled: true,
                threshold_percent: 55,
                providers: BTreeMap::from([(
                    String::from("work"),
                    IdleProviderConfig {
                        delay: IdleDelay::Minutes(7),
                        models: BTreeMap::from([
                            (String::from("model-a"), IdleDelay::Off),
                            (String::from("model-b"), IdleDelay::Minutes(30)),
                            (String::from("model-c"), IdleDelay::Inherit),
                        ]),
                    },
                )]),
            },
        };

        let serialized = toml::to_string(&config).expect("compaction 設定を直列化できる");
        let reparsed: CompactionConfig =
            toml::from_str(&serialized).expect("compaction 設定を再パースできる");

        assert_eq!(reparsed, config);
    }

    // Given: 複数モデルのコンテキスト上限 / When: model_overrides をパースする
    // Then: モデル ID ごとの上限マップになる
    #[test]
    fn parses_compaction_model_overrides_map() {
        let config: CompactionConfig = toml::from_str(
            r#"
context_window_tokens = 200000
[model_overrides]
"model-a" = 100000
"model-b" = 300000
"#,
        )
        .expect("model_overrides をパースできる");

        assert_eq!(config.model_overrides.len(), 2);
        assert_eq!(config.model_overrides["model-a"], 100_000);
        assert_eq!(config.model_overrides["model-b"], 300_000);
    }
}
