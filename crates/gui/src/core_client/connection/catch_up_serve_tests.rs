//! The connection actor itself (`serve`), run against a fake core over the local transport: what
//! it publishes when the reader already holds several events, and what it sends while a
//! replacement of the cut on screen is read. Every wait is for a message the core received or
//! the actor published; the core holds the answers the tests need held.
use super::catch_up_tests::Probe;
use super::*;
use crate::core_client::clean_stop::actor_core as fake_core;
use core_launcher::{CoreBinary, Launcher};
use fake_core::FakeCore;
use workbench_client::ClientConfig;
use workbench_protocol::{
    envelope::RequestBody,
    handshake::{BuildInfo, Capability, LocalSurface},
    ids::OperationId,
    namespaces::{
        ConversationEvent, ConversationQuery, WorkspaceEvent,
        settings::{SaveDocument, SettingsCommand, SettingsRevision},
    },
};

const THREAD: &str = "snap-1-p0-i0";

struct World {
    identity: core_instance::ConfigIdentity,
    socket: std::path::PathBuf,
    binary: CoreBinary,
    #[cfg(windows)]
    endpoint: fake_core::Endpoint,
    #[cfg(windows)]
    _pin: std::fs::File,
    #[cfg(unix)]
    _sockets: tempfile::TempDir,
    // Drop directory and executable pins before removing the private tree.
    _config: tempfile::TempDir,
}

impl World {
    #[cfg(unix)]
    fn new() -> Self {
        let config = tempfile::tempdir().unwrap();
        let sockets = tempfile::Builder::new()
            .prefix("gs")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(
            sockets.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let dir = std::fs::canonicalize(sockets.path()).unwrap();
        let binary = dir.join("core");
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        Self {
            identity: core_instance::ConfigIdentity::new(config.path()).unwrap(),
            socket: dir.join("s"),
            _sockets: sockets,
            binary: CoreBinary::explicit(&binary).unwrap(),
            _config: config,
        }
    }

    #[cfg(windows)]
    fn new() -> Self {
        use std::os::windows::fs::OpenOptionsExt;
        let config = tempfile::tempdir().unwrap();
        let identity = core_instance::ConfigIdentity::new(&config.path().join("config")).unwrap();
        let socket = identity.default_socket().unwrap();
        // The fake is already listening when serve starts. The launcher
        // needs a validated path but must never start a real executable.
        let binary = identity.config_dir().join("unused-core.exe");
        drop(std::fs::File::create_new(&binary).unwrap());
        const FILE_SHARE_READ: u32 = 1;
        let pin = std::fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&binary)
            .unwrap();
        assert_eq!(pin.metadata().unwrap().len(), 0);
        Self {
            identity,
            endpoint: fake_core::Endpoint::new(socket.clone()),
            socket,
            binary: CoreBinary::explicit(&binary).unwrap(),
            _pin: pin,
            _config: config,
        }
    }

    fn core(&self) -> FakeCore {
        let mut capabilities = Capability::IMPLEMENTED.to_vec();
        if !capabilities.contains(&Capability::SafeRestart) {
            capabilities.push(Capability::SafeRestart);
        }
        #[cfg(unix)]
        let endpoint = self.socket.as_path();
        #[cfg(windows)]
        let endpoint = &self.endpoint;
        let core = FakeCore::start_as(endpoint, 7, capabilities, self.identity.identity());
        {
            let mut state = core.state();
            state.items_per_page = 1;
            state.answer_history = true;
        }
        core
    }

    fn launcher(&self) -> Launcher {
        let mut client = ClientConfig::new(
            workbench_protocol::ids::ClientId::new("gui-serve-test").unwrap(),
            BuildInfo {
                name: "evorch-gui".into(),
                version: "0".into(),
                revision: None,
            },
        );
        client.local_surface = Some(LocalSurface::Desktop);
        Launcher::with_socket(
            self.identity.clone(),
            self.binary.clone(),
            client,
            self.socket.clone(),
        )
        .unwrap()
    }
}

/// The actor, with what the features were told recorded by a probe.
struct Gui {
    shared: Arc<Mutex<Shared>>,
    actions: mpsc::Sender<Action>,
    told: Arc<Mutex<Vec<String>>>,
}

