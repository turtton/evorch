//! [`ToolExecutor`] の統合テスト。
//!
//! ツール実行の窓口として、開始・完了イベントの発行、引数スキーマ検証、
//! 制御マーカのエスケープ（ADR 0008）を検証する。

#[path = "../support/mcp_registry.rs"]
mod mcp_registry;

#[cfg(unix)]
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use event_bus::{Event, EventBus, EventKind, EventReceiver, ToolEvent};
use sandbox::{ApprovalMode, ApprovalPolicy, DirectSandbox, PolicyDecision};
use tempfile::tempdir;
use tools::{
    ContentOrigin, Permissions, Read, Tool, ToolError, ToolExecutionContext, ToolExecutor,
    ToolResult, WebFetch, WebSearch, derive_content_origin,
};

/// テスト用フィクスチャ（バス・実行器・受信者）を生成する。
///
/// 受信者は `execute` より先に登録するため、実行中に発行された全イベントを
/// 順序どおり受け取れる。
fn setup_executor() -> (Arc<EventBus>, ToolExecutor, EventReceiver) {
    super::isolate_shell_state();
    let bus = Arc::new(EventBus::new(16));
    let receiver = bus.subscribe();
    let executor = ToolExecutor::with_standard_tools(Arc::clone(&bus), super::shell_sandbox());
    (bus, executor, receiver)
}

