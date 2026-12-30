//! What was typed for a question that a newer one replaced: shown read-only under the new
//! question, copied only when asked, and never sent by itself.

use super::decisions::{decisions, open_row};
use super::*;
use crate::core_client::cache::OldQuestions;
use egui::accesskit::{Role, Toggled};
use egui_kittest::kittest::NodeT;
use workbench_protocol::commands::Command;
use workbench_protocol::ids::QuestionGroupId;
use workbench_protocol::namespaces::QuestionsCommand;

const HEADING: &str = "Your draft for the earlier question · read-only · not sent";
const COPIED: &str = "Copied from your earlier draft — review it, then send";

fn question(group: &str, index: u32, options: &[&str]) -> QuestionView {
    let heading = ["First", "Second"][index as usize];
    view(json!({
        "id": format!("q-{group}-{index}"),
        "requester": {"run": "run-4", "thread": "thr-4", "root_run": "run-4"},
        "target": {"type": "user"},
        "management_revision": "1", "routing_revision": "1", "blocking": true,
        "group": {"id": format!("qgroup-{group}"), "title": format!("About {group}"),
            "index": index, "size": 2},
        "heading": heading, "body": format!("{heading} of {group}?"), "options": options,
        "revision": "1", "sequence": (index + 1).to_string(),
        "raised_by": {"actor": "agent", "agent_run_id": "run-4", "surface": "none"},
    }))
}

fn old(index: u32) -> QuestionView {
    question("old", index, if index == 1 { &["Yes", "No"] } else { &[] })
}

/// `old(index)` as the core holds it once the new group replaced it.
fn replaced(index: u32) -> QuestionView {
    let mut question = old(index);
    question.cancelled = true;
    question.group.superseded_by = Some(QuestionGroupId::new("qgroup-new").unwrap());
    question
}

fn new(index: u32) -> QuestionView {
    let options: &[&str] = if index == 1 {
        &["Yes", "Maybe"]
    } else {
        &["Yes", "Later"]
    };
    let mut question = question("new", index, options);
    question.group.replaces = Some(view(json!({"group": "qgroup-old", "asked_at": "1"})));
    question
}

impl Screen {
    fn put(&mut self, questions: impl IntoIterator<Item = QuestionView>) {
        {
            let mut shared = self.shared.lock().unwrap();
            for question in questions {
                shared
                    .cache
                    .questions
                    .insert(question.id.to_string(), question);
            }
        }
        self.harness.run_steps(3);
    }

    fn take_out(&mut self, group: &str) {
        self.shared
            .lock()
            .unwrap()
            .cache
            .questions
            .retain(|_, question| question.group.id.as_str() != group);
        self.harness.run_steps(3);
    }

    pub(super) fn open(&mut self, title: &str) {
        open_row(self, title);
        self.harness.run_steps(3);
    }

    fn press_named(&mut self, label: &str) {
        self.harness.get_by_label(label).click();
        self.harness.run_steps(3);
    }

    fn write_answer(&mut self, text: &str) {
        self.harness.get_by_role(Role::MultilineTextInput).focus();
        self.harness.run_steps(2);
        self.harness
            .get_by_role(Role::MultilineTextInput)
            .type_text(text);
        self.harness.run_steps(3);
        assert_eq!(self.answer_text(), text);
    }

    fn answer_text(&self) -> String {
        self.harness
            .get_by_role(Role::MultilineTextInput)
            .accesskit_node()
            .value()
            .unwrap_or_default()
    }

    fn lit(&self, option: &str) -> bool {
        self.harness
            // The Web's answer field, drawn below the options, is a button named by the draft.
            .query_all_by_role_and_label(Role::Button, option)
            .next()
            .expect("the option")
            .accesskit_node()
            .toggled()
            == Some(Toggled::True)
    }

    fn boxes(&self) -> usize {
        self.harness.query_all_by_label_contains(HEADING).count()
    }

    fn says(&self, text: &str) -> usize {
        self.harness.query_all_by_label(text).count()
    }
}

/// Decisions with the old group open, `typed` written for its first question and "Yes" picked
/// for its second.
fn drafted(typed: &str) -> Screen {
    let mut screen = decisions(earlier());
    draft(&mut screen, false, typed);
    screen
}

/// The two questions of the group that will be replaced.
pub(super) fn earlier() -> Vec<QuestionView> {
    vec![old(0), old(1)]
}

/// Types `typed` for the first question of [`earlier`] and picks "Yes" for the second. The Web
/// types in its sheet.
pub(super) fn draft(screen: &mut Screen, web: bool, typed: &str) {
    screen.harness.run_steps(3);
    screen.open("About old");
    if web {
        screen
            .harness
            .get_by_label_contains("Type an answer")
            .click();
        screen.harness.run_steps(3);
        screen.harness.get_by_role(Role::MultilineTextInput).focus();
        screen.harness.run_steps(2);
        screen
            .harness
            .get_by_role(Role::MultilineTextInput)
            .type_text(typed);
        screen.harness.run_steps(3);
        screen.press_named("Done");
    } else {
        screen.write_answer(typed);
    }
    screen.press_named("2/2 Second");
    screen.press_named("Yes");
    assert!(screen.lit("Yes"));
}

/// The new group takes the place of [`earlier`] and is opened.
pub(super) fn replace(screen: &mut Screen) {
    screen.put([replaced(0), replaced(1), new(0), new(1)]);
    screen.open("About new");
}

