//! web_search の provider API key main process 隔離テスト (AC4)。
//!
//! 環境変数を変更するため、テストごとに独立プロセスで走る専用 integration test
//! binary とする。このバイナリ内のテストは 1 件のみであり、単一 test fn 内で
//! main process 側の消費・Direct 経路・bwrap 経路の 3 点を検証する。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use sandbox::{CommandSpec, DirectSandbox, Sandbox};
use serde_json::json;
use tools::{SearchError, SearchOptions, SearchProvider, SearchResults, Tool, WebSearch};

/// 呼び出し回数を数える stub provider。
struct StubSearchProvider {
    name: &'static str,
    result: Result<SearchResults, SearchError>,
    calls: AtomicU32,
}

impl StubSearchProvider {
    fn new(name: &'static str, result: Result<SearchResults, SearchError>) -> Self {
        Self {
            name,
            result,
            calls: AtomicU32::new(0),
        }
    }

    fn calls(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SearchProvider for StubSearchProvider {
    fn name(&self) -> &str {
        self.name
    }

    fn uses_credentials(&self) -> bool {
        self.name == "openai"
    }

    async fn search(
        &self,
        _query: &str,
        _options: &SearchOptions,
    ) -> Result<SearchResults, SearchError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

fn exa_ok() -> Result<SearchResults, SearchError> {
    Ok(SearchResults {
        content: "Title: Exa result\nURL: https://example.com/exa".to_owned(),
        result_count: 1,
        request_id: Some("req-exa-1".to_owned()),
        usage: None,
    })
}

// Given: EXA_API_KEY / TAVILY_API_KEY が設定された main process 環境 / When: web_search を実行し sandbox でコマンドを包む / Then: 実行器は key_present_unused を報告し、子コマンドの env には両キーが現れない (AC4)
#[tokio::test]
async fn provider_api_keys_stay_in_main_process_and_out_of_sandbox_child_env() {
    // SAFETY: この integration-test binary 内で環境変数を変更するのはこの単一の test fn のみであり、変更後に並行して環境変数を読む別スレッドは存在しない。
    unsafe {
        std::env::set_var("EXA_API_KEY", "k");
        std::env::set_var("TAVILY_API_KEY", "k");
    }

    // Given: OpenAI 資格情報なし / When: 自動選択 / Then: 現行 keyless を維持。
    // SAFETY: 単一 current-thread test の最初の await 前で、環境を読む別スレッドは開始していない。
    unsafe {
        std::env::remove_var("OPENAI_API_KEY");
        std::env::remove_var("OPENAI_OAUTH_TOKEN");
    }
    assert_eq!(
        WebSearch::from_env_default()
            .expect("zero config")
            .provider_names(),
        ("exa", "tavily")
    );
    // SAFETY: 上と同じ。構築は DNS resolver の実行や通信を開始しない。
    unsafe {
        std::env::set_var("OPENAI_OAUTH_TOKEN", "fixture-oauth-token-unique");
    }
    assert_eq!(
        WebSearch::from_env_default()
            .expect("oauth config")
            .provider_names(),
        ("openai", "exa")
    );
    // SAFETY: 上と同じ。これ以降は環境を変更せず、sandbox child env からの隔離を検証する。
    unsafe {
        std::env::set_var("OPENAI_API_KEY", "fixture-api-key-unique");
    }
    assert_eq!(
        WebSearch::from_env_default()
            .expect("keyed config")
            .provider_names(),
        ("openai", "exa")
    );
    assert_eq!(
        WebSearch::keyless_default()
            .expect("explicit keyless")
            .provider_names(),
        ("exa", "tavily")
    );

    // Assert A: main process 側の消費。実環境 lookup で key の存在を検出し、
    // 現行 transport では未使用であることを credential_status で報告する。
    let primary_stub = Arc::new(StubSearchProvider::new("exa", exa_ok()));
    let fallback_stub = Arc::new(StubSearchProvider::new(
        "tavily",
        Err(SearchError::HttpStatus(429)),
    ));
    let primary: Arc<dyn SearchProvider> = primary_stub.clone();
    let fallback: Arc<dyn SearchProvider> = fallback_stub.clone();
    let tool = WebSearch::for_providers(primary, fallback);

    let result = Tool::execute(&tool, json!({ "query": "evorch" }))
        .await
        .expect("検索は成功するはずです");

    assert!(!result.is_error);
    let detail = result.detail.expect("成功時は metadata が付く");
    assert_eq!(
        detail["credential_status"], "key_present_unused",
        "key 存在下の credential_status が不正: {detail}"
    );
    assert_eq!(primary_stub.calls(), 1);
    assert_eq!(fallback_stub.calls(), 0);
    assert!(
        !detail.to_string().contains("\"k\""),
        "metadata に key 値が漏れていない: {detail}"
    );

    // Given: keyed primary / When: 同じ実環境下で検索 / Then: keyed と報告し token を出さない。
    let keyed = Arc::new(StubSearchProvider::new("openai", exa_ok()));
    let keyed_fallback = Arc::new(StubSearchProvider::new("exa", exa_ok()));
    let keyed_tool = WebSearch::for_providers(keyed.clone(), keyed_fallback.clone());
    let keyed_result = Tool::execute(&keyed_tool, json!({"query": "evorch"}))
        .await
        .expect("keyed result");
    assert!(!keyed_result.is_error);
    let keyed_detail = keyed_result.detail.expect("keyed metadata");
    assert_eq!(keyed_detail["credential_status"], "keyed");
    assert_eq!(keyed_detail["provider"], "openai");
    for token in ["fixture-api-key-unique", "fixture-oauth-token-unique"] {
        assert!(!keyed_detail.to_string().contains(token));
        assert!(!detail.to_string().contains(token));
    }
    assert_eq!(keyed.calls(), 1);
    assert_eq!(keyed_fallback.calls(), 0);

    // Assert B: sandbox child env への非露出。merge_environment の許可リスト
    // (PATH / TERM / LANG / LC_ALL) は DirectSandbox::wrap と BwrapSandbox::wrap
    // で共有されるため、Direct 経路の証明で許可リストの首根っこを検証する。
    let wrapped = DirectSandbox::new_unchecked()
        .wrap(CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: None,
            extra_env: Vec::new(),
        })
        .expect("コマンドを包めるはずです");

    assert!(
        !wrapped.env.iter().any(|(key, _)| [
            "EXA_API_KEY",
            "TAVILY_API_KEY",
            "OPENAI_API_KEY",
            "OPENAI_OAUTH_TOKEN"
        ]
        .contains(&key.as_str())),
        "子コマンド env に provider API key が含まれる: {:?}",
        wrapped.env
    );
    assert_eq!(
        std::env::var("EXA_API_KEY").as_deref(),
        Ok("k"),
        "main process 側には key が存在する"
    );
    assert_eq!(std::env::var("TAVILY_API_KEY").as_deref(), Ok("k"));

    #[cfg(unix)]
    check_bwrap_environment(&wrapped);
}

#[cfg(unix)]
fn check_bwrap_environment(wrapped: &sandbox::WrappedCommand) {
    use sandbox::{BwrapSandbox, SandboxConfig};
    use std::path::Path;

    // Assert C: bwrap 固有経路への非露出。BwrapSandbox::wrap は merge_environment の
    // 後に HOME の retain / push という bwrap 固有の操作を行うため、Direct 経路だけ
    // の検証では bwrap 経路への回帰を検出できない。/bin/true は環境が存在しないことが
    // ある (NixOS) ため、PATH 解決される `true` を機能確認用 program にする。引数を
    // 無視して成功するため、bwrap 未導入環境でも detect が通り argv/env の構築経路を
    // 検証できる。
    let bwrap = BwrapSandbox::detect_with_program(
        Path::new("true"),
        SandboxConfig::new(std::env::temp_dir()),
    )
    .expect("機能確認用 program で bwrap sandbox を構築できるはずです");
    let bwrap_wrapped = bwrap
        .wrap(CommandSpec {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: None,
            extra_env: Vec::new(),
        })
        .expect("コマンドを包めるはずです");

    assert!(
        !bwrap_wrapped.env.iter().any(|(key, _)| [
            "EXA_API_KEY",
            "TAVILY_API_KEY",
            "OPENAI_API_KEY",
            "OPENAI_OAUTH_TOKEN"
        ]
        .contains(&key.as_str())),
        "bwrap 経路の子コマンド env に provider API key が含まれる: {:?}",
        bwrap_wrapped.env
    );
    assert_eq!(
        bwrap_wrapped
            .env
            .iter()
            .find(|(key, _)| key == "HOME")
            .map(|(_, value)| value.as_str()),
        Some("/tmp/home"),
        "HOME の隔離固定が観測できない = bwrap 経路を駆動できていない"
    );
    // 許可リスト (PATH / TERM / LANG / LC_ALL) の扱いが Direct 経路と bwrap 経路で一致する。
    for key in ["PATH", "TERM", "LANG", "LC_ALL"] {
        let direct = wrapped
            .env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str());
        let bwrap_env = bwrap_wrapped
            .env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str());
        assert_eq!(
            direct,
            if key == "PATH" {
                bwrap_env.and_then(|value| value.strip_suffix(":/tmp/home/.cargo/bin"))
            } else {
                bwrap_env
            },
            "許可リスト {key} の扱いが Direct と bwrap で不一致"
        );
    }
}
