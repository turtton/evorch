//! The new-conversation screen: opened by the plus button without asking the core for
//! anything, one unsent draft per project that comes back, and the thread made only by its
//! first message.
use egui::Key;
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::commands::{Command, ComposerRole};
use workbench_protocol::namespaces::ConversationCommand;

use super::super::connection::click_support::{Answer, apply, deliver_action};
use super::history_refresh::replace_with_snapshot;
use super::*;
use crate::panes::model_picker::{APPLY_LABEL, EFFORT_HEADING, SEARCH_LABEL};
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::RunId;
use workbench_protocol::namespaces::{ExecutionEvent, WorkspaceEvent};

const HEADING: &str = "What should we do in evorch?";
const ROUTED_MODEL: &str = "fixture/default";

impl Screen {
    pub(super) fn open_new_conversation(&mut self, project: &str) -> Vec<Action> {
        self.harness
            .get_by_label(&format!("New thread in {project}"))
            .click();
        let actions = self.settle();
        self.harness.run_steps(2);
        actions
    }

    pub(super) fn select_thread(&mut self, title: &str) {
        self.harness.get_by_label(title).click();
        self.settle();
        self.harness.run_steps(2);
    }

    pub(super) fn type_in_composer(&mut self, text: &str) {
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness.get_by_label("Message").type_text(text);
        self.harness.run_steps(2);
    }

    pub(super) fn new_thread_of(&self, project: &str) -> String {
        let shared = self.shared.lock().unwrap();
        shared.new_conversations[&ProjectId::new(project).unwrap()].to_string()
    }

    fn draft_of(&self, thread: &str) -> String {
        let shared = self.shared.lock().unwrap();
        shared
            .drafts
            .get(thread)
            .map_or_else(String::new, |draft| draft.text.clone())
    }

    fn open_effort_options(&mut self, button: &str, automatic: bool) {
        self.harness.get_by_label(button).click();
        self.harness.run_steps(2);
        self.harness.get_by_label(SEARCH_LABEL);
        if automatic {
            self.press(Key::ArrowDown);
        }
        self.press(Key::Enter);
        self.harness.get_by_label(EFFORT_HEADING);
    }
}

fn offer_effort_models() {
    composer::offer_models(ROUTED_MODEL);
    MODEL_FIXTURE.with_borrow_mut(|(_, profiles)| {
        profiles[0].effort_levels.insert(
            "m1".into(),
            ["low", "medium", "high"].map(str::to_owned).into(),
        );
    });
}

fn commands_of(actions: Vec<Action>) -> Vec<Command> {
    actions
        .into_iter()
        .filter_map(|action| match action {
            Action::Command { command, .. } => Some(command),
            _ => None,
        })
        .collect()
}

#[test]
fn a_new_conversations_effort_is_only_sent_if_applied() {
    // None cancels the offered draft; Some(None) explicitly applies provider Default.
    for apply in [None, Some(Some("medium")), Some(Some("high")), Some(None)] {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        offer_effort_models();
        screen.settle();
        screen.open_new_conversation("evorch");
        screen.open_effort_options(ROUTED_MODEL, true);
        screen.harness.get_by_label("medium:");

        if let Some(effort) = apply {
            match effort {
                Some("high") => screen.press(Key::ArrowRight),
                None => {
                    screen.press(Key::ArrowLeft);
                    screen.press(Key::ArrowLeft);
                }
                _ => (),
            }
            screen.harness.get_by_label(APPLY_LABEL).click();
            screen.harness.run_steps(2);
            let button = effort.map_or_else(|| "p / m1".into(), |e| format!("p / m1 · {e}"));
            screen.open_effort_options(&button, false);
            screen
                .harness
                .get_by_label(&format!("{}:", effort.unwrap_or("Default")));
        } else {
            screen.press(Key::ArrowRight);
            screen.harness.get_by_label("Back").click();
            screen.harness.run_steps(2);
            screen.harness.get_by_label(SEARCH_LABEL);
            screen.press(Key::Enter);
            screen.harness.get_by_label("medium:");
        }
        screen.press(Key::Escape);
        screen.harness.get_by_label(SEARCH_LABEL);
        screen.press(Key::Escape);
        assert!(screen.harness.query_by_label(SEARCH_LABEL).is_none());
        if apply.is_none() {
            screen.harness.get_by_label(ROUTED_MODEL);
        }
        assert!(composer::model_choices_sent(&mut screen).is_empty());

        screen.type_in_composer("hello");
        screen.press(Key::Enter);
        let sent = commands_of(screen.settle());
        let [Command::Conversation(ConversationCommand::CreateExecution(chat))] = sent.as_slice()
        else {
            panic!("one creation expected: {sent:?}");
        };
        assert_eq!(
            chat.model_preference.as_ref().map(|p| (
                p.profile.as_str(),
                p.model.as_deref(),
                p.reasoning_effort.as_deref()
            )),
            apply.map(|effort| ("p", Some("m1"), effort))
        );
    }
}