/// 指定 run_id のテスト用文脈を生成する。
fn test_ctx(run_id: &str) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: run_id.to_string(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn run_js_cannot_invoke_external_mcp() {
    use tools::tools::run_js::{ChildCall, ChildOutcome, RunJs, RunJsHost, WorkerLauncher};
    #[derive(Debug)]
    struct Host(std::sync::atomic::AtomicUsize);
    #[async_trait]
    impl RunJsHost for Host {
        // Deliberately advertise an external name: the fixed dispatcher must
        // reject it even if a host implementation mistakenly offers one.
        fn tool_names(&self) -> Vec<String> {
            vec!["mcp__fixture__read".into()]
        }
        fn settings(&self) -> config::RunJsConfig {
            config::RunJsConfig::default()
        }
        fn shares_wave(&self, _: &str) -> bool {
            true
        }
        async fn call(&self, _: ChildCall) -> ChildOutcome {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("external MCP must not reach the run_js host")
        }
    }
    let host = Arc::new(Host(std::sync::atomic::AtomicUsize::new(0)));
    #[cfg(windows)]
    let launcher = WorkerLauncher::injected(
        Arc::new(DirectSandbox::new_unchecked()),
        env!("CARGO_BIN_EXE_comment-checker-test-fixture").into(),
        vec!["--js-protocol-fixture".into()],
    );
    #[cfg(unix)]
    let launcher = WorkerLauncher::injected(
        Arc::new(DirectSandbox::new_unchecked()),
        "sh".into(),
        vec![
            "-c".into(),
            // The worker protocol, not a real JS engine, makes the forbidden call.
            r#"read -r run
printf '%s\n' '{"type":"tool_call","id":1,"name":"mcp__fixture__read","args":{}}'
read -r result
printf '%s\n' '{"type":"done","value":null}'
"#
            .into(),
        ],
    );
    let ctx = ToolExecutionContext {
        run_id: "run".into(),
        call_id: Some("parent".into()),
        run_js_host: Some(host.clone()),
        ..Default::default()
    };
    let result = RunJs::with_launcher(launcher)
        .execute_with_context(&ctx, serde_json::json!({"code":"return await tools.mcp__fixture__read({});", "timeout_ms": 60000}))
        .await
        .unwrap();
    assert_eq!(host.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(result.is_error);
    assert!(
        result
            .content
            .contains("the JS worker called a tool that run_js does not provide"),
        "{}",
        result.content
    );
}

/// イベントから [`ToolEvent`] を取り出す。
fn tool_event(event: &Event) -> &ToolEvent {
    let EventKind::Tool(tool_event) = &event.kind else {
        panic!("Tool イベントを期待しましたが {:?} でした", event.kind);
    };
    tool_event
}

/// 一時ディレクトリをカレントにして git サブコマンドを実行する（フィクスチャ用）。
///
/// 継承した `GIT_*` を取り除き、ユーザーの git 設定を読まないよう
/// `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM` を無効化する。
#[cfg(unix)]
fn run_git(dir: &Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    // Hooks export repository-local Git variables; fixtures must never use that repository.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    let output = command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} が失敗しました: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// コミットを含まない空の git リポジトリを作成する（フィクスチャ用）。
#[cfg(unix)]
fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    run_git(dir.path(), &["init"]);
    dir
}

// Given: parent_call_id を持つ文脈 / When: read の実行と、事前検証で失敗した呼び出しの報告 / Then: 両方の Started / Completed が親の call_id を stamp する
#[tokio::test]
async fn executor_stamps_parent_call_id_on_lifecycle_events() {
    let (_bus, executor, mut receiver) = setup_executor();
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let path = dir.path().join("sample.txt");
    std::fs::write(&path, "hello\n").expect("テストファイルの書き込みに失敗");
    let ctx = ToolExecutionContext {
        parent_call_id: Some("parent-1".into()),
        ..test_ctx("run-7")
    };

    executor
        .execute(
            &ctx,
            "read",
            "parent-1/0",
            serde_json::json!({ "path": path.display().to_string() }),
        )
        .await
        .expect("既存ファイルの読み取りは成功する");
    executor.report_invalid_call(
        &ctx,
        "read",
        "parent-1/1",
        serde_json::json!({}),
        &ToolError::InvalidArgs {
            detail: "path is required".into(),
        },
    );

    for expected_call in ["parent-1/0", "parent-1/0", "parent-1/1", "parent-1/1"] {
        let event = receiver.recv().await.expect("イベントを受信できる");
        let (call_id, parent) = match tool_event(&event) {
            ToolEvent::ToolStarted {
                call_id,
                parent_call_id,
                ..
            }
            | ToolEvent::ToolCompleted {
                call_id,
                parent_call_id,
                ..
            } => (call_id, parent_call_id),
            other => panic!("unexpected tool event: {other:?}"),
        };
        assert_eq!(call_id, expected_call);
        assert_eq!(parent.as_deref(), Some("parent-1"));
    }
}

// Given: 標準ツールを登録した実行器と一時ファイル / When: read を実行 / Then: ToolStarted → ToolCompleted(is_error=false) の順で両イベントのペイロードが受信できる
#[tokio::test]
async fn executor_emits_started_then_completed_with_payload() {
    let (_bus, executor, mut receiver) = setup_executor();
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let path = dir.path().join("sample.txt");
    std::fs::write(&path, "hello\n").expect("テストファイルの書き込みに失敗");

    let result = executor
        .execute(
            &test_ctx("run-7"),
            "read",
            "call-1",
            serde_json::json!({ "path": path.display().to_string() }),
        )
        .await
        .expect("既存ファイルの読み取りは成功する");

    assert!(!result.is_error);

    let first = receiver.recv().await.expect("1 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&first),
        &ToolEvent::ToolStarted {
            input: Some(serde_json::json!({ "path": path.display().to_string() })),
            tool_name: "read".to_string(),
            call_id: "call-1".to_string(),
            run_id: Some("run-7".to_string()),
            parent_call_id: None,
        }
    );
    let second = receiver.recv().await.expect("2 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&second),
        &ToolEvent::ToolCompleted {
            output: Some(result.content.clone()),
            tool_name: "read".to_string(),
            call_id: "call-1".to_string(),
            is_error: false,
            detail: result.detail.clone(),
            run_id: Some("run-7".to_string()),
            parent_call_id: None,
        }
    );
}

// Given: 標準ツールを登録した実行器 / When: 存在しないツール名で実行 / Then: UnknownTool が返り、事後のセンチネル送信が最初の受信イベントになる（事前発行なしの証明）
#[tokio::test]
async fn executor_unknown_tool_is_error_without_events() {
    let (bus, executor, mut receiver) = setup_executor();

    let error = executor
        .execute(
            &test_ctx("run-1"),
            "nonexistent",
            "call-x",
            serde_json::json!({}),
        )
        .await
        .expect_err("未登録ツールはエラーになる");

    assert_eq!(
        error,
        ToolError::UnknownTool {
            name: "nonexistent".to_string(),
        }
    );

    // センチネルを送信し、受信の先頭がそれであることで実行中の発行がなかったことを証明する。
    bus.emit(Event::new(ToolEvent::ToolStarted {
        input: None,
        tool_name: "sentinel".to_string(),
        call_id: "sentinel".to_string(),
        run_id: None,
        parent_call_id: None,
    }));

    let first = receiver.recv().await.expect("センチネルを受信できる");
    assert_eq!(
        tool_event(&first),
        &ToolEvent::ToolStarted {
            tool_name: "sentinel".to_string(),
            input: None,
            call_id: "sentinel".to_string(),
            run_id: None,
            parent_call_id: None,
        }
    );
}

// Given: 標準ツールを登録した実行器 / When: read を必須 path 欠落と未知プロパティ付きでそれぞれ実行 / Then: いずれも InvalidArgs で失敗し、ToolStarted と ToolCompleted(is_error=true) が受信できる
#[tokio::test]
async fn executor_invalid_args_emit_completed_error() {
    let (_bus, executor, mut receiver) = setup_executor();
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let path = dir.path().join("sample.txt");
    std::fs::write(&path, "hello\n").expect("テストファイルの書き込みに失敗");

    // 必須プロパティ path の欠落
    let error = executor
        .execute(
            &test_ctx("run-9"),
            "read",
            "call-missing",
            serde_json::json!({}),
        )
        .await
        .expect_err("path 欠落は InvalidArgs になる");
    let ToolError::InvalidArgs { ref detail } = error else {
        panic!("InvalidArgs を期待しましたが {error:?} でした");
    };
    assert!(!detail.is_empty(), "違反の詳細が空: {detail}");

    let started = receiver.recv().await.expect("1 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&started),
        &ToolEvent::ToolStarted {
            tool_name: "read".to_string(),
            call_id: "call-missing".to_string(),
            input: Some(serde_json::json!({})),
            run_id: Some("run-9".to_string()),
            parent_call_id: None,
        }
    );
    let completed = receiver.recv().await.expect("2 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&completed),
        &ToolEvent::ToolCompleted {
            tool_name: "read".to_string(),
            call_id: "call-missing".to_string(),
            output: Some(error.to_string()),
            is_error: true,
            detail: None,
            run_id: Some("run-9".to_string()),
            parent_call_id: None,
        }
    );

    // スキーマ未定義の未知プロパティ
    let error = executor
        .execute(
            &test_ctx("run-9"),
            "read",
            "call-extra",
            serde_json::json!({ "path": path.display().to_string(), "extra": 1 }),
        )
        .await
        .expect_err("未知プロパティは InvalidArgs になる");
    assert!(
        matches!(error, ToolError::InvalidArgs { .. }),
        "実際のエラー: {error:?}"
    );

    let started = receiver.recv().await.expect("3 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&started),
        &ToolEvent::ToolStarted {
            tool_name: "read".to_string(),
            call_id: "call-extra".to_string(),
            input: Some(serde_json::json!({ "path": path.display().to_string(), "extra": 1 })),
            run_id: Some("run-9".to_string()),
            parent_call_id: None,
        }
    );
    let completed = receiver.recv().await.expect("4 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&completed),
        &ToolEvent::ToolCompleted {
            tool_name: "read".to_string(),
            call_id: "call-extra".to_string(),
            output: Some(error.to_string()),
            is_error: true,
            detail: None,
            run_id: Some("run-9".to_string()),
            parent_call_id: None,
        }
    );
}

// Given: 標準ツールを登録した実行器 / When: 存在しないパスで read を実行 / Then: PathNotFound が伝播し、ToolStarted と ToolCompleted(is_error=true) が受信できる
#[tokio::test]
async fn executor_tool_error_emits_completed_error() {
    let (_bus, executor, mut receiver) = setup_executor();
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let missing = dir.path().join("missing.txt");

    let error = executor
        .execute(
            &test_ctx("run-11"),
            "read",
            "call-1",
            serde_json::json!({ "path": missing.display().to_string() }),
        )
        .await
        .expect_err("存在しないパスはエラーになる");

    assert_eq!(
        error,
        ToolError::PathNotFound {
            path: missing.display().to_string(),
        }
    );

    let started = receiver.recv().await.expect("1 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&started),
        &ToolEvent::ToolStarted {
            tool_name: "read".to_string(),
            call_id: "call-1".to_string(),
            run_id: Some("run-11".to_string()),
            input: Some(serde_json::json!({ "path": missing.display().to_string() })),
            parent_call_id: None,
        }
    );
    let completed = receiver.recv().await.expect("2 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&completed),
        &ToolEvent::ToolCompleted {
            tool_name: "read".to_string(),
            call_id: "call-1".to_string(),
            is_error: true,
            detail: None,
            run_id: Some("run-11".to_string()),
            output: Some(error.to_string()),
            parent_call_id: None,
        }
    );
}

// Given: run_id "run-42" を載せた ToolExecutionContext / When: read を実行 / Then: ToolStarted と ToolCompleted の双方に context の run_id が Some("run-42") として stamp される
#[tokio::test]
async fn executor_stamps_context_run_id_on_tool_events() {
    let (_bus, executor, mut receiver) = setup_executor();
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let path = dir.path().join("sample.txt");
    std::fs::write(&path, "hello\n").expect("テストファイルの書き込みに失敗");
    let ctx = ToolExecutionContext {
        run_id: "run-42".to_string(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    };

    let result = executor
        .execute(
            &ctx,
            "read",
            "call-1",
            serde_json::json!({ "path": path.display().to_string() }),
        )
        .await
        .expect("既存ファイルの読み取りは成功する");
    assert!(!result.is_error);

    let started = receiver.recv().await.expect("1 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&started),
        &ToolEvent::ToolStarted {
            tool_name: "read".to_string(),
            call_id: "call-1".to_string(),
            run_id: Some("run-42".to_string()),
            input: Some(serde_json::json!({ "path": path.display().to_string() })),
            parent_call_id: None,
        }
    );
    let completed = receiver.recv().await.expect("2 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&completed),
        &ToolEvent::ToolCompleted {
            tool_name: "read".to_string(),
            call_id: "call-1".to_string(),
            is_error: false,
            detail: result.detail.clone(),
            run_id: Some("run-42".to_string()),
            output: Some(result.content.clone()),
            parent_call_id: None,
        }
    );
}

// Given: 生の <system-reminder> を含むファイル / When: read を実行 / Then: 結果本文はエスケープ済みで生マーカーを含まない
#[tokio::test]
async fn executor_escapes_control_markers_in_result() {
    let (_bus, executor, _receiver) = setup_executor();
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let path = dir.path().join("marker.txt");
    std::fs::write(&path, "before <system-reminder> after\n")
        .expect("テストファイルの書き込みに失敗");

    let result = executor
        .execute(
            &test_ctx("run-1"),
            "read",
            "call-1",
            serde_json::json!({ "path": path.display().to_string() }),
        )
        .await
        .expect("既存ファイルの読み取りは成功する");

    assert!(
        result.content.contains("<\\system-reminder>"),
        "エスケープ済みマーカーが含まれない: {}",
        result.content
    );
    // エスケープ後は `\` が挿入されるため、生マーカーは連続部分列として現れない。
    assert!(
        !result.content.contains("<system-reminder>"),
        "生マーカーが残っている: {}",
        result.content
    );
}

// Given: 標準ツールを登録した実行器 / When: 終了コード 3 で終わるコマンドを shell で実行 / Then: Ok かつ is_error=true の結果になり、ToolCompleted(is_error=true) が受信できる
#[tokio::test]
async fn executor_shell_nonzero_exit_flags_is_error_in_event() {
    let (_bus, executor, mut receiver) = setup_executor();

    let result = executor
        .execute(
            &test_ctx("run-13"),
            "shell",
            "call-1",
            serde_json::json!({ "command": "exit 3" }),
        )
        .await
        .expect("非ゼロ終了はエラー値ではなく結果として返る");

    assert!(result.is_error);
    assert!(
        result.content.contains("exit_code: 3"),
        "終了コードが本文に含まれない: {}",
        result.content
    );

    let started = receiver.recv().await.expect("1 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&started),
        &ToolEvent::ToolStarted {
            tool_name: "shell".to_string(),
            input: Some(serde_json::json!({ "command": "exit 3" })),
            call_id: "call-1".to_string(),
            run_id: Some("run-13".to_string()),
            parent_call_id: None,
        }
    );
    let completed = receiver.recv().await.expect("2 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&completed),
        &ToolEvent::ToolCompleted {
            tool_name: "shell".to_string(),
            output: Some(result.content.clone()),
            call_id: "call-1".to_string(),
            is_error: true,
            detail: None,
            run_id: Some("run-13".to_string()),
            parent_call_id: None,
        }
    );
}

// Given: 標準ツールを登録した実行器と各ツール用のフィクスチャ / When: 5 ツールそれぞれを最小引数で実行 / Then: すべて正常終了する
#[tokio::test]
async fn executor_with_standard_tools_registers_six() {
    #[cfg(unix)]
    let (_bus, executor, _receiver) = setup_executor();
    #[cfg(windows)]
    let (repo, executor) = {
        super::isolate_shell_state();
        let repo = Arc::new(super::windows::Repository::new());
        let executor = ToolExecutor::with_standard_tools(Arc::new(EventBus::new(16)), repo.clone());
        (repo, executor)
    };

    // read / grep 用のファイルと edit 用の書き込み先
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let file = dir.path().join("sample.txt");
    std::fs::write(&file, "needle\n").expect("テストファイルの書き込みに失敗");
    let file_path = file.display().to_string();
    let edit_target = dir.path().join("edit_target.txt");
    let edit_target_path = edit_target.display().to_string();

    // git_diff 用の実リポジトリ（ステージ済み変更つき）
    #[cfg(unix)]
    let repo = init_repo();
    let repo_file = repo.path().join("sample.txt");
    std::fs::write(&repo_file, "original\n").expect("テストファイルの書き込みに失敗");
    #[cfg(unix)]
    run_git(repo.path(), &["add", "sample.txt"]);
    #[cfg(windows)]
    repo.stage();
    std::fs::write(&repo_file, "modified\n").expect("テストファイルの書き込みに失敗");

    let cases = [
        ("read", serde_json::json!({ "path": file_path.clone() })),
        (
            "grep",
            serde_json::json!({ "pattern": "needle", "path": file_path }),
        ),
        (
            "write",
            serde_json::json!({ "path": edit_target_path.clone(), "content": "hello" }),
        ),
        (
            "edit",
            serde_json::json!({"path": edit_target_path, "old_string": "hello", "new_string": "edited"}),
        ),
        (
            "shell",
            if cfg!(windows) {
                serde_json::json!({"command": "exit 0"})
            } else {
                serde_json::json!({ "command": "sh", "args": ["-c", "true"] })
            },
        ),
        (
            "git_diff",
            serde_json::json!({ "cwd": repo.path().to_string_lossy() }),
        ),
    ];

    for (name, args) in cases {
        let result = executor
            .execute(&test_ctx("run-1"), name, "call-1", args)
            .await
            .unwrap_or_else(|error| panic!("{name} の実行に失敗しました: {error}"));
        if name == "git_diff" {
            assert!(
                result.content.lines().any(|line| line == "-original"),
                "{}",
                result.content
            );
            assert!(
                result.content.lines().any(|line| line == "+modified"),
                "{}",
                result.content
            );
        }
        assert!(
            !result.is_error,
            "{name} が異常終了しました: {}",
            result.content
        );
    }
}

// Given: with_standard_tools に with_web_tools を連鎖させた実行器 / When: web_search と web_fetch を空引数でそれぞれ実行 / Then: いずれも InvalidArgs（登録済みで実スキーマが検証される証明）となり、ToolStarted + ToolCompleted(is_error=true) が受信できる。さらに read が引き続き成功する（標準ツールが保持される証明）
#[tokio::test]
async fn with_web_tools_registers_web_search_and_web_fetch_with_real_schemas() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    let executor = ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
    )
    .with_web_tools()
    .expect("NetworkGuard 初期化");

    for name in ["web_search", "web_fetch"] {
        let error = executor
            .execute(&test_ctx("run-20"), name, "call-web", serde_json::json!({}))
            .await
            .expect_err("空引数はスキーマ違反になる");
        let ToolError::InvalidArgs { ref detail } = error else {
            panic!("InvalidArgs を期待しましたが {error:?} でした");
        };
        assert!(!detail.is_empty(), "{name} の違反の詳細が空: {detail}");

        let started = receiver.recv().await.expect("1 件目のイベントを受信できる");
        assert_eq!(
            tool_event(&started),
            &ToolEvent::ToolStarted {
                input: Some(serde_json::json!({})),
                tool_name: name.to_string(),
                call_id: "call-web".to_string(),
                run_id: Some("run-20".to_string()),
                parent_call_id: None,
            }
        );
        let completed = receiver.recv().await.expect("2 件目のイベントを受信できる");
        assert_eq!(
            tool_event(&completed),
            &ToolEvent::ToolCompleted {
                output: Some(error.to_string()),
                tool_name: name.to_string(),
                call_id: "call-web".to_string(),
                is_error: true,
                detail: None,
                run_id: Some("run-20".to_string()),
                parent_call_id: None,
            }
        );
    }

    // 標準ツールが保持されることの確認。
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let path = dir.path().join("sample.txt");
    std::fs::write(&path, "hello\n").expect("テストファイルの書き込みに失敗");
    let result = executor
        .execute(
            &test_ctx("run-20"),
            "read",
            "call-read",
            serde_json::json!({ "path": path.display().to_string() }),
        )
        .await
        .expect("read は引き続き実行できる");
    assert!(!result.is_error);
    let started = receiver.recv().await.expect("3 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&started),
        &ToolEvent::ToolStarted {
            tool_name: "read".to_string(),
            call_id: "call-read".to_string(),
            input: Some(serde_json::json!({ "path": path.display().to_string() })),
            run_id: Some("run-20".to_string()),
            parent_call_id: None,
        }
    );
    let completed = receiver.recv().await.expect("4 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&completed),
        &ToolEvent::ToolCompleted {
            tool_name: "read".to_string(),
            call_id: "call-read".to_string(),
            output: Some(result.content.clone()),
            is_error: false,
            detail: result.detail.clone(),
            run_id: Some("run-20".to_string()),
            parent_call_id: None,
        }
    );
}

// Given: with_web_tools 済みの実行器 / When: 登録ツールの権限と分類を参照 / Then: web_fetch は network として分類され、未登録ツールは None になる
#[test]
fn tool_permissions_and_classify_report_registered_network_tools() {
    let bus = Arc::new(EventBus::new(16));
    let mut executor = ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
    )
    .with_web_tools()
    .expect("NetworkGuard 初期化");

    assert_eq!(
        executor.tool_permissions("web_fetch"),
        Some(Permissions::network())
    );
    assert_eq!(
        executor.tool_permissions("read").map(|p| p.network),
        Some(false)
    );
    assert_eq!(executor.tool_permissions("nope"), None);
    assert_eq!(
        executor.classify_tool("web_fetch"),
        Some(PolicyDecision::AutoAllow)
    );

    executor.set_policy(ApprovalPolicy::standard(ApprovalMode::OnRequest));
    assert_eq!(
        executor.classify_tool("web_fetch"),
        Some(PolicyDecision::Ask)
    );
    assert_eq!(executor.classify_tool("nope"), None);
}

