//! The composer's slash commands, `@` file mentions, keys and attachments, as the
//! embedded workbench's composer offers them.
use std::sync::mpsc;

use egui::Key;
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::commands::{AttachmentRef, Command, ComposerRole, Delegation};
use workbench_protocol::ids::AttachmentId;
use workbench_protocol::namespaces::{ConversationCommand, ExecutionCommand};

use super::*;
use crate::attachments::{AttachmentFile, ClipboardBackend, ClipboardRgba};
use crate::core_client::ClientAttachmentDraft;

const HELP: &str = "/goal <text> — Track an objective in this conversation\n\
/help — Show available commands\n\
/new — Start a new thread\n\
/compaction — Request context compaction at the next turn boundary\n\
/continue — Resume the current conversation after a stop or error\n\
/run <text> — Start a background run without opening a pane\n\
/btw <question> — Ask a side question without adding to the conversation";

fn composer() -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen
}

impl Screen {
    fn type_message(&mut self, text: &str) {
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness.get_by_label("Message").type_text(text);
        self.harness.run_steps(2);
    }

    /// Tab as the window delivers it: through the hook, which must take it from egui.
    fn tab(&mut self) {
        let mut raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..egui::RawInput::default()
        };
        self.harness.state_mut().raw_input_hook(&mut raw);
        assert!(raw.events.is_empty());
        self.harness.run_steps(2);
    }

    pub(super) fn press(&mut self, key: Key) {
        self.harness.key_press(key);
        self.harness.run_steps(2);
    }

    pub(super) fn draft(&self, thread: &str) -> String {
        let shared = self.shared.lock().unwrap();
        shared
            .drafts
            .get(thread)
            .map_or_else(String::new, |draft| draft.text.clone())
    }

    /// What the actor does when the core accepts what `thread` sent.
    pub(super) fn accept(&mut self, thread: &str) {
        let mut shared = self.shared.lock().unwrap();
        shared.sending.remove(thread);
        shared.drafts.remove(thread);
        drop(shared);
        self.harness.run_steps(1);
    }

    fn commands(&mut self) -> Vec<Command> {
        self.settle()
            .into_iter()
            .filter_map(|action| match action {
                Action::Command { command, .. } => Some(command),
                _ => None,
            })
            .collect()
    }
}

pub(super) fn file(id: &str, ready: bool, uploading: bool) -> ClientAttachmentDraft {
    let mut draft = ClientAttachmentDraft::new(
        ProjectId::new("proj-1").unwrap(),
        AttachmentFile {
            draft_id: id.into(),
            filename: format!("{id}.txt"),
            media_type: "text/plain".into(),
            bytes: b"hello".to_vec(),
        },
    );
    draft.uploading = uploading;
    draft.upload_id = Some(AttachmentId::new(format!("up-{id}")).unwrap());
    draft.reference = ready.then(|| AttachmentRef {
        id: AttachmentId::new(format!("up-{id}")).unwrap(),
        filename: format!("{id}.txt"),
        media_type: "text/plain".into(),
        byte_length: 5,
        sha256: String::new(),
    });
    draft
}

// Given: the composer of thr-1
// When: "/" is typed
// Then: the commands the core client carries out are offered, /btw and /run among them
#[test]
fn a_slash_offers_the_commands_the_core_client_carries_out() {
    let mut screen = composer();
    screen.type_message("/");
    for offered in [
        "/goal <text>",
        "/help",
        "/new",
        "/compaction",
        "/continue",
        "/run <text>",
        "/btw <question>",
    ] {
        screen.harness.get_by_label(offered);
    }
    screen.capture("slash");
}

// Given: "/" typed in the focused composer
// When: Tab reaches the window, then Enter is pressed
// Then: the hook takes the Tab from egui, it moves the highlight to /goal, and
//       Enter accepts it
#[test]
fn tab_moves_the_highlight_and_enter_accepts_it() {
    let mut screen = composer();
    screen.type_message("/");
    screen.tab();

    screen.press(Key::Enter);

    assert_eq!(screen.draft("thr-1"), "/help ");
    assert!(screen.commands().is_empty());
}

// Given: "/go" typed
// When: Enter is pressed, and then Enter on the finished "/new"
// Then: the first completes the command; the second runs it, opening a new
//       conversation in the project with thr-1's draft cleared
#[test]
fn enter_completes_a_command_and_runs_a_finished_one() {
    let mut screen = composer();
    screen.type_message("/go");
    screen.press(Key::Enter);
    assert_eq!(screen.draft("thr-1"), "/goal ");

    screen.shared.lock().unwrap().drafts.clear();
    screen.harness.run_steps(1);
    screen.type_message("/new");
    screen.press(Key::Enter);
    screen.harness.run_steps(2);

    let state = screen.harness.state();
    assert_eq!(
        state.project.as_ref().map(ProjectId::as_str),
        Some("proj-1")
    );
    let selected = state.selected.clone().expect("a new conversation");
    assert_ne!(selected.as_str(), "thr-1");
    assert_eq!(screen.draft("thr-1"), "");
    screen.harness.get_by_label("What should we do in evorch?");
}

// Given: thr-1 with a file ready to send
// When: "/goal ship it" is sent
// Then: the goal is submitted to the core's thread tied to the draft, which is
//       kept until the core accepts it; the file waits for the next message
#[test]
fn goal_submits_to_the_thread_and_keeps_the_pending_files() {
    let mut screen = composer();
    screen
        .shared
        .lock()
        .unwrap()
        .attachment_drafts
        .insert("thr-1".into(), vec![file("a", true, false)]);
    screen.type_message("/goal ship it");
    screen.press(Key::Enter);

    let actions = screen.settle();
    let [
        Action::Command {
            command: Command::Execution(ExecutionCommand::SubmitGoal(goal)),
            draft: Some((thread, _)),
        },
    ] = actions.as_slice()
    else {
        panic!("one goal, got {} actions", actions.len());
    };
    assert_eq!(
        (
            thread.as_str(),
            goal.thread.as_str(),
            goal.objective.as_str()
        ),
        ("thr-1", "thr-1", "ship it")
    );
    assert_eq!(goal.delegation, None::<Delegation>);
    assert_eq!(screen.draft("thr-1"), "/goal ship it");
    assert_eq!(
        screen.shared.lock().unwrap().attachment_drafts["thr-1"].len(),
        1
    );
}

// Compaction requests reach the core for the active thread.
#[test]
fn compaction_reaches_the_core() {
    let mut screen = composer();
    screen.type_message("/compaction");
    screen.press(Key::Enter);
    let commands = screen.commands();
    assert!(
        matches!(
            commands.as_slice(),
            [Command::Conversation(ConversationCommand::CompactChat(target))]
                if target.thread.as_str() == "thr-1"
        ),
        "{commands:?}"
    );
}

// Given: thr-1, which the core has and whose root run is a Worker
// When: the role button is clicked
// Then: the button is disabled and the role stays the root run's
#[test]
fn the_role_of_a_started_thread_cannot_be_switched() {
    let mut screen = composer();
    screen.harness.run_steps(2);
    let button = screen.harness.get_by_label("Role: Worker");
    assert!(button.accesskit_node().is_disabled());
    button.click();
    screen.harness.run_steps(2);
    let button = screen.harness.get_by_label("Role: Worker");
    assert!(button.accesskit_node().is_disabled());
    assert!(
        screen
            .harness
            .query_by_label("Role: Orchestrator")
            .is_none()
    );
}

// Given: a new conversation the core does not have yet
// When: the role button is clicked twice
// Then: it is enabled, and switches to the Orchestrator and back
#[test]
fn the_role_of_a_new_conversation_can_be_switched() {
    let mut screen = composer();
    screen.harness.get_by_label("New thread in evorch").click();
    screen.settle();
    screen.harness.run_steps(2);
    let button = screen.harness.get_by_label("Role: Worker");
    assert!(!button.accesskit_node().is_disabled());
    button.click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Role: Orchestrator").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Role: Worker");
}

// Given: thr-1, whose root run is an Orchestrator
// When: "/continue now" is sent, then "/continue", then "/continue" in a new
//       conversation the core does not have yet
// Then: the arguments get the usage and keep the draft; the bare command
//       continues thr-1 as the thread's role; the new conversation has no
//       thread to continue
#[test]
fn continue_resumes_the_thread_as_its_role() {
    let mut screen = composer();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .get_mut("run-1")
        .unwrap()
        .role = workbench_protocol::views::RunRole::Orchestrator;
    screen.harness.run_steps(2);
    screen.type_message("/continue now");
    screen.press(Key::Enter);
    screen.harness.get_by_label("usage: /continue");
    assert_eq!(screen.draft("thr-1"), "/continue now");
    assert!(screen.commands().is_empty());

    screen.shared.lock().unwrap().drafts.clear();
    screen.harness.run_steps(1);
    screen.type_message("/continue");
    screen.press(Key::Enter);
    let commands = screen.commands();
    let [Command::Conversation(ConversationCommand::ContinueChat(chat))] = commands.as_slice()
    else {
        panic!("one continuation: {commands:?}");
    };
    assert_eq!(
        (chat.project.as_str(), chat.thread.as_str()),
        ("proj-1", "thr-1")
    );
    assert_eq!(chat.composer_role, ComposerRole::Orchestrator);
    assert_eq!(chat.model_preference, None);
    screen.accept("thr-1");

    screen.type_message("/new");
    screen.press(Key::Enter);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("What should we do in evorch?");
    screen.type_message("/continue");
    screen.press(Key::Enter);
    screen
        .harness
        .get_by_label("Select or start a thread first");
    assert!(screen.commands().is_empty());
}

// Given: thr-1 with a file ready to send
// When: plain text is typed and Enter pressed
// Then: it is sent as a chat message carrying the file, tied to the draft
#[test]
fn plain_text_is_sent_as_a_chat_message() {
    let mut screen = composer();
    screen
        .shared
        .lock()
        .unwrap()
        .attachment_drafts
        .insert("thr-1".into(), vec![file("a", true, false)]);
    screen.type_message("hello there");
    screen.press(Key::Enter);

    let actions = screen.settle();
    let [
        Action::Command {
            command: Command::Conversation(ConversationCommand::SendChat(chat)),
            draft: Some((thread, _)),
        },
    ] = actions.as_slice()
    else {
        panic!("one chat, got {} actions", actions.len());
    };
    assert_eq!(
        (thread.as_str(), chat.text.as_str()),
        ("thr-1", "hello there")
    );
    let attachments: Vec<_> = chat.attachments.iter().map(AttachmentId::as_str).collect();
    assert_eq!(attachments, ["up-a"]);
}

