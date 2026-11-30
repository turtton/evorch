use std::sync::atomic::{AtomicBool, Ordering};

use browser::agent::{AgentError, CdpTarget, PageAgent};

use super::*;
use crate::artifacts::{ArtifactPage, ArtifactPages};

/// 1×1 PNG, as `Page.captureScreenshot` returns it.
const SCREENSHOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// A page whose button reads "Add" until it is clicked.
#[derive(Default)]
struct Target {
    clicked: AtomicBool,
    /// What the button reads until it is clicked, when not "Add". Shared,
    /// so a test can change it between calls.
    label: Arc<Mutex<Option<String>>>,
}

#[async_trait::async_trait]
impl CdpTarget for Target {
    async fn call(&self, method: &str, _: Value) -> Result<Value, AgentError> {
        if method == "Input.dispatchMouseEvent" {
            self.clicked.store(true, Ordering::SeqCst);
        }
        let label = if self.clicked.load(Ordering::SeqCst) {
            "Added".to_owned()
        } else {
            self.label
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "Add".to_owned())
        };
        Ok(match method {
            "Accessibility.getFullAXTree" => json!({"nodes": [{
                "nodeId": "1", "role": {"value": "button"}, "name": {"value": label},
                "backendDOMNodeId": 7
            }]}),
            "DOM.getContentQuads" => json!({"quads": [[10, 20, 30, 20, 30, 40, 10, 40]]}),
            "Page.captureScreenshot" => json!({"data": SCREENSHOT}),
            _ => json!({}),
        })
    }

    async fn navigate(&self, _: &str) -> Result<(), AgentError> {
        Err(AgentError::Navigation(
            "artifact pages do not navigate".into(),
        ))
    }
}

struct Page {
    agent: PageAgent,
    blocked: Mutex<Vec<String>>,
    dialogs: Mutex<Vec<String>>,
}

impl ArtifactPage for Page {
    fn agent(&self) -> &PageAgent {
        &self.agent
    }

    fn take_blocked(&self) -> Vec<String> {
        std::mem::take(&mut self.blocked.lock().unwrap())
    }

    fn take_dialogs(&self) -> Vec<String> {
        std::mem::take(&mut self.dialogs.lock().unwrap())
    }
}

#[derive(Default)]
pub(super) struct Pages {
    open: Mutex<HashMap<String, Arc<Page>>>,
    pub(super) opened: Mutex<Vec<(String, Vec<u8>)>>,
    label: Arc<Mutex<Option<String>>>,
    closed: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ArtifactPages for Pages {
    async fn open(&self, key: &str, html: Vec<u8>) -> Result<Arc<dyn ArtifactPage>, String> {
        self.opened.lock().unwrap().push((key.into(), html));
        let page = Arc::new(Page {
            agent: PageAgent::new(Arc::new(Target {
                label: Arc::clone(&self.label),
                ..Target::default()
            })),
            blocked: Mutex::new(vec!["request https://cdn.example/app.js".into()]),
            dialogs: Mutex::new(vec!["confirm \"Save?\" (dismissed)".into()]),
        });
        self.open
            .lock()
            .unwrap()
            .insert(key.into(), Arc::clone(&page));
        Ok(page)
    }

    async fn open_artifact(
        &self,
        key: &str,
        html: Vec<u8>,
        _record: &ArtifactRecord,
    ) -> Result<Arc<dyn ArtifactPage>, String> {
        self.open(key, html).await
    }

    fn page(&self, key: &str) -> Option<Arc<dyn ArtifactPage>> {
        self.open
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .map(|page| page as Arc<dyn ArtifactPage>)
    }

    fn close(&self, key: &str) -> bool {
        self.closed.lock().unwrap().push(key.into());
        self.open.lock().unwrap().remove(key).is_some()
    }
}

fn with_pages() -> (Harness, Arc<Pages>) {
    let harness = Harness::new();
    let pages = Arc::new(Pages::default());
    harness
        .runtime
        .set_artifact_pages(Arc::clone(&pages) as Arc<dyn ArtifactPages>);
    (harness, pages)
}

fn inspect(input: Value) -> Step {
    calls(vec![("inspect_artifact", input)])
}

pub(super) fn open_last_capture() -> Step {
    Step::Calls(Box::new(|messages| {
        vec![(
            "inspect_artifact",
            json!({"action": "open", "artifact_id": last_artifact_id(messages)}),
        )]
    }))
}

#[tokio::test]
async fn conversation_root_operates_the_mock_it_presented() {
    let (harness, pages) = with_pages();
    let run = harness.root(
        "thread",
        Role::Worker,
        vec![
            render("mock.html", "Counter"),
            Step::Calls(Box::new(|messages| {
                vec![(
                    "present",
                    json!({"artifact_ids": [last_artifact_id(messages)]}),
                )]
            })),
            open_last_capture(),
            inspect(json!({"action": "click", "ref": "e7"})),
            inspect(json!({"action": "screenshot"})),
            inspect(json!({"action": "select_option", "ref": "e7", "values": []})),
            inspect(json!({"action": "close"})),
            stop(),
        ],
    );
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );

    let results = harness.results(run);
    assert!(results[..5].iter().all(|(error, _)| !error), "{results:?}");
    let (opened, click, screenshot) = (&results[2].1, &results[3].1, &results[4].1);
    assert!(opened.contains("button \"Add\" [ref=e7]"), "{opened}");
    assert!(
        opened.contains("Blocked requests:\n- request https://cdn.example/app.js"),
        "{opened}"
    );
    assert!(
        opened.contains("Dialogs:\n- confirm \"Save?\" (dismissed)"),
        "{opened}"
    );
    assert!(click.contains("button \"Added\" [ref=e7]"), "{click}");
    assert!(!click.contains("Blocked requests"), "{click}");
    assert!(!click.contains("Dialogs"), "{click}");
    assert!(screenshot.contains("1x1"), "{screenshot}");
    assert!(screenshot.contains("[image image/png]"), "{screenshot}");
    assert!(
        results[5].0 && results[5].1.contains("missing values"),
        "{results:?}"
    );
    assert!(!results[6].0 && results[6].1.contains("closed"));
    assert_eq!(
        pages.opened.lock().unwrap()[0],
        (run.to_string(), b"<!doctype html><p>Mock</p>".to_vec())
    );
    assert!(
        harness.model.tools.lock().unwrap()[&run.to_string()]
            .contains(&"inspect_artifact".to_owned())
    );
}