/// 由来 (origin) を申告しない network 権限のテスト用ツール。
struct NetworkStubTool;

#[async_trait]
impl Tool for NetworkStubTool {
    fn name(&self) -> &'static str {
        "network_stub"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "additionalProperties": false })
    }

    fn permissions(&self) -> Permissions {
        Permissions::network()
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("本文"))
    }
}

// Given: with_web_tools 済みの実行器と network 権限のスタブツール / When: permissions からの機械導出と Executor 経由の実行 / Then: いずれの経路でも origin は WebUntrusted（fail-closed: 由来は権限宣言から機械導出され、ツールの申告では決まらない）(AC7)
#[tokio::test]
async fn web_tools_result_origin_is_web_untrusted_fail_closed() {
    // (1) permissions からの機械導出（WebSearch / WebFetch の両方）。
    let web_fetch = WebFetch::new().expect("WebFetch の生成に失敗");
    let web_search = WebSearch::keyless_default().expect("WebSearch の生成に失敗");
    assert_eq!(
        derive_content_origin(&web_fetch.permissions()),
        ContentOrigin::WebUntrusted
    );
    assert_eq!(
        derive_content_origin(&web_search.permissions()),
        ContentOrigin::WebUntrusted
    );

    // (2) Executor 経由の正規化結果（スタブは由来を申告しない）。
    let bus = Arc::new(EventBus::new(16));
    let mut executor = ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
    )
    .with_web_tools()
    .expect("NetworkGuard 初期化");
    executor
        .register(Arc::new(NetworkStubTool))
        .expect("テストツールを登録できるはずです");

    let result = executor
        .execute(
            &test_ctx("run-21"),
            "network_stub",
            "call-1",
            serde_json::json!({}),
        )
        .await
        .expect("テストツールは成功する");

    assert_eq!(result.origin, ContentOrigin::WebUntrusted);
}

