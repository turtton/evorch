//! Browser end-to-end test of the wasm web UI (`dist`, ADR 0045 plan v3 §2.6 and §3.1 "C2b
//! tests", chromium half).
//!
//! The dist `scripts/build-web-ui.sh` wrote (its directory is `EVORCH_WEB_UI_DIR`) is served under
//! `/` by the real adapter (`WebApp`'s router), in front of a scripted backend that records what
//! the page asks. When the build embedded the same dist (`EVORCH_WEB_DIST`, as in CI) the router is
//! the production one (`WebApp::new`, the one the core builds); otherwise the files are handed to
//! it. A layer outside the router records every HTTP request the page makes (method,
//! target, `Last-Event-ID`, `Content-Length`), the status and body of every refusal, and how each
//! response body ended (finished by the server, or dropped because the client closed it). Headless
//! Chromium starts the page under the policy of the wasm UI. What is checked is what the adapter
//! and the backend saw, never a timing:
//!
//! - the page starts with no policy violation, draws on its canvas and connects;
//! - the sealed product core (`EVORCH_PRODUCT_CORE_EXE`) serves that page under `/`: Chromium
//!   starts it with no policy violation, it draws its first frame and opens its event stream;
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
//! The tests of the input (plan v3 C5) drive the same page with real key, pointer and clipboard events
//! on a conversation the scripted backend holds, at the size of a phone (390 x 844 CSS pixels at a
//! device pixel ratio of 1: with a higher one the headless emulation hands the page a canvas of the
//! wrong size) and of a desktop. What the canvas draws is not an element of the page, so its few
//! buttons are tapped at the places the screenshots show them, and the effect is read from what the
//! backend, the adapter and `localStorage` saw:
//!
//! - **K10, B4**: the composer, the thread search, the find bar and the edit sheet are elements of the
//!   page that take the focus; Send and Paste leave it where it was;
//! - **drafts 1 to 7**: the draft key, a send, a reply that arrives later, a message in flight when
//!   the tab closed (receipt in the session it was sent in, resend byte for byte);
//! - a 413 is shown as not sent and its words can be restored; going back drops an edit sheet and
//!   what was typed in it.
//!
//! Ignored by default: it needs Chrome or Chromium (`CHROME`) and the dist. The CI `browser-e2e`
//! job runs it with `--run-ignored only`.

mod common;
#[path = "common/decisions_fixture.rs"]
mod decisions;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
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
use tokio::sync::{Notify, mpsc, watch};
use workbench_authority::IngressContext;
use workbench_protocol::envelope::{ReplyEnvelope, RequestEnvelope};
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::events::{EventEnvelope, Subscribe};
use workbench_protocol::handshake::ServerHello;
use workbench_protocol::ids::ClientId;
use workbench_web::{
    BackendSubscription, DistFile, WebApp, WebServerConfig, WebSession, WorkbenchBackend,
    dist_files,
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
    epoch: u64,
    after: Option<Value>,
    tx: mpsc::Sender<EventEnvelope>,
}

#[derive(Default)]
struct World {
    subscriptions: Vec<Subscription>,
    hello: Option<ServerHello>,
    /// What was asked, in order: `command:<type>` or `query:<type>`.
    requests: Vec<String>,
    /// The first snapshot has a second page, whose read is refused as stale.
    expire_second_page: bool,
    /// What the first snapshot holds (a project and a thread, for the tests that need a screen).
    items: Vec<Value>,
    /// The newest page of committed messages returned to the canvas.
    history: Vec<Value>,
    /// A lane detail shown over the conversation in the keyboard resize test.
    lane: Option<Value>,
    /// The reads of [`decisions::reply`] are answered.
    decisions: bool,
    /// The lane detail answered in place of the one of [`decisions::reply`].
    lane_detail: Option<Value>,
    /// Every query the backend received, as the request envelope.
    queries: Vec<Value>,
    /// The review setting a `/run` inherits from the project.
    sandbox_review: Option<Value>,
    thread_detail: Option<Value>,
    /// Every command the backend received, as the request envelope.
    commands: Vec<Value>,
    management_requests: usize,
    /// A command waits for its reply while this is set (the reply of a message that is in flight).
    hold_commands: bool,
    /// What the receipt of a command says (`{"type": "unknown"}` unless a test changes it).
    receipt: Option<Value>,
    /// Every command is refused for good (`busy`) while this is set.
    refuse_commands: bool,
}

#[derive(Default)]
struct Backend {
    world: Mutex<World>,
    /// Notified after every change of `world` that a test waits for: a request is recorded, a
    /// subscription is made.
    requests_changed: Notify,
}