// Given: the composer of thr-1
// When: "/team bad" is sent, and then "/help"
// Then: the unknown-command notice shows in the transcript and the draft is kept to correct; /help
//       lists the offered commands and clears the draft; nothing reaches the core
#[test]
fn usage_and_help_show_in_the_transcript_without_sending() {
    let mut screen = composer();
    screen.type_message("/team bad");
    screen.press(Key::Enter);
    screen
        .harness
        .get_by_label("unknown command /team — type /help");
    assert_eq!(screen.draft("thr-1"), "/team bad");

    screen.shared.lock().unwrap().drafts.clear();
    screen.harness.run_steps(1);
    screen.type_message("/help");
    screen.press(Key::Enter);
    screen.harness.get_by_label(HELP);
    assert_eq!(screen.draft("thr-1"), "");
    assert!(screen.commands().is_empty());
    screen.capture("help");
}

// Given: thr-1, whose run waits on the person, with "/" typed
// When: Esc is pressed, then pressed again
// Then: while the completions are open the button is Send, neither Stop nor Queue; the
//       first Esc hides them without stopping and the button is Queue again (the draft is
//       not empty, so it is never Stop); the second stops the run
#[test]
fn esc_hides_the_completions_before_it_stops_the_run() {
    let mut screen = composer();
    screen.type_message("/");
    screen.harness.get_by_label("/help");
    assert!(screen.harness.query_by_label("Queue").is_none());
    assert!(screen.harness.query_by_label("Stop").is_none());

    screen.press(Key::Escape);
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("/help").is_none());
    assert!(screen.commands().is_empty());
    assert!(screen.harness.query_by_label("Stop").is_none());
    screen.harness.get_by_label("Queue");

    screen.press(Key::Escape);
    let commands = screen.commands();
    assert!(
        matches!(
            commands.as_slice(),
            [Command::Execution(ExecutionCommand::StopChat(target))]
                if target.thread.as_str() == "thr-1"
                    && target.expected_root.as_str() == "run-1"
                    && target.expected == workbench_protocol::commands::ObservedStop::RootOnly
        ),
        "{commands:?}"
    );
}

// Given: thr-1, whose run waits on the person (so Esc would stop it), and a picker whose
//        model offers effort levels
// When: Esc is pressed in the model list, and in the effort step
// Then: the list closes; the effort step goes back to the list and a second Esc closes it;
//       no stop reaches the core meanwhile, and once the picker is closed Esc stops the run
#[test]
fn esc_while_the_model_picker_is_open_never_stops_a_running_turn() {
    use crate::panes::model_picker::{EFFORT_HEADING, SEARCH_LABEL};
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    offer_models_with_efforts("fixture/default");
    screen.settle();
    screen.type_message("draft");
    let stopped = |screen: &mut Screen| {
        screen
            .commands()
            .iter()
            .any(|command| matches!(command, Command::Execution(ExecutionCommand::StopChat(_))))
    };
    let open = |screen: &mut Screen| {
        screen.harness.get_by_label("fixture/default").click();
        screen.harness.run_steps(2);
        screen.harness.get_by_label(SEARCH_LABEL);
    };
    let escape = |screen: &mut Screen| {
        screen.press(Key::Escape);
        screen.harness.run_steps(2);
    };

    // The list closes on Esc.
    open(&mut screen);
    escape(&mut screen);
    assert!(screen.harness.query_by_label(SEARCH_LABEL).is_none());
    assert!(!stopped(&mut screen));

    // The effort step goes back to the list, and the list then closes.
    open(&mut screen);
    screen.harness.get_by_label_contains("m1").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label(EFFORT_HEADING);
    escape(&mut screen);
    screen.harness.get_by_label(SEARCH_LABEL);
    assert!(screen.harness.query_by_label(EFFORT_HEADING).is_none());
    assert!(!stopped(&mut screen));
    escape(&mut screen);
    assert!(screen.harness.query_by_label(SEARCH_LABEL).is_none());
    assert!(!stopped(&mut screen));

    // With the picker closed, Esc stops the run again.
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    escape(&mut screen);
    assert!(stopped(&mut screen));
}

// Given: "/" typed in thr-1 and its completions hidden with Esc
// When: /new opens a new conversation and "/" is typed there
// Then: the new conversation offers the commands again
#[test]
fn esc_hides_the_completions_of_one_thread_only() {
    let mut screen = composer();
    screen.type_message("/");
    screen.press(Key::Escape);
    assert!(screen.harness.query_by_label("/help").is_none());

    screen.shared.lock().unwrap().drafts.clear();
    screen.harness.run_steps(1);
    screen.type_message("/new");
    screen.press(Key::Enter);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("What should we do in evorch?");

    screen.type_message("/");
    screen.harness.get_by_label("/help");
}

// Given: proj-1's root on this machine holds README.md and src/lib.rs
// When: "open @" is typed, then ArrowDown and Enter, then Enter
// Then: the files and folders are offered, the folder is entered, and the file is
//       completed
#[test]
fn at_mentions_complete_the_projects_files_and_folders() {
    let (_root, mut screen) = project_files();
    screen.type_message("open @");
    screen.harness.state_mut().conversation.wait_mentions();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("@README.md");
    screen.harness.get_by_label("@src/");
    screen.capture("mention");

    screen.press(Key::ArrowDown);
    screen.press(Key::Enter);
    assert_eq!(screen.draft("thr-1"), "open @src/");
    screen.harness.get_by_label("@src/lib.rs");

    screen.press(Key::Enter);
    assert_eq!(screen.draft("thr-1"), "open @src/lib.rs ");
    assert!(screen.harness.query_by_label("@src/lib.rs").is_none());
}

/// A composer whose project root on this machine holds README.md and src/lib.rs.
fn project_files() -> (tempfile::TempDir, Screen) {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/lib.rs"), "").unwrap();
    std::fs::write(root.path().join("README.md"), "").unwrap();
    let path = root.path().to_string_lossy().into_owned();
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle_with(&move |_, reply| {
        if let WorkspaceReply::ProjectAccess(access) = reply {
            access.root.clone_from(&path);
        }
        // These tests are about files: the core lists no skills here.
        if let WorkspaceReply::Skills(skills) = reply {
            skills.clear();
        }
    });
    (root, screen)
}

// Given: proj-1's files on this machine and "open @READ" typed
// When: Tab arrives through the hook; then "@" is typed and Esc pressed
// Then: Tab accepts the only candidate; Esc hides the list and keeps the text
#[test]
fn tab_accepts_a_single_mention_and_esc_hides_the_list() {
    let (_root, mut screen) = project_files();
    screen.type_message("open @READ");
    screen.harness.state_mut().conversation.wait_mentions();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("@README.md");
    screen.tab();
    assert_eq!(screen.draft("thr-1"), "open @README.md ");

    screen.harness.get_by_label("Message").type_text("@");
    screen.harness.run_steps(2);
    screen.harness.get_by_label("@src/");
    screen.press(Key::Escape);
    assert!(screen.harness.query_by_label("@src/").is_none());
    assert_eq!(screen.draft("thr-1"), "open @README.md @");
    assert!(screen.commands().is_empty());
}

/// Hands out a clipboard image only once released.
struct HeldClipboard(mpsc::Receiver<()>);

impl ClipboardBackend for HeldClipboard {
    fn image(&mut self) -> Result<ClipboardRgba, String> {
        self.0.recv().map_err(|_| "released".to_owned())?;
        Ok(ClipboardRgba {
            width: 1,
            height: 1,
            bytes: vec![0, 0, 0, 255],
        })
    }
}

// Given: the composer focused on thr-1 and a clipboard holding an image
// When: Ctrl+V arrives as the platform's empty paste
// Then: the paste is not text, and the image is being prepared for thr-1
#[test]
fn an_image_paste_prepares_an_attachment() {
    let mut screen = composer();
    let (release, held) = mpsc::channel();
    screen
        .harness
        .state_mut()
        .conversation
        .attachment_io
        .set_clipboard_backend(Box::new(HeldClipboard(held)));
    screen.type_message("see");
    let mut raw = egui::RawInput {
        events: vec![egui::Event::Paste(String::new())],
        ..egui::RawInput::default()
    };
    screen.harness.state_mut().raw_input_hook(&mut raw);
    assert!(raw.events.is_empty());
    screen.harness.run_steps(2);

    assert_eq!(
        screen
            .shared
            .lock()
            .unwrap()
            .loading_attachments
            .get("thr-1"),
        Some(&1)
    );
    screen.harness.get_by_label("Preparing 1 attachment(s)…");
    assert_eq!(screen.draft("thr-1"), "see");
    drop(release);
}

// Given: thr-1 with an uploaded file, one whose upload awaits its reply and one
//        the core did not take
// When: Remove is pressed on the uploaded one
// Then: each row shows its state, the uploading one cannot be removed, and the
//       removed one is gone with its upload discarded in the core
#[test]
fn remove_drops_one_file_and_discards_its_upload() {
    let mut screen = composer();
    screen.shared.lock().unwrap().attachment_drafts.insert(
        "thr-1".into(),
        vec![
            file("ready", true, false),
            file("busy", false, true),
            file("failed", false, false),
        ],
    );
    screen.harness.run_steps(2);
    screen.harness.get_by_label("ready.txt");
    screen.harness.get_by_label("Ready");
    screen.harness.get_by_label("Uploading…");
    screen.harness.get_by_label("Upload failed");
    screen.harness.get_by_label("Retry upload");
    screen.capture("images");
    let removes: Vec<_> = screen.harness.get_all_by_label("Remove").collect();
    assert_eq!(removes.len(), 3);
    assert!(removes[1].accesskit_node().is_disabled());
    assert!(!removes[2].accesskit_node().is_disabled());
    removes[0].click();
    screen.harness.run_steps(2);

    let commands = screen.commands();
    assert!(
        matches!(
            commands.as_slice(),
            [Command::Conversation(ConversationCommand::DiscardAttachment { attachment_id })]
                if attachment_id.as_str() == "up-ready"
        ),
        "{commands:?}"
    );
    let shared = screen.shared.lock().unwrap();
    let left: Vec<_> = shared.attachment_drafts["thr-1"]
        .iter()
        .map(|file| file.id.as_str())
        .collect();
    assert_eq!(left, ["busy", "failed"]);
}

