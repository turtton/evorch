//! The questions an agent asks the person: the oldest one directly above the composer, its
//! full text reachable at a narrow width, and the rest after it in the order they were asked.
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;
use workbench_protocol::ids::PageCursor;
use workbench_protocol::namespaces::QuestionsCommand::AnswerUserQuestion;
use workbench_protocol::{commands::Command, events::SnapshotItem};

use super::*;

fn question(id: &str, title: &str, options: &[&str], sequence: u64) -> QuestionView {
    view(json!({
        "id": id,
        "requester": {"run": "run-1", "thread": "thr-1", "root_run": "run-1"},
        "target": {"type": "user"},
        "management_revision": "1", "routing_revision": "7", "blocking": true,
        "title": title,
        "options": options,
        "revision": "7",
        "sequence": sequence.to_string(),
        "raised_by": {"actor": "agent", "agent_run_id": "run-1", "surface": "none"},
    }))
}

fn answered(mut question: QuestionView) -> QuestionView {
    question.answer = Some(view(json!({"text": "done"})));
    question
}

fn screen_asking(size: egui::Vec2, questions: Vec<QuestionView>) -> Screen {
    let mut screen = screen_from(
        size,
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.questions.clear();
            for question in questions {
                shared
                    .cache
                    .questions
                    .insert(question.id.to_string(), question);
            }
        },
    );
    screen.settle();
    screen
}

impl Screen {
    /// The nodes whose label contains `text` and that sit above the composer: the same text
    /// is also listed elsewhere (the notifications beside the conversation), which is not
    /// the card, whose frame begins a little left of the composer's text box.
    fn in_dock(&self, text: &str) -> Vec<egui::Rect> {
        let composer = self.harness.get_by_label("Message").rect();
        self.harness
            .query_all_by_label_contains(text)
            .map(|node| node.rect())
            .filter(|rect| rect.max.y <= composer.min.y && rect.min.x >= composer.min.x - 48.0)
            .collect()
    }

    fn composer_top(&self) -> f32 {
        self.harness.get_by_label("Message").rect().min.y
    }

    /// The answer inputs of the question cards, top to bottom: the multiline inputs above the
    /// composer.
    fn answer_inputs(&self) -> Vec<egui_kittest::Node<'_>> {
        let top = self.composer_top();
        let mut inputs: Vec<_> = self
            .harness
            .query_all_by_role(Role::MultilineTextInput)
            .filter(|node| node.rect().max.y <= top)
            .collect();
        inputs.sort_by(|a, b| a.rect().min.y.total_cmp(&b.rect().min.y));
        inputs
    }

    /// The node of the first text of the conversation containing `text`, wherever it is
    /// scrolled to (see [`Self::in_dock`]).
    fn dock_node<'a>(&'a self, text: &'a str) -> egui_kittest::Node<'a> {
        let composer = self.harness.get_by_label("Message").rect();
        self.harness
            .query_all_by_label_contains(text)
            .find(|node| node.rect().min.x >= composer.min.x - 48.0)
            .unwrap_or_else(|| panic!("{text} is not drawn above the composer"))
    }

    fn answers_sent(&mut self) -> Vec<(String, String, Revision)> {
        self.settle()
            .into_iter()
            .filter_map(|action| match action {
                Action::Command {
                    command: Command::Questions(AnswerUserQuestion(answer)),
                    ..
                } => Some((
                    answer.question_id.to_string(),
                    answer.answer,
                    answer.question_revision,
                )),
                _ => None,
            })
            .collect()
    }
}

