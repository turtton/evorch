//! A production core composition with the real renderer helper (real CEF) behind a Unix
//! socket, and desktop windows of the core-client page connected to it through the real
//! connection actor. Shared by the CEF end-to-end test and the display measurement; both
//! are `#[ignore]`d (the `cef-e2e` job supplies `EVORCH_RENDERER_EXE`).
#![allow(dead_code)]
use async_trait::async_trait;
use egui_kittest::Harness;
use gui::core_client::{
    CoreClientScreen, Shared,
    connection::{Action, serve},
};
use runtime::artifacts::{ArtifactPages as _, ArtifactRecord, CaptureRequest, store_with_refs};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use workbench_host::areas::browser::run_pages::RuntimePages;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    namespaces::artifacts::ArtifactRef,
};
use workspace_state::{
    ProjectId as StateProject, SidebarDocument, SidebarStore, ThreadId as StateThread, ThreadRecord,
};

pub const PROJECT: &str = "p1";
pub const THREAD: &str = "t1";
pub const RUN: &str = "r1";

/// A page that fills its canvas with a changing colour and stamps the time (0.1 ms units
/// since the epoch, modulo 2^32) into four 8x8 gray blocks at the top left; the same
/// fixture as `scripts/measure-renderer`, so a stamp decodes the same way everywhere.
pub const STAMP_PAGE: &str = r##"<!doctype html><html><body style="margin:0;overflow:hidden;background:#000">
<canvas id="c"></canvas>
<script>
const c = document.getElementById('c');
const g = c.getContext('2d', { alpha: false });
function fit() { c.width = window.innerWidth; c.height = window.innerHeight; }
fit();
window.addEventListener('resize', fit);
let n = 0;
(function draw() {
  n += 1;
  const v = n % 200;
  g.fillStyle = 'rgb(' + v + ',' + (255 - v) + ',160)';
  g.fillRect(0, 0, c.width, c.height);
  const t = Math.floor((performance.timeOrigin + performance.now()) * 10) % 4294967296;
  for (let i = 0; i < 4; i++) {
    const byte = Math.floor(t / Math.pow(256, i)) % 256;
    g.fillStyle = 'rgb(' + byte + ',' + byte + ',' + byte + ')';
    g.fillRect(i * 8, 0, 8, 8);
  }
  requestAnimationFrame(draw);
})();
</script></body></html>"##;

/// Units of 0.1 ms since the epoch, modulo 2^32.
pub fn now_ticks() -> u32 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    ((d.as_nanos() / 100_000) % (1u128 << 32)) as u32
}

/// The page's stamp in the pixels of a frame `width` pixels wide (gray blocks, so any
/// channel carries the byte).
pub fn stamp(pixel_byte_at: impl Fn(usize) -> u8, width: usize, height: usize) -> Option<u32> {
    if width < 32 || height < 8 {
        return None;
    }
    let mut value = 0u32;
    for i in 0..4 {
        value |= u32::from(pixel_byte_at(4 * width + i * 8 + 4)) << (8 * i);
    }
    Some(value)
}

/// Age in milliseconds of a stamp at `now`; `None` for what cannot be a real age.
pub fn age_ms(stamp: u32, now: u32) -> Option<f64> {
    let ms = f64::from(now.wrapping_sub(stamp) as i32) / 10.0;
    (-5.0..60_000.0).contains(&ms).then_some(ms)
}

struct Idle;
#[async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "cef-support".into()
    }
}
struct Unisolated;
impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