/// Waits until `done` holds, woken by `changed`, which the owner of the state notifies after each
/// change. The notification is registered before `done` looks, so a change between the look and
/// the wait is not lost.
async fn wait_for_change(changed: &Notify, mut done: impl FnMut() -> bool) {
    loop {
        let notified = changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if done() {
            return;
        }
        notified.await;
    }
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

    async fn wait_for_requests(&self, what: &str, count: usize) {
        wait_for_change(&self.requests_changed, || self.count(what) >= count).await;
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
        let subscription = &world.subscriptions[index];
        let envelope: EventEnvelope = serde_json::from_value(json!({
            "subscription_id": format!("sub-{index}"),
            "cursor": {"core_epoch": subscription.epoch.to_string(), "sequence": sequence.to_string()},
            "event": event,
        }))
        .unwrap();
        subscription.tx.try_send(envelope).unwrap();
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
        {
            let mut world = self.world.lock().unwrap();
            if request.body.admin_action().is_some() {
                world.management_requests += 1;
            }
            // A context read is logged with the group it asks about.
            let group = value["payload"]["payload"]["payload"]["group_id"].as_str();
            world.requests.push(match group {
                Some(group) if name == "get_question_group_context" => {
                    format!("{kind}:{name}:{group}")
                }
                _ => format!("{kind}:{name}"),
            });
            if kind == "command" {
                world.commands.push(value.clone());
            } else {
                world.queries.push(value.clone());
            }
        }
        self.requests_changed.notify_waiters();
        if kind == "command" {
            while self.world.lock().unwrap().hold_commands {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let mut world = self.world.lock().unwrap();
        let mut reply = match (kind.as_str(), name.as_str()) {
            ("command", _) if world.refuse_commands => refused("busy", "never"),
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
                    "state": world.receipt.clone().unwrap_or_else(|| json!({"type": "unknown"}))}),
            ),
            ("query", "get_new_thread_defaults") => query_reply(
                "workspace",
                "new_thread_defaults",
                json!({"project": value["payload"]["payload"]["payload"]["project"],
                    "sandbox_review": world.sandbox_review}),
            ),
            ("query", "get_thread_detail") if world.thread_detail.is_some() => query_reply(
                "workspace",
                "thread_detail",
                world.thread_detail.clone().unwrap(),
            ),
            ("query", "get_project_layout") => query_reply(
                "workspace",
                "project_layout",
                json!({"uncategorized": [], "categories": [], "revision": "1"}),
            ),
            ("query", "get_lane") if let Some(detail) = &world.lane_detail => {
                query_reply("lanes", "lane", detail.clone())
            }
            ("query", _)
                if world.decisions
                    && let Some((namespace, kind, payload)) =
                        decisions::reply(&name, &value["payload"]["payload"]["payload"]) =>
            {
                query_reply(namespace, kind, payload)
            }
            ("query", "list_lanes") if let Some(lane) = &world.lane => query_reply(
                "lanes",
                "lanes",
                json!({"items": [lane["summary"]], "snapshot_revision": "1"}),
            ),
            ("query", "get_lane") if let Some(lane) = &world.lane => {
                query_reply("lanes", "lane", lane.clone())
            }
            ("query", "read_committed_history") => query_reply(
                "conversation",
                "committed_history",
                json!({"items": world.history, "snapshot_revision": "1"}),
            ),
            ("query", "get_input_receipts") if world.lane.is_some() => query_reply(
                "conversation",
                "input_receipts",
                json!({"items": [], "snapshot_revision": "1"}),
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
        let epoch = world.hello.as_ref().map_or_else(
            || common::server_hello().instance_epoch.0,
            |hello| hello.instance_epoch.0,
        );
        world.subscriptions.push(Subscription {
            epoch,
            after: subscribe
                .after
                .map(|after| serde_json::to_value(after).unwrap()),
            tx,
        });
        self.requests_changed.notify_waiters();
        // The first read has a second page when the test wants it refused as stale.
        let more = world.expire_second_page;
        let mut started = json!({
            "subscription_id": format!("sub-{index}"),
            "snapshot_id": format!("snap-{index}"),
            "high_water": {"core_epoch": epoch.to_string(), "sequence": "1"},
            "initial_page": {"items": world.items.clone(), "snapshot_revision": "1"},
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
        Ok(self
            .world
            .lock()
            .unwrap()
            .hello
            .clone()
            .unwrap_or_else(common::server_hello))
    }
}

const PROBE: &str = r##"
window.__problems = [];
document.addEventListener("webglcontextcreationerror", e => window.__glError = e.statusMessage, true);
document.addEventListener("securitypolicyviolation", (e) => window.__problems.push(`csp ${e.violatedDirective} ${e.blockedURI}`));
window.addEventListener("error", (e) => window.__problems.push(`error ${e.message}`));
window.addEventListener("unhandledrejection", (e) => window.__problems.push(`rejection ${e.reason}`));
// Same-document storage writes emit no storage event. Setting value from script likewise
// emits no input event. Notify after the writer returns, outside any active Wasm borrow.
(() => {
  const changed = () => queueMicrotask(() => window.dispatchEvent(new Event("evorch-test-state")));
  for (const key of ["setItem", "removeItem"]) {
    const change = Storage.prototype[key];
    Storage.prototype[key] = function (...args) {
      const result = change.apply(this, args);
      changed();
      return result;
    };
  }
  for (const Kind of [HTMLInputElement, HTMLTextAreaElement]) {
    const value = Object.getOwnPropertyDescriptor(Kind.prototype, "value");
    Object.defineProperty(Kind.prototype, "value", {
      ...value,
      set(text) {
        value.set.call(this, text);
        changed();
      },
    });
  }
})();
// Every EventSource the page makes, and every close() of it: what the client did with its streams.
window.__sse = [];
(() => {
  const Native = window.EventSource, close = Native.prototype.close, seen = new Map();
  Native.prototype.close = function () {
    seen.get(this)?.closes.push(this.readyState);
    const result = close.call(this);
    window.dispatchEvent(new Event("evorch-test-state"));
    return result;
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

/// Launches the browser. The receiver turns `true` when the connection to it has ended (Chromium
/// exited or crashed), which no wait of a test could otherwise tell from a wait for an event that
/// is yet to come.
async fn launch_browser(profile: &std::path::Path) -> (Browser, watch::Receiver<bool>) {
    let mut config = BrowserConfig::builder()
        .new_headless_mode()
        .user_data_dir(profile)
        .viewport(Viewport {
            width: 390,
            height: 844,
            device_scale_factor: Some(1.0),
            emulating_mobile: true,
            is_landscape: false,
            has_touch: true,
        })
        .launch_timeout(Duration::from_secs(120))
        .request_timeout(Duration::from_secs(300))
        .args([
            "no-first-run",
            "enable-unsafe-swiftshader",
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
    let (gone_tx, gone) = watch::channel(false);
    tokio::spawn(async move {
        while handler.next().await.is_some() {}
        let _ = gone_tx.send(true);
    });
    (browser, gone)
}

struct Fixture {
    backend: Arc<Backend>,
    http: Arc<HttpLog>,
    server: tokio::task::JoinHandle<()>,
    _app: WebApp,
    base: String,
    dir: PathBuf,
    browser: Browser,
    browser_gone: watch::Receiver<bool>,
    _profile: tempfile::TempDir,
}

impl Fixture {
    async fn start(configure: impl FnOnce(&mut WebServerConfig), expire_second_page: bool) -> Self {
        Self::start_with(configure, expire_second_page, |_| {}).await
    }

    async fn start_with(
        configure: impl FnOnce(&mut WebServerConfig),
        expire_second_page: bool,
        setup: impl FnOnce(&mut World),
    ) -> Self {
        let (files, dir) = dist();
        let backend = Arc::new(Backend::default());
        {
            let mut world = backend.world.lock().unwrap();
            world.expire_second_page = expire_second_page;
            setup(&mut world);
        }
        let mut config = WebServerConfig {
            enabled: true,
            bind: "127.0.0.1:0".parse().unwrap(),
            ..WebServerConfig::default()
        };
        configure(&mut config);
        // With the dist embedded in this build (`EVORCH_WEB_DIST`, the same files as the directory)
        // the page is served by the production constructor, the router the core builds; without it
        // the files of the directory are handed to the router.
        let app = if dist_files().is_empty() {
            WebApp::with_dist(&config, Arc::clone(&backend), files).unwrap()
        } else {
            let mut embedded: Vec<&str> = dist_files().iter().map(|file| file.path).collect();
            let mut on_disk: Vec<&str> = files.iter().map(|file| file.path).collect();
            embedded.sort_unstable();
            on_disk.sort_unstable();
            assert_eq!(
                embedded, on_disk,
                "EVORCH_WEB_DIST and EVORCH_WEB_UI_DIR are the same dist"
            );
            WebApp::new(&config, Arc::clone(&backend)).unwrap()
        };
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
        let (browser, browser_gone) = launch_browser(profile.path()).await;
        Self {
            backend,
            http,
            server,
            _app: app,
            base,
            dir,
            browser,
            browser_gone,
            _profile: profile,
        }
    }

    /// Open the page of the wasm UI, with the probe of policy violations installed first.
    async fn open(&self) -> Page {
        self.open_at("").await
    }

    /// Opens the page of the wasm UI with the probe of `open` and [`FIRST_DRAW`], so that
    /// [`first_draw`] can wait for the canvas's first draw call. With `without_webgl2` the canvas
    /// refuses a `webgl2` context, like a browser that has none.
    async fn open_watching_draws(&self, without_webgl2: bool) -> Page {
        let page = self.browser.new_page("about:blank").await.unwrap();
        page.evaluate_on_new_document(PROBE).await.unwrap();
        page.evaluate_on_new_document(FIRST_DRAW).await.unwrap();
        if without_webgl2 {
            page.evaluate_on_new_document(NO_WEBGL2).await.unwrap();
        }
        page.goto(format!("{}/", self.base)).await.unwrap();
        page
    }

    /// Opens the page at `hash` (`#/t/thr-1`), with the probe installed.
    async fn open_at(&self, hash: &str) -> Page {
        self.open_with_probe(hash, None).await
    }

    async fn open_with_probe(&self, hash: &str, extra: Option<String>) -> Page {
        let page = self.browser.new_page("about:blank").await.unwrap();
        page.evaluate_on_new_document(PROBE).await.unwrap();
        if let Some(probe) = extra {
            page.evaluate_on_new_document(probe).await.unwrap();
        }
        page.goto(format!("{}/{hash}", self.base)).await.unwrap();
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

    /// Waits for a condition of the backend, which notifies each request and subscription it
    /// records. There is no deadline: a condition that never comes is the runner's to end (the
    /// slow-timeout of nextest), except that the browser going away is reported with what the
    /// backend saw.
    async fn until(&self, what: &str, done: impl Fn(&Backend) -> bool) {
        eprintln!("waiting for: {what}");
        let mut gone = self.browser_gone.clone();
        tokio::select! {
            () = wait_for_change(&self.backend.requests_changed, || done(&self.backend)) => {}
            _ = gone.wait_for(|gone| *gone) => panic!(
                "the browser went away before: {what}; requests: {:?}",
                self.backend.world.lock().unwrap().requests
            ),
        }
    }

    /// Waits for a condition of the HTTP log (what the adapter saw), which notifies each change.
    async fn until_http(&self, what: &str, done: impl Fn(&HttpLog) -> bool) {
        eprintln!("waiting for: {what}");
        let mut gone = self.browser_gone.clone();
        tokio::select! {
            () = wait_for_change(&self.http.1, || done(&self.http)) => {}
            _ = gone.wait_for(|gone| *gone) => panic!(
                "the browser went away before: {what}; http: {:?}",
                self.http.all()
            ),
        }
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
    /// The bytes of a POST, as the page sent them.
    request_body: Option<String>,
    /// The body of a refusal (status 400 and above).
    refusal: Option<String>,
    end: Option<End>,
}

/// What the adapter saw, and a notification for each change of it.
#[derive(Default)]
struct HttpLog(Mutex<Vec<Seen>>, Notify);

impl HttpLog {
    fn all(&self) -> Vec<Seen> {
        self.0.lock().unwrap().clone()
    }

    /// The requests that make or test the connection (`health` and the event stream). The screen
    /// asks the core for its own data all the time, which is not what these tests watch.
    fn connection_requests(&self) -> usize {
        self.all()
            .iter()
            .filter(|seen| {
                seen.target.starts_with("/api/v1/health")
                    || seen.target.starts_with("/api/v1/events")
            })
            .count()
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
        self.1.notify_waiters();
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
        request_body: None,
        refusal: None,
        end: None,
    });
    let index = seen.len() - 1;
    drop(seen);
    log.1.notify_waiters();
    index
}

async fn record(State(log): State<Arc<HttpLog>>, request: Request, next: Next) -> Response {
    let index = begin(&log, &request);
    let request = if request.method() == "POST" {
        let (parts, body) = request.into_parts();
        let bytes = body
            .collect()
            .await
            .map(|body| body.to_bytes())
            .unwrap_or_default();
        log.update(index, |seen| {
            seen.request_body = Some(String::from_utf8_lossy(&bytes).into_owned());
        });
        Request::from_parts(parts, Body::from(bytes))
    } else {
        request
    };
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

/// Resolves `window.__firstDraw` with the kind and the `antialias` attribute of the context that
/// makes the first draw call on the page's canvas: the page's own notification, so a test does
/// not poll for a paint.
const FIRST_DRAW: &str = r##"
window.__firstDraw = new Promise((resolve) => {
  for (const Kind of [window.WebGLRenderingContext, window.WebGL2RenderingContext]) {
    if (!Kind) continue;
    for (const name of ["drawElements", "drawArrays"]) {
      const native = Kind.prototype[name];
      Kind.prototype[name] = function (...args) {
        if (this.canvas.id === "evorch-canvas") {
          resolve({
            webgl2: typeof WebGL2RenderingContext !== "undefined" && this instanceof WebGL2RenderingContext,
            antialias: this.getContextAttributes().antialias,
          });
        }
        return native.apply(this, args);
      };
    }
  }
});
"##;

/// A browser without WebGL2: the canvas answers `getContext("webgl2")` with `null`.
const NO_WEBGL2: &str = r##"
(() => {
  const get = HTMLCanvasElement.prototype.getContext;
  HTMLCanvasElement.prototype.getContext = function (kind, ...rest) {
    return kind === "webgl2" ? null : get.call(this, kind, ...rest);
  };
})();
"##;

/// Waits for the first draw call on the canvas (see [`FIRST_DRAW`]).
async fn first_draw(page: &Page) -> Value {
    page.evaluate("window.__firstDraw")
        .await
        .unwrap()
        .into_value()
        .unwrap()
}

/// Counts the draw calls on the canvas in `window.__canvasDraws` and announces each one with
/// `evorch-test-state`, so that a test waits for the next picture instead of polling for it.
const COUNT_DRAWS: &str = r##"
window.__canvasDraws = 0;
for (const Kind of [window.WebGLRenderingContext, window.WebGL2RenderingContext]) {
  if (!Kind) continue;
  for (const name of ["drawElements", "drawArrays"]) {
    const native = Kind.prototype[name];
    Kind.prototype[name] = function (...args) {
      const result = native.apply(this, args);
      if (this.canvas.id === "evorch-canvas") {
        window.__canvasDraws++;
        window.dispatchEvent(new Event("evorch-test-state"));
      }
      return result;
    };
  }
}
"##;

/// Waits until the canvas of the page shows something: its screenshot is larger than that of the
/// same page whose scripts did not run. Returns the two sizes. The page has [`COUNT_DRAWS`]
/// installed: a screenshot that shows too little is taken again after the canvas draws again.
async fn painted(browser: &Browser, base: &str, page: &Page) -> (usize, usize) {
    let blank = browser.new_page("about:blank").await.unwrap();
    let (drawn, empty) = until_shown(blank, base, page).await;
    if let Some(dir) = std::env::var_os("WORKBENCH_WEB_SCREENSHOT_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(PathBuf::from(&dir).join("wasm-ui.png"), &drawn).unwrap();
    }
    (drawn.len(), empty)
}

/// Waits as [`painted`] does, with `blank` as the page whose scripts do not run; it has the size
/// of `page`. Returns the screenshot of `page` and the size of the blank one.
async fn until_shown(blank: Page, base: &str, page: &Page) -> (Vec<u8>, usize) {
    eprintln!("waiting for canvas paint");
    let empty = blank_size(blank, base).await;
    let mut drawn;
    loop {
        // Counted before the screenshot, so that a draw during it is not missed.
        let (counted, state): (u64, Value) = js(
            page,
            "[window.__canvasDraws, {problems: window.__problems, glError: window.__glError}]",
        )
        .await;
        drawn = shot(page.clone()).await;
        if drawn.len() > empty + empty / 2 {
            break;
        }
        eprintln!(
            "waiting for canvas paint: {} bytes vs {empty} blank, {counted} draws; {state}",
            drawn.len()
        );
        wait_for_web_state(page, &format!("window.__canvasDraws > {counted}")).await;
    }
    (drawn, empty)
}

async fn blank_size(blank: Page, base: &str) -> usize {
    blank
        .execute(
            chromiumoxide::cdp::browser_protocol::emulation::SetScriptExecutionDisabledParams::new(
                true,
            ),
        )
        .await
        .unwrap();
    blank.goto(format!("{base}/")).await.unwrap();
    shot(blank).await.len()
}

// Given: the dist served under / by the real adapter, with the policy of the wasm UI
// When: Chromium starts it
// Then: no policy violation (CSP, Trusted Types, `style-src-attr`), no error; the page draws on its
//       canvas and connects: a subscription, the snapshot and nothing else is asked for
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_wasm_page_starts_under_the_policy_and_connects() {
    let fixture = Fixture::start(|_| {}, false).await;
    let started = std::time::Instant::now();
    let page = fixture.open_watching_draws(false).await;
    // The page asks its first query only after the subscription has been made; the backend
    // notifies each request it records.
    fixture.backend.wait_for_requests("query:", 1).await;
    assert_eq!(
        fixture.backend.subscribes(),
        1,
        "a query came before the subscription"
    );
    // Navigation to the first query on loopback, for the size report.
    eprintln!(
        "wasm page: first query after {} ms",
        started.elapsed().as_millis()
    );
    // The first draw call on the canvas names the context eframe really draws with: WebGL2 (no
    // fallback to WebGL1 is accepted here) and made without MSAA (`create_context_without_msaa`).
    let drawn = first_draw(&page).await;
    assert_eq!(problems(&page).await, json!([]));
    assert_eq!(drawn["webgl2"], json!(true), "the canvas draws on {drawn}");
    assert_eq!(
        drawn["antialias"],
        json!(false),
        "the canvas draws on {drawn}"
    );
    assert_eq!(fixture.backend.subscribes(), 1);
    assert_eq!(fixture.backend.resumed(), 0);
    let manifest: Value = js(
        &page,
        r#"fetch(document.querySelector('link[rel="manifest"]').href).then(r => r.json())"#,
    )
    .await;
    assert_eq!(manifest["start_url"], "/");
    assert_eq!(manifest["scope"], "/");
    assert_eq!(manifest["display"], "standalone");
    let icon = manifest["icons"][0]["src"].as_str().unwrap();
    assert_eq!(icon, "/icon.svg", "keep the installed shortcut's icon URL");
    let icon_type: String = js(
        &page,
        r#"fetch("/icon.svg").then(r => r.headers.get("content-type"))"#,
    )
    .await;
    assert_eq!(icon_type, "image/svg+xml");
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: a browser without WebGL2 (the canvas refuses a `webgl2` context)
// When: the wasm page starts
// Then: eframe draws on a WebGL1 context that was made without MSAA too
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_wasm_page_without_webgl2_draws_on_a_context_without_msaa() {
    let fixture = Fixture::start(|_| {}, false).await;
    let page = fixture.open_watching_draws(true).await;
    let drawn = first_draw(&page).await;
    assert_eq!(drawn["webgl2"], json!(false), "the canvas draws on {drawn}");
    assert_eq!(
        drawn["antialias"],
        json!(false),
        "the canvas draws on {drawn}"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_admin_address_never_starts_a_management_request() {
    // The regular app router, without a privileged principal or management fixture.
    let fixture = Fixture::start(|_| {}, false).await;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.goto(format!("{}/next/#/admin", fixture.base))
        .await
        .unwrap();
    assert_eq!(
        js::<String>(&page, "location.pathname + location.hash").await,
        "/#/admin",
        "the preview redirect preserves a bookmarked route"
    );
    fixture
        .until_http("the ordinary startup query was answered", |http| {
            http.all()
                .iter()
                .any(|entry| entry.target == "/api/v1/request" && entry.end == Some(End::Finished))
        })
        .await;
    // Give the page a frame to render after settling its normal connection. There is no
    // management completion event: the desired behavior is that no operation was started.
    let _: bool = js(
        &page,
        "new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))",
    )
    .await;
    assert_eq!(problems(&page).await, json!([]));
    assert_eq!(fixture.backend.subscribes(), 1);
    let management_requests = fixture.backend.world.lock().unwrap().management_requests;
    assert_eq!(management_requests, 0);
    // begin logs the target before record has collected the POST body. Freeze the set of
    // requests under test so another startup query cannot race the body checks below.
    let count = fixture.http.0.lock().unwrap().len();
    fixture
        .until_http("the observed startup request bodies are recorded", |http| {
            http.0.lock().unwrap()[..count].iter().all(|entry| {
                entry.target != "/api/v1/request"
                    || entry.method != "POST"
                    || entry.request_body.is_some()
            })
        })
        .await;
    let http = fixture.http.all();
    let http = &http[..count];
    assert!(
        http.iter()
            .all(|entry| !entry.target.contains("scope=management")),
        "{http:?}"
    );
    for entry in http
        .iter()
        .filter(|entry| entry.target == "/api/v1/request")
    {
        let envelope: RequestEnvelope =
            serde_json::from_str(entry.request_body.as_deref().unwrap()).unwrap();
        assert!(envelope.body.admin_action().is_none(), "{envelope:?}");
    }
    fixture.shutdown().await;
}

/// The sealed product core (`EVORCH_PRODUCT_CORE_EXE`), started on a loopback port in a temporary
/// directory with its Web listener on, as the smoke of `scripts/web-ui-check.sh` starts it. It is
/// killed when this is dropped.
struct ProductCore {
    child: std::process::Child,
    address: String,
    _dir: tempfile::TempDir,
}

impl ProductCore {
    async fn start() -> Self {
        use std::io::BufRead;
        let exe = std::env::var_os("EVORCH_PRODUCT_CORE_EXE")
            .expect("EVORCH_PRODUCT_CORE_EXE names the sealed product core");
        let dir = tempfile::tempdir().unwrap();
        for sub in ["runtime", "state"] {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join(sub);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(
            dir.path().join("config.toml"),
            "version = 3\n[web]\nenabled = true\nport = 0\n[core]\nidle_grace_secs = 3600\n",
        )
        .unwrap();
        let mut child = std::process::Command::new(exe)
            .args(["--config-dir"])
            .arg(dir.path())
            .args(["--foreground", "--web"])
            .env("XDG_RUNTIME_DIR", dir.path().join("runtime"))
            .env("XDG_STATE_HOME", dir.path().join("state"))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!(
                    "unix:path={}",
                    dir.path().join("runtime/absent-user-bus.sock").display()
                ),
            )
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::fs::File::create(dir.path().join("stderr")).unwrap())
            .spawn()
            .expect("start the product core");
        let stdout = child.stdout.take().unwrap();
        let line = tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            std::io::BufReader::new(stdout)
                .read_line(&mut line)
                .unwrap();
            line
        })
        .await
        .unwrap();
        let address = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|ready| ready["web"].as_str().map(str::to_owned))
            .unwrap_or_else(|| {
                let stderr = std::fs::read_to_string(dir.path().join("stderr")).unwrap_or_default();
                panic!("the core's readiness line names no web address: {line:?}; stderr: {stderr}")
            });
        Self {
            child,
            address,
            _dir: dir,
        }
    }
}

impl Drop for ProductCore {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Given: the sealed product core, which serves the wasm UI under / (V1: the real dist on the
//        production router under the production policy)
// When: Chromium starts /
// Then: no policy violation (CSP, Trusted Types, `style-src-attr`), no error; the policy of the
//       answer adds `'wasm-unsafe-eval'` and nothing else that evaluates; the page draws its first
//       frame on its canvas and opens its event stream on the core
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the sealed product core; run with --run-ignored only (CI browser-e2e job)"]
async fn the_product_core_serves_the_wasm_page_under_its_policy() {
    let core = ProductCore::start().await;
    let base = format!("http://{}", core.address);
    let profile = tempfile::tempdir().unwrap();
    let (browser, _gone) = launch_browser(profile.path()).await;
    let started = std::time::Instant::now();
    let page = browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document(COUNT_DRAWS).await.unwrap();
    page.goto(format!("{base}/")).await.unwrap();
    let (drawn, empty) = painted(&browser, &base, &page).await;
    // Navigation to the first frame on loopback, for the size report.
    eprintln!(
        "wasm page of the product core: first frame after {} ms",
        started.elapsed().as_millis()
    );
    assert!(
        drawn > empty + empty / 2,
        "the canvas shows nothing: {drawn} bytes against {empty} for the blank page"
    );
    until_js(
        &page,
        "the event stream of the core is open",
        r#"window.__sse.some((s) => s.url.includes("/api/v1/events"))"#,
    )
    .await;
    assert_eq!(problems(&page).await, json!([]));
    let policy: String = js(
        &page,
        r#"fetch("/").then((r) => r.headers.get("content-security-policy"))"#,
    )
    .await;
    assert!(
        policy.contains("script-src 'self' 'wasm-unsafe-eval';"),
        "{policy}"
    );
    assert!(
        policy.contains("require-trusted-types-for 'script'"),
        "{policy}"
    );
    for forbidden in ["'unsafe-inline'", "'unsafe-eval'", "'unsafe-hashes'"] {
        assert!(!policy.contains(forbidden), "{forbidden}: {policy}");
    }
    drop(browser);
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
    until_js(
        page,
        "the client closes its first event source",
        "window.__sse[0] !== undefined && window.__sse[0].closes.length >= 1
            && window.__sse[0].state() === 2",
    )
    .await;
}

/// Waits until the page has installed a session. An action made before is refused and its input
/// kept, so a message is sent only after this. Installing the session requests a repaint but
/// need not change the DOM, so these pages also install [`connected_paint_probe`].
async fn until_connected(page: &Page, glue: &str) {
    settle(
        page,
        "the page installs a session",
        &format!(r#"import("./{glue}").then((ui) => ({WAIT_IN_PAGE})(() => ui.is_connected()))"#),
    )
    .await;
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
    let requests = fixture.http.connection_requests();
    page.evaluate(VISIBLE).await.unwrap();
    // No `Last-Event-ID` and no `after` in ten seconds, and no more than one stream per generation.
    quiet(10).await;
    let events = fixture.http.events();
    assert_eq!(events.len(), 2);
    nothing_resumed(&events);
    one_source_per_request(&page, events.len()).await;
    assert_eq!(
        fixture.http.connection_requests(),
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
    let requests = fixture.http.connection_requests();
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
        fixture.http.connection_requests(),
        requests,
        "becoming visible while receiving asked for something: {:?}",
        fixture.http.all()
    );
    assert_eq!(fixture.backend.subscribes(), 2);
    assert_eq!(fixture.backend.resumed(), 0);
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_restart_banner_reloads_the_same_conversation_and_keeps_its_draft() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let page = fixture
        .open_with_probe("#/t/thr-1", Some(connected_paint_probe(&fixture.glue())))
        .await;
    until_composer(&page).await;
    until_connected(&page, &fixture.glue()).await;
    click(&page, &field("composer")).await;
    page.find_element(field("composer"))
        .await
        .unwrap()
        .type_str("draft through restart")
        .await
        .unwrap();
    until_stored(&page, DRAFT, Some("draft through restart")).await;
    let mut hello = common::server_hello();
    hello.instance_epoch.0 += 1;
    fixture.backend.world.lock().unwrap().hello = Some(hello);
    fixture.backend.publish(
        0,
        2,
        json!({"type": "projection", "payload": {"type": "subscription_closed",
            "payload": {"reason": "core_shutting_down"}}}),
    );
    fixture
        .until("the restarted core is subscribed", |backend| {
            backend.subscribes() == 2
        })
        .await;
    until_first_source_closed(&page).await;
    until_connected(&page, &fixture.glue()).await;
    // The mobile top bar is a 44pt touch row; Reload is at the right of the warning
    // row below it. The kittest checks its label in both shells.
    let _: bool = js(
        &page,
        "new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))",
    )
    .await;
    touch_at(&page, 351.0, 74.0).await;
    fixture
        .until_http("Reload navigates to the same page", |http| {
            http.all()
                .iter()
                .filter(|entry| entry.target == "/")
                .count()
                == 2
        })
        .await;
    fixture
        .until("the new page opens its own session", |backend| {
            backend.subscribes() == 3
        })
        .await;
    until_hash(&page, "#/t/thr-1").await;
    until_composer(&page).await;
    until_value(&page, &field("composer"), "draft through restart").await;
    assert_eq!(problems(&page).await, json!([]));
    assert!(sent_texts(&fixture.backend).is_empty());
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
    let page = fixture
        .open_with_probe("", Some(connected_paint_probe(&fixture.glue())))
        .await;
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

// ---- the input of the screen (plan v3 C5, B4, K10, drafts) ---------------------------------

/// A project and a thread in the first snapshot, so that the page has a conversation to type in.
fn with_a_thread(world: &mut World) {
    let core_status = serde_json::to_value(common::core_status()).unwrap();
    world.items = vec![json!({"type": "core_status", "payload": core_status})];
    world.items.extend(decisions::thread_items());
}

async fn js<T: serde::de::DeserializeOwned>(page: &Page, expression: &str) -> T {
    page.evaluate(expression)
        .await
        .unwrap_or_else(|error| panic!("{expression}: {error}"))
        .into_value()
        .unwrap_or_else(|error| panic!("{expression}: {error}"))
}

/// Waits until `expression` is true in the page.
/// The page's Send is off for a moment after a message went out (so that Queue turning into Stop
/// is not pressed twice by one double tap); a test that sends again waits for it.
async fn until_send_is_on(page: &Page) {
    until_js(
        page,
        "the button is on again after the last send",
        r#"!document.querySelector('[data-evorch-button="composer-send"]').disabled"#,
    )
    .await;
}

/// A function of the page that takes `check`, a function that says whether the awaited state is
/// there, and returns a promise that is resolved once it is. `check` is tried at once and then
/// whenever the page announces a change: a mutation of the document, an input, focus, scroll or
/// resize event, the viewport or address changing, or a test probe's `evorch-test-state`.
/// A `check` that throws has not held yet.
const WAIT_IN_PAGE: &str = r##"(check) => new Promise((resolve) => {
    let finished = false;
    const holds = () => { try { return check() === true; } catch { return false; } };
    const listeners = [[window, ["input", "change", "focusin", "focusout", "scroll", "resize",
        "selectionchange", "popstate", "hashchange", "storage", "visibilitychange", "evorch-test-state"]],
        [window.visualViewport, ["resize", "scroll"]], [window.navigation, ["currententrychange"]]]
        .filter(([target]) => target);
    const test = () => {
        if (finished || !holds()) return;
        finished = true;
        observer.disconnect();
        for (const [target, names] of listeners) {
            for (const name of names) target.removeEventListener(name, test, true);
        }
        resolve(true);
    };
    const observer = new MutationObserver(test);
    observer.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
    for (const [target, names] of listeners) {
        for (const name of names) target.addEventListener(name, test, true);
    }
    test();
})"##;

/// Evaluates `promise`, an expression of a promise that settles when the awaited state is there
/// (see [`WAIT_IN_PAGE`]), and returns when it does. There is no deadline: a state that never comes
/// is the runner's to end (the slow-timeout of nextest). A page that navigates meanwhile is waited
/// on in its new document. Any other failure of the evaluation (the page crashed or was closed) is
/// reported with the state of the page.
async fn settle(page: &Page, what: &str, promise: &str) {
    eprintln!("waiting for: {what}");
    loop {
        let evaluated = page
            .evaluate_expression(
                EvaluateParams::builder()
                    .expression(promise)
                    .await_promise(true)
                    .return_by_value(true)
                    .build()
                    .unwrap(),
            )
            .await;
        let Err(error) = evaluated else { return };
        let reason = error.to_string();
        if reason.contains("navigated")
            || reason.contains("destroyed")
            || reason.contains("Cannot find context")
        {
            let _ = page.wait_for_navigation().await;
            continue;
        }
        let state = page
            .evaluate(
                r#"({problems: window.__problems, glError: window.__glError,
                    sources: window.__sse?.map((e) => ({closes: e.closes.length, state: e.state()})),
                    active: document.activeElement.outerHTML.slice(0, 120),
                    elements: [...document.querySelectorAll("[data-evorch-field],[data-evorch-button]")]
                      .map((e) => `${e.dataset.evorchField ?? e.dataset.evorchButton}:${getComputedStyle(e).display}`)})"#,
            )
            .await
            .map_or_else(
                |error| format!("unreadable: {error}"),
                |state| state.value().map_or_else(String::new, ToString::to_string),
            );
        panic!("never happened: {what}: {promise}; failed: {reason}; page: {state}");
    }
}

/// Waits until `expression` is true in the page (see [`WAIT_IN_PAGE`] for what wakes the check).
async fn until_js(page: &Page, what: &str, expression: &str) {
    settle(
        page,
        what,
        &format!("({WAIT_IN_PAGE})(() => ({expression}))"),
    )
    .await;
}

/// The element of the page that stands for field `key`, as a selector.
fn field(key: &str) -> String {
    format!(r#"[data-evorch-field="{key}"]"#)
}

fn button(key: &str) -> String {
    format!(r#"[data-evorch-button="{key}"]"#)
}

/// The `data-evorch-field` or `data-evorch-button` of the element that has the keyboard focus, or
/// what else has it.
async fn focused(page: &Page) -> String {
    js(
        page,
        r#"(() => { const e = document.activeElement;
            return e.dataset.evorchField ?? e.dataset.evorchButton ?? e.tagName; })()"#,
    )
    .await
}

async fn value(page: &Page, selector: &str) -> String {
    js(
        page,
        &format!(r#"document.querySelector('{selector}')?.value ?? null"#),
    )
    .await
}

async fn chord(page: &Page, key: &str, code: &str, key_code: i64, modifiers: i64) {
    use chromiumoxide::cdp::browser_protocol::input::{
        DispatchKeyEventParams, DispatchKeyEventType,
    };
    for kind in [
        DispatchKeyEventType::RawKeyDown,
        DispatchKeyEventType::KeyUp,
    ] {
        page.execute(
            DispatchKeyEventParams::builder()
                .r#type(kind)
                .key(key)
                .code(code)
                .windows_virtual_key_code(key_code)
                .modifiers(modifiers)
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    }
}

/// Ctrl+`key` (modifiers: 2 is Ctrl).
async fn ctrl(page: &Page, letter: char) {
    let upper = letter.to_ascii_uppercase();
    chord(
        page,
        &letter.to_string(),
        &format!("Key{upper}"),
        upper as i64,
        2,
    )
    .await;
}

async fn escape(page: &Page) {
    chord(page, "Escape", "Escape", 27, 0).await;
}

async fn click(page: &Page, selector: &str) {
    page.find_element(selector)
        .await
        .unwrap_or_else(|error| panic!("{selector}: {error}"))
        .click()
        .await
        .unwrap();
}

/// A finger on the middle of `selector`: touch start, then touch end (what a phone sends before the
/// click).
async fn touch(page: &Page, selector: &str) {
    let point = page
        .find_element(selector)
        .await
        .unwrap_or_else(|error| panic!("{selector}: {error}"))
        .clickable_point()
        .await
        .unwrap();
    touch_at(page, point.x, point.y).await;
}

async fn touch_at(page: &Page, x: f64, y: f64) {
    use chromiumoxide::cdp::browser_protocol::input::{
        DispatchTouchEventParams, DispatchTouchEventType, TouchPoint,
    };
    let start = DispatchTouchEventParams::new(
        DispatchTouchEventType::TouchStart,
        vec![TouchPoint::new(x, y)],
    );
    page.execute(start).await.unwrap();
    page.execute(TOUCH_END).await.unwrap();
}

/// `Input.dispatchTouchEvent` of type `touchEnd`. The typed parameters leave out the empty list of
/// touch points, which the protocol requires.
#[derive(serde::Serialize)]
struct TouchEnd {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "touchPoints")]
    touch_points: [u8; 0],
}

const TOUCH_END: TouchEnd = TouchEnd {
    kind: "touchEnd",
    touch_points: [],
};

impl chromiumoxide::types::Method for TouchEnd {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        "Input.dispatchTouchEvent".into()
    }
}

impl chromiumoxide::types::Command for TouchEnd {
    type Response = Value;
}

/// Waits for the composer to stand over the conversation and returns when it is shown.
async fn until_composer(page: &Page) {
    until_js(
        page,
        "the composer is shown",
        &format!(
            r#"(() => {{ const e = document.querySelector('{}');
                return !!e && getComputedStyle(e).display !== 'none'; }})()"#,
            field("composer")
        ),
    )
    .await;
}

fn sent_texts(backend: &Backend) -> Vec<String> {
    backend
        .world
        .lock()
        .unwrap()
        .commands
        .iter()
        .filter_map(|command| {
            command
                .pointer("/payload/payload/payload/text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

// Given: a conversation on a phone-sized page
// When: the composer is tapped, words typed, and Send then Paste are pressed
// Then: the composer is a textarea of the page (16px or more, never egui's own), it has the
//       focus, Ctrl+K and Ctrl+F in it open the thread search and the find bar as elements of the
//       page that take the focus; Send delivers the textarea's words as a SendChat and empties it;
//       Paste puts the clipboard in it; and after each the textarea still has the focus (B4)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_composer_is_a_page_element_and_send_and_paste_keep_the_keyboard() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let page = fixture.open_at("#/t/thr-1").await;
    until_composer(&page).await;
    let font: f64 = js(
        &page,
        &format!(
            r#"parseFloat(getComputedStyle(document.querySelector('{}')).fontSize)"#,
            field("composer")
        ),
    )
    .await;
    assert!(font >= 16.0, "iOS zooms into a smaller field: {font}");

    click(&page, &field("composer")).await;
    assert_eq!(focused(&page).await, "composer");
    page.find_element(field("composer"))
        .await
        .unwrap()
        .type_str("hello from the page")
        .await
        .unwrap();
    assert_eq!(
        value(&page, &field("composer")).await,
        "hello from the page"
    );

    // The chords of the window, pressed in the field, open its bars as elements of the page.
    ctrl(&page, 'k').await;
    until_js(
        &page,
        "the thread search takes the focus",
        &format!(
            r#"document.activeElement.matches('{}')"#,
            field("thread-search-query")
        ),
    )
    .await;
    escape(&page).await;
    until_js(
        &page,
        "the thread search is closed",
        &format!(
            r#"(() => {{ const e = document.querySelector('{}');
                return !e || getComputedStyle(e).display === 'none'; }})()"#,
            field("thread-search-query")
        ),
    )
    .await;
    click(&page, &field("composer")).await;
    ctrl(&page, 'f').await;
    until_js(
        &page,
        "the find bar takes the focus",
        &format!(
            r#"document.activeElement.matches('{}')"#,
            field("find-query")
        ),
    )
    .await;
    escape(&page).await;
    click(&page, &field("composer")).await;
    assert_eq!(
        value(&page, &field("composer")).await,
        "hello from the page"
    );

    // Model the DOM events of an IME, not the keyboard of a particular OS. Ctrl+Enter
    // normally submits, so it must reach the IME without being consumed during composition.
    let ime_owns_enter: bool = js(
        &page,
        r#"(() => {
            const e = document.activeElement;
            e.dispatchEvent(new CompositionEvent("compositionstart"));
            const handledByIme = e.dispatchEvent(new KeyboardEvent("keydown", {
                key: "Enter", code: "Enter", ctrlKey: true, isComposing: true,
                bubbles: true, cancelable: true
            }));
            e.dispatchEvent(new CompositionEvent("compositionend"));
            return handledByIme;
        })()"#,
    )
    .await;
    assert!(ime_owns_enter, "the composer swallowed the IME's Enter");
    assert_eq!(
        value(&page, &field("composer")).await,
        "hello from the page"
    );

    // Send: the textarea's words arrive as a message, the textarea is emptied once the core takes
    // it in, the keyboard stays.
    click(&page, &button("composer-send")).await;
    fixture
        .until("the message arrives", |backend| {
            sent_texts(backend) == ["hello from the page"]
        })
        .await;
    until_js(
        &page,
        "the composer is empty and takes input again",
        &format!(
            r#"(() => {{ const e = document.querySelector('{}');
                return e.value === '' && !e.readOnly; }})()"#,
            field("composer")
        ),
    )
    .await;
    assert_eq!(focused(&page).await, "composer", "Send took the focus");

    // Paste: with the permission, the clipboard's words go in at the caret, the keyboard stays.
    use chromiumoxide::cdp::browser_protocol::browser::{
        PermissionDescriptor, PermissionSetting, SetPermissionParams,
    };
    for name in ["clipboard-read", "clipboard-write"] {
        let mut params =
            SetPermissionParams::new(PermissionDescriptor::new(name), PermissionSetting::Granted);
        params.origin = Some(fixture.base.clone());
        fixture.browser.execute(params).await.unwrap();
    }
    js::<bool>(
        &page,
        r#"navigator.clipboard.writeText("pasted words").then(() => true)"#,
    )
    .await;
    click(&page, &button("composer-paste")).await;
    until_js(
        &page,
        "the clipboard is in the composer",
        &format!(
            r#"document.querySelector('{}').value.includes('pasted words')"#,
            field("composer")
        ),
    )
    .await;
    assert_eq!(focused(&page).await, "composer", "Paste took the focus");

    // A finger: its touch events must neither take the focus nor swallow the click that starts the
    // action (a cancelled `touchstart` cancels the click). Paste, then Send, by touch.
    js::<bool>(
        &page,
        r#"navigator.clipboard.writeText("by touch").then(() => true)"#,
    )
    .await;
    touch(&page, &button("composer-paste")).await;
    until_js(
        &page,
        "a touch on Paste puts the clipboard in the composer",
        &format!(
            r#"document.querySelector('{}').value.includes('by touch')"#,
            field("composer")
        ),
    )
    .await;
    assert_eq!(
        focused(&page).await,
        "composer",
        "a touch on Paste took the focus"
    );
    until_send_is_on(&page).await;
    touch(&page, &button("composer-send")).await;
    fixture
        .until("a touch on Send sends the words once", |backend| {
            let texts = sent_texts(backend);
            texts.len() == 2 && texts[1].contains("by touch")
        })
        .await;
    assert_eq!(
        focused(&page).await,
        "composer",
        "a touch on Send took the focus"
    );
    assert_eq!(problems(&page).await, json!([]));
    if let Some(dir) = std::env::var_os("WORKBENCH_WEB_SCREENSHOT_DIR") {
        std::fs::write(
            PathBuf::from(&dir).join("composer-phone.png"),
            shot(page.clone()).await,
        )
        .unwrap();
    }
    fixture.shutdown().await;
}

