use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

use base64::Engine;
use browser::agent::{CdpTarget, PageEvents, TabInfo};
use serde_json::Value;

use super::*;
use crate::network_guard::{DnsResolver, NetworkGuardError};

type DescribeBarrier = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[derive(Default)]
struct FakePage {
    calls: Mutex<Vec<String>>,
    uploaded: Mutex<Vec<Value>>,
    events: FakeEvents,
    /// AX nodes that replace the single link when set.
    nodes: Mutex<Option<Value>>,
    describe: Mutex<Option<DescribeBarrier>>,
    fail_settle: std::sync::atomic::AtomicBool,
}

struct FakeEvents(tokio::sync::watch::Sender<PageEvents>);

impl Default for FakeEvents {
    fn default() -> Self {
        Self(tokio::sync::watch::Sender::new(PageEvents::default()))
    }
}

#[async_trait::async_trait]
impl CdpTarget for FakePage {
    async fn call(&self, method: &str, params: Value) -> Result<Value, AgentError> {
        self.calls.lock().unwrap().push(method.to_owned());
        if method == "DOM.setFileInputFiles" {
            self.uploaded.lock().unwrap().push(params["files"].clone());
        }
        Ok(match method {
            "Accessibility.getFullAXTree" if self.nodes.lock().unwrap().is_some() => {
                json!({"nodes": self.nodes.lock().unwrap().clone()})
            }
            "Accessibility.getFullAXTree" => json!({"nodes": [{
                "nodeId": "1", "role": {"value": "link"}, "name": {"value": "Docs"},
                "backendDOMNodeId": 5
            }]}),
            "Runtime.evaluate" => json!({"result": {"value": "https://example.test/"}}),
            "DOM.describeNode" => {
                let describe = self.describe.lock().unwrap().take();
                if let Some((ready, release)) = describe {
                    ready.send(()).unwrap();
                    release.await.unwrap();
                }
                json!({"node": {"nodeName": "INPUT", "localName": "input", "attributes": ["type", "file"]}})
            }
            "DOMSnapshot.captureSnapshot" => json!({
                "strings": ["form", "https://forms.example.test/upload?step=2"],
                "documents": [{"frameId": 0, "documentURL": 1, "nodes": {"backendNodeId": [5]}}],
            }),
            "Page.getFrameTree" => json!({"frameTree": {
                "frame": {"id":"main", "url":"https://example.test/"},
                "childFrames": [{"frame": {"id":"form", "url":"https://forms.example.test/upload?step=2",
                    "securityOrigin":"https://forms.example.test", "loaderId":"loader"}}],
            }}),
            "DOM.getContentQuads" => json!({"quads": [[0, 0, 10, 0, 10, 10, 0, 10]]}),
            "DOM.resolveNode" => json!({"object": {"objectId": "obj-5"}}),
            "Page.getNavigationHistory" => json!({
                "currentIndex": 1,
                "entries": [{"id": 1}, {"id": 2}],
            }),
            "Page.captureScreenshot" => {
                let mut png = std::io::Cursor::new(Vec::new());
                image::RgbImage::new(3, 2)
                    .write_to(&mut png, image::ImageFormat::Png)
                    .unwrap();
                json!({"data": base64::engine::general_purpose::STANDARD.encode(png.into_inner())})
            }
            _ => json!({}),
        })
    }

    async fn navigate(&self, url: &str) -> Result<(), AgentError> {
        self.calls.lock().unwrap().push(format!("navigate {url}"));
        Ok(())
    }

    async fn settle(&self) -> Result<(), AgentError> {
        if self.fail_settle.load(std::sync::atomic::Ordering::Relaxed) {
            Err(AgentError::Navigation("fixture did not settle".into()))
        } else {
            Ok(())
        }
    }

    async fn page_events(
        &self,
    ) -> Result<Option<tokio::sync::watch::Receiver<PageEvents>>, AgentError> {
        Ok(Some(self.events.0.subscribe()))
    }
}

type OpenPage = (Arc<FakePage>, Arc<PageAgent>);

#[derive(Default)]
struct FakeProvider {
    uploads: browser::agent::UploadOwner,
    pages: tokio::sync::Mutex<HashMap<String, OpenPage>>,
    tabs: Mutex<Vec<TabInfo>>,
    news: Mutex<Vec<String>>,
}

impl FakeProvider {
    async fn calls(&self, key: &str) -> Vec<String> {
        self.pages.lock().await[key].0.calls.lock().unwrap().clone()
    }

    async fn uploaded(&self, key: &str) -> Vec<Value> {
        self.pages.lock().await[key]
            .0
            .uploaded
            .lock()
            .unwrap()
            .clone()
    }
}

#[async_trait::async_trait]
impl PageProvider for FakeProvider {
    async fn page(&self, key: &str) -> Result<Arc<PageAgent>, AgentError> {
        let mut pages = self.pages.lock().await;
        let (_, agent) = pages.entry(key.to_owned()).or_insert_with(|| {
            let page = Arc::new(FakePage::default());
            let agent = Arc::new(PageAgent::with_upload_owner(page.clone(), &self.uploads));
            (page, agent)
        });
        Ok(Arc::clone(agent))
    }

    async fn open_page(&self, key: &str) -> Option<Arc<PageAgent>> {
        self.pages
            .lock()
            .await
            .get(key)
            .map(|(_, agent)| Arc::clone(agent))
    }

    async fn close(&self, key: &str) -> bool {
        self.pages.lock().await.remove(key).is_some()
    }

    fn release(&self, _key: &str) {}

    async fn tabs(&self, _key: &str) -> Result<Vec<TabInfo>, AgentError> {
        Ok(self.tabs.lock().unwrap().clone())
    }

    async fn switch_tab(&self, key: &str, id: &str) -> Result<Arc<PageAgent>, AgentError> {
        {
            let mut tabs = self.tabs.lock().unwrap();
            if !tabs.iter().any(|tab| tab.id == id) {
                return Err(AgentError::Refused(format!("no tab {id}")));
            }
            for tab in tabs.iter_mut() {
                tab.active = tab.id == id;
            }
        }
        self.page(key).await
    }