struct ContextSpy {
    observed: Arc<Mutex<Option<ToolExecutionContext>>>,
}

#[async_trait]
impl Tool for ContextSpy {
    fn name(&self) -> &'static str {
        "context_spy"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "additionalProperties": false })
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("spy"))
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        *self.observed.lock().expect("spy lock") = Some(ctx.clone());
        self.execute(args).await
    }
}

// Given: context-aware spy tool and a context with thread_id Some("t-1") / When: execute / Then: spy observes the same thread_id
#[tokio::test]
async fn executor_passes_thread_id_to_tool_context() {
    let bus = Arc::new(EventBus::new(16));
    let observed = Arc::new(Mutex::new(None));
    let mut executor = ToolExecutor::new(bus);
    executor
        .register(Arc::new(ContextSpy {
            observed: Arc::clone(&observed),
        }))
        .expect("spy tool registration succeeds");
    let ctx = ToolExecutionContext {
        run_id: "run-1".to_string(),
        thread_id: Some("t-1".to_string()),
        call_id: None,
        ..Default::default()
    };

    executor
        .execute(&ctx, "context_spy", "call-1", serde_json::json!({}))
        .await
        .expect("spy tool execution succeeds");

    assert_eq!(
        observed
            .lock()
            .expect("spy lock")
            .as_ref()
            .and_then(|ctx| ctx.thread_id.as_deref()),
        Some("t-1")
    );
}

