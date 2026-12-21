//! shell ツールが子プロセスへ追加の環境変数を渡すことの統合テスト。

use serde_json::json;
use tools::{Shell, Tool};

// Given: with_env で追加環境を注入 / When: 子プロセスで環境変数を読む / Then: 値が子へ渡る
#[tokio::test]
async fn with_env_forwards_extra_env_to_child() {
    super::isolate_shell_state();
    let shell = Shell::with_env(
        super::shell_sandbox(),
        vec![("SHELL_ENV_PROBE".to_string(), "forwarded".to_string())],
    );

    let result = shell
        .execute(json!({
            "command": if cfg!(windows) { "[Console]::Write($env:SHELL_ENV_PROBE)" }
                else { "printf %s \"$SHELL_ENV_PROBE\"" }
        }))
        .await
        .expect("実行に成功するはずです");

    assert!(!result.is_error);
    assert!(result.content.contains("forwarded"));
}