pub struct Env {
    pub dir: test_socket_dir::SplitDir,
    pub root: PathBuf,
    pub boot: BootstrappedHost,
    pub identity: core_instance::ConfigIdentity,
    pub socket: PathBuf,
    pub artifacts: Vec<(ArtifactRef, ArtifactRecord)>,
    pub pages: RuntimePages,
    pub project: ProjectId,
    pub thread: ThreadId,
    _instance: evorch_core::instance::Instance,
    serving: tokio::task::JoinHandle<()>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

/// The renderer helper the core starts: `EVORCH_RENDERER_EXE` (the cef-e2e job sets it).
pub fn use_real_helper() {
    let exe = std::env::var_os("EVORCH_RENDERER_EXE")
        .map(PathBuf::from)
        .expect("EVORCH_RENDERER_EXE names the built evorch-renderer");
    assert!(exe.is_absolute() && exe.is_file());
    assert!(exe.with_file_name("evorch-cef-helper").is_file());
    // SAFETY: called before any thread is started by the test.
    unsafe { std::env::set_var("EVORCH_RENDERER_EXEC", exe) };
}

/// A core whose thread `t1` holds one artifact per entry of `pages` (title, bytes, media
/// type), and whose run `r1` opened the first one for itself (a tab no client owns).
pub async fn start(pages: &[(&str, Vec<u8>, &str)]) -> Env {
    start_with(pages, false, &[]).await
}

/// [`start`], and with `presented` the conversation also holds the presentation of every artifact
/// (the card a conversation shows, with its Open button). `assets` are files of the workspace
/// next to the pages, which a page names by path and the capture inlines.
pub async fn start_with(
    pages: &[(&str, Vec<u8>, &str)],
    presented: bool,
    assets: &[(&str, Vec<u8>)],
) -> Env {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    let (config, repo) = (root.join("config"), root.join("repo"));
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let repo = repo.canonicalize().unwrap();
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new(PROJECT), "repo", &repo)
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        StateThread::new(THREAD),
        StateProject::new(PROJECT),
        "conversation",
    ));
    document.sidebar.refresh_derived();
    {
        let store = SidebarStore::new(config.join("sidebar.json"));
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let boot = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: config.clone(),
            project_root: repo.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let writer = boot.composition.storage_writer.clone();
    writer
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: THREAD.into(),
            project_id: Some(PROJECT.into()),
            project_root: Some(repo.to_string_lossy().into_owned()),
            title: Some("conversation".into()),
            root_run_id: Some(RUN.into()),
            ..Default::default()
        }])
        .unwrap();
    let store = store_with_refs(config.join("artifacts"), writer).unwrap();
    for (name, bytes) in assets {
        std::fs::write(repo.join(name), bytes).unwrap();
    }
    let mut artifacts = Vec::new();
    for (index, (title, bytes, _)) in pages.iter().enumerate() {
        let file = repo.join(format!("{index}-{title}"));
        std::fs::write(&file, bytes).unwrap();
        let record = store
            .capture(
                &repo,
                None,
                &file,
                CaptureRequest {
                    title,
                    caption: None,
                    run_id: RUN.into(),
                    root_run_id: RUN.into(),
                    thread_id: Some(THREAD.into()),
                },
            )
            .unwrap();
        artifacts.push((
            ArtifactRef {
                project: ProjectId::new(PROJECT).unwrap(),
                thread: ThreadId::new(THREAD).unwrap(),
                artifact_id: record.artifact_id.clone(),
                digest: record.sha256.clone(),
            },
            record,
        ));
    }
    if presented {
        let shown = artifacts
            .iter()
            .zip(pages)
            .map(
                |((reference, record), (title, _, media))| event_bus::PresentedArtifact {
                    artifact_id: reference.artifact_id.clone(),
                    title: (*title).into(),
                    caption: None,
                    media_type: (*media).into(),
                    path: store.blob_path(record).to_string_lossy().into_owned(),
                    byte_len: record.byte_len,
                    sha256: record.sha256.clone(),
                },
            )
            .collect();
        boot.composition
            .storage_writer
            .append_event(
                None,
                &event_bus::Event::new(event_bus::ToolEvent::ArtifactsPresented {
                    run_id: RUN.into(),
                    presentation: event_bus::ArtifactPresentation {
                        presentation_id: "presentation-1".into(),
                        title: None,
                        caption: None,
                        artifacts: shown,
                    },
                }),
            )
            .unwrap();
    }
    let pages_of_runs = RuntimePages::new(boot.host.lock().unwrap().renderer_owner());

    let identity = core_instance::ConfigIdentity::new(&root.join("identity")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        boot.host.clone(),
        instance.identity.clone(),
    ));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(async move {
        let _stop = stop;
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(evorch_core::unix::connection(
                stream,
                backend.clone(),
                stopped.clone(),
            ));
        }
    });
    let socket = instance.socket.clone();
    Env {
        dir,
        root,
        boot,
        identity,
        socket,
        artifacts,
        pages: pages_of_runs,
        project: ProjectId::new(PROJECT).unwrap(),
        thread: ThreadId::new(THREAD).unwrap(),
        _instance: instance,
        serving,
    }
}

