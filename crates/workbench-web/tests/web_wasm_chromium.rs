//! Browser end-to-end test of the wasm web UI (`dist`, ADR 0045 plan v3 §2.6 and §3.1 "C2b
//! tests", chromium half).
//!
//! The dist `scripts/build-web-ui.sh` wrote (its directory is `EVORCH_WEB_UI_DIR`) is served under
//! `/next/` by the real adapter, in front of a scripted backend that records what the page asks.
//! Headless Chromium starts the page under the policy of the wasm UI. What is checked is what the
//! backend saw, never a timing:
//!
//! - the page starts with no policy violation, draws on its canvas and connects;
//! - **F2**, when the snapshot is refused as stale while the stream stays open and when the
//!   stream's last message is `ResyncRequired`: the old stream is closed by the client, the
//!   subscription is made once per generation, no request ever resumes (`after`, the
//!   `Last-Event-ID` header), and the page becoming visible while it receives asks for nothing;
//! - **F3**, a message the adapter refuses before the backend sees it (413, no request id) is a
//!   refusal: no receipt is asked for and nothing is sent again.
//!
//! Ignored by default: it needs Chrome or Chromium (`CHROME`) and the dist. The CI `browser-e2e`
//! job runs it with `--run-ignored only`.

mod common;

use chromiumoxide::handler::viewport::Viewport;
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use workbench_authority::IngressContext;
use workbench_protocol::envelope::{ReplyEnvelope, RequestEnvelope};
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::events::{EventEnvelope, Subscribe};
use workbench_protocol::handshake::ServerHello;
use workbench_protocol::ids::ClientId;
use workbench_web::{
    BackendSubscription, DistFile, UI_ASSETS, WebServer, WebServerConfig, WebSession,
    WorkbenchBackend,
};

/// The dist, read from disk once and kept for the whole process (the server wants `'static`).
fn dist() -> (&'static [DistFile], PathBuf) {
    let dir = PathBuf::from(
        std::env::var_os("EVORCH_WEB_UI_DIR")
            .expect("EVORCH_WEB_UI_DIR names the dist scripts/build-web-ui.sh wrote"),
    );
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if name == "dist-manifest.json" {
            continue;
        }
        files.push(DistFile {
            path: Box::leak(name.into_boxed_str()),
            body: Box::leak(std::fs::read(&path).unwrap().into_boxed_slice()),
        });
    }
    (Box::leak(files.into_boxed_slice()), dir)
}

fn query_reply(namespace: &str, kind: &str, payload: Value) -> Value {
    json!({"status": "success", "payload": {"type": "query", "payload": {
        "type": namespace, "payload": {"type": kind, "payload": payload}}}})
}

fn refused(code: &str, retry: &str) -> Value {
    json!({"status": "error", "payload": {"code": code, "message": "scripted refusal", "retry": retry}})
}

struct Subscription {
    after: Option<Value>,
    tx: mpsc::Sender<EventEnvelope>,
}

#[derive(Default)]
struct World {
    subscriptions: Vec<Subscription>,
    /// What was asked, in order: `command:<type>` or `query:<type>`.
    requests: Vec<String>,
    /// The first snapshot has a second page, whose read is refused as stale.
    expire_second_page: bool,
}

#[derive(Default)]
struct Backend {
    world: Mutex<World>,
}

impl Backend {
    fn count(&self, what: &str) -> usize {
        self.world
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|request| request.starts_with(what))
            .count()
    }

    fn subscribes(&self) -> usize {
        self.world.lock().unwrap().subscriptions.len()
    }

    fn resumed(&self) -> usize {
        self.world
            .lock()
            .unwrap()
            .subscriptions
            .iter()
            .filter(|subscription| subscription.after.is_some())
            .count()
    }

    fn closed(&self, index: usize) -> bool {
        self.world.lock().unwrap().subscriptions[index]
            .tx
            .is_closed()
    }

    fn publish(&self, index: usize, sequence: u64, event: Value) {
        let world = self.world.lock().unwrap();
        let envelope: EventEnvelope = serde_json::from_value(json!({
            "subscription_id": format!("sub-{index}"),
            "cursor": {"core_epoch": "7", "sequence": sequence.to_string()},
            "event": event,
        }))
        .unwrap();
        world.subscriptions[index].tx.try_send(envelope).unwrap();
    }
}

