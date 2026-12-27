//! `/btw` and `/run` in the composer: the side question's card above it, and a
//! background Worker that leaves the screen where it is.
use egui::Key;
use egui_kittest::kittest::Queryable;
use serde_json::json;
use workbench_protocol::commands::{Command, ComposerRole};
use workbench_protocol::ids::OperationId;
use workbench_protocol::namespaces::execution::{AskBtw, BtwView};
use workbench_protocol::namespaces::{
    ConversationCommand, ExecutionCommand, ExecutionQuery, ExecutionReply,
};

use super::*;

fn composer() -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen
}

pub(super) fn btw_view(
    operation: &OperationId,
    state: &str,
    answer: Option<&str>,
    settled: bool,
) -> BtwView {
    view(json!({
        "operation": {
            "operation_id": operation.as_str(),
            "state": {"type": state},
            "revision": "2",
        },
        "thread": "thr-1",
        "source": {"run": "run-1", "settled": settled},
        "answer": answer,
        "truncated": false,
    }))
}

impl Screen {
    pub(super) fn send_text(&mut self, text: &str) {
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness.get_by_label("Message").type_text(text);
        self.harness.run_steps(2);
        self.harness.key_press(Key::Enter);
        self.harness.run_steps(2);
    }

    /// What the composer sent, with the answer of every side question read `answer`
    /// gives for the operation it names. The reads are returned too.
    fn drain_btw(
        &mut self,
        answer: &dyn Fn(&OperationId) -> Option<BtwView>,
    ) -> (Vec<Action>, Vec<FeatureRequest>) {
        let mut others = Vec::new();
        let mut features = Vec::new();
        for action in self.settle() {
            let Action::Feature(FeatureAction {
                feature: FeatureId::Execution,
                tag,
                request,
            }) = action
            else {
                others.push(action);
                continue;
            };
            if let FeatureRequest::Query(Query::Execution(ExecutionQuery::GetBtw(get))) = &request
                && let Some(view) = answer(&get.operation_id)
            {
                let reply = FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::Btw(
                    Box::new(view),
                ))));
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(FeatureId::Execution, tag, reply);
            }
            features.push(request);
        }
        self.harness.run_steps(3);
        (others, features)
    }
}

fn asked(actions: &[Action]) -> AskBtw {
    let [
        Action::Command {
            command: Command::Execution(ExecutionCommand::AskBtw(ask)),
            draft: Some((thread, _)),
        },
    ] = actions
    else {
        panic!("one side question, got {} actions", actions.len());
    };
    assert_eq!(thread, "thr-1");
    ask.clone()
}

// Given: thr-1's composer
// When: "/btw what changed?" is sent and the core answers with Markdown
// Then: AskBtw is sent for thr-1 with the draft tied to it, and the answer is drawn in
//       a card directly above the composer (not a popup); the answer is Markdown, so
//       its marks are not shown, and a card that is closed is gone
#[test]
fn a_side_question_is_answered_in_a_card_above_the_composer() {
    let mut screen = composer();
    screen.send_text("/btw what changed?");
    let sent = screen.drain_btw(&|operation| {
        Some(btw_view(
            operation,
            "ready",
            Some("**Result**: forty-two"),
            true,
        ))
    });
    let (actions, features) = sent;
    let ask = asked(&actions);
    assert_eq!(
        (ask.thread.as_str(), ask.question.as_str()),
        ("thr-1", "what changed?")
    );
    assert!(features.iter().any(|request| matches!(
        request,
        FeatureRequest::Query(Query::Execution(ExecutionQuery::GetBtw(get)))
            if get.operation_id == ask.operation_id
    )));

    let answer = screen.harness.get_by_label_contains("forty-two").rect();
    let composer = screen.harness.get_by_label("Message").rect();
    assert!(
        answer.max.y <= composer.min.y,
        "the answer {answer:?} sits above the composer {composer:?}"
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("**Result**")
            .is_none(),
        "the marks of the Markdown are rendered, not shown"
    );
    screen.capture("btw-answer");

    screen.harness.get_by_label("Close side question").click();
    screen.harness.run_steps(3);
    assert!(
        screen
            .harness
            .query_by_label_contains("forty-two")
            .is_none()
    );
    let (actions, features) = screen.drain_btw(&|_| None);
    assert!(actions.is_empty(), "{} actions", actions.len());
    assert!(
        features.is_empty(),
        "a settled card needs no cancel: {features:?}"
    );
}