const DRAFT: &str = "evorch:draft:thr-1";

async fn stored(page: &Page, key: &str) -> Option<String> {
    let value: Value = js(
        page,
        &format!(
            r#"localStorage.getItem({}) ?? ''"#,
            serde_json::to_string(key).unwrap()
        ),
    )
    .await;
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

async fn store(page: &Page, key: &str, value: &str) {
    js::<bool>(
        page,
        &format!(
            r#"(localStorage.setItem({}, {}), true)"#,
            serde_json::to_string(key).unwrap(),
            serde_json::to_string(value).unwrap()
        ),
    )
    .await;
}

/// The keys of `localStorage` that start with `prefix`.
async fn stored_keys(page: &Page, prefix: &str) -> Vec<String> {
    js(
        page,
        &format!(
            r#"Object.keys(localStorage).filter((key) => key.startsWith({}))"#,
            serde_json::to_string(prefix).unwrap()
        ),
    )
    .await
}

async fn until_value(page: &Page, selector: &str, expected: &str) {
    until_js(
        page,
        &format!("{selector} holds {expected:?}"),
        &format!(
            r#"document.querySelector('{selector}')?.value === {}"#,
            serde_json::to_string(expected).unwrap()
        ),
    )
    .await;
}

async fn until_stored(page: &Page, key: &str, expected: Option<&str>) {
    let wanted = expected.map_or_else(
        || "null".to_owned(),
        |text| serde_json::to_string(text).unwrap(),
    );
    until_js(
        page,
        &format!("{key} is {wanted}"),
        &format!(
            r#"localStorage.getItem({}) === {wanted}"#,
            serde_json::to_string(key).unwrap()
        ),
    )
    .await;
}

/// The commands the page POSTed, in order.
fn posted_commands(http: &HttpLog) -> Vec<Seen> {
    http.all()
        .into_iter()
        .filter(|seen| {
            seen.method == "POST"
                && seen
                    .request_body
                    .as_deref()
                    .is_some_and(|body| body.contains(r#""kind":"command""#))
        })
        .collect()
}

fn hold(fixture: &Fixture, on: bool) {
    fixture.backend.world.lock().unwrap().hold_commands = on;
}

/// Types `text` into the composer and presses Send.
async fn send(page: &Page, text: &str) {
    click(page, &field("composer")).await;
    page.find_element(field("composer"))
        .await
        .unwrap()
        .type_str(text)
        .await
        .unwrap();
    until_value(page, &field("composer"), text).await;
    click(page, &button("composer-send")).await;
}

async fn save(page: &Page, name: &str) {
    if let Some(dir) = std::env::var_os("WORKBENCH_WEB_SCREENSHOT_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(PathBuf::from(&dir).join(name), shot(page.clone()).await).unwrap();
    }
}

/// A tap at a point of the canvas (CSS pixels of the 390 x 844 page). What the canvas draws is not
/// an element of the page, so its buttons are reached by where the screenshots of this test put
/// them; the effect is then checked in what the backend and the page's storage saw.
async fn tap(page: &Page, x: f64, y: f64) {
    page.click(chromiumoxide::layout::Point::new(x, y))
        .await
        .unwrap();
}

/// The three buttons of a message's bubble, in the row under its words.
const FIRST_BUBBLE_BUTTON: (f64, f64) = (50.0, 220.0);

/// "Restore to composer" of the bubble of a message that was not sent.
const RESTORE_BUTTON: (f64, f64) = (100.0, 625.0);

const PENDING: &str = "evorch:pending:";

/// The receipt queries the page POSTed: `(session id, request id)` of each.
fn receipt_queries(http: &HttpLog) -> Vec<(String, String)> {
    http.all()
        .into_iter()
        .filter_map(|seen| {
            let body: Value = serde_json::from_str(seen.request_body.as_deref()?).ok()?;
            (body.pointer("/payload/payload/type")?.as_str()? == "get_command_receipt").then(|| {
                (
                    body["session_id"].as_str().unwrap_or_default().to_owned(),
                    body.pointer("/payload/payload/payload/request_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
        })
        .collect()
}

// Given: a draft typed in the composer
// When: the page is reloaded and sends, then sends again after another tab saved different words
// Then: plain text comes back after reload; a send removes matching text, not the other tab's text
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_draft_is_kept_in_the_shared_key_and_a_send_removes_it_only_when_it_is_the_same() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let page = fixture.open_at("#/t/thr-1").await;
    until_composer(&page).await;
    click(&page, &field("composer")).await;
    page.find_element(field("composer"))
        .await
        .unwrap()
        .type_str("draft one")
        .await
        .unwrap();
    until_stored(&page, DRAFT, Some("draft one")).await;

    page.reload().await.unwrap();
    until_composer(&page).await;
    until_value(&page, &field("composer"), "draft one").await;

    // The same words: the send takes the key away.
    click(&page, &button("composer-send")).await;
    fixture
        .until("the first message arrives", |backend| {
            sent_texts(backend) == ["draft one"]
        })
        .await;
    until_stored(&page, DRAFT, None).await;

    // Another tab rewrote the key before the send: it stays.
    click(&page, &field("composer")).await;
    page.find_element(field("composer"))
        .await
        .unwrap()
        .type_str("mine")
        .await
        .unwrap();
    until_stored(&page, DRAFT, Some("mine")).await;
    let other = fixture.open_at("#/t/thr-1").await;
    other.bring_to_front().await.unwrap();
    until_composer(&other).await;
    until_value(&other, &field("composer"), "mine").await;
    click(&other, &field("composer")).await;
    ctrl(&other, 'a').await;
    other
        .find_element(field("composer"))
        .await
        .unwrap()
        .type_str("written by another tab")
        .await
        .unwrap();
    until_stored(&other, DRAFT, Some("written by another tab")).await;
    page.bring_to_front().await.unwrap();
    until_send_is_on(&page).await;
    click(&page, &button("composer-send")).await;
    fixture
        .until("the second message arrives", |backend| {
            sent_texts(backend) == ["draft one", "mine"]
        })
        .await;
    assert_eq!(
        stored(&page, DRAFT).await.as_deref(),
        Some("written by another tab")
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: a message whose reply is held by the backend, and the tab closed
// When: a page opens again, the receipt of the core says Unknown, and Resend is pressed
// Then: the page asked for the receipt with the request id and the session id the message was sent
//       with (not the new page's), the bubble offers Resend, and the second POST carries the first
//       one's bytes (4, 5)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_message_in_flight_when_the_tab_closed_is_asked_about_and_resent_byte_for_byte() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let page = fixture.open_at("#/t/thr-1").await;
    until_composer(&page).await;
    hold(&fixture, true);
    send(&page, "in flight").await;
    fixture
        .until("the command arrives", |backend| {
            backend.count("command:") == 1
        })
        .await;
    until_js(
        &page,
        "the page kept a record of the message",
        &format!(r#"Object.keys(localStorage).some((key) => key.startsWith('{PENDING}'))"#),
    )
    .await;
    let first = posted_commands(&fixture.http);
    assert_eq!(first.len(), 1);
    let first_body: Value =
        serde_json::from_str(first[0].request_body.as_deref().unwrap()).unwrap();
    page.close().await.unwrap();
    // The page is gone before the backend answers; an answer that reaches a page that is still
    // closing would settle the message.
    quiet(1).await;
    hold(&fixture, false);

    let page = fixture.open_at("#/t/thr-1").await;
    fixture
        .until("the receipt is asked about", |backend| {
            backend.count("query:get_command_receipt") >= 1
        })
        .await;
    let asked = receipt_queries(&fixture.http);
    assert_eq!(
        asked[0],
        (
            first_body["session_id"].as_str().unwrap().to_owned(),
            first_body["request_id"].as_str().unwrap().to_owned()
        ),
        "the receipt is asked in the session the message was sent in"
    );
    assert_eq!(
        posted_commands(&fixture.http).len(),
        1,
        "nothing is sent by itself"
    );
    quiet(2).await;
    save(&page, "message-unconfirmed.png").await;

    tap(&page, FIRST_BUBBLE_BUTTON.0, FIRST_BUBBLE_BUTTON.1).await;
    fixture
        .until_http("the message is sent again", |http| {
            posted_commands(http).len() == 2
        })
        .await;
    let again = posted_commands(&fixture.http);
    assert_eq!(
        again[0].request_body, again[1].request_body,
        "the resend is the first request, byte for byte"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: a message whose reply was lost with the tab, and a draft typed afterwards
// When: a page opens and the receipt of the core says Applied
// Then: the record of the message is gone and the key of the draft is as it was (4)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_message_the_core_took_in_is_forgotten_when_the_receipt_says_so_and_the_draft_stays() {
    let fixture = Fixture::start_with(
        |_| {},
        false,
        |world| {
            with_a_thread(world);
            world.receipt = Some(json!({"type": "applied",
                "payload": {"reply": serde_json::to_value(
                    workbench_protocol::commands::CommandReply::accepted()).unwrap()}}));
        },
    )
    .await;
    let page = fixture.open_at("#/t/thr-1").await;
    until_composer(&page).await;
    hold(&fixture, true);
    send(&page, "taken in").await;
    fixture
        .until("the command arrives", |backend| {
            backend.count("command:") == 1
        })
        .await;
    until_js(
        &page,
        "the page kept a record of the message",
        &format!(r#"Object.keys(localStorage).some((key) => key.startsWith('{PENDING}'))"#),
    )
    .await;
    store(&page, DRAFT, "typed afterwards").await;
    page.close().await.unwrap();
    // The page is gone before the backend answers; an answer that reaches a page that is still
    // closing would settle the message.
    quiet(1).await;
    hold(&fixture, false);

    let page = fixture.open_at("#/t/thr-1").await;
    fixture
        .until("the receipt is asked about", |backend| {
            backend.count("query:get_command_receipt") >= 1
        })
        .await;
    until_js(
        &page,
        "the record is gone",
        &format!(r#"!Object.keys(localStorage).some((key) => key.startsWith('{PENDING}'))"#),
    )
    .await;
    assert_eq!(
        stored(&page, DRAFT).await.as_deref(),
        Some("typed afterwards")
    );
    assert!(stored_keys(&page, PENDING).await.is_empty());
    assert_eq!(posted_commands(&fixture.http).len(), 1);
    fixture.shutdown().await;
}

// Given: tab A sends a message (the backend holds its reply)
// When: tab B edits the draft of the same thread, the core then takes the message in, and both tabs
//       are loaded again (6); and, in a second round, the tab that sent types before the reply
//       comes, and again after it (7)
// Then: the draft typed in B stays (6); the sending tab's field takes nothing while it waits, and
//       is empty and takes typing once answered (7)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_answer_to_a_send_never_overwrites_a_draft_typed_since() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let a = fixture.open_at("#/t/thr-1").await;
    until_composer(&a).await;
    hold(&fixture, true);
    send(&a, "from tab A").await;
    fixture
        .until("the command arrives", |backend| {
            backend.count("command:") == 1
        })
        .await;

    let b = fixture.open_at("#/t/thr-1").await;
    b.bring_to_front().await.unwrap();
    until_composer(&b).await;
    click(&b, &field("composer")).await;
    b.find_element(field("composer"))
        .await
        .unwrap()
        .type_str("edited in B")
        .await
        .unwrap();
    until_stored(&b, DRAFT, Some("edited in B")).await;
    hold(&fixture, false);
    fixture
        .until_http("the reply is sent", |http| {
            posted_commands(http).len() == 1
                && http.all().iter().any(|seen| {
                    seen.method == "POST"
                        && seen.status == Some(200)
                        && seen
                            .request_body
                            .as_deref()
                            .is_some_and(|body| body.contains(r#""kind":"command""#))
                })
        })
        .await;
    quiet(1).await;
    // A page that is not in front draws nothing (the browser stops its frames).
    b.reload().await.unwrap();
    until_composer(&b).await;
    until_value(&b, &field("composer"), "edited in B").await;
    a.reload().await.unwrap();
    a.bring_to_front().await.unwrap();
    until_composer(&a).await;
    until_value(&a, &field("composer"), "edited in B").await;
    assert_eq!(stored(&a, DRAFT).await.as_deref(), Some("edited in B"));

    // 7: the sending tab's field is locked until the reply comes.
    hold(&fixture, true);
    click(&a, &button("composer-send")).await;
    fixture
        .until("the second command arrives", |backend| {
            backend.count("command:") == 2
        })
        .await;
    until_stored(&a, DRAFT, None).await;
    let composer = field("composer");
    wait_for_web_state(
        &a,
        &format!("document.querySelector('{composer}')?.readOnly === true"),
    )
    .await;
    click(&a, &composer).await;
    a.find_element(composer.as_str())
        .await
        .unwrap()
        .type_str("typed meanwhile")
        .await
        .unwrap();
    assert_eq!(value(&a, &composer).await, "edited in B");
    assert_eq!(stored(&a, DRAFT).await, None);
    hold(&fixture, false);
    wait_for_web_state(
        &a,
        &format!(
            "(() => {{ const e = document.querySelector('{composer}'); \
             return e?.value === '' && !e.readOnly; }})()"
        ),
    )
    .await;
    a.find_element(composer.as_str())
        .await
        .unwrap()
        .type_str("typed after")
        .await
        .unwrap();
    until_stored(&a, DRAFT, Some("typed after")).await;
    assert_eq!(problems(&a).await, json!([]));
    fixture.shutdown().await;
}

// Given: a message that the adapter refuses as too large before the backend sees it (413 without a
//        request id)
// When: it is sent from the composer
// Then: it is shown as not sent, never as unconfirmed: no receipt is asked for, nothing is sent
//       again, and Restore to composer puts its words back in the composer
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_message_refused_as_too_large_is_not_sent_and_can_be_restored_to_the_composer() {
    const LIMIT: usize = 1024;
    let fixture = Fixture::start_with(
        |config| config.max_request_bytes = LIMIT,
        false,
        with_a_thread,
    )
    .await;
    let page = fixture.open_at("#/t/thr-1").await;
    until_composer(&page).await;
    let text = "word ".repeat(260);
    click(&page, &field("composer")).await;
    js::<bool>(
        &page,
        &format!(
            r#"(() => {{ const e = document.querySelector('{}'); e.value = {};
                e.dispatchEvent(new Event('input', {{bubbles: true}})); return true; }})()"#,
            field("composer"),
            serde_json::to_string(&text).unwrap()
        ),
    )
    .await;
    until_stored(&page, DRAFT, Some(&text)).await;
    click(&page, &button("composer-send")).await;
    fixture
        .until_http("the adapter refused the message", |http| {
            http.all()
                .iter()
                .any(|seen| seen.method == "POST" && seen.status == Some(413))
        })
        .await;
    quiet(2).await;
    save(&page, "message-not-sent.png").await;
    assert_eq!(
        fixture.backend.count("command:"),
        0,
        "413 is before the backend"
    );
    assert_eq!(fixture.backend.count("query:get_command_receipt"), 0);
    assert_eq!(posted_commands(&fixture.http).len(), 1);
    until_value(&page, &field("composer"), "").await;

    tap(&page, RESTORE_BUTTON.0, RESTORE_BUTTON.1).await;
    until_value(&page, &field("composer"), &text).await;
    assert_eq!(
        posted_commands(&fixture.http).len(),
        1,
        "nothing is sent again"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

/// A question Decisions asks (free text or one of two options), in the first snapshot.
fn with_a_question(world: &mut World) {
    with_a_thread(world);
    world.items.extend(decisions::question_items());
}

fn with_a_question_in_a_lane(world: &mut World) {
    with_a_question(world);
    let thread = world
        .items
        .iter_mut()
        .find(|item| item["type"] == "thread")
        .unwrap();
    thread["payload"]["lane"] = json!(true);
    thread["payload"]["lead_thread"] = json!("thr-lead");
    world.items.push(json!({"type": "thread", "payload": {
        "id": "thr-lead", "project": "proj-1", "title": "Lead", "state": "idle",
        "revision": "1", "updated_at": "1700000000000",
    }}));
    world.lane = Some(json!({
        "summary": {
            "lane_id": "lane-1", "thread_id": "thr-1", "lead_thread_id": "thr-lead",
            "policy": "attached", "management_revision": "5", "brief_revision": "2",
            "objective_preview": "Cover the redirect with tests", "generation": "1",
            "start": "started", "last_activity_at": "1", "latest_report_status": "working",
            "revision": "1", "root_run": "run-root",
        },
        "latest_report": {
            "seq": "3", "status": "working",
            "summary": "Redirect tests written; running the suite. Waiting for your decision about the fallback before I implement the changes to the login flow. Currently the frontend and backend disagree on how to handle an invalid redirect. Once you confirm the target, I can update both implementations and add a regression test.",
            "needs_human": true, "management_revision": "5", "brief_revision": "2", "created_at": "1",
        },
        "delivery": {"held": false, "pending_count": 0},
        "attention": [],
    }));
}

fn with_a_running_lane(world: &mut World) {
    with_a_question_in_a_lane(world);
    world.items.retain(|item| item["type"] != "question");
    world
        .items
        .iter_mut()
        .find(|item| item["type"] == "run")
        .unwrap()["payload"]["phase"] = json!("running");
}

async fn until_hash(page: &Page, hash: &str) {
    until_js(
        page,
        &format!("the address is {hash}"),
        &format!(r#"location.hash === '{hash}'"#),
    )
    .await;
}

async fn hidden(page: &Page, selector: &str) -> bool {
    js(
        page,
        &format!(
            r#"(() => {{ const e = document.querySelector('{selector}');
                return !e || getComputedStyle(e).display === 'none'; }})()"#
        ),
    )
    .await
}

/// A lead, its lane and what waits for the person: each one's own question and an approval.
fn with_a_lead_and_its_lane(world: &mut World) {
    let core_status = serde_json::to_value(common::core_status()).unwrap();
    world.items = vec![json!({"type": "core_status", "payload": core_status})];
    world.items.extend(decisions::lead_snapshot());
    world.lane = Some(decisions::lane("ready", decisions::FUTURE));
    world.decisions = true;
}

/// Notes the kinds of the replies that the page read (`__replies`) and which of them it has drawn
/// the canvas since (`__paintedReplies`). The client takes a reply in microtasks of its read, so
/// a frame drawn after the read shows it.
const REPLY_PROBE: &str = r#"
(() => {
    window.__replies = {};
    window.__paintedReplies = {};
    const read = Response.prototype.arrayBuffer;
    Response.prototype.arrayBuffer = async function (...args) {
        const buffer = await read.apply(this, args);
        if (this.url.endsWith('/api/v1/request')) {
            const reply = JSON.parse(new TextDecoder().decode(buffer));
            const kind = reply.payload?.payload?.payload?.type;
            if (kind) window.__replies[kind] = (window.__replies[kind] ?? 0) + 1;
            if (kind === 'group_context') {
                const group = `${kind}:${reply.payload.payload.payload.payload.group}`;
                window.__replies[group] = (window.__replies[group] ?? 0) + 1;
            }
        }
        return buffer;
    };
    for (const Context of [WebGLRenderingContext, WebGL2RenderingContext]) {
        const draw = Context.prototype.drawElements;
        Context.prototype.drawElements = function (...args) {
            const result = draw.apply(this, args);
            if (this.canvas.id === 'evorch-canvas') {
                Object.assign(window.__paintedReplies, window.__replies);
                window.dispatchEvent(new Event('evorch-test-state'));
            }
            return result;
        };
    }
})()
"#;

/// Waits until the page has drawn at least `count` replies of each kind.
async fn until_painted_replies(page: &Page, replies: &[(&str, usize)]) {
    let predicate: Vec<String> = replies
        .iter()
        .map(|(kind, count)| format!("(window.__paintedReplies['{kind}'] ?? 0) >= {count}"))
        .collect();
    wait_for_web_state(page, &predicate.join(" && ")).await;
}

/// The page of the lead of [`with_a_lead_and_its_lane`] at `points`' size, taken to Decisions and
/// used there. The lane's item and the lead's question are only there for the selected lead, so
/// the presses fail on a page that shows nothing of it.
async fn check_a_leads_decisions(points: &decisions::LeadPoints) {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    let fixture = Fixture::start_with(|_| {}, false, with_a_lead_and_its_lane).await;
    let (width, height) = points.size;
    // A phone's page is the browser's own size.
    let wide = points.collapse_below.is_some().then(|| {
        SetDeviceMetricsOverrideParams::new(i64::from(width), i64::from(height), 1.0, false)
    });
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    if let Some(size) = wide.clone() {
        page.execute(size).await.unwrap();
    }
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document(COUNT_DRAWS).await.unwrap();
    page.evaluate_on_new_document(REPLY_PROBE).await.unwrap();
    page.goto(format!("{}/#/t/thr-lead", fixture.base))
        .await
        .unwrap();
    until_connected(&page, &fixture.glue()).await;
    until_painted_replies(&page, &[("committed_history", 1)]).await;

    if wide.is_some() {
        js::<bool>(&page, "(location.hash = '#/decisions', true)").await;
    } else {
        let (x, y) = decisions::DECISIONS_BUTTON;
        tap(&page, x, y).await;
    }
    until_hash(&page, "#/decisions").await;
    fixture
        .until("Decisions reads the lead's and the lane's", |backend| {
            backend.count("query:list_lead_attention") >= 1
                && backend.count("query:get_question_group_context:g-lead") >= 1
                && backend.count("query:get_question_group_context:g-1") >= 1
        })
        .await;
    until_painted_replies(
        &page,
        &[
            ("lead_attention", 1),
            ("group_context:g-lead", 1),
            ("group_context:g-1", 1),
        ],
    )
    .await;
    let blank = fixture.browser.new_page("about:blank").await.unwrap();
    if let Some(size) = wide {
        blank.execute(size).await.unwrap();
    }
    until_shown(blank, &fixture.base, &page).await;
    page.bring_to_front().await.unwrap();
    assert_eq!(problems(&page).await, json!([]));
    save(&page, &format!("decisions-lead-{width}x{height}.png")).await;

    if let Some(collapse) = points.collapse_below {
        tap(&page, collapse.0, collapse.1).await;
        next_frame(&page).await;
    }
    assert_eq!(fixture.backend.count("query:get_lane"), 0);
    tap(&page, points.lane_item.0, points.lane_item.1).await;
    fixture
        .until("the lane's report is read", |backend| {
            backend.count("query:get_lane") >= 1
        })
        .await;
    until_painted_replies(&page, &[("lane", 1)]).await;
    save(&page, &format!("decisions-evidence-{width}x{height}.png")).await;

    next_frame(&page).await;
    tap(&page, points.lead_row.0, points.lead_row.1).await;
    next_frame(&page).await;
    save(&page, &format!("decisions-question-{width}x{height}.png")).await;
    tap(&page, points.option.0, points.option.1).await;
    next_frame(&page).await;
    save(&page, &format!("decisions-answer-{width}x{height}.png")).await;
    tap(&page, points.send.0, points.send.1).await;
    next_frame(&page).await;
    save(&page, &format!("decisions-sent-{width}x{height}.png")).await;
    fixture
        .until_http("the lead's question is answered", |http| {
            !posted_commands(http).is_empty()
        })
        .await;
    let posted = posted_commands(&fixture.http);
    assert_eq!(posted.len(), 1, "{posted:?}");
    let body = posted[0].request_body.as_deref().unwrap_or_default();
    assert!(
        body.contains("answer_user_question_group") && body.contains("g-lead"),
        "{body}"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: a lead with its own question, a lane ready to close and an approval, on a phone
// When: the person goes from the lead's conversation to Decisions, opens the lane's item and
//       answers the lead's question
// Then: the screen draws them, the lane's report is read on opening, and the answer names
//       the lead's group
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_leads_decisions_are_read_and_answered_on_a_phone() {
    check_a_leads_decisions(&decisions::LEAD_PHONE).await;
}

// Given: the same, on the dock of a desktop's width
// When: it is used in the same way
// Then: as on a phone
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_leads_decisions_are_read_and_answered_at_a_desktops_width() {
    check_a_leads_decisions(&decisions::LEAD_WIDE).await;
}

/// [`with_a_lead_and_its_lane`], with the lane's thread half way through its plan.
fn with_a_lead_board(world: &mut World) {
    with_a_lead_and_its_lane(world);
    // The first item is the core's status.
    world.items.truncate(1);
    world.items.extend(decisions::board_snapshot());
}

/// The Lanes board of the lead of `world` at `points`' size, loaded at its own address, which
/// selects the lead, once it has drawn what it read.
async fn open_a_leads_board(
    world: fn(&mut World),
    points: &decisions::BoardPoints,
) -> (Fixture, Page) {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    let fixture = Fixture::start_with(|_| {}, false, world).await;
    let (width, height) = points.size;
    // A phone's page is the browser's own size.
    let wide = (points.size != decisions::BOARD_PHONE.size).then(|| {
        SetDeviceMetricsOverrideParams::new(i64::from(width), i64::from(height), 1.0, false)
    });
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    if let Some(size) = wide.clone() {
        page.execute(size).await.unwrap();
    }
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document(COUNT_DRAWS).await.unwrap();
    page.evaluate_on_new_document(REPLY_PROBE).await.unwrap();
    page.goto(format!("{}/#/t/thr-lead/lanes", fixture.base))
        .await
        .unwrap();
    until_connected(&page, &fixture.glue()).await;
    fixture
        .until("the board reads the lead's lanes and plan", |backend| {
            // The managed and the detached list.
            backend.count("query:list_lanes") >= 2
                && backend.count("query:list_lane_record_issues") >= 1
                && backend.count("query:list_run_details") >= 1
                && backend.count("query:list_lead_attention") >= 1
                && backend.count("query:get_conversation_plan") >= 1
        })
        .await;
    until_painted_replies(
        &page,
        &[
            ("lanes", 2),
            // Until it is drawn, a line above the rows moves the points tapped.
            ("lane_record_issues", 1),
            ("run_details", 1),
            ("lead_attention", 1),
            ("conversation_plan", 1),
        ],
    )
    .await;
    let blank = fixture.browser.new_page("about:blank").await.unwrap();
    if let Some(size) = wide {
        blank.execute(size).await.unwrap();
    }
    until_shown(blank, &fixture.base, &page).await;
    page.bring_to_front().await.unwrap();
    (fixture, page)
}

/// The lead's board of [`with_a_lead_board`] used at `points`' size. The lane's row is only there
/// for the selected lead, so the press on it fails on a page that shows nothing of it.
async fn check_a_leads_board(points: &decisions::BoardPoints) {
    let (fixture, page) = open_a_leads_board(with_a_lead_board, points).await;
    let (width, height) = points.size;
    assert_eq!(problems(&page).await, json!([]));
    save(&page, &format!("board-collapsed-{width}x{height}.png")).await;

    assert_eq!(fixture.backend.count("query:get_lane"), 0);
    tap(&page, points.row_title.0, points.row_title.1).await;
    fixture
        .until("the expanded lane is read", |backend| {
            backend.count("query:get_lane") >= 1
                && backend.count("query:read_conversation_plan_tree") >= 1
        })
        .await;
    until_painted_replies(&page, &[("lane", 1), ("conversation_plan_tree", 1)]).await;
    next_frame(&page).await;
    assert_eq!(problems(&page).await, json!([]));
    save(&page, &format!("board-expanded-{width}x{height}.png")).await;

    if let Some((x, y)) = points.needs_you {
        tap(&page, x, y).await;
        until_hash(&page, "#/decisions").await;
        next_frame(&page).await;
        assert_eq!(problems(&page).await, json!([]));
        save(&page, &format!("board-jump-decisions-{width}x{height}.png")).await;
    }
    fixture.shutdown().await;
}

// Given: a lead with a plan and one lane ready to close, on a phone
// When: the person opens the address of the lead's board, expands the lane and taps its
//       "Needs you"
// Then: the board draws the lane, the lane is read when expanded, and Decisions comes forward
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_leads_board_is_read_and_opened_on_a_phone() {
    check_a_leads_board(&decisions::BOARD_PHONE).await;
}

// Given: the same, on the dock of a wider window
// When: the person opens the address of the lead's board and expands the lane
// Then: the board draws the lane, and the lane is read when expanded
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_leads_board_is_read_at_a_tablets_width() {
    check_a_leads_board(&decisions::BOARD_WIDE).await;
}

/// [`with_a_lead_board`], with the lane's report naming a page and a picture of its own thread.
fn with_a_lane_page(world: &mut World) {
    with_a_lead_board(world);
    world.lane_detail = Some(decisions::lane_with_page());
}

/// The lane of [`with_a_lane_page`] expanded on the lead's board at `points`' size. The page and
/// the picture are in view there without scrolling, which gui's native test of these points checks.
async fn check_a_lanes_page_on_the_web(points: &decisions::BoardPoints) {
    let (fixture, page) = open_a_leads_board(with_a_lane_page, points).await;
    let asked = fixture.backend.world.lock().unwrap().queries.len();
    assert_eq!(fixture.backend.count("query:get_lane"), 0);
    tap(&page, points.row_title.0, points.row_title.1).await;
    fixture
        .until("the expanded lane is read", |backend| {
            backend.count("query:get_lane") >= 1
        })
        .await;
    // Judged only on a frame drawn after the report was read.
    until_painted_replies(&page, &[("lane", 1)]).await;
    next_frame(&page).await;
    assert_eq!(problems(&page).await, json!([]));
    save(&page, &format!("board-lane-page-{}.png", points.size.0)).await;

    // Neither the page nor the picture is read: not its content, its metadata or its HTML.
    let ids = [decisions::PAGE_ID, decisions::IMAGE_ID];
    let named = |sent: &str| ids.iter().any(|id| sent.contains(id));
    {
        let world = fixture.backend.world.lock().unwrap();
        for query in &world.queries {
            assert!(!named(&query.to_string()), "{query}");
        }
        for query in &world.queries[asked..] {
            let namespace = query["payload"]["type"].as_str();
            assert!(
                !matches!(namespace, Some("artifacts" | "browser")),
                "{query}"
            );
        }
    }
    for seen in fixture.http.all() {
        let body = seen.request_body.as_deref().unwrap_or_default();
        assert!(!named(&seen.target) && !named(body), "{seen:?}");
    }
    fixture.shutdown().await;
}

// Given: a lead's lane whose report names a page and a picture of its own thread, on a phone
// When: the person opens the address of the lead's board and expands the lane
// Then: the lane is read and drawn, and the Web reads neither the page nor the picture
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_lanes_page_is_named_and_not_read_on_a_phone() {
    check_a_lanes_page_on_the_web(&decisions::BOARD_PHONE).await;
}

// Given: the same, on the dock of a wider window
// When: the person opens the address of the lead's board and expands the lane
// Then: as on a phone
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_lanes_page_is_named_and_not_read_at_a_tablets_width() {
    check_a_lanes_page_on_the_web(&decisions::BOARD_WIDE).await;
}

/// "Done" of the edit sheet. The points of the canvas are [`decisions`]'.
const SHEET_DONE: (f64, f64) = (353.0, 806.0);

/// [`with_a_question`], with what was attached to it readable.
fn with_a_question_to_decide(world: &mut World) {
    with_a_question(world);
    world.decisions = true;
}

/// Waits until the canvas had an animation frame to take what was just pressed.
async fn next_frame(page: &Page) {
    let _: bool = js(
        page,
        "new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))",
    )
    .await;
}

/// Presses the row of the question of [`with_a_question`], which shows its answer field.
async fn open_the_question(page: &Page) {
    next_frame(page).await;
    tap(page, decisions::QUESTION_ROW.0, decisions::QUESTION_ROW.1).await;
    next_frame(page).await;
}

// Given: a question in the Decisions of a phone-sized page, reached from a conversation
// When: its answer field is tapped
// Then: the edit sheet's field is an element of the page that takes the focus (egui's text edit
//       would take none); and when the person goes back before pressing Done the sheet and its
//       text are dropped, so that the answer sent afterwards is the one typed in the sheet opened
//       later (C4's carry-over: an outcome belongs to the sheet that was opened for the field)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_edit_sheet_is_a_page_element_and_going_back_drops_it_and_what_was_typed_in_it() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_question_to_decide).await;
    let page = fixture.open_at("#/t/thr-1").await;
    until_composer(&page).await;
    let (x, y) = decisions::DECISIONS_BUTTON;
    tap(&page, x, y).await;
    until_hash(&page, "#/decisions").await;
    open_the_question(&page).await;

    let (x, y) = decisions::ANSWER_FIELD;
    tap(&page, x, y).await;
    until_js(
        &page,
        "the sheet's field takes the focus",
        &format!(
            r#"document.activeElement.matches('{}')"#,
            field("edit-sheet")
        ),
    )
    .await;
    page.find_element(field("edit-sheet"))
        .await
        .unwrap()
        .type_str("Discarded")
        .await
        .unwrap();
    js::<bool>(&page, "(history.back(), true)").await;
    until_hash(&page, "#/t/thr-1").await;
    until_js(
        &page,
        "the sheet is gone",
        &format!(
            r#"(() => {{ const e = document.querySelector('{}');
            return !e || getComputedStyle(e).display === 'none'; }})()"#,
            field("edit-sheet")
        ),
    )
    .await;
    assert!(hidden(&page, &field("edit-sheet")).await);

    js::<bool>(&page, "(history.forward(), true)").await;
    until_hash(&page, "#/decisions").await;
    quiet(1).await;
    assert!(
        hidden(&page, &field("edit-sheet")).await,
        "the sheet did not come back"
    );
    tap(&page, x, y).await;
    until_js(
        &page,
        "the sheet's field takes the focus again",
        &format!(
            r#"document.activeElement.matches('{}')"#,
            field("edit-sheet")
        ),
    )
    .await;
    assert_eq!(
        value(&page, &field("edit-sheet")).await,
        "",
        "the old text is not in it"
    );
    page.find_element(field("edit-sheet"))
        .await
        .unwrap()
        .type_str("Use home")
        .await
        .unwrap();
    save(&page, "edit-sheet-phone.png").await;
    tap(&page, SHEET_DONE.0, SHEET_DONE.1).await;
    until_js(
        &page,
        "the sheet closes",
        &format!(
            r#"(() => {{ const e = document.querySelector('{}');
            return !e || getComputedStyle(e).display === 'none'; }})()"#,
            field("edit-sheet")
        ),
    )
    .await;
    let (x, y) = decisions::SEND_ANSWER;
    tap(&page, x, y).await;
    fixture
        .until("the answer arrives", |backend| {
            backend
                .world
                .lock()
                .unwrap()
                .commands
                .iter()
                .any(|command| command.to_string().contains("Use home"))
        })
        .await;
    let sent = fixture.backend.world.lock().unwrap().commands.clone();
    assert!(
        !sent
            .iter()
            .any(|command| command.to_string().contains("Discarded")),
        "{sent:?}"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: the question editor is focused on a touch screen
// When: the visible height drops (the keyboard) and the browser pans the viewport
// Then: the same textarea stays above the keyboard without losing focus or text
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_question_editor_stays_focused_and_moves_with_the_visual_viewport() {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;

    let fixture = Fixture::start_with(|_| {}, false, with_a_question_to_decide).await;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    // CDP overrides window.devicePixelRatio, but not ResizeObserver's physical-pixel box on
    // headless Chromium. Let eframe use its CSS-box × DPR fallback, as on browsers without it.
    page.evaluate_on_new_document("delete ResizeObserverEntry.prototype.devicePixelContentBoxSize")
        .await
        .unwrap();
    // CDP does not show a real IME. Change the mobile metrics to reproduce its loss of
    // visible height. Keep width and DPR constant during the change.
    page.execute(SetDeviceMetricsOverrideParams::new(390, 844, 3.0, true))
        .await
        .unwrap();
    page.goto(format!("{}/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    until_composer(&page).await;
    let (x, y) = decisions::DECISIONS_BUTTON;
    touch_at(&page, x, y).await;
    until_hash(&page, "#/decisions").await;
    until_js(
        &page,
        "Decisions has replaced the conversation",
        &format!(
            "document.querySelector('{}').style.display === 'none'",
            field("composer")
        ),
    )
    .await;
    next_frame(&page).await;
    let (x, y) = decisions::QUESTION_ROW;
    touch_at(&page, x, y).await;
    next_frame(&page).await;
    let (x, y) = decisions::ANSWER_FIELD;
    touch_at(&page, x, y).await;
    until_js(
        &page,
        "the sheet's field takes the focus",
        &format!("document.activeElement.matches('{}')", field("edit-sheet")),
    )
    .await;
    js::<bool>(
        &page,
        r#"(() => {
            window.__editor = document.activeElement;
            window.__editorBlurred = false;
            window.__editorCollapsed = false;
            __editor.addEventListener('blur', () => window.__editorBlurred = true);
            new MutationObserver(records => {
                __editorCollapsed ||= records.some(record => /(?:^|;)\s*height: 0px(?:;|$)/.test(record.oldValue));
            }).observe(__editor, {attributes: true, attributeFilter: ['style'], attributeOldValue: true});
            return true;
        })()"#,
    )
    .await;
    page.execute(InsertTextParams::new("日本語")).await.unwrap();
    page.execute(SetDeviceMetricsOverrideParams::new(390, 360, 3.0, true))
        .await
        .unwrap();
    until_js(
        &page,
        "the editor has moved above the keyboard while the canvas has resized",
        r#"visualViewport.height === 360 && document.querySelector('canvas').height === 1080
            && __editor.getBoundingClientRect().bottom > 270
            && __editor.getBoundingClientRect().bottom < 360"#,
    )
    .await;
    page.execute(InsertTextParams::new("の回答")).await.unwrap();
    assert_eq!(value(&page, &field("edit-sheet")).await, "日本語の回答");
    let focus_preserved = js::<bool>(
        &page,
        "document.activeElement === __editor && !__editorBlurred",
    )
    .await;
    let never_collapsed = js::<bool>(&page, "!__editorCollapsed").await;

    // Chromium does not reproduce WebKit's keyboard pan. Inject the offset separately. The
    // canvas and textarea must move together in this event, even before another egui frame.
    let moved_together = js::<bool>(
        &page,
        r#"(() => {
            const canvas = document.querySelector('#evorch-canvas');
            const relativeTop = () => __editor.getBoundingClientRect().top - canvas.getBoundingClientRect().top;
            const before = relativeTop();
            Object.defineProperty(visualViewport, 'offsetTop', { value: 95 });
            visualViewport.dispatchEvent(new Event('scroll'));
            return canvas.getBoundingClientRect().top === 95 && Math.abs(relativeTop() - before) < 1;
        })()"#,
    )
    .await;
    assert!(
        focus_preserved && moved_together && never_collapsed,
        "focus preserved: {focus_preserved}, moved together: {moved_together}, never collapsed while typing: {never_collapsed}"
    );
    assert!(
        js::<bool>(
            &page,
            "document.activeElement === __editor && !__editorBlurred"
        )
        .await
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Keep the question in the conversation, rather than editing a reply in Decisions. A wrapping
// lane report in portrait and the small landscape viewport both used to push the composer off
// screen. A resize of just the visual viewport models the browser leaving innerHeight unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_lane_composer_stays_in_view_during_keyboard_resize() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_question_in_a_lane).await;
    check_composer_through_keyboard_resize(fixture, 390, 844, [420, 360]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_full_screen_lane_editor_applies_or_discards_the_same_draft_without_sending() {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    use chromiumoxide::cdp::browser_protocol::input::{ImeSetCompositionParams, InsertTextParams};
    let fixture = Fixture::start_with(|_| {}, false, with_a_question_in_a_lane).await;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document("delete ResizeObserverEntry.prototype.devicePixelContentBoxSize")
        .await
        .unwrap();
    page.execute(SetDeviceMetricsOverrideParams::new(390, 844, 3.0, true))
        .await
        .unwrap();
    page.goto(format!("{}/next/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    until_composer(&page).await;
    let editor = field("composer");
    let sheet = field("edit-sheet");
    touch(&page, &editor).await;
    until_js(
        &page,
        "composer focus",
        &format!("document.activeElement.matches('{editor}')"),
    )
    .await;
    page.execute(InsertTextParams::new("Draft")).await.unwrap();
    until_value(&page, &editor, "Draft").await;

    for (text, done) in [(" discard", false), (" 編集済み", true)] {
        // The expand control is the first 44pt button to the left of Paste.
        let (x, y): (f64, f64) = js(&page, r#"(() => {
            const p = document.querySelector('[data-evorch-button="composer-paste"]').getBoundingClientRect();
            return [p.left - 30, p.top + 22];
        })()"#).await;
        tap(&page, x, y).await;
        until_value(&page, &sheet, "Draft").await;
        until_js(
            &page,
            "the full-screen textarea takes focus",
            &format!(
                r#"
            document.activeElement.matches('{sheet}') && document.activeElement.clientHeight > 650
        "#
            ),
        )
        .await;
        resize_visual_viewport(&page, 420).await;
        until_js(
            &page,
            "the focused full-screen editor fits above the keyboard",
            &format!(
                r#"
            document.activeElement.matches('{sheet}')
            && document.activeElement.getBoundingClientRect().bottom <= 380
            && document.activeElement.clientHeight > 250
        "#
            ),
        )
        .await;
        js::<bool>(
            &page,
            "(document.activeElement.selectionStart = document.activeElement.value.length, true)",
        )
        .await;
        if done {
            page.execute(ImeSetCompositionParams::new(" へんしゅう", 6, 6))
                .await
                .unwrap();
            until_value(&page, &sheet, "Draft へんしゅう").await;
            until_stored(&page, DRAFT, Some("Draft")).await;
        }
        page.execute(InsertTextParams::new(text)).await.unwrap();
        let edited = format!("Draft{text}");
        until_value(&page, &sheet, &edited).await;
        let x = if done { 350.0 } else { 280.0 };
        tap(&page, x, 387.0).await;
        until_js(&page, "the full-screen sheet closes", &format!(r#"
            !document.querySelector('{sheet}') || getComputedStyle(document.querySelector('{sheet}')).display === 'none'
        "#)).await;
        resize_visual_viewport(&page, 844).await;
        until_value(&page, &editor, if done { &edited } else { "Draft" }).await;
        until_stored(&page, DRAFT, Some(if done { &edited } else { "Draft" })).await;
    }
    assert!(
        posted_commands(&fixture.http).is_empty(),
        "editing a draft must not submit it"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_landscape_composer_stays_in_view_during_keyboard_resize() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_question).await;
    check_composer_through_keyboard_resize(fixture, 844, 390, [205, 155]).await;
}

async fn open_mobile_lane(fixture: &Fixture, width: i64, height: i64) -> Page {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document("delete ResizeObserverEntry.prototype.devicePixelContentBoxSize")
        .await
        .unwrap();
    page.execute(SetDeviceMetricsOverrideParams::new(
        width, height, 3.0, true,
    ))
    .await
    .unwrap();
    page.goto(format!("{}/next/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    until_composer(&page).await;
    touch(&page, &field("composer")).await;
    page
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_lane_composer_stays_readable_in_a_short_keyboard_view() {
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    let fixture = Fixture::start_with(|_| {}, false, with_a_running_lane).await;
    let page = open_mobile_lane(&fixture, 390, 844).await;
    page.execute(InsertTextParams::new("Wgypj")).await.unwrap();
    until_stored(&page, DRAFT, Some("Wgypj")).await;
    resize_visual_viewport(&page, 148).await;
    // The field is 40 high. Queue's element is 44 square: a 40 circle inside a transparent 2 border
    // that only takes presses. Both sit in one row, centred on each other.
    until_js(
        &page,
        "the one-line field is 40 high",
        r#"(() => {
            const field = document.activeElement;
            return field.dataset.evorchField === 'composer'
                && Math.abs(field.getBoundingClientRect().height - 40) < 1;
        })()"#,
    )
    .await;
    until_js(
        &page,
        "Queue takes presses in a 44 square",
        r#"(() => {
            const b = document.querySelector('[data-evorch-button="composer-send"]').getBoundingClientRect();
            return Math.abs(b.width - 44) < 1 && Math.abs(b.height - 44) < 1;
        })()"#,
    )
    .await;
    until_js(
        &page,
        "Queue's circle is 40 across, inside a 2 border",
        r#"(() => {
            const button = document.querySelector('[data-evorch-button="composer-send"]');
            const b = button.getBoundingClientRect();
            const style = getComputedStyle(button);
            const slop = parseFloat(style.borderTopWidth);
            return Math.abs(slop - 2) < 0.1 && style.borderTopColor === 'rgba(0, 0, 0, 0)'
                && style.backgroundClip === 'padding-box'
                && Math.abs(b.width - 2 * slop - 40) < 1 && Math.abs(b.height - 2 * slop - 40) < 1;
        })()"#,
    )
    .await;
    until_js(
        &page,
        "the one-line field and Queue are centred on each other",
        r#"(() => {
            const a = document.activeElement.getBoundingClientRect();
            const b = document.querySelector('[data-evorch-button="composer-send"]').getBoundingClientRect();
            return Math.abs((a.top + a.bottom) / 2 - (b.top + b.bottom) / 2) < 1;
        })()"#,
    )
    .await;

    resize_visual_viewport(&page, 420).await;
    let draft = "Wgypj\nPpygj\nTjjg";
    page.execute(InsertTextParams::new("\nPpygj\nTjjg"))
        .await
        .unwrap();
    until_stored(&page, DRAFT, Some(draft)).await;
    // Three 22.4 lines and 6 padding above and below: 79.2 inside the 1 border.
    until_js(
        &page,
        "the three lines have their normal height above the keyboard",
        "document.activeElement.clientHeight >= 79",
    )
    .await;

    resize_visual_viewport(&page, 187).await;
    until_js(
        &page,
        "all three lines fit even with less room for the editor",
        r#"(() => {
            const field = document.activeElement;
            return field.dataset.evorchField === 'composer' && field.clientHeight < 79
                && field.clientHeight >= field.scrollHeight
                && field.selectionStart === field.value.length;
        })()"#,
    )
    .await;
    resize_visual_viewport(&page, 175).await;
    until_js(
        &page,
        "when three full lines no longer fit, the end of the focused draft stays visible",
        r#"(() => {
            const field = document.activeElement;
            return field.dataset.evorchField === 'composer' && field.clientHeight < field.scrollHeight
                && field.scrollTop + field.clientHeight >= field.scrollHeight - 1
                && field.selectionStart === field.value.length && field.selectionEnd === field.value.length;
        })()"#,
    )
    .await;
    assert_eq!(value(&page, &field("composer")).await, draft);

    resize_visual_viewport(&page, 420).await;
    page.execute(InsertTextParams::new("\nFqpgy"))
        .await
        .unwrap();
    until_stored(&page, DRAFT, Some("Wgypj\nPpygj\nTjjg\nFqpgy")).await;
    until_js(
        &page,
        "four lines require the editor's own scrollbar",
        r#"document.activeElement.clientHeight >= 79
            && document.activeElement.scrollHeight > document.activeElement.clientHeight"#,
    )
    .await;
    js::<bool>(&page, "(document.activeElement.scrollTop = 0, true)").await;
    resize_visual_viewport(&page, 175).await;
    until_js(
        &page,
        "shrinking the editor does not undo a manual scroll away from the caret",
        r#"(() => {
            const field = document.activeElement;
            return field.dataset.evorchField === 'composer' && field.clientHeight < 70
                && field.scrollHeight > field.clientHeight && field.scrollTop === 0
                && field.selectionStart === field.value.length;
        })()"#,
    )
    .await;
    assert_eq!(problems(&page).await, json!([]));
    assert!(posted_commands(&fixture.http).is_empty());
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn typing_a_wrapped_third_line_keeps_the_caret_visible_without_resizing() {
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    let fixture = Fixture::start_with(|_| {}, false, with_a_running_lane).await;
    let page = open_mobile_lane(&fixture, 390, 844).await;
    for height in [163, 164, 165, 166] {
        resize_visual_viewport(&page, height).await;
        js::<bool>(&page, "(document.activeElement.select(), true)").await;
        let mut draft = "test\nCould you help me with this".to_owned();
        page.execute(InsertTextParams::new(draft.clone()))
            .await
            .unwrap();
        until_stored(&page, DRAFT, Some(&draft)).await;
        until_js(
            &page,
            "the initial two lines fit with reduced padding",
            r#"(() => {
                const field = document.activeElement;
                return field.dataset.evorchField === 'composer'
                    && field.scrollHeight === field.clientHeight
                    && parseFloat(getComputedStyle(field).paddingBottom) < 6;
            })()"#,
        )
        .await;
        let size: (f64, f64) = js(
            &page,
            r#"(() => {
                const {width, height} = document.activeElement.getBoundingClientRect();
                return [width, height];
            })()"#,
        )
        .await;
        let mut wrapped = false;
        // Later keystrokes can scroll to the caret again, masking the first wrap.
        for ch in " bug? It is clipping. Another few words.".chars() {
            draft.push(ch);
            page.execute(InsertTextParams::new(ch.to_string()))
                .await
                .unwrap();
            until_stored(&page, DRAFT, Some(&draft)).await;
            js::<bool>(
                &page,
                "new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))",
            )
            .await;
            if !js::<bool>(
                &page,
                "document.activeElement.scrollHeight > document.activeElement.clientHeight",
            )
            .await
            {
                continue;
            }
            until_js(
                &page,
                "padding returns when the third line no longer fits",
                "getComputedStyle(document.activeElement).paddingBottom === '6px'",
            )
            .await;
            let (width, editor_height, bottom_gap, caret_at_end): (f64, f64, f64, bool) = js(
                &page,
                r#"(() => {
                    const field = document.activeElement;
                    const {width, height} = field.getBoundingClientRect();
                    const padding = parseFloat(getComputedStyle(field).paddingBottom);
                    return [width, height,
                        field.scrollHeight - padding - (field.scrollTop + field.clientHeight),
                        field.dataset.evorchField === 'composer'
                            && field.selectionStart === field.value.length && field.selectionEnd === field.value.length];
                })()"#,
            )
            .await;
            assert_eq!(
                (width, editor_height),
                size,
                "the textarea should not resize"
            );
            // The caret need not reveal the bottom padding or line leading.
            assert!(
                caret_at_end && bottom_gap <= 4.0,
                "the end must remain visible after wrapping {draft:?} at {height}px (gap {bottom_gap}px)"
            );
            wrapped = true;
            break;
        }
        assert!(wrapped, "the next line must wrap at {height}px");
    }
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_wrap_after_the_caret_does_not_shift_the_first_line() {
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    let fixture = Fixture::start_with(|_| {}, false, with_a_running_lane).await;
    let page = open_mobile_lane(&fixture, 390, 844).await;
    resize_visual_viewport(&page, 164).await;
    let text = "Could you help me with this\ntest";
    page.execute(InsertTextParams::new(text)).await.unwrap();
    until_stored(&page, DRAFT, Some(text)).await;
    until_js(
        &page,
        "both lines fit with reduced padding",
        r#"(() => {
            const field = document.activeElement;
            return field.scrollHeight === field.clientHeight
                && parseFloat(getComputedStyle(field).paddingTop) < 6;
        })()"#,
    )
    .await;
    let line_position = r#"(() => {
        const field = document.activeElement;
        return parseFloat(getComputedStyle(field).paddingTop) - field.scrollTop;
    })()"#;
    let before = js::<f64>(&page, line_position).await;
    js::<bool>(
        &page,
        "(document.activeElement.setSelectionRange(0, 0), true)",
    )
    .await;
    // The extra text wraps the far end of the first line, not the caret itself.
    let prefix = "Could you help me with this ";
    page.execute(InsertTextParams::new(prefix)).await.unwrap();
    let draft = format!("{prefix}{text}");
    until_stored(&page, DRAFT, Some(&draft)).await;
    until_js(
        &page,
        "the third line overflows with normal padding",
        r#"(() => {
            const field = document.activeElement;
            return field.scrollHeight > field.clientHeight
                && getComputedStyle(field).paddingTop === '6px';
        })()"#,
    )
    .await;
    let after = js::<f64>(&page, line_position).await;
    assert!(
        (before - after).abs() <= 1.0,
        "the first line moved when padding returned: {before}px -> {after}px"
    );
    assert_eq!(
        js::<(usize, usize)>(
            &page,
            "[document.activeElement.selectionStart, document.activeElement.selectionEnd]"
        )
        .await,
        (prefix.len(), prefix.len()),
        "the caret stays where the browser put it"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_first_stop_tap_works_after_the_lane_status_row_is_removed() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_running_lane).await;
    let page = open_mobile_lane(&fixture, 844, 390).await;
    resize_visual_viewport(&page, 275).await;
    for (i, (from, to)) in [(275, 225), (260, 220)].into_iter().enumerate() {
        resize_visual_viewport(&page, from).await;
        until_js(
            &page,
            "the preceding layout has room for the status row below Stop",
            &format!(
                r#"document.querySelector('[data-evorch-button="composer-send"]').getBoundingClientRect().bottom <= {from} - 44"#
            ),
        )
        .await;
        // Let the preceding layout finish presenting before changing the viewport.
        // Otherwise the preceding resize can mask a missing repaint on the shrink.
        js::<bool>(
            &page,
            "new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))",
        )
        .await;
        resize_visual_viewport(&page, to).await;
        // The one button of an empty composer is the page's own Stop, a DOM button.
        until_js(
            &page,
            "Stop is a page button, in view and on",
            r#"(() => {
                const stop = document.querySelector('[data-evorch-button="composer-send"]');
                const r = stop.getBoundingClientRect();
                return stop.getAttribute('aria-label') === 'Stop' && !stop.disabled
                    && r.width >= 44 && r.height >= 44 && r.bottom <= visualViewport.height
                    && stop.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2));
            })()"#,
        )
        .await;
        save(&page, &format!("lane-stop-at-{to}.png")).await;
        touch(&page, &button("composer-send")).await;
        fixture
            .until("the first tap sends one Stop", |backend| {
                backend.count("command:stop_chat") == i + 1
            })
            .await;
    }
    assert_eq!(posted_commands(&fixture.http).len(), 2);
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_narrow_lane_keeps_the_text_it_queues_visible() {
    check_narrow_lane_queue(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_narrow_lane_keeps_queue_and_stop_agents_beside_the_editor() {
    check_narrow_lane_queue(true).await;
}

async fn check_narrow_lane_queue(subagents: bool) {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    let fixture = Fixture::start_with(|_| {}, false, |world| {
        with_a_running_lane(world);
        if subagents {
            world.items.iter_mut().find(|item| item["type"] == "run").unwrap()["payload"]["phase"] =
                json!("cancelled");
            world.items.push(json!({"type": "run", "payload": {
                "id": "run-child", "thread": "thr-1", "parent_run": "run-root",
                "role": "worker", "phase": "running", "revision": "1",
            }}));
            world.items.push(json!({"type": "run", "payload": {
                "id": "run-older-root", "thread": "thr-1",
                "role": "worker", "phase": "running", "revision": "1",
            }}));
        }
        world.thread_detail = Some(json!({
            "thread": "thr-1", "project": "proj-1", "title": "Fix the login redirect", "root_run": "run-root",
            "model_choice": {"type": "role_default"}, "extra_read_dirs": [], "archived": false, "pinned": false,
            "sandbox_review": {"value": {"mode": "yolo", "escalate_to_user_on_deny": false}, "origin": "inherited"},
            "revision": "1"
        }));
    }).await;
    let page = open_mobile_lane(&fixture, 320, 844).await;
    let draft = "続けてください";
    page.execute(InsertTextParams::new(draft)).await.unwrap();
    until_stored(&page, DRAFT, Some(draft)).await;
    for (width, h) in [(320, 146), (360, 138)] {
        page.execute(SetDeviceMetricsOverrideParams::new(width, 844, 3.0, true))
            .await
            .unwrap();
        resize_visual_viewport(&page, h).await;
        until_js(
            &page,
            "the inline editor and Queue are visible side by side",
            r#"(() => {
                const field = document.querySelector('[data-evorch-field="composer"]');
                const queue = document.querySelector('[data-evorch-button="composer-send"]');
                const f = field.getBoundingClientRect(), q = queue.getBoundingClientRect();
                return document.activeElement === field && field.value.length > 0
                    && f.width >= 96 && f.height >= 32 && f.top > 50
                    && document.elementFromPoint(f.left + f.width / 2, f.top + f.height / 2) === field
                    && queue.getAttribute('aria-label') === 'Queue' && !queue.disabled && q.height >= 44
                    && q.top < f.bottom && q.bottom <= visualViewport.height;
            })()"#,
        )
        .await;
        let file = if subagents {
            "lane-queue-stop-agents"
        } else {
            "lane-queue"
        };
        if std::env::var_os("WORKBENCH_WEB_SCREENSHOT_DIR").is_some() {
            let editor_width: f64 = js(
                &page,
                "document.activeElement.getBoundingClientRect().width",
            )
            .await;
            eprintln!("lane editor at {width}×{h}, subagents={subagents}: {editor_width} CSS px");
        }
        save(&page, &format!("{file}-at-{width}-{h}.png")).await;
    }
    if subagents {
        page.execute(SetDeviceMetricsOverrideParams::new(160, 844, 3.0, true))
            .await
            .unwrap();
        resize_visual_viewport(&page, 146).await;
        until_js(
            &page,
            "the width safety check disables a visible Queue",
            r#"(() => {
                const field = document.querySelector('[data-evorch-field="composer"]');
                const queue = document.querySelector('[data-evorch-button="composer-send"]');
                return field.getBoundingClientRect().width < 96 && queue.disabled
                    && queue.getBoundingClientRect().height >= 44;
            })()"#,
        )
        .await;
        js::<bool>(
            &page,
            r#"(document.querySelector('[data-evorch-button="composer-send"]').click(), true)"#,
        )
        .await;
        chord(&page, "Enter", "Enter", 13, 2).await;
    }
    resize_visual_viewport(&page, 105).await;
    until_js(
        &page,
        "Queue is disabled while the draft is clipped",
        r#"document.querySelector('[data-evorch-button="composer-send"]').disabled"#,
    )
    .await;
    chord(&page, "Enter", "Enter", 13, 0).await;
    chord(&page, "Enter", "Enter", 13, 2).await;
    resize_visual_viewport(&page, 200).await;
    until_value(&page, &field("composer"), draft).await;
    until_stored(&page, DRAFT, Some(draft)).await;
    assert!(posted_commands(&fixture.http).is_empty());
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_tight_lane_composer_preserves_send() {
    check_tight_lane_composer(844, 390, [205, 155], "/run test").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_scrolling_lane_composer_does_not_cover_warnings_above_it() {
    check_tight_lane_composer(390, 844, [420, 360], "/run test\na\nb\nc").await;
}

async fn check_tight_lane_composer(width: i64, height: i64, heights: [i64; 2], draft: &str) {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    use workbench_protocol::commands::Command;
    use workbench_protocol::envelope::RequestBody;
    use workbench_protocol::namespaces::{
        ConversationCommand,
        settings::{SandboxEscalationFeature, SandboxEscalationMode},
        workspace::NewThreadReview,
    };
    let yolo = SandboxEscalationFeature {
        mode: SandboxEscalationMode::Yolo,
        escalate_to_user_on_deny: false,
    };
    let fixture = Fixture::start_with(
        |_| {},
        false,
        |world| {
            with_a_question_in_a_lane(world);
            world.sandbox_review = Some(json!(yolo));
        },
    )
    .await;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document("delete ResizeObserverEntry.prototype.devicePixelContentBoxSize")
        .await
        .unwrap();
    page.execute(SetDeviceMetricsOverrideParams::new(
        width, height, 3.0, true,
    ))
    .await
    .unwrap();
    page.goto(format!("{}/next/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    until_composer(&page).await;
    let editor = field("composer");
    touch(&page, &editor).await;
    page.execute(InsertTextParams::new(draft)).await.unwrap();
    until_stored(&page, DRAFT, Some(draft)).await;
    for h in heights {
        resize_visual_viewport(&page, h).await;
        save(&page, &format!("lane-composer-{width}-{h}.png")).await;
        until_js(
                &page,
                "the entire Send target and the focused input are visible",
                r#"(() => {
                    const field = document.querySelector('[data-evorch-field="composer"]');
                    const send = document.querySelector('[data-evorch-button="composer-send"]');
                    const r = send.getBoundingClientRect();
                    const x = r.left + r.width / 2;
                    return document.activeElement === field && field.getBoundingClientRect().top >= 0
                        && r.height >= 44 && r.bottom <= visualViewport.height && !send.disabled
                        && document.elementFromPoint(x, r.top + 2) === send
                        && document.elementFromPoint(x, r.bottom - 2) === send;
                })()"#,
            ).await;
    }
    if draft.contains('\n') {
        until_js(
                &page,
                "the capped textarea still scrolls but does not contribute an opaque overlay",
                r#"(() => {
                    const field = document.activeElement;
                    const style = getComputedStyle(field);
                    const padding = parseFloat(style.paddingTop) + parseFloat(style.paddingBottom)
                        + parseFloat(style.borderTopWidth) + parseFloat(style.borderBottomWidth);
                    const height = field.getBoundingClientRect().height;
                    return Math.abs(height - padding - 3 * parseFloat(style.lineHeight)) < 1
                        && field.scrollHeight > field.clientHeight && parseFloat(style.fontSize) >= 16
                        && style.backgroundColor === 'rgba(0, 0, 0, 0)';
                })()"#,
            ).await;
        assert!(posted_commands(&fixture.http).is_empty());
    } else {
        resize_visual_viewport(&page, 105).await;
        until_js(
            &page,
            "Send is disabled while the landscape editor cannot fit",
            r#"document.querySelector('[data-evorch-button="composer-send"]').disabled"#,
        )
        .await;
        resize_visual_viewport(&page, heights[1]).await;
        save(&page, "lane-composer-landscape-restored.png").await;
        until_js(
            &page,
            "Send returns without another input",
            r#"(() => {
                const send = document.querySelector('[data-evorch-button="composer-send"]');
                const r = send.getBoundingClientRect();
                return !send.disabled && r.bottom <= visualViewport.height && r.height >= 44
                    && document.elementFromPoint(r.left + r.width / 2, r.bottom - 2) === send;
            })()"#,
        )
        .await;
        touch(&page, &button("composer-send")).await;
        fixture
            .until("the visible Send submits /run", |backend| {
                backend.count("command:create_execution") == 1
            })
            .await;
        let world = fixture.backend.world.lock().unwrap();
        let request: RequestEnvelope = serde_json::from_value(world.commands[0].clone()).unwrap();
        let RequestBody::Command(Command::Conversation(ConversationCommand::CreateExecution(args))) =
            request.body
        else {
            panic!("unexpected request: {request:?}");
        };
        assert_eq!(args.text, "test");
        assert_eq!(
            args.thread_review,
            Some(NewThreadReview::Inherit {
                expected_default: Some(yolo)
            }),
        );
    }
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

