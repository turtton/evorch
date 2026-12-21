use std::{sync::Arc, time::Duration};

use event_bus::{EventBus, EventKind};
use sandbox::{CommandSpec, DirectSandbox};
use tools::{Tool, ToolExecutionContext, lsp::LspDiagnostics};

#[cfg(windows)]
#[path = "lsp_windows.rs"]
mod windows;

async fn within<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("LSP fixture deadline")
}

fn fixture(mode: &str) -> (tempfile::TempDir, LspDiagnostics, Arc<EventBus>) {
    fixture_with_control(mode, None)
}

fn fixture_with_control(
    mode: &str,
    control: Option<String>,
) -> (tempfile::TempDir, LspDiagnostics, Arc<EventBus>) {
    #[cfg(unix)]
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let dir = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    std::fs::write(dir.path().join("sample file.rs"), "secret document").unwrap();
    let bus = Arc::new(EventBus::new(16));
    let program =
        std::env::var("CARGO_BIN_EXE_lsp-test-server").expect("CARGO_BIN_EXE_lsp-test-server");
    #[cfg(windows)]
    let program = {
        let installed = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("Test LSP server.exe");
        std::fs::copy(program, &installed).unwrap();
        installed.into_os_string().into_string().unwrap()
    };
    let command = CommandSpec {
        program,
        args: [mode.into(), dir.path().join("pid").display().to_string()]
            .into_iter()
            .chain(control)
            .collect(),
        cwd: None,
        extra_env: vec![],
    };
    let tool = LspDiagnostics::new(
        Arc::new(DirectSandbox::new_unchecked()),
        command,
        "rust".into(),
    )
    .with_timeout(Duration::from_secs(if cfg!(windows) { 8 } else { 2 }))
    .with_event_bus(bus.clone());
    (dir, tool, bus)
}

