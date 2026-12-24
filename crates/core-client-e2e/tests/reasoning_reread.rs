//! A thread's confirmed reasoning when the desktop reads the history again, on the production
//! composition: the recorder stores the accepted reasoning and answer (and no streamed
//! fragment), and a desktop connecting with an empty cache reads the history through the
//! core's backward query and shows the reasoning card and the answer once each, in order.
//! The same holds when the database still holds the fragment rows an older build stored.
//! Every wait is on a change the connection reported or on a frame the screen asked for at
//! once.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use egui::Key;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use gui::core_client::{
    CoreClientScreen, Shared,
    connection::{Action, serve},
};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::Command;
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::ConversationCommand;
use workbench_protocol::views::MessageRole;

const THOUGHT: &str = "weighing the two options carefully";
const ANSWER: &str = "the final answer";

/// Streams its reasoning as fragments on the bus, as a provider does, then returns the
/// complete response: the reasoning block and the answer.
struct StreamingModel;

#[async_trait]
impl runtime::AgentModel for StreamingModel {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![
                    providers::ContentBlock::Reasoning {
                        text: THOUGHT.into(),
                        replay: None,
                    },
                    providers::ContentBlock::Text {
                        text: ANSWER.into(),
                    },
                ],
            },
            usage: Default::default(),
            finish_reason: providers::FinishReason::Stop,
        })
    }

    async fn complete_streaming(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
        bus: &event_bus::EventBus,
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        for fragment in THOUGHT.split_inclusive(' ') {
            bus.emit(event_bus::Event::new(
                event_bus::MessageEvent::ReasoningDelta {
                    run_id: Some(invocation.run_id.to_string()),
                    delta: fragment.into(),
                },
            ));
        }
        self.complete(invocation, role, messages, tools).await
    }

    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "streaming-model".into()
    }
}

/// The runs' sandbox is not what is under test, and bwrap is not available everywhere.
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

/// One drawn frame lasts as a running app's, so a delayed repaint is not read as one asked
/// for at once.
const FRAME: f32 = 1.0 / 60.0;

/// The core a desktop connects to; any number of desktops can connect, one after another.
struct Core {
    identity: core_instance::ConfigIdentity,
    socket: std::path::PathBuf,
    _dir: test_socket_dir::SplitDir,
    _instance: evorch_core::instance::Instance,
    _stop: tokio::sync::watch::Sender<bool>,
    boot: BootstrappedHost,
}

impl Core {
    async fn start() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let root_dir = dir.path().canonicalize().unwrap();
        std::fs::write(
            root_dir.join("sidebar.json"),
            serde_json::json!({"version":workspace_state::SIDEBAR_SCHEMA_VERSION,"projects":[],"threads":[]}).to_string(),
        )
        .unwrap();
        let boot = BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: root_dir.clone(),
                project_root: root_dir.clone(),
                ownership_root: dir.sockets().to_path_buf(),
            },
            TestSeams {
                model: Arc::new(StreamingModel),
                sandbox: Arc::new(Unisolated),
            },
        )
        .await
        .unwrap();
        let identity = core_instance::ConfigIdentity::new(&root_dir.join("gui-identity")).unwrap();
        let instance = evorch_core::instance::Instance::acquire(
            &core_instance::LaunchGuard::acquire(&identity).unwrap(),
            dir.sockets(),
        )
        .unwrap();
        let backend = Arc::new(evorch_core::backend::HostBackend::new(
            boot.host.clone(),
            instance.identity.clone(),
        ));
        let listener = instance.bind().unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let held = stop.clone();
        tokio::spawn(async move {
            let _keep = held;
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (backend, stopped) = (backend.clone(), stopped.clone());
                tokio::spawn(async move {
                    let _ = evorch_core::unix::connection(stream, backend, stopped).await;
                });
            }
        });
        Self {
            identity,
            socket: instance.socket.clone(),
            _dir: dir,
            _instance: instance,
            _stop: stop,
            boot,
        }
    }

    /// A new desktop on a new connection with an empty cache, showing `selected` when given.
    fn desktop(&self, selected: Option<(ProjectId, ThreadId)>) -> Desktop {
        let launcher = core_launcher::Launcher::with_socket(
            self.identity.clone(),
            core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
            gui::core_client::client_config(),
            self.socket.clone(),
        )
        .unwrap();
        let (actions, rx) = tokio::sync::mpsc::channel(64);
        let shared = Arc::new(Mutex::new(Shared::default()));
        tokio::spawn(serve(
            launcher,
            rx,
            shared.clone(),
            egui::Context::default(),
        ));
        Desktop::new(shared, actions, selected)
    }

    fn database(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.boot.composition.storage.db_path).unwrap()
    }
}