    async fn close_tab(&self, _key: &str, id: &str) -> Result<(), AgentError> {
        let mut tabs = self.tabs.lock().unwrap();
        tabs.retain(|tab| tab.id != id);
        if let Some(first) = tabs.first_mut() {
            first.active = true;
        }
        Ok(())
    }

    fn tab_news(&self, _key: &str) -> Vec<String> {
        std::mem::take(&mut self.news.lock().unwrap())
    }
}

fn tool(provider: &Arc<FakeProvider>, name: &str) -> BrowserTool {
    browser_tools(
        provider.clone() as Arc<dyn PageProvider>,
        BrowserToolOptions {
            coordinate_actions: true,
        },
    )
    .into_iter()
    .find(|tool| tool.name() == name)
    .unwrap()
}

fn context(run_id: &str) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: run_id.into(),
        thread_id: None,
        call_id: None,
        ..Default::default()
    }
}

#[test]
fn browser_tool_schemas_compile_with_unique_names() {
    let all = BrowserToolOptions {
        coordinate_actions: true,
    };
    let tools = browser_tools(Arc::new(FakeProvider::default()), all);
    let names: Vec<_> = tools.iter().map(|tool| tool.name()).collect();
    assert_eq!(names, BROWSER_TOOL_NAMES);
    let default: Vec<_> = browser_tools(Arc::new(FakeProvider::default()), Default::default())
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    assert!(!default.iter().any(|name| name == "browser_click_at"));
    assert!(default.iter().any(|name| name == "browser_handle_dialog"));
    assert_eq!(default.len(), BROWSER_TOOL_NAMES.len() - 1);
    for tool in &tools {
        jsonschema::validator_for(&tool.schema())
            .unwrap_or_else(|error| panic!("{}: {error}", tool.name()));
        if tool.name() != "browser_upload_file" {
            assert_eq!(tool.permissions(), Permissions::network());
        }
    }
}

#[tokio::test]
async fn pages_are_per_run_and_actions_return_the_outline() {
    let provider = Arc::new(FakeProvider::default());

    let opened = tool(&provider, "browser_navigate")
        .execute_with_context(&context("run-a"), json!({"url": "http://example.test/"}))
        .await
        .unwrap();
    let stale = tool(&provider, "browser_click")
        .execute_with_context(&context("run-b"), json!({"ref": "e5"}))
        .await
        .unwrap();
    let clicked = tool(&provider, "browser_click")
        .execute_with_context(&context("run-a"), json!({"ref": "e5"}))
        .await
        .unwrap();

    assert!(!opened.is_error);
    assert!(
        opened.content.contains("- link \"Docs\" [ref=e5]"),
        "{}",
        opened.content
    );
    assert_eq!(
        provider.calls("run-a").await.first().map(String::as_str),
        Some("navigate https://example.test/")
    );
    assert!(stale.is_error, "run-b has its own page without refs");
    assert!(!clicked.is_error, "{}", clicked.content);
    assert!(
        tool(&provider, "browser_close")
            .execute_with_context(&context("run-a"), json!({}))
            .await
            .unwrap()
            .content
            .contains("closed")
    );
}

#[tokio::test]
async fn screenshots_are_image_results_and_bad_arguments_are_rejected() {
    let provider = Arc::new(FakeProvider::default());

    let shot = tool(&provider, "browser_screenshot")
        .execute_with_context(&context("run-a"), json!({}))
        .await
        .unwrap();
    let invalid = tool(&provider, "browser_click")
        .execute_with_context(&context("run-a"), json!({"selector": "#go"}))
        .await;

    assert_eq!(shot.images.len(), 1);
    assert_eq!(shot.images[0].media_type, "image/png");
    assert!(matches!(invalid, Err(ToolError::InvalidArgs { .. })));
}

struct FixedDns(Vec<IpAddr>);

