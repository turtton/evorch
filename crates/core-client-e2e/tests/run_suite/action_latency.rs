//! A coarse measurement, not a test of behaviour: how long after a click the desktop draws
//! that it took it, and that the core confirmed it, for a reminder's Cancel and for a
//! message sent to an idle thread. The core is the production composition in a directory of
//! its own, with a model that answers at once. A "frame" is egui_kittest laying out the
//! screen: no GPU, no vsync, no scan-out. Run it in a release build:
//!
//! ```sh
//! cargo nextest run --release -p core-client-e2e --test action_latency \
//!     --run-ignored all --no-capture
//! ```
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use egui::Key;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use gui::core_client::{
    CoreClientScreen, Shared,
    connection::{Action, serve},
};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::Command;
use workbench_protocol::namespaces::ConversationCommand;
use workbench_protocol::namespaces::conversation::{ReminderTiming, ScheduleReminder};
use workbench_protocol::views::{MessageContent, MessageRole, RunPhase};
use workbench_protocol::wire::UnixMillis;

const TRIALS: usize = 20;
const FRAME: f32 = 1.0 / 60.0;
/// The accessible name of a sent message that is not yet a row of the conversation.
const BUBBLE: &str = "Message not yet in the conversation";

struct Instantly;

#[async_trait]
impl runtime::AgentModel for Instantly {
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
                content: vec![providers::ContentBlock::Text { text: "ok".into() }],
            },
            usage: Default::default(),
            finish_reason: providers::FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "instant-model".into()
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

type Screen = Harness<'static>;
type Seen<'a> = &'a dyn Fn(&Screen, &str) -> bool;

/// When each state was first drawn after the release of a click, and in which frame.
type Sample = Vec<(Duration, u32)>;

struct Desktop {
    harness: Screen,
    shared: Arc<Mutex<Shared>>,
}

impl Desktop {
    /// Whether the screen asked to be drawn again within `wait`.
    fn wants_frame(&self, wait: Duration) -> bool {
        self.harness
            .output()
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|viewport| viewport.repaint_delay <= wait)
    }

    fn shows(&self, part: &str) -> bool {
        self.harness
            .query_all_by_label_contains(part)
            .next()
            .is_some()
    }

    /// The last turn is over: every root waits for the person and nothing is being sent.
    fn idle(&self) -> bool {
        let state = self.shared.lock().unwrap();
        state.sending.is_empty()
            && state
                .cache
                .runs
                .values()
                .all(|run| run.phase == RunPhase::WaitingForUser)
    }

    /// Makes a thread as a person does: the new conversation's screen and a first message.
    async fn new_thread(&mut self, orchestrator: bool) {
        let threads = self.shared.lock().unwrap().cache.threads.len();
        self.harness
            .query_all_by_label_contains("New thread in")
            .next()
            .unwrap()
            .click();
        self.until(|d| d.shows("What should we do in")).await;
        if orchestrator {
            self.harness.get_by_label("Role: Worker").click();
            self.harness.run_steps(2);
        }
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness
            .get_by_label("Message")
            .type_text("first message");
        self.harness.run_steps(2);
        self.harness.key_press(Key::Enter);
        self.until(|d| {
            d.shows("Thread: ") && d.shared.lock().unwrap().cache.threads.len() > threads
        })
        .await;
    }

    /// Draws on each change the connection reports, and again while the screen asks for
    /// another frame, delayed ones too (the composer's button stays off for a moment after a
    /// send, which passes only as frames do), until `done`.
    async fn until(&mut self, mut done: impl FnMut(&Desktop) -> bool) {
        let changed = self.shared.lock().unwrap().changed.clone();
        loop {
            let notification = changed.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            self.harness.step();
            if done(self) {
                return;
            }
            if self.wants_frame(Duration::from_secs(1)) {
                tokio::task::yield_now().await;
            } else {
                notification.await;
            }
        }
    }

    fn pointer(&mut self, at: egui::Pos2, pressed: bool) {
        self.harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        self.harness.step();
    }

    /// Clicks `button` and times each of `states` from the release. The last one ends it.
    /// `each` sees every frame drawn from the release on, with its number.
    async fn time(
        &mut self,
        button: &str,
        subject: &str,
        states: &[Seen<'_>],
        mut each: impl FnMut(&Screen, u32),
    ) -> Sample {
        // A popup that has just grown moves once more before the button can be aimed at.
        self.harness.run_steps(5);
        let at = self.harness.get_by_label(button).rect().center();
        self.harness.event(egui::Event::PointerMoved(at));
        self.harness.step();
        self.pointer(at, true);
        self.harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let changed = self.shared.lock().unwrap().changed.clone();
        let mut seen: Vec<Option<(Duration, u32)>> = vec![None; states.len()];
        let start = Instant::now();
        for frame in 1.. {
            let notification = changed.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            self.harness.step();
            let now = start.elapsed();
            each(&self.harness, frame);
            for (state, first) in states.iter().zip(&mut seen) {
                if first.is_none() && state(&self.harness, subject) {
                    *first = Some((now, frame));
                }
            }
            if seen.iter().all(Option::is_some) {
                break;
            }
            if self.wants_frame(Duration::ZERO) {
                tokio::task::yield_now().await;
            } else {
                notification.await;
            }
        }
        seen.into_iter().flatten().collect()
    }
}