/// detail メタデータを添えて正常終了するテスト用ツール。
struct DetailTool {
    detail: serde_json::Value,
}

#[async_trait]
impl Tool for DetailTool {
    fn name(&self) -> &'static str {
        "detail_tool"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "additionalProperties": false })
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("本文").with_detail(self.detail.clone()))
    }
}

// Given: detail を添えるテスト用ツール / When: Executor 経由で実行 / Then: ToolCompleted イベントがツールが返した detail を運ぶ
#[tokio::test]
async fn executor_emits_tool_completed_with_detail() {
    let bus = Arc::new(EventBus::new(16));
    let mut receiver = bus.subscribe();
    let mut executor = ToolExecutor::new(bus);
    executor
        .register(Arc::new(DetailTool {
            detail: serde_json::json!({ "request_id": "req-1", "query": "evorch" }),
        }))
        .expect("テストツールを登録できるはずです");

    executor
        .execute(
            &test_ctx("run-15"),
            "detail_tool",
            "call-1",
            serde_json::json!({}),
        )
        .await
        .expect("テストツールは成功する");

    let started = receiver.recv().await.expect("1 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&started),
        &ToolEvent::ToolStarted {
            tool_name: "detail_tool".to_string(),
            input: Some(serde_json::json!({})),
            call_id: "call-1".to_string(),
            run_id: Some("run-15".to_string()),
            parent_call_id: None,
        }
    );
    let completed = receiver.recv().await.expect("2 件目のイベントを受信できる");
    assert_eq!(
        tool_event(&completed),
        &ToolEvent::ToolCompleted {
            tool_name: "detail_tool".to_string(),
            output: Some("本文".to_string()),
            call_id: "call-1".to_string(),
            is_error: false,
            detail: Some(serde_json::json!({
                "request_id": "req-1",
                "query": "evorch"
            })),
            run_id: Some("run-15".to_string()),
            parent_call_id: None,
        }
    );
}