#[async_trait::async_trait]
impl DnsResolver for FixedDns {
    async fn resolve(&self, _host: &str) -> Result<Vec<IpAddr>, NetworkGuardError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn guard_policy_applies_web_fetch_destination_rules() {
    let policy = |addr: &str| {
        GuardPolicy(Arc::new(NetworkGuard::with_resolver(Arc::new(FixedDns(
            vec![addr.parse().unwrap()],
        )))))
    };
    let url = |text: &str| url::Url::parse(text).unwrap();

    assert!(
        policy("203.0.113.5")
            .check(&url("https://example.test/a"))
            .await
            .is_ok()
    );
    assert!(
        policy("203.0.113.5")
            .check(&url("http://example.test/a"))
            .await
            .is_err()
    );
    assert!(
        policy("169.254.169.254")
            .check(&url("https://metadata.test/"))
            .await
            .is_err()
    );
    assert!(
        policy("203.0.113.5")
            .check(&url("ftp://example.test/"))
            .await
            .is_err()
    );
    assert_eq!(
        policy("203.0.113.5")
            .resolve("example.test", 8443, true)
            .await,
        Ok(vec!["203.0.113.5:8443".parse().unwrap()])
    );
    assert!(
        policy("203.0.113.5")
            .resolve("example.test", 80, false)
            .await
            .is_err()
    );
    assert!(
        policy("169.254.169.254")
            .resolve("metadata.test", 443, true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn click_at_presses_the_viewport_point_and_rejects_points_outside_it() {
    let provider = Arc::new(FakeProvider::default());
    let click_at = tool(&provider, "browser_click_at");

    let clicked = click_at
        .execute_with_context(&context("run-a"), json!({"x": 40, "y": 12.5}))
        .await
        .unwrap();
    let outside = click_at
        .execute_with_context(&context("run-a"), json!({"x": -1, "y": 3}))
        .await
        .unwrap();

    assert!(!clicked.is_error, "{}", clicked.content);
    assert!(
        clicked.content.contains("- link \"Docs\""),
        "{}",
        clicked.content
    );
    let calls = provider.calls("run-a").await;
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "Input.dispatchMouseEvent")
            .count(),
        3
    );
    assert!(outside.is_error);
}

#[tokio::test]
async fn page_operations_return_the_outline_and_dialogs_are_listed() {
    let provider = Arc::new(FakeProvider::default());
    let run = |name: &str, args: Value| {
        let tool = tool(&provider, name);
        async move {
            tool.execute_with_context(&context("run-a"), args)
                .await
                .unwrap()
        }
    };
    run("browser_snapshot", json!({})).await;

    let back = run("browser_navigate_back", json!({})).await;
    let forward = run("browser_navigate_forward", json!({})).await;
    run("browser_snapshot", json!({})).await;
    let hover = run("browser_hover", json!({"ref": "e5"})).await;
    let selected = run(
        "browser_select_option",
        json!({"ref": "e5", "values": ["Large"]}),
    )
    .await;
    let armed = run("browser_handle_dialog", json!({"accept": true})).await;
    let page = provider.page("run-a").await.unwrap();
    let answer = page.on_dialog(browser::agent::DialogKind::Confirm, None);
    let listed = run("browser_snapshot", json!({})).await;
    let invalid = tool(&provider, "browser_select_option")
        .execute_with_context(&context("run-a"), json!({"ref": "e5", "value": "Large"}))
        .await;

    for result in [&back, &hover, &selected] {
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            result.detail.as_ref().unwrap()["shown"],
            "unchanged",
            "{}",
            result.content
        );
    }
    assert!(forward.is_error, "the fake history has no next page");
    assert!(
        armed.content.contains("will be accepted"),
        "{}",
        armed.content
    );
    assert!(answer.accept);
    assert!(
        listed.content.contains("Dialogs:\n- confirm (accepted)\n"),
        "{}",
        listed.content
    );
    assert_eq!(
        listed.detail.as_ref().unwrap()["dialogs"][0],
        "confirm (accepted)"
    );
    assert!(matches!(invalid, Err(ToolError::InvalidArgs { .. })));
    let calls = provider.calls("run-a").await;
    for method in [
        "Page.navigateToHistoryEntry",
        "Runtime.callFunctionOn",
        "Input.dispatchMouseEvent",
    ] {
        assert!(
            calls.iter().any(|call| call == method),
            "{method}: {calls:?}"
        );
    }
}

fn upload_executor(
    provider: Arc<FakeProvider>,
    boundary: &sandbox::SandboxBoundary,
    base: &std::path::Path,
) -> crate::ToolExecutor {
    let mut executor = crate::ToolExecutor::new(Arc::new(event_bus::EventBus::new(64)))
        .with_policy(sandbox::ApprovalPolicy::allow_all())
        .with_browser_provider(provider, BrowserToolOptions::default());
    executor.set_file_boundary(boundary);
    executor.upload_base = Some(base.to_owned());
    executor
}

async fn execute_upload(
    executor: &crate::ToolExecutor,
    paths: Value,
) -> Result<ToolResult, ToolError> {
    executor
        .execute(
            &context("run-a"),
            "browser_upload_file",
            "upload",
            json!({"ref":"e5","paths":paths}),
        )
        .await
}

fn assert_no_copies(base: &std::path::Path) {
    for parent in std::fs::read_dir(base).unwrap() {
        assert_eq!(
            std::fs::read_dir(parent.unwrap().path()).unwrap().count(),
            0
        );
    }
}

#[tokio::test]
async fn uploads_preserve_name_order_bytes_and_lifetime_and_refuse_non_files() {
    use std::path::Path;
    let dir = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let contents = b"quarterly numbers\xff";
    let name = "定例 レポート.txt";
    let report = root.join(name);
    std::fs::write(&report, contents).unwrap();
    std::fs::create_dir(root.join("other")).unwrap();
    let other = root.join("other").join(name);
    std::fs::write(&other, b"").unwrap();
    #[cfg(unix)]
    let first = {
        let link = root.join("latest.txt");
        std::os::unix::fs::symlink(&report, &link).unwrap();
        link
    };
    #[cfg(windows)]
    let first = report.clone();
    let credential = root.join("id_ed25519");
    std::fs::write(
        &credential,
        ["-----BEGIN", "OPENSSH PRIVATE KEY-----\n"].join(" "),
    )
    .unwrap();
    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let boundary = sandbox::SandboxBoundary::new(root.clone());
    let executor = upload_executor(provider.clone(), &boundary, base.path());

    let direct = tool(&provider, "browser_upload_file")
        .execute_with_context(&context("run-a"), json!({"ref":"e5","paths":[report]}))
        .await
        .unwrap();
    assert!(direct.is_error && direct.content.contains("needs the run's sandbox boundary"));
    let partial = execute_upload(&executor, json!([report, credential]))
        .await
        .unwrap();
    assert!(
        partial.is_error && partial.content.contains("private-key-block"),
        "{}",
        partial.content
    );
    let directory = execute_upload(&executor, json!([root])).await.unwrap();
    assert!(
        directory.is_error && directory.content.contains("not a regular file"),
        "{}",
        directory.content
    );
    assert!(
        execute_upload(&executor, json!([root.join("absent.txt")]))
            .await
            .is_err()
    );
    assert!(provider.uploaded("run-a").await.is_empty());
    assert_no_copies(base.path());

    let result = execute_upload(&executor, json!([first, other, report]))
        .await
        .unwrap();
    assert!(!result.is_error, "{}", result.content);
    let another = execute_upload(&executor, json!([report])).await.unwrap();
    assert!(!another.is_error, "{}", another.content);
    std::fs::write(&report, "a later edit").unwrap();
    let uploaded = provider.uploaded("run-a").await;
    let first_paths = uploaded[0].as_array().unwrap();
    assert_eq!(first_paths.len(), 3);
    let mut parents = std::collections::BTreeSet::new();
    for (value, expected) in first_paths.iter().zip([contents.as_slice(), b"", contents]) {
        let staged = Path::new(value.as_str().unwrap());
        assert_ne!(staged, report);
        assert_ne!(staged, other);
        assert_eq!(staged.file_name().unwrap(), name);
        assert_eq!(std::fs::read(staged).unwrap(), expected);
        assert!(parents.insert(staged.parent().unwrap()));
        assert!(!result.content.contains(staged.to_str().unwrap()));
    }
    provider.uploads.confirmed_reap();
    assert_no_copies(base.path());
}

#[tokio::test]
async fn upload_review_names_the_receiving_site_and_workspace_relative_files() {
    let dir = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/report.txt"), "quarterly numbers").unwrap();
    let elsewhere = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(elsewhere.path(), "1234").unwrap();
    let provider = Arc::new(FakeProvider::default());
    let args = json!({"ref": "e5", "paths": [root.join("docs/report.txt"), elsewhere.path()]});
    let boundary = sandbox::SandboxBoundary::new(root.clone()).read_only(elsewhere.path());
    let executor = upload_executor(provider.clone(), &boundary, base.path());

    let before_page = executor
        .browser_upload_review("run-a", "upload", &args)
        .await;
    tool(&provider, "browser_snapshot")
        .execute_with_context(&context("run-a"), json!({}))
        .await
        .unwrap();
    let (facts, approval) = executor
        .browser_upload_review("run-a", "upload", &args)
        .await
        .unwrap();

    assert!(before_page.unwrap_err().contains("no browser page is open"));
    assert_eq!(
        facts,
        json!({
            "form_origin": "https://forms.example.test",
            "form_url": "https://forms.example.test/upload?step=2",
            "page_url": "https://example.test/",
            "files": [
                {"path": "docs/report.txt", "bytes": 17},
                {"path": elsewhere.path().canonicalize().unwrap(), "bytes": 4},
            ],
        })
    );
    assert!(
        !provider
            .calls("run-a")
            .await
            .iter()
            .any(|call| call == "DOM.setFileInputFiles"),
        "reviewing never uploads"
    );
    drop(approval);
    assert_no_copies(base.path());
}

#[tokio::test]
async fn reviewed_upload_is_scoped_to_one_call_and_cannot_be_reused() {
    let work = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let input = work.path().join("report.txt");
    let second = work.path().join("notes.txt");
    std::fs::write(&input, "reviewed").unwrap();
    std::fs::write(&second, "other").unwrap();
    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let executor = upload_executor(
        provider.clone(),
        &sandbox::SandboxBoundary::new(work.path().to_owned()),
        base.path(),
    );
    let args = json!({"ref":"e5","paths":[input]});
    let (_, approval) = executor
        .browser_upload_review("run-a", "right-call", &args)
        .await
        .unwrap();
    let ctx = ToolExecutionContext {
        browser_upload_approval: Some(Arc::new(approval)),
        ..context("run-a")
    };
    let call = |call, args| executor.execute(&ctx, "browser_upload_file", call, args);
    assert!(call("wrong-call", args.clone()).await.is_err());
    assert!(
        call("right-call", json!({"ref":"e5","paths":[second]}))
            .await
            .is_err()
    );
    assert!(provider.uploaded("run-a").await.is_empty());
    std::fs::remove_file(&input).unwrap();
    assert!(!call("right-call", args.clone()).await.unwrap().is_error);
    assert!(call("right-call", args).await.unwrap().is_error);
    let uploads = provider.uploaded("run-a").await;
    assert_eq!(uploads.len(), 1);
    assert_eq!(
        std::fs::read(uploads[0][0].as_str().unwrap()).unwrap(),
        b"reviewed"
    );
    provider.uploads.confirmed_reap();
    assert_no_copies(base.path());
}

#[tokio::test]
async fn review_does_not_keep_a_revoked_file_grant_or_a_replaced_page() {
    use sandbox::{LivePaths, PathAccess, SandboxBoundary};
    let work = tempfile::tempdir().unwrap();
    let inputs = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let input = inputs.path().join("report.txt");
    std::fs::write(&input, "reviewed").unwrap();
    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let grants = vec![inputs.path().to_owned()];
    let live = LivePaths::new(grants.clone());
    let executor = upload_executor(
        provider.clone(),
        &SandboxBoundary::new(work.path().to_owned())
            .with_allowed(live.clone(), PathAccess::ReadOnly),
        base.path(),
    );
    let args = json!({"ref":"e5","paths":[input]});
    for replacement in [false, true] {
        let (_, approval) = executor
            .browser_upload_review("run-a", "upload", &args)
            .await
            .unwrap();
        let ctx = ToolExecutionContext {
            browser_upload_approval: Some(Arc::new(approval)),
            ..context("run-a")
        };
        if replacement {
            assert!(provider.close("run-a").await);
            provider
                .page("run-a")
                .await
                .unwrap()
                .snapshot()
                .await
                .unwrap();
        } else {
            live.set(Vec::new());
        }
        let result = executor
            .execute(&ctx, "browser_upload_file", "upload", args.clone())
            .await;
        if replacement {
            assert!(result.unwrap().content.contains("upload page changed"));
        } else {
            assert!(result.is_err());
        }
        assert!(provider.uploaded("run-a").await.is_empty());
        drop(ctx);
        assert_no_copies(base.path());
        live.set(grants.clone());
    }
}

#[tokio::test]
async fn executor_upload_refuses_a_target_removed_before_open() {
    let work = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let input = work.path().canonicalize().unwrap().join("report.txt");
    std::fs::write(&input, "approved").unwrap();
    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let executor = upload_executor(
        provider.clone(),
        &sandbox::SandboxBoundary::new(work.path().to_owned()),
        base.path(),
    );
    let remove = input.clone();
    let _guard = crate::file_scope::before_open(move |path| {
        if path == remove {
            std::fs::remove_file(path).unwrap();
        }
    });
    let result = execute_upload(&executor, json!([input])).await.unwrap();
    assert!(result.is_error);
    assert!(!input.exists(), "the open hook ran on the caller's task");
    assert!(provider.uploaded("run-a").await.is_empty());
    assert_no_copies(base.path());
}

#[tokio::test(flavor = "current_thread")]
#[cfg(unix)]
async fn executor_upload_refuses_a_file_swapped_for_outside_symlink_before_open() {
    let work = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let input = work.path().canonicalize().unwrap().join("report.txt");
    let moved = input.with_extension("moved");
    let secret = outside.path().join("secret.txt");
    std::fs::write(&input, "approved").unwrap();
    std::fs::write(&secret, "outside-secret-marker").unwrap();

    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let executor = upload_executor(
        provider.clone(),
        &sandbox::SandboxBoundary::new(work.path().to_owned()),
        base.path(),
    );
    let hook_reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reached = hook_reached.clone();
    let selected = input.clone();
    let target = secret.clone();
    let mut swapped = false;
    let _guard = crate::file_scope::before_open(move |path| {
        if !swapped && path == selected {
            swapped = true;
            reached.store(true, std::sync::atomic::Ordering::SeqCst);
            std::fs::rename(&selected, &moved).unwrap();
            std::os::unix::fs::symlink(&target, &selected).unwrap();
        }
    });

    let result = execute_upload(&executor, json!([input])).await.unwrap();

    assert!(result.is_error, "{}", result.content);
    assert!(
        !result.content.contains("outside-secret-marker"),
        "{}",
        result.content
    );
    assert!(
        hook_reached.load(std::sync::atomic::Ordering::SeqCst),
        "the before_open hook was not reached"
    );
    assert!(provider.uploaded("run-a").await.is_empty());
    assert_no_copies(base.path());
}

#[tokio::test(flavor = "current_thread")]
#[cfg(unix)]
async fn executor_upload_refuses_a_directory_swapped_for_outside_symlink_before_open() {
    let work = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let input_dir = work.path().canonicalize().unwrap().join("dir");
    let moved_dir = input_dir.with_extension("moved");
    let input = input_dir.join("report.txt");
    let secret_dir = outside.path().join("dir");
    let secret = secret_dir.join("report.txt");
    std::fs::create_dir(&input_dir).unwrap();
    std::fs::create_dir(&secret_dir).unwrap();
    std::fs::write(&input, "approved").unwrap();
    std::fs::write(&secret, "outside-secret-marker").unwrap();

    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let executor = upload_executor(
        provider.clone(),
        &sandbox::SandboxBoundary::new(work.path().to_owned()),
        base.path(),
    );
    let hook_reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reached = hook_reached.clone();
    let selected_dir = input_dir.clone();
    let target_dir = secret_dir.clone();
    let mut swapped = false;
    let _guard = crate::file_scope::before_open(move |path| {
        if !swapped && path == selected_dir {
            swapped = true;
            reached.store(true, std::sync::atomic::Ordering::SeqCst);
            std::fs::rename(&selected_dir, &moved_dir).unwrap();
            std::os::unix::fs::symlink(&target_dir, &selected_dir).unwrap();
        }
    });

    let result = execute_upload(&executor, json!([input])).await.unwrap();

    assert!(result.is_error, "{}", result.content);
    assert!(
        !result.content.contains("outside-secret-marker"),
        "{}",
        result.content
    );
    assert!(
        hook_reached.load(std::sync::atomic::Ordering::SeqCst),
        "the before_open hook was not reached"
    );
    assert!(provider.uploaded("run-a").await.is_empty());
    assert_no_copies(base.path());
}

#[tokio::test]
async fn upload_size_limit_accepts_exactly_32_mib() {
    let work = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let input = work.path().join("report.txt");
    let file = std::fs::File::create(&input).unwrap();
    let limit = 32 * 1024 * 1024;
    file.set_len(limit).unwrap();
    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let executor = upload_executor(
        provider.clone(),
        &sandbox::SandboxBoundary::new(work.path().to_owned()),
        base.path(),
    );
    let result = execute_upload(&executor, json!([input])).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    let uploads = provider.uploaded("run-a").await;
    assert_eq!(
        std::fs::metadata(uploads[0][0].as_str().unwrap())
            .unwrap()
            .len(),
        limit
    );
    file.set_len(limit + 1).unwrap();
    let denied = execute_upload(&executor, json!([input])).await.unwrap();
    assert!(
        denied.is_error
            && denied
                .content
                .contains("over the 33554432-byte upload limit")
    );
    assert_eq!(provider.uploaded("run-a").await.len(), 1);
    provider.uploads.confirmed_reap();
    assert_no_copies(base.path());
}

#[tokio::test]
async fn upload_refuses_staging_exposure_before_and_after_copying() {
    use sandbox::{LivePaths, PathAccess, SandboxBoundary};
    let input = tempfile::NamedTempFile::new().unwrap();
    let root = input.path().parent().unwrap().canonicalize().unwrap();
    let base = tempfile::tempdir().unwrap();
    // Mount only the input file, so neither the workspace nor RO region covers
    // the independent staging fixture.
    let work = tempfile::tempdir().unwrap();
    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let normal = SandboxBoundary::new(work.path().to_owned()).read_only(input.path());
    let args = json!([root.join(input.path().file_name().unwrap())]);
    let executor = upload_executor(
        provider.clone(),
        &normal.clone().read_write(base.path()),
        base.path(),
    );
    assert!(
        execute_upload(&executor, args.clone())
            .await
            .unwrap()
            .is_error
    );
    assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);