fn drawn(screen: &Screen, part: &str) -> bool {
    screen.query_all_by_label_contains(part).next().is_some()
}

fn off(screen: &Screen, button: &str) -> bool {
    screen
        .query_all_by_label(button)
        .all(|node| node.accesskit_node().is_disabled())
}

fn cancel_off(screen: &Screen, _: &str) -> bool {
    off(screen, "Cancel")
}

fn row_marked(screen: &Screen, body: &str) -> bool {
    drawn(screen, "Cancelling…") || !drawn(screen, body)
}

fn cancel_confirmed(screen: &Screen, body: &str) -> bool {
    !drawn(screen, body) && !drawn(screen, "Cancelling…")
}

fn send_off(screen: &Screen, _: &str) -> bool {
    off(screen, "Queue")
}

fn bubble_shows(screen: &Screen, text: &str) -> bool {
    screen
        .query_all_by_label(BUBBLE)
        .any(|bubble| bubble.query_all_by_label_contains(text).next().is_some())
}

fn drawn_outside_bubbles(screen: &Screen, text: &str) -> bool {
    let in_bubbles: usize = screen
        .query_all_by_label(BUBBLE)
        .map(|bubble| bubble.query_all_by_label_contains(text).count())
        .sum();
    screen.query_all_by_label_contains(text).count() > in_bubbles
}

fn composer_holds(screen: &Screen, text: &str) -> bool {
    screen
        .get_by_label("Message")
        .accesskit_node()
        .value()
        .is_some_and(|value| value.contains(text))
}

/// The composer holds the words of a message on its way, and takes no input.
fn locked_on(screen: &Screen, text: &str) -> bool {
    composer_holds(screen, text)
        && screen
            .get_by_label("Message")
            .accesskit_node()
            .is_read_only()
}

/// The message's committed row is in the transcript, and the composer no longer holds it.
fn message_confirmed(shared: &Mutex<Shared>, screen: &Screen, text: &str) -> bool {
    let committed = shared
        .lock()
        .unwrap()
        .cache
        .history
        .values()
        .flatten()
        .any(|row| {
            row.role == MessageRole::User
                && matches!(&row.content, MessageContent::Inline { text: row } if row == text)
        });
    committed && drawn_outside_bubbles(screen, text) && !composer_holds(screen, text)
}