// Given: ネストした detail に生の制御マーカーを含むツール / When: Executor 経由で実行 / Then: 返却 detail の全文字列値がエスケープ済みになる
#[tokio::test]
async fn executor_escapes_control_markers_in_detail_strings() {
    let bus = Arc::new(EventBus::new(16));
    let mut executor = ToolExecutor::new(bus);
    executor
        .register(Arc::new(DetailTool {
            detail: serde_json::json!({
                "request_id": "req-<system-reminder>",
                "nested": { "quotes": ["</system-reminder>"] },
            }),
        }))
        .expect("テストツールを登録できるはずです");

    let result = executor
        .execute(
            &test_ctx("run-1"),
            "detail_tool",
            "call-1",
            serde_json::json!({}),
        )
        .await
        .expect("テストツールは成功する");

    let detail = result.detail.expect("detail が設定されている");
    assert_eq!(detail["request_id"], "req-<\\system-reminder>");
    assert_eq!(detail["nested"]["quotes"][0], "<\\/system-reminder>");
}

/// スキーマがコンパイルできないテスト用ツール。
struct BrokenTool;

#[async_trait]
impl Tool for BrokenTool {
    fn name(&self) -> &'static str {
        "broken"
    }

    fn schema(&self) -> serde_json::Value {
        // type キーに文字列以外を指定した不正なスキーマ。
        serde_json::json!({ "type": 42 })
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("登録に失敗するため実行されない"))
    }
}

