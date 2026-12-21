//! A real Windows stdio server, approval store, role catalog and Job.
//! Only the selected test process gets a synthetic PATH.
use event_bus::EventBus;
use runtime::{Role, mcp::*};
use sandbox::SpawnLedger;
use serde_json::json;
use std::{fs, path::Path, sync::Arc, time::Duration};
use tools::{ToolExecutionContext, ToolExecutor, mcp::transport::ShutdownReason};

const CASE: &str = "windows_mcp_uses_the_approved_native_server_and_reaps_it";
const CHILD: &str = "EVORCH_TEST_MCP_PROJECT";
const SCRIPT: &str = "steps 日本語.jsonl";

#[tokio::test]
#[ignore = "needs the mcp-test-server.exe fixture from the tools integration build"]
async fn windows_mcp_uses_the_approved_native_server_and_reaps_it() {
    if let Some(root) = std::env::var_os(CHILD) {
        exercise(Path::new(&root)).await;
        println!("Verified Windows MCP lifecycle");
        return;
    }
    let image = std::env::var_os("EVORCH_TEST_MCP_SERVER").unwrap();
    let local = std::env::var_os("LOCALAPPDATA").unwrap();
    let temp = tempfile::tempdir_in(local).unwrap();
    let root = temp.path().join("project 日本語");
    let first = root.join("first bin");
    let second = root.join("second");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir(&second).unwrap();
    fs::create_dir_all(root.join(".agents/evorch")).unwrap();
    for dir in [&first, &second, &root] {
        fs::copy(&image, dir.join("peer.exe")).unwrap();
    }
    let path = std::env::join_paths([Path::new("."), Path::new(""), &first, &second]).unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .kill_on_drop(true)
            .env(CHILD, &root)
            .env("PATH", path)
            .arg(CASE)
            .args(["--ignored", "--nocapture"])
            .output(),
    )
    .await
    .expect("native MCP exercise timed out")
    .unwrap();
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && out.contains("Verified Windows MCP lifecycle"),
        "{out}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn exercise(project: &Path) {
    let root = project.canonicalize().unwrap();
    let scope = ApprovalScope {
        canonical_root: root.clone(),
        server_id: "fixture".into(),
    };
    let ledger = SpawnLedger::new();
    let host = McpHostServices::at_config_dir_owned(
        McpCredentialBackend::Unavailable(SecretUnavailableReason::Unavailable),
        project.parent().unwrap().join("private"),
        ledger.clone(),
    );
    let gui = &host.gui;
    let config = |command: &str, cwd: &str| {
        let text = format!(
            "version=1\n[servers.fixture]\ntype='stdio'\ncommand='{command}'\ncwd='{cwd}'\nargs=['{SCRIPT}']\n"
        );
        fs::write(root.join(".agents/evorch/mcp.toml"), text).unwrap();
        config::mcp::load_project(&root).unwrap().revision
    };
    let first = root.join("first bin/peer.exe");
    let second = root.join("second/peer.exe");
    for (command, cwd) in [
        ("./peer.cmd", "."),
        ("./peer.bat", "."),
        ("peer.exe:stream", "."),
        (r"C:peer.exe", "."),
        (r"\peer.exe", "."),
        (r"\\.\NUL", "."),
        ("NUL", "."),
        ("peer", "C:relative"),
        ("peer", r"\other"),
    ] {
        let revision = config(command, cwd);
        assert!(
            gui.preview_approval(scope.clone(), revision).await.is_err(),
            "{command} in {cwd}"
        );
    }
    for (command, dir) in [("./first bin/peer", "."), (r".\peer.EXE", "./first bin")] {
        let revision = config(command, dir);
        let preview = gui.preview_approval(scope.clone(), revision).await.unwrap();
        assert_eq!(
            preview.summary.executable.unwrap(),
            first.canonicalize().unwrap()
        );
    }
    let revision = config("peer", ".");
    let request = || PrepareMcpRun {
        canonical_root: root.clone(),
        run_id: "mcp-test".into(),
        role: Role::Worker,
        cancel: CancelContext::default(),
    };
    let unapproved = host.runs.prepare_new_run(request()).await.unwrap();
    assert!(unapproved.snapshot().tools.is_empty());
    assert_eq!(
        unapproved.statuses()[0].status,
        McpServerStatus::NeedsApproval
    );
    unapproved.shutdown(ShutdownReason::Completed).await;
    let preview = gui.preview_approval(scope.clone(), revision).await.unwrap();
    assert_eq!(
        preview.summary.executable.as_deref(),
        Some(first.canonicalize().unwrap().as_path())
    );
    let approve = |preview: McpApprovalPreview| {
        gui.confirm_approval(ConfirmMcpApproval {
            preview_id: preview.id,
            scope: preview.scope,
            expected_revision: preview.source_revision,
            expected_fingerprint: preview.fingerprint,
        })
    };
    let old = preview.fingerprint;
    approve(preview).await.unwrap();
    assert_eq!(ledger.child_stats().registered, 0);
    // The config stays byte-identical. The same name now resolves to
    // another directory. The former approval must not follow the name.
    fs::rename(&first, first.with_extension("old")).unwrap();
    assert_eq!(
        gui.test_connection(scope.clone(), revision, CancelContext::default())
            .await
            .unwrap_err(),
        McpErrorKind::NeedsApproval
    );
    let preview = gui.preview_approval(scope.clone(), revision).await.unwrap();
    assert_ne!(preview.fingerprint, old);
    assert_eq!(
        preview.summary.executable.as_ref().unwrap(),
        &second.canonicalize().unwrap()
    );
    approve(preview).await.unwrap();
    assert_eq!(ledger.child_stats().registered, 0);

    let marker = format!(
        "mcp-ok-{}",
        project
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
    );
    let steps = [
        json!({"event":"reply","method":"server/discover","result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}}),
        json!({"event":"reply","method":"tools/list","result":{"resultType":"complete","tools":[{"name":"read","inputSchema":{"type":"object"}}],"ttlMs":0,"cacheScope":"private"}}),
        json!({"event":"reply","method":"tools/call","tool":"read","result":{"resultType":"complete","content":[{"type":"text","text":marker}]}}),
        json!({"event":"stdin_closed"}),
        json!({"event":"close"}),
    ];
    fs::write(
        root.join(SCRIPT),
        steps
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let lease = host.runs.prepare_new_run(request()).await.unwrap();
    assert_eq!(lease.snapshot().tools.len(), 1, "{:?}", lease.statuses());
    let frozen = serde_json::to_vec(lease.snapshot()).unwrap();
    let bus = Arc::new(EventBus::new(32));
    let executor = lease
        .register_executor(&ToolExecutor::new(bus.clone()), bus)
        .unwrap();
    let context = ToolExecutionContext {
        run_id: "mcp-test".into(),
        ..Default::default()
    };
    let call = executor
        .execute(&context, "mcp__fixture__read", "first", json!({}))
        .await
        .unwrap();
    assert!(
        !call.is_error && call.content.contains(&marker),
        "{}",
        call.content
    );
    gui.revoke_approval(scope.clone()).await.unwrap();
    let refused = executor
        .execute(&context, "mcp__fixture__read", "revoked", json!({}))
        .await
        .unwrap();
    assert!(refused.is_error);
    assert_eq!(refused.detail.unwrap()["class"], "needs_approval");
    assert_eq!(serde_json::to_vec(lease.snapshot()).unwrap(), frozen);
    lease.shutdown(ShutdownReason::ApprovalRevoked).await;
    approve(gui.preview_approval(scope.clone(), revision).await.unwrap())
        .await
        .unwrap();
    ledger.close_fence();
    assert_eq!(
        gui.test_connection(scope, revision, CancelContext::default())
            .await
            .unwrap_err(),
        McpErrorKind::Unavailable
    );
    host.shutdown().await.unwrap();
    ledger.join_workers().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(stats.registered, 1);
    assert_eq!(stats.reaped, 1);
    assert_eq!(stats.unconfirmed, 0);
}