async fn check_composer_through_keyboard_resize(
    fixture: Fixture,
    width: i64,
    height: i64,
    heights: [i64; 2],
) {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    // Match the CSS-box × DPR fallback used in the question editor test above.
    page.evaluate_on_new_document("delete ResizeObserverEntry.prototype.devicePixelContentBoxSize")
        .await
        .unwrap();
    page.execute(SetDeviceMetricsOverrideParams::new(
        width, height, 3.0, true,
    ))
    .await
    .unwrap();
    page.goto(format!("{}/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    until_composer(&page).await;
    let lane = fixture.backend.world.lock().unwrap().lane.is_some();
    if lane {
        fixture
            .until(
                "the conversation has requested its lane report",
                |backend| backend.count("query:get_lane") > 0,
            )
            .await;
    }
    let selector = field("composer");
    touch(&page, &selector).await;
    until_js(
        &page,
        "the composer has focus",
        &format!("document.activeElement.matches('{selector}')"),
    )
    .await;
    js::<bool>(
        &page,
        r#"(() => {
            window.__composer = document.activeElement;
            window.__composerBlurred = false;
            window.__composerCollapsed = false;
            __composer.addEventListener('blur', () => { window.__composerBlurred = true; });
            new MutationObserver(records => {
                __composerCollapsed ||= records.some(record => /(?:^|;)\s*height: 0px(?:;|$)/.test(record.oldValue));
            }).observe(__composer, {attributes: true, attributeFilter: ['style'], attributeOldValue: true});
            const visible = e => {
                const r = e.getBoundingClientRect();
                return r.width > 0 && r.height >= 30 && r.top >= 0
                    && r.bottom <= visualViewport.height
                    && e.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2));
            };
            window.__composerRowVisible = () => visible(__composer)
                && visible(document.querySelector('[data-evorch-button="composer-send"]'));
            return true;
        })()"#,
    )
    .await;

    let [first, short] = heights;
    resize_visual_viewport(&page, first).await;
    page.execute(InsertTextParams::new("あ")).await.unwrap();
    until_value(&page, &selector, "あ").await;
    // Wait for the first input to be laid out, not just written to the DOM.
    until_js(
        &page,
        "the single-line draft is measured",
        "__composer.clientHeight > 0 && __composer.clientHeight <= 44",
    )
    .await;

    resize_visual_viewport(&page, short).await;
    until_focused_composer_row(&page, short).await;
    page.execute(InsertTextParams::new("いう")).await.unwrap();
    until_value(&page, &selector, "あいう").await;

    // The lane's input grows to three visible rows with the keyboard open, then
    // scrolls internally. The landscape case exercises the unchanged composer.
    let additions = if lane {
        &["\n二", "\n三", "\n四", "\n五"][..]
    } else {
        &["\n二\n三\n四\n五"][..]
    };
    let mut draft = String::from("あいう");
    for (i, &addition) in additions.iter().enumerate() {
        let before: f64 = js(&page, "__composer.getBoundingClientRect().height").await;
        page.execute(InsertTextParams::new(addition)).await.unwrap();
        draft.push_str(addition);
        until_value(&page, &selector, &draft).await;
        if lane && i >= 2 {
            until_js(
                &page,
                "the capped textarea scrolls without clipping the input row",
                "__composerBlurred || (__composer.scrollHeight > __composer.clientHeight && __composerRowVisible())",
            ).await;
            assert!(
                (js::<f64>(&page, "__composer.getBoundingClientRect().height").await - before)
                    .abs()
                    < 1.0
            );
        } else {
            until_js(
                &page,
                "the textarea grows without clipping the input row",
                &format!("__composerBlurred || (__composer.getBoundingClientRect().height > {before} && __composerRowVisible())"),
            ).await;
        }
        until_focused_composer_row(&page, short).await;
    }
    assert!(
        js::<bool>(&page, "!__composerCollapsed").await,
        "the focused composer collapsed while measuring its text",
    );

    if lane {
        let check_lane = |rows: u8| {
            format!(
                r#"(() => {{
            const r = __composer.getBoundingClientRect();
            const c = getComputedStyle(__composer);
            const h = parseFloat(c.lineHeight);
            const padding = parseFloat(c.paddingTop) + parseFloat(c.paddingBottom)
                + parseFloat(c.borderTopWidth) + parseFloat(c.borderBottomWidth);
            const send = document.querySelector('[data-evorch-button="composer-send"]').getBoundingClientRect();
            return r.width > 320 && r.bottom <= send.top + 1 && send.height >= 44
                && Math.abs(r.height - ({rows} * h + padding)) < 1;
        }})()"#
            )
        };
        assert!(
            js::<bool>(&page, &check_lane(3)).await,
            "full-width three-row editor"
        );
        resize_visual_viewport(&page, height).await;
        until_js(
            &page,
            "the editor shows four rows after the keyboard closes",
            &check_lane(4),
        )
        .await;
        until_focused_composer_row(&page, height).await;
        assert_eq!(value(&page, &selector).await, "あいう\n二\n三\n四\n五");
    } else {
        // A viewport smaller than the top bar cannot show the row at all. It must come
        // back, on the same focused DOM node, when there is room again.
        resize_visual_viewport(&page, 48).await;
        until_js(
            &page,
            "the still-focused input is completely clipped",
            "__composerBlurred || __composer.style.clipPath === 'inset(50%)'",
        )
        .await;
        assert!(
            js::<bool>(
                &page,
                "document.activeElement === __composer && !__composerBlurred"
            )
            .await
        );
        resize_visual_viewport(&page, short).await;
        until_focused_composer_row(&page, short).await;
        assert_eq!(value(&page, &selector).await, "あいう\n二\n三\n四\n五");
    }
    until_hash(&page, "#/t/thr-1").await;
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn find_stays_visible_in_a_short_landscape_conversation() {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    let fixture = Fixture::start_with(|_| {}, false, with_a_question).await;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document("delete ResizeObserverEntry.prototype.devicePixelContentBoxSize")
        .await
        .unwrap();
    page.execute(SetDeviceMetricsOverrideParams::new(844, 390, 3.0, true))
        .await
        .unwrap();
    page.goto(format!("{}/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    until_composer(&page).await;
    touch(&page, &field("composer")).await;
    resize_visual_viewport(&page, 230).await;
    ctrl(&page, 'f').await;
    until_js(
        &page,
        "Find opens in the short viewport",
        r#"(() => {
        const f = document.activeElement;
        const r = f.getBoundingClientRect();
        return f.dataset.evorchField === 'find-query' && r.top >= 0 && r.bottom <= 230
            && document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2) === f;
    })()"#,
    )
    .await;
    page.execute(InsertTextParams::new("redirect"))
        .await
        .unwrap();
    until_value(&page, &field("find-query"), "redirect").await;
    js::<bool>(
        &page,
        r#"(() => {
            window.__find = document.activeElement;
            window.__findBlurred = false;
            __find.addEventListener('blur', () => { window.__findBlurred = true; });
            return true;
        })()"#,
    )
    .await;
    resize_visual_viewport(&page, 48).await;
    until_js(
        &page,
        "Find is clipped without being unregistered",
        "__findBlurred || __find.style.clipPath === 'inset(50%)'",
    )
    .await;
    resize_visual_viewport(&page, 230).await;
    until_js(
        &page,
        "Find is visible again",
        "__find.style.display !== 'none' && __find.style.clipPath === 'none'",
    )
    .await;
    assert!(
        js::<bool>(&page, "document.activeElement === __find && !__findBlurred").await,
        "Find lost focus while clipped"
    );
    assert_eq!(value(&page, &field("find-query")).await, "redirect");
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

