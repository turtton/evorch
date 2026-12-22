//! production 用 composition root（`with_production_sandbox`）経由で構築した
//! 実行器の e2e テスト。
//!
//! プラットフォームのサンドボックス (Linux は bubblewrap、macOS は Seatbelt) が実際に
//! 隔離を提供することを前提とするため、テストは ignore され、CI が `--run-ignored` で実行する。

use std::sync::Arc;

use event_bus::EventBus;
use sandbox::{CommandSpec, Sandbox, SandboxConfig, SandboxError, WrappedCommand};
use tools::{ToolExecutionContext, ToolExecutor};

use crate::platform::{self, CONTRACT, Workspace};

fn workspace_dir() -> Workspace {
    Workspace::new()
}

// Given: production 用 composition root で構築した実行器と一時ワークスペース / When: 承認なしで shell の pwd を実行 / Then: サンドボックス内で正常終了し cwd が作業パスになる
#[tokio::test]
#[ignore = "needs the platform sandbox backend"]
async fn production_executor_runs_shell_inside_the_platform_sandbox() {
    let workspace = workspace_dir();
    let bus = Arc::new(EventBus::new(16));
    let executor = ToolExecutor::with_production_sandbox(
        Arc::clone(&bus),
        SandboxConfig::new(workspace.path().to_path_buf()),
    )
    .expect("プラットフォームのサンドボックスが必要です");

    let result = executor
        .execute(
            &ToolExecutionContext {
                run_id: "run-1".to_string(),
                thread_id: None,
                call_id: None,
            ..Default::default()
        },
            "shell",
            "call-production-pwd",
            serde_json::json!({ "command": "pwd && echo hello | tr a-z A-Z > output.rs && cat *.rs && echo err >&2" }),
        )
        .await
        .expect("承認なしの Shell 実行は成功するはずです");

    let expected = workspace.path().display().to_string();
    assert!(!result.is_error);
    assert_eq!(
        result.content,
        format!("exit_code: 0\n{expected}\nHELLO\nerr\n")
    );
    assert!(
        result.content.contains(&expected),
        "pwd の出力に作業パス {expected} が含まれない: {}",
        result.content
    );
}

struct ShellBoundarySandbox {
    inner: Arc<dyn Sandbox>,
    command: &'static str,
}

impl Sandbox for ShellBoundarySandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        assert_eq!(spec.program, "sh", "Shell must select the interpreter");
        assert_eq!(spec.args, ["-c", self.command]);
        let wrapped = self.inner.wrap(spec)?;
        assert!(wrapped.args.ends_with(&[
            "sh".to_string(),
            "-c".to_string(),
            self.command.to_string(),
        ]));
        Ok(wrapped)
    }
}

async fn assert_shell_listing(command: &'static str) {
    // Given: standard tool registration and a real sandboxed workspace with a hidden file.
    let workspace = workspace_dir();
    std::fs::write(workspace.path().join(".shell-listing-marker"), "marker")
        .expect("create listing fixture");
    let sandbox = ShellBoundarySandbox {
        inner: platform::detect_at(workspace.path()),
        command,
    };
    let executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(16)),
        Arc::new(sandbox),
        Some(workspace.path().to_path_buf()),
    );

    // When: the reported command is dispatched by name through the standard executor.
    let result = executor
        .execute(
            &ToolExecutionContext {
                run_id: "shell-listing-regression".into(),
                thread_id: None,
                call_id: None,
                ..Default::default()
            },
            "shell",
            "listing",
            serde_json::json!({ "command": command, "timeout_ms": 5000 }),
        )
        .await
        .expect("shell returns an execution result");

    // Then: ls receives its flags, and shell operators are evaluated inside the sandbox.
    assert!(!result.is_error, "{command}: {}", result.content);
    assert!(result.content.starts_with("exit_code: 0\n"));
    assert!(result.content.contains(".shell-listing-marker"));
    if command.starts_with("pwd") {
        assert_eq!(
            result.content.lines().nth(1),
            workspace.path().to_str(),
            "pwd must run in the sandbox workspace"
        );
    }
}

#[tokio::test]
#[ignore = "needs the platform sandbox backend"]
async fn shell_runs_pwd_and_listing_when_command_contains_and_operator() {
    assert_shell_listing("pwd && ls -la").await;
}

#[tokio::test]
#[ignore = "needs the platform sandbox backend"]
async fn shell_runs_listing_when_command_contains_arguments() {
    assert_shell_listing("ls -la").await;
}

#[tokio::test]
#[ignore = "needs the platform sandbox backend"]
async fn output_artifact_and_scratch_survive_between_calls() {
    let workspace = workspace_dir();
    let executor = ToolExecutor::with_production_sandbox(
        Arc::new(EventBus::new(32)),
        SandboxConfig::new(workspace.path().to_path_buf()),
    )
    .unwrap();
    let ctx = tools::ToolExecutionContext {
        run_id: "output-mount-test".into(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    };
    let result = executor.execute(&ctx, "shell", "produce", serde_json::json!({
        "command": "printf saved > \"$TMPDIR/run-artifact\"; i=0; while [ $i -lt 400 ]; do printf 'line %s\\n' \"$i\"; i=$((i+1)); done", "cwd":"."
    })).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    let path = result.detail.as_ref().unwrap()["output_artifact"]["path"]
        .as_str()
        .unwrap();
    // bubblewrap also mounts the scratch at `/tmp`; Seatbelt has no private `/tmp`.
    let retained = if CONTRACT.scratch_at_tmp {
        "/tmp/run-artifact"
    } else {
        "\"$TMPDIR/run-artifact\""
    };
    let read_back = executor
        .execute(
            &ctx,
            "shell",
            "consume",
            serde_json::json!({
                "command": format!("cat {retained}; head -n 1 '{path}'"), "cwd":"."
            }),
        )
        .await
        .unwrap();
    assert!(!read_back.is_error, "{}", read_back.content);
    assert!(read_back.content.contains("savedline 0"));
    let denied_write = executor
        .execute(
            &ctx,
            "shell",
            "read-only",
            serde_json::json!({
                "command": format!("printf changed > '{path}'")
            }),
        )
        .await
        .unwrap();
    assert!(denied_write.is_error);
}