#[test]
fn an_open_new_draft_picker_closes_when_the_thread_starts_or_is_registered() {
    for register_thread in [false, true] {
        let mut screen = screen(egui::vec2(1440.0, 900.0));
        offer_effort_models();
        screen.settle();
        screen.open_new_conversation("evorch");
        let thread = screen.new_thread_of("proj-1");
        screen.open_effort_options(ROUTED_MODEL, true);
        screen.harness.get_by_label("medium:");
        if register_thread {
            let mut shared = screen.shared.lock().unwrap();
            let mut summary = shared.cache.threads["thr-2"].clone();
            summary.id = ThreadId::new(thread.as_str()).unwrap();
            shared.cache.threads.insert(thread.clone(), summary);
        } else {
            screen.observe_root_run("run-elsewhere", &thread, "worker");
        }

        screen.harness.run_steps(2);
        screen.harness.get_by_label(HEADING);
        assert!(screen.harness.query_by_label(APPLY_LABEL).is_none());
        assert!(screen.harness.query_by_label(SEARCH_LABEL).is_none());
        assert!(composer::model_choices_sent(&mut screen).is_empty());
        screen.open_effort_options(ROUTED_MODEL, true);
        screen.harness.get_by_label("Default:");
    }
}

// Given: the plus button of a project pressed, before anything is sent
// When: the new conversation's screen is drawn
// Then: `wall 0s` sits under the composer, and the core was asked for nothing
#[test]
fn a_new_conversation_shows_wall_zero_under_its_composer_without_asking_the_core() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let mut asked = commands_of(screen.settle());
    asked.extend(commands_of(screen.open_new_conversation("evorch")));
    screen.harness.get_by_label(HEADING);
    let input = screen.harness.get_by_label("Message").rect();
    let wall = screen.harness.get_by_label("wall 0s").rect();
    assert!(wall.min.y >= input.max.y, "{wall:?} under {input:?}");
    assert!(asked.is_empty(), "the core was asked: {asked:?}");
}

// Given: the plus button of evorch pressed, "draft A" typed, then website's plus pressed and
//        "draft B" typed, and an existing thread opened in between
// When: each project's plus is pressed again
// Then: each returns to its own draft in the same unsent conversation, and the core was
//       never asked for anything on the way
#[test]
fn the_plus_button_returns_to_each_projects_unsent_draft_and_asks_for_nothing() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let mut asked = commands_of(screen.settle());
    asked.extend(commands_of(screen.open_new_conversation("evorch")));
    screen.harness.get_by_label(HEADING);
    let evorch = screen.new_thread_of("proj-1");
    screen.type_in_composer("draft A");

    asked.extend(commands_of(screen.open_new_conversation("website")));
    screen.harness.get_by_label("What should we do in website?");
    let website = screen.new_thread_of("proj-2");
    assert_ne!(evorch, website);
    screen.type_in_composer("draft B");

    screen.select_thread("Refactor storage writer");
    screen
        .harness
        .get_by_label("Thread: Refactor storage writer");
    assert!(screen.harness.query_by_label(HEADING).is_none());

    asked.extend(commands_of(screen.open_new_conversation("evorch")));
    screen.harness.get_by_label(HEADING);
    assert_eq!(screen.new_thread_of("proj-1"), evorch);
    asked.extend(commands_of(screen.open_new_conversation("evorch")));
    asked.extend(commands_of(screen.open_new_conversation("website")));
    screen.harness.get_by_label("What should we do in website?");
    assert_eq!(screen.new_thread_of("proj-2"), website);

    assert_eq!(screen.shared.lock().unwrap().new_conversations.len(), 2);
    assert_eq!(screen.draft_of(&evorch), "draft A");
    assert_eq!(screen.draft_of(&website), "draft B");
    assert!(asked.is_empty(), "the core was asked: {asked:?}");
}

// Given: a new conversation
// When: the window is large, and when it is only as tall as a few lines
// Then: the heading is above the composer, which is near the middle (a little below it) of
//       the large window, and in the small one the composer and Send stay inside the window;
//       the attach "+" is left of the two-line input and shares Send's bottom
#[test]
fn the_composer_sits_below_the_heading_near_the_middle_and_stays_reachable() {
    for (size, small) in [
        (egui::vec2(1440.0, 900.0), false),
        (egui::vec2(900.0, 420.0), true),
    ] {
        let mut screen = screen(size);
        screen.settle();
        screen.open_new_conversation("evorch");
        screen.type_in_composer("line one");
        screen.type_in_composer("\nline two");
        screen.harness.run_steps(3);
        screen.capture(if small { "small" } else { "large" });
        let heading = screen.harness.get_by_label(HEADING).rect();
        let input = screen.harness.get_by_label("Message").rect();
        let send = screen.harness.get_by_label("Send").rect();
        let attach = screen.harness.get_by_label("Attach files").rect();
        assert!(attach.max.x <= input.min.x, "{attach:?} {input:?}");
        assert!(
            (attach.max.y - send.max.y).abs() < 1.0,
            "{attach:?} {send:?}"
        );
        assert!(heading.max.y < input.min.y, "{heading:?} {input:?}");
        if small {
            for rect in [heading, input, send] {
                assert!(rect.min.y >= 0.0 && rect.max.y <= size.y, "{rect:?}");
            }
        } else {
            let middle = input.center().y / size.y;
            assert!((0.45..=0.75).contains(&middle), "composer at {middle}");
            assert!(input.width() <= 720.0, "{input:?}");
        }
    }
}