struct Desktop {
    harness: Harness<'static>,
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    inbox: tokio::sync::mpsc::Receiver<Action>,
    /// What the screen asked the core to do, in order, as it left the screen.
    commands: Vec<Command>,
}

impl Desktop {
    fn new(
        shared: Arc<Mutex<Shared>>,
        actions: tokio::sync::mpsc::Sender<Action>,
        selected: Option<(ProjectId, ThreadId)>,
    ) -> Self {
        let (outbox, inbox) = tokio::sync::mpsc::channel(64);
        let (project, thread) = selected.unzip();
        let mut screen = CoreClientScreen::new(shared.clone(), outbox, project, thread)
            .without_first_run_onboarding();
        let harness = Harness::builder()
            // egui_dock 0.23 draws its separators as unnamed splitters.
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .with_size(egui::vec2(1280.0, 800.0))
            .with_step_dt(FRAME)
            .build_ui(move |ui| screen.ui(ui));
        Self {
            harness,
            shared,
            actions,
            inbox,
            commands: Vec::new(),
        }
    }

    async fn flush(&mut self) {
        self.harness.run_steps(2);
        while let Ok(action) = self.inbox.try_recv() {
            if let Action::Command { command, .. } = &action {
                self.commands.push(command.clone());
            }
            self.actions.send(action).await.unwrap();
        }
    }

    fn wants_frame(&self) -> bool {
        self.harness
            .output()
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|viewport| viewport.repaint_delay.is_zero())
    }

    fn shows_part(&self, part: &str) -> bool {
        self.count_of(part) > 0
    }

    fn count_of(&self, part: &str) -> usize {
        self.harness.query_all_by_label_contains(part).count()
    }

    /// Draws again on each change the connection reports, and at once while the screen asks
    /// for another frame, until `done`.
    async fn until(&mut self, done: impl Fn(&Desktop) -> bool) {
        let changed = self.shared.lock().unwrap().changed.clone();
        loop {
            let notification = changed.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            self.flush().await;
            if done(self) {
                return;
            }
            if !self.wants_frame() {
                notification.await;
            }
        }
    }

    async fn type_message(&mut self, text: &str) {
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness.get_by_label("Message").type_text(text);
        self.flush().await;
        self.harness.key_press(Key::Enter);
        self.flush().await;
    }

    async fn open_new_chat(&mut self, text: &str) -> (ProjectId, ThreadId) {
        self.until(|d| d.shows_part("New thread in")).await;
        self.harness
            .query_all_by_label_contains("New thread in")
            .next()
            .unwrap()
            .click();
        self.until(|d| d.shows_part("What should we do in")).await;
        self.type_message(text).await;
        self.until(|d| {
            d.commands.iter().any(|command| {
                matches!(
                    command,
                    Command::Conversation(ConversationCommand::CreateExecution(_))
                )
            })
        })
        .await;
        self.commands
            .iter()
            .find_map(|command| match command {
                Command::Conversation(ConversationCommand::CreateExecution(chat)) => {
                    Some((chat.project.clone(), chat.thread.clone()))
                }
                _ => None,
            })
            .unwrap()
    }

    /// The thread's completed turns the core has reported.
    fn boundaries(&self, thread: &ThreadId) -> usize {
        let state = self.shared.lock().unwrap();
        state
            .cache
            .history
            .get(thread.as_str())
            .into_iter()
            .flatten()
            .filter(|row| row.role == MessageRole::TurnBoundary)
            .count()
    }

    /// The rows the thread's cache holds, without the turn boundaries, as role and text.
    fn rows(&self, thread: &ThreadId) -> Vec<(MessageRole, String)> {
        let state = self.shared.lock().unwrap();
        state
            .cache
            .history
            .get(thread.as_str())
            .into_iter()
            .flatten()
            .filter(|row| row.role != MessageRole::TurnBoundary)
            .map(|row| match &row.content {
                workbench_protocol::views::MessageContent::Inline { text } => {
                    (row.role, text.clone())
                }
                other => panic!("a short row is inline: {other:?}"),
            })
            .collect()
    }

    fn top(&self, part: &str) -> f32 {
        let mut nodes = self.harness.query_all_by_label_contains(part);
        let node = nodes
            .next()
            .unwrap_or_else(|| panic!("{part:?} is not on screen"));
        node.rect().min.y
    }
}