    let live = LivePaths::new(vec![base.path().to_owned()]);
    let executor = upload_executor(
        provider.clone(),
        &normal.with_allowed(live.clone(), PathAccess::ReadOnly),
        base.path(),
    );
    assert!(
        execute_upload(&executor, args.clone())
            .await
            .unwrap()
            .is_error
    );
    assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
    live.set(Vec::new());

    let fake = provider.pages.lock().await["run-a"].0.clone();
    let (ready, checking) = tokio::sync::oneshot::channel();
    let (resume, release) = tokio::sync::oneshot::channel();
    *fake.describe.lock().unwrap() = Some((ready, release));
    let work = execute_upload(&executor, args);
    tokio::pin!(work);
    tokio::select! {
        result = &mut work => panic!("upload finished before checking the input: {result:?}"),
        status = checking => status.unwrap(),
    }
    live.set(vec![base.path().to_owned()]);
    resume.send(()).unwrap();
    assert!(work.await.unwrap().is_error);
    assert!(provider.uploaded("run-a").await.is_empty());
    assert_no_copies(base.path());
}

#[tokio::test]
async fn upload_before_dispatch_cancel_drops_staging_but_settle_failure_does_not() {
    let work = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let input = work.path().join("report.txt");
    std::fs::write(&input, "approved bytes").unwrap();
    let provider = Arc::new(FakeProvider::default());
    provider
        .page("run-a")
        .await
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let fake = provider.pages.lock().await["run-a"].0.clone();
    let executor = upload_executor(
        provider.clone(),
        &sandbox::SandboxBoundary::new(work.path().to_owned()),
        base.path(),
    );
    let args = json!([input]);

    let (ready, checking) = tokio::sync::oneshot::channel();
    let (_resume, release) = tokio::sync::oneshot::channel();
    *fake.describe.lock().unwrap() = Some((ready, release));
    {
        let call = execute_upload(&executor, args.clone());
        tokio::pin!(call);
        tokio::select! {
            result = &mut call => panic!("upload finished before checking the input: {result:?}"),
            status = checking => status.unwrap(),
        }
    }
    assert!(provider.uploaded("run-a").await.is_empty());
    assert_no_copies(base.path());

    fake.fail_settle
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let result = execute_upload(&executor, args).await.unwrap();
    assert!(result.is_error && result.content.contains("did not settle"));
    let sent = provider.uploaded("run-a").await;
    assert_eq!(
        std::fs::read(sent[0][0].as_str().unwrap()).unwrap(),
        b"approved bytes"
    );
    provider.uploads.confirmed_reap();
    assert_no_copies(base.path());

    let result = execute_upload(&executor, json!([input])).await.unwrap();
    assert!(result.is_error && result.content.contains("no active browser owner"));
    assert_eq!(provider.uploaded("run-a").await.len(), 1);
    assert_no_copies(base.path());
}