// Given: a narrow window, thr-2 with one file whose chip is drawn, and thr-7 (idle as
//        well, so its composer is laid out as thr-2's) with three files never drawn, one
//        of them long-named; both with the same one-line draft
// When: thr-7 is selected
// Then: in the first frame that draws thr-7's composer, its chips already wrap inside it
//       and Send is where it stays, instead of being pushed out of the pane for a frame
#[test]
fn attachment_chips_wrap_inside_a_narrow_composer_from_the_first_frame() {
    let mut screen = screen(egui::vec2(900.0, 600.0));
    screen.settle();
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.settle();
    {
        let mut shared = screen.shared.lock().unwrap();
        // A one-line draft, so the input is as tall at any width and only the chips
        // could change the composer's layout.
        for thread in ["thr-2", "thr-7"] {
            shared.drafts.insert(
                thread.into(),
                crate::core_client::Draft {
                    text: "see".into(),
                    revision: 1,
                    ..Default::default()
                },
            );
        }
        shared
            .attachment_drafts
            .insert("thr-2".into(), vec![file("one", true, false)]);
        shared.attachment_drafts.insert(
            "thr-7".into(),
            vec![
                file("a-long-screenshot-name-from-the-clipboard", true, false),
                file("two", true, false),
                file("three", true, false),
            ],
        );
    }
    screen.harness.run_steps(2);
    screen.harness.get_by_label("one.txt");
    screen
        .harness
        .get_by_label("Migrate the lane table")
        .click();
    // Its first chip marks the first frame that draws thr-7's composer, whose Send ends
    // the input row (with or without its icon in the name, as it can send or not).
    let send = |screen: &Screen| {
        screen
            .harness
            .get_all_by_label_contains("Send")
            .map(|node| node.rect().max.x)
            .fold(f32::MIN, f32::max)
    };
    let mut first = None;
    for _ in 0..16 {
        screen.harness.run_steps(1);
        if screen.harness.query_by_label("two.txt").is_some() {
            first = Some(send(&screen));
            break;
        }
    }
    let first = first.expect("thr-7's composer is drawn");
    let removes: Vec<_> = screen
        .harness
        .get_all_by_label("Remove")
        .map(|node| node.rect())
        .collect();
    assert_eq!(removes.len(), 3);
    assert!(
        removes.iter().all(|r| r.max.x <= first),
        "{removes:?} {first}"
    );
    assert!(removes[2].min.y > removes[0].max.y, "{removes:?}");

    screen.settle();
    screen.harness.run_steps(4);
    screen.capture("narrow-chips");
    let settled = send(&screen);
    assert!((first - settled).abs() < 0.5, "{first} {settled}");
}

#[derive(Debug)]
struct DroppedPath(std::path::PathBuf);

impl egui::DroppedFile for DroppedPath {
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

// Given: "/" typed in the focused composer
// When: Settings comes to the front of the conversation's leaf, then Tab and a dropped
//       file reach the window, and the conversation comes back
// Then: the hidden composer leaves both to the window, and no Tab is replayed into it
#[test]
fn a_hidden_composer_leaves_tab_and_dropped_files_to_the_window() {
    let mut screen = composer();
    screen.type_message("/");
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Settings),
    );
    screen.harness.run_steps(2);

    let mut raw = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        dropped_files: vec![Arc::new(DroppedPath("/tmp/a.png".into()))],
        ..egui::RawInput::default()
    };
    screen.harness.state_mut().raw_input_hook(&mut raw);
    assert_eq!(raw.events.len(), 1);
    assert_eq!(raw.dropped_files.len(), 1);

    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Conversation);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.press(Key::Enter);
    assert_eq!(screen.draft("thr-1"), "/goal ");
    assert!(
        screen
            .shared
            .lock()
            .unwrap()
            .loading_attachments
            .get("thr-1")
            .is_none_or(|count| *count == 0)
    );
}

// Given: the composer of thr-1
// When: the attach "+" gets keyboard focus
// Then: its tooltip says files can also be pasted or dropped, without hovering
#[test]
fn the_attach_button_mentions_paste_and_drop_on_focus() {
    let mut screen = composer();
    screen.harness.get_by_label("Attach files").focus();
    screen.harness.run_steps(2);
    screen.harness.get_by_label_contains("paste or drop");
    screen.capture("attach-focus");
}

// Given: thr-1's message being sent, with the composer focused
// When: Ctrl+V arrives as the platform's empty paste
// Then: nothing is prepared, the person is told to wait for the send, and the attach
//       "+" waits too
#[test]
fn a_paste_while_sending_is_refused_with_a_status() {
    let mut screen = composer();
    screen.type_message("see");
    screen.shared.lock().unwrap().sending.insert("thr-1".into());
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .get_by_label("Attach files")
            .accesskit_node()
            .is_disabled()
    );

    let mut raw = egui::RawInput {
        events: vec![egui::Event::Paste(String::new())],
        ..egui::RawInput::default()
    };
    screen.harness.state_mut().raw_input_hook(&mut raw);
    screen.harness.run_steps(2);

    let shared = screen.shared.lock().unwrap();
    assert!(
        shared
            .loading_attachments
            .get("thr-1")
            .is_none_or(|count| *count == 0)
    );
    assert_eq!(shared.status, crate::core_client::WAIT_FOR_SEND_TO_ATTACH);
}

// Given: thr-1 with a file ready to send, and a client queue that is closed
// When: "/goal ship it" is sent
// Then: nothing is sent, the draft and the file are kept, and the person is told so
#[test]
fn a_refused_command_keeps_its_draft_and_the_pending_files() {
    let mut screen = composer();
    screen
        .shared
        .lock()
        .unwrap()
        .attachment_drafts
        .insert("thr-1".into(), vec![file("a", true, false)]);
    screen.actions.close();
    screen.type_message("/goal ship it");
    screen.press(Key::Enter);

    assert!(screen.commands().is_empty());
    assert_eq!(screen.draft("thr-1"), "/goal ship it");
    let shared = screen.shared.lock().unwrap();
    assert!(!shared.sending.contains("thr-1"));
    assert_eq!(shared.attachment_drafts["thr-1"].len(), 1);
    assert_eq!(shared.status, crate::core_client::QUEUE_FULL);
}

// Given: proj-1's files on this machine and "see @READ" typed, so @README.md is offered
// When: Shift+Enter is pressed
// Then: it reaches the editor: a newline is inserted and the mention is left as typed
#[test]
fn shift_enter_with_the_list_open_inserts_a_newline() {
    let (_root, mut screen) = project_files();
    screen.type_message("see @READ");
    screen.harness.state_mut().conversation.wait_mentions();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("@README.md");

    screen
        .harness
        .key_press_modifiers(egui::Modifiers::SHIFT, Key::Enter);
    screen.harness.run_steps(2);
    assert_eq!(screen.draft("thr-1"), "see @READ\n");
    assert!(screen.commands().is_empty());
}

/// Sets the model catalog the next [`Screen::settle`] of the screen built last answers: the role default model
/// and one provider profile offering `m1` and `m2`.
pub(super) fn offer_models(default: &str) {
    use workbench_protocol::namespaces::settings::{ModelProfileChoice, ProviderKind};
    MODEL_FIXTURE.with_borrow_mut(|fixture| {
        *fixture = (
            default.into(),
            vec![ModelProfileChoice {
                name: "p".into(),
                provider_type: ProviderKind::Anthropic,
                models: vec!["m1".into(), "m2".into()],
                default_model: None,
                effort_levels: Default::default(),
                attributes: Default::default(),
            }],
        );
    });
}

/// Like [`offer_models`], and `m1` offers the effort levels `low` and `high`.
fn offer_models_with_efforts(default: &str) {
    offer_models(default);
    MODEL_FIXTURE.with_borrow_mut(|(_, profiles)| {
        profiles[0].effort_levels =
            [("m1".to_owned(), vec!["low".to_owned(), "high".to_owned()])].into();
    });
}

// Given: the composer of thr-1 with reminders readable, at a normal and a narrow width
// When: it is drawn
// Then: the escalation shield, the role, the model and the reminders icon follow in that
//       order on one row (wrapped in the same order when narrow), and one Reminders
//       control exists
#[test]
fn the_selector_row_orders_shield_role_model_and_reminders() {
    use workbench_protocol::{
        conversation::{ConversationQuery, ConversationReply, ReminderPage, ThreadReminderSummary},
        views::Page,
    };
    for width in [1440.0, 520.0] {
        let mut screen = screen(egui::vec2(width, 900.0));
        let actions = screen.settle();
        let reads: Vec<_> =
            actions
                .into_iter()
                .filter_map(|action| match action {
                    Action::Feature(FeatureAction {
                        feature: FeatureId::Workspace,
                        tag,
                        request:
                            FeatureRequest::Query(Query::Conversation(
                                ConversationQuery::ListReminders(_),
                            )),
                    }) => Some(tag),
                    _ => None,
                })
                .collect();
        let [tag] = reads.as_slice() else {
            panic!("one reminders read for thr-1: {reads:?}");
        };
        screen.shared.lock().unwrap().features.reply(
            FeatureId::Workspace,
            *tag,
            FeatureReply::Query(Ok(QueryReply::Conversation(ConversationReply::Reminders(
                ReminderPage {
                    summary: ThreadReminderSummary {
                        can_schedule: true,
                        ..Default::default()
                    },
                    default_zone: workbench_protocol::conversation::ReminderDefaultZone {
                        name: "UTC".into(),
                        origin: workbench_protocol::conversation::ReminderZoneOrigin::Host,
                    },
                    reminders: Page {
                        items: Vec::new(),
                        next_cursor: None,
                        snapshot_revision: Revision(1),
                    },
                },
            )))),
        );
        screen.harness.run_steps(3);
        let harness = &screen.harness;
        let controls = [
            harness.get_by_label("Sandbox review: unavailable").rect(),
            harness.get_by_label("Role: Worker").rect(),
            harness.get_by_label("fixture/default").rect(),
            harness.get_by_label("Reminders").rect(),
        ];
        for pair in controls.windows(2) {
            let (before, after) = (pair[0], pair[1]);
            let same_row = after.center().y > before.min.y && after.center().y < before.max.y;
            assert!(
                (same_row && before.max.x <= after.min.x) || after.min.y >= before.max.y,
                "width {width}: {before:?} then {after:?}"
            );
        }
        for rect in controls {
            assert!(rect.max.x <= width, "width {width}: {rect:?}");
        }
        if width > 1000.0 {
            let [first, .., last] = controls;
            assert!(
                last.center().y > first.min.y && last.center().y < first.max.y,
                "one row at a normal width: {controls:?}"
            );
        }
    }
}

