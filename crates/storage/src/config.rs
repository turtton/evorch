//! ストレージ層の容量制限と実行時設定を定義します。

use std::path::PathBuf;
use std::time::Duration;

use crate::thread_index::{DEFAULT_THREAD_INDEX_MAX_BYTES, ThreadIndexSettings};

/// provider 観測イベントを保持する既定の日数です。
pub const PROVIDER_EVENT_RETENTION_DAYS: u32 = 90;

/// 超過を検査するストレージ容量上限の種別です。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// 単一イベントの最大バイト数です。
    EventSize,
    /// 単一セッションの最大累積バイト数です。
    SessionSize,
    /// WAL ファイルの最大バイト数です。
    WalSize,
    /// データベースファイルの最大バイト数です。
    DbSize,
}

/// ストレージに適用する容量上限です。
#[derive(Debug, Clone, PartialEq)]
pub struct HardLimits {
    /// 単一イベントの最大バイト数です。
    pub max_event_bytes: u64,
    /// 単一セッションの最大累積バイト数です。
    pub max_session_bytes: u64,
    /// 一日あたりのイベント最大累積バイト数です。
    pub max_daily_event_bytes: u64,
    /// WAL ファイルの最大バイト数です。
    pub max_wal_bytes: u64,
    /// データベースファイルの最大バイト数です。
    pub max_db_bytes: u64,
    /// 警告を開始する上限に対する比率です。
    pub soft_warn_ratio: f64,
}

impl Default for HardLimits {
    fn default() -> Self {
        Self {
            max_event_bytes: 262_144,
            max_session_bytes: 67_108_864,
            max_daily_event_bytes: 268_435_456,
            max_wal_bytes: 67_108_864,
            max_db_bytes: 10 * 1024 * 1024 * 1024,
            soft_warn_ratio: 0.8,
        }
    }
}

/// ストレージ層の実行時設定です。
#[derive(Debug, Clone, PartialEq)]
pub struct StorageConfig {
    /// SQLite データベースファイルのパスです。
    pub db_path: PathBuf,
    /// 適用する容量上限です。
    pub hard_limits: HardLimits,
    /// 書き込みチャネルのバッファ容量です。
    pub channel_capacity: usize,
    /// 保留中の書き込みをフラッシュする間隔です。
    pub flush_interval: Duration,
    /// 一度のフラッシュで処理する最大保留件数です。
    pub flush_max_pending: usize,
    /// WAL チェックポイントを実行する間隔です。
    pub checkpoint_interval: Duration,
    /// freelist page 数がこの値以上の tick で `PRAGMA incremental_vacuum` を実行する閾値です。
    pub vacuum_freelist_threshold_pages: u64,
    /// 1 maintenance tick あたりに `PRAGMA incremental_vacuum(N)` へ渡す page budget です。
    /// 0 を指定すると freelist 回収を無効化します。
    pub vacuum_page_budget_per_tick: u64,
    /// SQLite 管理 temp 副産物（rollback journal `<db>-journal`）の合計バイト数が
    /// この値以上で警告を出す閾値です。警告は閾値の超過/復帰の遷移時にのみ 1 回出ます。
    pub temp_warn_bytes: u64,
    /// usage ledger のリクエスト単位の行を保持する日数です。過ぎた行は日次集計へ
    /// 畳み込みます。0 は畳み込みを無効化します。
    pub usage_retention_days: u32,
    /// thread 開始状態を保持する日数です。0 は削除を無効化します。
    pub thread_start_retention_days: u32,
    /// provider 観測イベント（`RequestCompleted` / `FirstTokenObserved` /
    /// `CacheReuseObserved`）を保持する日数です。過ぎた行は削除します。
    /// usage ledger が有効なとき、通常の `RequestCompleted` と `FirstTokenObserved` は新規に
    /// 保存されないため、対象は旧版の行と ledger が代替できない行です。通常の cache 比較の
    /// `CacheReuseObserved` も新規には保存されず、異常・境界・比較不能の観測だけが残ります。
    /// `RequestStarted` は履歴復元が参照するため削除しません。
    /// 0 はこの削除だけを無効化します。
    pub provider_event_retention_days: u32,
    /// 会話全文索引の起動時設定です（ADR 0041 Phase B）。利用者設定
    /// `[storage.thread_index]`（`config::ThreadIndexConfig`、検証済み）から写します。
    /// `Storage::open` 時点の値が初期世代になり、実行中の変更は writer の
    /// `IndexCapacity::apply_index_settings` で writer コマンド順に反映します。
    pub thread_index: ThreadIndexSettings,
    /// Compact only terminal tasks with exactly equivalent projection and GUI replay.
    pub retain_terminal_task_progress: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from("evorch.db"),
            hard_limits: HardLimits::default(),
            channel_capacity: 1_024,
            flush_interval: Duration::from_secs(5),
            flush_max_pending: 64,
            checkpoint_interval: Duration::from_secs(60),
            vacuum_freelist_threshold_pages: 1_024,
            vacuum_page_budget_per_tick: 256,
            temp_warn_bytes: 268_435_456,
            usage_retention_days: crate::usage::USAGE_RETENTION_DAYS,
            thread_start_retention_days: crate::thread_start::THREAD_START_RETENTION_DAYS,
            provider_event_retention_days: PROVIDER_EVENT_RETENTION_DAYS,
            thread_index: ThreadIndexSettings {
                enabled: true,
                max_bytes: DEFAULT_THREAD_INDEX_MAX_BYTES,
            },
            retain_terminal_task_progress: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn hard_limits_default_uses_documented_limits() {
        // Given: 既定の容量制限
        // When: 既定値を生成する
        let limits = HardLimits::default();

        // Then: すべての上限値が仕様どおりである
        assert_eq!(limits.max_event_bytes, 262_144);
        assert_eq!(limits.max_session_bytes, 67_108_864);
        assert_eq!(limits.max_daily_event_bytes, 268_435_456);
        assert_eq!(limits.max_wal_bytes, 67_108_864);
        assert_eq!(limits.max_db_bytes, 10 * 1024 * 1024 * 1024);
        assert_eq!(limits.soft_warn_ratio, 0.8);
    }

    #[test]
    fn storage_config_default_uses_documented_values() {
        // Given: 既定のストレージ設定
        // When: 既定値を生成する
        let config = StorageConfig::default();

        // Then: パス、キュー、および各間隔が仕様どおりである
        assert_eq!(config.db_path, PathBuf::from("evorch.db"));
        assert_eq!(config.hard_limits, HardLimits::default());
        assert_eq!(config.channel_capacity, 1_024);
        assert_eq!(config.flush_interval, Duration::from_secs(5));
        assert_eq!(config.flush_max_pending, 64);
        assert_eq!(config.checkpoint_interval, Duration::from_secs(60));
        assert_eq!(config.vacuum_freelist_threshold_pages, 1_024);
        assert_eq!(config.vacuum_page_budget_per_tick, 256);
        assert_eq!(config.temp_warn_bytes, 268_435_456);
        assert_eq!(config.usage_retention_days, 90);
        assert_eq!(config.thread_start_retention_days, 14);
        assert_eq!(config.provider_event_retention_days, 90);
        assert_eq!(
            config.thread_index,
            ThreadIndexSettings {
                enabled: true,
                max_bytes: 512 * 1024 * 1024,
            }
        );
    }
}