impl Env {
    /// The run `r1` opens artifact `index` for itself: a tab no client owns.
    pub async fn run_opens(&self, index: usize, html: &[u8]) {
        self.pages
            .open_artifact(RUN, html.to_vec(), &self.artifacts[index].1)
            .await
            .unwrap();
    }
    pub fn run_tabs(&self) -> usize {
        self.boot
            .host
            .lock()
            .unwrap()
            .renderer_run_tabs()
            .unwrap()
            .len()
    }
}

/// One desktop window: the whole core-client page in a kittest harness, connected through
/// the production actor.
pub struct Window {
    pub harness: Harness<'static>,
    pub shared: Arc<Mutex<Shared>>,
    pub actions: tokio::sync::mpsc::Sender<Action>,
    pub actor: tokio::task::JoinHandle<()>,
}

/// What a conversation's card holds of its page (see [`Window::card_outcome`]).
pub enum CardOutcome {
    /// Not taken yet, or being made.
    Waiting,
    Picture,
    /// Given up, for this reason.
    Gone(String),
}

/// Where a window connects: a core's identity and socket, and the conversation it shows.
#[derive(Clone)]
pub struct Connect {
    pub identity: core_instance::ConfigIdentity,
    pub socket: PathBuf,
    pub project: ProjectId,
    pub thread: ThreadId,
}

/// What runs the pages of a window's Browser pane.
pub enum Preview {
    /// The sealed guard bundle and `evorch-renderer` this job prepared are named by the test
    /// composition (the window's owner is the production one, started with that bundle).
    Injected(PathBuf),
    /// The window as the product configures it: the helper is bound with
    /// `bind_installed("gui")` from the bundle beside this executable and started on the first
    /// Open. The process must be a caller of that bundle (see `bound_copy`).
    Product(PathBuf),
    /// Nothing is configured: every page falls back to its source.
    None,
}

impl Env {
    pub fn connect(&self) -> Connect {
        self.connect_via(&self.socket)
    }
    /// The same core, through another socket (a tap that records the wire).
    pub fn connect_via(&self, socket: &Path) -> Connect {
        Connect {
            identity: self.identity.clone(),
            socket: socket.to_path_buf(),
            project: self.project.clone(),
            thread: self.thread.clone(),
        }
    }
    /// The configuration directory of the core's identity (a GUI process names it to connect).
    pub fn identity_dir(&self) -> PathBuf {
        self.root.join("identity")
    }
}

pub fn open_window(
    env: &Env,
    size: egui::Vec2,
    renderer: Option<impl egui_kittest::TestRenderer + 'static>,
) -> Window {
    let config = env.root.join("gui-config");
    open_window_with(env.connect(), size, renderer, Preview::Injected(config))
}