// Given: a new conversation whose first message is sent
// When: the core's thread list already shows the thread, the person leaves for another
//       thread and comes back, and only then the core accepts the message
// Then: the thread list alone changes nothing and the draft's conversation stays new, even
//       after leaving and returning; what the core accepted becomes the thread's own screen
#[test]
fn the_new_conversation_becomes_the_thread_only_once_the_core_accepted_it() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    screen.type_in_composer("hello");
    screen.harness.key_press(Key::Enter);
    let sent = screen.settle();
    let sent = commands_of(sent);
    let [Command::Conversation(ConversationCommand::CreateExecution(chat))] = sent.as_slice()
    else {
        panic!("one creation expected");
    };
    assert_eq!(
        (chat.thread.as_str(), chat.text.as_str()),
        (&*thread, "hello")
    );
    assert_eq!(chat.model_preference, None);
    {
        let mut shared = screen.shared.lock().unwrap();
        let mut summary = shared.cache.threads["thr-2"].clone();
        summary.id = ThreadId::new(thread.as_str()).unwrap();
        summary.title = "Hello thread".into();
        shared.cache.threads.insert(thread.clone(), summary);
        assert!(shared.sending.contains(&thread));
    }
    screen.harness.run_steps(2);
    screen.harness.get_by_label(HEADING);

    // The fixture core cannot answer for a thread it never had, so the frames are drawn
    // without answering the sidebar's questions about it.
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Thread: Refactor storage writer");
    screen.harness.get_by_label("New thread in evorch").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label(HEADING);
    assert_eq!(screen.new_thread_of("proj-1"), thread);

    {
        let mut shared = screen.shared.lock().unwrap();
        shared.new_conversations.clear();
        super::composer::accept_message(&mut shared, &thread);
    }
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label(HEADING).is_none());
    screen.harness.get_by_label("Thread: Hello thread");
}

// Given: a new conversation
// When: a goal is the first message
// Then: the goal creates the thread, as it did before the new screen
#[test]
fn a_goal_as_the_first_message_creates_the_thread() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    screen.type_in_composer("/goal ship it");
    screen.harness.key_press(Key::Enter);
    let sent = commands_of(screen.settle());
    let [Command::Conversation(ConversationCommand::CreateGoal(goal))] = sent.as_slice() else {
        panic!("one goal creation expected: {sent:?}");
    };
    assert_eq!(
        (goal.thread.as_str(), goal.objective.as_str()),
        (&*thread, "ship it")
    );
}

impl Screen {
    /// What the actor does once the core accepted the first message of `thread`.
    fn core_accepts_first_message(&mut self, project: &str, thread: &str) {
        let mut shared = self.shared.lock().unwrap();
        shared
            .new_conversations
            .remove(&ProjectId::new(project).unwrap());
        super::composer::accept_message(&mut shared, thread);
        shared.drafts.remove(thread);
        drop(shared);
        self.harness.run_steps(2);
    }

    /// Text typed with no click or focus request first: it lands only where the focus is.
    fn type_without_focusing(&mut self, text: &str) {
        self.harness.event(egui::Event::Text(text.into()));
        self.harness.run_steps(2);
    }
}

// Given: a new conversation whose first message is sent
// When: the core accepts it, and the person keeps typing without clicking the input
// Then: the thread's screen has the same input focused, so the text goes to the draft
#[test]
fn typing_continues_in_the_thread_screen_once_the_first_message_is_accepted() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    screen.type_in_composer("hello");
    screen.harness.key_press(Key::Enter);
    screen.settle();

    screen.core_accepts_first_message("proj-1", &thread);
    assert!(screen.harness.query_by_label(HEADING).is_none());
    screen.type_without_focusing("more");

    assert_eq!(screen.draft_of(&thread), "more");
}

// Given: a new conversation whose first message is sent, and another thread opened meanwhile
// When: the core accepts the message
// Then: the person stays on the other thread, with nothing focused for them to type into
#[test]
fn an_acceptance_after_leaving_neither_moves_the_selection_nor_takes_the_focus() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    screen.type_in_composer("hello");
    screen.harness.key_press(Key::Enter);
    screen.settle();
    screen.select_thread("Refactor storage writer");

    screen.core_accepts_first_message("proj-1", &thread);
    screen.type_without_focusing("stray");

    screen
        .harness
        .get_by_label("Thread: Refactor storage writer");
    assert_eq!(screen.draft_of("thr-2"), "");
    assert_eq!(screen.draft_of(&thread), "");
}