impl Gui {
    async fn run(launcher: Launcher, core: FakeCore, scenario: impl AsyncFnOnce(&Gui, &FakeCore)) {
        let told = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared
            .lock()
            .unwrap()
            .features
            .install(Box::new(Probe(told.clone())));
        let (actions, rx) = mpsc::channel(32);
        let mut actor = tokio::task::JoinSet::new();
        actor.spawn(serve(
            launcher,
            rx,
            shared.clone(),
            egui::Context::default(),
        ));
        let gui = Self {
            shared,
            actions,
            told,
        };
        // Only a watchdog. Each scenario still waits on protocol events.
        let result = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            scenario(&gui, &core).await;
            gui.send(Action::Shutdown).await;
            actor.join_next().await.unwrap().unwrap();
        })
        .await;
        if result.is_err() {
            actor.shutdown().await;
        }
        core.stop();
        assert!(
            result.is_ok(),
            "GUI actor timed out in status {}",
            gui.shared.lock().unwrap().status
        );
    }

    /// Returns once `ready` holds of what the actor published, or of what the features were told.
    async fn until(&self, ready: impl Fn(&Shared, &[String]) -> bool) {
        let changed = self.shared.lock().unwrap().changed.clone();
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready(&self.shared.lock().unwrap(), &self.told.lock().unwrap()) {
                return;
            }
            notified.await;
        }
    }

    async fn send(&self, action: Action) {
        self.actions.send(action).await.unwrap();
    }
}

fn thread_changed(title: &str) -> UiEvent {
    UiEvent::Workspace(WorkspaceEvent::ThreadChanged {
        thread: super::resync_tests::thread("changed", title),
    })
}

fn message_committed(index: u64) -> UiEvent {
    UiEvent::Conversation(ConversationEvent::MessageCommitted {
        message: serde_json::from_value(serde_json::json!({
            "thread": "t",
            "run": "r",
            "index": index.to_string(),
            "role": "assistant",
            "content": {"type": "inline", "payload": {"text": "committed"}},
        }))
        .unwrap(),
    })
}

fn history_reads(state: &fake_core::State) -> usize {
    state
        .seen
        .iter()
        .filter(|seen| {
            matches!(
                &seen.body,
                RequestBody::Query(Query::Conversation(
                    ConversationQuery::ReadCommittedHistory(_)
                ))
            )
        })
        .count()
}

fn commands(state: &fake_core::State) -> Vec<&Command> {
    state
        .seen
        .iter()
        .filter_map(|seen| match &seen.body {
            RequestBody::Command(command) => Some(command),
            _ => None,
        })
        .collect()
}

fn stops(state: &fake_core::State, thread: &str) -> usize {
    commands(state)
        .into_iter()
        .filter(|command| *command == &super::resync_tests::stop_command(thread))
        .count()
}

fn history_of(thread: &str) -> Action {
    Action::History(ThreadId::new(thread).unwrap(), None, false)
}

// Given: the actor waiting for the answer of a read, the core having sent old, A, a committed
//        message and B behind that answer on the same connection (so that the reader holds all
//        of them when the actor looks up), and a stop made on the cut in the meantime
// When: the answer is released
// Then: the cut on screen goes from before old straight to B, never showing A or any state between
//       (judged at each publication the actor makes); the features were told each event once, in
//       order; the stop reaches the core exactly once; no replacement was marked and nothing was
//       subscribed again
//
// The reader accepts frames in the order they were sent, so the actor learns of the answer only
// after the reader has queued the events sent before it: the release is what settles that they
// were held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_reader_holds_while_the_actor_waits_is_published_once_by_the_actor() {
    let world = World::new();
    let core = world.core();
    Gui::run(world.launcher(), core, held_events).await;
}

