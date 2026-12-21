use std::sync::Arc;

use event_bus::EventBus;
use sandbox::DirectSandbox;
use serde_json::json;
use tools::{Permissions, Tool, ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

fn workspace(dir: &tempfile::TempDir) -> std::path::PathBuf {
    #[cfg(unix)]
    let parent = dir.path();
    #[cfg(windows)]
    let pinned =
        windows_security::installation::Directory::pin(&dir.path().canonicalize().unwrap())
            .unwrap();
    #[cfg(windows)]
    let parent = pinned.dos_path().unwrap();
    parent.join("workspace")
}

fn context() -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: "candidate".into(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn recorded_workspace_allows_local_reads_and_writes_but_denies_future_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let root = workspace(&dir);
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("input.txt"), "checkpoint input").unwrap();
    let future = dir.path().join("baseline.json");
    std::fs::write(&future, "future evaluation evidence").unwrap();
    let executor = Arc::new(ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(32)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(root.clone()),
    ));
    executor.set_workspace_boundary(root.clone()).unwrap();

    let read = executor
        .execute(&context(), "read", "local", json!({"path":"input.txt"}))
        .await
        .unwrap();
    assert!(read.content.contains("checkpoint input"));
    #[cfg(windows)]
    {
        let verbatim = root.canonicalize().unwrap();
        assert_ne!(verbatim, root);
        for (i, base) in [&root, &verbatim].into_iter().enumerate() {
            let read = executor
                .validate_call(
                    context(),
                    "read".into(),
                    "prepared-read".into(),
                    json!({"path":base.join("input.txt")}),
                )
                .unwrap()
                .scope_approved()
                .execute()
                .await
                .unwrap();
            assert!(read.content.contains("checkpoint input"));
            let new = format!("prepared-{i}.txt");
            executor
                .validate_call(
                    context(),
                    "write".into(),
                    "prepared-write".into(),
                    json!({"path":base.join(&new),"content":"local"}),
                )
                .unwrap()
                .scope_approved()
                .execute()
                .await
                .unwrap();
            assert_eq!(std::fs::read(root.join(new)).unwrap(), b"local");
        }
        let sibling = dir.path().join("workspace-other");
        std::fs::create_dir(&sibling).unwrap();
        for path in [
            sibling.join("new"),
            dir.path().join("WORKSP~1").join("new"),
            std::path::PathBuf::from(r"C:input.txt"),
            std::path::PathBuf::from(r"\input.txt"),
            std::path::PathBuf::from(r"sub\../input.txt"),
        ] {
            assert!(matches!(
                executor.validate_call(
                    context(),
                    "write".into(),
                    "bad".into(),
                    json!({"path":path, "content":"blocked"})
                ),
                Err(ToolError::ExecutionDenied { .. })
            ));
        }
    }
    executor
        .execute(
            &context(),
            "write",
            "local-write",
            json!({"path":"output.txt", "content":"candidate output"}),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("output.txt")).unwrap(),
        "candidate output"
    );

    for args in [
        json!({"path":"../baseline.json"}),
        json!({"file_path":future}),
    ] {
        assert!(matches!(
            executor
                .execute(&context(), "read", "outside", args.clone())
                .await,
            Err(ToolError::ExecutionDenied { .. })
        ));
        assert!(matches!(
            executor.validate_call(context(), "read".into(), "prepared".into(), args),
            Err(ToolError::ExecutionDenied { .. })
        ));
    }
    assert!(matches!(
        executor
            .execute(
                &context(),
                "grep",
                "outside-grep",
                json!({"path":dir.path(),"pattern":"future"})
            )
            .await,
        Err(ToolError::ExecutionDenied { .. })
    ));
    assert!(matches!(
        executor
            .execute(
                &context(),
                "write",
                "outside-write",
                json!({"path":"../new.txt","content":"tamper"})
            )
            .await,
        Err(ToolError::ExecutionDenied { .. })
    ));
    assert!(!dir.path().join("new.txt").exists());

    #[cfg(unix)]
    {
        // A trial-created FIFO must be rejected before a host-side blocking read.
        let pipe = root.join("blocking-pipe");
        make_fifo(&pipe);
        assert!(matches!(
            executor.validate_call(
                context(),
                "read".into(),
                "pipe".into(),
                json!({"path":pipe})
            ),
            Err(ToolError::ExecutionDenied { .. })
        ));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_cannot_expose_evaluation_artifacts_and_prepared_calls_are_rechecked() {
    let dir = tempfile::tempdir().unwrap();
    let root = workspace(&dir);
    std::fs::create_dir(&root).unwrap();
    let input = root.join("input.txt");
    let future = dir.path().join("baseline.json");
    std::fs::write(&input, "checkpoint").unwrap();
    std::fs::write(&future, "future").unwrap();
    let executor = Arc::new(ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(32)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(root.clone()),
    ));
    executor.set_workspace_boundary(root.clone()).unwrap();
    let prepared = executor
        .validate_call(
            context(),
            "read".into(),
            "prepared".into(),
            json!({"path":"input.txt"}),
        )
        .unwrap()
        .scope_approved();
    std::fs::remove_file(&input).unwrap();
    std::os::unix::fs::symlink(&future, &input).unwrap();
    assert!(matches!(
        prepared.execute().await,
        Err(ToolError::ExecutionDenied { .. })
    ));
    std::os::unix::fs::symlink(dir.path(), root.join("outside-dir")).unwrap();
    assert!(matches!(
        executor
            .execute(
                &context(),
                "write",
                "linked-write",
                json!({"path":"outside-dir/new.txt","content":"tamper"})
            )
            .await,
        Err(ToolError::ExecutionDenied { .. })
    ));
    assert!(!dir.path().join("new.txt").exists());
}