pub fn open_window_with(
    connect: Connect,
    size: egui::Vec2,
    renderer: Option<impl egui_kittest::TestRenderer + 'static>,
    preview: Preview,
) -> Window {
    let launcher = core_launcher::Launcher::with_socket(
        connect.identity,
        core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        gui::core_client::client_config(),
        connect.socket,
    )
    .unwrap();
    let (actions, rx) = tokio::sync::mpsc::channel(64);
    let shared = Arc::new(Mutex::new(Shared::default()));
    configure_local_preview(&shared, preview);
    let actor = tokio::spawn(serve(
        launcher,
        rx,
        shared.clone(),
        egui::Context::default(),
    ));
    let mut screen = CoreClientScreen::new(
        shared.clone(),
        actions.clone(),
        Some(connect.project),
        Some(connect.thread),
    )
    .without_first_run_onboarding();
    let mut builder = Harness::builder()
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .with_size(size);
    if let Some(renderer) = renderer {
        builder = builder.renderer(renderer);
    }
    let harness = builder.build_ui(move |ui| screen.ui(ui));
    Window {
        harness,
        shared,
        actions,
        actor,
    }
}

fn configure_local_preview(shared: &Arc<Mutex<Shared>>, preview: Preview) {
    let mut state = shared.lock().unwrap();
    let changed = state.changed.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || changed.notify_one());
    let browser = state.features.browser_mut().expect("the browser feature");
    match preview {
        Preview::Injected(config) => {
            let bundle = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE").expect(
                "EVORCH_PROCESS_GUARD_BUNDLE names the sealed guard bundle (scripts/guard-cargo.sh)",
            );
            let renderer = std::env::var_os("EVORCH_RENDERER_EXE")
                .expect("EVORCH_RENDERER_EXE names the built evorch-renderer");
            std::fs::create_dir_all(&config).unwrap();
            browser.configure_preview_with_bundle(config, wake, bundle.into(), renderer.into());
        }
        Preview::Product(config) => {
            std::fs::create_dir_all(&config).unwrap();
            browser.configure_preview(config, wake);
        }
        Preview::None => {}
    }
}

/// A copy of this test executable, bound as the GUI caller of a guard bundle beside it, as the
/// installed `evorch-gui` is bound to the bundle of its distribution. A process started from
/// the copy reaches `bind_installed("gui")` the way the product does. With `bound` false the
/// copy has no bundle beside it at all.
pub fn gui_copy(dir: &Path, name: &str, bound: bool) -> PathBuf {
    let directory = dir.join(name);
    std::fs::create_dir_all(&directory).unwrap();
    let copy = directory.join("gui");
    std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
    if bound {
        test_support::guard_bundle::bind_copy(&copy, "gui").unwrap();
    }
    copy
}

/// A proxy in front of the core's socket that records what a window sends: every request frame
/// of every connection the window makes, as it is on the wire. A frame is recorded when it is
/// received, whether or not the core is reached or accepts it, so a request the core refuses
/// is seen all the same.
pub struct WireTap {
    pub socket: PathBuf,
    pub wire: Arc<Mutex<Wire>>,
    task: tokio::task::JoinHandle<()>,
    relays: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    barrier: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
pub struct Wire {
    /// Connections that were made to the tap.
    pub connections: usize,
    /// Of those, connections that do not speak the control protocol (a data plane).
    pub other_connections: usize,
    /// The request frames (after the handshake), in the order they were received.
    pub requests: Vec<serde_json::Value>,
}

/// Every request type with which a client asks the core for a renderer, a session, a tab, a
/// frame, a capture or a data binding, or for the preview of an artifact (the core's desktop
/// preview). The product's window asks for none of them: its previews run in its own helper.
/// The names are the wire names (snake case) of `BrowserCommand`, `BrowserQuery`
/// (the renderer ones) and `ArtifactsCommand`.
pub const CORE_RENDERER_REQUESTS: &[&str] = &[
    "open_preview",
    "bind_artifact_content",
    "create_renderer_session",
    "resume_renderer_session",
    "close_renderer_session",
    "resize_renderer_tab",
    "set_renderer_streaming",
    "set_renderer_frame_rate",
    "renderer_cdp",
    "settle_renderer_tab",
    "take_renderer_notices",
    "capture_renderer_tab",
    "close_renderer_tab",
    "grant_renderer_observer",
    "subscribe_renderer_frames",
    "unsubscribe_renderer_frames",
    "acknowledge_renderer_operation",
    "bind_renderer_data",
    "get_renderer_status",
    "list_renderer_tabs",
    "get_renderer_tab",
    "get_renderer_operation",
];

/// The request types in `value` (a request, or a command or query on its own) that ask the
/// core's renderer for something: the listed names, and any other whose name speaks of the
/// renderer.
pub fn core_renderer_requests_in(value: &serde_json::Value) -> Vec<String> {
    fn walk(value: &serde_json::Value, found: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(name) = map.get("type").and_then(|v| v.as_str())
                    && (CORE_RENDERER_REQUESTS.contains(&name) || name.contains("renderer"))
                {
                    found.push(name.to_owned());
                }
                map.values().for_each(|v| walk(v, found));
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, &mut found);
    found
}

impl Wire {
    /// The requests received that ask the core's renderer for something, by name.
    pub fn renderer_calls(&self) -> Vec<String> {
        self.requests
            .iter()
            .flat_map(core_renderer_requests_in)
            .collect()
    }