// Given: one open question and a thread whose history is not yet read in full
// When: older history pages arrive in the transcript
// Then: the question card stays directly above the composer, at the same place, and is not
//       part of the transcript that scrolls
#[test]
fn the_question_card_stays_above_the_composer_while_history_arrives() {
    let mut screen = screen_asking(
        egui::vec2(1440.0, 900.0),
        vec![question("q-1", "Which branch should I use?", &["main"], 1)],
    );
    screen.harness.run_steps(3);
    let place = |screen: &Screen| {
        let card = screen.harness.get_by_label("Question for you").rect();
        let [title] = screen.in_dock("Which branch should I use?")[..] else {
            panic!("the title is drawn once above the composer");
        };
        let send = screen.harness.get_by_label("Send answer").rect();
        (card, title, send, screen.composer_top())
    };
    let (card, title, send, composer) = place(&screen);
    assert!(
        card.min.y < title.min.y && send.max.y <= composer,
        "{card:?} {send:?} {composer}"
    );
    assert!(
        composer - send.max.y < 80.0,
        "the card is not beside the composer: {send:?} vs {composer}"
    );

    {
        let mut shared = screen.shared.lock().unwrap();
        let history = (0..80)
            .map(|index| message(index, "user", &format!("Earlier message {index}")))
            .collect();
        shared.cache.history.insert("thr-1".into(), history);
        shared
            .cache
            .older
            .insert("thr-1".into(), Some(PageCursor::new("c1").unwrap()));
    }
    screen.harness.run_steps(4);
    screen.settle();
    let (after_card, after_title, after_send, after_composer) = place(&screen);
    for (before, after) in [(card, after_card), (title, after_title), (send, after_send)] {
        assert!(
            (before.min.y - after.min.y).abs() < 1.0,
            "the card moved from {before:?} to {after:?} with the history"
        );
    }
    assert!((composer - after_composer).abs() < 1.0);
}

// Given: a 2,048-byte Japanese title ending in a marker word, an unbroken run of letters
//        and an option of several lines, in a window narrower than the card's text
// When: the card is read to its end
// Then: the end of the title and of the last option can be scrolled to inside the window
//       and above the composer, the answer can be sent, and the composer stays whole
#[test]
fn a_long_question_reaches_its_end_and_its_send_button_in_a_narrow_window() {
    let marker = "終端";
    let title = format!("{}{}{marker}", "あ".repeat(500), "x".repeat(180));
    assert!(title.len() > 1024 && title.len() <= 2048, "{}", title.len());
    let last_option =
        "first line of the option\nsecond line of the option\nlast-line-of-the-option";
    let size = egui::vec2(900.0, 700.0);
    let mut screen = screen_asking(
        size,
        vec![question(
            "q-long",
            &title,
            &[
                "short",
                "another option that is long enough to wrap",
                last_option,
            ],
            1,
        )],
    );
    screen.harness.run_steps(3);
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
    let composer = screen.harness.get_by_label("Message").rect();
    assert!(
        window.contains_rect(composer),
        "{composer:?} outside {window:?}"
    );
    // At the top of the scrolled card, its header is the first thing under the transcript.
    let dock_top = screen.harness.get_by_label("Question for you").rect().min.y - 8.0;
    assert!(
        composer.min.y - dock_top <= size.y * 0.4 + 40.0,
        "the card takes more than its share: from {dock_top} to {composer:?}"
    );
    let shown = |rect: egui::Rect| rect.max.y > dock_top + 4.0 && rect.max.y <= composer.min.y;

    // The title is taller than the card: its end comes into view by scrolling down.
    let mut reached = false;
    for _ in 0..30 {
        if shown(screen.dock_node(marker).rect()) {
            reached = true;
            break;
        }
        screen.dock_node("Send answer").scroll_down();
        screen.harness.run_steps(3);
    }
    assert!(reached, "the end of the title never came into view");

    for needle in ["last-line-of-the-option", "Send answer"] {
        screen.dock_node(needle).scroll_to_me();
        screen.harness.run_steps(3);
        let rect = screen.dock_node(needle).rect();
        assert!(
            rect.max.x <= size.x + 1.0 && rect.min.x >= -1.0,
            "{needle} sticks out sideways: {rect:?}"
        );
        assert!(
            rect.min.y >= dock_top && rect.max.y <= composer.min.y,
            "{needle} is not in the card above the composer: {rect:?} / {composer:?}"
        );
    }

    screen.dock_node("last-line-of-the-option").click();
    screen.harness.run_steps(2);
    screen.dock_node("Send answer").click();
    screen.harness.run_steps(2);
    assert_eq!(
        screen.answers_sent(),
        [("q-long".to_owned(), last_option.to_owned(), Revision(7))]
    );
}