// Given: a side question the core has not answered yet
// When: another /btw is sent, then the card is closed
// Then: the second keeps its draft and says why; closing asks the core to cancel the
//       question and not the conversation's own Stop
#[test]
fn a_side_question_being_answered_is_closed_with_a_cancel() {
    let mut screen = composer();
    screen.send_text("/btw first?");
    let (actions, _) =
        screen.drain_btw(&|operation| Some(btw_view(operation, "pending", None, true)));
    let ask = asked(&actions);
    screen.accept("thr-1");
    screen.harness.get_by_label_contains("Asking");

    screen.send_text("/btw second?");
    screen.harness.get_by_label_contains("still being answered");
    let (actions, _) = screen.drain_btw(&|_| None);
    assert!(actions.is_empty(), "{} actions", actions.len());

    screen.harness.get_by_label("Close side question").click();
    screen.harness.run_steps(3);
    let (_, features) = screen.drain_btw(&|_| None);
    assert!(
        features.iter().any(|request| matches!(
            request,
            FeatureRequest::Command(Command::Execution(ExecutionCommand::CancelBtw(cancel)))
                if cancel.operation_id == ask.operation_id
        )),
        "{features:?}"
    );
    assert!(
        !features.iter().any(|request| matches!(
            request,
            FeatureRequest::Command(Command::Execution(ExecutionCommand::StopChat(_)))
        )),
        "{features:?}"
    );
}

// Given: thr-1, and then a new conversation
// When: "/run fix it" is sent from each
// Then: a Worker is created in a thread of its own with the draft tied to the one it
//       was typed in, and the screen stays on that thread
#[test]
fn a_background_run_creates_a_worker_thread_and_keeps_the_screen() {
    let mut screen = composer();
    screen.send_text("/run fix it");
    let (actions, _) = screen.drain_btw(&|_| None);
    let [
        Action::Command {
            command: Command::Conversation(ConversationCommand::CreateExecution(chat)),
            draft: Some((thread, _)),
        },
    ] = actions.as_slice()
    else {
        panic!("one run, got {} actions", actions.len());
    };
    assert_eq!(thread, "thr-1");
    assert_ne!(chat.thread.as_str(), "thr-1");
    assert_eq!(
        (
            chat.text.as_str(),
            chat.composer_role,
            chat.attachments.len()
        ),
        ("fix it", ComposerRole::Worker, 0)
    );
    let state = screen.harness.state();
    assert_eq!(state.selected.as_ref().map(ThreadId::as_str), Some("thr-1"));

    screen.accept("thr-1");
    screen.send_text("/new");
    screen.harness.get_by_label("What should we do in evorch?");
    let new_thread = screen.harness.state().selected.clone().unwrap();
    screen.send_text("/run again");
    let (actions, _) = screen.drain_btw(&|_| None);
    let runs: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Command {
                command: Command::Conversation(ConversationCommand::CreateExecution(chat)),
                ..
            } => Some(chat),
            _ => None,
        })
        .collect();
    assert_eq!(runs.len(), 1, "one run among {} actions", actions.len());
    assert_ne!(runs[0].thread, new_thread);
    assert_eq!(screen.harness.state().selected.as_ref(), Some(&new_thread));
    screen.harness.get_by_label("What should we do in evorch?");
}