async fn resize_visual_viewport(page: &Page, height: i64) {
    js::<bool>(
        page,
        &format!(r#"(() => {{
            Object.defineProperty(visualViewport, 'height', {{ configurable: true, value: {height} }});
            visualViewport.dispatchEvent(new Event('resize'));
            return true;
        }})()"#),
    )
    .await;
    until_js(
        page,
        "the canvas has resized",
        &format!("document.querySelector('canvas').height === {}", height * 3),
    )
    .await;
}

async fn until_focused_composer_row(page: &Page, height: i64) {
    until_js(
        page,
        "the input row has either moved into view or lost focus",
        "__composerBlurred || __composerRowVisible()",
    )
    .await;
    assert!(
        js::<bool>(
            page,
            "document.activeElement === __composer && !__composerBlurred"
        )
        .await,
        "the composer lost focus at visualViewport.height={height}",
    );
}

// Given: a page of a desktop's width (the dock of the desktop's panes)
// When: words are typed in the composer
// Then: the page's textarea and its Send and Paste stand over the canvas where the dock has the
//       composer (inside the window, wide, and 16px or more), Ctrl+K opens the thread search as an
//       element of the page, and Send delivers the words
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_composer_stands_over_the_dock_at_a_desktops_width() {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.execute(SetDeviceMetricsOverrideParams::new(1280, 800, 1.0, false))
        .await
        .unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.goto(format!("{}/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    until_composer(&page).await;
    let rect: Value = js(
        &page,
        &format!(
            r#"(() => {{ const r = document.querySelector('{}').getBoundingClientRect();
                return {{left: r.left, top: r.top, width: r.width, height: r.height,
                         font: parseFloat(getComputedStyle(document.querySelector('{}')).fontSize),
                         iw: innerWidth, ih: innerHeight}}; }})()"#,
            field("composer"),
            field("composer")
        ),
    )
    .await;
    assert!(rect["width"].as_f64().unwrap() > 300.0, "{rect}");
    assert!(rect["left"].as_f64().unwrap() >= 0.0);
    assert!(
        rect["left"].as_f64().unwrap() + rect["width"].as_f64().unwrap()
            <= rect["iw"].as_f64().unwrap(),
        "{rect}"
    );
    assert!(
        rect["top"].as_f64().unwrap() + rect["height"].as_f64().unwrap()
            <= rect["ih"].as_f64().unwrap()
    );
    assert!(rect["font"].as_f64().unwrap() >= 16.0);
    click(&page, &field("composer")).await;
    page.find_element(field("composer"))
        .await
        .unwrap()
        .type_str("hello from the dock")
        .await
        .unwrap();
    save(&page, "composer-desktop.png").await;
    ctrl(&page, 'k').await;
    until_js(
        &page,
        "the thread search takes the focus",
        &format!(
            r#"document.activeElement.matches('{}')"#,
            field("thread-search-query")
        ),
    )
    .await;
    save(&page, "thread-search-desktop.png").await;
    escape(&page).await;
    until_js(
        &page,
        "the thread search is closed",
        &format!(
            r#"(() => {{ const e = document.querySelector('{}');
                return !e || getComputedStyle(e).display === 'none'; }})()"#,
            field("thread-search-query")
        ),
    )
    .await;
    click(&page, &field("composer")).await;
    save(&page, "composer-desktop.png").await;
    click(&page, &button("composer-send")).await;
    fixture
        .until("the message arrives", |backend| {
            sent_texts(backend) == ["hello from the dock"]
        })
        .await;
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