// Given: two questions the agent asked in the reverse of their ID order, both known to the
//        window in either arrival order, as after a reconnect's snapshot
// When: the window is shown, before and after the snapshot is read again
// Then: the first asked is the one on screen and the other is only counted
#[test]
fn the_oldest_question_comes_first_in_creation_order_not_id_order() {
    let first_asked = question("q-z", "Asked first", &[], 1);
    let second_asked = question("q-a", "Asked second", &[], 2);
    let mut screen = screen_asking(
        egui::vec2(1440.0, 900.0),
        vec![second_asked.clone(), first_asked.clone()],
    );
    screen.harness.run_steps(3);
    let shown = |screen: &Screen| {
        assert!(screen.in_dock("Asked second").is_empty());
        assert_eq!(screen.in_dock("Asked first").len(), 1);
        screen.harness.get_by_label("1 more question(s) waiting");
    };
    shown(&screen);

    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.questions.clear();
        shared.cache.snapshot(SnapshotItem::Question(second_asked));
        shared.cache.snapshot(SnapshotItem::Question(first_asked));
    }
    screen.harness.run_steps(3);
    shown(&screen);
}

impl Screen {
    /// Types `text` into the `index`th answer input from the top.
    fn type_answer(&mut self, index: usize, text: &str) {
        self.answer_inputs()[index].scroll_to_me();
        self.harness.run_steps(2);
        self.answer_inputs()[index].focus();
        self.harness.run_steps(2);
        self.answer_inputs()[index].type_text(text);
        self.harness.run_steps(2);
    }

    /// The core confirms the answer, as its `QuestionChanged` does.
    fn confirm(&mut self, question: QuestionView) {
        let id = question.id.to_string();
        self.shared
            .lock()
            .unwrap()
            .cache
            .questions
            .insert(id, answered(question));
        self.harness.run_steps(3);
    }
}

// Given: two open questions, the older with a typed draft
// When: the older one is answered
// Then: the answer carries the older question's ID, revision and text, and the next
//       question takes its place with an empty draft, not the older one's
#[test]
fn answering_the_oldest_brings_up_the_next_without_sharing_drafts() {
    let older = question("q-z", "Asked first", &[], 1);
    let newer = question("q-a", "Asked second", &[], 2);
    let mut screen = screen_asking(egui::vec2(1440.0, 900.0), vec![older.clone(), newer]);
    screen.harness.run_steps(3);
    assert_eq!(screen.answer_inputs().len(), 1);
    screen.type_answer(0, "older draft");
    screen.harness.get_by_label("Send answer").click();
    screen.harness.run_steps(2);
    assert_eq!(
        screen.answers_sent(),
        [("q-z".to_owned(), "older draft".to_owned(), Revision(7))]
    );

    screen.confirm(older);
    assert_eq!(screen.in_dock("Asked second").len(), 1);
    assert!(screen.in_dock("Asked first").is_empty());
    assert!(screen.in_dock("more question").is_empty());
    let inputs = screen.answer_inputs();
    assert_eq!(inputs.len(), 1);
    let value = inputs[0].value();
    assert_eq!(value.unwrap_or_default(), "", "the older draft leaked");
    assert!(
        screen
            .harness
            .get_by_label("Send answer")
            .accesskit_node()
            .is_disabled(),
        "nothing was typed for the next question"
    );
}

// Given: two open questions
// When: the list of the rest is opened and the newer one is answered first
// Then: the answer is the newer question's own (ID, revision, draft); the older question
//       keeps its place and an empty draft
#[test]
fn the_rest_can_be_answered_before_the_oldest() {
    let older = question("q-z", "Asked first", &[], 1);
    let newer = question("q-a", "Asked second", &[], 2);
    let mut screen = screen_asking(egui::vec2(1440.0, 900.0), vec![older, newer.clone()]);
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("1 more question(s) waiting")
        .click();
    screen.harness.run_steps(3);
    assert_eq!(screen.in_dock("Asked first").len(), 1);
    assert_eq!(screen.in_dock("Asked second").len(), 1);
    let inputs = screen.answer_inputs();
    assert_eq!(inputs.len(), 2);
    screen.type_answer(1, "newer draft");
    let sends: Vec<_> = screen.harness.query_all_by_label("Send answer").collect();
    assert_eq!(sends.len(), 2);
    assert!(
        sends[0].accesskit_node().is_disabled(),
        "the older has no draft"
    );
    sends[1].scroll_to_me();
    screen.harness.run_steps(2);
    screen
        .harness
        .query_all_by_label("Send answer")
        .nth(1)
        .unwrap()
        .click();
    screen.harness.run_steps(2);
    assert_eq!(
        screen.answers_sent(),
        [("q-a".to_owned(), "newer draft".to_owned(), Revision(7))]
    );
    screen.confirm(newer);
    assert_eq!(screen.in_dock("Asked first").len(), 1);
    assert!(screen.in_dock("Asked second").is_empty());
}