impl WorkbenchBackend for Backend {
    async fn handle_request(
        &self,
        _session: &WebSession,
        request: RequestEnvelope,
        _provenance: IngressContext,
    ) -> ReplyEnvelope {
        let value = serde_json::to_value(&request).unwrap();
        let kind = value["kind"].as_str().unwrap_or("?").to_owned();
        let name = value["payload"]["payload"]["type"]
            .as_str()
            .unwrap_or("?")
            .to_owned();
        let mut world = self.world.lock().unwrap();
        world.requests.push(format!("{kind}:{name}"));
        let mut reply = match (kind.as_str(), name.as_str()) {
            ("command", _) => json!({"status": "success", "payload": {"type": "command",
                "payload": {"disposition": "accepted"}}}),
            ("query", "read_snapshot") => {
                let id = value["payload"]["payload"]["payload"]["snapshot_id"].clone();
                if world.expire_second_page {
                    world.expire_second_page = false;
                    refused("resync_required", "after_resync")
                } else {
                    query_reply(
                        "projection",
                        "snapshot",
                        json!({"snapshot_id": id,
                            "high_water": {"core_epoch": "7", "sequence": "1"},
                            "page": {"items": [], "snapshot_revision": "1"}}),
                    )
                }
            }
            ("query", "get_command_receipt") => query_reply(
                "projection",
                "command_receipt",
                json!({"request_id": value["payload"]["payload"]["payload"]["request_id"],
                    "state": {"type": "unknown"}}),
            ),
            _ => refused("unsupported_capability", "never"),
        };
        reply["request_id"] = value["request_id"].clone();
        serde_json::from_value(reply).unwrap()
    }

    async fn subscribe(
        &self,
        _client: ClientId,
        subscribe: Subscribe,
        _context: IngressContext,
    ) -> Result<BackendSubscription, WorkbenchError> {
        let mut world = self.world.lock().unwrap();
        let index = world.subscriptions.len();
        let (tx, rx) = mpsc::channel(64);
        world.subscriptions.push(Subscription {
            after: subscribe
                .after
                .map(|after| serde_json::to_value(after).unwrap()),
            tx,
        });
        // The first read has a second page when the test wants it refused as stale.
        let more = world.expire_second_page;
        let mut started = json!({
            "subscription_id": format!("sub-{index}"),
            "snapshot_id": format!("snap-{index}"),
            "high_water": {"core_epoch": "7", "sequence": "1"},
            "initial_page": {"items": [], "snapshot_revision": "1"},
        });
        if more {
            started["initial_page"]["next_cursor"] = json!(format!("snap-{index}@1"));
        }
        Ok(BackendSubscription {
            started: serde_json::from_value(started).unwrap(),
            events: rx,
        })
    }

    async fn server_hello(&self, _context: &IngressContext) -> Result<ServerHello, WorkbenchError> {
        Ok(common::server_hello())
    }
}

const PROBE: &str = r##"
window.__problems = [];
document.addEventListener("securitypolicyviolation", (e) => window.__problems.push(`csp ${e.violatedDirective} ${e.blockedURI}`));
window.addEventListener("error", (e) => window.__problems.push(`error ${e.message}`));
window.addEventListener("unhandledrejection", (e) => window.__problems.push(`rejection ${e.reason}`));
"##;

async fn launch_browser(profile: &std::path::Path) -> Browser {
    let mut config = BrowserConfig::builder()
        .new_headless_mode()
        .user_data_dir(profile)
        .viewport(Viewport {
            width: 390,
            height: 844,
            device_scale_factor: Some(2.0),
            emulating_mobile: true,
            is_landscape: false,
            has_touch: true,
        })
        .launch_timeout(Duration::from_secs(120))
        .request_timeout(Duration::from_secs(300))
        .args([
            "no-first-run",
            "no-default-browser-check",
            "disable-background-networking",
            "disable-component-update",
            "disable-sync",
            "disable-extensions",
            "mute-audio",
            "lang=en-US",
        ]);
    if let Some(executable) = std::env::var_os("CHROME") {
        config = config.chrome_executable(executable);
    }
    if std::env::var_os("WORKBENCH_WEB_CHROME_NO_SANDBOX").is_some() {
        config = config.no_sandbox();
    }
    let (browser, mut handler) = Browser::launch(config.build().unwrap())
        .await
        .expect("launch Chrome or Chromium (set CHROME to its executable)");
    tokio::spawn(async move { while handler.next().await.is_some() {} });
    browser
}

struct Fixture {
    backend: Arc<Backend>,
    server: WebServer,
    base: String,
    dir: PathBuf,
    browser: Browser,
    _profile: tempfile::TempDir,
}

