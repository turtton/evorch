//! 診断・権限・メトリクス・自己改善ドラフトに関する設定型を定義します。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// Level at which arbitrary diagnostic events are persisted. It does not apply to conversation or audit events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticPersistence {
    Off,
    #[default]
    Warnings,
    All,
}

/// Diagnostics (logging) settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DiagnosticsConfig {
    /// Log level (`trace`/`debug`/`info`/`warn`/`error`).
    pub log_level: String,
    /// Persisting diagnostics to the DB. By default only warning/error. Independent of the stderr log level.
    pub persistence: DiagnosticPersistence,
    /// Safely reduce terminal task progress during storage maintenance.
    pub retain_terminal_task_progress: bool,
    /// Log output directory. When unspecified, the default location is used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<String>,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        Self {
            log_level: "info".to_string(),
            persistence: DiagnosticPersistence::default(),
            retain_terminal_task_progress: true,
            log_dir: None,
        }
    }
}

/// Permission preset settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionConfig {
    /// Permission preset name.
    pub preset: String,
}

impl Default for PermissionConfig {
    fn default() -> Self {
        Self {
            preset: "default".to_string(),
        }
    }
}

/// Metrics collection settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    /// Flag that enables metrics collection.
    pub enabled: bool,
    /// Number of days to keep per-request usage. Older data is folded into daily aggregates.
    /// 0 disables folding.
    pub retention_days: u32,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 90,
        }
    }
}

/// Settings for self-improvement draft generation (Phase A: candidates and drafts only. Disabled by default).
///
/// When `enabled = false`, everything stops, including candidate collection and draft generation.
/// Phase A produces only local drafts and never creates or publishes GitHub issues automatically.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SelfImprovementConfig {
    /// Enables self-improvement draft generation. Default false (disabled).
    pub enabled: bool,
    /// Draft output directory. When None, the runtime resolves it to the default location (under the storage dir).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_dir: Option<String>,
    /// Maximum number of candidates kept per project. 1..=10_000, default 200.
    pub max_candidates: u32,
    /// Maximum evidence size per candidate in bytes. 256..=65_536, default 2048.
    pub evidence_max_bytes: u32,
    /// Maximum number of new candidates created per day (UTC day boundary). 1..=1_000, default 20.
    pub daily_limit: u32,
    /// Cooldown in seconds before the same dedup_key can be recreated. 60..=31_536_000, default 86_400.
    pub duplicate_cooldown_secs: u64,
    /// Collect candidates from Diagnostic events. Default true (does nothing if enabled=false).
    pub collect_diagnostics: bool,
    /// Collect candidates from approved lessons. Default true (does nothing if enabled=false).
    pub collect_lessons: bool,
    /// After setting `enabled = true`, `collect_lessons = true` and `auto_on_boundaries = true` in `[self_improvement]`
    /// and **restarting the core**, learning starts on lane close or after 10 minutes of continuous idle
    /// when a learning route exists (disabled by default, no automatic issue submission). The daily learning quota is shared with Goal/Done.
    pub auto_on_boundaries: bool,
}

impl Default for SelfImprovementConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            draft_dir: None,
            max_candidates: 200,
            evidence_max_bytes: 2048,
            daily_limit: 20,
            duplicate_cooldown_secs: 86_400,
            collect_diagnostics: true,
            collect_lessons: true,
            auto_on_boundaries: false,
        }
    }
}

impl SelfImprovementConfig {
    /// 無効時も含め、候補保持・収集上限が許容範囲内であることを検証する。
    ///
    /// # Errors
    /// 範囲外の値は完全な設定パス付きの [`ConfigError::InvalidField`] として返す。
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (field, value, minimum, maximum) in [
            ("max_candidates", u64::from(self.max_candidates), 1, 10_000),
            (
                "evidence_max_bytes",
                u64::from(self.evidence_max_bytes),
                256,
                65_536,
            ),
            ("daily_limit", u64::from(self.daily_limit), 1, 1_000),
            (
                "duplicate_cooldown_secs",
                self.duplicate_cooldown_secs,
                60,
                31_536_000,
            ),
        ] {
            if !(minimum..=maximum).contains(&value) {
                return Err(ConfigError::InvalidField {
                    path: format!("self_improvement.{field}"),
                    message: format!("must be in {minimum}..={maximum} (inclusive)"),
                });
            }
        }
        Ok(())
    }
}