    /// The text of every request, to look for what must not be in it.
    pub fn texts(&self) -> Vec<String> {
        self.requests.iter().map(|r| r.to_string()).collect()
    }
    /// How many requests carry `needle` (case-insensitive).
    pub fn count(&self, needle: &str) -> usize {
        let needle = needle.to_lowercase();
        self.texts()
            .iter()
            .filter(|t| t.to_lowercase().contains(&needle))
            .count()
    }
}

impl WireTap {
    /// Waits until every connection made to the tap so far has been read to its end, so that the
    /// record is complete. Every client of those connections must have gone (a window process
    /// that has exited). A connection is accepted in the order it was made: a connection made
    /// now is accepted after all the earlier ones, and its relay reports it, so by then every
    /// earlier relay is registered and only has to end.
    pub async fn settled(&self) {
        use tokio::io::AsyncWriteExt as _;
        let mut stream = tokio::net::UnixStream::connect(&self.socket).await.unwrap();
        let frame = workbench_protocol::framing::encode_frame(
            &serde_json::json!({ "barrier": true }),
            1024,
        )
        .unwrap();
        stream.write_all(&frame).await.unwrap();
        self.barrier.notified().await;
        loop {
            let relay = self.relays.lock().unwrap().pop();
            match relay {
                Some(relay) => relay.await.unwrap(),
                None => break,
            }
        }
    }
}

impl Drop for WireTap {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket);
    }
}

pub fn tap(env: &Env, name: &str) -> WireTap {
    use std::os::unix::fs::PermissionsExt as _;
    let socket = env
        .socket
        .parent()
        .unwrap()
        .join(format!("tap-{name}.sock"));
    let _ = std::fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let wire = Arc::new(Mutex::new(Wire::default()));
    let relays: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::default();
    let barrier = Arc::new(tokio::sync::Notify::new());
    let upstream = env.socket.clone();
    let task = tokio::spawn({
        let (wire, relays, barrier) = (wire.clone(), relays.clone(), barrier.clone());
        async move {
            while let Ok((client, _)) = listener.accept().await {
                wire.lock().unwrap().connections += 1;
                let relay = tokio::spawn(relay(
                    client,
                    upstream.clone(),
                    wire.clone(),
                    barrier.clone(),
                ));
                relays.lock().unwrap().push(relay);
            }
        }
    });
    WireTap {
        socket,
        wire,
        task,
        relays,
        barrier,
    }
}