// Given: a side question the core failed with a provider error of hundreds of lines
// When: the card is drawn
// Then: the failure scrolls inside the card, so the composer and the close button stay
//       inside the window and the card can still be closed
#[test]
fn a_long_failure_does_not_push_the_composer_out_of_the_window() {
    let mut screen = composer();
    screen.send_text("/btw what changed?");
    let long = (0..400)
        .map(|n| format!("provider error line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (_, _) = screen.drain_btw(&|operation| {
        Some(view(json!({
            "operation": {
                "operation_id": operation.as_str(),
                "state": {"type": "failed", "code": "internal"},
                "revision": "2",
            },
            "thread": "thr-1",
            "failure": long,
            "truncated": false,
        })))
    });
    screen
        .harness
        .get_by_label_contains("provider error line 0");
    let window = screen.harness.ctx.content_rect();
    let composer = screen.harness.get_by_label("Message").rect();
    let close = screen.harness.get_by_label("Close side question").rect();
    assert!(
        window.contains_rect(composer) && window.contains_rect(close),
        "composer {composer:?} and close {close:?} stay inside {window:?}"
    );
    screen.harness.get_by_label("Close side question").click();
    screen.harness.run_steps(3);
    assert!(
        screen
            .harness
            .query_by_label_contains("provider error line 0")
            .is_none()
    );
}