#[tokio::test]
async fn tab_tools_list_switch_and_close_and_outlines_report_new_tabs() {
    // Given: a run with a page whose click opened a second tab
    let provider = Arc::new(FakeProvider::default());
    let tab = |id: &str, active: bool, opener: Option<&str>| TabInfo {
        id: id.into(),
        url: format!("https://example.test/{id}"),
        title: format!("Page {id}"),
        active,
        opener: opener.map(Into::into),
    };
    *provider.tabs.lock().unwrap() = vec![tab("t1", true, None), tab("t2", false, Some("t1"))];
    provider
        .news
        .lock()
        .unwrap()
        .push("t2 opened from t1; browser_switch_tab moves to it".into());
    let run = |name: &str, args: Value| {
        let tool = tool(&provider, name);
        async move { tool.execute_with_context(&context("run-a"), args).await }
    };

    // When: the agent reads the outline, lists, switches and closes tabs
    let clicked = run("browser_snapshot", json!({})).await.unwrap();
    let listed = run("browser_tabs", json!({})).await.unwrap();
    let switched = run("browser_switch_tab", json!({"tab": "t2"}))
        .await
        .unwrap();
    let missing = run("browser_switch_tab", json!({"tab": "t9"}))
        .await
        .unwrap();
    let closed = run("browser_close_tab", json!({"tab": "t2"}))
        .await
        .unwrap();
    let invalid = run("browser_close_tab", json!({})).await.unwrap();

    // Then: the news shows once, and each tool reports the run's tabs
    assert!(
        clicked
            .content
            .contains("Tabs:\n- t2 opened from t1; browser_switch_tab moves to it\n"),
        "{}",
        clicked.content
    );
    assert_eq!(
        clicked.detail.as_ref().unwrap()["tabs"][0],
        "t2 opened from t1; browser_switch_tab moves to it"
    );
    assert_eq!(
        listed.content,
        "- t1 (active) https://example.test/t1 \"Page t1\"\n\
         - t2 https://example.test/t2 \"Page t2\", opened from t1\n"
    );
    assert_eq!(listed.detail.as_ref().unwrap()["tabs"][1]["opener"], "t1");
    assert!(!switched.is_error, "{}", switched.content);
    assert!(
        switched.content.contains("- link \"Docs\""),
        "{}",
        switched.content
    );
    assert!(!switched.content.contains("Tabs:"), "{}", switched.content);
    assert!(missing.is_error);
    assert!(missing.content.contains("no tab t9"), "{}", missing.content);
    assert_eq!(
        closed.content,
        "Closed t2.\n- t1 (active) https://example.test/t1 \"Page t1\"\n"
    );
    assert!(invalid.is_error);
    assert!(
        invalid.content.contains("missing tab"),
        "{}",
        invalid.content
    );
}