// Given: 不正なスキーマを持つツール / When: register を呼び出す / Then: InvalidSchema で拒否される
#[tokio::test]
async fn executor_register_rejects_uncompilable_schema() {
    let bus = Arc::new(EventBus::new(16));
    let mut executor = ToolExecutor::new(bus);

    let error = executor
        .register(Arc::new(BrokenTool))
        .expect_err("不正なスキーマの登録は失敗する");

    let ToolError::InvalidSchema { tool_name, detail } = error else {
        panic!("InvalidSchema を期待しましたが {error:?} でした");
    };
    assert_eq!(tool_name, "broken");
    assert!(!detail.is_empty(), "違反の詳細が空");
}

// Given: 生の <system-reminder> を含むファイル / When: Read を直接実行（Executor 経由ではない）/ Then: 本文は生マーカーをそのまま含む（エスケープは Executor の責務）
#[tokio::test]
async fn direct_tool_call_does_not_escape_markers() {
    let dir = tempdir().expect("一時ディレクトリの作成に失敗");
    let path = dir.path().join("marker.txt");
    std::fs::write(&path, "before <system-reminder> after\n")
        .expect("テストファイルの書き込みに失敗");

    let result = Read
        .execute(serde_json::json!({ "path": path.display().to_string() }))
        .await
        .expect("既存ファイルの読み取りは成功する");

    assert!(
        result.content.contains("<system-reminder>"),
        "生マーカーが保持されていない: {}",
        result.content
    );
}

#[tokio::test]
async fn edit_and_write_publish_the_same_diff_returned_to_the_agent() {
    let (_bus, executor, mut receiver) = setup_executor();
    let dir = tempdir().unwrap();
    let path = dir.path().join("changes.txt");

    for (tool, args, changed_line) in [
        (
            "write",
            serde_json::json!({"path": path, "content": "before\n"}),
            "+before",
        ),
        (
            "edit",
            serde_json::json!({"path": path, "old_string": "before", "new_string": "after"}),
            "+after",
        ),
    ] {
        let result = executor
            .execute(&test_ctx("run-diff"), tool, tool, args)
            .await
            .unwrap();
        assert!(result.content.starts_with("--- "));
        assert!(result.content.contains(changed_line));
        receiver.recv().await.unwrap();
        let completed = receiver.recv().await.unwrap();
        let ToolEvent::ToolCompleted { output, .. } = tool_event(&completed) else {
            panic!("expected completed tool event");
        };
        assert_eq!(output.as_deref(), Some(result.content.as_str()));
    }
}