#[tokio::test]
async fn ordinary_executor_retains_its_existing_path_policy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.txt");
    std::fs::write(&path, "ordinary input").unwrap();
    let executor = ToolExecutor::with_standard_tools(
        Arc::new(EventBus::new(8)),
        Arc::new(DirectSandbox::new_unchecked()),
    );
    let read = executor
        .execute(&context(), "read", "ordinary", json!({"path":path}))
        .await
        .unwrap();
    assert!(read.content.contains("ordinary input"));
}

#[tokio::test]
async fn fresh_large_outputs_publish_trial_local_artifacts_that_remain_readable() {
    let dir = tempfile::tempdir().unwrap();
    let root = workspace(&dir);
    std::fs::create_dir(&root).unwrap();
    let mut executor = ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(16)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(root.clone()),
    );
    executor.register(Arc::new(LargeOutput)).unwrap();
    executor.set_workspace_boundary(root.clone()).unwrap();
    let result = executor
        .execute(&context(), "fixture-output", "large-output", json!({}))
        .await
        .unwrap();
    let path = result.detail.as_ref().unwrap()["output_artifact"]["path"]
        .as_str()
        .unwrap();
    assert!(
        std::path::Path::new(path)
            .starts_with(root.canonicalize().unwrap().join(".benchmark-tool-output"))
    );
    assert!(result.content.contains(path));
    let read = executor
        .execute(
            &context(),
            "read",
            "artifact",
            json!({"path":path,"offset":1,"limit":1}),
        )
        .await
        .unwrap();
    assert!(read.content.contains('1'));
    assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 400);
}

struct LargeOutput;

#[async_trait::async_trait]
impl Tool for LargeOutput {
    fn name(&self) -> &'static str {
        "fixture-output"
    }

    fn schema(&self) -> serde_json::Value {
        json!({"type":"object", "properties":{}, "additionalProperties":false})
    }

    fn permissions(&self) -> Permissions {
        Permissions {
            fs_read: false,
            fs_write: false,
            process_spawn: false,
            network: false,
        }
    }

    async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("1\n".repeat(400)))
    }
}

/// `rustix::fs::mknodat` does not exist on Apple targets, `mkfifo(3)` does on every Unix.
#[cfg(unix)]
fn make_fifo(path: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    let rc = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());
}