// Given: a new conversation and the core's list of the project's skills
// When: its first message mentions a listed skill and an unlisted name
// Then: the creation names only the listed skill, as a message to an existing thread does
#[test]
fn the_first_message_names_the_listed_skills_it_mentions() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.open_new_conversation("evorch");
    screen.type_in_composer("start with @review, not @nothing");
    screen.harness.key_press(Key::Enter);
    let sent = commands_of(screen.settle());
    let [Command::Conversation(ConversationCommand::CreateExecution(chat))] = sent.as_slice()
    else {
        panic!("one creation expected, got {sent:?}");
    };
    assert_eq!(chat.skills, ["review"]);
    assert_eq!(chat.text, "start with @review, not @nothing");
}

// Given: a new conversation left on its Worker role, and thr-1, whose root run is an
//        Orchestrator
// When: thr-1 is opened and the person comes back to the new conversation
// Then: thr-1 shows its own role without a choice, the new conversation still shows its
//       Worker, and its first message goes to the Worker
#[test]
fn looking_at_a_started_thread_leaves_the_role_of_the_new_conversation_alone() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .get_mut("run-1")
        .unwrap()
        .role = workbench_protocol::views::RunRole::Orchestrator;
    screen.open_new_conversation("evorch");
    screen.harness.get_by_label("Role: Worker");

    screen.select_thread("Fix login redirect");
    let started = screen.harness.get_by_label("Role: Orchestrator");
    assert!(started.accesskit_node().is_disabled());

    screen.open_new_conversation("evorch");
    screen.harness.get_by_label(HEADING);
    let fresh = screen.harness.get_by_label("Role: Worker");
    assert!(!fresh.accesskit_node().is_disabled());
    screen.type_in_composer("hello");
    screen.harness.key_press(Key::Enter);
    let sent = commands_of(screen.settle());
    let [Command::Conversation(ConversationCommand::CreateExecution(chat))] = sent.as_slice()
    else {
        panic!("one creation expected, got {sent:?}");
    };
    assert_eq!(chat.composer_role, ComposerRole::Worker);
}

// Given: a thread the core registered whose first message was refused, so it has no root
//        run, in the new conversation's screen and as a selected thread
// When: the role button is clicked
// Then: it is enabled and switches, as the conversation has not started
#[test]
fn the_role_stays_switchable_while_the_thread_has_no_root_run() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    {
        let mut shared = screen.shared.lock().unwrap();
        let mut summary = shared.cache.threads["thr-2"].clone();
        summary.id = ThreadId::new(thread.as_str()).unwrap();
        summary.title = "Hello thread".into();
        shared.cache.threads.insert(thread.clone(), summary);
    }
    screen.harness.run_steps(2);
    screen.harness.get_by_label(HEADING);
    let button = screen.harness.get_by_label("Role: Worker");
    assert!(!button.accesskit_node().is_disabled());
    button.click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Role: Orchestrator");

    // The fixture core cannot answer for the registered thread, so no settling here.
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.harness.run_steps(3);
    let button = screen.harness.get_by_label("Role: Orchestrator");
    assert!(!button.accesskit_node().is_disabled());
    button.click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Role: Worker");
}

impl Screen {
    fn observe_root_run(&mut self, id: &str, thread: &str, role: &str) {
        let run: RunSummary = view(json!({
            "id": id, "thread": thread, "role": role, "phase": "running", "revision": "4",
        }));
        self.shared
            .lock()
            .unwrap()
            .cache
            .runs
            .insert(id.into(), run);
    }
}

// Given: a new conversation still open in this window
// When: its thread's root run is observed (another client started the conversation)
// Then: the new conversation's role button shows that run's role and is disabled
#[test]
fn a_root_run_observed_for_the_new_conversations_thread_locks_its_role() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    let button = screen.harness.get_by_label("Role: Worker");
    assert!(!button.accesskit_node().is_disabled());

    screen.observe_root_run("run-elsewhere", &thread, "orchestrator");
    screen.harness.run_steps(2);
    screen.harness.get_by_label(HEADING);
    let button = screen.harness.get_by_label("Role: Orchestrator");
    assert!(button.accesskit_node().is_disabled());
}

// Given: thr-2, which has two root runs while its detail names none of them
// When: it is selected
// Then: the role button is disabled, with the composer's own role shown as the current
//       root is unknown, and the choice for new conversations is not touched
#[test]
fn several_root_runs_lock_the_role_before_the_current_one_is_known() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.observe_root_run("run-2a", "thr-2", "orchestrator");
    screen.observe_root_run("run-2b", "thr-2", "worker");
    screen.select_thread("Refactor storage writer");
    let button = screen.harness.get_by_label("Role: Worker");
    assert!(button.accesskit_node().is_disabled());
    button.click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Role: Worker");

    screen.open_new_conversation("evorch");
    let fresh = screen.harness.get_by_label("Role: Worker");
    assert!(!fresh.accesskit_node().is_disabled());
}