#[tokio::test(start_paused = true)]
async fn waits_return_the_outline_and_giving_up_is_an_error_result() {
    // Given: a page that shows "Docs" and has a request in flight that
    // never ends (time is virtual here).
    let provider = Arc::new(FakeProvider::default());
    let run = |args: Value| {
        let tool = tool(&provider, "browser_wait_for");
        async move {
            tool.execute_with_context(&context("run-a"), args)
                .await
                .unwrap()
        }
    };
    provider.page("run-a").await.unwrap();
    provider.pages.lock().await["run-a"]
        .0
        .events
        .0
        .send_modify(|seen| seen.requests = 1);

    // When: the agent waits for what is there, for the network, and for nothing.
    let shown = run(json!({"text": "Docs"})).await;
    let quiet = run(json!({"network_idle": true})).await;
    let nothing = run(json!({})).await;

    // Then: a met wait returns the outline; one that gave up says why.
    assert!(!shown.is_error, "{}", shown.content);
    assert!(
        shown
            .content
            .starts_with("Done waiting after 0 page events.\nURL: "),
        "{}",
        shown.content
    );
    assert_eq!(shown.detail.as_ref().unwrap()["wait"]["checks"], 1);
    assert!(quiet.is_error);
    assert!(
        quiet.content.starts_with(
            "Gave up after 30 seconds and 0 page events, still waiting for no request in flight (1 now)."
        ),
        "{}",
        quiet.content
    );
    assert!(
        quiet.content.contains("has not changed"),
        "{}",
        quiet.content
    );
    assert_eq!(quiet.detail.as_ref().unwrap()["wait"]["met"], false);
    assert!(nothing.is_error);
    assert!(
        nothing.content.contains("name something to wait for"),
        "{}",
        nothing.content
    );
}