// Given: the composer of thr-1 at a normal width
// When: it is drawn
// Then: the role button and model button are one row in that order, the input
//       follows that row directly (no row of its own for the model or its note),
//       the note is the model button's hover text
#[test]
fn the_model_button_sits_beside_the_role_button_on_one_row() {
    let mut screen = composer();
    screen.harness.run_steps(2);
    let harness = &screen.harness;
    let role = harness.get_by_label("Role: Worker").rect();
    let model = harness.get_by_label("fixture/default").rect();
    let input = harness.get_by_label("Message").rect();
    assert!(role.max.x <= model.min.x, "{role:?} {model:?}");
    assert!(
        model.center().y > role.min.y && model.center().y < role.max.y,
        "one row: {role:?} {model:?}"
    );
    // A row of the model (or of its note) between the buttons and the input would put
    // the input a button's height lower.
    assert!(
        input.min.y - role.max.y < role.height(),
        "{role:?} {input:?}"
    );
    assert!(
        harness
            .query_by_label_contains("Applies to next message")
            .is_none()
    );
}

// Given: the same composer, with a model name far wider than the button may be
// When: it is drawn at a normal and at a narrow width
// Then: the model button is capped and stays inside the window at either width
#[test]
fn a_long_model_name_is_capped_and_stays_inside_the_window() {
    let long = "a-provider/an-extraordinarily-long-model-name-that-keeps-going-and-going-and-going";
    let width = |size| {
        let mut screen = screen(size);
        offer_models(long);
        screen.settle();
        screen.harness.run_steps(4);
        let harness = &screen.harness;
        let role = harness.get_by_label("Role: Worker").rect();
        let model = harness.get_by_label_contains("a-provider").rect();
        let input = harness.get_by_label("Message").rect();
        assert!(
            model.width() <= crate::panes::core_model_picker::MAX_BUTTON_WIDTH + 1.0,
            "{model:?}"
        );
        assert!(
            role.max.x <= size.x && model.max.x <= size.x,
            "{role:?} {model:?}"
        );
        (role, model, input)
    };
    let (role, model, _) = width(egui::vec2(1440.0, 900.0));
    assert!(model.center().y > role.min.y && model.center().y < role.max.y);
    let (role, model, input) = width(egui::vec2(620.0, 600.0));
    assert!(input.min.y >= role.max.y.max(model.max.y));
}

// Given: a core offering the model m1 of provider p, and thr-1 on the role default
// When: the model button is opened and m1 chosen
// Then: m1 reaches the core as the thread's model choice, and the button is disabled
//       until the core answers
#[test]
fn choosing_a_model_beside_the_role_button_saves_it_for_the_thread() {
    use workbench_protocol::namespaces::workspace::WorkspaceCommand;
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    offer_models("fixture/default");
    screen.settle();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("fixture/default").click();
    screen.harness.run_steps(2);
    screen.press(Key::ArrowDown);
    screen.press(Key::Enter);
    screen.harness.run_steps(2);
    let mut commands = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Feature(FeatureAction {
            request: FeatureRequest::Command(Command::Workspace(command)),
            ..
        }) = action
        {
            commands.push(command);
        }
    }
    let [WorkspaceCommand::SetThreadModelChoice(save)] = commands.as_slice() else {
        panic!("one model choice: {commands:?}");
    };
    assert_eq!(save.thread.as_str(), "thr-1");
    let workbench_protocol::commands::ModelChoice::Explicit(chosen) = &save.choice else {
        panic!("an explicit choice: {:?}", save.choice);
    };
    assert_eq!(
        (chosen.profile.as_str(), chosen.model.as_deref()),
        ("p", Some("m1"))
    );
    // The choice is being saved: the button waits for the core's answer.
    screen.harness.run_steps(2);
    let button = screen.harness.get_by_label("fixture/default");
    assert!(button.accesskit_node().is_disabled());
}

#[test]
fn opening_effort_options_does_not_change_an_existing_threads_choice_or_send() {
    use crate::panes::model_picker::{EFFORT_HEADING, SEARCH_LABEL};
    use workbench_protocol::commands::{ModelChoice, ModelPreference};

    for restored in [false, true] {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        offer_models_with_efforts("fixture/default");
        screen.settle_with(&|_, reply| {
            if restored && let WorkspaceReply::ThreadDetail(detail) = reply {
                detail.model_choice = ModelChoice::Explicit(ModelPreference {
                    profile: "p".into(),
                    model: Some("m1".into()),
                    reasoning_effort: Some("high".into()),
                    daybreak: Default::default(),
                    speed: Default::default(),
                });
            }
        });
        let (button, effort) = if restored {
            ("p / m1 · high", "high:")
        } else {
            ("fixture/default", "Default:")
        };
        screen.harness.get_by_label(button).click();
        screen.harness.run_steps(2);
        if !restored {
            screen.press(Key::ArrowDown);
        }
        screen.press(Key::Enter);
        screen.harness.get_by_label(EFFORT_HEADING);
        screen.harness.get_by_label(effort);
        screen.press(Key::Escape);
        screen.press(Key::Escape);
        assert!(screen.harness.query_by_label(SEARCH_LABEL).is_none());
        screen.harness.get_by_label(button);
        assert!(model_choices_sent(&mut screen).is_empty());

        screen.type_message("hello again");
        screen.press(Key::Enter);
        let sent = screen.commands();
        let [Command::Conversation(ConversationCommand::SendChat(chat))] = sent.as_slice() else {
            panic!("one follow-up expected: {sent:?}");
        };
        assert_eq!(chat.model_preference, None);
    }
}

// Given: thr-1 on a core offering models, while the thread's message is being sent
// When: the composer is drawn
// Then: the model button is disabled
#[test]
fn the_model_button_waits_while_the_thread_is_sending() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    offer_models("fixture/default");
    screen.settle();
    screen.harness.run_steps(2);
    assert!(
        !screen
            .harness
            .get_by_label("fixture/default")
            .accesskit_node()
            .is_disabled()
    );
    screen.shared.lock().unwrap().sending.insert("thr-1".into());
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .get_by_label("fixture/default")
            .accesskit_node()
            .is_disabled()
    );
}

fn set_root_phase(screen: &mut Screen, phase: RunPhase) {
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .get_mut("run-1")
        .unwrap()
        .phase = phase;
    screen.harness.run_steps(2);
}

fn is_disabled(screen: &Screen, label: &str) -> bool {
    screen
        .harness
        .query_all_by_label_contains(label)
        .rfind(|node| {
            node.accesskit_node()
                .label()
                .is_some_and(|text| text.ends_with(label))
        })
        .unwrap()
        .accesskit_node()
        .is_disabled()
}

// Given: thr-1 whose root waits on the person, then the same thread with its root done
// When: the draft is empty, blank and a message
// Then: a working root offers the one button as Stop while the draft is empty or blank and as
//       Queue once it has words, each with its hover words; a finished root offers a Send while
//       the draft has words and Continue while it has none, and neither Stop nor Queue
#[test]
fn send_and_queue_follow_the_draft_and_the_run() {
    let mut screen = composer();
    assert_eq!(screen.harness.query_all_by_label("Stop").count(), 1);
    assert!(!is_disabled(&screen, "Stop"));
    assert!(screen.harness.query_by_label("Queue").is_none());
    assert!(screen.harness.query_by_label("Send").is_none());
    screen.harness.get_by_label("Stop").hover();
    screen.harness.run_steps(6);
    screen
        .harness
        .get_by_label("Stop the run (Esc). Its subagents keep running until stopped separately.");
    screen.type_message("   ");
    assert_eq!(screen.harness.query_all_by_label("Stop").count(), 1);
    screen.shared.lock().unwrap().drafts.clear();
    screen.type_message("follow-up");
    assert!(screen.harness.query_by_label("Stop").is_none());
    assert!(!is_disabled(&screen, "Queue"));
    screen.harness.get_by_label("Queue").hover();
    screen.harness.run_steps(6);
    screen.harness.get_by_label("Queue as a follow-up (Enter)");

    set_root_phase(&mut screen, RunPhase::Done);
    assert!(screen.harness.query_by_label("Queue").is_none());
    assert!(screen.harness.query_by_label("Stop").is_none());
    assert!(!is_disabled(&screen, "Send"));
    screen.shared.lock().unwrap().drafts.clear();
    screen.harness.run_steps(2);
    // With nothing to send, a finished root offers the header's old Continue on the same button.
    assert!(screen.harness.query_by_label("Send").is_none());
    assert!(!is_disabled(&screen, "Continue"));
    screen.type_message("  ");
    assert!(screen.harness.query_by_label("Send").is_none());
    assert!(!is_disabled(&screen, "Continue"));
}

// Given: thr-1 whose root is done, with a draft typed
// When: Esc is pressed
// Then: nothing is sent and the draft stays; Enter on a blank draft sends nothing either
#[test]
fn esc_with_nothing_to_stop_and_enter_on_a_blank_draft_send_nothing() {
    let mut screen = composer();
    set_root_phase(&mut screen, RunPhase::Done);
    screen.type_message("draft");
    screen.press(Key::Escape);
    assert!(screen.commands().is_empty());
    assert_eq!(screen.draft("thr-1"), "draft");

    screen.shared.lock().unwrap().drafts.clear();
    screen.type_message("  ");
    screen.press(Key::Enter);
    assert!(screen.commands().is_empty());
}

// Given: "hi" typed in the focused composer, with an IME composing
// When: Enter is pressed during the preedit, then again after the commit
// Then: the first only belongs to the IME and sends nothing; the second sends the message
#[test]
fn enter_waits_for_the_ime_composition_to_commit() {
    let mut screen = composer();
    set_root_phase(&mut screen, RunPhase::Done);
    screen.type_message("hi");
    screen
        .harness
        .input_mut()
        .events
        .push(egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "あ".into(),
            active_range_chars: None,
        }));
    screen.harness.run_steps(2);
    screen.press(Key::Enter);
    assert!(screen.commands().is_empty());

    screen
        .harness
        .input_mut()
        .events
        .push(egui::Event::Ime(egui::ImeEvent::Commit("あ".into())));
    screen.harness.run_steps(2);
    screen.press(Key::Enter);
    let commands = screen.commands();
    assert!(
        matches!(
            commands.as_slice(),
            [Command::Conversation(ConversationCommand::SendChat(_))]
        ),
        "{commands:?}"
    );
}

