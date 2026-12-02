//! `ModelCatalog::refresh` のリフレッシュオーケストレーションと
//! カタログ更新履歴記録の結合テストです。
//!
//! フェッチャーはネットワークに触れないインプロセスのモックで置き換え、
//! キャッシュと履歴には一時ディレクトリ上のファイルを使います。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use model::{
    Availability, CatalogCache, CatalogCapabilities, CatalogEntry, CatalogFetchCause,
    CatalogFetcher, CatalogParseCause, CatalogSource, ModelCatalog, ModelError, ProviderType,
    RefreshSource,
};
use storage::{Database, Storage, StorageConfig};

/// 呼び出しの有無を記録し、固定の結果またはエラーを返すフェッチャー。
struct MockFetcher {
    /// `fetch` が返す結果。
    result: Result<Vec<CatalogEntry>, ModelError>,
    /// `fetch` が呼ばれたかどうか。
    called: AtomicBool,
}

impl MockFetcher {
    /// 指定項目を返す成功フェッチャーを生成する。
    fn ok(entries: Vec<CatalogEntry>) -> Self {
        Self {
            result: Ok(entries),
            called: AtomicBool::new(false),
        }
    }

    /// 常に指定のエラーで失敗するフェッチャーを生成する。
    fn fail(error: ModelError) -> Self {
        Self {
            result: Err(error),
            called: AtomicBool::new(false),
        }
    }