/// A list of ten links (e2 to e11) under the page (e1), plus `extra`.
fn links(extra: &[Value]) -> Value {
    let mut nodes = vec![json!({
        "nodeId": "1", "role": {"value": "RootWebArea"}, "name": {"value": "Shop"},
        "backendDOMNodeId": 1,
        "childIds": (2..12).map(|id| id.to_string()).chain(extra.iter().map(|node| node["nodeId"].as_str().unwrap().to_owned())).collect::<Vec<_>>(),
    })];
    nodes.extend((2..12).map(|id| {
        json!({
            "nodeId": id.to_string(), "parentId": "1", "role": {"value": "link"},
            "name": {"value": format!("Item {id}")}, "backendDOMNodeId": id,
        })
    }));
    nodes.extend(extra.iter().cloned());
    Value::Array(nodes)
}

#[tokio::test]
async fn actions_return_what_changed_and_snapshots_can_show_part_of_the_page() {
    // Given: a page of ten links, read once by navigating to it.
    let provider = Arc::new(FakeProvider::default());
    provider.page("run-a").await.unwrap();
    let fake = Arc::clone(&provider.pages.lock().await["run-a"].0);
    *fake.nodes.lock().unwrap() = Some(links(&[]));
    let run = |name: &str, args: Value| {
        let tool = tool(&provider, name);
        async move {
            tool.execute_with_context(&context("run-a"), args)
                .await
                .unwrap()
        }
    };
    let opened = run("browser_navigate", json!({"url": "https://example.test/"})).await;

    // When: a click adds a button, another click uses an earlier ref, and
    // the agent looks at parts of the page.
    *fake.nodes.lock().unwrap() = Some(links(&[json!({
        "nodeId": "20", "parentId": "1", "role": {"value": "button"},
        "name": {"value": "Buy"}, "backendDOMNodeId": 20,
    })]));
    let clicked = run("browser_click", json!({"ref": "e3"})).await;
    let again = run("browser_click", json!({"ref": "e4"})).await;
    let top = run("browser_snapshot", json!({"depth": 0})).await;
    let item = run("browser_snapshot", json!({"ref": "e5"})).await;
    let gone = run("browser_snapshot", json!({"ref": "e99"})).await;

    // Then: the whole page came after navigating, then only what changed,
    // and every ref of the page kept working.
    assert_eq!(opened.detail.as_ref().unwrap()["shown"], "full");
    assert!(opened.content.contains("- link \"Item 11\" [ref=e11]"));
    assert_eq!(
        clicked.content,
        "URL: https://example.test/\n\
         Changes since the outline was last read (+ added, - removed, ~ changed); refs not listed here still work:\n\
         \x20 - RootWebArea \"Shop\" [ref=e1]\n\
         +   - button \"Buy\" [ref=e20]\n"
    );
    assert_eq!(again.detail.as_ref().unwrap()["shown"], "unchanged");
    assert!(!again.is_error, "{}", again.content);
    assert_eq!(
        top.content,
        "URL: https://example.test/\n- RootWebArea \"Shop\" [ref=e1]\n  - … 11 more lines deeper; pass the ref above to browser_snapshot\n"
    );
    assert_eq!(
        item.content,
        "URL: https://example.test/\n- link \"Item 5\" [ref=e5]\n"
    );
    assert!(gone.is_error);
    assert!(gone.content.contains("unknown ref e99"), "{}", gone.content);
}

/// A credential after a tab: detected as the page text is, but once quoted
/// the escape `\t` puts a letter in front of it and it no longer is. The
/// pieces join at run time. Returns the page text and the credential.
fn credential() -> (String, String) {
    let sample = ["gh", "p_", &"c".repeat(36)].concat();
    (format!("note\t{sample}"), sample)
}

#[test]
fn credential_fixture_is_detected_decoded_and_once_quoted() {
    let (pem, _) = credential();
    let redactor = secret_guard::SecretRedactor::from_env();
    let decoded = redactor.detect(&pem).is_some();
    let quoted = redactor.detect(&format!("{pem:?}")).is_some();
    assert!(decoded, "fixture is not detected");
    assert!(quoted, "once-quoted fixture is not detected");
}

#[tokio::test]
async fn outline_names_and_values_are_redacted_before_quoting() {
    // Given: a page whose button name and textbox value hold a credential.
    let (pem, body) = credential();
    let provider = Arc::new(FakeProvider::default());
    provider.page("run-a").await.unwrap();
    let fake = Arc::clone(&provider.pages.lock().await["run-a"].0);
    *fake.nodes.lock().unwrap() = Some(links(&[
        json!({
            "nodeId": "20", "parentId": "1", "role": {"value": "button"},
            "name": {"value": pem}, "backendDOMNodeId": 20,
        }),
        json!({
            "nodeId": "21", "parentId": "1", "role": {"value": "textbox"},
            "name": {"value": "Key"}, "value": {"value": pem}, "backendDOMNodeId": 21,
        }),
    ]));
    let run = |name: &str, args: Value| {
        let tool = tool(&provider, name);
        async move {
            tool.execute_with_context(&context("run-a"), args)
                .await
                .unwrap()
        }
    };

    // When: the agent reads the page, then a part of it.
    let full = run("browser_snapshot", json!({})).await;
    let part = run("browser_snapshot", json!({"ref": "e21"})).await;

    // Then: the results are redacted, flagged, and keep the rest of the line.
    for result in [&full, &part] {
        let leaked = result.content.contains(&body)
            || result.detail.as_ref().unwrap().to_string().contains(&body);
        assert!(!leaked, "credential reached the outline");
        assert!(result.has_agent_redactions(), "missing producer flag");
    }
    assert!(
        full.content.contains("- textbox "),
        "outline lost the element"
    );
    assert!(full.content.contains("[ref=e21]"), "outline lost the ref");
    assert!(
        full.content.contains("- link \"Item 11\" [ref=e11]"),
        "outline lost another line"
    );
    let prepared = full.prepare_for_agent();
    assert!(!prepared.content.contains(&body));
    assert!(prepared.has_agent_redactions());
}