// Given: a focused composer
// When: a slash prefix is typed one character at a time, and a space ends the completion
// Then: the draft keeps what was typed and the composer keeps the focus through each step, so the
//       next character still lands in it
#[test]
fn the_composer_keeps_its_focus_while_completions_come_and_go() {
    let mut screen = composer();
    for (typed, draft) in [("/", "/"), ("g", "/g"), ("o", "/go"), (" ", "/go ")] {
        if draft == "/" {
            screen.type_message(typed);
        } else {
            screen.harness.get_by_label("Message").type_text(typed);
            screen.harness.run_steps(2);
        }
        assert_eq!(screen.draft("thr-1"), draft);
        assert!(
            screen
                .harness
                .ctx
                .memory(|memory| memory.focused())
                .is_some(),
            "focus lost after {draft:?}"
        );
    }
}

// Given: "/" typed in the focused composer
// When: a candidate is clicked, and in another try Shift+Tab then Enter are used
// Then: the click fills the draft with that command; Shift+Tab moves the highlight backwards,
//       wrapping to the last candidate, which Enter accepts
#[test]
fn a_clicked_or_shift_tabbed_candidate_fills_the_draft() {
    let mut screen = composer();
    screen.type_message("/");
    screen.harness.get_by_label("/goal <text>").click();
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "/goal ");

    screen.shared.lock().unwrap().drafts.clear();
    screen.harness.run_steps(1);
    screen.type_message("/");
    let mut raw = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        }],
        ..egui::RawInput::default()
    };
    screen.harness.state_mut().raw_input_hook(&mut raw);
    assert!(raw.events.is_empty());
    screen.harness.run_steps(2);
    screen.press(Key::Enter);
    assert_eq!(screen.draft("thr-1"), "/btw ");
}

// Given: a branch of thr-1 that has not had its first message
// When: a message is typed in the branch and sent
// Then: it goes as a chat of the branch's own thread with the role of the conversation it was
//       made from, with no goal and no seed
#[test]
fn an_unsent_branch_sends_its_first_message_as_a_chat() {
    let mut screen = composer();
    let source = {
        let mut shared = screen.shared.lock().unwrap();
        let source = shared
            .cache
            .runs
            .values()
            .find(|run| run.thread.as_str() == "thr-1" && run.parent_run.is_none())
            .expect("thr-1 has a root run")
            .id
            .to_string();
        BRANCH_THREADS.with_borrow_mut(|known| known.insert("thr-branch-f".into()));
        let summary = serde_json::from_value(serde_json::json!({
            "id": "thr-branch-f", "project": "proj-1", "title": "Branch thr-branch-f",
            "state": "idle",
            "branch_origin": {
                "parent_thread": "thr-1",
                "point": {"source_run_id": source, "context_len": "2"},
            },
            "revision": "3", "updated_at": "1793799134000",
        }))
        .unwrap();
        shared.cache.threads.insert("thr-branch-f".into(), summary);
        source
    };
    screen.harness.state_mut().selected = Some(ThreadId::new("thr-branch-f").unwrap());
    screen.harness.run_steps(3);
    screen.type_message("go on");
    screen.press(Key::Enter);
    let commands = screen.commands();
    let [Command::Conversation(ConversationCommand::SendChat(chat))] = commands.as_slice() else {
        panic!("one chat message, got {commands:?} (source run {source})");
    };
    assert_eq!(chat.thread.as_str(), "thr-branch-f");
    assert_eq!(chat.text, "go on");
    assert_eq!(chat.composer_role, ComposerRole::Worker);
    assert_eq!(chat.fork_seed, None);
}

/// Types `glyph` into the composer one character at a time and asserts that, from the
/// first frame after each one, the input's height does not change from frame to frame.
/// `scale_before` is the scale of the first `warmup` characters, `scale` the rest.
/// Returns the distinct heights seen.
fn type_with_stable_height(
    width: f32,
    (scale_before, scale): (f32, f32),
    glyph: &str,
    (warmup, typed): (usize, usize),
) -> std::collections::BTreeSet<i32> {
    let mut screen = screen(egui::vec2(width, 900.0));
    screen.harness.set_pixels_per_point(scale_before);
    screen.settle();
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(8);
    let mut heights = std::collections::BTreeSet::new();
    for count in 1..=typed {
        if count == warmup + 1 {
            screen.harness.set_pixels_per_point(scale);
            screen.harness.run_steps(8);
        }
        screen.harness.get_by_label("Message").type_text(glyph);
        let mut after = Vec::new();
        for _ in 0..8 {
            screen.harness.run_steps(1);
            after.push(screen.harness.get_by_label("Message").rect().height());
        }
        assert!(
            count == 1 || after.windows(2).all(|pair| pair[0] == pair[1]),
            "the input height changes between frames at width {width}, scale {scale_before} \
             then {scale}, after {count} x {glyph:?}: {after:?}"
        );
        heights.insert((after[0] * 100.0) as i32);
    }
    heights
}

// Given: a window at a fractional scale (1.5), where the input's one-row height is not a
//        whole number of pixels, and the cursor in the empty input
// When: characters are typed one at a time until the text wraps, at several window widths
//       (including those where the bar's width would have wrapped a row for one frame)
//       and from the first frame (no earlier measurement of the input is stored)
// Then: after each character the input's height does not change from frame to frame; a
//       row that ends exactly at the right edge does not wrap and unwrap
#[test]
fn the_composer_input_height_is_stable_when_text_reaches_the_right_edge() {
    // 915 and 930 are widths where the row that wraps is one the vertical bar's 6 pt would
    // have narrowed: the third and the 43rd 'a' used to grow the input for a frame.
    for (width, glyph, typed) in [
        (900.0, "a", 45),
        (906.0, "あ", 45),
        (915.0, "a", 8),
        (930.0, "a", 50),
        (2400.0, "a", 90),
    ] {
        let heights = type_with_stable_height(width, (1.5, 1.5), glyph, (0, typed));
        assert!(
            heights.len() >= 2,
            "the text wrapped at width {width}: {heights:?}"
        );
    }
}

// Given: a window whose scale changes from 1.0 to 1.5 after the input has been measured
// When: characters are typed one at a time until the text wraps
// Then: the input's height does not change from frame to frame; the height stored at the
//       old scale does not leave the viewport short of the content at the new one
#[test]
fn the_composer_input_height_is_stable_after_the_scale_changes() {
    let heights = type_with_stable_height(1100.0, (1.0, 1.5), "a", (1, 40));
    assert!(heights.len() >= 2, "the text wrapped: {heights:?}");
}

// Given: a window at scale 1.125, where the cap of 180 pt is 202.5 pixels, so rounding it up
//        to a whole pixel gives 180.44 pt
// When: a draft far taller than the cap is shown
// Then: the viewport (the input's top to the bottom of Send, which sits at the row's bottom)
//       is no taller than the cap, and the draft fills it up to the cap
#[test]
fn the_composer_viewport_stays_within_the_cap_at_a_fractional_scale() {
    use crate::theme::tokens::COMPOSER_MAX_HEIGHT;
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.harness.set_pixels_per_point(1.125);
    screen.settle();
    screen.shared.lock().unwrap().drafts.insert(
        "thr-1".into(),
        crate::core_client::Draft {
            text: "line\n".repeat(80),
            revision: 1,
            ..Default::default()
        },
    );
    screen.harness.run_steps(6);
    let harness = &screen.harness;
    let input = harness.get_by_label("Message").rect();
    let send = harness
        .query_by_label("Queue")
        .or_else(|| harness.query_by_label("Send"))
        .expect("Queue or Send is drawn")
        .rect();
    let viewport = send.max.y - input.min.y;
    // The input's scroll area snaps its top edge to the pixel grid (by up to half a pixel),
    // while Send's bottom is the row's own: the snap is not height.
    let snap = 0.5 / 1.125;
    assert!(
        viewport <= COMPOSER_MAX_HEIGHT + snap,
        "the viewport is {viewport} pt, over the cap of {COMPOSER_MAX_HEIGHT}: {input:?} {send:?}"
    );
    assert!(
        viewport > COMPOSER_MAX_HEIGHT - 1.0,
        "the draft fills the viewport up to the cap: {viewport}"
    );
}

/// The thread model choices the screen sent to the core since the last call; it sent no other
/// command (a role, a message).
pub(super) fn model_choices_sent(
    screen: &mut Screen,
) -> Vec<workbench_protocol::commands::ModelChoice> {
    use workbench_protocol::namespaces::workspace::WorkspaceCommand;
    let mut choices = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        assert!(
            !matches!(action, Action::Command { .. }),
            "nothing but the model choice"
        );
        if let Action::Feature(FeatureAction {
            request:
                FeatureRequest::Command(Command::Workspace(WorkspaceCommand::SetThreadModelChoice(
                    save,
                ))),
            ..
        }) = action
        {
            choices.push(save.choice);
        }
    }
    choices
}

// Given: a core whose profile `p` sends the fast tier (no catalog), and thr-1 on the role default
// When: m2 is picked and its options opened; Fast is switched on and Esc pressed; then picked
//       again, Fast switched on and Apply pressed
// Then: Esc sends nothing; Apply sends m2 with fast as the thread's explicit choice (what the
//       next input runs with), and neither the role nor anything else is sent
#[test]
fn a_speed_chosen_in_the_picker_is_saved_for_the_next_input_only_on_apply() {
    use crate::panes::model_picker::{APPLY_LABEL, OPTIONS_HEADING, SEARCH_LABEL};
    use egui::accesskit::Role;
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    offer_models("fixture/default");
    MODEL_FIXTURE.with_borrow_mut(|(_, profiles)| {
        profiles[0].attributes = workbench_protocol::model_attributes::AttributeReach {
            fast: true,
            catalog: false,
            fast_not_enabled: false,
        };
    });
    screen.settle();
    screen.harness.run_steps(2);
    let pick = |screen: &mut Screen| {
        screen.harness.get_by_label("fixture/default").click();
        screen.harness.run_steps(2);
        screen.harness.get_by_label(SEARCH_LABEL);
        screen.press(Key::ArrowDown);
        screen.press(Key::ArrowDown);
        screen.press(Key::Enter);
        screen.harness.run_steps(2);
        screen.harness.get_by_label(OPTIONS_HEADING);
        screen
            .harness
            .get_by_role_and_label(Role::CheckBox, "Fast")
            .click();
        screen.harness.run_steps(2);
    };
    pick(&mut screen);
    screen.press(Key::Escape);
    screen.harness.run_steps(2);
    screen.press(Key::Escape);
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label(SEARCH_LABEL).is_none());
    assert!(
        model_choices_sent(&mut screen).is_empty(),
        "Esc sends nothing"
    );
    assert!(screen.commands().is_empty());

    pick(&mut screen);
    screen.harness.get_by_label(APPLY_LABEL).click();
    screen.harness.run_steps(2);
    let sent = model_choices_sent(&mut screen);
    let [workbench_protocol::commands::ModelChoice::Explicit(chosen)] = sent.as_slice() else {
        panic!("one explicit choice: {sent:?}");
    };
    assert_eq!(
        (
            chosen.profile.as_str(),
            chosen.model.as_deref(),
            chosen.speed
        ),
        (
            "p",
            Some("m2"),
            workbench_protocol::model_attributes::ModelSpeed::Fast
        )
    );
    assert!(chosen.daybreak.is_default() && chosen.reasoning_effort.is_none());
    screen.harness.get_by_label("Role: Worker");
}