/// What egui paints for the text `text` of the assistant's reply: where it is on screen.
fn painted(screen: &Screen, text: &str) -> (egui::Pos2, std::sync::Arc<egui::Galley>) {
    screen
        .harness
        .output()
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(t) if t.galley.text() == text => Some((t.pos, t.galley.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{text:?} is not on screen"))
}

fn at(screen: &Screen, text: &str, index: usize) -> egui::Pos2 {
    let (pos, galley) = painted(screen, text);
    let cursor = egui::text::CCursor::new(index);
    pos + galley.pos_from_cursor(cursor).center().to_vec2()
}

impl Screen {
    fn pointer(&mut self, pos: egui::Pos2, pressed: Option<bool>) {
        self.harness.event(egui::Event::PointerMoved(pos));
        if let Some(pressed) = pressed {
            self.harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        self.harness.run_steps(2);
    }

    /// Drags over the characters `from..to` of the reply text `text`.
    fn select_text(&mut self, text: &str, from: usize, to: usize) {
        let (a, b) = (at(self, text, from), at(self, text, to));
        self.pointer(a, None);
        self.pointer(a, Some(true));
        self.pointer(b, None);
        self.pointer(b, Some(false));
    }

    /// Presses the button of the selection and lets go of it.
    fn press_explain(&mut self) {
        let button = self.harness.get_by_label("Explain this").rect();
        self.pointer(button.center(), None);
        self.pointer(button.center(), Some(true));
        self.pointer(button.center(), Some(false));
    }
}

const REPLY: &str = ". I changed it to honour the parameter and will run the tests.";

fn asked_from_a_selection(actions: &[Action]) -> AskBtw {
    let [
        Action::Command {
            command: Command::Execution(ExecutionCommand::AskBtw(ask)),
            draft: None,
        },
    ] = actions
    else {
        panic!(
            "one side question without a draft, got {} actions",
            actions.len()
        );
    };
    ask.clone()
}

// Given: a reply of the assistant, a draft typed in the composer and a file attached to it
// When: part of the reply is dragged over and "Explain this" is pressed at the end of it
// Then: one AskBtw goes for thr-1 quoting what was highlighted and nothing else, tied to no
//       draft, and the answer is drawn in the side question card; the draft and the file are
//       as they were, and the question is not sent twice
#[test]
fn explaining_a_selection_asks_about_that_part_in_the_side_question_card() {
    let mut screen = composer();
    screen.shared.lock().unwrap().attachment_drafts.insert(
        "thr-1".into(),
        vec![super::composer::file("a", true, false)],
    );
    screen.type_draft("keep this");
    screen.drain_btw(&|_| None);
    assert!(
        screen.harness.query_by_label("Explain this").is_none(),
        "nothing is selected"
    );

    screen.select_text(REPLY, 3, 21);
    let selected: String = REPLY.chars().skip(3).take(18).collect();
    let end = at(&screen, REPLY, 21);
    let button = screen.harness.get_by_label("Explain this").rect();
    assert!(
        button.min.y > end.y && (button.min.x - end.x).abs() < 40.0,
        "the button {button:?} sits at the end of the selection {end:?}"
    );
    assert!(screen.harness.ctx.content_rect().contains_rect(button));

    screen.press_explain();
    let (actions, features) = screen.drain_btw(&|operation| {
        Some(btw_view(
            operation,
            "ready",
            Some("**Why**: it reads `next`"),
            true,
        ))
    });
    let ask = asked_from_a_selection(&actions);
    assert_eq!(ask.thread.as_str(), "thr-1");
    assert_eq!(
        ask.question,
        crate::core_client::transcript::explain::request(&selected)
    );
    assert!(
        ask.question.ends_with(&format!("> {selected}")),
        "{}",
        ask.question
    );
    assert!(
        ask.question.matches("honour").count() == 0 && ask.question.matches("tests").count() == 0,
        "only the selected part is quoted: {}",
        ask.question
    );
    ask.validate().unwrap();
    let reads = features
        .iter()
        .filter(|request| {
            matches!(
                request,
                FeatureRequest::Query(Query::Execution(ExecutionQuery::GetBtw(get)))
                    if get.operation_id == ask.operation_id
            )
        })
        .count();
    assert!(reads >= 1, "the card of the operation is read");
    screen.harness.get_by_label_contains("it reads");
    assert!(screen.harness.query_by_label("Explain this").is_none());
    assert_eq!(screen.draft("thr-1"), "keep this");
    assert_eq!(
        screen.shared.lock().unwrap().attachment_drafts["thr-1"].len(),
        1
    );
    let (again, _) = screen.drain_btw(&|_| None);
    assert!(again.is_empty(), "sent once, not {} more", again.len());
}

// Given: a side question still being answered
// When: a part of a reply is explained
// Then: nothing is sent and the status says why; once the card is closed the same
//       selection can be explained
#[test]
fn explaining_waits_for_the_side_question_in_the_card_and_follows_its_close() {
    let mut screen = composer();
    screen.send_text("/btw first?");
    let (actions, _) =
        screen.drain_btw(&|operation| Some(btw_view(operation, "pending", None, true)));
    asked(&actions);
    screen.accept("thr-1");

    screen.select_text(REPLY, 3, 21);
    screen.press_explain();
    let (actions, _) = screen.drain_btw(&|_| None);
    assert!(actions.is_empty(), "{} actions", actions.len());
    screen.harness.get_by_label_contains("still being answered");

    screen.harness.get_by_label("Close side question").click();
    screen.harness.run_steps(3);
    // The card stays until the core takes the cancel.
    for action in screen.settle() {
        if let Action::Feature(FeatureAction {
            feature: FeatureId::Execution,
            tag,
            request: FeatureRequest::Command(Command::Execution(ExecutionCommand::CancelBtw(_))),
        }) = action
        {
            screen.shared.lock().unwrap().features.reply(
                FeatureId::Execution,
                tag,
                FeatureReply::Command(Ok(workbench_protocol::commands::CommandReply::accepted())),
            );
        }
    }
    screen.harness.run_steps(3);
    screen.select_text(REPLY, 5, 20);
    screen.press_explain();
    let (actions, _) =
        screen.drain_btw(&|operation| Some(btw_view(operation, "ready", Some("an answer"), true)));
    asked_from_a_selection(&actions);
}

// Given: a side question the core refused (it has no record of it)
// When: a part of a reply was explained
// Then: the card says it was refused, closing it leaves the composer as it was
#[test]
fn a_refused_explanation_is_shown_in_the_card_and_keeps_the_draft() {
    let mut screen = composer();
    screen.type_draft("still typing");
    screen.draft_is("still typing");
    screen.select_text(REPLY, 3, 21);
    screen.press_explain();
    let mut refused = Some(());
    for action in screen.settle() {
        let Action::Feature(FeatureAction {
            feature: FeatureId::Execution,
            tag,
            request: FeatureRequest::Query(Query::Execution(ExecutionQuery::GetBtw(_))),
        }) = action
        else {
            continue;
        };
        refused.take();
        let mut error = FeatureError::new("no such operation");
        error.code = Some(workbench_protocol::errors::ErrorCode::NotFound);
        screen.shared.lock().unwrap().features.reply(
            FeatureId::Execution,
            tag,
            FeatureReply::Query(Err(error)),
        );
    }
    assert!(refused.is_none(), "the answer was read");
    screen.harness.run_steps(3);
    screen.harness.get_by_label_contains("it was refused");
    screen.harness.get_by_label("Close side question").click();
    screen.harness.run_steps(3);
    screen.draft_is("still typing");
}

// Given: the person's own message, a reply, and the composer
// When: the person's text is dragged over, a drag runs from the reply into the person's text,
//       and the composer's text is dragged over
// Then: "Explain this" is offered for none of them and nothing is sent
#[test]
fn only_a_selection_inside_one_reply_offers_the_button() {
    let mut screen = composer();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .history
        .get_mut("thr-1")
        .unwrap()
        .push(message(
            5,
            "user",
            "And what does that change for the other redirects?",
        ));
    screen.harness.run_steps(3);
    screen.type_draft("draft text");
    let (pos, galley) = screen
        .harness
        .output()
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(t) if t.galley.text().starts_with("And what does") => {
                Some((t.pos, t.galley.clone()))
            }
            _ => None,
        })
        .expect("the person's message");
    let start = pos
        + galley
            .pos_from_cursor(egui::text::CCursor::new(4))
            .center()
            .to_vec2();
    let stop = pos
        + galley
            .pos_from_cursor(egui::text::CCursor::new(14))
            .center()
            .to_vec2();
    screen.pointer(start, None);
    screen.pointer(start, Some(true));
    screen.pointer(stop, None);
    screen.pointer(stop, Some(false));
    assert!(screen.harness.query_by_label("Explain this").is_none());

    let from = at(&screen, REPLY, 10);
    screen.pointer(from, None);
    screen.pointer(from, Some(true));
    screen.pointer(start, None);
    screen.pointer(start, Some(false));
    assert!(
        screen.harness.query_by_label("Explain this").is_none(),
        "a drag from the reply into the person's message"
    );

    let input = screen.harness.get_by_label("Message").rect();
    let (a, b) = (
        input.left_center() + egui::vec2(12.0, 0.0),
        input.left_center() + egui::vec2(40.0, 0.0),
    );
    screen.pointer(a, None);
    screen.pointer(a, Some(true));
    screen.pointer(b, None);
    screen.pointer(b, Some(false));
    assert!(screen.harness.query_by_label("Explain this").is_none());
    let (actions, _) = screen.drain_btw(&|_| None);
    assert!(actions.is_empty(), "{} actions", actions.len());

    // The composer keeps its focus and its highlighted text while the reply is selected:
    // two highlights are two selections, so nothing is offered until the input's is gone.
    screen.select_text(REPLY, 3, 21);
    assert!(screen.harness.query_by_label("Explain this").is_none());
    screen.pointer(a, None);
    screen.pointer(a, Some(true));
    screen.pointer(a, Some(false));
    screen.select_text(REPLY, 3, 21);
    screen.harness.get_by_label("Explain this");
    let elsewhere = at(&screen, REPLY, 40);
    screen.pointer(elsewhere, None);
    screen.pointer(elsewhere, Some(true));
    screen.pointer(elsewhere, Some(false));
    assert!(
        screen.harness.query_by_label("Explain this").is_none(),
        "a click deselects"
    );
}

impl Screen {
    fn type_draft(&mut self, text: &str) {
        self.harness.get_by_label("Message").focus();
        self.harness.run_steps(2);
        self.harness.get_by_label("Message").type_text(text);
        self.harness.run_steps(2);
    }

    fn draft_is(&self, expected: &str) {
        assert_eq!(self.draft("thr-1"), expected);
    }
}
