//! ADR 0045 E8 on the production composition, reduced to its one end-to-end path: a thread
//! of two completed turns is branched from the older one through the desktop, and the branch's
//! first message reaches the model with that turn only. What the screen shows of versions,
//! siblings and a new connection is checked below the end-to-end layer (see the test's
//! comment). Every wait is on a change the connection reported or on a frame the screen
//! asked for at once, and runs under a stage name so a hang fails by naming where it
//! stopped. Also exercises independent answers and reconnect for a batch of questions using
//! the same desktop/core harness.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use egui::Key;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use gui::core_client::{
    CoreClientScreen, Shared,
    connection::{Action, serve},
};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::Command;
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::{ConversationCommand, QuestionsCommand};
use workbench_protocol::views::MessageRole;

const BRANCH: &str = "Branch from here";

/// Hands every request to the test, then answers at once.
struct Recorder(tokio::sync::mpsc::UnboundedSender<Vec<providers::Message>>);

#[async_trait]
impl runtime::AgentModel for Recorder {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.0.send(messages.to_vec()).unwrap();
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text { text: "ok".into() }],
            },
            usage: Default::default(),
            finish_reason: providers::FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "recording-model".into()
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
    _boot: BootstrappedHost,
}

impl Core {
    async fn start(model: Arc<dyn runtime::AgentModel>) -> Self {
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
                model,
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
            _boot: boot,
        }
    }

    /// A new desktop on a new connection, showing `selected` when it is given.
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
        self.harness
            .query_all_by_label_contains(part)
            .next()
            .is_some()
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
            if self.wants_frame() {
                // A screen that keeps asking for frames must not keep the task from yielding, or a
                // stage that never completes could not be cut off.
                tokio::task::yield_now().await;
            } else {
                notification.await;
            }
        }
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

    async fn type_message(&mut self, text: &str) {
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness.get_by_label("Message").type_text(text);
        self.flush().await;
        self.harness.key_press(Key::Enter);
        self.flush().await;
    }

    /// Types into the composer of the thread on screen and presses its send button. A key
    /// press goes to whichever widget has focus when it arrives; the button does not depend
    /// on that.
    async fn send_message(&mut self, text: &str) {
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness.get_by_label("Message").type_text(text);
        self.flush().await;
        // "Send" starts a conversation, "Continue" goes on with an idle one and "Queue"
        // adds to one that is still running. Only a button is pressed: the row of an input
        // still waiting for its receipt reads "Queued follow-up", a label that contains
        // "Queue" too and comes before the button on the screen; pressing it sends nothing.
        //
        // A press goes to the widget the frame before drew under the pointer. While the
        // layout above the composer changes (that row appears or goes when the core reports
        // the input's receipt) the press can miss and nothing is sent. It is pressed again,
        // on the screen as it is by then, until the screen has sent; a press that sent leaves
        // the thread sending, which disables the button, so a repeat never sends twice.
        let sent = self.sends();
        while self.sends() == sent {
            let button = ["Send", "Continue", "Queue"]
                .into_iter()
                .find_map(|name| {
                    self.harness
                        .query_all(By::new().role(Role::Button).label_contains(name))
                        .next()
                })
                .expect("the send button");
            button.click();
            self.flush().await;
            tokio::task::yield_now().await;
        }
    }

    /// The thread's completed turns the core has reported, by their `context_len`.
    fn boundaries(&self, thread: &ThreadId) -> Vec<u64> {
        let state = self.shared.lock().unwrap();
        state
            .cache
            .history
            .get(thread.as_str())
            .into_iter()
            .flatten()
            .filter(|row| row.role == MessageRole::TurnBoundary)
            .filter_map(|row| row.context_len.map(|len| len.get()))
            .collect()
    }

    fn sends(&self) -> usize {
        self.commands
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    Command::Conversation(
                        ConversationCommand::SendChat(_) | ConversationCommand::CreateExecution(_)
                    )
                )
            })
            .count()
    }

    fn branches(&self) -> Vec<(ThreadId, u64)> {
        self.commands
            .iter()
            .filter_map(|command| match command {
                Command::Conversation(ConversationCommand::BranchThread {
                    thread,
                    fork_seed,
                    ..
                }) => Some((thread.clone(), fork_seed.context_len.get())),
                _ => None,
            })
            .collect()
    }

    /// The version control's position, `Version k/n`, once the screen has what it inherits: the
    /// control sits on the inherited footer, so it appears when that is read.
    fn position(&self) -> Option<String> {
        let found = std::cell::RefCell::new(None);
        let _ = self
            .harness
            .query_all_by(|node| {
                if let Some(label) = node.label()
                    && label.starts_with("Version ")
                    && label.contains('/')
                    && !label.contains(':')
                {
                    *found.borrow_mut() = Some(label.to_string());
                }
                false
            })
            .count();
        found.into_inner()
    }

    /// Clicks `label` and waits until the control shows another position.
    async fn press(&mut self, label: &str) {
        // A click lands where the last frame drew the button: draw a few more frames so a
        // layout that is still changing (rows just read) has settled. The thread of a branch
        // keeps animating, so "no frame is asked for" never holds.
        for _ in 0..3 {
            self.flush().await;
        }
        let before = self.position();
        self.harness
            .query_all_by_label(label)
            .next()
            .unwrap_or_else(|| panic!("no {label:?} on screen"))
            .click();
        self.until(|d| {
            d.position()
                .is_some_and(|now| Some(&now) != before.as_ref())
        })
        .await;
    }
}