/// Whether the screen asked the core, since the last call, to read the credential status or
/// the providers again (the settings feature settling the credentials of a model list).
fn credentials_read(screen: &mut Screen) -> bool {
    use workbench_protocol::namespaces::auth::{AuthCommand, AuthQuery};
    let mut read = false;
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Feature(FeatureAction { request, .. }) = action {
            read |= matches!(
                request,
                FeatureRequest::Command(Command::Auth(AuthCommand::RefreshCredentials(_)))
                    | FeatureRequest::Query(workbench_protocol::queries::Query::Auth(
                        AuthQuery::GetCredentialStatus {}
                    ))
            );
        }
    }
    read
}

// Given: a core whose profile `p` has a model catalog, the settings never opened
// When: the composer is drawn, then its model picker is opened
// Then: nothing is read for the model lists until the picker opens; opening it starts the
//       credential sync that the model list read waits for
#[test]
fn opening_the_model_picker_starts_reading_the_model_lists() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    offer_models("fixture/default");
    MODEL_FIXTURE.with_borrow_mut(|(_, profiles)| {
        profiles[0].attributes = workbench_protocol::model_attributes::AttributeReach {
            fast: true,
            catalog: true,
            fast_not_enabled: false,
        };
    });
    screen.settle();
    screen.harness.run_steps(4);
    assert!(
        !credentials_read(&mut screen),
        "nothing before the picker opens"
    );
    screen.harness.get_by_label("fixture/default").click();
    screen.harness.run_steps(4);
    assert!(credentials_read(&mut screen));
}

/// Opens the composer's model picker with 60 models in a window of `size`.
fn screen_with_open_picker(size: egui::Vec2) -> Screen {
    use crate::panes::model_picker::SEARCH_LABEL;
    let mut screen = screen(size);
    offer_models("fixture/default");
    MODEL_FIXTURE.with_borrow_mut(|(_, profiles)| {
        profiles[0].models = (0..60).map(|n| format!("model-{n:02}")).collect();
    });
    screen.settle();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("fixture/default").click();
    screen.harness.run_steps(8);
    screen.harness.get_by_label(SEARCH_LABEL);
    screen
}

/// What the picker of a window shows once its list was moved to the last model with the arrow
/// keys (Up from the top wraps to the end; from the end, Down wraps to the top and Up returns).
struct PickerView {
    modal: egui::Rect,
    content: egui::Rect,
    search: egui::Rect,
    last: egui::Rect,
}

fn picker_view(screen: &mut Screen, at_end: bool) -> PickerView {
    use crate::panes::model_picker::SEARCH_LABEL;
    if at_end {
        screen.press(Key::ArrowDown);
    }
    screen.press(Key::ArrowUp);
    screen.harness.run_steps(8);
    PickerView {
        modal: screen
            .harness
            .ctx
            .memory(|memory| memory.area_rect(egui::Id::unique("model-picker")))
            .expect("the picker is open"),
        content: screen.harness.ctx.content_rect(),
        search: screen.harness.get_by_label(SEARCH_LABEL).rect(),
        last: screen.harness.get_by_label_contains("model-59").rect(),
    }
}

impl PickerView {
    /// A pixel of rounding is allowed.
    fn inside_the_window(&self) -> bool {
        self.content.expand(1.0).contains_rect(self.modal)
    }

    fn list_height(&self) -> f32 {
        self.last.max.y - self.search.max.y
    }
}

// Given: more models than fit, in the smallest window, a much taller one, and a window as short
//        as the smallest one shown 180% larger
// When: the composer's model picker is opened and its last model is brought into view
// Then: the list takes more of the taller window; in every window the modal stays inside it,
//       and in the short one the last model is whole inside it and a click on it chooses it
#[test]
fn the_model_list_is_taller_in_a_taller_window_and_stays_reachable_in_a_short_one() {
    let mut small = screen_with_open_picker(egui::vec2(960.0, 600.0));
    let small_view = picker_view(&mut small, false);
    small.capture("model-picker-960x600");
    let mut tall = screen_with_open_picker(egui::vec2(1440.0, 1300.0));
    let tall_view = picker_view(&mut tall, false);
    tall.capture("model-picker-1440x1300");
    let mut short = screen_with_open_picker(egui::vec2(960.0, 333.0));
    let short_view = picker_view(&mut short, false);
    short.capture("model-picker-960x333");

    for (view, name) in [
        (&small_view, "small"),
        (&tall_view, "tall"),
        (&short_view, "short"),
    ] {
        assert!(
            view.inside_the_window(),
            "{name}: {:?} in {:?}",
            view.modal,
            view.content
        );
        assert!(
            view.content.contains_rect(view.last),
            "{name}: the last model {:?} is whole inside the window {:?}",
            view.last,
            view.content
        );
    }
    assert!(
        small_view.list_height() >= crate::panes::model_picker::PICKER_LIST_MIN_HEIGHT - 40.0,
        "{}",
        small_view.list_height()
    );
    assert!(
        tall_view.list_height() > small_view.list_height() + 200.0,
        "small {}, tall {}",
        small_view.list_height(),
        tall_view.list_height()
    );
    assert!(short_view.list_height() < small_view.list_height());

    // The click reaches the last model of the short window.
    short.harness.get_by_label_contains("model-59").click();
    short.harness.run_steps(4);
    let sent = model_choices_sent(&mut short);
    let [workbench_protocol::commands::ModelChoice::Explicit(chosen)] = sent.as_slice() else {
        panic!("one model choice was expected: {sent:?}");
    };
    assert!(format!("{chosen:?}").contains("model-59"), "{chosen:?}");
}

// Given: a picker kept open while the window is made tall, short and tall again
// When: the list is moved to its end each time
// Then: the list is as tall as the window allows each time, and the modal stays inside it
#[test]
fn the_open_model_list_follows_the_window_as_it_is_resized() {
    let mut screen = screen_with_open_picker(egui::vec2(1440.0, 1300.0));
    let tall = picker_view(&mut screen, false);
    screen.harness.set_size(egui::vec2(960.0, 333.0));
    screen.harness.run_steps(8);
    let short = picker_view(&mut screen, true);
    screen.harness.set_size(egui::vec2(1440.0, 1300.0));
    screen.harness.run_steps(8);
    let tall_again = picker_view(&mut screen, true);
    for view in [&tall, &short, &tall_again] {
        assert!(
            view.inside_the_window(),
            "{:?} in {:?}",
            view.modal,
            view.content
        );
        assert!(view.content.contains_rect(view.last), "{:?}", view.last);
    }
    assert!(short.list_height() < tall.list_height() - 200.0);
    assert!(tall_again.list_height() > short.list_height() + 200.0);
}

// The sandbox review of a thread: the shield, its dialog and the notice of a carried Yolo.

use workbench_protocol::namespaces::settings::{SandboxEscalationFeature, SandboxEscalationMode};
use workbench_protocol::namespaces::workspace::{
    SetThreadSandboxReview, ThreadReviewOrigin, ThreadSandboxReview, WorkspaceCommand,
};

pub(super) fn review_value(mode: SandboxEscalationMode) -> SandboxEscalationFeature {
    SandboxEscalationFeature {
        mode,
        escalate_to_user_on_deny: false,
    }
}

/// What the core says the running global setting is, as the settings read answers it.
pub(super) fn answer_global_review(screen: &mut Screen, mode: SandboxEscalationMode) {
    use workbench_protocol::namespaces::settings::{SettingsQuery, SettingsReply};
    let mut values = super::features::values(false);
    values.sandbox_escalation = review_value(mode);
    let view = super::features::view('a', values, &[]);
    let reads: Vec<_> = screen
        .settle()
        .into_iter()
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Settings,
                tag,
                request:
                    FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {})),
            }) => Some(tag),
            _ => None,
        })
        .collect();
    assert_eq!(reads.len(), 1, "one read of the global setting");
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Settings,
        reads[0],
        FeatureReply::Query(Ok(workbench_protocol::queries::QueryReply::Settings(
            SettingsReply::FeatureSettings(Box::new(view)),
        ))),
    );
    screen.settle();
    screen.harness.run_steps(2);
}

/// A window on thr-1 that holds `own` as its sandbox review, with `global` running.
pub(super) fn review_screen(
    size: egui::Vec2,
    global: SandboxEscalationMode,
    own: Option<(SandboxEscalationMode, ThreadReviewOrigin)>,
) -> Screen {
    THREAD_REVIEWS.with_borrow_mut(|reviews| {
        reviews.clear();
        if let Some((mode, origin)) = own {
            reviews.insert(
                "thr-1".into(),
                ThreadSandboxReview {
                    value: review_value(mode),
                    origin,
                },
            );
        }
    });
    NEW_THREAD_DEFAULT.with_borrow_mut(|default| *default = None);
    let mut screen = screen(size);
    answer_global_review(&mut screen, global);
    screen
}

/// The thread's review the screen asked the core to set since the last call.
pub(super) fn review_sets(screen: &mut Screen) -> Vec<SetThreadSandboxReview> {
    // Not settled: the command is left unanswered, as a core that has not replied yet.
    screen.harness.run_steps(3);
    std::iter::from_fn(|| screen.actions.try_recv().ok())
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                request:
                    FeatureRequest::Command(Command::Workspace(
                        WorkspaceCommand::SetThreadSandboxReview(set),
                    )),
                ..
            }) => Some(set),
            _ => None,
        })
        .collect()
}

const FOLLOW: &str = "Follow the global setting and clear the next thread's default";
const YOLO_NOTICE: &str = "Warning: starts in Yolo";

fn open_shield(screen: &mut Screen, label: &str) {
    screen.harness.get_by_label(label).click();
    screen.harness.run_steps(3);
}

fn follow_is_enabled(screen: &Screen) -> bool {
    !screen
        .harness
        .get_by_label(FOLLOW)
        .accesskit_node()
        .is_disabled()
}