// The sandbox review of a conversation the core does not have yet.

use std::collections::BTreeMap;
use workbench_protocol::namespaces::settings::SandboxEscalationMode::{self, Auto, Off, Yolo};
use workbench_protocol::namespaces::workspace::NewThreadReview;

/// A window with `default` as what the project's next thread starts with and Auto running.
fn review_window(size: egui::Vec2, default: Option<SandboxEscalationMode>) -> Screen {
    THREAD_REVIEWS.with_borrow_mut(BTreeMap::clear);
    NEW_THREAD_DEFAULT.with_borrow_mut(|held| *held = default.map(composer::review_value));
    let mut screen = screen(size);
    composer::answer_global_review(&mut screen, Auto);
    screen
}

fn creation_of(commands: &[Command]) -> Option<NewThreadReview> {
    match commands {
        [Command::Conversation(ConversationCommand::CreateExecution(chat))] => {
            chat.thread_review.clone()
        }
        [Command::Conversation(ConversationCommand::CreateGoal(goal))] => {
            goal.thread_review.clone()
        }
        other => panic!("one creation expected: {other:?}"),
    }
}

// Given: a project whose next thread starts in Yolo, and its new-conversation screen, at a usual
//        and at a narrow width
// When: the screen is opened, the shield is looked at, and the first message is sent untouched
// Then: no warning line is drawn above the input (the shield shows the Yolo), the shield has no
//       "Carried over" tag, looking sends nothing, and the creation carries the default that was
//       shown as a precondition, not as a value chosen
#[test]
fn a_carried_yolo_is_sent_as_the_default_shown_without_a_line_above_the_input() {
    for (width, tag) in [(1440.0, "wide"), (520.0, "narrow")] {
        let mut screen = review_window(egui::vec2(width, 900.0), Some(Yolo));
        let opened = screen.open_new_conversation("evorch");
        assert!(commands_of(opened).is_empty(), "opening creates nothing");
        assert!(
            screen
                .harness
                .query_by_label_contains("Warning: starts in Yolo")
                .is_none()
        );
        screen
            .harness
            .get_by_label("Sandbox review: Yolo, own setting for this thread");
        assert!(
            screen
                .harness
                .query_by_label_contains("Carried over")
                .is_none()
        );
        screen.capture(&format!("new-yolo-{tag}"));
        screen.type_in_composer("hello");
        screen.press(Key::Enter);
        let sent = commands_of(screen.settle());
        assert_eq!(
            creation_of(&sent),
            Some(NewThreadReview::Inherit {
                expected_default: Some(composer::review_value(Yolo))
            })
        );
    }
}

// Given: a new conversation of a project whose next thread starts in Yolo
// When: Deny is chosen in the dialog, then "Follow the global setting"; the message is sent after each
// Then: nothing reaches the core while the dialog is used, the dialog's choice is what the first
//       message carries, and a draft of one screen is not seen by the next screen of the project
#[test]
fn a_choice_on_a_new_conversation_waits_for_its_first_message() {
    let size = egui::vec2(1440.0, 900.0);
    let mut screen = review_window(size, Some(Yolo));
    screen.open_new_conversation("evorch");
    screen
        .harness
        .get_by_label("Sandbox review: Yolo, own setting for this thread")
        .click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::RadioButton,
            "Deny \u{2014} Block calls that need escalation",
        )
        .click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Close").click();
    screen.harness.run_steps(3);
    assert!(
        commands_of(screen.settle()).is_empty() && composer::review_sets(&mut screen).is_empty(),
        "nothing is sent before the first message"
    );
    screen
        .harness
        .get_by_label("Sandbox review: Deny, own setting for this thread");
    assert!(
        screen
            .harness
            .query_by_label_contains("Warning: starts in Yolo")
            .is_none(),
        "the person chose Deny: no Yolo is carried over"
    );
    screen.type_in_composer("first");
    screen.press(Key::Enter);
    let sent = commands_of(screen.settle());
    assert_eq!(
        creation_of(&sent),
        Some(NewThreadReview::Set {
            value: composer::review_value(Off)
        })
    );

    let mut screen = review_window(size, Some(Yolo));
    screen.open_new_conversation("evorch");
    screen
        .harness
        .get_by_label("Sandbox review: Yolo, own setting for this thread")
        .click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Follow the global setting and clear the next thread's default")
        .click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Close").click();
    screen.harness.run_steps(3);
    screen.type_in_composer("/goal ship it");
    screen.press(Key::Enter);
    let sent = commands_of(screen.settle());
    assert_eq!(creation_of(&sent), Some(NewThreadReview::Reset));
    assert!(matches!(
        sent.as_slice(),
        [Command::Conversation(ConversationCommand::CreateGoal(_))]
    ));
}