async fn held_events(gui: &Gui, core: &FakeCore) {
    gui.until(|s, _| s.connected).await;
    let base = gui.shared.lock().unwrap().cache.cursor().unwrap();

    core.state().park_history = true;
    gui.send(history_of(THREAD)).await;
    core.wait_for(|s| !s.parked_history.is_empty()).await;
    gui.send(super::resync_tests::stop_chat(THREAD)).await;
    for event in [
        thread_changed("old"),
        thread_changed("A"),
        message_committed(1),
        thread_changed("B"),
    ] {
        core.push(event);
    }
    let published = gui.shared.lock().unwrap().published.len();
    core.state().park_history = false;
    core.release_history();

    gui.until(|_, told| told.iter().any(|told| told == "B"))
        .await;
    // The history read after the stop is the fence: the actor takes its actions in order.
    gui.send(history_of(THREAD)).await;
    core.wait_for(|s| history_reads(s) == 2).await;

    let last = gui.shared.lock().unwrap().cache.cursor().unwrap();
    assert_eq!(last.sequence.0, base.sequence.0 + 4, "four events applied");
    {
        let shared = gui.shared.lock().unwrap();
        let seen: Vec<_> = shared.published[published..]
            .iter()
            .flatten()
            .map(|cursor| cursor.sequence.0)
            .collect();
        assert!(
            seen.contains(&last.sequence.0)
                && seen
                    .iter()
                    .all(|sequence| *sequence == base.sequence.0 || *sequence == last.sequence.0),
            "a frame sees the cut before old or after B, never between: {seen:?}"
        );
        assert!(!shared.syncing());
    }
    assert_eq!(
        *gui.told.lock().unwrap(),
        ["old", "A", "B"],
        "each event once, in order"
    );
    assert_eq!(stops(&core.state(), THREAD), 1, "the stop is sent once");
    assert_eq!(core.state().subscribes.len(), 1, "nothing was read again");
}

// Given: a replacement of the cut on screen whose last page the core holds back
// When: a command, a feature command, a settings save, an upload and a clean stop are given to
//       the actor, then the page is answered and the new cut installed, and then a new stop is made
// Then: nothing of the old cut reached the core, the only command it received is the new stop
//       (its arrival closes the interval); the feature that asked was told it was not sent,
//       and the input of the upload and the stop is free again
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_that_changes_state_leaves_between_the_last_page_and_the_new_cut() {
    let world = World::new();
    let core = world.core();
    core.state().snapshot_continuations = 1;
    Gui::run(world.launcher(), core, stale_actions).await;
}

async fn stale_actions(gui: &Gui, core: &FakeCore) {
    gui.until(|s, _| s.connected && s.cache.threads.contains_key("snap-1-p1-i0"))
        .await;

    core.state().park_snapshot_pages = true;
    core.push(UiEvent::Projection(
        workbench_protocol::namespaces::ProjectionEvent::ResyncRequired {
            reason: workbench_protocol::events::ResyncReason::SlowSubscriber,
        },
    ));
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    gui.until(|s, _| s.syncing()).await;
    let projection = gui.shared.lock().unwrap().projection;

    let settings = Command::Settings(SettingsCommand::SaveDocument(SaveDocument {
        operation_id: OperationId::new("op-save").unwrap(),
        expected_revision: SettingsRevision::from_bytes(&[1; 32]),
        text: "x".into(),
    }));
    gui.send(super::resync_tests::stop_chat(THREAD)).await;
    gui.send(Action::Feature(FeatureAction {
        feature: FeatureId::Workspace,
        tag: 77,
        request: FeatureRequest::Command(super::resync_tests::stop_command(THREAD)),
    }))
    .await;
    gui.send(Action::Feature(FeatureAction {
        feature: FeatureId::Settings,
        tag: 78,
        request: FeatureRequest::Command(settings),
    }))
    .await;
    gui.send(Action::Upload {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(THREAD).unwrap(),
        file: crate::attachments::AttachmentFile {
            draft_id: "draft".into(),
            filename: "a.png".into(),
            media_type: "image/png".into(),
            bytes: vec![1, 2, 3],
        },
    })
    .await;
    gui.send(Action::CleanStop {
        projection,
        observation: None,
    })
    .await;

    core.state().park_snapshot_pages = false;
    core.release_snapshot_pages();
    gui.until(|s, _| s.connected && !s.syncing() && s.cache.threads.contains_key("snap-2-p1-i0"))
        .await;
    gui.send(super::resync_tests::stop_chat("new-cut")).await;
    core.wait_for(|s| stops(s, "new-cut") == 1).await;

    {
        let state = core.state();
        assert_eq!(
            commands(&state),
            [&super::resync_tests::stop_command("new-cut")],
            "nothing of the old cut was sent, before or after the new one was installed"
        );
    }
    gui.until(|_, told| told.iter().any(|told| told == "reply 77 refused"))
        .await;
    {
        let shared = gui.shared.lock().unwrap();
        assert!(
            shared
                .attachment_drafts
                .get(THREAD)
                .is_none_or(|drafts| drafts.iter().all(|draft| !draft.uploading)),
            "the upload that was refused is not left uploading"
        );
    }
}