// Given: thr-1 follows a global Auto, then holds its own Deny, then holds a copy of Yolo carried
//        over when it was created; each at a usual and at a narrow width
// When: its shield is read and its dialog opened
// Then: each state says where its value comes from, "Follow the global setting" is reachable and
//       enabled only when the thread holds a setting, nothing is sent by looking, the shield never
//       carries a "Carried over" tag, and a carried Yolo is not warned of above the input
#[test]
fn the_shield_dialog_tells_following_own_and_carried_over_apart() {
    use SandboxEscalationMode::{Auto, Off, Yolo};
    use ThreadReviewOrigin::{Explicit, Inherited};
    for (width, tag) in [(1440.0, "wide"), (520.0, "narrow")] {
        let size = egui::vec2(width, 900.0);

        let mut screen = review_screen(size, Auto, None);
        assert!(
            screen
                .harness
                .query_by_label_contains(YOLO_NOTICE)
                .is_none()
        );
        open_shield(
            &mut screen,
            "Sandbox review: Auto, follows the global setting",
        );
        screen
            .harness
            .get_by_label("This thread follows the global setting.");
        crate::theme::widgets::assert_standard_modal(
            screen.harness.output(),
            screen.harness.ctx.content_rect(),
        );
        screen.harness.get_by_label("Global setting: Auto");
        assert!(!follow_is_enabled(&screen), "nothing to give up");
        screen.capture(&format!("shield-follows-{tag}"));
        assert!(
            review_sets(&mut screen).is_empty(),
            "looking changes nothing"
        );

        let mut screen = review_screen(size, Auto, Some((Off, Explicit)));
        open_shield(
            &mut screen,
            "Sandbox review: Deny, own setting for this thread",
        );
        screen
            .harness
            .get_by_label("This thread has its own setting.");
        assert!(follow_is_enabled(&screen));
        screen.capture(&format!("shield-own-{tag}"));
        screen.harness.key_press(Key::Escape);
        screen.harness.run_steps(3);
        assert!(
            screen
                .harness
                .query_by_label("This thread has its own setting.")
                .is_none()
        );
        assert!(review_sets(&mut screen).is_empty());

        let mut screen = review_screen(size, Auto, Some((Yolo, Inherited)));
        assert!(
            screen
                .harness
                .query_by_label_contains(YOLO_NOTICE)
                .is_none(),
            "the warning is the shield's and the dialog's, not a line above the input"
        );
        assert!(
            screen
                .harness
                .query_by_label_contains("Carried over")
                .is_none(),
            "the shield and the row carry no tag"
        );
        open_shield(
            &mut screen,
            "Sandbox review: Yolo, own setting for this thread",
        );
        screen
            .harness
            .get_by_label("Carried over when this thread was created.");
        assert!(follow_is_enabled(&screen));
        screen.capture(&format!("shield-carried-{tag}"));
        assert!(review_sets(&mut screen).is_empty());
    }
}

// Given: thr-1 following a global Auto, with the dialog open
// When: Auto is chosen (what it already follows), then, on a thread holding Deny of its own,
//       Deny again, Yolo, and "Follow the global setting"
// Then: choosing the value already followed still pins the thread, and so does choosing what the
//       thread already holds (it also becomes the project's next default, which another thread
//       may have changed: the core settles that a no-op changes nothing), and Reset sends no
//       value; each request quotes the revision the dialog was read at
#[test]
fn a_choice_in_the_dialog_pins_or_releases_this_thread_only() {
    use SandboxEscalationMode::{Auto, Off, Yolo};
    use ThreadReviewOrigin::Explicit;
    let size = egui::vec2(1440.0, 900.0);
    let mut screen = review_screen(size, Auto, None);
    open_shield(
        &mut screen,
        "Sandbox review: Auto, follows the global setting",
    );
    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::RadioButton,
            "Auto \u{2014} Review purpose and safety",
        )
        .click();
    let sets = review_sets(&mut screen);
    let [set] = sets.as_slice() else {
        panic!("one pin was expected: {sets:?}");
    };
    assert_eq!(
        (set.thread.as_str(), set.value, set.expected_revision),
        (
            "thr-1",
            Some(review_value(Auto)),
            workbench_protocol::wire::Revision(3)
        )
    );

    // Another thread made Yolo the project's next default meanwhile; this thread's Deny,
    // chosen again, is what the next thread starts with once more.
    let mut screen = review_screen(size, Auto, Some((Off, Explicit)));
    NEW_THREAD_DEFAULT.with_borrow_mut(|default| *default = Some(review_value(Yolo)));
    open_shield(
        &mut screen,
        "Sandbox review: Deny, own setting for this thread",
    );
    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::RadioButton,
            "Deny \u{2014} Block calls that need escalation",
        )
        .click();
    let sets = review_sets(&mut screen);
    let [set] = sets.as_slice() else {
        panic!("choosing the held Deny again is still said: {sets:?}");
    };
    assert_eq!(set.value, Some(review_value(Off)));

    let mut screen = review_screen(size, Auto, Some((Off, Explicit)));
    open_shield(
        &mut screen,
        "Sandbox review: Deny, own setting for this thread",
    );
    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::RadioButton,
            "Yolo \u{2014} No review or confirmation",
        )
        .click();
    let sets = review_sets(&mut screen);
    let [set] = sets.as_slice() else {
        panic!("one choice was expected: {sets:?}");
    };
    assert_eq!(set.value, Some(review_value(Yolo)));
    // While that waits for the core the dialog does not take another choice.
    assert!(!follow_is_enabled(&screen));

    let mut screen = review_screen(size, Auto, Some((Off, Explicit)));
    open_shield(
        &mut screen,
        "Sandbox review: Deny, own setting for this thread",
    );
    screen.harness.get_by_label(FOLLOW).click();
    let sets = review_sets(&mut screen);
    let [set] = sets.as_slice() else {
        panic!("one reset was expected: {sets:?}");
    };
    assert_eq!(set.value, None);
}

// Given: the focused composer, with the cut on screen being replaced and not
// When: a file is dropped on it
// Then: while it is replaced the file is not taken to be read and uploaded later: nothing is
//       counted as arriving and the person is told it was not sent; otherwise it is taken
#[test]
fn a_file_dropped_while_the_cut_is_replaced_is_not_taken() {
    for replacing in [true, false] {
        let mut screen = composer();
        screen.harness.get_by_label("Message").focus();
        screen.harness.run_steps(2);
        if replacing {
            screen
                .shared
                .lock()
                .unwrap()
                .begin_resync_at(web_time::Instant::now());
        }
        let mut raw = egui::RawInput {
            dropped_files: vec![Arc::new(DroppedPath("/tmp/a.png".into()))],
            ..egui::RawInput::default()
        };
        screen.harness.state_mut().raw_input_hook(&mut raw);
        screen.harness.run_steps(2);
        let shared = screen.shared.lock().unwrap();
        let said = shared.status == crate::core_client::NOT_SENT_SYNCING;
        assert_eq!(said, replacing, "replacing: {replacing}");
        if replacing {
            assert!(
                shared
                    .loading_attachments
                    .get("thr-1")
                    .is_none_or(|count| *count == 0)
            );
        }
    }
}

// Given: a repaint scheduled for what the model is writing, and the composer focused
// When: a key is typed
// Then: the first frame after it shows the key and the preview the schedule is for
#[test]
fn a_key_is_drawn_in_the_first_frame_while_a_live_repaint_is_scheduled() {
    use std::time::Duration;
    use workbench_protocol::events::{EventEnvelope, UiEvent};
    use workbench_protocol::ids::SubscriptionId;
    use workbench_protocol::namespaces::ConversationEvent;

    const SO_FAR: &str = "the reply the model is writing";
    let mut screen = composer();
    let cursor = |sequence| EventCursor {
        core_epoch: InstanceEpoch(7),
        sequence: Sequence(sequence),
    };
    screen.shared.lock().unwrap().cache.at(cursor(10));
    screen.harness.get_by_label("Message").focus();
    screen.harness.run();

    let asked = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let scheduled = Arc::new(Mutex::new(Vec::<Duration>::new()));
    let sink = asked.clone();
    screen
        .harness
        .ctx
        .set_repaint_observer(move |info| sink.lock().unwrap().push(info.delay));
    let sink = scheduled.clone();
    screen
        .harness
        .ctx
        .set_request_repaint_callback(move |info| sink.lock().unwrap().push(info.delay));
    let preview = serde_json::from_value(json!({"text": SO_FAR})).unwrap();
    let event = EventEnvelope {
        subscription_id: SubscriptionId::new("s").unwrap(),
        cursor: cursor(11),
        caused_by_request_id: None,
        event: UiEvent::Conversation(ConversationEvent::ComposingChanged {
            thread: ThreadId::new("thr-1").unwrap(),
            run: RunId::new("run-1").unwrap(),
            preview: Some(preview),
        }),
    };

    super::super::connection::apply_received_for_test(
        &screen.shared,
        &screen.harness.ctx,
        vec![event],
    );

    assert_eq!(
        *asked.lock().unwrap(),
        [super::super::connection::LIVE_REPAINT]
    );
    assert_eq!(
        *scheduled.lock().unwrap(),
        [super::super::connection::LIVE_REPAINT],
        "the schedule is the earliest repaint asked for: nothing is drawn at once"
    );
    screen.harness.get_by_label("Message").type_text("x");
    screen.harness.step();
    assert_eq!(screen.draft("thr-1"), "x");
    screen.harness.get_by_label_contains(SO_FAR);
}

// Given: thr-1 whose run works, and a follow-up queued with Enter
// When: the core accepts it, so that the draft is empty and Queue has turned into Stop
// Then: Stop is off for a moment, so that the second press of a double tap cannot stop the run;
//       once the moment has passed it is on, and a press sends one StopChat
#[test]
fn the_button_stays_off_for_a_moment_after_a_send() {
    let mut screen = composer();
    screen.type_message("follow-up");
    screen.harness.get_by_label("Queue");
    screen.press(Key::Enter);
    screen.accept("thr-1");
    assert!(screen.harness.query_by_label("Queue").is_none());
    assert!(is_disabled(&screen, "Stop"));

    // The frames of the harness advance egui's time without waiting for it.
    screen.harness.run_steps(8);
    assert!(!is_disabled(&screen, "Stop"));
    screen.harness.get_by_label("Stop").click();
    let sent = screen.commands();
    assert!(
        matches!(
            sent.as_slice(),
            [
                Command::Conversation(ConversationCommand::SendChat(_)),
                Command::Execution(ExecutionCommand::StopChat(_))
            ]
        ),
        "{sent:?}"
    );
}

