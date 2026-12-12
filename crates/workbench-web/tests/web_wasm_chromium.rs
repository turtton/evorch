//! Browser end-to-end test of the wasm web UI (`dist`, ADR 0045 plan v3 §2.6 and §3.1 "C2b
//! tests", chromium half).
//!
//! The dist `scripts/build-web-ui.sh` wrote (its directory is `EVORCH_WEB_UI_DIR`) is served under
//! `/next/` by the real adapter (`WebApp`'s router), in front of a scripted backend that records what
//! the page asks. A layer outside the router records every HTTP request the page makes (method,
//! target, `Last-Event-ID`, `Content-Length`), the status and body of every refusal, and how each
//! response body ended (finished by the server, or dropped because the client closed it). Headless
//! Chromium starts the page under the policy of the wasm UI. What is checked is what the adapter
//! and the backend saw, never a timing:
//!
//! - the page starts with no policy violation, draws on its canvas and connects;
//! - **F2**, when the snapshot is refused as stale while the stream stays open and when the
//!   stream's last message is `ResyncRequired`: exactly one `/api/v1/events` request per
//!   generation, none with `Last-Event-ID` or `after`, the old stream closed by the client (its
//!   body dropped), or ended by the server while the page closes its own `EventSource` (a wrapper
//!   installed before the page runs records every source and every `close()`) and does not
//!   reconnect it by itself, and the page becoming visible while it receives asks for nothing;
//! - **F3**, a message the adapter refuses before the backend sees it: exactly one POST of that
//!   size, answered with a 413 without a request id; after a reconnection no receipt is asked for
//!   and nothing is sent again.
//!
//! Ignored by default: it needs Chrome or Chromium (`CHROME`) and the dist. The CI `browser-e2e`
//! job runs it with `--run-ignored only`.

mod common;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use chromiumoxide::handler::viewport::Viewport;
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use hyper::body::{Body as _, Frame, SizeHint};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use workbench_authority::IngressContext;
use workbench_protocol::envelope::{ReplyEnvelope, RequestEnvelope};
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::events::{EventEnvelope, Subscribe};
use workbench_protocol::handshake::ServerHello;
use workbench_protocol::ids::ClientId;
use workbench_web::{
    BackendSubscription, DistFile, UI_ASSETS, WebApp, WebServerConfig, WebSession, WorkbenchBackend,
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
// Every EventSource the page makes, and every close() of it: what the client did with its streams.
window.__sse = [];
(() => {
  const Native = window.EventSource, close = Native.prototype.close, seen = new Map();
  Native.prototype.close = function () {
    seen.get(this)?.closes.push(this.readyState);
    return close.call(this);
  };
  window.EventSource = new Proxy(Native, {
    construct(target, args) {
      const source = new target(...args);
      const entry = { url: source.url, closes: [], state: () => source.readyState };
      seen.set(source, entry);
      window.__sse.push(entry);
      return source;
    },
  });
})();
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
    http: Arc<HttpLog>,
    server: tokio::task::JoinHandle<()>,
    _app: WebApp,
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
        let app =
            WebApp::with_assets_and_dist(&config, Arc::clone(&backend), UI_ASSETS, files).unwrap();
        let http = Arc::new(HttpLog::default());
        let router = app
            .router()
            .layer(from_fn_with_state(Arc::clone(&http), record));
        let listener = TcpListener::bind(config.bind).await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let service = TowerToHyperService::new(router.clone());
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        let profile = tempfile::tempdir().unwrap();
        let browser = launch_browser(profile.path()).await;
        Self {
            backend,
            http,
            server,
            _app: app,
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

    /// Waits for a condition of the HTTP log (what the adapter saw).
    async fn until_http(&self, what: &str, done: impl Fn(&HttpLog) -> bool) {
        for _ in 0..600 {
            if done(&self.http) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("never happened: {what}; http: {:?}", self.http.all());
    }

    async fn shutdown(self) {
        drop(self.browser);
        self.server.abort();
    }
}

/// How the body of a response ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The server ended it.
    Finished,
    /// The body was dropped before its end: the client closed the connection.
    Dropped,
}

/// One HTTP request the adapter received, as seen outside its router.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    last_event_id: Option<String>,
    content_length: Option<usize>,
    status: Option<u16>,
    /// The body of a refusal (status 400 and above).
    refusal: Option<String>,
    end: Option<End>,
}

#[derive(Default)]
struct HttpLog(Mutex<Vec<Seen>>);