fn report(operation: &str, names: &[&str], samples: &[Sample]) {
    for (index, name) in names.iter().enumerate() {
        let mut times: Vec<f64> = samples
            .iter()
            .map(|sample| sample[index].0.as_secs_f64() * 1000.0)
            .collect();
        times.sort_by(f64::total_cmp);
        let mut frames: Vec<u32> = samples.iter().map(|sample| sample[index].1).collect();
        frames.sort_unstable();
        let middle = times.len() / 2;
        let median = (times[(times.len() - 1) / 2] + times[middle]) / 2.0;
        eprintln!(
            "LATENCY {operation} | {name} | median {median:.1} ms | range {:.1}..{:.1} ms | median frame {} | n={}",
            times[0],
            times[times.len() - 1],
            frames[middle],
            times.len()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement: run it by name, in a release build"]
async fn click_to_frame_latency() {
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
            model: Arc::new(Instantly),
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
    tokio::spawn(async move {
        let _keep = stop;
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (backend, stopped) = (backend.clone(), stopped.clone());
            tokio::spawn(async move {
                let _ = evorch_core::unix::connection(stream, backend, stopped).await;
            });
        }
    });
    let launcher = core_launcher::Launcher::with_socket(
        identity,
        core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        gui::core_client::client_config(),
        instance.socket.clone(),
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
    let mut screen = CoreClientScreen::new(shared.clone(), actions.clone(), None, None)
        .without_first_run_onboarding();
    let harness = Harness::builder()
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_step_dt(FRAME)
        .build_ui(move |ui| screen.ui(ui));
    let mut desktop = Desktop { harness, shared };

    desktop.until(|d| d.shows("New thread in")).await;

    // Chat sends go to an ordinary thread. Its root stays, waiting for the person, after a
    // turn, so the composer's button is named Queue; it sends the same chat message.
    desktop.new_thread(false).await;
    let shared_rows = desktop.shared.clone();
    let confirmed =
        move |screen: &Screen, text: &str| message_confirmed(&shared_rows, screen, text);
    let states: [Seen; 2] = [&send_off, &confirmed];
    let mut sends = Vec::new();
    let mut locked_in_click_frame = 0;
    let mut gaps = Vec::new();
    for trial in 0..TRIALS {
        eprintln!("send trial {trial}");
        desktop.until(Desktop::idle).await;
        let text = format!("measured message {trial:02}");
        desktop.harness.get_by_label("Message").focus();
        desktop.harness.run_steps(2);
        desktop.harness.get_by_label("Message").type_text(&text);
        desktop.until(|d| !off(&d.harness, "Queue")).await;
        let mut locked_at_click = false;
        let mut gap_frames = 0;
        let sample = desktop
            .time("Queue", &text, &states, |screen, frame| {
                locked_at_click |= frame == 1 && locked_on(screen, &text);
                // The locked composer holds the words until the core accepts them, then a
                // pending row or their own row does: a frame that shows them nowhere is a gap.
                if !bubble_shows(screen, &text)
                    && !drawn_outside_bubbles(screen, &text)
                    && !composer_holds(screen, &text)
                {
                    gap_frames += 1;
                }
            })
            .await;
        eprintln!(
            "SEND trial {trial} | locked_in_click_frame {locked_at_click} | gap_frames {gap_frames} | send_off_ms {:.1} | click_to_row_ms {:.1}",
            sample[0].0.as_secs_f64() * 1000.0,
            sample[1].0.as_secs_f64() * 1000.0,
        );
        locked_in_click_frame += usize::from(locked_at_click);
        gaps.push(gap_frames);
        sends.push(sample);
    }

    // Reminders are cancelled in a second thread: only an Orchestrator can schedule them.
    let first: Vec<_> = desktop
        .shared
        .lock()
        .unwrap()
        .cache
        .threads
        .keys()
        .cloned()
        .collect();
    desktop.new_thread(true).await;
    let (project, thread) = {
        let state = desktop.shared.lock().unwrap();
        let thread = state
            .cache
            .threads
            .values()
            .find(|thread| !first.contains(&thread.id.to_string()))
            .unwrap();
        (
            state.cache.projects.values().next().unwrap().id.clone(),
            thread.id.clone(),
        )
    };
    desktop.until(|d| d.shows("Reminders")).await;
    desktop.harness.get_by_label("Reminders").click();
    desktop.harness.run_steps(3);
    let states: [Seen; 3] = [&cancel_off, &row_marked, &cancel_confirmed];
    let mut cancels = Vec::new();
    for trial in 0..TRIALS {
        eprintln!("cancel trial {trial}");
        let body = format!("measured reminder {trial:02}");
        let tomorrow = SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
            + Duration::from_secs(24 * 60 * 60);
        actions
            .send(Action::Command {
                command: Command::Conversation(ConversationCommand::ScheduleReminder(
                    ScheduleReminder {
                        project: project.clone(),
                        thread: thread.clone(),
                        client_operation_id: format!("measure-{trial}"),
                        timing: ReminderTiming::Once {
                            due_at: UnixMillis(tomorrow.as_millis() as u64),
                        },
                        body: body.clone(),
                    },
                )),
                draft: None,
            })
            .await
            .unwrap();
        desktop
            .until(|d| d.shows(&body) && !off(&d.harness, "Cancel"))
            .await;
        cancels.push(desktop.time("Cancel", &body, &states, |_, _| ()).await);
    }

    report(
        "reminder Cancel",
        &[
            "popup disabled",
            "target row marked or gone",
            "confirmed (row gone, no mark)",
        ],
        &cancels,
    );
    report(
        "chat send, idle thread",
        &[
            "send button off",
            "confirmed (committed row drawn, composer empty)",
        ],
        &sends,
    );
    gaps.sort_unstable();
    eprintln!(
        "LATENCY chat send, idle thread | locked composer in the click frame {locked_in_click_frame}/{TRIALS} | frames showing the message nowhere: median {} range {}..{} | n={}",
        gaps[gaps.len() / 2],
        gaps[0],
        gaps[gaps.len() - 1],
        gaps.len()
    );
}