// Given: thr-1 whose run works, with words typed in the composer
// When: Stop run is chosen in the conversation's More menu
// Then: one StopChat for the run reaches the core and the draft is as it was
#[test]
fn the_more_menu_stops_the_run_and_keeps_the_draft() {
    let mut screen = composer();
    screen.type_message("keep these words");
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Stop run").click();
    let commands = screen.commands();
    assert!(
        matches!(
            commands.as_slice(),
            [Command::Execution(ExecutionCommand::StopChat(target))]
                if target.thread.as_str() == "thr-1"
                    && target.expected_root.as_str() == "run-1"
                    && target.expected == workbench_protocol::commands::ObservedStop::RootOnly
        ),
        "{commands:?}"
    );
    assert_eq!(screen.draft("thr-1"), "keep these words");
}

/// A root that an automatic wake restarted and that failed again, as the core reports it.
mod auto_restart {
    use workbench_protocol::commands::ObservedStop;

    use super::*;

    const EXECUTION: &str = "exec-1";

    /// thr-1 whose root failed; `marked` says the core reports an automatic restart.
    fn failed(marked: bool) -> Screen {
        let mut screen = composer();
        set_failed(&mut screen, marked.then_some(EXECUTION));
        // The role changed (Stop of a working root, then of a failed one): the button is off for a moment.
        screen.harness.run_steps(8);
        screen
    }

    fn set_failed(screen: &mut Screen, execution: Option<&str>) {
        {
            let mut shared = screen.shared.lock().unwrap();
            // Nothing waits on the person, so that the strip says what the root did.
            shared.cache.approvals.clear();
            shared.cache.questions.clear();
            shared.cache.threads.get_mut("thr-1").unwrap().state =
                workbench_protocol::views::ThreadState::Idle;
            let run = shared.cache.runs.get_mut("run-1").unwrap();
            run.phase = RunPhase::Failed;
            run.automatic_wake_failure = execution.map(|id| RunId::new(id).unwrap());
        }
        screen.harness.run_steps(2);
    }

    /// A press and a release of the pointer on `label`, then two frames: the button is still off
    /// for the moment a press switches it off (a click of the harness runs until it is on again).
    fn tap(screen: &mut Screen, label: &str) {
        let at = screen.harness.get_by_label(label).rect().center();
        screen.harness.event(egui::Event::PointerMoved(at));
        screen.harness.run_steps(1);
        for pressed in [true, false] {
            screen.harness.event(egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            screen.harness.run_steps(1);
        }
        // The frame that took the click switched the button off after it was drawn.
        screen.harness.run_steps(1);
    }

    fn the_stop(execution: &str) -> ObservedStop {
        ObservedStop::AutomaticWakeFailure {
            execution: RunId::new(execution).unwrap(),
        }
    }

    // Given: thr-1 whose root failed after an automatic restart, and one whose root failed plainly
    // Then: the strip says "Failed · restarted automatically" only for the first; the round
    //       button is Stop (no tooltip word of Esc) for the first and Continue for the second;
    //       the header has no Continue, and no second Stop button appears
    #[test]
    fn the_mark_and_the_buttons_follow_what_the_core_reports() {
        let mut screen = failed(true);
        screen
            .harness
            .get_by_label("Failed · restarted automatically");
        assert_eq!(screen.harness.query_all_by_label("Stop").count(), 1);
        assert!(screen.harness.query_by_label("Continue").is_none());
        screen.harness.get_by_label("Stop").hover();
        screen.harness.run_steps(6);
        screen.harness.get_by_label(
            "Stop the run so it is not restarted automatically. Its subagents keep running until stopped separately.",
        );

        let screen = failed(false);
        assert!(screen.harness.query_all_by_label("Failed").count() > 0);
        assert!(
            screen
                .harness
                .query_by_label("Failed · restarted automatically")
                .is_none()
        );
        assert!(screen.harness.query_by_label("Stop").is_none());
        assert_eq!(screen.harness.query_all_by_label("Continue").count(), 1);
    }

    // Given: the root failed after an automatic restart
    // When: the round button is pressed
    // Then: one StopChat names the thread, the root and the execution shown; the button is off for
    //       a moment, so that a second press of a double tap adds nothing
    #[test]
    fn the_round_button_stops_what_is_shown_once() {
        let mut screen = failed(true);
        tap(&mut screen, "Stop");
        assert!(is_disabled(&screen, "Stop"));
        tap(&mut screen, "Stop");
        let commands = screen.commands();
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Execution(ExecutionCommand::StopChat(target))]
                    if target.thread.as_str() == "thr-1"
                        && target.expected_root.as_str() == "run-1"
                        && target.expected == the_stop(EXECUTION)
            ),
            "{commands:?}"
        );
    }

    // Given: the root failed after an automatic restart, the composer focused
    // When: Esc is pressed; then the More menu's Stop run
    // Then: Esc sends nothing; Stop run sends the same StopChat as the round button
    #[test]
    fn escape_does_not_stop_it_but_the_more_menu_does() {
        let mut screen = failed(true);
        screen.type_message("draft");
        screen.press(Key::Escape);
        assert!(screen.commands().is_empty());
        screen.shared.lock().unwrap().drafts.clear();
        screen.harness.get_by_label("More").click();
        screen.harness.run_steps(3);
        screen.harness.get_by_label("Stop run").click();
        let commands = screen.commands();
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Execution(ExecutionCommand::StopChat(target))]
                    if target.expected == the_stop(EXECUTION)
            ),
            "{commands:?}"
        );
    }

    // Given: the root failed plainly
    // When: the round button is pressed
    // Then: the ContinueChat the header's Continue sent goes out, once
    #[test]
    fn the_round_button_continues_a_plain_failure() {
        let mut screen = failed(false);
        tap(&mut screen, "Continue");
        assert!(is_disabled(&screen, "Continue"));
        let commands = screen.commands();
        let [Command::Conversation(ConversationCommand::ContinueChat(chat))] = commands.as_slice()
        else {
            panic!("one continuation: {commands:?}");
        };
        assert_eq!(
            (chat.project.as_str(), chat.thread.as_str()),
            ("proj-1", "thr-1")
        );
        assert_eq!(chat.model_preference, None);
    }

    // Given: Stop shown for an automatic restart
    // When: the mark goes (the core cleared it) so that the button becomes Continue, and when a
    //       draft appears and goes
    // Then: the change of role is off for a moment; the change by the draft is not
    #[test]
    fn a_change_of_role_locks_the_button_and_a_draft_does_not() {
        let mut screen = failed(true);
        assert!(!is_disabled(&screen, "Stop"));
        set_failed(&mut screen, None);
        assert!(is_disabled(&screen, "Continue"));
        screen.harness.run_steps(8);
        assert!(!is_disabled(&screen, "Continue"));
        screen.type_message("words");
        assert!(!is_disabled(&screen, "Send"));
        screen.shared.lock().unwrap().drafts.clear();
        screen.harness.run_steps(2);
        assert!(!is_disabled(&screen, "Continue"));
    }

    // Given: the pointer went down on Stop of an automatic restart
    // When: what is shown changes (the run works again, or another execution failed) before the
    //       pointer is released
    // Then: the release is no click: nothing is sent; pressing what is shown now sends it
    #[test]
    fn a_press_that_began_on_another_target_is_not_a_click() {
        for after in [None, Some("exec-2")] {
            let mut screen = failed(true);
            let at = screen.harness.get_by_label("Stop").rect().center();
            screen.harness.event(egui::Event::PointerMoved(at));
            screen.harness.run_steps(2);
            screen.harness.event(egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            screen.harness.run_steps(1);
            match after {
                Some(execution) => set_failed(&mut screen, Some(execution)),
                None => {
                    let mut shared = screen.shared.lock().unwrap();
                    let run = shared.cache.runs.get_mut("run-1").unwrap();
                    run.phase = RunPhase::Running;
                    run.automatic_wake_failure = None;
                    drop(shared);
                    screen.harness.run_steps(2);
                }
            }
            screen.harness.event(egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
            screen.harness.run_steps(2);
            assert!(screen.commands().is_empty(), "after {after:?}");
        }
    }

    // Given: Stop run of the More menu, drawn for an automatic restart
    // When: the pointer went down on it, then what is shown changed to a working root, then it was released
    // Then: nothing is sent
    #[test]
    fn the_more_menu_item_is_bound_to_what_it_was_drawn_for() {
        let mut screen = failed(true);
        screen.harness.get_by_label("More").click();
        screen.harness.run_steps(3);
        let at = screen.harness.get_by_label("Stop run").rect().center();
        screen.harness.event(egui::Event::PointerMoved(at));
        screen.harness.run_steps(2);
        screen.harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        screen.harness.run_steps(1);
        {
            let mut shared = screen.shared.lock().unwrap();
            let run = shared.cache.runs.get_mut("run-1").unwrap();
            run.phase = RunPhase::Running;
            run.automatic_wake_failure = None;
        }
        screen.harness.run_steps(2);
        screen.harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        screen.harness.run_steps(2);
        assert!(screen.commands().is_empty());
    }
}

// Given: the desktop composer with an empty draft
// Then: it is one tight block: the selectors are ghosts 20 high, the input is one line, the
//       attach circle is 24 and the button 28, with 2 between the rows; the input and the button
//       share their middle
#[test]
fn the_desktop_composer_is_compact() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let harness = &screen.harness;
    let role = harness.get_by_label("Role: Worker").rect();
    let input = harness.get_by_label("Message").rect();
    let attach = harness.get_by_label("Attach files").rect();
    let send = harness
        .query_by_label("Queue")
        .or_else(|| harness.query_by_label("Send"))
        .or_else(|| harness.query_by_label("Continue"))
        .or_else(|| harness.query_by_label("Stop"))
        .expect("the one button is drawn")
        .rect();
    assert!((role.height() - 20.0).abs() < 0.5, "{role:?}");
    assert_eq!(send.size(), egui::vec2(28.0, 28.0));
    assert_eq!(attach.width(), 24.0);
    assert!(input.height() < 28.0, "one line: {input:?}");
    assert!(
        (input.center().y - send.center().y).abs() < 1.0
            && (attach.center().y - send.center().y).abs() < 1.0,
        "{attach:?} {input:?} {send:?}"
    );
    assert!(
        (send.min.y - role.max.y - 2.0).abs() < 0.5,
        "2 between the rows: {role:?} {send:?}"
    );
    screen.capture("desktop-composer");
}