#[tokio::test]
async fn changed_credentials_still_count_as_changes_and_stay_hidden() {
    // Given: a page whose button text is read, then replaced by another
    // credential that looks the same once redacted.
    let (pem, body) = credential();
    let second = ["gh", "p_", &"d".repeat(36)].concat();
    let other = format!("note\t{second}");
    let button = |name: &str| {
        json!({
            "nodeId": "20", "parentId": "1", "role": {"value": "button"},
            "name": {"value": name}, "backendDOMNodeId": 20,
        })
    };
    let provider = Arc::new(FakeProvider::default());
    provider.page("run-a").await.unwrap();
    let fake = Arc::clone(&provider.pages.lock().await["run-a"].0);
    *fake.nodes.lock().unwrap() = Some(links(&[button(&pem)]));
    let run = |name: &str, args: Value| {
        let tool = tool(&provider, name);
        async move {
            tool.execute_with_context(&context("run-a"), args)
                .await
                .unwrap()
        }
    };
    run("browser_snapshot", json!({})).await;

    // When: the page changes and the agent reads what changed.
    *fake.nodes.lock().unwrap() = Some(links(&[button(&other)]));
    let changed = run("browser_click", json!({"ref": "e3"})).await;
    let unchanged = run("browser_click", json!({"ref": "e3"})).await;

    // Then: the change is reported without the old or the new credential.
    assert!(
        changed.detail.as_ref().unwrap()["shown"] == "changes",
        "the change was not reported as a change"
    );
    let leaked = changed.content.contains(&body) || changed.content.contains(&second);
    assert!(!leaked, "credential reached the change list");
    assert!(changed.has_agent_redactions(), "missing producer flag");
    assert!(
        unchanged.detail.as_ref().unwrap()["shown"] == "unchanged",
        "the repeat was not reported as unchanged"
    );
    assert!(!unchanged.has_agent_redactions());
}

#[tokio::test]
async fn pages_without_credentials_carry_no_redaction_flag() {
    let provider = Arc::new(FakeProvider::default());
    let tool = tool(&provider, "browser_snapshot");

    let result = tool
        .execute_with_context(&context("run-a"), json!({}))
        .await
        .unwrap();

    assert!(
        result.content == "URL: https://example.test/\n- link \"Docs\" [ref=e5]\n",
        "the plain outline changed"
    );
    assert!(!result.has_agent_redactions());
    assert!(!result.agent_body_omitted());
}

#[tokio::test]
async fn tab_titles_are_redacted_in_the_listing_and_the_detail() {
    // Given: a tab whose title is a credential and one with a plain title.
    let (pem, body) = credential();
    let provider = Arc::new(FakeProvider::default());
    *provider.tabs.lock().unwrap() = vec![
        TabInfo {
            id: "t1".into(),
            url: "https://example.test/a".into(),
            title: pem,
            active: true,
            opener: None,
        },
        TabInfo {
            id: "t2".into(),
            url: "https://example.test/b".into(),
            title: "Plain".into(),
            active: false,
            opener: Some("t1".into()),
        },
    ];

    // When: the agent lists the tabs.
    let listed = tool(&provider, "browser_tabs")
        .execute_with_context(&context("run-a"), json!({}))
        .await
        .unwrap();

    // Then: the credential is in neither place, and the flag is set.
    let detail = listed.detail.as_ref().unwrap();
    let leaked = listed.content.contains(&body) || detail.to_string().contains(&body);
    assert!(!leaked, "credential reached the tab list");
    assert!(listed.has_agent_redactions(), "missing producer flag");
    assert!(
        listed
            .content
            .contains("t2 https://example.test/b \"Plain\", opened from t1"),
        "the plain tab line changed"
    );
    assert!(
        detail["tabs"][1]["title"] == "Plain",
        "the plain title changed"
    );
}

#[tokio::test]
async fn dialog_page_text_and_answers_are_omitted_from_notifications() {
    let (pem, _) = credential();
    let provider = Arc::new(FakeProvider::default());
    let page = provider.page("run-a").await.unwrap();

    page.answer_next_dialog(DialogAnswer {
        accept: true,
        prompt_text: None,
    });
    let answer = page.on_dialog(browser::agent::DialogKind::Prompt, Some(&pem));
    page.on_dialog(browser::agent::DialogKind::Alert, None);
    let listed = tool(&provider, "browser_snapshot")
        .execute_with_context(&context("run-a"), json!({}))
        .await
        .unwrap();

    let detail = listed.detail.as_ref().unwrap().to_string();
    let leaked = listed.content.contains(&pem) || detail.contains(&pem);
    assert!(!leaked, "page text reached the dialog notifications");
    assert!(
        listed
            .content
            .contains("Dialogs:\n- prompt (accepted)\n- alert (closed)\n"),
        "dialog notifications did not contain only kind and action"
    );
    assert_eq!(
        listed.detail.as_ref().unwrap()["dialogs"],
        json!(["prompt (accepted)", "alert (closed)"])
    );
    assert!(
        answer.prompt_text.as_deref() == Some(pem.as_str()),
        "the page's own default text changed"
    );
}