#[tokio::test]
async fn renders_canonical_lines_when_server_publishes() {
    // Given: a real framed stdio server and an owning run/thread.
    let (dir, tool, bus) = fixture("ok");
    let mut events = bus.subscribe();
    let path = dir.path().join("sample file.rs");
    // When: opening a document through the Tool surface.
    let result = tool
        .execute_with_context(
            &ToolExecutionContext {
                run_id: "run-lsp".into(),
                thread_id: Some("thread-lsp".into()),
                call_id: Some("call-lsp".into()),
                ..Default::default()
            },
            serde_json::json!({"path":path}),
        )
        .await
        .unwrap();
    // Then: every LSP severity is rendered in agent-visible content.
    let expected = ["error", "warning", "information", "hint"]
        .iter()
        .enumerate()
        .map(|(index, label)| {
            format!(
                "{}:2:3 {label} [{}] message {}",
                path.display(),
                index + 1,
                index + 1
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content, expected);
    let EventKind::Diagnostic(event) = events.recv().await.unwrap().kind else {
        panic!("diagnostic")
    };
    assert_eq!(event.run_id.as_deref(), Some("run-lsp"));
    assert_eq!(event.thread_id.as_deref(), Some("thread-lsp"));
    assert_eq!(event.call_id.as_deref(), Some("call-lsp"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&event.detail).unwrap(),
        serde_json::json!({"file":path,"count":4,"codes":["[redacted]","[redacted]","[redacted]","[redacted]"]})
    );
    // All diagnostic emission has completed when execute returns.
    assert!(events.drain_pending_snapshot().is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pid.exit")).unwrap(),
        "graceful"
    );
}

#[tokio::test]
async fn returns_error_and_reaps_when_server_crashes_or_stalls() {
    for mode in ["crash", "hang", "malformed"] {
        // Given: a server that fails after didOpen.
        #[cfg(unix)]
        let (dir, tool, _) = fixture(mode);
        #[cfg(windows)]
        let (dir, tool, pipe) = windows::observed(mode);
        let ledger = sandbox::SpawnLedger::new();
        let tool = tool.with_ledger(ledger.clone());
        let args = serde_json::json!({"path":dir.path().join("sample file.rs")});
        let call = tool.execute(args);
        #[cfg(unix)]
        let result = within(call).await.unwrap();
        #[cfg(windows)]
        let (result, process) = within(async {
            let (result, process) = tokio::join!(call, windows::Witness::capture(pipe));
            (result.unwrap(), process)
        })
        .await;
        // Then: no panic or zombie is left, and failure reaches the agent.
        assert!(result.is_error, "{}", result.content);
        let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
        #[cfg(unix)]
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        #[cfg(windows)]
        {
            assert_eq!(process.pid, pid.parse::<u32>().unwrap());
            process.assert_exited();
        }
        within(ledger.reap_all_children()).await.unwrap();
        assert!(ledger.children().is_empty());
        assert_eq!(ledger.child_stats().reaped, 1);
    }
}

#[tokio::test]
async fn returns_empty_success_when_server_clears_diagnostics() {
    // Given: a server publishing an empty batch.
    let (dir, tool, _) = fixture("empty");
    // When: requesting diagnostics.
    let result = tool
        .execute(serde_json::json!({"path":dir.path().join("sample file.rs")}))
        .await
        .unwrap();
    // Then: clearing is a successful empty result, not a timeout.
    assert!(!result.is_error);
    assert_eq!(result.content, "");
    assert_eq!(result.detail.unwrap()["count"], 0);
}

#[tokio::test]
async fn lsp_redacts_secret_code_before_live_delivery() {
    // Given: a real LSP server placing a credential in its code field.
    let (dir, tool, bus) = fixture("secret");
    let mut events = bus.subscribe();
    // When: the tool opens the document and publishes its diagnostic.
    let result = tool
        .execute(serde_json::json!({"path":dir.path().join("sample file.rs")}))
        .await
        .unwrap();
    // Then: live detail (and completion detail) contains no server-controlled text.
    assert!(!result.is_error);
    let EventKind::Diagnostic(event) = events.recv().await.unwrap().kind else {
        panic!("diagnostic")
    };
    assert!(!event.detail.contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(!event.detail.contains("secret message"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&event.detail).unwrap()["codes"],
        serde_json::json!(["[redacted]"])
    );
    assert_eq!(
        result.detail.unwrap()["codes"],
        serde_json::json!(["[redacted]"])
    );
}

// Given: an LSP tool registered in the core's ledger and a server that never
// answers / When: the fence closes and the ledger stops and reaps what it owns /
// Then: the server was listed as a sandbox session, the call ends with an error
// and the ledger holds nothing
#[tokio::test]
async fn ledger_registers_stops_and_reaps_an_lsp_server() {
    #[cfg(unix)]
    let (dir, tool, _) = fixture("hang");
    #[cfg(windows)]
    let (dir, tool, pipe) = windows::observed("hang");
    let ledger = sandbox::SpawnLedger::new();
    let tool = tool.with_ledger(ledger.clone());
    let mut activity = ledger.watch_children();
    let path = dir.path().join("sample file.rs");
    let call = tokio::spawn(async move { tool.execute(serde_json::json!({"path":path})).await });
    within(activity.wait_for(|activity| activity.live == 1))
        .await
        .unwrap();
    #[cfg(windows)]
    let process = within(windows::Witness::capture(pipe)).await;
    let listed = ledger.children();
    assert_eq!(listed[0].kind, sandbox::ChildKind::SandboxSession);
    // The server may be stopped before it writes its own pid file.
    let leader = listed[0].leader.expect("an unreaped leader");

    ledger.close_fence();
    assert_eq!(ledger.stop_all_children(), 1);
    let result = within(call).await.unwrap().unwrap();
    within(ledger.reap_all_children()).await.unwrap();

    assert!(result.is_error, "{}", result.content);
    assert!(ledger.children().is_empty());
    assert_eq!(ledger.child_stats().reaped, 1);
    #[cfg(unix)]
    assert!(!std::path::Path::new(&format!("/proc/{leader}")).exists());
    #[cfg(windows)]
    {
        assert_eq!(process.pid, leader as u32);
        process.assert_exited();
    }
}

// Given: a closed spawn fence / When: the tool is asked for diagnostics / Then:
// no server starts and the refusal reaches the agent as an error
#[tokio::test]
async fn closed_fence_refuses_to_start_an_lsp_server() {
    let (dir, tool, _) = fixture("hang");
    let ledger = sandbox::SpawnLedger::new();
    ledger.close_fence();
    let tool = tool.with_ledger(ledger.clone());

    let result = tool
        .execute(serde_json::json!({"path":dir.path().join("sample file.rs")}))
        .await
        .unwrap();

    assert!(result.is_error, "{}", result.content);
    assert!(!dir.path().join("pid").exists(), "a server was started");
    assert_eq!(ledger.child_stats().registered, 0);
}

/// What the fake server received in `didOpen`.
fn opened(dir: &tempfile::TempDir) -> serde_json::Value {
    let text = std::fs::read(dir.path().join("pid.opened")).expect("didOpen was received");
    serde_json::from_slice(&text).unwrap()
}

fn file_uri(path: &std::path::Path) -> String {
    reqwest::Url::from_file_path(path).unwrap().to_string()
}

// Given: a file whose name needs escaping in a URI
// When: diagnostics are requested
// Then: the server is sent that file's text under the URI of the given path
#[tokio::test]
async fn did_open_carries_the_text_and_uri_of_the_given_file() {
    let (dir, tool, _) = fixture("ok");
    let path = dir.path().join("sample file.rs");

    let result = tool
        .execute(serde_json::json!({"path":path}))
        .await
        .unwrap();

    assert!(!result.is_error, "{}", result.content);
    let opened = opened(&dir);
    assert_eq!(opened["uri"], file_uri(&path));
    assert_eq!(opened["text"], "secret document");
    assert_eq!(opened["languageId"], "rust");
}

// Given: a link to a file, without any boundary
// When: diagnostics are requested for the link
// Then: the linked file's text is sent, under the link's own URI
#[cfg(unix)]
#[tokio::test]
async fn a_link_is_followed_without_a_boundary() {
    let (dir, tool, _) = fixture("ok");
    let link = dir.path().join("link.rs");
    std::os::unix::fs::symlink(dir.path().join("sample file.rs"), &link).unwrap();

    let result = tool
        .execute(serde_json::json!({"path":link}))
        .await
        .unwrap();

    assert!(!result.is_error, "{}", result.content);
    let opened = opened(&dir);
    assert_eq!(opened["uri"], file_uri(&link));
    assert_eq!(opened["text"], "secret document");
}

#[tokio::test]
async fn a_relative_path_is_refused_without_a_boundary() {
    let (dir, tool, _) = fixture("ok");
    let result = tool
        .execute(serde_json::json!({"path":"sample file.rs"}))
        .await
        .unwrap();

    assert!(result.is_error);
    assert!(!dir.path().join("pid").exists(), "a server was started");
}

// Given: a document of exactly 1 MiB, one past it, invalid UTF-8, and a directory
// When: diagnostics are requested
// Then: the first is sent whole; the others fail without a didOpen and without echoing their content
#[tokio::test]
async fn the_document_limit_and_type_are_kept() {
    let limit = 1_048_576;
    let (dir, tool, _) = fixture("ok");
    let path = dir.path().join("sample file.rs");
    std::fs::write(&path, vec![b'a'; limit]).unwrap();
    let result = tool
        .execute(serde_json::json!({"path":path}))
        .await
        .unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(opened(&dir)["text"].as_str().unwrap().len(), limit);

    for (name, bytes) in [
        ("over.rs", Some(vec![b'a'; limit + 1])),
        ("bad.rs", Some(b"not utf-8 \xff\xfe".to_vec())),
        ("directory", None),
    ] {
        let (dir, tool, _) = fixture("ok");
        let path = dir.path().join(name);
        match bytes {
            Some(bytes) => std::fs::write(&path, bytes).unwrap(),
            None => std::fs::create_dir(&path).unwrap(),
        }

        let result = tool
            .execute(serde_json::json!({"path":path}))
            .await
            .unwrap();

        assert!(result.is_error, "{name}");
        assert!(!result.content.contains("not utf-8"), "{name}");
        assert!(!dir.path().join("pid.opened").exists(), "{name}");
    }
}

fn executor_over(project: &std::path::Path, tool: LspDiagnostics) -> tools::ToolExecutor {
    let mut executor = tools::ToolExecutor::new(Arc::new(EventBus::new(16)));
    executor.register(Arc::new(tool)).unwrap();
    executor.set_file_boundary(
        &sandbox::SandboxBoundary::new(project.to_owned()).without_tool_caches(),
    );
    executor
}

async fn through(
    executor: &tools::ToolExecutor,
    path: &std::path::Path,
) -> Result<tools::ToolResult, tools::ToolError> {
    let ctx = ToolExecutionContext {
        run_id: "run-lsp".into(),
        ..Default::default()
    };
    executor
        .execute(
            &ctx,
            "lsp_diagnostics",
            "call",
            serde_json::json!({"path":path}),
        )
        .await
}

// Given: an executor with a file boundary over the project
// When: a file inside and a file outside the project are diagnosed through it
// Then: the inside file's text reaches the server; the outside one is denied before any server starts
#[tokio::test]
async fn a_bounded_run_sends_only_what_its_boundary_covers() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let hidden = outside.path().canonicalize().unwrap().join("hidden.rs");
    std::fs::write(&hidden, "outside secret").unwrap();
    let inside = root.join("inside.rs");
    std::fs::write(&inside, "inside text").unwrap();
    // The server and its records live in their own directory, apart from both files.
    let (dir, tool, _) = fixture("ok");
    let executor = executor_over(&root, tool);

    let denied = through(&executor, &hidden).await;
    assert!(
        matches!(denied, Err(tools::ToolError::ExecutionDenied { .. })),
        "{denied:?}"
    );
    assert!(!dir.path().join("pid").exists(), "a server was started");

    let result = through(&executor, &inside).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    let opened = opened(&dir);
    assert_eq!(opened["uri"], file_uri(&inside));
    assert_eq!(opened["text"], "inside text");
}

#[cfg(unix)]
#[tokio::test]
async fn a_bounded_link_to_an_allowed_read_only_file_keeps_its_uri() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let read_only = tempfile::tempdir().unwrap();
    let allowed = read_only.path().canonicalize().unwrap();
    let target = allowed.join("library.rs");
    std::fs::write(&target, "allowed library text").unwrap();
    let link = root.join("library link.rs");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let (dir, tool, _) = fixture("ok");
    let executor = executor_over(&root, tool);
    executor.set_file_boundary(
        &sandbox::SandboxBoundary::new(root)
            .read_only(allowed)
            .without_tool_caches(),
    );

    let result = through(&executor, &link).await.unwrap();

    assert!(!result.is_error, "{}", result.content);
    let opened = opened(&dir);
    assert_eq!(opened["uri"], file_uri(&link));
    assert_eq!(opened["text"], "allowed library text");
}

// Windows cannot admit a reparse point or a multiply-linked document
// from either access mode. No server may see even an allowed target.
#[cfg(windows)]
#[tokio::test]
async fn ambiguous_windows_document_names_never_start_a_server() {
    for symbolic in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let target = root.join("document.rs");
        let link = root.join("alias.rs");
        std::fs::write(&target, "never disclosed").unwrap();
        if symbolic {
            if let Err(error) = std::os::windows::fs::symlink_file(&target, &link) {
                assert_eq!(error.raw_os_error(), Some(1314), "{error}");
                continue;
            }
        } else {
            std::fs::hard_link(&target, &link).unwrap();
        }
        let (dir, tool, _) = fixture("ok");
        let ledger = sandbox::SpawnLedger::new();
        tool.set_spawn_ledger(ledger.clone());
        let result = tool
            .execute(serde_json::json!({"path":link}))
            .await
            .unwrap();
        assert!(result.is_error);
        assert!(!dir.path().join("pid").exists());
        let executor = executor_over(&root, tool).with_spawn_ledger(ledger.clone());
        let result = through(&executor, &link).await;
        assert!(
            matches!(&result, Err(tools::ToolError::ExecutionDenied { .. }))
                || result.as_ref().is_ok_and(|r| r.is_error),
            "{result:?}"
        );
        assert_eq!(ledger.child_stats().registered, 0);
        assert!(!dir.path().join("pid").exists());
        assert!(!dir.path().join("pid.opened").exists());
    }
}

