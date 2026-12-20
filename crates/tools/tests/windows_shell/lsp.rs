//! Constructor-injected diagnostics keep their workspace boundary and owner.
use event_bus::EventBus;
use sandbox::{
    ChildKind, CommandSpec, PlannedSandbox, SandboxBoundary, SandboxConfig, SpawnLedger,
};
use serde_json::json;
use std::{fs, io, path::Path, sync::Arc, time::Duration};
use tokio::time::timeout;
use tools::{Tool, ToolExecutionContext, ToolExecutor, lsp::LspDiagnostics};

#[tokio::test]
async fn language_server_is_ready_gated_framed_and_reaped() {
    let dir = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let project = dir.path().join("作業");
    let install = dir.path().join("tools home");
    windows_security::create_private(&project).unwrap();
    windows_security::create_private(&install).unwrap();
    let exe = install.join("文書.exe");
    io::copy(
        &mut fs::File::open(env!("CARGO_BIN_EXE_lsp-test-server")).unwrap(),
        &mut fs::File::create_new(&exe).unwrap(),
    )
    .unwrap();
    let path = project.join("sample # % 例.rs");
    fs::write(&path, "fn main() {}\n// 日本語").unwrap();
    fs::write(project.join("private-marker"), b"private project data").unwrap();
    fs::write(project.join("version.dll"), b"not a library").unwrap();
    let ledger = SpawnLedger::new();
    let policy = Arc::new(PlannedSandbox::new(
        SandboxConfig::new(project.clone()),
        ledger.clone(),
    ));
    let spec = |image: &Path, mode: &str| CommandSpec {
        program: image.to_str().unwrap().to_owned(),
        args: vec![mode.into()],
        cwd: None,
        extra_env: vec![],
    };
    let tool = |command, seconds| {
        LspDiagnostics::new(policy.clone(), command, "rust".into())
            .with_timeout(Duration::from_secs(seconds))
            .with_ledger(ledger.clone())
    };
    let args = json!({"path":path});
    let ready = tool(spec(&exe, "ok"), 10);
    assert!(ready.execute(args.clone()).await.unwrap().is_error);
    policy.initialize().unwrap();
    let bad = project.join("local.exe");
    fs::copy(&exe, &bad).unwrap();
    for command in [
        spec(&bad, "ok"),
        spec(Path::new("server.exe"), "ok"),
        CommandSpec {
            cwd: Some(project.clone()),
            ..spec(&exe, "ok")
        },
        CommandSpec {
            extra_env: vec![("OTHER".into(), "data".into())],
            ..spec(&exe, "ok")
        },
    ] {
        assert!(
            tool(command, 5)
                .execute(args.clone())
                .await
                .unwrap()
                .is_error
        );
    }
    assert_eq!(ledger.child_stats().registered, 0);
    let mut executor = ToolExecutor::new(Arc::new(EventBus::new(16)));
    executor
        .register(Arc::new(tool(spec(&exe, "ok"), 10)))
        .unwrap();
    executor.set_file_boundary(&SandboxBoundary::new(project.clone()).without_tool_caches());
    let ctx = ToolExecutionContext {
        run_id: "native-lsp".into(),
        ..Default::default()
    };
    let outside = install.join("outside.rs");
    fs::write(&outside, "outside").unwrap();
    assert!(
        executor
            .execute(&ctx, "lsp_diagnostics", "outside", json!({"path":outside}))
            .await
            .is_err()
    );
    assert_eq!(ledger.child_stats().registered, 0);
    let result = executor
        .execute(&ctx, "lsp_diagnostics", "ok", args.clone())
        .await
        .unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert!(
        result
            .content
            .contains(&format!("{}:2:3 error [1] message 1", path.display()))
    );
    let verbatim = path.canonicalize().unwrap();
    let result = ready.execute(json!({"path":verbatim})).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.starts_with(&verbatim.display().to_string()));

    for mode in ["malformed", "crash", "hang", "stall-shutdown"] {
        let call = tool(spec(&exe, mode), 2);
        let result = timeout(Duration::from_secs(15), call.execute(args.clone()))
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_error, "{mode}: {}", result.content);
        if matches!(mode, "hang" | "stall-shutdown") {
            assert!(result.content.contains("timed out"), "{}", result.content);
        }
        assert!(ledger.children().is_empty());
    }
    let mut activity = ledger.watch_children();
    let call = tool(spec(&exe, "hang"), 60);
    let request = args.clone();
    let task = tokio::spawn(async move { call.execute(request).await });
    timeout(Duration::from_secs(15), activity.wait_for(|a| a.live == 1))
        .await
        .unwrap()
        .unwrap();
    let active = ledger.children();
    assert_eq!(active[0].kind, ChildKind::SandboxSession);
    assert_eq!(active[0].label.as_deref(), Some("language-server"));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    ledger.close_fence();
    assert!(ready.execute(args).await.unwrap().is_error);
    timeout(Duration::from_secs(15), ledger.join_workers())
        .await
        .unwrap()
        .unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (7, 7, 0)
    );
    assert!(ledger.children().is_empty());
    drop(executor);
    dir.close().unwrap();
}