fn user_text(messages: &[providers::Message]) -> Vec<&str> {
    messages
        .iter()
        .filter(|message| message.role == providers::Role::User)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            providers::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn mentions(messages: &[providers::Message], part: &str) -> bool {
    user_text(messages).iter().any(|text| text.contains(part))
}

/// The whole test's safety valve for a stage that never completes, not a success condition: a
/// stage that finishes does so on the event it waits for, whatever the load. It is one deadline
/// for the test (not one per stage) and below the runner's own 180 s cut-off, so a stall in a
/// later stage is still reported by name after slow earlier ones. The wait is not event-driven
/// because "this stage never completes" is not an event anything can emit.
const TEST_LIMIT: std::time::Duration = std::time::Duration::from_secs(150);

struct Stages {
    deadline: tokio::time::Instant,
}

impl Stages {
    fn begin() -> Self {
        Self {
            deadline: tokio::time::Instant::now() + TEST_LIMIT,
        }
    }

    /// Runs `wait` and fails naming `stage` when the test's deadline passes before it completes.
    async fn run<T>(&self, stage: &str, wait: impl std::future::Future<Output = T>) -> T {
        match tokio::time::timeout_at(self.deadline, wait).await {
            Ok(done) => done,
            Err(_) => panic!("stage {stage:?} did not complete within {TEST_LIMIT:?} of the test"),
        }
    }
}

// Given: a thread of two completed turns, a desktop on the production core
// When: the first turn's footer branches it, and the branch is sent a message
// Then: the unsent branch sends nothing to the model, and the branch's first message reaches
//       the model with the first turn only
//
// Selecting siblings and versions, a second sibling, the branch's own turn and a new
// connection are not repeated here; they are checked below this layer:
// - gui `shell_tests::branching`: `walking_the_versions_with_the_arrows_shows_each_one_alone_and_sends_nothing`,
//   `branching_a_turn_again_reserves_a_new_sibling_destination`,
//   `a_message_sent_in_a_branch_shows_at_once_below_what_it_inherited`,
//   `a_sent_branch_opened_by_a_new_connection_shows_its_inheritance_and_sends_nothing`
// - evorch-core `core_workspace_cache::branch`: `completed_turn_branch_preserves_both_production_wire_prefixes`
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_from_an_old_turn_reaches_the_model_with_that_turn_only() {
    let (requests, mut model) = tokio::sync::mpsc::unbounded_channel();
    let core = Core::start(Arc::new(Recorder(requests))).await;
    let mut desktop = core.desktop(None);
    let stages = Stages::begin();

    // The parent: two turns, each completed (its boundary reported) before the next.
    let (_project, parent) = stages
        .run(
            "open a new thread and send the first message",
            desktop.open_new_chat("first message"),
        )
        .await;
    let request = stages
        .run("the model receives the first message", model.recv())
        .await
        .unwrap();
    assert!(mentions(&request, "first message"));
    stages
        .run(
            "the first turn's boundary is reported",
            desktop.until(|d| d.boundaries(&parent).len() == 1),
        )
        .await;
    stages
        .run(
            "send the second message",
            desktop.send_message("second message"),
        )
        .await;
    let request = stages
        .run("the model receives the second message", model.recv())
        .await
        .unwrap();
    assert!(mentions(&request, "second message"));
    stages
        .run(
            "the second turn's boundary is reported",
            desktop.until(|d| d.boundaries(&parent).len() == 2),
        )
        .await;
    let first_turn = desktop.boundaries(&parent)[0];
    let sends = desktop.sends();
    assert_eq!(sends, 2);

    // The branch, from the first turn: the screen moves to it, still unsent.
    stages
        .run(
            "the first turn offers its branch footer",
            desktop.until(|d| d.shows_part(BRANCH)),
        )
        .await;
    stages
        .run("press the branch footer", desktop.press(BRANCH))
        .await;
    stages
        .run(
            "the screen moves to the branch",
            desktop.until(|d| d.shows_part("Branch point") && d.shows_part("Version 2/2")),
        )
        .await;
    let (branch, point) = desktop.branches().remove(0);
    assert_eq!(
        point, first_turn,
        "the first footer branches at the first turn"
    );
    assert!(
        !desktop.shows_part("second message"),
        "the unsent branch shows a later turn of its parent"
    );
    assert!(model.try_recv().is_err(), "branching reached the model");
    assert_eq!(desktop.sends(), sends, "branching sent a message");

    // Its first message is sent as an ordinary message and reaches the model with the
    // inherited first turn only.
    stages
        .run(
            "send the branch's first message",
            desktop.send_message("child message"),
        )
        .await;
    let request = stages
        .run("the model receives the branch's message", model.recv())
        .await
        .unwrap();
    assert!(mentions(&request, "first message"));
    assert!(mentions(&request, "child message"));
    assert!(
        !mentions(&request, "second message"),
        "a later turn of the parent reached the child: {:?}",
        user_text(&request)
    );
    stages
        .run(
            "the branch's turn boundary is reported",
            desktop.until(|d| d.boundaries(&branch).len() == 1),
        )
        .await;
}

struct BatchQuestionModel(tokio::sync::mpsc::UnboundedSender<Vec<providers::Message>>);

#[async_trait]
impl runtime::AgentModel for BatchQuestionModel {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        use providers::{ContentBlock, FinishReason};
        self.0.send(messages.to_vec()).unwrap();
        let (content, finish_reason) = if messages.iter().flat_map(|message| &message.content).any(|block| matches!(block, ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == "ask-pair")) {
            (ContentBlock::Text { text: "Done for now".into() }, FinishReason::Stop)
        } else {
            (ContentBlock::ToolUse {
                id: "ask-pair".into(), name: "ask_user".into(),
                input: serde_json::json!({"title": "Decide the delivery format and the test scope", "questions":[
                    {"heading":"Delivery format","body":"Which delivery format?","options":["Plain text", "Rich text"]},
                    {"heading":"Test scope","body":"Which test scope?","options":["Smoke tests", "Regression tests"]}
                ]}),
            }, FinishReason::ToolUse)
        };
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![content],
            },
            usage: Default::default(),
            finish_reason,
        })
    }

    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "question-model".into()
    }
}