fn targets_query(tag: u64) -> Action {
    use workbench_protocol::namespaces::lifecycle::{LifecycleQuery, restart::RestartQuery};
    Action::Feature(FeatureAction {
        feature: FeatureId::Workspace,
        tag,
        request: FeatureRequest::Query(Query::Lifecycle(LifecycleQuery::Restart(
            RestartQuery::Targets,
        ))),
    })
}

fn target_reads(state: &fake_core::State) -> usize {
    use workbench_protocol::namespaces::lifecycle::{LifecycleQuery, restart::RestartQuery};
    state
        .seen
        .iter()
        .filter(|seen| {
            matches!(
                &seen.body,
                RequestBody::Query(Query::Lifecycle(LifecycleQuery::Restart(
                    RestartQuery::Targets
                )))
            )
        })
        .count()
}

// Given: a replacement of the cut on screen whose last page the core holds back
// When: two feature reads (one of them the click of a person) reach the actor meanwhile, then the
//       page is answered and the new cut installed, and a third read is made on the new cut
// Then: the core receives none of them before the install, and each of the three exactly once
//       after it, the first two answered to their owner as reads and not as failures
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feature_reads_that_reach_the_actor_during_a_replacement_are_sent_once_after_the_install() {
    let world = World::new();
    let core = world.core();
    core.state().snapshot_continuations = 1;
    Gui::run(world.launcher(), core, pending_reads).await;
}

async fn pending_reads(gui: &Gui, core: &FakeCore) {
    gui.until(|s, _| s.connected && s.cache.threads.contains_key("snap-1-p1-i0"))
        .await;

    core.state().park_snapshot_pages = true;
    core.push(UiEvent::Projection(
        workbench_protocol::namespaces::ProjectionEvent::ResyncRequired {
            reason: workbench_protocol::events::ResyncReason::SlowSubscriber,
        },
    ));
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    gui.until(|s, _| s.syncing()).await;

    gui.send(targets_query(91)).await;
    gui.send(targets_query(92)).await;
    // The actor takes its actions in order: a refused stop is the fence that says both were taken.
    gui.shared.lock().unwrap().sending.insert(THREAD.into());
    gui.send(super::resync_tests::stop_chat(THREAD)).await;
    gui.until(|s, _| !s.sending.contains(THREAD)).await;
    assert_eq!(
        target_reads(&core.state()),
        0,
        "nothing is asked during the replacement"
    );
    assert!(
        gui.told
            .lock()
            .unwrap()
            .iter()
            .all(|told| !told.starts_with("reply 9")),
        "a held read is neither answered nor refused: {:?}",
        gui.told.lock().unwrap()
    );

    core.state().park_snapshot_pages = false;
    core.release_snapshot_pages();
    gui.until(|s, _| s.connected && !s.syncing() && s.cache.threads.contains_key("snap-2-p1-i0"))
        .await;
    gui.send(targets_query(93)).await;
    gui.until(|_, told| told.iter().any(|told| told == "reply 93 read"))
        .await;

    assert_eq!(target_reads(&core.state()), 3, "each read is sent once");
    let told = gui.told.lock().unwrap().clone();
    assert_eq!(
        told.iter()
            .filter(|told| told.starts_with("reply 9"))
            .collect::<Vec<_>>(),
        ["reply 91 read", "reply 92 read", "reply 93 read"],
        "answered as reads, in the order they were made"
    );
}

fn history_invalidated(thread: &str) -> UiEvent {
    UiEvent::Conversation(ConversationEvent::HistoryInvalidated {
        thread: ThreadId::new(thread).unwrap(),
    })
}

fn committed_in(thread: &str, index: u64, text: &str) -> UiEvent {
    UiEvent::Conversation(ConversationEvent::MessageCommitted {
        message: serde_json::from_value(serde_json::json!({
            "thread": thread,
            "run": "run-1",
            "index": index.to_string(),
            "role": "assistant",
            "content": {"type": "inline", "payload": {"text": text}},
        }))
        .unwrap(),
    })
}

fn reads_of(state: &fake_core::State, wanted: fn(&Query) -> bool) -> usize {
    state
        .seen
        .iter()
        .filter(|seen| matches!(&seen.body, RequestBody::Query(query) if wanted(query)))
        .count()
}

fn snapshot_reads(state: &fake_core::State) -> usize {
    reads_of(state, |query| {
        matches!(
            query,
            Query::Projection(
                workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(_)
            )
        )
    })
}

fn receipt_reads(state: &fake_core::State) -> usize {
    reads_of(state, |query| {
        matches!(
            query,
            Query::Conversation(ConversationQuery::GetInputReceipts(_))
        )
    })
}