    /// `fetch` が呼ばれたかどうかを返す。
    fn was_called(&self) -> bool {
        self.called.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CatalogFetcher for MockFetcher {
    async fn fetch(&self) -> Result<Vec<CatalogEntry>, ModelError> {
        self.called.store(true, Ordering::SeqCst);
        self.result.clone()
    }
}

/// テスト用のカタログ項目。
fn test_entry(model_id: &str) -> CatalogEntry {
    CatalogEntry {
        model_id: model_id.to_string(),
        provider: ProviderType::OpenAi,
        context_window: 64_000,
        max_output_tokens: 8_000,
        capabilities: CatalogCapabilities {
            tool_calling: true,
            reasoning: false,
            prompt_cache: false,
        },
        price: None,
        availability: Availability::Available,
        source: CatalogSource::ModelsDev,
        attributes_confirmed: true,
    }
}

/// HTTP ステータス起因の取得失敗 (自由文を含まない)。
fn http_status_error() -> ModelError {
    ModelError::Fetch(CatalogFetchCause::HttpStatus(
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
    ))
}

/// モデル ID を `Display` に、応答本文の一部を source に含む解析失敗。
///
/// 履歴へ自由文が保存されないことの検証に使う。
fn leaky_parse_error() -> ModelError {
    let body_error = serde_json::from_str::<u8>("\"secret-body-text\"")
        .expect_err("文字列は u8 として解析できない");
    assert!(
        body_error.to_string().contains("secret-body-text"),
        "事前条件: serde のエラー文は本文を含む"
    );
    ModelError::Parse(CatalogParseCause::model_json("secret-model-id", body_error))
}

fn storage_config(dir: &tempfile::TempDir) -> StorageConfig {
    StorageConfig {
        db_path: dir.path().join("catalog-history.db"),
        ..StorageConfig::default()
    }
}

// Given: 空のキャッシュと成功するフェッチャー、空のカタログ
// When: refresh を実行する
// Then: 取得項目がマージされキャッシュされ、履歴に source="models-dev" の
//       記録が 1 件残る
#[tokio::test]
async fn refresh_success_merges_and_records_history() {
    let dir = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let cache = CatalogCache::new(dir.path(), Duration::from_secs(3_600));
    let config = storage_config(&dir);
    let storage = Storage::open(config.clone()).expect("storage を開ける");
    let mut catalog = ModelCatalog::new();
    let fetcher = MockFetcher::ok(vec![test_entry("gemma-3-27b"), test_entry("gpt-4o")]);

    let outcome = catalog
        .refresh(&fetcher, &cache, &storage.handle())
        .await
        .expect("refresh は成功する");

    assert_eq!(
        outcome.source,
        RefreshSource::ModelsDev,
        "供給源は models-dev"
    );
    assert_eq!(outcome.merged_count, 2, "外部データの項目数");
    let entry = catalog
        .get("gemma-3-27b")
        .expect("取得した新規モデルがマージされる");
    assert_eq!(
        entry.source,
        CatalogSource::ModelsDev,
        "マージ後の供給源は ModelsDev"
    );
    assert_eq!(
        cache.load(),
        Some(vec![test_entry("gemma-3-27b"), test_entry("gpt-4o")]),
        "取得したモデルの全フィールドがキャッシュに保存される"
    );

    storage.close();
    let records = Database::open(&config)
        .expect("DB を再度開ける")
        .catalog_updates()
        .expect("履歴を一覧できる");
    assert_eq!(records.len(), 1, "履歴は 1 件");
    assert_eq!(records[0].source, "models-dev");
    assert_eq!(records[0].model_count, 2, "マージ後の項目数が記録される");
}

// Given: キャッシュが存在せず、常に失敗するフェッチャー
// When: refresh を実行する
// Then: カタログは空のままで、履歴 source="unavailable" の詳細が
//       フォールバックの説明と取得エラーの固定分類だけからなる
#[tokio::test]
async fn fetch_failure_without_cache_records_unavailable() {
    let dir = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let cache = CatalogCache::new(dir.path(), Duration::from_secs(3_600));
    let config = storage_config(&dir);
    let storage = Storage::open(config.clone()).expect("storage を開ける");
    let mut catalog = ModelCatalog::new();
    let before = catalog.entries().clone();
    let fetcher = MockFetcher::fail(http_status_error());

    let outcome = catalog
        .refresh(&fetcher, &cache, &storage.handle())
        .await
        .expect("refresh は成功する");

    assert_eq!(
        outcome.source,
        RefreshSource::Unavailable,
        "供給源は unavailable"
    );
    assert_eq!(outcome.merged_count, 0, "外部データなし");
    assert_eq!(catalog.entries(), &before, "カタログは変更されない");

    storage.close();
    let records = Database::open(&config)
        .expect("DB を再度開ける")
        .catalog_updates()
        .expect("履歴を一覧できる");
    assert_eq!(records.len(), 1, "履歴は 1 件");
    assert_eq!(records[0].source, "unavailable");
    assert_eq!(records[0].model_count, 0, "維持した項目数が記録される");
    assert_eq!(
        records[0].detail,
        "外部カタログの取得とキャッシュのいずれも利用できません: fetch_http_status",
        "詳細は固定の説明と固定分類のみ"
    );
}

// Given: TTL 内のエントリを事前保存したキャッシュと、失敗するフェッチャー
// When: refresh を実行する
// Then: fetch は呼ばれず、キャッシュ項目がマージされ、履歴 source="cache" と
//       なる
#[tokio::test]
async fn fresh_cache_skips_fetch() {
    let dir = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let cache = CatalogCache::new(dir.path(), Duration::from_secs(3_600));
    let config = storage_config(&dir);
    let storage = Storage::open(config.clone()).expect("storage を開ける");
    cache
        .store(&[test_entry("cached-model"), test_entry("gpt-4o")])
        .expect("キャッシュを事前保存できる");
    let mut catalog = ModelCatalog::new();
    let fetcher = MockFetcher::fail(http_status_error());

    let outcome = catalog
        .refresh(&fetcher, &cache, &storage.handle())
        .await
        .expect("refresh は成功する");

    assert!(
        !fetcher.was_called(),
        "TTL 内のキャッシュがあるため fetch は呼ばれない"
    );
    assert_eq!(outcome.source, RefreshSource::Cache, "供給源は cache");
    assert_eq!(outcome.merged_count, 2, "外部データの項目数");
    let entry = catalog
        .get("cached-model")
        .expect("キャッシュの項目がマージされる");
    assert_eq!(entry.source, CatalogSource::ModelsDev);

    storage.close();
    let records = Database::open(&config)
        .expect("DB を再度開ける")
        .catalog_updates()
        .expect("履歴を一覧できる");
    assert_eq!(records.len(), 1, "履歴は 1 件");
    assert_eq!(records[0].source, "cache");
    assert_eq!(records[0].model_count, 2, "マージ後の項目数が記録される");
}

// Given: TTL が 0 で常に期限切れのキャッシュと、モデル ID・応答本文の一部を
//        含む解析エラーで失敗するフェッチャー
// When: refresh を実行する
// Then: fetch の試行後に期限切れキャッシュがフォールバック採用され、
//       履歴 source="cache-stale" の詳細は固定の説明と固定分類のみで、
//       エラーの自由文 (本文・モデル ID) は保存されない
#[tokio::test]
async fn stale_cache_used_when_fetch_fails() {
    let dir = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let cache = CatalogCache::new(dir.path(), Duration::ZERO);
    let config = storage_config(&dir);
    let storage = Storage::open(config.clone()).expect("storage を開ける");
    cache
        .store(&[test_entry("stale-model")])
        .expect("キャッシュを事前保存できる");
    assert!(cache.load().is_none(), "事前条件: キャッシュは期限切れ");
    let mut catalog = ModelCatalog::new();
    let fetcher = MockFetcher::fail(leaky_parse_error());

    let outcome = catalog
        .refresh(&fetcher, &cache, &storage.handle())
        .await
        .expect("refresh は成功する");

    assert!(fetcher.was_called(), "期限切れのため fetch を試行する");
    assert_eq!(
        outcome.source,
        RefreshSource::CacheStale,
        "供給源は cache-stale"
    );
    assert_eq!(outcome.merged_count, 1, "外部データの項目数");
    assert!(
        catalog.get("stale-model").is_some(),
        "期限切れキャッシュの項目がマージされる"
    );

    storage.close();
    let records = Database::open(&config)
        .expect("DB を再度開ける")
        .catalog_updates()
        .expect("履歴を一覧できる");
    assert_eq!(records.len(), 1, "履歴は 1 件");
    assert_eq!(records[0].source, "cache-stale");
    assert_eq!(records[0].model_count, 1, "マージ後の項目数が記録される");
    assert_eq!(
        records[0].detail,
        "外部カタログの取得に失敗したため期限切れのキャッシュを利用しました: parse_model_json",
        "詳細は固定の説明と固定分類のみ"
    );
    assert!(
        !records[0].detail.contains("secret"),
        "エラーの自由文 (本文・モデル ID) は履歴に保存されない: {}",
        records[0].detail
    );
}