impl Desktop {
    /// Presses the heading tab of `slot` (tabs are named `n/2 Heading`).
    async fn open_slot(&mut self, label: &str) {
        self.until(|d| d.shows_part(label)).await;
        self.harness.get_by_label_contains(label).click_accesskit();
        self.flush().await;
    }

    /// Picks `choice` for the question in front.
    async fn pick(&mut self, choice: &str) {
        self.until(|d| d.shows_part(choice)).await;
        self.harness.get_by_label(choice).click_accesskit();
        self.flush().await;
    }

    fn group_commands(&self) -> Vec<&workbench_protocol::commands::AnswerUserQuestionGroup> {
        self.commands
            .iter()
            .filter_map(|command| match command {
                Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(group)) => Some(group),
                _ => None,
            })
            .collect()
    }
}

// Given: one `ask_user` call of two questions on a production core, and a desktop
// When: only the first question is answered (nothing can be sent), the core's state is read
//       again, the second is answered, and the group is sent
// Then: exactly one command carries both answers, the run was blocked until then, a second
//       desktop sees nothing left to answer, and the model gets both answers together
#[tokio::test(flavor = "multi_thread")]
async fn one_ask_user_group_is_answered_by_one_command_after_a_resync() {
    let (requests, mut model) = tokio::sync::mpsc::unbounded_channel();
    let core = Core::start(Arc::new(BatchQuestionModel(requests))).await;
    let mut desktop = core.desktop(None);

    let (project, thread) = desktop
        .open_new_chat("Ask for decisions about formatting and tests")
        .await;

    desktop
        .until(|d| d.shows_part("Which delivery format?") && d.shows_part("2/2 Test scope"))
        .await;

    let (first, second) = {
        let shared = desktop.shared.lock().unwrap();
        let by_heading = |heading| {
            shared
                .cache
                .questions
                .values()
                .find(|question| question.heading == heading)
                .unwrap()
                .clone()
        };
        (by_heading("Delivery format"), by_heading("Test scope"))
    };
    assert_ne!(first.id, second.id);
    assert_eq!(first.group.id, second.group.id);
    assert_eq!((first.group.index, second.group.index), (0, 1));
    assert!(first.sequence < second.sequence);
    assert_eq!(first.requester.run, second.requester.run);
    let run = first.requester.run.as_str().parse().unwrap();
    let runtime = &core._boot.runtime;
    let runtime::RunWait::BlockedOnUser(questions) =
        runtime.wait_or_blocked_on_user(run).await.unwrap()
    else {
        panic!("the run finished before the answers");
    };
    assert_eq!(
        questions.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(),
        [first.id.as_str(), second.id.as_str()]
    );

    let initial = model.recv().await.unwrap();
    let asked = model.recv().await.unwrap();
    assert_eq!(&asked[..initial.len()], &initial);

    // One of two answers: Next question stands in for Send, and nothing leaves the window.
    desktop.pick("Plain text").await;
    desktop.harness.get_by_label("Next question");
    assert!(
        desktop
            .harness
            .query_by_label("Send answers")
            .is_none_or(|send| send.accesskit_node().is_disabled())
    );
    assert!(desktop.group_commands().is_empty());

    // A resync of the same state keeps what was picked.
    {
        let mut shared = desktop.shared.lock().unwrap();
        for question in [first.clone(), second.clone()] {
            shared
                .cache
                .snapshot(workbench_protocol::events::SnapshotItem::Question(question));
        }
    }
    desktop.flush().await;
    let runtime::RunWait::BlockedOnUser(still) =
        runtime.wait_or_blocked_on_user(run).await.unwrap()
    else {
        panic!("the group was released by a partial answer");
    };
    assert_eq!(still.len(), 2);

    desktop.open_slot("2/2 Test scope").await;
    desktop.pick("Regression tests").await;
    let submit = desktop.harness.get_by_label("Send answers");
    assert!(!submit.accesskit_node().is_disabled());
    submit.click_accesskit();
    desktop.flush().await;

    let sent = desktop.group_commands();
    let [group] = sent[..] else {
        panic!("one command expected, got {}", sent.len());
    };
    assert_eq!(group.group_id, first.group.id);
    assert_eq!(
        group
            .answers
            .iter()
            .map(|a| (a.question_id.as_str(), a.answer.as_str()))
            .collect::<Vec<_>>(),
        [
            (first.id.as_str(), "Plain text"),
            (second.id.as_str(), "Regression tests"),
        ]
    );

    desktop
        .until(|d| {
            let shared = d.shared.lock().unwrap();
            [&first, &second].iter().all(|q| {
                shared
                    .cache
                    .questions
                    .get(q.id.as_str())
                    .is_some_and(|q| q.answer.is_some())
            })
        })
        .await;
    let answers = runtime.user_answers(run).unwrap();
    assert_eq!(
        answers
            .iter()
            .map(|q| (q.id.as_str(), q.answer.as_deref()))
            .collect::<Vec<_>>(),
        [
            (first.id.as_str(), Some("Plain text")),
            (second.id.as_str(), Some("Regression tests")),
        ]
    );

    // Another window of the same core sees both answered and offers nothing.
    desktop.actions.send(Action::Shutdown).await.unwrap();
    let mut again = core.desktop(Some((project, thread)));
    again
        .until(|d| d.shows_part("Ask for decisions about formatting and tests"))
        .await;
    assert!(
        again
            .shared
            .lock()
            .unwrap()
            .cache
            .questions
            .values()
            .all(|q| q.answer.is_some()),
        "nothing is left to answer"
    );
    assert!(
        again
            .harness
            .query_all_by_label("Send answers")
            .next()
            .is_none()
    );

    // The turn after the answers has both appended, not a replacement of the sent prefix.
    loop {
        let next = model.recv().await.unwrap();
        assert_eq!(&next[..asked.len()], &asked);
        if mentions(&next, "Regression tests") {
            assert!(mentions(&next, "Plain text"));
            break;
        }
    }

    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();
}