// Given: a new conversation of a project nothing has asked the default of yet
// When: the screen is drawn before the core answered, and a message is sent
// Then: the shield says it is unavailable (not that it follows the global setting), nothing is
//       sent, the message waits with a notice, and goes out by itself, once, when the default is known
#[test]
fn an_unread_default_is_not_shown_as_following_the_global_setting() {
    let mut screen = review_window(egui::vec2(1440.0, 900.0), None);
    screen.harness.get_by_label("New thread in website").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Sandbox review: unavailable");
    assert!(
        screen
            .harness
            .query_by_label_contains("follows the global setting")
            .is_none()
    );
    screen.type_in_composer("hello");
    screen.press(Key::Enter);
    screen.harness.run_steps(3);
    let asked: Vec<Action> = std::iter::from_fn(|| screen.actions.try_recv().ok()).collect();
    assert!(
        asked
            .iter()
            .all(|action| !matches!(action, Action::Command { .. })),
        "the message waits for the default"
    );
    screen
        .harness
        .get_by_label_contains("Reading the project's sandbox review default");
    assert_eq!(screen.draft_of(&screen.new_thread_of("proj-2")), "hello");

    // The default arrives: the message the person asked for goes out by itself, once.
    deliver_defaults(&mut screen, asked);
    let sent = commands_of(screen.settle());
    assert_eq!(
        creation_of(&sent),
        Some(NewThreadReview::Inherit {
            expected_default: None
        })
    );
}

/// Answers the queries the screen asked, as the fixture does: the default it holds is the one
/// the screen learns.
fn deliver_defaults(screen: &mut Screen, asked: Vec<Action>) {
    for action in asked {
        if let Action::Feature(FeatureAction {
            feature: FeatureId::Workspace,
            tag,
            request: FeatureRequest::Query(query),
        }) = action
        {
            // What the fixture answers is answered; the model catalog is not under test.
            let reply = match query {
                Query::Workspace(query) => {
                    FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query))))
                }
                _ => FeatureReply::Query(Err(FeatureError::new("not under test"))),
            };
            screen
                .shared
                .lock()
                .unwrap()
                .features
                .reply(FeatureId::Workspace, tag, reply);
        }
    }
}

/// A message sent while the project's default is not known yet, and what the screen asked then.
fn send_before_the_default_is_known(text: &str) -> (Screen, Vec<Action>) {
    let mut screen = review_window(egui::vec2(1440.0, 900.0), None);
    screen.harness.get_by_label("New thread in website").click();
    screen.harness.run_steps(3);
    screen.type_in_composer(text);
    screen.press(Key::Enter);
    screen.harness.run_steps(3);
    let asked: Vec<Action> = std::iter::from_fn(|| screen.actions.try_recv().ok()).collect();
    assert!(
        asked
            .iter()
            .all(|action| !matches!(action, Action::Command { .. })),
        "the message waits for the default"
    );
    (screen, asked)
}

// Given: a new conversation whose project's default is not known, and the cut on screen being
//        replaced
// When: Enter is pressed, the new cut is installed, and then the default arrives
// Then: the message was not sent and nothing waits for the default, so it is not sent when the
//       default arrives; the draft is kept, the person was told it was not sent, and only a new
//       Enter sends it
#[test]
fn a_send_during_a_replacement_does_not_wait_for_the_default() {
    let mut screen = review_window(egui::vec2(1440.0, 900.0), None);
    screen.harness.get_by_label("New thread in website").click();
    screen.harness.run_steps(3);
    screen.type_in_composer("hello");
    screen
        .shared
        .lock()
        .unwrap()
        .begin_resync_at(web_time::Instant::now());
    screen.press(Key::Enter);
    screen.harness.run_steps(3);
    let asked: Vec<Action> = std::iter::from_fn(|| screen.actions.try_recv().ok()).collect();
    assert!(
        asked
            .iter()
            .all(|action| !matches!(action, Action::Command { .. })),
        "nothing is sent from the cut being replaced"
    );
    screen
        .harness
        .get_by_label_contains(crate::core_client::NOT_SENT_SYNCING);
    assert!(
        screen
            .harness
            .query_by_label_contains("Reading the project's sandbox review default")
            .is_none(),
        "no send is waiting"
    );
    let thread = screen.new_thread_of("proj-2");
    assert_eq!(screen.draft_of(&thread), "hello");

    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    deliver_defaults(&mut screen, asked);
    let sent = commands_of(screen.settle());
    assert!(
        sent.is_empty(),
        "the default arriving sends nothing by itself: {sent:?}"
    );
    assert_eq!(screen.draft_of(&thread), "hello");

    screen.press(Key::Enter);
    let sent = commands_of(screen.settle());
    let [Command::Conversation(ConversationCommand::CreateExecution(chat))] = sent.as_slice()
    else {
        panic!("one creation expected: {sent:?}");
    };
    assert_eq!(chat.text, "hello");
}