async fn relay(
    client: tokio::net::UnixStream,
    upstream: PathBuf,
    wire: Arc<Mutex<Wire>>,
    barrier: Arc<tokio::sync::Notify>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use workbench_protocol::framing::FrameDecoder;
    let (mut from_client, to_client) = client.into_split();
    // What the core says goes back as it comes. A core that cannot be reached does not stop the
    // record: what the client sends is still read and recorded.
    let (mut to_server, down) = match tokio::net::UnixStream::connect(upstream).await {
        Ok(server) => {
            let (mut from_server, to_server) = server.into_split();
            let mut to_client = to_client;
            let down = tokio::spawn(async move {
                let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
                let _ = to_client.shutdown().await;
            });
            (Some(to_server), Some(down))
        }
        Err(_) => (None, None),
    };
    let mut decoder = Some(FrameDecoder::new(u32::MAX));
    let mut first = true;
    let mut chunk = [0u8; 16 * 1024];
    while let Ok(read) = from_client.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        // Recorded on receipt, before it is passed on, and whether or not it is.
        if let Some(frames) = decoder.as_mut() {
            frames.push(&chunk[..read]);
            loop {
                match frames.next_payload() {
                    Ok(Some(payload)) => {
                        let value = serde_json::from_slice::<serde_json::Value>(&payload);
                        let mut wire = wire.lock().unwrap();
                        match value {
                            // A connection of the test itself, to tell that the tap has taken
                            // every earlier connection.
                            Ok(value) if value.get("barrier").is_some() => {
                                wire.connections -= 1;
                                barrier.notify_one();
                                return;
                            }
                            Ok(value) if value.get("kind").is_some() => wire.requests.push(value),
                            // The handshake is the connection's first frame.
                            Ok(_) if first => {}
                            _ => {
                                wire.other_connections += 1;
                                decoder = None;
                                break;
                            }
                        }
                        first = false;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        wire.lock().unwrap().other_connections += 1;
                        decoder = None;
                        break;
                    }
                }
            }
        }
        if let Some(server) = to_server.as_mut()
            && server.write_all(&chunk[..read]).await.is_err()
        {
            to_server = None;
        }
    }
    if let Some(mut server) = to_server {
        let _ = server.shutdown().await;
    }
    if let Some(down) = down {
        let _ = down.await;
    }
}

impl Window {
    /// How many frames of the Browser pane's local renderer were shown so far.
    pub fn frames_shown(&self) -> u64 {
        self.shared
            .lock()
            .unwrap()
            .features
            .browser_mut()
            .map_or(0, |browser| browser.frames_shown())
    }

    /// How many answers to Capture, Notices and Inspect the Browser pane received so far.
    pub fn results_taken(&self) -> u64 {
        self.shared
            .lock()
            .unwrap()
            .features
            .browser_mut()
            .map_or(0, |browser| browser.results_taken())
    }

    /// How many page pictures the conversation's cards hold (taken once, before any Open).
    pub fn card_pictures(&self) -> usize {
        self.shared.lock().unwrap().cache.card_snapshots.pictures()
    }

    /// What the card of `artifact` holds now: the picture, a verdict that none will come, or
    /// neither yet. The board keeps a failure for the conversation (the card is not asked for
    /// again), so `Gone` is final.
    pub fn card_outcome(&self, artifact: &ArtifactRef) -> CardOutcome {
        use gui::core_client::card_snapshots::CardView;
        let board = self.shared.lock().unwrap().cache.card_snapshots.handle();
        match board.view(&self.harness.ctx, artifact) {
            CardView::NotTaken | CardView::Making => CardOutcome::Waiting,
            CardView::Picture(_) => CardOutcome::Picture,
            CardView::Failed => CardOutcome::Gone(
                "Failed: the card's picture could not be made (the window's log says why)"
                    .to_owned(),
            ),
            CardView::Unavailable => CardOutcome::Gone(
                "Unavailable: no picture can be made here (no renderer, or the renderer was lost)"
                    .to_owned(),
            ),
        }
    }

