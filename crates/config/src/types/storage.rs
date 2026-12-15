//! `[storage]` セクション（会話全文索引 `[storage.thread_index]`）の設定型を定義します。
//!
//! ADR 0041 Phase B（決定 B-2）。ここは利用者向けの strict な設定値・既定値・検証だけを
//! 持ちます。storage 側の `storage::ThreadIndexSettings` への写像と writer への取り込みは
//! 配線段階（順序 7）で行います。config crate は storage crate に依存しないため、
//! 既定値は `storage::DEFAULT_THREAD_INDEX_MAX_BYTES` と同じ値をここでも定義します。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// 会話全文索引の論理予算の既定値（512 MiB、ADR 0041 決定 B-2）。
pub const DEFAULT_THREAD_INDEX_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// 会話全文索引の論理予算の下限（1 MiB）。これ未満では 1 run も保持できないため拒否する。
pub const MIN_THREAD_INDEX_MAX_BYTES: u64 = 1024 * 1024;
/// 会話全文索引の論理予算の上限（10 GiB）。storage の DB 全体の既定上限
/// （`hard_limits.max_db_bytes`）と同じで、これを超える索引予算は意味を持たない。
pub const MAX_THREAD_INDEX_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// アーカイブ済みスレッドを削除するまでの日数の既定値。
pub const DEFAULT_ARCHIVED_DELETE_AFTER_DAYS: u32 = 7;
/// アーカイブしてから一時ファイル（scratch・添付）を削除するまでの日数の既定値。
pub const DEFAULT_ARCHIVED_TEMP_FILE_DELETE_AFTER_DAYS: u32 = 1;

/// Days after an explicit lane close before the lane thread is archived, by default.
pub const DEFAULT_CLOSED_LANE_ARCHIVE_AFTER_DAYS: u32 = 1;

/// User settings for the storage layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// Settings for the full-text conversation index (the index of `thread_grep`).
    pub thread_index: ThreadIndexConfig,
    /// Retention-based deletion of archived threads (`[storage.thread_retention]`).
    pub thread_retention: ThreadRetentionConfig,
}

/// Settings for retention-based deletion of archived threads.
///
/// Deletion is committed only in the exclusive startup phase. A startup while other evorch processes
/// are running does not commit it and waits for the next solo startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ThreadRetentionConfig {
    /// Number of days after the last activity before auto-archiving. Default 7; 0 disables new processing.
    pub auto_archive_after_days: u32,
    /// Days after an explicit lane close before the lane thread and its sidebar descendants are archived.
    /// Default 1; 0 disables archiving by a close (the close still pauses the lane's PR monitoring and holds its reminders).
    pub closed_lane_archive_after_days: u32,
    /// Number of days after the last activity before the long display body of a Tool is removed. Default 7; 0 disables only body removal.
    pub tool_body_delete_after_days: u32,
    /// Number of days after archiving before deletion. Default 7; 0 disables committing new deletions.
    /// Old archives without a timestamp are eligible immediately regardless of the number of days
    /// (pinned threads, evaluation samples and running families are excluded).
    pub archived_delete_after_days: u32,
    /// Number of days (1 day = 24 hours) after archiving before the thread's temporary files (scratch directory and
    /// attachments) are deleted. Default 1. 0 means no grace period: they are deleted at the first
    /// opportunity after archiving (unlike the other keys, 0 does not disable deletion). It does not affect archiving itself,
    /// retention-based deletion of threads, or explicit deletion.
    pub archived_temp_file_delete_after_days: u32,
}

impl Default for ThreadRetentionConfig {
    fn default() -> Self {
        Self {
            auto_archive_after_days: 7,
            closed_lane_archive_after_days: DEFAULT_CLOSED_LANE_ARCHIVE_AFTER_DAYS,
            tool_body_delete_after_days: 7,
            archived_delete_after_days: DEFAULT_ARCHIVED_DELETE_AFTER_DAYS,
            archived_temp_file_delete_after_days: DEFAULT_ARCHIVED_TEMP_FILE_DELETE_AFTER_DAYS,
        }
    }
}

impl StorageConfig {
    /// 無効時も含め、ストレージ設定が許容範囲内であることを検証する。
    ///
    /// # Errors
    /// 範囲外の値は完全な設定パス付きの [`ConfigError::InvalidField`] として返す。
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.thread_index.validate()
    }
}