// Given: a first message sent before the project's default was known
// When: the draft is edited while the core has not answered, and the answer arrives
// Then: nothing is sent (not the edited text either), the edited draft stays, the person is told
//       so, and sending it again goes out with exactly what is then in the composer
#[test]
fn a_message_edited_while_the_default_was_read_is_not_sent() {
    let (mut screen, asked) = send_before_the_default_is_known("hello");
    let thread = screen.new_thread_of("proj-2");
    screen.type_in_composer(" and more");
    NEW_THREAD_DEFAULT.with_borrow_mut(|held| *held = Some(composer::review_value(Auto)));
    deliver_defaults(&mut screen, asked);
    let sent = commands_of(screen.settle());
    assert!(sent.is_empty(), "the draft changed: {sent:?}");
    assert_eq!(screen.draft_of(&thread), "hello and more");
    screen
        .harness
        .get_by_label_contains("The message changed while the project's sandbox review default");
    screen.press(Key::Enter);
    let sent = commands_of(screen.settle());
    let [Command::Conversation(ConversationCommand::CreateExecution(chat))] = sent.as_slice()
    else {
        panic!("one creation expected: {sent:?}");
    };
    assert_eq!(chat.text, "hello and more");
}

// Given: a first message sent before the project's default was known
// When: the answer says the project's next thread starts in Yolo
// Then: nothing is sent, the draft stays and the person is told, and sending it again goes out
//       against the Yolo default that was shown
#[test]
fn a_yolo_default_that_turns_up_after_sending_is_shown_before_anything_starts() {
    let (mut screen, asked) = send_before_the_default_is_known("hello");
    let thread = screen.new_thread_of("proj-2");
    NEW_THREAD_DEFAULT.with_borrow_mut(|held| *held = Some(composer::review_value(Yolo)));
    deliver_defaults(&mut screen, asked);
    let sent = commands_of(screen.settle());
    assert!(
        sent.is_empty(),
        "a Yolo nobody saw does not start: {sent:?}"
    );
    assert_eq!(screen.draft_of(&thread), "hello");
    screen
        .harness
        .get_by_label_contains("The project's default is Yolo");
    screen.press(Key::Enter);
    let sent = commands_of(screen.settle());
    assert_eq!(
        creation_of(&sent),
        Some(NewThreadReview::Inherit {
            expected_default: Some(composer::review_value(Yolo))
        })
    );
}

// Given: a project whose next thread starts in Yolo, on its new-conversation screen
// When: "/run fix it" is typed and sent
// Then: the Worker thread is created against
//       the default that was shown; without a known default nothing is started
#[test]
fn run_creates_against_the_yolo_default_shown() {
    let mut screen = review_window(egui::vec2(1440.0, 900.0), Some(Yolo));
    screen.open_new_conversation("evorch");
    screen.type_in_composer("/run fix it");
    screen.press(Key::Enter);
    let sent = commands_of(screen.settle());
    let [Command::Conversation(ConversationCommand::CreateExecution(chat))] = sent.as_slice()
    else {
        panic!("one creation expected: {sent:?}");
    };
    assert_eq!(chat.text, "fix it");
    assert_eq!(
        chat.thread_review,
        Some(NewThreadReview::Inherit {
            expected_default: Some(composer::review_value(Yolo))
        })
    );

    let (screen, _asked) = send_before_the_default_is_known("/run fix it");
    screen
        .harness
        .get_by_label_contains("Reading the project's sandbox review default");
}

// Given: the window showing a thread of evorch, and a second project the core is asked to register
// When: the core applies the registration and names the project it created
// Then: the new chat screen of that project is shown, and the thread on screen is left
#[test]
fn a_registered_project_opens_its_new_chat() {
    use workbench_protocol::commands::{CommandReply, CommandResult};
    use workbench_protocol::namespaces::workspace::{Applied, WorkspaceCommand, WorkspaceResult};
    use workbench_protocol::wire::Revision;

    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    assert!(
        screen
            .harness
            .query_by_label("What should we do in website?")
            .is_none()
    );
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .workspace_mut()
        .expect("the workspace feature")
        .register_project("website", "/work/website");
    let mut registration = None;
    for _ in 0..8 {
        screen.harness.run_steps(1);
        while let Ok(action) = screen.actions.try_recv() {
            if let Action::Feature(FeatureAction {
                feature: FeatureId::Workspace,
                tag,
                request:
                    FeatureRequest::Command(Command::Workspace(WorkspaceCommand::RegisterProject(
                        register,
                    ))),
            }) = action
            {
                assert_eq!(register.name, "website");
                registration = Some(tag);
            }
        }
        if registration.is_some() {
            break;
        }
    }
    let tag = registration.expect("the registration was sent");
    let applied = WorkspaceResult::Applied(Applied {
        revision: Revision(1),
        changed: true,
        project: Some(ProjectId::new("proj-2").unwrap()),
    });
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Workspace,
        tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Workspace(
            applied,
        )))),
    );
    screen.settle();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("What should we do in website?");
    screen.capture("new-chat-after-create");
}