#[cfg(windows)]
#[tokio::test]
async fn bounded_windows_diagnostics_accept_drive_prefixes_but_not_redirected_parents() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let parent = windows_security::installation::Directory::pin(&root).unwrap();
    let dos = parent.dos_path().unwrap();
    std::fs::create_dir(root.join("docs")).unwrap();
    let document = r"docs\確認.rs";
    std::fs::write(root.join(document), "approved text").unwrap();
    let status = std::process::Command::new(
        windows_security::system_directory()
            .unwrap()
            .join("cmd.exe"),
    )
    .current_dir(dos)
    .args(["/d", "/c", "mklink", "/j", "alias", "docs"])
    .status()
    .unwrap();
    assert!(status.success());
    let alias = root.join(r"alias\確認.rs");
    assert_eq!(std::fs::read_to_string(&alias).unwrap(), "approved text");
    for path in [root.join(document), dos.join(document)] {
        let (dir, tool, _) = fixture("ok");
        let ledger = sandbox::SpawnLedger::new();
        let executor = executor_over(&root, tool).with_spawn_ledger(ledger.clone());
        let refused = through(&executor, &alias).await;
        assert!(
            matches!(&refused, Err(tools::ToolError::ExecutionDenied { .. }))
                || refused.as_ref().is_ok_and(|result| result.is_error),
            "{refused:?}"
        );
        assert_eq!(ledger.child_stats().registered, 0);
        assert!(!dir.path().join("pid").exists());
        assert!(!dir.path().join("pid.opened").exists());
        let result = through(&executor, &path).await.unwrap();
        assert!(!result.is_error, "{}", result.content);
        let document = opened(&dir);
        assert_eq!(document["uri"], file_uri(&path));
        assert_eq!(document["text"], "approved text");
        assert_eq!(ledger.child_stats().registered, 1);
    }
}