impl Fixture {
    async fn start(configure: impl FnOnce(&mut WebServerConfig), expire_second_page: bool) -> Self {
        let (files, dir) = dist();
        let backend = Arc::new(Backend::default());
        backend.world.lock().unwrap().expire_second_page = expire_second_page;
        let mut config = WebServerConfig {
            enabled: true,
            bind: "127.0.0.1:0".parse().unwrap(),
            ..WebServerConfig::default()
        };
        configure(&mut config);
        let server =
            WebServer::start_with_assets_and_dist(config, Arc::clone(&backend), UI_ASSETS, files)
                .await
                .unwrap()
                .unwrap();
        let base = format!("http://127.0.0.1:{}", server.local_addr().port());
        let profile = tempfile::tempdir().unwrap();
        let browser = launch_browser(profile.path()).await;
        Self {
            backend,
            server,
            base,
            dir,
            browser,
            _profile: profile,
        }
    }

    /// Open the page of the wasm UI, with the probe of policy violations installed first.
    async fn open(&self) -> Page {
        let page = self.browser.new_page("about:blank").await.unwrap();
        page.evaluate_on_new_document(PROBE).await.unwrap();
        page.goto(format!("{}/next/", self.base)).await.unwrap();
        page
    }

    /// The name of the glue file of the dist (`evorch-web.<hash>.js`).
    fn glue(&self) -> String {
        std::fs::read_dir(&self.dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .find(|name| name.starts_with("evorch-web.") && name.ends_with(".js"))
            .expect("the glue file")
    }

    async fn until(&self, what: &str, done: impl Fn(&Backend) -> bool) {
        for _ in 0..600 {
            if done(&self.backend) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "never happened: {what}; requests: {:?}",
            self.backend.world.lock().unwrap().requests
        );
    }

    async fn shutdown(self) {
        drop(self.browser);
        let _ = self.server.shutdown().await;
    }
}

async fn problems(page: &Page) -> Value {
    page.evaluate("window.__problems")
        .await
        .unwrap()
        .into_value()
        .unwrap()
}

/// A stretch in which nothing may happen: what is asserted afterwards is an absence (no request,
/// no resumed stream), which no event announces.
async fn quiet(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

async fn shot(page: Page) -> Vec<u8> {
    use chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat;
    use chromiumoxide::page::ScreenshotParams;
    page.screenshot(
        ScreenshotParams::builder()
            .format(CaptureScreenshotFormat::Png)
            .build(),
    )
    .await
    .unwrap()
}

/// Waits until the canvas of the page shows something: its screenshot is larger than that of the
/// same page whose scripts did not run. Returns the two sizes.
async fn painted(fixture: &Fixture, page: &Page) -> (usize, usize) {
    let empty = blank_size(fixture).await;
    let mut drawn = shot(page.clone()).await;
    for _ in 0..100 {
        if drawn.len() > empty + empty / 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        drawn = shot(page.clone()).await;
    }
    if let Some(dir) = std::env::var_os("WORKBENCH_WEB_SCREENSHOT_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(PathBuf::from(&dir).join("wasm-ui.png"), &drawn).unwrap();
    }
    (drawn.len(), empty)
}

async fn blank_size(fixture: &Fixture) -> usize {
    let blank = fixture.browser.new_page("about:blank").await.unwrap();
    blank
        .execute(
            chromiumoxide::cdp::browser_protocol::emulation::SetScriptExecutionDisabledParams::new(
                true,
            ),
        )
        .await
        .unwrap();
    blank.goto(format!("{}/next/", fixture.base)).await.unwrap();
    shot(blank).await.len()
}

// Given: the dist served under /next/ by the real adapter, with the policy of the wasm UI
// When: Chromium starts it
// Then: no policy violation (CSP, Trusted Types, `style-src-attr`), no error; the page draws on its
//       canvas and connects: a subscription, the snapshot and nothing else is asked for
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_wasm_page_starts_under_the_policy_and_connects() {
    let fixture = Fixture::start(|_| {}, false).await;
    let started = std::time::Instant::now();
    let page = fixture.open().await;
    fixture
        .until("the subscription", |backend| backend.subscribes() == 1)
        .await;
    fixture
        .until("the snapshot is installed", |backend| {
            backend.count("query:") >= 1
        })
        .await;
    // Navigation to the first snapshot on loopback (polled every 100 ms), for the size report.
    eprintln!(
        "wasm page: first snapshot after {} ms",
        started.elapsed().as_millis()
    );
    let (drawn, empty) = painted(&fixture, &page).await;
    assert_eq!(problems(&page).await, json!([]));
    assert!(
        drawn > empty + empty / 2,
        "the canvas shows nothing: {drawn} bytes against {empty} for the blank page"
    );
    assert_eq!(fixture.backend.subscribes(), 1);
    assert_eq!(fixture.backend.resumed(), 0);
    fixture.shutdown().await;
}

/// The page becomes visible while it receives.
const VISIBLE: &str = r#"document.dispatchEvent(new Event("visibilitychange")); window.dispatchEvent(new Event("online")); true"#;

// Given: a snapshot whose second page is refused as stale (`resync_required`) while the stream stays
//        open
// When: the page reads it
// Then: the client closed the old stream, and one subscription was made for the generation after
//       it; nothing ever resumed; the page becoming visible and online adds no request
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_snapshot_refused_as_stale_is_read_again_on_one_new_stream() {
    let fixture = Fixture::start(|_| {}, true).await;
    let page = fixture.open().await;
    fixture
        .until("the second generation", |backend| backend.subscribes() == 2)
        .await;
    // The snapshot of the second generation is whole in its first page: the refusal is not repeated.
    fixture
        .until("the second generation is installed", |backend| {
            backend.count("query:get_legacy_pending_questions") >= 1
        })
        .await;
    quiet(1).await;
    assert_eq!(fixture.backend.count("query:read_snapshot"), 1);
    assert!(
        fixture.backend.closed(0),
        "the client closed the old stream"
    );
    let requests = fixture.backend.world.lock().unwrap().requests.len();
    page.evaluate(VISIBLE).await.unwrap();
    // No `Last-Event-ID` and no `after` in ten seconds, and no more than one stream per generation.
    quiet(10).await;
    assert_eq!(fixture.backend.subscribes(), 2);
    assert_eq!(fixture.backend.resumed(), 0);
    assert_eq!(
        fixture.backend.world.lock().unwrap().requests.len(),
        requests,
        "becoming visible while receiving asked for something"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: a session that is received
// When: the stream's last message is `ResyncRequired`
// Then: the client closed the old stream and made one subscription for the next generation, with no
//       `after` and no `Last-Event-ID` for ten seconds; becoming visible adds nothing
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_stream_that_ends_with_resync_required_is_replaced_by_one_new_stream() {
    let fixture = Fixture::start(|_| {}, false).await;
    let page = fixture.open().await;
    fixture
        .until("the first snapshot is installed", |backend| {
            backend.subscribes() == 1 && backend.count("query:") >= 1
        })
        .await;
    fixture.backend.publish(
        0,
        2,
        json!({"type": "projection", "payload": {"type": "resync_required",
            "payload": {"reason": "epoch_changed"}}}),
    );
    fixture
        .until("the second generation", |backend| backend.subscribes() == 2)
        .await;
    assert!(
        fixture.backend.closed(0),
        "the client closed the old stream"
    );
    quiet(1).await;
    let requests = fixture.backend.world.lock().unwrap().requests.len();
    page.evaluate(VISIBLE).await.unwrap();
    quiet(10).await;
    assert_eq!(fixture.backend.subscribes(), 2);
    assert_eq!(fixture.backend.resumed(), 0);
    assert_eq!(
        fixture.backend.world.lock().unwrap().requests.len(),
        requests
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: the real adapter, which refuses a request larger than it reads before the backend sees it
//        (413, no request id)
// When: the page sends a message that large
// Then: the backend saw no command and no receipt was asked for: a refusal is not an unknown outcome
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_message_the_adapter_refuses_as_too_large_is_a_refusal_and_is_not_asked_about() {
    let fixture = Fixture::start(|config| config.max_request_bytes = 4096, false).await;
    let page = fixture.open().await;
    fixture
        .until("the snapshot is installed", |backend| {
            backend.subscribes() == 1 && backend.count("query:") >= 1
        })
        .await;
    let glue = fixture.glue();
    let sent = page
        .evaluate(format!(
            r#"import("./{glue}").then((ui) => ui.send_text("proj-1", "thr-1", "x".repeat(20000)))"#
        ))
        .await
        .unwrap()
        .into_value::<bool>()
        .unwrap();
    assert!(sent, "the page queued the message");
    // Long enough for a receipt query or a second POST to show if either were made.
    quiet(10).await;
    assert_eq!(
        fixture.backend.count("command:"),
        0,
        "413 is before the backend"
    );
    assert_eq!(fixture.backend.count("query:get_command_receipt"), 0);
    assert_eq!(fixture.backend.subscribes(), 1, "the refusal is not a loss");
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}