/// A title of exactly `len` bytes that is mostly Japanese: `head`, then 3-byte characters,
/// then an ASCII ID and a closing word that must survive to the screen.
fn japanese_title(head: &str, len: usize, end: &str) -> String {
    let tail = format!("ID終端{end}");
    let filler = (len - head.len() - tail.len()) / 3;
    let title = format!("{head}{}{tail}", "あ".repeat(filler));
    let pad = len - title.len();
    let title = format!("{head}{}{}{tail}", "あ".repeat(filler), "x".repeat(pad));
    assert_eq!(title.len(), len);
    title
}

// Given: questions whose titles are mostly Japanese and 1,025 bytes (one past the old cut) and
//        2,048 bytes (the maximum) long, with the identifying words last, as the core's view
//        carries them (decoded, validated, taken in as a snapshot)
// When: the card is read to its end
// Then: the title shown is the whole title and its last word comes into view above the composer
#[test]
fn a_japanese_title_of_the_maximum_length_reaches_the_screen_to_its_end() {
    for len in [1025, 2048] {
        let end = format!("END-{len}");
        let title = japanese_title("見出し", len, &end);
        let sent = question("q-max", &title, &[], 1);
        sent.validate().unwrap();
        let mut screen = screen_asking(egui::vec2(900.0, 700.0), vec![]);
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .snapshot(SnapshotItem::Question(sent));
        screen.harness.run_steps(3);
        let composer = screen.composer_top();
        let dock_top = screen.harness.get_by_label("Question for you").rect().min.y;
        let shown = screen.dock_node(&end);
        let text = shown.accesskit_node().label().or_else(|| shown.value());
        assert_eq!(
            text.as_deref(),
            Some(title.as_str()),
            "the title shown is cut at {len} bytes"
        );
        let mut reached = false;
        for _ in 0..40 {
            let rect = screen.dock_node(&end).rect();
            if rect.max.y > dock_top + 4.0 && rect.max.y <= composer {
                reached = true;
                break;
            }
            screen.dock_node("Send answer").scroll_down();
            screen.harness.run_steps(3);
        }
        assert!(
            reached,
            "the end of a {len}-byte title never came into view"
        );
    }
}

// Given: two long questions, the older scrolled down to its end
// When: the older one is answered
// Then: the next question is shown from its own start, not at the scroll position of the
//       one before
#[test]
fn the_next_long_question_starts_at_its_title_after_the_previous_was_read_to_the_end() {
    let long = |head: &str, end: &str| {
        let title = japanese_title(head, 1800, end);
        assert!(title.len() > 1024);
        title
    };
    let older = question("q-1", &long("FIRST-HEAD", "FIRST-END"), &["choice-a"], 1);
    let newer = question("q-2", &long("SECOND-HEAD", "SECOND-END"), &["choice-a"], 2);
    let mut screen = screen_asking(egui::vec2(900.0, 700.0), vec![older.clone(), newer]);
    screen.harness.run_steps(3);
    let top = screen.harness.get_by_label("Question for you").rect().min.y;
    let composer = screen.composer_top();

    let mut reached = false;
    for _ in 0..40 {
        if screen.dock_node("FIRST-END").rect().max.y <= composer {
            reached = true;
            break;
        }
        screen.dock_node("Send answer").scroll_down();
        screen.harness.run_steps(3);
    }
    assert!(reached, "the older title was never read to its end");
    assert!(
        screen.harness.get_by_label("Question for you").rect().min.y < top - 20.0,
        "the older card did not scroll"
    );
    screen.dock_node("choice-a").scroll_to_me();
    screen.harness.run_steps(3);
    screen.dock_node("choice-a").click();
    screen.harness.run_steps(2);
    screen.dock_node("Send answer").scroll_to_me();
    screen.harness.run_steps(3);
    screen.dock_node("Send answer").click();
    screen.harness.run_steps(2);
    assert_eq!(screen.answers_sent().len(), 1);

    screen.confirm(older);
    assert!(screen.in_dock("FIRST-HEAD").is_empty());
    let header = screen.harness.get_by_label("Question for you").rect().min.y;
    let title = screen.dock_node("SECOND-HEAD").rect().min.y;
    // The card sits lower than before (the button for the rest is gone), never higher: a
    // header above where the first card began means the area kept its scroll position.
    assert!(
        header >= top - 2.0 && title >= header && title < composer,
        "the next question does not start at its title: header {header} (was {top}), title {title}"
    );
}