/// Settings for the full-text conversation index (ADR 0041 Phase B).
///
/// `max_bytes` is a budget on logical accounting, including index body, attributes and row overhead,
/// not on the physical file size. When exceeded, indexes are dropped starting from the oldest run (by ascending creation time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ThreadIndexConfig {
    /// Create and update the full-text conversation index. Default true. The canonical data (conversations, notes) is saved even if false.
    pub enabled: bool,
    /// Logical budget of the index in bytes. 1 MiB..=10 GiB, default 512 MiB.
    pub max_bytes: u64,
}

impl Default for ThreadIndexConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: DEFAULT_THREAD_INDEX_MAX_BYTES,
        }
    }
}

impl ThreadIndexConfig {
    /// 無効時も含め、`max_bytes` が許容範囲内であることを検証する。
    ///
    /// # Errors
    /// 範囲外の値は `storage.thread_index.max_bytes` の [`ConfigError::InvalidField`] として返す。
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(MIN_THREAD_INDEX_MAX_BYTES..=MAX_THREAD_INDEX_MAX_BYTES).contains(&self.max_bytes) {
            return Err(ConfigError::InvalidField {
                path: "storage.thread_index.max_bytes".to_owned(),
                message: format!(
                    "must be in {MIN_THREAD_INDEX_MAX_BYTES}..={MAX_THREAD_INDEX_MAX_BYTES} bytes (inclusive); use enabled = false to disable the index"
                ),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: storage セクションのない設定 / When: 既定値を得る
    // Then: 索引は有効で、予算は 512 MiB になる
    #[test]
    fn defaults_enable_the_index_with_a_512_mib_budget() {
        let config = StorageConfig::default();

        assert!(config.thread_index.enabled);
        assert_eq!(config.thread_index.max_bytes, 536_870_912);
        config.validate().expect("既定値は有効");
    }

    // Given: closed_lane_archive_after_days を指定しない / When: パースする
    // Then: 既定は 1 日で、0 は単独で停止を表し、他のキーに影響しない
    #[test]
    fn closed_lane_archive_defaults_to_one_day_and_zero_disables_it() {
        assert_eq!(
            StorageConfig::default()
                .thread_retention
                .closed_lane_archive_after_days,
            1
        );
        let disabled: StorageConfig =
            toml::from_str("[thread_retention]\nclosed_lane_archive_after_days = 0\n").unwrap();
        assert_eq!(disabled.thread_retention.closed_lane_archive_after_days, 0);
        assert_eq!(disabled.thread_retention.auto_archive_after_days, 7);
    }

    // Given: 一部のキーだけを指定した TOML / When: パースする
    // Then: 省略したキーは既定値で補完される
    #[test]
    fn thread_retention_defaults_to_seven_days_and_zero_disables_independently() {
        assert_eq!(
            StorageConfig::default()
                .thread_retention
                .archived_delete_after_days,
            7
        );
        assert_eq!(
            StorageConfig::default()
                .thread_retention
                .auto_archive_after_days,
            7
        );
        let disabled: StorageConfig = toml::from_str(
            "[thread_retention]\nauto_archive_after_days=0\narchived_delete_after_days=30\n",
        )
        .unwrap();
        assert_eq!(disabled.thread_retention.auto_archive_after_days, 0);
        assert_eq!(disabled.thread_retention.archived_delete_after_days, 30);
        let config: StorageConfig =
            toml::from_str("[thread_retention]\narchived_delete_after_days = 0\n").expect("TOML");
        assert_eq!(config.thread_retention.archived_delete_after_days, 0);
        assert!(config.thread_index.enabled, "other sections keep defaults");
        config.validate().expect("0 is valid");
        assert!(
            toml::from_str::<StorageConfig>("[thread_retention]\ndays = 3\n").is_err(),
            "unknown keys are rejected"
        );
    }

    // Given: 一部のキーだけを指定した TOML / When: パースする
    // Then: 省略したキーは既定値で補完される
    #[test]
    fn omitted_keys_fall_back_to_defaults() {
        let config: StorageConfig =
            toml::from_str("[thread_index]\nenabled = false\n").expect("TOML");

        assert!(!config.thread_index.enabled);
        assert_eq!(
            config.thread_index.max_bytes,
            DEFAULT_THREAD_INDEX_MAX_BYTES
        );
    }

    // Given: 下限・上限ちょうどと、その外側の max_bytes / When: 検証する
    // Then: 境界は受け入れ、外側は完全な path 付きで拒否する
    #[test]
    fn max_bytes_bounds_are_inclusive() {
        for accepted in [MIN_THREAD_INDEX_MAX_BYTES, MAX_THREAD_INDEX_MAX_BYTES] {
            let config = ThreadIndexConfig {
                enabled: true,
                max_bytes: accepted,
            };
            config.validate().expect("境界値は有効");
        }
        for rejected in [
            0,
            MIN_THREAD_INDEX_MAX_BYTES - 1,
            MAX_THREAD_INDEX_MAX_BYTES + 1,
            u64::MAX,
        ] {
            let error = ThreadIndexConfig {
                enabled: true,
                max_bytes: rejected,
            }
            .validate()
            .expect_err("範囲外は拒否");
            assert!(error.to_string().contains("storage.thread_index.max_bytes"));
        }
    }

    // Given: 索引を無効にしたうえで範囲外の max_bytes / When: 検証する
    // Then: 無効時も範囲外は拒否される（0 で無効化する書き方を許さない）
    #[test]
    fn disabled_index_still_rejects_out_of_range_budget() {
        let error = ThreadIndexConfig {
            enabled: false,
            max_bytes: 0,
        }
        .validate()
        .expect_err("無効時も範囲外は拒否");

        assert!(error.to_string().contains("enabled = false"));
    }

    // Given: 負の値・文字列・未知キー / When: パースする
    // Then: serde が拒否する
    #[test]
    fn malformed_values_are_rejected_by_serde() {
        for text in [
            "[thread_index]\nmax_bytes = -1\n",
            "[thread_index]\nmax_bytes = \"512MiB\"\n",
            "[thread_index]\nenabled = \"yes\"\n",
            "[thread_index]\nmax_byte = 1048576\n",
            "unknown = true\n",
        ] {
            assert!(
                toml::from_str::<StorageConfig>(text).is_err(),
                "{text:?} は拒否される"
            );
        }
    }
}

#[cfg(test)]
mod archived_temp_file_tests {
    use super::*;

    // Given: 省略・0・複数日・上限の archived_temp_file_delete_after_days / When: パースする
    // Then: 既定は 1 日で、指定した値は他の retention キーを変えずにそのまま保たれる
    #[test]
    fn archived_temp_file_days_default_to_one_and_are_independent() {
        assert_eq!(
            StorageConfig::default()
                .thread_retention
                .archived_temp_file_delete_after_days,
            1
        );
        for days in [0, 1, 30, u32::MAX] {
            let c: StorageConfig = toml::from_str(&format!(
                "[thread_retention]\narchived_temp_file_delete_after_days={days}"
            ))
            .unwrap();
            assert_eq!(
                c.thread_retention.archived_temp_file_delete_after_days,
                days
            );
            assert_eq!(c.thread_retention.auto_archive_after_days, 7);
            assert_eq!(c.thread_retention.archived_delete_after_days, 7);
            assert_eq!(c.thread_retention.tool_body_delete_after_days, 7);
        }
        for value in ["-1", "4294967296", "\"1\"", "1.5"] {
            assert!(
                toml::from_str::<StorageConfig>(&format!(
                    "[thread_retention]\narchived_temp_file_delete_after_days={value}"
                ))
                .is_err(),
                "{value} is rejected"
            );
        }
        assert!(
            toml::from_str::<StorageConfig>(
                "[thread_retention]\narchived_temp_files_delete_after_days=1"
            )
            .is_err(),
            "a misspelled key is rejected"
        );
    }
}

#[cfg(test)]
mod tool_body_retention_tests {
    use super::*;
    #[test]
    fn tool_body_retention_days_default_disable_and_reject_invalid() {
        assert_eq!(
            ThreadRetentionConfig::default().tool_body_delete_after_days,
            7
        );
        for days in [0, 1, 30, u32::MAX] {
            let c: StorageConfig = toml::from_str(&format!(
                "[thread_retention]\ntool_body_delete_after_days={days}"
            ))
            .unwrap();
            assert_eq!(c.thread_retention.tool_body_delete_after_days, days);
            assert_eq!(c.thread_retention.auto_archive_after_days, 7);
            assert_eq!(c.thread_retention.archived_delete_after_days, 7);
        }
        for value in ["-1", "4294967296", "\"7\""] {
            assert!(
                toml::from_str::<StorageConfig>(&format!(
                    "[thread_retention]\ntool_body_delete_after_days={value}"
                ))
                .is_err()
            );
        }
    }
}