#[tokio::test]
async fn visual_worker_checks_its_capture_and_its_page_closes_with_the_run() {
    let (harness, pages) = with_pages();
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let root = harness.root(
        "thread",
        Role::Orchestrator,
        vec![
            Step::HoldThen(started.clone(), release.clone(), Box::new(|_| vec![])),
            stop(),
        ],
    );
    started.notified().await;
    let child = harness.visual_child(
        root,
        vec![
            render("mock.html", "Settings"),
            open_last_capture(),
            inspect(json!({"action": "click", "ref": "e8"})),
            stop(),
        ],
    );
    assert_eq!(
        harness.runtime.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    release.notify_one();
    harness.runtime.wait(root).await.unwrap();

    let results = harness.results(child);
    assert!(!results[1].0, "{results:?}");
    assert!(
        results[2].0 && results[2].1.contains("take a new snapshot"),
        "{results:?}"
    );
    assert!(pages.closed.lock().unwrap().contains(&child.to_string()));
    assert!(pages.open.lock().unwrap().is_empty());
}

#[tokio::test]
async fn inspect_refuses_images_foreign_artifacts_and_missing_pages() {
    let (harness, pages) = with_pages();
    let store = harness.runtime.artifact_store().unwrap();
    let foreign = store
        .capture(
            harness.workspace.path(),
            None,
            Path::new("mock.html"),
            CaptureRequest {
                title: "Foreign",
                caption: None,
                run_id: "other".into(),
                root_run_id: "other".into(),
                thread_id: Some("other-thread".into()),
            },
        )
        .unwrap()
        .artifact_id;
    let run = harness.root(
        "thread",
        Role::Worker,
        vec![
            inspect(json!({"action": "snapshot"})),
            inspect(json!({"action": "open", "artifact_id": foreign})),
            render("mock.png", "Image"),
            open_last_capture(),
            inspect(json!({"action": "open"})),
            stop(),
        ],
    );
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );

    let results = harness.results(run);
    assert!(results[0].0 && results[0].1.contains("no artifact page is open"));
    assert!(results[1].0 && results[1].1.contains("does not belong"));
    assert!(
        results[3].0 && results[3].1.contains("only HTML"),
        "{results:?}"
    );
    assert!(results[4].0 && results[4].1.contains("missing artifact_id"));
    assert!(pages.opened.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_pages_the_tool_is_not_offered_and_fails_closed() {
    let harness = Harness::new();
    let run = harness.root(
        "thread",
        Role::Worker,
        vec![render("mock.html", "Counter"), open_last_capture(), stop()],
    );
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );

    let tools = harness.model.tools.lock().unwrap()[&run.to_string()].clone();
    assert!(tools.contains(&"present".to_owned()), "{tools:?}");
    assert!(!tools.contains(&"inspect_artifact".to_owned()), "{tools:?}");
    let results = harness.results(run);
    assert!(results[1].0, "{results:?}");
}

/// A provider that overrides `open_artifact`, as the core's adapter does.
#[derive(Default)]
struct Recording {
    inner: Pages,
    records: Mutex<Vec<(String, String, Option<String>)>>,
}

#[async_trait::async_trait]
impl ArtifactPages for Recording {
    async fn open(&self, key: &str, html: Vec<u8>) -> Result<Arc<dyn ArtifactPage>, String> {
        self.inner.open(key, html).await
    }

    async fn open_artifact(
        &self,
        key: &str,
        html: Vec<u8>,
        record: &ArtifactRecord,
    ) -> Result<Arc<dyn ArtifactPage>, String> {
        self.records.lock().unwrap().push((
            key.into(),
            record.artifact_id.clone(),
            record.thread_id.clone(),
        ));
        self.inner.open(key, html).await
    }

    fn page(&self, key: &str) -> Option<Arc<dyn ArtifactPage>> {
        self.inner.page(key)
    }

    fn close(&self, key: &str) -> bool {
        self.inner.close(key)
    }
}

#[tokio::test]
async fn open_hands_the_verified_record_to_an_overriding_provider() {
    let harness = Harness::new();
    let pages = Arc::new(Recording::default());
    harness
        .runtime
        .set_artifact_pages(Arc::clone(&pages) as Arc<dyn ArtifactPages>);
    let run = harness.root(
        "thread",
        Role::Worker,
        vec![render("mock.html", "Counter"), open_last_capture(), stop()],
    );
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    let results = harness.results(run);
    assert!(results[..2].iter().all(|(error, _)| !error), "{results:?}");
    let records = pages.records.lock().unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, run.to_string());
    assert_eq!(records[0].2.as_deref(), Some("thread"));
    // Only the overriding method ran; the plain `open` path was not taken first.
    assert_eq!(pages.inner.opened.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn inspected_outlines_redact_page_text_before_quoting_it() {
    // Given: an artifact page whose button name is a credential after a tab,
    // which stops being one once the name is quoted. The page reads
    // differently when it is opened and when it is snapshotted later, so each
    // result can be told from the other.
    let (harness, pages) = with_pages();
    let sample = ["gh", "p_", &"c".repeat(36)].concat();
    *pages.label.lock().unwrap() = Some(format!("open-marker\t{sample}"));
    let later = format!("snapshot-marker\t{sample}");
    let label = Arc::clone(&pages.label);
    let run = harness.root(
        "thread",
        Role::Worker,
        vec![
            render("mock.html", "Counter"),
            open_last_capture(),
            Step::Calls(Box::new(move |_| {
                *label.lock().unwrap() = Some(later.clone());
                vec![("inspect_artifact", json!({"action": "snapshot"}))]
            })),
            stop(),
        ],
    );

    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );

    // Then: the open result and the snapshot result, in that order, each have
    // a safe first part that keeps its own marker and the ref, and the
    // redaction notice as their only other part.
    let results = harness.results(run);
    let parts = harness.result_parts(run);
    assert!(
        results.len() == 3 && parts.len() == 3,
        "expected the render, open and snapshot results in the history"
    );
    for (name, index, marker, other) in [
        ("open", 1, "open-marker", "snapshot-marker"),
        ("snapshot", 2, "snapshot-marker", "open-marker"),
    ] {
        assert!(!results[index].0, "{name} failed");
        let parts = &parts[index];
        let leaked = parts.iter().any(|part| part.contains(&sample));
        assert!(!leaked, "credential reached the {name} outline");
        assert!(
            parts[0].contains("button ") && parts[0].contains("[ref=e7]"),
            "the {name} result is not the outline"
        );
        assert!(
            parts[0].contains(marker) && !parts[0].contains(other),
            "the {name} result is not in its place"
        );
        let notices = parts
            .iter()
            .filter(|part| part.as_str() == tools::result::REDACTION_NOTICE)
            .count();
        assert!(
            parts.len() == 2 && notices == 1 && parts[1] == tools::result::REDACTION_NOTICE,
            "expected one redaction notice as the {name} second part"
        );
    }
}
