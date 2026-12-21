use std::sync::Arc;

use serde_json::json;
use tools::{Shell, Tool};

#[cfg(unix)]
const PWD: &str = "pwd";
#[cfg(windows)]
const PWD: &str = "[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); [Console]::WriteLine(('[cwd]' + $PWD.Path + '[/cwd]'))";

fn assert_directory(content: &str, expected: &std::path::Path, terminal: bool) {
    let output = content
        .strip_prefix("exit_code: 0\n")
        .expect("successful exit");
    #[cfg(unix)]
    if terminal {
        // Apple PTYs echo the end of input followed by two backspaces.
        let normalized = output.replace("\r\n", "\n").replace("^D\u{8}\u{8}", "");
        assert_eq!(normalized.trim(), expected.to_str().unwrap());
    } else {
        assert_eq!(output, format!("{}\n", expected.display()));
    }
    #[cfg(windows)]
    {
        // A ConPTY stream can contain terminal setup and teardown codes.
        // Compare the complete directory, not a prefix of the expected path.
        let (before, value) = output.split_once("[cwd]").expect("cwd marker");
        let (value, after) = value.split_once("[/cwd]").expect("end of cwd");
        if !terminal {
            assert_eq!(before, "");
            assert!(matches!(after, "\r\n" | "\n"));
        }
        assert!(std::path::Path::new(value).is_absolute());
        assert_eq!(
            std::path::Path::new(value).canonicalize().unwrap(),
            expected.canonicalize().unwrap()
        );
    }
}

#[tokio::test]
async fn default_cwd_is_used_when_argument_is_absent() {
    super::isolate_shell_state();
    // Given: a configured project directory, distinct from the process cwd.
    let directory = tempfile::tempdir().expect("project directory");
    let shell = Shell::new(super::shell_sandbox()).with_default_cwd(directory.path().to_path_buf());
    // When: pwd runs without a cwd argument.
    let result = shell.execute(json!({"command": PWD})).await.expect("pwd");
    // Then: the child runs in the project.
    assert_directory(&result.content, directory.path(), false);
}

#[tokio::test]
async fn argument_cwd_overrides_default() {
    super::isolate_shell_state();
    // Given: different default and explicit directories.
    let default = tempfile::tempdir().expect("default");
    let explicit = tempfile::tempdir().expect("explicit");
    let shell = Shell::new(super::shell_sandbox()).with_default_cwd(default.path().to_path_buf());
    // When: pwd has an explicit cwd.
    let result = shell
        .execute(json!({"command": PWD, "cwd": explicit.path()}))
        .await
        .expect("pwd");
    // Then: the argument wins.
    assert_directory(&result.content, explicit.path(), false);
}

#[tokio::test]
async fn process_cwd_is_preserved_without_default() {
    super::isolate_shell_state();
    // Given: the legacy constructor.
    let shell = Shell::new(super::shell_sandbox());
    let cwd = std::env::current_dir().expect("process cwd");
    // When: no directory is supplied.
    let result = shell.execute(json!({"command": PWD})).await.expect("pwd");
    // Then: the process directory is inherited.
    assert_directory(&result.content, &cwd, false);
}

#[tokio::test]
async fn pty_uses_default_cwd_when_argument_is_absent() {
    super::isolate_shell_state();
    // Given: a project directory for an actual PTY execution.
    let directory = tempfile::tempdir().expect("project directory");
    let shell = Shell::new(super::shell_sandbox()).with_default_cwd(directory.path().to_path_buf());
    // When: interactive pwd runs without a cwd argument.
    let result = shell
        .execute(json!({"command": PWD, "interactive": true, "timeout_ms": if cfg!(windows) { 15000 } else { 2000 }}))
        .await
        .expect("PTY pwd");
    // Then: the PTY does not fall back to the process cwd.
    assert_directory(&result.content, directory.path(), true);
}

#[tokio::test]
async fn standard_executor_injects_project_cwd() {
    super::isolate_shell_state();
    // Given: an executor constructed for a project directory.
    let directory = tempfile::tempdir().expect("project");
    let executor = tools::ToolExecutor::with_standard_tools_in(
        Arc::new(event_bus::EventBus::new(16)),
        super::shell_sandbox(),
        Some(directory.path().to_path_buf()),
    );
    let context = tools::ToolExecutionContext {
        run_id: "cwd-test".into(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    };
    // When: the registered shell is invoked without a cwd argument.
    let result = executor
        .execute(&context, "shell", "pwd-call", json!({"command": PWD}))
        .await
        .expect("pwd");
    // Then: construction context reaches the actual child process.
    assert_directory(&result.content, directory.path(), false);
}