fn rows_of(shared: &Shared, thread: &str) -> Vec<(u64, String)> {
    shared
        .cache
        .history
        .get(thread)
        .map_or_else(Vec::new, |rows| {
            rows.iter()
                .map(|row| {
                    let text = match &row.content {
                        workbench_protocol::views::MessageContent::Inline { text } => text.clone(),
                        other => panic!("unexpected content {other:?}"),
                    };
                    (row.index.get(), text)
                })
                .collect()
        })
}

// Given: a thread shown with rows of the numbering before a late delivery
// When: the core says that thread's history was renumbered, and another event follows
// Then: the rows and the cursor become what the core answers now, the old row is not put
//       back, the event after the notice is applied, and the session is the same one: one
//       subscription, no snapshot or input receipt read again, no replacement of the cut
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renumbered_history_is_read_again_without_resubscribing() {
    let world = World::new();
    let core = world.core();
    Gui::run(world.launcher(), core, renumbered_history).await;
}

async fn renumbered_history(gui: &Gui, core: &FakeCore) {
    gui.until(|s, _| s.connected).await;
    gui.send(history_of(THREAD)).await;
    gui.until(|s, _| !rows_of(s, THREAD).is_empty()).await;
    // The receipts follow the first page: the baseline is taken once they were asked for.
    core.wait_for(|s| receipt_reads(s) == 1).await;
    {
        let mut shared = gui.shared.lock().unwrap();
        let rows = shared.cache.history.get_mut(THREAD).unwrap();
        for row in rows.iter_mut() {
            row.content = workbench_protocol::views::MessageContent::Inline {
                text: "before the delivery".into(),
            };
        }
        let mut older = rows[0].clone();
        older.index = workbench_protocol::wire::Sequence(0);
        rows.insert(0, older);
        shared.cache.older.insert(
            THREAD.into(),
            Some(workbench_protocol::ids::PageCursor::new("old-cursor").unwrap()),
        );
    }
    let (snapshots, receipts, histories) = {
        let state = core.state();
        (
            snapshot_reads(&state),
            receipt_reads(&state),
            history_reads(&state),
        )
    };

    core.push(history_invalidated(THREAD));
    core.push(thread_changed("B"));
    gui.until(|_, told| told.iter().any(|told| told == "B"))
        .await;
    gui.until(|s, _| {
        rows_of(s, THREAD) == [(1, "The newest reply of cut 1".to_owned())]
            && s.cache.older[THREAD].is_none()
    })
    .await;

    {
        let state = core.state();
        assert_eq!(state.subscribes.len(), 1, "no new subscription");
        assert_eq!(snapshot_reads(&state), snapshots, "no snapshot read again");
        assert_eq!(receipt_reads(&state), receipts, "no receipts read again");
        assert_eq!(history_reads(&state), histories + 1, "only that history");
    }
    assert!(!gui.shared.lock().unwrap().syncing());
    assert_eq!(*gui.told.lock().unwrap(), ["B"]);
}

// Given: the actor waiting for the answer of a thread's first read, the core having sent a
//        renumbering notice and a later row behind that answer
// When: the answer (of the numbering before) is released
// Then: it is replaced by the read made for the notice, the row after the notice stays
//       once, and the cut was never replaced
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_after_the_notice_survives_the_read_it_asks_for() {
    let world = World::new();
    let core = world.core();
    Gui::run(world.launcher(), core, following_row).await;
}

async fn following_row(gui: &Gui, core: &FakeCore) {
    gui.until(|s, _| s.connected).await;

    core.state().park_history = true;
    gui.send(history_of(THREAD)).await;
    core.wait_for(|s| !s.parked_history.is_empty()).await;
    core.push(history_invalidated(THREAD));
    core.push(committed_in(THREAD, 2, "after the notice"));
    core.state().park_history = false;
    core.release_history();

    gui.until(|s, _| {
        rows_of(s, THREAD)
            == [
                (1, "The newest reply of cut 1".to_owned()),
                (2, "after the notice".to_owned()),
            ]
    })
    .await;
    // The history read after it is the fence: the actor takes its actions in order.
    gui.send(history_of(THREAD)).await;
    core.wait_for(|s| history_reads(s) == 3).await;
    assert_eq!(core.state().subscribes.len(), 1);
    assert!(!gui.shared.lock().unwrap().syncing());
}