    /// Waits for the card of `artifact` to get its picture, as every change of the shared
    /// client is seen, and ends with the reason when the card has instead been given up (it is
    /// never asked for again, so no later change brings a picture).
    pub async fn card_picture(&mut self, artifact: &ArtifactRef) -> Result<(), String> {
        let mut outcome = CardOutcome::Waiting;
        self.until(|window| {
            outcome = window.card_outcome(artifact);
            !matches!(outcome, CardOutcome::Waiting)
        })
        .await;
        match outcome {
            CardOutcome::Picture => Ok(()),
            CardOutcome::Gone(reason) => Err(reason),
            CardOutcome::Waiting => unreachable!("the wait ends on a verdict"),
        }
    }

    /// How many previews of the Browser pane have a picture on screen.
    pub fn pictures_shown(&self) -> usize {
        self.shared
            .lock()
            .unwrap()
            .features
            .browser_mut()
            .map_or(0, |browser| browser.pictures_shown())
    }

    /// Waits for an explicit change of the shared client, then draws once more.
    pub async fn until(&mut self, mut done: impl FnMut(&mut Window) -> bool) {
        let changed = self.shared.lock().unwrap().changed.clone();
        loop {
            let notification = changed.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            self.harness.run_steps(8);
            if done(self) {
                return;
            }
            notification.await;
        }
    }

    /// `Harness::run_steps` only retains the last frame's output. Record copy
    /// commands across all frames so even a transient write fails the test.
    pub fn record_clipboard(&self) -> Arc<Mutex<Vec<String>>> {
        let copies = Arc::new(Mutex::new(Vec::new()));
        let captured = copies.clone();
        self.harness.ctx.on_end_pass(
            "record clipboard",
            Arc::new(move |ui| {
                ui.ctx().output(|output| {
                    let mut captured = captured.lock().unwrap();
                    for command in &output.commands {
                        if let egui::OutputCommand::CopyText(text) = command {
                            captured.push(text.clone());
                        }
                    }
                });
            }),
        );
        copies
    }
}

/// The file of the workspace the interactive page names as an image and as a CSS background.
pub const ASSET: &str = "pixel.png";

pub fn asset_png() -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 30, 30, 255]))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

/// Bytes of padding before the page's control and scripts: more than the 256 KiB the source view
/// shows, so a page that works proves the whole text reached the renderer.
pub const PADDING_BYTES: usize = 300 * 1024;

/// A line of the page's source that only it has (the fallback shows the source: it is looked for).
pub const SOURCE_MARK: &str = "evorch-fixture-source-mark-7f3a91";