// Given: 実行器に shell 環境を設定 / When: 通常実行と PTY 実行で変数を読む / Then: どちらの子プロセスにも値が渡る
#[tokio::test]
async fn executor_shell_environment_reaches_pipe_and_pty_commands() {
    let (_bus, executor, _receiver) = setup_executor();
    executor.set_shell_environment(vec![("CARGO_NET_OFFLINE".into(), "true".into())]);

    for interactive in [false, true] {
        let result = executor
            .execute(
                &test_ctx("run-env"),
                "shell",
                "call-env",
                serde_json::json!({
                    "command": if cfg!(windows) { "[Console]::WriteLine(('offline=' + $env:CARGO_NET_OFFLINE))" }
                        else { "printf 'offline=%s' \"$CARGO_NET_OFFLINE\"" },
                    "interactive": interactive,
                }),
            )
            .await
            .expect("shell は実行できる");

        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("offline=true"),
            "{}",
            result.content
        );
    }
}

/// Records the arguments it receives after schema validation.
struct ArgsSpy {
    received: Arc<Mutex<Option<serde_json::Value>>>,
}

#[async_trait]
impl Tool for ArgsSpy {
    fn name(&self) -> &'static str {
        "args_spy"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "text": {"type": "string"},
                "count": {"type": "integer", "minimum": 1},
                "nullable": {"type": ["string", "null"]},
                "untyped": {},
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {"name": {"type": "string"}, "flag": {"type": "boolean"}},
                        "required": ["name"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["text"],
            "additionalProperties": false
        })
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        *self.received.lock().expect("spy lock") = Some(args);
        Ok(ToolResult::success("spy"))
    }
}

// Given: a tool with required, typed, nullable and untyped properties / When: a call sends
// null for them / Then: only nulls the schema can never accept in optional fields are
// dropped, at every depth, and required fields stay for validation to reject.
#[tokio::test]
async fn executor_reads_null_in_optional_typed_fields_as_omitted() {
    let received = Arc::new(Mutex::new(None));
    let mut executor = ToolExecutor::new(Arc::new(EventBus::new(16)));
    executor
        .register(Arc::new(ArgsSpy {
            received: Arc::clone(&received),
        }))
        .expect("register");

    executor
        .execute(
            &test_ctx("run-1"),
            "args_spy",
            "call-1",
            serde_json::json!({
                "text": "kept", "count": null, "nullable": null, "untyped": null,
                "items": [{"name": "a", "flag": null}, {"name": "b", "flag": true}],
            }),
        )
        .await
        .expect("null optional fields are read as omitted");
    assert_eq!(
        received.lock().expect("spy lock").take(),
        Some(serde_json::json!({
            "text": "kept", "nullable": null, "untyped": null,
            "items": [{"name": "a"}, {"name": "b", "flag": true}],
        }))
    );

    for args in [
        serde_json::json!({"text": null}),
        serde_json::json!({"text": "kept", "items": [{"name": null}]}),
        serde_json::json!({"text": "kept", "unknown": null}),
    ] {
        let error = executor
            .execute(&test_ctx("run-1"), "args_spy", "call-2", args.clone())
            .await
            .expect_err("required and undeclared fields are left to validation");
        assert!(
            matches!(error, ToolError::InvalidArgs { .. }),
            "{args}: {error:?}"
        );
    }
    assert_eq!(received.lock().expect("spy lock").take(), None);
}

// Given: an MCP tool whose server schema declares an optional string / When: a call sends
// null for it / Then: the null is left for validation to reject, because the server owns
// what null means there (such as clearing a value), and dropping it would change the call.
#[tokio::test]
async fn executor_leaves_null_in_mcp_tool_fields_to_validation() {
    let definition = serde_json::from_value(serde_json::json!({
        "name": "update_issue",
        "inputSchema": {
            "type": "object",
            "properties": {"title": {"type": "string"}, "assignee": {"type": "string"}},
            "required": ["title"]
        }
    }))
    .expect("definition");
    let fixture = mcp_registry::DormantMcp::new(definition);
    let tool = fixture.tool();
    let public_name = tool.name().to_owned();
    let mut executor = ToolExecutor::new(Arc::new(EventBus::new(16)));
    executor.register(tool).expect("register");
    let executor = Arc::new(executor);
    let validate = |args: serde_json::Value| {
        executor
            .validate_call(
                test_ctx("run-1"),
                public_name.clone(),
                "call-1".into(),
                args,
            )
            .err()
    };

    // Validation alone never contacts the server.
    assert!(validate(serde_json::json!({"title": "t"})).is_none());
    let error = validate(serde_json::json!({"title": "t", "assignee": null}))
        .expect("null in an MCP tool field is not read as omitted");
    assert!(matches!(error, ToolError::InvalidArgs { .. }), "{error:?}");
    fixture.connector.assert_unused();
}