/// "New conversation" on the project's screen.
const NEW_CONVERSATION_BUTTON: (f64, f64) = (195.0, 78.0);

const NEW_CONVERSATION: &str = "evorch:new-conversation:proj-1";

// `is_connected` alone can become true before the canvas has painted its enabled controls.
// Observe WebGL draw calls from eframe and remember the first frame that had a live cut.
fn connected_paint_probe(glue: &str) -> String {
    format!(
        r#"(() => {{
            let ui;
            import('./{glue}').then(module => {{ ui = module; }});
            for (const Context of [WebGLRenderingContext, WebGL2RenderingContext]) {{
                const draw = Context.prototype.drawElements;
                Context.prototype.drawElements = function (...args) {{
                    const result = draw.apply(this, args);
                    if (this.canvas.id === 'evorch-canvas' && ui?.is_connected()) {{
                        window.__paints = (window.__paints ?? 0) + 1;
                        if (window.__readHistory) window.__paintedHistory = true;
                        window.dispatchEvent(new Event('evorch-test-state'));
                    }}
                    return result;
                }};
            }}
        }})()"#
    )
}

// Wait for a change, not for a quiet period. pushState uses Navigation's currententrychange,
// not hashchange. The same condition check also handles events that already occurred.
async fn wait_for_web_state(page: &Page, predicate: &str) {
    let expression = format!(
        r#"new Promise(resolve => {{
            const check = () => {{
                if (!({predicate})) return;
                observer.disconnect();
                window.removeEventListener('evorch-test-state', check);
                navigation.removeEventListener('currententrychange', check);
                resolve(true);
            }};
            const observer = new MutationObserver(check);
            observer.observe(document, {{subtree: true, childList: true, attributes: true}});
            window.addEventListener('evorch-test-state', check);
            navigation.addEventListener('currententrychange', check);
            check();
        }})"#
    );
    let matched = page
        .evaluate_expression(
            EvaluateParams::builder()
                .expression(expression)
                .await_promise(true)
                .return_by_value(true)
                .build()
                .unwrap(),
        )
        .await
        .unwrap_or_else(|error| panic!("waiting for {predicate}: {error}"))
        .into_value::<bool>()
        .unwrap();
    assert!(matched, "{predicate}");
}

