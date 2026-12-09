//! shell ツールの統合テスト。
//!
//! 非対話モード（tokio::process）と対話モード（portable-pty）の双方について、
//! 出力キャプチャ・終了コード・タイムアウト・作業ディレクトリの契約を検証する。

use std::future::Future;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use sandbox::DirectSandbox;
use serde_json::json;
use tools::{Shell, Tool};

fn shell() -> Shell {
    Shell::new(Arc::new(DirectSandbox::new_unchecked()))
}

// The schema and direct deserialization both reject unsupported access requests.
#[test]
fn shell_schema_exposes_sandbox_access_modes() {
    let schema = shell().schema();
    assert_eq!(schema["properties"]["sandbox_access"]["type"], "string");
    assert_eq!(
        schema["properties"]["sandbox_access"]["default"],
        "isolated"
    );
    assert_eq!(
        schema["properties"]["sandbox_access"]["enum"],
        json!(["isolated", "network", "unsandboxed"])
    );
    assert_eq!(schema["properties"]["justification"]["type"], "string");
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&json!({"command":"true"})));
    assert!(!validator.is_valid(&json!({})));
    for access in ["isolated", "network", "unsandboxed"] {
        assert!(validator.is_valid(&json!({
            "command":"true", "sandbox_access":access, "justification":"test access"
        })));
        for action in ["poll", "stdin", "stop"] {
            assert!(!validator.is_valid(&json!({
                "action":action, "job_id":"job", "sandbox_access":access
            })));
        }
    }
    for args in invalid_access_arguments() {
        assert!(!validator.is_valid(&args), "{args}");
    }
    assert!(validator.is_valid(&json!({"action":"poll", "job_id":"job"})));
    assert_eq!(schema["additionalProperties"], false);
}

fn invalid_access_arguments() -> Vec<serde_json::Value> {
    let mut inputs = vec![
        json!({"command":"true", "sandbox_access":"host"}),
        json!({"command":"true", "sandbox_access":true}),
        json!({"command":"true", "sandbox_access":null}),
    ];
    for field in ["require_network", "require_escalated"] {
        for value in [true, false] {
            let mut args = json!({"command":"true"});
            args[field] = json!(value);
            inputs.push(args);
        }
    }
    inputs
}

#[tokio::test]
async fn direct_shell_rejects_legacy_fields_and_invalid_access_values() {
    for args in invalid_access_arguments() {
        let error = shell().execute(args).await.expect_err("invalid access");
        assert!(matches!(error, tools::ToolError::InvalidArgs { .. }));
    }
}

#[tokio::test]
async fn direct_shell_control_actions_cannot_change_sandbox_access() {
    for action in ["poll", "stdin", "stop"] {
        for access in ["isolated", "network", "unsandboxed"] {
            let error = shell()
                .execute(json!({"action":action, "job_id":"job", "sandbox_access":access}))
                .await
                .expect_err("control action cannot set access");
            match error {
                tools::ToolError::InvalidArgs { detail } => {
                    assert!(
                        detail.contains("unknown field `sandbox_access`"),
                        "{detail}"
                    );
                }
                other => panic!("unexpected error: {other}"),
            }
        }
    }
}

// Given: no gate / When: escalation is requested / Then: execution is denied.
#[tokio::test]
async fn escalated_call_is_denied_when_gate_is_absent() {
    let result = shell()
        .execute(json!({
            "command": "printf forbidden", "sandbox_access": "unsandboxed",
            "justification": "needs host access"
        }))
        .await
        .expect("tool result");
    assert!(result.is_error);
    assert_eq!(
        result.content,
        "shell escalation denied: no escalation gate configured"
    );
}

/// PTY テスト全体の安全網。
///
/// Given: 任意の PTY テスト本体 / When: 30 秒で待機する / Then: 超過時はデッドロックを疑うメッセージで即座に失敗する
async fn with_pty_deadline<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .unwrap_or_else(|_| {
            panic!("PTY テストが30秒以内に完了しませんでした（PTY デッドロックの疑いがあります）")
        })
}

// Given: stdout と stderr / When: 非対話モードで実行 / Then: 統合出力が返る
#[tokio::test]
async fn shell_captures_stdout_stderr_and_exit_code() {
    let result = shell()
        .execute(json!({
            "command": "echo out; echo err >&2"
        }))
        .await
        .expect("実行に成功するはずです");

    assert!(!result.is_error);
    assert!(result.content.contains("exit_code: 0"));
    assert_eq!(result.content, "exit_code: 0\nout\nerr\n");
    assert!(result.content.contains("out"));
    assert!(result.content.contains("err"));
}

// Given: 終了コード 3 で終了する sh コマンド / When: 非対話モードで実行 / Then: ToolError ではなく is_error: true の ToolResult が返る
#[tokio::test]
async fn shell_nonzero_exit_is_error_result_not_tool_error() {
    let result = shell()
        .execute(json!({
            "command": "exit 3"
        }))
        .await
        .expect("ツール自体は成功するはずです");

    assert!(result.is_error);
    assert!(result.content.contains("exit_code: 3"));
}

// Given: 存在しないバイナリ名 / When: 非対話モードで実行 / Then: shell の終了コード127が返る
#[tokio::test]
async fn shell_missing_binary_returns_exit_code_127() {
    let result = shell()
        .execute(json!({
            "command": "definitely-not-a-real-binary-xyz"
        }))
        .await
        .expect("shell は起動するはずです");
    assert!(result.is_error);
    assert!(result.content.starts_with("exit_code: 127\n"));
}