impl HttpLog {
    fn all(&self) -> Vec<Seen> {
        self.0.lock().unwrap().clone()
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// The requests of the event stream, in order.
    fn events(&self) -> Vec<Seen> {
        self.all()
            .into_iter()
            .filter(|seen| seen.target.starts_with("/api/v1/events"))
            .collect()
    }

    fn update(&self, index: usize, change: impl FnOnce(&mut Seen)) {
        change(&mut self.0.lock().unwrap()[index]);
    }
}

/// A response body that tells the log how it ended.
struct Tracked {
    inner: Body,
    log: Arc<HttpLog>,
    index: usize,
    ended: bool,
}

impl hyper::body::Body for Tracked {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(cx);
        if matches!(poll, Poll::Ready(None | Some(Err(_)))) && !self.ended {
            self.ended = true;
            self.log
                .update(self.index, |seen| seen.end = Some(End::Finished));
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if !self.ended {
            // hyper stops polling a body whose length is known once it has sent it all.
            let end = if self.inner.is_end_stream() {
                End::Finished
            } else {
                End::Dropped
            };
            self.log.update(self.index, |seen| seen.end = Some(end));
        }
    }
}

/// Records the request, the status and how the body ended, outside the router: what the page
/// really sent, whatever the backend was or was not asked.
fn begin(log: &HttpLog, request: &Request) -> usize {
    let header = |name: &str| -> Option<String> {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let mut seen = log.0.lock().unwrap();
    seen.push(Seen {
        method: request.method().to_string(),
        target: request
            .uri()
            .path_and_query()
            .map_or_else(String::new, ToString::to_string),
        last_event_id: header("last-event-id"),
        content_length: header("content-length").and_then(|value| value.parse().ok()),
        status: None,
        refusal: None,
        end: None,
    });
    seen.len() - 1
}

async fn record(State(log): State<Arc<HttpLog>>, request: Request, next: Next) -> Response {
    let index = begin(&log, &request);
    let response = next.run(request).await;
    let status = response.status().as_u16();
    let (parts, body) = response.into_parts();
    log.update(index, |seen| seen.status = Some(status));
    if status >= 400 {
        let bytes = body
            .collect()
            .await
            .map(|body| body.to_bytes())
            .unwrap_or_default();
        log.update(index, |seen| {
            seen.refusal = Some(String::from_utf8_lossy(&bytes).into_owned());
            seen.end = Some(End::Finished);
        });
        return Response::from_parts(parts, Body::from(bytes));
    }
    Response::from_parts(
        parts,
        Body::new(Tracked {
            inner: body,
            log,
            index,
            ended: false,
        }),
    )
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

/// No request of the event stream resumes: none carries `Last-Event-ID` or `after`.
fn nothing_resumed(events: &[Seen]) {
    for seen in events {
        assert_eq!(seen.method, "GET", "{seen:?}");
        assert_eq!(seen.last_event_id, None, "a stream resumed: {seen:?}");
        assert!(
            !seen.target.contains("after="),
            "a stream resumed: {seen:?}"
        );
    }
}

/// The event sources the page made, in order: how many times each was closed by the client and its
/// `readyState` (2 is closed).
async fn sources(page: &Page) -> Vec<(usize, u64)> {
    let value: Value = page
        .evaluate("window.__sse.map((e) => ({ closes: e.closes.length, state: e.state() }))")
        .await
        .unwrap()
        .into_value()
        .unwrap();
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|source| {
            (
                source["closes"].as_u64().unwrap() as usize,
                source["state"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// Waits until the first event source was closed by the client.
async fn until_first_source_closed(page: &Page) {
    for _ in 0..100 {
        if sources(page)
            .await
            .first()
            .is_some_and(|(closes, state)| *closes >= 1 && *state == 2)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "the client never closed its first event source: {:?}",
        sources(page).await
    );
}

/// Waits until the page has installed a session. An action made before is refused and its input
/// kept, so a message is sent only after this.
async fn until_connected(page: &Page, glue: &str) {
    for _ in 0..100 {
        let connected = page
            .evaluate(format!(
                r#"import("./{glue}").then((ui) => ui.is_connected())"#
            ))
            .await
            .unwrap()
            .into_value::<bool>()
            .unwrap();
        if connected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the page never installed a session");
}

/// The sources of the page are the requests of the stream, and only the first was closed.
async fn one_source_per_request(page: &Page, requests: usize) {
    let sources = sources(page).await;
    assert_eq!(
        sources.len(),
        requests,
        "event sources against requests: {sources:?}"
    );
    assert!(
        sources[0].0 >= 1 && sources[0].1 == 2,
        "the first source is closed: {sources:?}"
    );
    assert_eq!(
        sources[1].0, 0,
        "the new source was never closed: {sources:?}"
    );
}

// Given: a snapshot whose second page is refused as stale (`resync_required`) while the stream stays
//        open
// When: the page reads it
// Then: the adapter saw exactly two requests of the event stream, one per generation, and the first
//       one was closed by the client (its body dropped, the server never ended it); none resumed; the
//       page becoming visible and online adds no request of any kind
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
    fixture
        .until_http("the old stream is closed", |http| {
            http.events().first().is_some_and(|seen| seen.end.is_some())
        })
        .await;
    quiet(1).await;
    assert_eq!(fixture.backend.count("query:read_snapshot"), 1);
    let events = fixture.http.events();
    assert_eq!(
        events.len(),
        2,
        "one request of the stream per generation: {events:?}"
    );
    assert_eq!(
        events[0].end,
        Some(End::Dropped),
        "the client closed the old stream; the server did not end it"
    );
    assert_eq!(events[1].end, None, "the new stream is still open");
    nothing_resumed(&events);
    until_first_source_closed(&page).await;
    one_source_per_request(&page, events.len()).await;
    let requests = fixture.http.len();
    page.evaluate(VISIBLE).await.unwrap();
    // No `Last-Event-ID` and no `after` in ten seconds, and no more than one stream per generation.
    quiet(10).await;
    let events = fixture.http.events();
    assert_eq!(events.len(), 2);
    nothing_resumed(&events);
    one_source_per_request(&page, events.len()).await;
    assert_eq!(
        fixture.http.len(),
        requests,
        "becoming visible while receiving asked for something: {:?}",
        fixture.http.all()
    );
    assert_eq!(fixture.backend.subscribes(), 2);
    assert_eq!(fixture.backend.resumed(), 0);
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: a session that is received
// When: the stream's last message is `ResyncRequired`
// Then: the page closed its first `EventSource` (observed in the page: closed at least once, state
//       CLOSED) and made one for the next generation; the page has two sources and the adapter saw
//       exactly two requests of the event stream, none with `Last-Event-ID` or `after`, for ten
//       seconds; becoming visible adds no request of any kind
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
    fixture
        .until_http("the old stream is over", |http| {
            http.events().first().is_some_and(|seen| seen.end.is_some())
        })
        .await;
    quiet(1).await;
    let events = fixture.http.events();
    assert_eq!(
        events.len(),
        2,
        "one request of the stream per generation: {events:?}"
    );
    nothing_resumed(&events);
    // The browser never closes an `EventSource` the server ended by itself: the client must have.
    until_first_source_closed(&page).await;
    one_source_per_request(&page, events.len()).await;
    let requests = fixture.http.len();
    page.evaluate(VISIBLE).await.unwrap();
    quiet(10).await;
    let events = fixture.http.events();
    assert_eq!(
        events.len(),
        2,
        "the browser reconnected a stream by itself: {events:?}"
    );
    nothing_resumed(&events);
    one_source_per_request(&page, events.len()).await;
    assert_eq!(
        fixture.http.len(),
        requests,
        "becoming visible while receiving asked for something: {:?}",
        fixture.http.all()
    );
    assert_eq!(fixture.backend.subscribes(), 2);
    assert_eq!(fixture.backend.resumed(), 0);
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: the real adapter, which refuses a request larger than it reads before the backend sees it
//        (413, no request id)
// When: the page sends a message that large, and then reconnects
// Then: the adapter saw exactly one POST of that size and answered it 413 without a request id; the
//       backend saw no command and, also after the reconnection, no receipt was asked for and
//       nothing was sent again: a refusal is not an unknown outcome
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_message_the_adapter_refuses_as_too_large_is_a_refusal_and_is_not_asked_about() {
    const LIMIT: usize = 4096;
    let fixture = Fixture::start(|config| config.max_request_bytes = LIMIT, false).await;
    let page = fixture.open().await;
    fixture
        .until("the snapshot is installed", |backend| {
            backend.subscribes() == 1 && backend.count("query:get_legacy_pending_questions") >= 1
        })
        .await;
    let too_large = |http: &HttpLog| {
        http.all()
            .into_iter()
            .filter(|seen| seen.method == "POST" && seen.content_length.is_some_and(|n| n > LIMIT))
            .collect::<Vec<_>>()
    };
    let glue = fixture.glue();
    until_connected(&page, &glue).await;
    let sent = page
        .evaluate(format!(
            r#"import("./{glue}").then((ui) => ui.send_text("proj-1", "thr-1", "x".repeat(20000)))"#
        ))
        .await
        .unwrap()
        .into_value::<bool>()
        .unwrap();
    assert!(sent, "the page queued the message");
    fixture
        .until_http("the adapter answered the message", |http| {
            too_large(http).iter().any(|seen| seen.refusal.is_some())
        })
        .await;
    let posted = too_large(&fixture.http);
    assert_eq!(posted.len(), 1, "one POST of that size: {posted:?}");
    assert_eq!(posted[0].status, Some(413), "{posted:?}");
    let refusal = posted[0]
        .refusal
        .clone()
        .expect("the refusal body was recorded");
    let body: Value = serde_json::from_str(&refusal).expect("the refusal is JSON");
    assert!(
        body.get("request_id").is_none() && body["payload"].get("request_id").is_none(),
        "the 413 of the adapter carries no request id: {refusal}"
    );
    // The reconnection that would ask about an unknown outcome: the stream ends, a new generation
    // is read, and the page is given time to show a receipt query or a second POST.
    fixture.backend.publish(
        0,
        2,
        json!({"type": "projection", "payload": {"type": "resync_required",
            "payload": {"reason": "epoch_changed"}}}),
    );
    fixture
        .until("the second generation is installed", |backend| {
            backend.subscribes() == 2 && backend.count("query:get_legacy_pending_questions") >= 2
        })
        .await;
    quiet(10).await;
    assert_eq!(
        too_large(&fixture.http).len(),
        1,
        "the message was sent again"
    );
    assert_eq!(
        fixture.backend.count("command:"),
        0,
        "413 is before the backend"
    );
    assert_eq!(fixture.backend.count("query:get_command_receipt"), 0);
    assert_eq!(fixture.backend.subscribes(), 2);
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}