// Given: an old group with a typed answer and a picked one, then replaced by a new group that
//        offers "Yes" too
// When: the new group is opened, the typed draft copied and the answers sent
// Then: both drafts are shown read-only with only the typed one copyable, nothing is filled in or
//       lit by itself, and only the new group's ids and answers are sent
#[test]
fn old_drafts_are_shown_and_only_a_copy_brings_one_into_the_reply() {
    let mut screen = drafted("old words");
    screen.put([replaced(0), replaced(1), new(0), new(1)]);
    screen.open("About new");

    assert_eq!(screen.boxes(), 2);
    assert_eq!(screen.says("old words"), 1);
    assert_eq!(screen.says("Chose: Yes"), 1);
    assert_eq!(screen.says("Copy to reply"), 1);
    assert_eq!(screen.answer_text(), "");
    assert!(!screen.lit("Yes"));
    assert_eq!(
        screen.says("0/2 typed"),
        1,
        "the row counts nothing by itself"
    );
    assert_eq!(screen.says(COPIED), 0);

    screen.press_named("Copy to reply");
    assert_eq!(screen.answer_text(), "old words");
    assert_eq!(screen.says(COPIED), 1);
    assert_eq!(screen.says("1/2 typed"), 1);

    screen.press_named("2/2 Second");
    assert!(!screen.lit("Yes"), "the old pick is not the new one");
    screen.press_named("Maybe");
    screen.press_named("Send answers");
    let sent = screen.settle();
    let answers: Vec<_> = sent
        .iter()
        .filter_map(|action| match action {
            Action::Command {
                command: Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(group)),
                ..
            } => Some(
                group
                    .answers
                    .iter()
                    .map(|a| (a.question_id.to_string(), a.answer.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        answers,
        [vec![
            ("q-new-0".to_owned(), "old words".to_owned()),
            ("q-new-1".to_owned(), "Maybe".to_owned())
        ]]
    );
}

// Given: a typed old draft that reads the same as an option of the new question
// When: it is copied
// Then: the text is in the reply, and no option is lit
#[test]
fn a_copied_text_that_reads_like_an_option_picks_nothing() {
    let mut screen = drafted("Yes");
    screen.put([replaced(0), replaced(1), new(0), new(1)]);
    screen.open("About new");
    screen.press_named("Copy to reply");
    assert_eq!(screen.answer_text(), "Yes");
    assert!(!screen.lit("Yes"));
}

// Given: drafts of a replaced group whose questions the window no longer holds
// When: the read of them fails, the projection is replaced, and they are then read with options
//       that do not match what was picked
// Then: they are asked for once a projection; unread, a picked draft is only named and a typed
//       one can be copied; a pick that does not match its option says its origin is unclear and
//       cannot be copied
#[test]
fn unreadable_old_questions_still_show_what_was_drafted() {
    let mut screen = drafted("old words");
    screen.put([new(0), new(1)]);
    screen.take_out("qgroup-old");
    screen.open("About new");
    let asked = |sent: Vec<Action>| {
        sent.iter()
            .filter(|action| matches!(action, Action::OldQuestions { .. }))
            .count()
    };
    let drain = |screen: &mut Screen| {
        let mut sent = Vec::new();
        while let Ok(action) = screen.actions.try_recv() {
            sent.push(action);
        }
        sent
    };
    assert_eq!(asked(drain(&mut screen)), 1);
    let old_reads = |screen: &mut Screen, found: OldQuestions| {
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .old_questions
            .insert("qgroup-old".into(), found);
        screen.harness.run_steps(3);
    };
    old_reads(&mut screen, OldQuestions::Failed("not there".into()));
    assert_eq!(screen.says("Chose: Yes"), 1);
    assert_eq!(screen.says("Copy to reply"), 1);
    assert_eq!(asked(drain(&mut screen)), 0);

    {
        let mut shared = screen.shared.lock().unwrap();
        let mut cache = shared.cache.clone();
        cache.old_questions.clear();
        shared.replace_projection(cache);
    }
    screen.harness.run_steps(4);
    assert_eq!(asked(drain(&mut screen)), 1);

    let mut other = replaced(1);
    other.options = vec!["Maybe".into(), "Yes".into()];
    old_reads(&mut screen, OldQuestions::Loaded(vec![replaced(0), other]));
    assert_eq!(screen.says("origin unclear"), 1);
    assert_eq!(screen.says("Chose: Yes"), 0);
    assert_eq!(screen.says("Copy to reply"), 1, "only the typed one");

    for left in [1, 0] {
        screen
            .harness
            .get_all_by_label("Dismiss")
            .next()
            .expect("a box to dismiss")
            .click();
        screen.harness.run_steps(3);
        assert_eq!(screen.boxes(), left);
    }
}

// Given: drafts of a group
// When: its replacement arrives one event at a time, the old group's end first or last
// Then: the drafts are kept at every step and end up in the boxes; once neither group is listed
//       they are gone
#[test]
fn drafts_survive_the_replacement_in_either_order() {
    let steps = [
        [replaced(0), replaced(1), new(0), new(1)],
        [new(0), new(1), replaced(0), replaced(1)],
    ];
    for order in steps {
        let mut screen = drafted("old words");
        for question in order {
            screen.put([question]);
        }
        screen.open("About new");
        assert_eq!(screen.says("old words"), 1);
        assert_eq!(screen.says("Chose: Yes"), 1);

        screen.take_out("qgroup-old");
        screen.take_out("qgroup-new");
        screen.put([old(0), old(1)]);
        let typed = |count: &str| {
            screen
                .harness
                .query_all_by_label_contains(count)
                .next()
                .is_some()
        };
        assert!(typed("0/2 typed") && !typed("1/2 typed") && !typed("2/2 typed"));
    }
}
