//! A verbatim Windows path can consume a parent segment during PathBuf::push.
//! The file boundary must see the input before any such normalization.
use super::*;
use event_bus::EventBus;
use sandbox::{DirectSandbox, SandboxBoundary};
use std::fs;
use tools::{ToolError, ToolExecutor, tools::shell_escalation::FileAccessRequest};

struct NoReview;

#[async_trait::async_trait]
impl ShellEscalationGate for NoReview {
    async fn decide(&self, _: &ToolExecutionContext, _: &str, _: &str) -> EscalationDecision {
        panic!("unexpected shell review")
    }

    async fn decide_file_access(
        &self,
        _: &ToolExecutionContext,
        _: &FileAccessRequest,
    ) -> EscalationDecision {
        panic!("cannot review an ambiguous path")
    }
}

fn context() -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: "windows-file-paths".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn verbatim_workspace_does_not_erase_unreviewable_file_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let display = root.to_str().unwrap();
    let dos = display.strip_prefix(r"\\?\").unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("inside.txt"), "original\n").unwrap();
    let executor = Arc::new(ToolExecutor::with_standard_tools_in(
        Arc::new(EventBus::new(128)),
        Arc::new(DirectSandbox::new_unchecked()),
        Some(root.clone()),
    ));
    executor.set_file_boundary(&SandboxBoundary::new(root.clone()));
    executor.set_shell_escalation(Arc::new(NoReview), Arc::new(DirectSandbox::new_unchecked()));
    for path in [
        "inside.txt",
        "./inside.txt",
        &format!(r"{dos}\inside.txt"),
        &format!(r"{display}\inside.txt"),
    ] {
        let result = executor
            .execute(&context(), "read", "valid", json!({"path":path}))
            .await
            .unwrap();
        assert!(result.content.contains("original"), "{result:?}");
    }
    for path in [
        "sub/../inside.txt",
        r"sub\..\inside.txt",
        &format!(r"{display}\sub\..\inside.txt"),
        &format!(r"{display}\sub/../inside.txt"),
        &format!(r"{dos}\sub\..\inside.txt"),
        r"C:inside.txt",
        r"\inside.txt",
        "/inside.txt",
        "inside.txt:extra",
        r"\\.\NUL",
        r"\\invalid.example\share\inside.txt",
        r"\\?\UNC\invalid.example\share\inside.txt",
    ] {
        let args =
            json!({"file_path":path,"sandbox_access":"unsandboxed","justification":"test refusal"});
        let result = executor
            .execute(&context(), "read", "invalid", args.clone())
            .await;
        assert!(
            matches!(&result, Err(ToolError::ExecutionDenied{reason,..}) if reason.starts_with(path)),
            "{path} {result:?}"
        );
        let prepared = executor
            .validate_call(context(), "read".into(), "prepared".into(), args)
            .unwrap();
        assert!(matches!(
            prepared.scope_approved().execute().await,
            Err(ToolError::ExecutionDenied { .. })
        ));
        let input = format!(
            "*** Begin Patch\n*** Add File: first.txt\n+first\n*** Update File: inside.txt\n*** Move to: {path}\n@@\n-original\n+modified\n*** End Patch"
        );
        let patch = json!({"input":input});
        let result = executor
            .execute(&context(), "apply_patch", "invalid", patch.clone())
            .await;
        assert!(
            matches!(&result, Err(ToolError::ExecutionDenied{reason,..}) if reason.starts_with(path)),
            "{path} {result:?}"
        );
        let prepared = executor
            .validate_call(context(), "apply_patch".into(), "prepared".into(), patch)
            .unwrap();
        assert!(matches!(
            prepared.scope_approved().execute().await,
            Err(ToolError::ExecutionDenied { .. })
        ));
        assert!(!root.join("first.txt").exists());
        assert_eq!(fs::read(root.join("inside.txt")).unwrap(), b"original\n");
    }
    executor.set_workspace_boundary(root).unwrap();
    let args = json!({"path":"sub/../inside.txt", "content":"changed"});
    assert!(matches!(
        executor.validate_call(context(), "write".into(), "recorded".into(), args),
        Err(ToolError::ExecutionDenied { .. })
    ));
}