/// A self-contained page that reports what it has seen as the text of its heading (which the
/// accessibility outline shows). Its image and CSS background loaded (inlined by the capture).
/// The isolation probes of the offline renderer (the ones of browser-cef's `leak.html`, which
/// the GUI-owned renderer's own test runs too) each say `blocked` and not `LEAK`: fetch and XHR to
/// a loopback listener, to the internet and to a file, a WebSocket, an image from the internet
/// and from a file, a popup, the clipboard, WebRTC, and the page's origin; it also tries a
/// beacon, a prefetch, a DNS prefetch, a stylesheet, an iframe, a form post and a navigation to
/// the loopback listener (which counts what reaches it). And the size, click, key and text it was
/// given. Its control sits after [`PADDING_BYTES`] of comments, over the top left of the page.
pub fn interactive_page(loopback_port: u16) -> String {
    let padding = "<!-- padding padding padding padding padding padding padding padding -->\n"
        .repeat(PADDING_BYTES / 72 + 1);
    format!(
        r##"<!doctype html><html><head><meta charset="utf-8"><title>fixture</title>
<!-- {SOURCE_MARK} -->
<link rel="prefetch" href="http://127.0.0.1:{loopback_port}/prefetch">
<link rel="dns-prefetch" href="//leak-dns.example.com">
<link rel="stylesheet" href="http://127.0.0.1:{loopback_port}/style.css">
<style>
html, body {{ margin: 0; background: #fff }}
#bg {{ position: fixed; left: 700px; top: 0; width: 40px; height: 40px; background: url({ASSET}) }}
#go {{ position: fixed; left: 0; top: 0; width: 600px; height: 500px; font-size: 24px }}
</style></head>
<body><h1 id="s">booting</h1><img id="im" src="{ASSET}" width="8" height="8"><div id="bg"></div>
<iframe src="http://127.0.0.1:{loopback_port}/iframe" width="1" height="1"></iframe>
<form id="form" action="http://127.0.0.1:{loopback_port}/form" method="post"><input name="x" value="1"></form>
<input id="t">
{padding}<button id="go">go</button>
<script>
const port = {loopback_port};
const report = {{}};
const heading = document.getElementById('s');
const show = () => {{
  heading.textContent = Object.entries(report).map(([k, v]) => k + '=' + v).join(' ');
}};
report.w = innerWidth;
report.origin = location.origin;
report.rtc = typeof RTCPeerConnection === 'undefined' ? 'removed' : 'present';
document.getElementById('im').decode().then(() => {{ report.img = 'ok'; show(); }}, () => {{ report.img = 'bad'; show(); }});
const background = /url\("?([^")]+)"?\)/.exec(getComputedStyle(document.getElementById('bg')).backgroundImage);
const probe = new Image();
probe.onload = () => {{ report.css = 'ok'; show(); }};
probe.onerror = () => {{ report.css = 'bad'; show(); }};
probe.src = background ? background[1] : '';
// A request that is refused rejects, and a page that is loaded says LEAK.
const refused = (name, run) => Promise.resolve().then(run).then(
  () => {{ report[name] = 'LEAK'; show(); }},
  () => {{ report[name] = 'blocked'; show(); }},
);
const image = (name, src) => new Promise(resolve => {{
  const element = new Image();
  element.onload = () => {{ report[name] = 'LEAK'; show(); resolve(); }};
  element.onerror = () => {{ report[name] = 'blocked'; show(); resolve(); }};
  element.src = src;
}});
const probes = [
  refused('fetchlo', () => fetch(`http://127.0.0.1:${{port}}/fetch`)),
  refused('fetchnet', () => fetch('https://example.com/')),
  refused('fetchfile', () => fetch('file:///etc/hostname')),
  refused('xhr', () => new Promise((resolve, reject) => {{
    const xhr = new XMLHttpRequest();
    xhr.open('GET', `http://127.0.0.1:${{port}}/xhr`);
    xhr.onload = resolve;
    xhr.onerror = reject;
    xhr.send();
  }})),
  refused('ws', () => new Promise((resolve, reject) => {{
    const socket = new WebSocket(`ws://127.0.0.1:${{port}}/ws`);
    socket.onopen = resolve;
    socket.onerror = reject;
    socket.onclose = reject;
  }})),
  refused('popup', () => {{
    if (!window.open(`http://127.0.0.1:${{port}}/popup`)) throw new Error('blocked');
  }}),
  refused('clip', () => navigator.clipboard.readText()),
  image('netimg', 'https://example.com/favicon.ico'),
  image('fileimg', 'file:///etc/hostname'),
];
navigator.sendBeacon(`http://127.0.0.1:${{port}}/beacon`, 'x');
Promise.all(probes).then(() => {{
  // Both would leave the page if they were not refused; the page's later reports show it did not.
  document.getElementById('form').submit();
  report.nav = 'tried';
  show();
  location.href = `http://127.0.0.1:${{port}}/navigate`;
}});
addEventListener('resize', () => {{ report.w = innerWidth; show(); }});
document.getElementById('go').addEventListener('click', () => {{
  report.click = 'yes';
  document.getElementById('t').focus();
  document.getElementById('t').select();
  navigator.clipboard.writeText("script-only").then(
    () => {{ report.clipwrite = 'ok'; show(); }},
    () => {{ report.clipwrite = 'blocked'; show(); }},
  );
  show();
}});
addEventListener('keydown', (event) => {{ report.key = event.key; show(); }});
document.getElementById('t').addEventListener('input', (event) => {{ report.typed = event.target.value; show(); }});
show();
</script></body></html>"##
    )
}