/// The core's event that lists `thread`.
pub(super) fn listed(screen: &Screen, thread: &str) -> UiEvent {
    let mut summary = screen.shared.lock().unwrap().cache.threads["thr-2"].clone();
    summary.id = ThreadId::new(thread).unwrap();
    summary.title = "Hello thread".into();
    UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread: summary })
}

fn running_root(screen: &Screen, thread: &str) -> UiEvent {
    let mut run = screen.shared.lock().unwrap().cache.runs["run-6"].clone();
    run.id = RunId::new("run-new").unwrap();
    run.thread = ThreadId::new(thread).unwrap();
    UiEvent::Execution(ExecutionEvent::RunChanged { run })
}

/// Sends the first message of a new conversation of `evorch`; returns the thread and what left
/// the window.
fn send_first_message(screen: &mut Screen) -> (String, Action) {
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    screen.type_in_composer("hello");
    screen.harness.key_press(Key::Enter);
    let mut sent: Vec<_> = screen
        .settle()
        .into_iter()
        .filter(|action| matches!(action, Action::Command { .. }))
        .collect();
    assert_eq!(sent.len(), 1, "one message");
    (thread, sent.remove(0))
}

fn accept(screen: &mut Screen, sent: Action) {
    deliver_action(&screen.shared, &screen.harness.ctx, sent, Answer::Accept);
    screen.harness.run_steps(4);
}

/// The commands queued now; the fixture has no thread of the new id to answer reads with.
fn commands_queued(screen: &mut Screen) -> Vec<Command> {
    let mut commands = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Command { command, .. } = action {
            commands.push(command);
        }
    }
    commands
}

fn awaiting(screen: &Screen) -> Vec<String> {
    let shared = screen.shared.lock().unwrap();
    shared.awaiting_threads.keys().cloned().collect()
}

fn is_disabled(screen: &Screen, label: &str) -> bool {
    screen
        .harness
        .get_by_label(label)
        .accesskit_node()
        .is_disabled()
}

// Given: a first message the core accepted and whose thread it has not listed yet
// When: more is typed and sent, and then the thread is listed
// Then: until then nothing is sent, the role and the model cannot be changed, and afterwards
//       the message goes to that thread
#[test]
fn an_accepted_conversation_takes_no_message_until_its_thread_is_listed() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let (thread, sent) = send_first_message(&mut screen);
    accept(&mut screen, sent);
    assert_eq!(awaiting(&screen), std::slice::from_ref(&thread));
    assert!(screen.harness.query_by_label(HEADING).is_none());

    assert!(is_disabled(&screen, "Role: Worker"));
    assert!(is_disabled(&screen, ROUTED_MODEL));
    screen.type_in_composer("more");
    screen.harness.key_press(Key::Enter);
    screen.harness.run_steps(4);
    assert!(commands_queued(&mut screen).is_empty());

    let event = listed(&screen, &thread);
    apply(&screen.shared, vec![event]);
    screen.harness.run_steps(4);
    assert!(awaiting(&screen).is_empty(), "the thread is listed");
    screen.harness.key_press(Key::Enter);
    screen.harness.run_steps(4);
    let sent = commands_queued(&mut screen);
    let [Command::Conversation(ConversationCommand::SendChat(chat))] = sent.as_slice() else {
        panic!("one message to the thread expected: {sent:?}");
    };
    assert_eq!(
        (chat.thread.as_str(), chat.text.as_str()),
        (&*thread, "more")
    );
}

// Given: a first message, whose thread is listed before or after the core's reply
// When: the screen is drawn once the core accepted
// Then: the sandbox review is the thread's own (unknown until read, so no choice can be kept as
//       a new conversation's) and no Continue is offered
#[test]
fn an_accepted_conversation_shows_the_threads_review_and_no_continue() {
    for events_first in [false, true] {
        let mut screen = review_window(egui::vec2(1440.0, 900.0), Some(Yolo));
        let (thread, sent) = send_first_message(&mut screen);
        if events_first {
            let events = vec![listed(&screen, &thread), running_root(&screen, &thread)];
            apply(&screen.shared, events);
        }
        accept(&mut screen, sent);

        assert!(
            screen.harness.query_by_label("Continue").is_none(),
            "events first: {events_first}"
        );
        assert!(
            is_disabled(&screen, "Sandbox review: unavailable"),
            "unknown until read, so nothing can be chosen: events first: {events_first}"
        );
    }
}

// Given: a conversation that waits for its thread to be listed
// When: the state is read again
// Then: it waits no more: a cut read after the reply lists every accepted thread
#[test]
fn a_new_cut_ends_the_wait_for_a_thread() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let (thread, sent) = send_first_message(&mut screen);
    accept(&mut screen, sent);
    assert_eq!(awaiting(&screen), [thread]);

    replace_with_snapshot(&screen, |_| {});

    assert!(awaiting(&screen).is_empty());
}