// Given: 5 秒かかる sleep と 100ms の制限時間 / When: 非対話モードで実行 / Then: 子プロセスが殺されて Timeout エラーが返る
#[tokio::test]
async fn shell_timeout_kills_and_returns_timeout() {
    let error = shell()
        .execute(json!({
            "command": "sleep",
            "args": ["5"],
            "timeout_ms": 100
        }))
        .await
        .expect("partial timeout result");

    assert!(error.is_error);
    assert!(error.content.contains("timed out after 100 ms"));
}

// Given: 一時ディレクトリを cwd に指定した pwd / When: 非対話モードで実行 / Then: 出力にその一時ディレクトリのパスが含まれる
#[tokio::test]
async fn shell_respects_cwd() {
    let dir = tempfile::tempdir().expect("一時ディレクトリを作成できるはずです");

    let result = shell()
        .execute(json!({
            "command": "pwd",
            "cwd": dir.path()
        }))
        .await
        .expect("実行に成功するはずです");

    let expected = dir.path().to_str().expect("パスは UTF-8 であるはずです");
    assert!(result.content.contains(expected));
}

// Given: PTY 上で hello を出力する echo / When: 対話モードで実行 / Then: 出力に hello が含まれる（CRLF 変換があるため完全一致はしない）
#[tokio::test]
async fn shell_interactive_runs_in_pty_and_returns_output() {
    with_pty_deadline(async {
        let result = shell()
            .execute(json!({
                "command": "echo",
                "args": ["hello"],
                "interactive": true
            }))
            .await
            .expect("実行に成功するはずです");

        assert!(!result.is_error);
        assert!(result.content.contains("hello"));
    })
    .await;
}

// Given: PTY 上で終了コード 7 で終了する sh コマンド / When: 対話モードで実行 / Then: is_error: true かつ出力に終了コード 7 が含まれる
#[tokio::test]
async fn shell_interactive_reports_exit_code() {
    with_pty_deadline(async {
        let result = shell()
            .execute(json!({
                "command": "exit 7",
                "interactive": true
            }))
            .await
            .expect("ツール自体は成功するはずです");

        assert!(result.is_error);
        assert!(result.content.contains("exit_code: 7"));
    })
    .await;
}

// Given: PTY 上の 5 秒かかる sleep と 100ms の制限時間 / When: 対話モードで実行 / Then: ChildKiller で殺されて Timeout エラーが返る
#[tokio::test]
async fn shell_interactive_timeout_kills_via_child_killer() {
    with_pty_deadline(async {
        let error = shell()
            .execute(json!({
                "command": "sleep",
                "args": ["5"],
                "interactive": true,
                "timeout_ms": 100
            }))
            .await
            .expect("partial timeout result");

        assert!(error.is_error);
        assert!(error.content.contains("timed out after 100 ms"));
    })
    .await;
}

// Given: 親テストプロセスだけに秘密環境変数がある / When: DirectSandbox 経由で sh を実行 / Then: PATH は利用できるが秘密値は子へ渡らない
#[test]
fn shell_direct_sandbox_scrubs_parent_secret_and_keeps_path() {
    const CHILD_FLAG: &str = "TOOLS_ENV_SCRUB_CHILD";
    if std::env::var_os(CHILD_FLAG).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("テスト用ランタイムを構築できるはずです");
        let result = runtime
            .block_on(shell().execute(json!({
                "command": "printf %s \"$FAKE_SECRET\""
            })))
            .expect("PATH 経由で sh を起動できるはずです");
        assert_eq!(result.content, "exit_code: 0\n");
        return;
    }

    let output = Command::new(std::env::current_exe().expect("テスト実行ファイルを取得できる"))
        .args([
            "--exact",
            "shell_direct_sandbox_scrubs_parent_secret_and_keeps_path",
            "--nocapture",
        ])
        .env(CHILD_FLAG, "1")
        .env("FAKE_SECRET", "漏えいしてはいけない値")
        .output()
        .expect("環境付き子テストを起動できるはずです");
    assert!(
        output.status.success(),
        "環境スクラブ子テストが失敗しました: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// Given: a short command killed by its 100 ms limit, and short commands that exit by themselves
// When: they run synchronously
// Then: the timeout is recorded in the structured detail (not only in the text the model reads),
// the text is the one it always was, and a result that did not time out has no such detail.
#[tokio::test]
async fn a_short_timeout_is_recorded_in_the_structured_detail_and_other_short_results_have_none() {
    let timed_out = shell()
        .execute(json!({"command": "sleep", "args": ["5"], "timeout_ms": 100}))
        .await
        .expect("partial timeout result");
    assert!(timed_out.is_error);
    let status = &timed_out.detail.as_ref().expect("the timeout is recorded")["shell"];
    assert_eq!(status["timed_out_ms"], 100);
    assert_eq!(status["header"], true);
    assert!(status["exit_code"].is_i64());
    let header = format!(
        "exit_code: {}\ntimed out after 100 ms; partial output follows\n",
        status["exit_code"]
    );
    assert_eq!(
        timed_out.content, header,
        "the text the model reads is unchanged"
    );

    for command in [
        "true",
        "exit 3",
        "printf 'timed out after 100 ms; partial output follows\\n'",
    ] {
        let result = shell()
            .execute(json!({"command": command, "timeout_ms": 60_000}))
            .await
            .expect("the command runs");
        assert!(result.detail.is_none(), "{command}: {:?}", result.detail);
    }
}