const MARKDOWN_PROBE: &str = r#"
(() => {
    const read = Response.prototype.arrayBuffer;
    Response.prototype.arrayBuffer = async function (...args) {
        const buffer = await read.apply(this, args);
        if (this.url.endsWith('/api/v1/request')) {
            const reply = JSON.parse(new TextDecoder().decode(buffer));
            if (reply.payload?.payload?.payload?.type === 'committed_history') {
                window.__readHistory = true;
            }
        }
        return buffer;
    };
    window.__spoken = [];
    SpeechSynthesis.prototype.speak = function (utterance) {
        window.__spoken.push(utterance.text);
        window.dispatchEvent(new Event('evorch-test-state'));
    };
    window.__tabKeydowns = 0;
    window.__paintCountAtLastTab = 0;
    window.addEventListener('keydown', event => {
        if (event.key === 'Tab') {
            window.__tabKeydowns++;
            window.__paintCountAtLastTab = window.__paints ?? 0;
            window.dispatchEvent(new Event('evorch-test-state'));
        }
    }, true);
    window.addEventListener('pointerup', event => {
        if (event.button === 2 && event.target.id === 'evorch-canvas') {
            window.__paintCountAtContextRelease = window.__paints;
        }
    }, true);
})()
"#;

// A target's own CDP record, not the arguments the workbench passed to window.open.
async fn open_markdown_tab(fixture: &Fixture, page: &Page, destination: &str, point: (f64, f64)) {
    use chromiumoxide::cdp::browser_protocol::target::{
        CloseTargetParams, EventTargetCreated, EventTargetInfoChanged,
    };
    let mut targets = futures_util::stream::select(
        fixture
            .browser
            .event_listener::<EventTargetCreated>()
            .await
            .unwrap()
            .map(|event| event.target_info.clone()),
        fixture
            .browser
            .event_listener::<EventTargetInfoChanged>()
            .await
            .unwrap()
            .map(|event| event.target_info.clone()),
    );
    tap(page, point.0, point.1).await;
    let target = loop {
        let target = targets.next().await.expect("browser target event");
        if target.url == destination {
            break target;
        }
    };
    assert_eq!(target.r#type, "page");
    assert_ne!(&target.target_id, page.target_id());
    assert!(!target.can_access_opener, "{target:?}");
    let opened = fixture
        .browser
        .get_page(target.target_id.clone())
        .await
        .unwrap();
    assert!(js::<bool>(&opened, "window.opener === null").await);
    assert_eq!(js::<String>(&opened, "document.referrer").await, "");
    assert_eq!(js::<String>(page, "location.hash").await, "#/t/thr-1");
    fixture
        .browser
        .execute(CloseTargetParams::new(target.target_id))
        .await
        .unwrap();
    page.bring_to_front().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn web_speaks_nothing_for_markdown_links_buttons_and_tab_navigation() {
    use chromiumoxide::cdp::browser_protocol::input::{
        DispatchMouseEventParams, DispatchMouseEventType, MouseButton,
    };
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let destination = |name: &str| format!("{}/link-test/{name}", fixture.base);
    let (ordinary, bare, image) = (
        destination("ordinary"),
        destination("bare"),
        destination("image.png"),
    );
    fixture.backend.world.lock().unwrap().history.push(json!({
        "thread": "thr-1", "run": "run-1", "index": "1", "role": "assistant",
        "content": {"type": "inline", "payload": {"text": format!(
            "Link examples:\n\n[Ordinary link]({ordinary})\n\n{bare}\n\n![Image label]({image})"
        )}}
    }));
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document(connected_paint_probe(&fixture.glue()))
        .await
        .unwrap();
    page.evaluate_on_new_document(MARKDOWN_PROBE).await.unwrap();
    page.goto(format!("{}/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    wait_for_web_state(&page, "window.__paintedHistory === true").await;
    save(&page, "r1-markdown-links.png").await;
    assert!(
        !fixture
            .http
            .all()
            .iter()
            .any(|seen| seen.target.ends_with("image.png")),
        "an image in Markdown must not be loaded automatically"
    );
    let ordinary_at = (60.0, 152.0);
    open_markdown_tab(&fixture, &page, &ordinary, ordinary_at).await;

    page.move_mouse(chromiumoxide::layout::Point::new(
        ordinary_at.0,
        ordinary_at.1,
    ))
    .await
    .unwrap();
    wait_for_web_state(
        &page,
        "document.getElementById('evorch-canvas').style.cursor === 'pointer'",
    )
    .await;
    for event in [
        DispatchMouseEventType::MousePressed,
        DispatchMouseEventType::MouseReleased,
    ] {
        page.execute(
            DispatchMouseEventParams::builder()
                .r#type(event)
                .x(ordinary_at.0)
                .y(ordinary_at.1)
                .button(MouseButton::Right)
                .click_count(1)
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    }
    // An unrelated frame (including the one handling the button down) is not
    // enough: the menu opens on secondary click, when the button is released.
    wait_for_web_state(
        &page,
        "window.__paints > window.__paintCountAtContextRelease",
    )
    .await;
    save(&page, "r1-markdown-menu.png").await;
    open_markdown_tab(&fixture, &page, &ordinary, (111.0, 165.0)).await;
    open_markdown_tab(&fixture, &page, &bare, (75.0, 186.0)).await;
    open_markdown_tab(&fixture, &page, &image, (70.0, 220.0)).await;

    // The link targets above prove that link clicks were handled. Change to the project screen
    // without reloading so the speech probe still covers those clicks, then click its button.
    let paints_before_project = js::<usize>(&page, "window.__paints").await;
    page.evaluate("location.hash = '#/p/proj-1'").await.unwrap();
    wait_for_web_state(
        &page,
        &format!("location.hash === '#/p/proj-1' && window.__paints > {paints_before_project}"),
    )
    .await;
    let paints_before_button = js::<usize>(&page, "window.__paints").await;
    tap(&page, NEW_CONVERSATION_BUTTON.0, NEW_CONVERSATION_BUTTON.1).await;
    wait_for_web_state(
        &page,
        &format!(
            "location.hash.startsWith('#/t/') && location.hash !== '#/t/thr-1' && \
             document.querySelector('{}')?.getClientRects().length > 0 && \
             window.__paints > {paints_before_button}",
            field("composer")
        ),
    )
    .await;

    // Wait until all three Tab keydowns and the subsequent canvas frame have been observed.
    for _ in 0..3 {
        chord(&page, "Tab", "Tab", 9, 0).await;
    }
    wait_for_web_state(
        &page,
        "window.__tabKeydowns >= 3 && window.__paints > window.__paintCountAtLastTab",
    )
    .await;
    assert_eq!(
        js::<usize>(&page, "window.__spoken.length").await,
        0,
        "links, a button click and Tab navigation must not trigger speech"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// ---- inertia of a flick, with the events of Chromium on Android -----------------------------

/// What the page needs to see what a flick does to the canvas. It reads a block of the
/// conversation after every frame the canvas draws (`__draws`: a hash of each) and notes where
/// the touch events fall among those frames. `__skew` moves the page's `performance.now`
/// forward, so that the frames before it are no longer recent for egui.
const FLING_PROBE: &str = r#"
(() => {
    window.__skew = 0;
    window.__skewNext = false;
    const now = Performance.prototype.now;
    Performance.prototype.now = function () { return now.call(this) + window.__skew; };
    window.__draws = [];
    window.__movedAt = null;
    window.__released = null;
    window.__touchEnded = false;
    let pending = false;
    for (const Context of [WebGLRenderingContext, WebGL2RenderingContext]) {
        const draw = Context.prototype.drawElements;
        Context.prototype.drawElements = function (...args) {
            const result = draw.apply(this, args);
            if (this.canvas.id === 'evorch-canvas' && !pending) {
                pending = true;
                const gl = this;
                // Still in the task of the frame, so that the drawing buffer is there to be read.
                queueMicrotask(() => {
                    pending = false;
                    const width = 160, height = Math.floor(gl.drawingBufferHeight * 0.5);
                    const block = new Uint8Array(width * height * 4);
                    gl.readPixels(Math.floor(gl.drawingBufferWidth * 0.1),
                        Math.floor(gl.drawingBufferHeight * 0.25), width, height,
                        gl.RGBA, gl.UNSIGNED_BYTE, block);
                    let hash = 2166136261;
                    for (let i = 0; i < block.length; i += 4) hash = Math.imul(hash ^ block[i], 16777619);
                    window.__draws.push(hash >>> 0);
                    window.dispatchEvent(new Event('evorch-test-state'));
                });
            }
            return result;
        };
    }
    const note = (type, field) => addEventListener(type, () => {
        window[field] = window.__draws.length;
    }, { capture: true, passive: true });
    note('touchmove', '__movedAt');
    addEventListener('touchmove', () => {
        if (window.__skewNext) {
            window.__skewNext = false;
            window.__skew += 150;
        }
    }, { capture: true, passive: true });
    // Only the touch-type `pointerup` of a real input, and then the `touchend` that follows it.
    addEventListener('pointerup', (event) => {
        if (event.isTrusted && event.pointerType === 'touch') window.__released = window.__draws.length;
    }, { capture: true, passive: true });
    addEventListener('touchend', (event) => {
        if (event.isTrusted && window.__released !== null) window.__touchEnded = true;
    }, { capture: true, passive: true });
    // Resolves with how many frames after the release changed the picture, once that is
    // `enough`, or after `budget` animation frames.
    window.__afterRelease = (enough, budget) => new Promise((resolve) => {
        let frames = 0;
        const check = () => {
            const draws = window.__draws;
            let changed = 0;
            for (let i = Math.max(window.__released, 1); i < draws.length; i++) {
                if (draws[i] !== draws[i - 1]) changed++;
            }
            if (changed >= enough || ++frames >= budget) resolve(changed);
            else requestAnimationFrame(check);
        };
        requestAnimationFrame(check);
    });
})();
"#;

/// `Input.dispatchTouchEvent` with the time at which the event happened. Chromium sends the DOM
/// `pointerup` and then the `touchend` for a touch end, as it does on Android.
#[derive(serde::Serialize)]
struct TouchAt {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "touchPoints")]
    touch_points: Vec<Value>,
    timestamp: f64,
}

impl chromiumoxide::types::Method for TouchAt {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        "Input.dispatchTouchEvent".into()
    }
}

impl chromiumoxide::types::Command for TouchAt {
    type Response = Value;
}

async fn touch_event(page: &Page, kind: &'static str, y: Option<f64>, timestamp: f64) {
    let touch_points = y
        .map(|y| vec![json!({"x": 195.0, "y": y, "id": 1})])
        .unwrap_or_default();
    page.execute(TouchAt {
        kind,
        touch_points,
        timestamp,
    })
    .await
    .unwrap();
}

/// One flick down the conversation. The touch events carry the times they would have on a phone:
/// 20 ms apart, with the lifting 20 ms after the last move. Returns how many of the first 120
/// frames after the lifting changed the picture, counted up to 4.
async fn flick(page: &Page) -> usize {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let release = now - 0.01;
    let last_move = release - 0.02;
    touch_event(page, "touchStart", Some(300.0), last_move - 0.06).await;
    for (index, y) in [340.0, 380.0].into_iter().enumerate() {
        touch_event(
            page,
            "touchMove",
            Some(y),
            last_move - 0.04 + 0.02 * index as f64,
        )
        .await;
    }
    // A frame has drawn the drag, which is going on now.
    wait_for_web_state(
        page,
        "window.__movedAt !== null && window.__draws.length > window.__movedAt",
    )
    .await;
    // The last move and the lifting follow each other with no frame between them, as they did
    // when Chromium on Android was seen to lose the velocity. egui measures it over the passes of
    // the last 100 ms: the page's clock jumps by 150 ms as the last move comes, so the passes
    // of the drag are too old and the `pointerup` finds no velocity, as it does when frames are
    // slow.
    js::<bool>(page, "(window.__skewNext = true)").await;
    futures_util::future::join(
        touch_event(page, "touchMove", Some(420.0), last_move),
        touch_event(page, "touchEnd", None, release),
    )
    .await;
    let evaluated = page
        .evaluate_expression(
            EvaluateParams::builder()
                .expression("window.__afterRelease(4, 120)")
                .await_promise(true)
                .return_by_value(true)
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    evaluated.into_value::<usize>().unwrap()
}

// Given: a long conversation on a phone, and a finger flicking down it, with the events in the order
//        Chromium on Android sends them: the `pointerup` (which eframe runs egui for at once), and
//        the `touchend` that is drawn in a later frame, when egui's own velocity is zero
// When: the finger is lifted 20 ms after its last move
// Then: the conversation goes on moving by itself after the lifting
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_flick_lifted_by_pointerup_before_touchend_goes_on_moving() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    fixture.backend.world.lock().unwrap().history = (0..80)
        .map(|index| {
            json!({
                "thread": "thr-1", "run": "run-1", "index": index.to_string(), "role": "assistant",
                "content": {"type": "inline", "payload": {"text": format!("Line {index}")}}
            })
        })
        .collect();
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document(connected_paint_probe(&fixture.glue()))
        .await
        .unwrap();
    // Besides its own checks, it notes when the history was read, which `__paintedHistory` needs.
    page.evaluate_on_new_document(MARKDOWN_PROBE).await.unwrap();
    page.evaluate_on_new_document(FLING_PROBE).await.unwrap();
    page.goto(format!("{}/#/t/thr-1", fixture.base))
        .await
        .unwrap();
    wait_for_web_state(&page, "window.__paintedHistory === true").await;

    let moved = flick(&page).await;
    assert!(
        js::<bool>(&page, "window.__released !== null && window.__touchEnded").await,
        "the touch-type pointerup and the touchend after it were not both seen"
    );
    assert!(
        moved >= 4,
        "after the lifting only {moved} frames moved the conversation"
    );
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

/// The project button is on the canvas. Both tests must tap only after a connected draw,
/// including on a second tab, and observe the navigation and composer before typing.
async fn open_new_conversation(fixture: &Fixture) -> (Page, String) {
    let page = fixture.browser.new_page("about:blank").await.unwrap();
    page.evaluate_on_new_document(PROBE).await.unwrap();
    page.evaluate_on_new_document(connected_paint_probe(&fixture.glue()))
        .await
        .unwrap();
    page.goto(format!("{}/#/p/proj-1", fixture.base))
        .await
        .unwrap();
    page.bring_to_front().await.unwrap();
    wait_for_web_state(&page, "window.__paints > 0").await;
    tap(&page, NEW_CONVERSATION_BUTTON.0, NEW_CONVERSATION_BUTTON.1).await;
    wait_for_web_state(
        &page,
        &format!(
            "location.hash.startsWith('#/t/') && document.querySelector('{}')?.getClientRects().length > 0",
            field("composer")
        ),
    )
    .await;
    let hash: String = js(&page, "location.hash").await;
    (page, hash.strip_prefix("#/t/").unwrap().to_owned())
}

fn created_executions(fixture: &Fixture) -> usize {
    fixture.backend.count("command:create_execution")
}

// Given: a new conversation (its thread id is the tab's own) with words typed in it
// When: the first message is refused for good, the page is reloaded, and then the core takes the
//       message in
// Then: right after the refusal the words are in the composer (the new conversation has no bubble
//       to show them in); after the reload the same tab finds the same new conversation with the
//       words in it; once the core took the message in, the draft key and the tab's id are gone
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn the_first_message_of_a_new_conversation_is_kept_until_the_core_takes_it_in() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let (page, thread) = open_new_conversation(&fixture).await;
    let hash = format!("#/t/{thread}");
    let draft = format!("evorch:draft:{thread}");
    let has_draft = format!("localStorage.getItem('{draft}') === 'first words'");
    let has_words = format!(
        "document.querySelector('{}')?.value === 'first words'",
        field("composer")
    );
    click(&page, &field("composer")).await;
    page.find_element(field("composer"))
        .await
        .unwrap()
        .type_str("first words")
        .await
        .unwrap();
    wait_for_web_state(&page, &has_draft).await;
    assert_eq!(
        js::<Option<String>>(
            &page,
            &format!("sessionStorage.getItem('{NEW_CONVERSATION}')")
        )
        .await
        .as_deref(),
        Some(thread.as_str()),
        "the tab keeps the id of its new conversation (and the draft is in the shared storage)"
    );
    assert_eq!(stored(&page, NEW_CONVERSATION).await, None);

    // Refused for good: the words are back in the composer at once, and in the key.
    fixture.backend.world.lock().unwrap().refuse_commands = true;
    click(&page, &button("composer-send")).await;
    fixture
        .backend
        .wait_for_requests("command:create_execution", 1)
        .await;
    // The locked composer shows the words too, until the refusal is read.
    wait_for_web_state(
        &page,
        &format!(
            "{has_words} && !document.querySelector('{}').readOnly",
            field("composer")
        ),
    )
    .await;
    assert_eq!(stored(&page, &draft).await.as_deref(), Some("first words"));

    // Reloaded: the same tab finds the same conversation and the words.
    page.reload().await.unwrap();
    wait_for_web_state(&page, &has_words).await;
    assert_eq!(js::<String>(&page, "location.hash").await, hash);

    // The core takes it in: the key and the tab's id go (the first one is no draft any more).
    fixture.backend.world.lock().unwrap().refuse_commands = false;
    click(&page, &button("composer-send")).await;
    fixture
        .backend
        .wait_for_requests("command:create_execution", 2)
        .await;
    wait_for_web_state(
        &page,
        &format!("localStorage.getItem('{draft}') === null && sessionStorage.getItem('{NEW_CONVERSATION}') === null"),
    )
    .await;
    assert_eq!(created_executions(&fixture), 2);
    assert_eq!(problems(&page).await, json!([]));
    fixture.shutdown().await;
}

// Given: a new conversation in one tab, with words typed, and the same project's New conversation
//        opened independently in another tab of the same browser
// When: the other tab types its own words, and the first tab is reloaded
// Then: the two are conversations of their own (two ids), and the first tab finds its own words
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chrome or Chromium and the dist; run with --run-ignored only (CI browser-e2e job)"]
async fn a_new_conversation_in_another_tab_is_a_conversation_of_its_own() {
    let fixture = Fixture::start_with(|_| {}, false, with_a_thread).await;
    let mut tabs = Vec::new();
    for words in ["words of the first tab", "words of the second tab"] {
        let (page, thread) = open_new_conversation(&fixture).await;
        assert_eq!(value(&page, &field("composer")).await, "", "{words}");
        click(&page, &field("composer")).await;
        page.find_element(field("composer"))
            .await
            .unwrap()
            .type_str(words)
            .await
            .unwrap();
        until_stored(&page, &format!("evorch:draft:{thread}"), Some(words)).await;
        tabs.push((page, thread, words));
    }
    assert_ne!(tabs[0].1, tabs[1].1, "two tabs, two new conversations");

    let (first, thread, words) = &tabs[0];
    first.bring_to_front().await.unwrap();
    first.reload().await.unwrap();
    until_composer(first).await;
    assert_eq!(
        js::<String>(first, "location.hash").await,
        format!("#/t/{thread}")
    );
    until_value(first, &field("composer"), words).await;
    assert_eq!(problems(first).await, json!([]));
    fixture.shutdown().await;
}