// Given: a turn whose reasoning streamed as fragments on the bus, completed and stored through
//        the production recorder; once with the database as it is, once also holding the
//        fragment rows an older build stored
// When: a desktop with an empty cache connects and reads the thread's history
// Then: the cache holds the question, the confirmed reasoning and the answer once each in that
//       order; the screen shows one reasoning card, closed until pressed, whose text is the
//       confirmed reasoning once, above the answer, which is shown once
#[tokio::test(flavor = "multi_thread")]
async fn a_reread_history_shows_the_confirmed_reasoning_and_the_answer_once() {
    for legacy_rows in [false, true] {
        let core = Core::start().await;
        let mut live = core.boot.runtime.event_bus().subscribe();
        let mut first = core.desktop(None);
        let (project, thread) = first.open_new_chat("a question").await;
        first.until(|d| d.boundaries(&thread) == 1).await;
        assert_eq!(
            first.rows(&thread),
            [
                (MessageRole::User, "a question".to_owned()),
                (MessageRole::Reasoning, THOUGHT.to_owned()),
                (MessageRole::Assistant, ANSWER.to_owned()),
            ],
            "the live desktop's own history"
        );
        let streamed = live
            .drain_pending_snapshot()
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    event_bus::EventKind::Message(event_bus::MessageEvent::ReasoningDelta { .. })
                )
            })
            .count();
        assert!(streamed > 1, "the model streamed {streamed} fragments");
        core.boot.composition.storage_writer.barrier().unwrap();
        let count = |subkind: &str| -> usize {
            core.database()
                .query_row(
                    "SELECT count(*) FROM events WHERE subkind=?1",
                    [subkind],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(count("ReasoningCompleted"), 1);
        assert_eq!(
            count("ReasoningDelta"),
            0,
            "the recorder stored a streamed fragment"
        );

        if legacy_rows {
            let run: String = core
                .database()
                .query_row(
                    "SELECT run_id FROM events WHERE subkind='ReasoningCompleted'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            for fragment in THOUGHT.split_inclusive(' ') {
                core.boot
                    .composition
                    .storage_writer
                    .append_event(
                        None,
                        &event_bus::Event::new(event_bus::MessageEvent::ReasoningDelta {
                            run_id: Some(run.clone()),
                            delta: fragment.into(),
                        }),
                    )
                    .unwrap();
            }
            core.boot.composition.storage_writer.barrier().unwrap();
            assert!(count("ReasoningDelta") > 1, "the older rows are in place");
        }
        let _ = first.actions.send(Action::Shutdown).await;

        let mut again = core.desktop(Some((project, thread.clone())));
        again
            .until(|d| d.shows_part(ANSWER) && d.shows_part("Reasoning"))
            .await;
        assert_eq!(
            again.rows(&thread),
            [
                (MessageRole::User, "a question".to_owned()),
                (MessageRole::Reasoning, THOUGHT.to_owned()),
                (MessageRole::Assistant, ANSWER.to_owned()),
            ],
            "legacy rows: {legacy_rows}"
        );
        assert_eq!(again.count_of("Reasoning"), 1, "one reasoning card");
        assert_eq!(again.count_of(ANSWER), 1, "the answer once");
        assert!(
            !again.shows_part(THOUGHT),
            "the card is closed until pressed"
        );

        again
            .harness
            .query_all_by_label_contains("Reasoning")
            .next()
            .unwrap()
            .click();
        again.until(|d| d.shows_part(THOUGHT)).await;
        assert_eq!(again.count_of(THOUGHT), 1, "the confirmed text once");
        assert_eq!(again.count_of(ANSWER), 1);
        assert!(
            again.top("Reasoning") < again.top(THOUGHT) && again.top(THOUGHT) < again.top(ANSWER),
            "the reasoning card and its text come before the answer"
        );
        let _ = again.actions.send(Action::Shutdown).await;
    }
}
