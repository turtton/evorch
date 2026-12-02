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

/// ストレージ層の利用者設定。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// 会話全文索引（`thread_grep` の索引）の設定。
    pub thread_index: ThreadIndexConfig,
    /// アーカイブ済みスレッドの期限削除（`[storage.thread_retention]`）。
    pub thread_retention: ThreadRetentionConfig,
}

/// アーカイブ済みスレッドの期限削除の設定。
///
/// 削除の確定は起動時の排他フェーズだけで行われます。他の evorch プロセスが
/// 動いている起動では確定せず、次の単独起動まで待ちます。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ThreadRetentionConfig {
    /// 最終活動から自動アーカイブするまでの日数。既定7、0で新規処理を無効化する。
    pub auto_archive_after_days: u32,
    /// 最終活動から Tool の長い表示用本文を除去する日数。既定7、0で本文除去だけを無効化。
    pub tool_body_delete_after_days: u32,
    /// アーカイブしてから削除するまでの日数。既定 7、0 で新規の削除確定を無効化する。
    /// 時刻を持たない古いアーカイブは日数に関係なく直ちに対象になる
    /// （pin・評価サンプル・実行中の family は除外）。
    pub archived_delete_after_days: u32,
    /// アーカイブしてから、そのスレッドの一時ファイル（scratch ディレクトリと添付ファイル）を
    /// 削除するまでの日数（1 日 = 24 時間）。既定 1。0 は猶予なしで、アーカイブ後の最初の
    /// 機会に削除する（他のキーと違い、0 は削除の無効化ではない）。アーカイブ自体と
    /// スレッドの期限削除・明示的な削除には影響しない。
    pub archived_temp_file_delete_after_days: u32,
}

impl Default for ThreadRetentionConfig {
    fn default() -> Self {
        Self {
            auto_archive_after_days: 7,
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

/// 会話全文索引の設定（ADR 0041 Phase B）。
///
/// `max_bytes` は物理ファイルサイズではなく、索引本文・属性・行オーバーヘッドを含む
/// 論理会計に対する予算です。超過すると古い run（作成時刻の昇順）から索引を外します。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ThreadIndexConfig {
    /// 会話全文索引を作成・更新する。既定 true。false でも正本（会話・note）は保存される。
    pub enabled: bool,
    /// 索引の論理予算（バイト）。1 MiB..=10 GiB、既定 512 MiB。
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
