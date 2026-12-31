//! The questions an agent asks the person: the oldest one directly above the composer, its
//! full text reachable at a narrow width, and the rest after it in the order they were asked.
use crate::core_client::cache::QuestionContext;
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;
use workbench_protocol::ids::{PageCursor, QuestionGroupId};
use workbench_protocol::namespaces::QuestionsCommand::AnswerUserQuestionGroup;
use workbench_protocol::{commands::Command, events::SnapshotItem};

use super::*;

/// A group of one question whose body is `title`.
fn question(id: &str, title: &str, options: &[&str], sequence: u64) -> QuestionView {
    view(json!({
        "id": id,
        "requester": {"run": "run-1", "thread": "thr-1", "root_run": "run-1"},
        "target": {"type": "user"},
        "management_revision": "1", "routing_revision": "7", "blocking": true,
        "group": {"id": format!("qgroup-{id}"), "title": format!("About {id}"), "index": 0, "size": 1},
        "heading": "Question",
        "body": title,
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
                    command: Command::Questions(AnswerUserQuestionGroup(group)),
                    ..
                } => Some(group.answers),
                _ => None,
            })
            .flatten()
            .map(|answer| {
                (
                    answer.question_id.to_string(),
                    answer.answer,
                    answer.question_revision,
                )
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
    // The chosen option fills the input, which pushes Send further down the card.
    screen.dock_node("Send answer").scroll_to_me();
    screen.harness.run_steps(3);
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
// When: the list of the waiting ones is opened, the newer one is picked and answered first
// Then: the card shows the picked question, the answer is its own (ID, revision, draft); the
//       older question comes back with an empty draft, and with nothing else waiting the list
//       and its button are gone
#[test]
fn the_rest_can_be_answered_before_the_oldest() {
    let older = question("q-z", "Asked first", &[], 1);
    let newer = question("q-a", "Asked second", &[], 2);
    let mut screen = screen_asking(egui::vec2(1440.0, 1500.0), vec![older, newer.clone()]);
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("1 more question(s) waiting")
        .click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("About q-a").click();
    screen.harness.run_steps(3);
    assert!(screen.in_dock("Asked first").is_empty());
    assert_eq!(screen.in_dock("Asked second").len(), 1);
    assert_eq!(screen.answer_inputs().len(), 1);
    screen.type_answer(0, "newer draft");
    screen.dock_node("Send answer").click();
    screen.harness.run_steps(2);
    assert_eq!(
        screen.answers_sent(),
        [("q-a".to_owned(), "newer draft".to_owned(), Revision(7))]
    );
    screen.confirm(newer);
    assert_eq!(screen.in_dock("Asked first").len(), 1);
    assert!(screen.in_dock("Asked second").is_empty());
    assert!(
        screen
            .harness
            .get_by_label("Send answer")
            .accesskit_node()
            .is_disabled(),
        "the older has no draft"
    );
    assert!(screen.harness.query_by_label("About q-a").is_none());
    assert!(
        screen
            .harness
            .query_by_label("Show the oldest question only")
            .is_none()
    );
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
//        4,096 bytes (the maximum) long, with the identifying words last, as the core's view
//        carries them (decoded, validated, taken in as a snapshot)
// When: the card is read to its end
// Then: the title shown is the whole title and its last word comes into view above the composer
#[test]
fn a_japanese_title_of_the_maximum_length_reaches_the_screen_to_its_end() {
    for len in [1025, 4096] {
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
    // Where the title starts under the card's header, which stays while the rest scrolls.
    let title_offset = screen.dock_node("FIRST-HEAD").rect().min.y - top;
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
        screen.dock_node("FIRST-HEAD").rect().min.y < top + title_offset - 20.0,
        "the older card did not scroll"
    );
    assert!(
        (screen.harness.get_by_label("Question for you").rect().min.y - top).abs() < 1.0,
        "the card's header scrolled with its question"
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
    // The card sits lower than before (the button for the rest is gone), never higher, and the
    // next title is where the first one began under the header: a title higher than that
    // means the area kept its scroll position.
    assert!(
        header >= top - 2.0 && (title - header - title_offset).abs() < 2.0 && title < composer,
        "the next question does not start at its title: header {header} (was {top}), title {title}"
    );
}

// ---- Groups of several questions: one card, one command -------------------------------

const TRIO: [(&str, &str, &str, &[&str]); 3] = [
    (
        "Target",
        "Which environment should this release go to?",
        "Which environment should this release go to?",
        &["Staging", "Production"],
    ),
    (
        "Rollout",
        "How should the rollout proceed?",
        "How should the rollout proceed?",
        &[],
    ),
    (
        "Notice",
        "Where should the announcement go?",
        "Where should the announcement go?",
        &[],
    ),
];

/// One `ask_user` call of three questions, as the core sends them to the person.
fn trio(sequence: u64) -> Vec<QuestionView> {
    TRIO.iter()
        .enumerate()
        .map(|(slot, (heading, body, _, options))| {
            view(json!({
                "id": format!("question-trio-{slot}"),
                "requester": {"run": "run-1", "thread": "thr-1", "root_run": "run-1"},
                "target": {"type": "user"},
                "management_revision": "1", "routing_revision": "7", "blocking": slot != 2,
                "group": {"id": "qgroup-trio", "title": "Plan the release: the target environment, how to roll out, and where to announce it", "index": slot, "size": 3},
                "heading": heading,
                "body": body,
                "options": options,
                "revision": "7",
                "sequence": (sequence + slot as u64).to_string(),
                "raised_by": {"actor": "agent", "agent_run_id": "run-1", "surface": "none"},
                "lead_note": "The lead checked this: ask the user for the target first.",
                "routed_by_lead": true,
            }))
        })
        .collect()
}

/// The reports of the lane around the trio, as the core's context query returns them.
fn trio_context() -> QuestionContext {
    use workbench_protocol::views::{
        QuestionContextPlacement, QuestionContextReport, QuestionGroupContextView,
    };
    let report = |seq: u64, placement, explicit, summary: &str| QuestionContextReport {
        lane_thread: ThreadId::new("thr-1").unwrap(),
        seq: workbench_protocol::wire::Sequence(seq),
        placement,
        explicit,
        summary: summary.to_owned(),
        created_at: workbench_protocol::wire::UnixMillis(1_700_000_000_000 + seq),
        refs: Vec::new(),
        unreadable_refs: 0,
    };
    loaded(QuestionGroupContextView {
        group: QuestionGroupId::new("qgroup-trio").unwrap(),
        reports: vec![
            report(
                3,
                QuestionContextPlacement::Before,
                false,
                "Migration is staged; waiting on a release target.",
            ),
            report(
                4,
                QuestionContextPlacement::After,
                true,
                "Blocked on the three questions above before the rollout.",
            ),
        ],
        unreadable_reports: 0,
        refs: Vec::new(),
        unreadable_refs: 0,
        wake: None,
    })
}

/// A context put in the cache by hand: no read of the card answers to its number.
fn loaded(context: workbench_protocol::views::QuestionGroupContextView) -> QuestionContext {
    QuestionContext::Loaded {
        request: 0,
        context: Box::new(context),
    }
}

fn screen_with_trio(size: egui::Vec2) -> Screen {
    let mut screen = screen_asking(size, trio(1));
    {
        let mut shared = screen.shared.lock().unwrap();
        // Context is read for a group that came from a lane.
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
        shared
            .cache
            .question_contexts
            .insert("qgroup-trio".into(), trio_context());
    }
    screen.harness.run_steps(4);
    screen
}

impl Screen {
    /// Puts `slot`'s heading tab in front (the tabs are named `n/3 Heading`).
    fn open_slot(&mut self, slot: usize) {
        let label = format!("{}/3 {}", slot + 1, TRIO[slot].0);
        self.harness.get_by_label_contains(&label).click();
        self.harness.run_steps(3);
    }

    fn answer_slot(&mut self, slot: usize, text: &str) {
        self.open_slot(slot);
        let input = self.harness.query_all_by_role(Role::MultilineTextInput);
        let mut inputs: Vec<_> = input.collect();
        inputs.sort_by(|a, b| a.rect().min.y.total_cmp(&b.rect().min.y));
        let target = inputs
            .into_iter()
            .rfind(|node| node.rect().max.y <= self.composer_top());
        let target = target.expect("the answer input is above the composer");
        target.focus();
        self.harness.run_steps(2);
        let target = self
            .harness
            .query_all_by_role(Role::MultilineTextInput)
            .find(|node| node.accesskit_node().is_focused())
            .expect("the answer input has the focus");
        target.type_text(text);
        self.harness.run_steps(3);
    }

    /// Send is not offered as an enabled button: shown disabled, or replaced by Next question.
    fn send_refused(&self) -> bool {
        self.harness
            .query_by_label("Send answers")
            .is_none_or(|send| send.accesskit_node().is_disabled())
    }

    fn send_disabled(&self) -> bool {
        self.harness
            .get_by_label("Send answers")
            .accesskit_node()
            .is_disabled()
    }
}

// Given: one group of three questions, the first answered
// When: the Send button is looked at, then the other two are answered
// Then: Send is refused until every question has an answer, and the one press sends one
//       command carrying all three answers with the revision each was read at
#[test]
fn a_group_is_sent_once_with_every_answer_and_only_when_complete() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen.harness.get_by_label_contains("0/3 typed");
    screen.answer_slot(0, "Production");
    assert!(screen.send_refused(), "one of three answers is not enough");
    screen.harness.get_by_label_contains("1/3 answers ready");
    screen.answer_slot(1, "Canary first");
    assert!(screen.send_refused());
    assert!(
        screen.answers_sent().is_empty(),
        "nothing leaves before Send"
    );
    screen.answer_slot(2, "#release");
    assert!(!screen.send_disabled());
    screen.harness.get_by_label("Send answers").click();
    screen.harness.run_steps(2);
    let actions = screen.settle();
    let commands: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Command {
                command: Command::Questions(AnswerUserQuestionGroup(group)),
                ..
            } => Some(group),
            _ => None,
        })
        .collect();
    let [group] = commands[..] else {
        panic!("exactly one command expected, got {}", commands.len());
    };
    assert_eq!(group.group_id.as_str(), "qgroup-trio");
    let sent: Vec<_> = group
        .answers
        .iter()
        .map(|a| {
            (
                a.question_id.to_string(),
                a.answer.as_str(),
                a.question_revision,
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            ("question-trio-0".to_owned(), "Production", Revision(7)),
            ("question-trio-1".to_owned(), "Canary first", Revision(7)),
            ("question-trio-2".to_owned(), "#release", Revision(7)),
        ]
    );
    // Sent once: the button stays refused while the core has not answered.
    assert!(screen.send_refused());
}

// Given: a group with the second answer typed
// When: the same revision arrives again, and the detail button opens the Questions tab
// Then: the typed answer is still there, in the conversation's card and in the tab's
#[test]
fn drafts_survive_a_resync_and_are_the_same_in_the_questions_tab() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen.answer_slot(1, "Canary first");
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.questions.clear();
        for question in trio(1) {
            shared.cache.snapshot(SnapshotItem::Question(question));
        }
    }
    screen.harness.run_steps(3);
    screen.open_slot(1);
    assert!(
        screen
            .harness
            .query_all_by_role(Role::MultilineTextInput)
            .any(|node| node.value().as_deref() == Some("Canary first")),
        "the draft was lost by the resync"
    );

    screen.harness.get_by_label("Question details").click();
    screen.harness.run_steps(4);
    let dock = &screen.harness.state().dock;
    let path = dock
        .find_tab(&CoreTab::Decisions)
        .expect("Decisions is in the dock");
    let leaf = dock.leaf(path.node_path()).unwrap();
    assert_eq!(leaf.tabs[leaf.active.0], CoreTab::Decisions);
    // The tab's card is the same group: its second question holds the typed answer too.
    let holding = screen
        .harness
        .query_all_by_role(Role::MultilineTextInput)
        .filter(|node| node.value().as_deref() == Some("Canary first"))
        .count();
    assert!(holding >= 1, "the Questions tab does not show the draft");
    // The conversation's card and the tab's list row and card all say so.
    assert!(
        screen
            .harness
            .query_all_by_label_contains("1/3 typed")
            .count()
            >= 2
    );
}

// Given: the first question of a group of three in front, with an answer typed
// When: Enter is pressed in the input
// Then: the next question comes forward and nothing is sent
#[test]
fn enter_goes_to_the_next_question_and_never_sends() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen.answer_slot(0, "Production");
    screen.harness.key_press(egui::Key::Enter);
    screen.harness.run_steps(4);
    screen.harness.get_by_label(TRIO[1].1);
    assert!(
        screen.harness.query_by_label(TRIO[0].1).is_none(),
        "the first question is still in front"
    );
    assert!(screen.answers_sent().is_empty());
}

// Given: a group of three with the open question answered and others still empty
// When: the card is looked at, Next question is pressed, and the rest are answered
// Then: Next question stands where Send answers would be refused and moves to the first
//       unanswered question after the open one (from the start once past the end), never
//       sending; Send answers is offered, enabled, only when every question has an answer
#[test]
fn next_question_replaces_a_refused_send_and_goes_to_the_next_unanswered_one() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen.answer_slot(0, "Production");
    screen.harness.get_by_label("Next question");
    assert!(screen.harness.query_by_label("Send answers").is_none());
    screen.harness.get_by_label("Next question").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(TRIO[1].1);
    assert!(
        screen.harness.query_by_label(TRIO[0].1).is_none(),
        "the first question is still in front"
    );

    // From the last question the first unanswered one is looked for from the start: the
    // first is answered, so it is the second.
    screen.answer_slot(2, "#release");
    screen.harness.get_by_label("Next question").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(TRIO[1].1);
    assert!(screen.harness.query_by_label(TRIO[2].1).is_none());

    screen.answer_slot(1, "Canary first");
    assert!(screen.harness.query_by_label("Next question").is_none());
    assert!(!screen.send_disabled(), "every question has an answer");
    assert!(screen.answers_sent().is_empty());
}

// Given: a group of three whose second and first questions are answered, the first in front
// When: Next question is pressed
// Then: the answered second question is skipped and the third comes forward
#[test]
fn next_question_skips_answered_questions() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen.answer_slot(1, "Canary first");
    screen.answer_slot(0, "Production");
    screen.harness.get_by_label("Next question").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(TRIO[2].1);
}

// Given: one open question
// When: an answer of exactly the limit is typed, and in another window one of one byte more
// Then: the first shows no warning and can be sent; the second shows that the limit is exceeded,
//       with the numbers, and Send is refused
#[test]
fn an_answer_over_the_limit_says_so_and_is_not_sent() {
    let limit = workbench_protocol::limits::MAX_QUESTION_ANSWER_BYTES;
    let typed = |len: usize| {
        let mut screen = screen_asking(
            egui::vec2(1440.0, 1500.0),
            vec![question("q-limit", "Which?", &[], 1)],
        );
        screen.harness.run_steps(3);
        screen.type_answer(0, &"a".repeat(len));
        screen
    };
    let screen = typed(limit);
    assert!(screen.harness.query_by_label_contains("too long").is_none());
    assert!(
        !screen
            .harness
            .get_by_label("Send answer")
            .accesskit_node()
            .is_disabled()
    );
    let screen = typed(limit + 1);
    screen.harness.get_by_label_contains(&format!(
        "Answer is too long: {} of {limit} bytes allowed (1 over)",
        limit + 1
    ));
    assert!(
        screen
            .harness
            .get_by_label("Send answer")
            .accesskit_node()
            .is_disabled()
    );
}

// Given: a group of three whose first question is answered
// When: the unanswered second question is put in front
// Then: there is no Next question, and Send answers is shown refused
#[test]
fn an_unanswered_open_question_keeps_the_refused_send() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen.answer_slot(0, "Production");
    screen.open_slot(1);
    assert!(screen.harness.query_by_label("Next question").is_none());
    assert!(screen.send_disabled());
}

// Given: a group of three with its lane's reports, the lead's note and a typed first answer
// When: the conversation's card is drawn, then the detail button opens the Questions tab
//       after the other answers were typed
// Then: both are captured (1/3 typed with Next question; 3/3 typed with Send allowed)
#[test]
fn capture_question_group_workflow() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1200.0));
    screen.answer_slot(0, "Production");
    screen.harness.get_by_label("Next question");
    assert!(screen.send_refused());
    screen.harness.get_by_label_contains("1/3 answers ready");
    screen.capture("group-conversation");

    screen.answer_slot(1, "Canary first");
    screen.answer_slot(2, "#release");
    screen.open_slot(0);
    screen.harness.get_by_label("Question details").click();
    screen.harness.run_steps(5);
    assert!(
        screen
            .harness
            .query_all_by_label_contains("3/3 typed")
            .count()
            >= 2
    );
    screen.capture("group-questions");
}

// Given: a group of three with the lead's note and the lane's reports, opened in Decisions
//        while it waited, and then answered by the person
// When: Decisions shows the sent group under Answered
// Then: it is the same card, read-only: the note, the reports, the heading tabs and each
//       question with the answer that was sent, and nothing to send
#[test]
fn a_sent_group_keeps_the_note_the_reports_and_the_heading_tabs() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen.harness.get_by_label("Question details").click();
    screen.harness.run_steps(4);
    {
        let mut shared = screen.shared.lock().unwrap();
        for (slot, answer) in ["Production", "Canary first", "#release"]
            .into_iter()
            .enumerate()
        {
            let id = format!("question-trio-{slot}");
            shared.cache.questions.get_mut(&id).unwrap().answer =
                Some(view(json!({"text": answer})));
        }
    }
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Answered · 1").click();
    screen.harness.run_steps(4);

    screen.harness.get_by_label_contains("Answered question");
    screen.harness.get_by_label_contains("Note from the lead");
    // The reports are folded under their heading; opened, they are the same as before.
    for header in screen
        .harness
        .query_all_by_label_contains("Reported before the questions (1)")
        .collect::<Vec<_>>()
    {
        header.click();
    }
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label_contains("Migration is staged; waiting on a release target.");
    assert!(
        screen
            .harness
            .query_all_by_label_contains("3/3 sent")
            .count()
            >= 2
    );
    screen.harness.get_by_label_contains("3/3 Notice ✓");
    screen
        .harness
        .get_by_label_contains("Answer sent: Production");
    assert!(screen.harness.query_by_label("Send answers").is_none());
    assert_eq!(
        screen
            .harness
            .query_all_by_role(Role::MultilineTextInput)
            .filter(|node| node.rect().max.y <= screen.composer_top())
            .count(),
        0,
        "a sent group has no answer input"
    );

    screen.open_slot(1);
    screen
        .harness
        .get_by_label_contains("Answer sent: Canary first");
}

// ---- The card's layout: folded parts, a frame that stays, heights the person chooses -------

/// The text shape that contains `needle` as it was painted last frame above the composer (see
/// [`Screen::in_dock`]), with the clip it was painted under: what the person sees, unlike the
/// accessibility bounds.
fn painted(screen: &Screen, needle: &str) -> Option<(egui::Rect, egui::Rect)> {
    painted_all(screen, needle).into_iter().next()
}

/// Every text shape [`painted`] could return, in the order they were painted.
fn painted_all(screen: &Screen, needle: &str) -> Vec<(egui::Rect, egui::Rect)> {
    let left = screen.harness.get_by_label("Message").rect().min.x - 48.0;
    screen
        .harness
        .output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text)
                if text.galley.text().contains(needle)
                    && text.visual_bounding_rect().min.x >= left =>
            {
                Some((text.visual_bounding_rect(), clipped.clip_rect))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn copying_question_text_still_works_after_the_reports_arrive() {
    let body = "Which branch should I use for the release?";
    let mut screen = screen_asking(
        egui::vec2(1440.0, 900.0),
        vec![question("trio", body, &["main", "release"], 1)],
    );
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .threads
        .get_mut("thr-1")
        .unwrap()
        .lane = true;
    screen.settle();
    screen.dock_node("Reading the lane's reports…");

    let point = |index| {
        screen
            .harness
            .output()
            .shapes
            .iter()
            .find_map(|clipped| {
                let egui::Shape::Text(text) = &clipped.shape else {
                    return None;
                };
                if text.galley.text() != body {
                    return None;
                }
                let pos = text.pos
                    + text
                        .galley
                        .pos_from_cursor(egui::text::CCursor::new(index))
                        .center()
                        .to_vec2();
                clipped.clip_rect.contains(pos).then_some(pos)
            })
            .expect("question text is painted")
    };
    let (a, b) = (point(6), point(12));
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    for event in [
        egui::Event::PointerMoved(a),
        button(a, true),
        egui::Event::PointerMoved(b),
        button(b, false),
    ] {
        screen.harness.event(event);
        screen.harness.step();
    }
    let copy = |screen: &mut Screen| {
        screen.harness.event(egui::Event::Copy);
        screen.harness.step();
        screen
            .harness
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
    };
    assert_eq!(copy(&mut screen).as_deref(), Some("branch"));

    let QuestionContext::Loaded { mut context, .. } = trio_context() else {
        unreachable!()
    };
    context.reports.clear();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .question_contexts
        .insert("qgroup-trio".into(), loaded(*context));
    screen.settle();
    assert!(screen.in_dock("Reading the lane's reports…").is_empty());
    assert_eq!(copy(&mut screen).as_deref(), Some("branch"));
}

impl Screen {
    /// Scrolls the card's question down to `end` and checks that the card's header and origin
    /// line stayed where they were, and that the question was painted only inside the card.
    fn read_in_frame(&mut self, end: &str) {
        let composer = self.composer_top();
        let header = self.harness.get_by_label("Question for you").rect();
        let origin = self.dock_node("Blocking · 0/1 typed").rect();
        for _ in 0..40 {
            if self.dock_node(end).rect().max.y <= composer {
                break;
            }
            self.dock_node("Send answer").scroll_down();
            self.harness.run_steps(3);
        }
        assert_eq!(self.harness.get_by_label("Question for you").rect(), header);
        assert_eq!(self.dock_node("Blocking · 0/1 typed").rect(), origin);
        let (_, clip) = painted(self, end).expect("the end of the question is painted");
        assert!(
            clip.min.y >= origin.max.y - 1.0 && clip.max.y <= composer,
            "{end} is painted outside the card: {clip:?}"
        );
    }

    /// Drags with the mouse from `from` by `by`, in the steps a person's pointer takes.
    fn drag_by(&mut self, from: egui::Pos2, by: egui::Vec2) {
        self.harness.hover_at(from);
        self.harness.run_steps(2);
        self.harness.drag_at(from);
        self.harness.run_steps(2);
        self.harness.hover_at(from + by);
        self.harness.run_steps(2);
        self.harness.drop_at(from + by);
        self.harness.run_steps(3);
    }
}

// Given: a group with the lead's note and the lane's reports before and after it
// When: the card is drawn, and then the reports before it are opened
// Then: the note is open and each part of the reports is folded under a heading that counts
//       them; opened, the reports are read, and the part stays open on the next frames
#[test]
fn the_lead_note_is_open_and_the_reports_are_folded_until_opened() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen
        .harness
        .get_by_label_contains("The lead checked this: ask the user for the target first.");
    screen
        .harness
        .get_by_label_contains("Reported after the questions (1)");
    for summary in [
        "Migration is staged",
        "Blocked on the three questions above",
    ] {
        assert!(
            screen.harness.query_by_label_contains(summary).is_none(),
            "{summary} is shown while its part is folded"
        );
    }

    screen
        .harness
        .get_by_label_contains("Reported before the questions (1)")
        .click();
    screen.harness.run_steps(4);
    screen.answer_slot(0, "Production");
    screen
        .harness
        .get_by_label_contains("Migration is staged; waiting on a release target.");
    assert!(
        screen
            .harness
            .query_by_label_contains("Blocked on the three questions above")
            .is_none(),
        "opening one part opened the other"
    );
}

// Given: a question longer than the card above the composer
// When: the question is scrolled to its end
// Then: the card's title and the line under it stay where they were, and what scrolls is
//       painted only inside the card, under that line and above the composer
#[test]
fn the_card_keeps_its_frame_and_header_while_its_question_scrolls() {
    let marker = "終端";
    let title = japanese_title("HEAD-OF-THE-QUESTION", 1800, marker);
    let mut screen = screen_asking(
        egui::vec2(900.0, 700.0),
        vec![question("q-long", &title, &["choice-a"], 1)],
    );
    screen.harness.run_steps(3);
    let header = screen.harness.get_by_label("Question for you").rect();
    let origin = screen.dock_node("Blocking · 0/1 typed").rect();
    let composer = screen.composer_top();

    for _ in 0..40 {
        if screen.dock_node(marker).rect().max.y <= composer {
            break;
        }
        screen.dock_node("Send answer").scroll_down();
        screen.harness.run_steps(3);
    }
    assert_eq!(
        screen.harness.get_by_label("Question for you").rect(),
        header
    );
    assert_eq!(screen.dock_node("Blocking · 0/1 typed").rect(), origin);
    let (_, clip) = painted(&screen, marker).expect("the end of the question is painted");
    assert!(
        clip.min.y >= origin.max.y - 1.0 && clip.max.y <= composer,
        "the scrolled part is painted outside the card: {clip:?}, under {origin:?}, above {composer}"
    );
}

// Given: a long question in the card above the composer
// When: the card's top edge is dragged up, and then far down
// Then: the card grows by what was dragged with its bottom and the composer where they were,
//       and it shrinks no lower than what keeps its frame and header; the next question in
//       its place starts at the usual height
#[test]
fn the_card_above_the_composer_is_made_taller_by_its_top_edge() {
    let title = japanese_title("HEAD", 1800, "END");
    let mut screen = screen_asking(
        egui::vec2(900.0, 900.0),
        vec![
            question("q-1", &title, &["choice-a"], 1),
            question("q-2", &title, &["choice-a"], 2),
        ],
    );
    screen.harness.run_steps(3);
    let card_top = |screen: &Screen| screen.harness.get_by_label("Question card height").rect();
    let before = card_top(&screen);
    let composer = screen.composer_top();
    let more = screen
        .harness
        .get_by_label("1 more question(s) waiting")
        .rect();

    screen.drag_by(before.center(), egui::vec2(0.0, -120.0));
    let taller = card_top(&screen);
    assert!(
        (before.min.y - taller.min.y - 120.0).abs() <= 3.0,
        "the top edge went from {before:?} to {taller:?}"
    );
    assert_eq!(screen.composer_top(), composer);
    assert_eq!(
        screen
            .harness
            .get_by_label("1 more question(s) waiting")
            .rect(),
        more
    );

    screen.drag_by(taller.center(), egui::vec2(0.0, 2000.0));
    let lowest = card_top(&screen);
    assert!(lowest.min.y > before.min.y, "the card did not shrink");
    let header = screen.harness.get_by_label("Question for you").rect();
    assert!(header.max.y < more.min.y, "the header is gone: {header:?}");

    // As tall as it goes, the card still leaves the button for the rest in view.
    screen.drag_by(lowest.center(), egui::vec2(0.0, -2000.0));
    let (button, clip) =
        painted(&screen, "1 more question(s) waiting").expect("the button for the rest is painted");
    assert!(
        clip.contains_rect(button) && button.max.y <= screen.composer_top(),
        "the button for the rest is cut off: {button:?} in {clip:?}"
    );
    let highest = card_top(&screen);
    screen.drag_by(
        highest.center(),
        egui::vec2(0.0, lowest.min.y - 150.0 - highest.min.y),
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
    screen.confirm(question("q-1", &title, &["choice-a"], 1));
    let next = card_top(&screen);
    // The card takes the room the button for the rest left, so it starts where it did at first.
    assert!(
        (next.min.y - before.min.y).abs() <= 2.0,
        "the next question kept the height chosen for the first: {next:?} vs {before:?}"
    );
}

// Given: two long questions waiting above the composer
// When: their list is opened, the newer is picked and read to its end, and then answered
// Then: the picked card keeps its frame and header still while it scrolls, with the list and
//       its button in view; once answered, the older comes back in the same fixed frame and,
//       with nothing else waiting, without the list or its button
#[test]
fn the_waiting_list_keeps_the_picked_card_in_its_frame() {
    let first = japanese_title("FIRST-HEAD", 1800, "FIRST-END");
    let second = japanese_title("SECOND-HEAD", 1800, "SECOND-END");
    let older = question("q-1", &first, &["choice-a"], 1);
    let newer = question("q-2", &second, &["choice-a"], 2);
    let mut screen = screen_asking(egui::vec2(900.0, 900.0), vec![older, newer.clone()]);
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("1 more question(s) waiting")
        .click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("About q-2").click();
    screen.harness.run_steps(3);
    let composer = screen.composer_top();

    let read_to_the_end = |screen: &mut Screen, end: &str| screen.read_in_frame(end);
    read_to_the_end(&mut screen, "SECOND-END");
    screen.capture("question-card-native-waiting-list");
    assert!(screen.in_dock("FIRST-HEAD").is_empty());
    for label in ["About q-1", "Show the oldest question only"] {
        let (rect, clip) = painted(&screen, label).unwrap_or_else(|| panic!("{label} is gone"));
        assert!(
            clip.contains_rect(rect) && rect.max.y <= composer,
            "{label} is cut off: {rect:?} in {clip:?}"
        );
    }

    screen.dock_node("choice-a").scroll_to_me();
    screen.harness.run_steps(3);
    screen.dock_node("choice-a").click();
    screen.harness.run_steps(2);
    screen.dock_node("Send answer").scroll_to_me();
    screen.harness.run_steps(3);
    screen.dock_node("Send answer").click();
    screen.harness.run_steps(2);
    assert_eq!(screen.answers_sent().len(), 1);
    screen.confirm(newer);
    assert!(screen.in_dock("SECOND-HEAD").is_empty());
    read_to_the_end(&mut screen, "FIRST-END");
    for label in [
        "Show the oldest question only",
        "1 more question(s) waiting",
    ] {
        assert!(
            screen.harness.query_by_label(label).is_none(),
            "{label} stayed"
        );
    }
    assert_eq!(screen.in_dock("About q-1").len(), 1, "the list stayed");
}

// Given: three long questions waiting, with the card's room between about 220 points and
//        enough for the whole list
// When: the list of the waiting ones is opened, the newest is picked and read to its end
// Then: the card keeps its frame and header still at every height; the list has as many rows
//       as fit (never an open list without a row: with none, the groups come in a menu), and
//       the list and its button are painted above the composer
#[test]
fn the_waiting_list_gives_way_to_the_card_frame() {
    let questions: Vec<_> = (1..=3)
        .map(|n| {
            let title = japanese_title(&format!("HEAD-{n}"), 1800, &format!("END-{n}"));
            question(&format!("q-{n}"), &title, &["choice-a"], n)
        })
        .collect();
    let mut rooms = Vec::new();
    let mut toggles = Vec::new();
    for height in [660.0, 700.0, 760.0, 900.0, 1200.0] {
        let mut screen = screen_asking(egui::vec2(900.0, height), questions.clone());
        screen.harness.run_steps(3);
        let composer = screen.composer_top();
        let dock_top = screen.harness.get_by_label("Question for you").rect().min.y;
        rooms.push((height, composer - dock_top));
        screen
            .harness
            .get_by_label("2 more question(s) waiting")
            .click();
        screen.harness.run_steps(3);
        let rows: Vec<_> = screen
            .harness
            .query_all_by_label("About q-3")
            .map(|node| node.rect())
            .collect();
        assert_eq!(rows.len(), 1, "at {height}: the newest is offered once");
        screen.harness.get_by_label("About q-3").scroll_to_me();
        screen.harness.run_steps(3);
        screen.harness.get_by_label("About q-3").click();
        screen.harness.run_steps(4);
        assert!(
            painted(&screen, "HEAD-3").is_some(),
            "at {height}: the picked question is not in the card"
        );
        screen.read_in_frame("END-3");
        // An open list shows at least one row, under the card; otherwise the button still
        // offers the groups.
        let toggle = if screen
            .harness
            .query_by_label("Show the oldest question only")
            .is_some()
        {
            let (_, body) = painted(&screen, "END-3").unwrap();
            let row = painted_all(&screen, "About q-3")
                .into_iter()
                .find(|(row, clip)| {
                    row.min.y >= body.max.y && clip.contains_rect(*row) && row.max.y <= composer
                });
            assert!(row.is_some(), "at {height}: the open list shows no row");
            "Show the oldest question only"
        } else {
            "2 more question(s) waiting"
        };
        let (button, clip) = painted(&screen, toggle).expect("the list's button is painted");
        assert!(
            clip.contains_rect(button) && button.max.y <= composer,
            "at {height}: {toggle} is cut off: {button:?} in {clip:?}"
        );
        toggles.push(toggle);
        if height == 660.0 {
            screen.capture("question-card-native-waiting-list-short");
        }
    }
    assert!(
        rooms.iter().any(|(_, room)| (200.0..=240.0).contains(room)),
        "no case near 220 points: {rooms:?}"
    );
    assert!(
        toggles.contains(&"2 more question(s) waiting")
            && toggles.contains(&"Show the oldest question only"),
        "both the menu and the open list are met: {toggles:?} at {rooms:?}"
    );
}

// Given: a group whose reports before the questions are opened in the conversation's card
// When: its details open Decisions beside the conversation
// Then: the card there shows them open too
#[test]
fn a_part_opened_in_one_place_is_open_in_the_other() {
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    screen
        .harness
        .get_by_label_contains("Reported before the questions (1)")
        .click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Question details").click();
    screen.harness.run_steps(4);
    assert_eq!(screen.front_of_leaf(CoreTab::Decisions), CoreTab::Decisions);
    assert_eq!(
        screen
            .harness
            .query_all_by_label_contains("Migration is staged; waiting on a release target.")
            .count(),
        2,
        "the conversation's card and the one in Decisions"
    );
}

// Given: an open question in the card above the composer
// When: the corner at the bottom right of its answer input is dragged down
// Then: the input grows by what was dragged, and dragging up gives back no less than its
//       two rows
#[test]
fn the_answer_input_is_made_taller_by_its_corner() {
    let mut screen = screen_asking(
        egui::vec2(1440.0, 1500.0),
        vec![question("q-1", "Which branch should I use?", &[], 1)],
    );
    screen.harness.run_steps(3);
    let input = |screen: &Screen| screen.answer_inputs()[0].rect();
    let before = input(&screen);
    let corner = screen.harness.get_by_label("Answer height").rect().center();

    screen.drag_by(corner, egui::vec2(0.0, 80.0));
    let taller = input(&screen);
    assert!(
        (taller.height() - before.height() - 80.0).abs() <= 3.0,
        "the input went from {before:?} to {taller:?}"
    );
    // The card stands on the composer: it grows upwards and the input's bottom stays.
    assert!(
        (taller.max.y - before.max.y).abs() < 1.0,
        "{taller:?} vs {before:?}"
    );

    let corner = screen.harness.get_by_label("Answer height").rect().center();
    screen.drag_by(corner, egui::vec2(0.0, -400.0));
    assert_eq!(input(&screen).height(), before.height());
}

// Given: a group of three with the lead's note and the lane's reports, in a wide window and in
//        a narrow one
// When: the conversation shows it above the composer
// Then: the card's buttons stay inside the window, with the short name for the details in the
//       narrow one; both are captured
#[test]
fn capture_the_question_card_wide_and_narrow() {
    for (size, name, details) in [
        (
            egui::vec2(1440.0, 900.0),
            "question-card-native-wide",
            "Question details",
        ),
        (
            egui::vec2(680.0, 800.0),
            "question-card-native-narrow",
            "Details",
        ),
        (
            egui::vec2(560.0, 760.0),
            "question-card-native-narrowest",
            "Details",
        ),
    ] {
        let mut screen = screen_with_trio(size);
        screen.harness.run_steps(4);
        let button = screen.harness.get_by_label(details).rect();
        let send = screen.dock_node("answers ready").rect();
        for rect in [button, send] {
            assert!(
                rect.min.x >= -1.0 && rect.max.x <= size.x + 1.0,
                "{rect:?} sticks out of a window {} wide",
                size.x
            );
        }
        screen.capture(name);
    }
}

// Given: two unanswered questions of an earlier version in this conversation, and one in another
// When: the conversation is drawn, and then the Questions tab
// Then: the conversation says how many cannot be answered and that the agent has to ask again
#[test]
fn old_pending_questions_are_told_to_the_conversation_they_belong_to() {
    use crate::core_client::cache::LegacyQuestions;
    use workbench_protocol::views::LegacyPendingQuestionsEntry;
    let mut screen = screen_asking(egui::vec2(1440.0, 900.0), Vec::new());
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.legacy_questions = Some(LegacyQuestions::Loaded(vec![
            LegacyPendingQuestionsEntry {
                thread: Some(ThreadId::new("thr-1").unwrap()),
                lane: false,
                count: 2,
            },
            LegacyPendingQuestionsEntry {
                thread: Some(ThreadId::new("thr-other").unwrap()),
                lane: true,
                count: 1,
            },
        ]));
    }
    screen.harness.run_steps(4);

    screen
        .harness
        .get_by_label_contains("2 unanswered question(s) from before the update");
    assert!(
        screen
            .harness
            .query_by_label_contains("1 unanswered question(s) from before the update")
            .is_none(),
        "another conversation's questions are not told here"
    );
}

// Given: 70 conversations with old pending questions, the open one listed last
// When: the conversation is drawn
// Then: its own count is told, whatever place it has in the listing
#[test]
fn old_pending_questions_of_the_last_listed_conversation_are_told() {
    use crate::core_client::cache::LegacyQuestions;
    use workbench_protocol::views::LegacyPendingQuestionsEntry;
    let mut screen = screen_asking(egui::vec2(1440.0, 900.0), Vec::new());
    {
        let mut shared = screen.shared.lock().unwrap();
        let mut entries: Vec<_> = (2..=70)
            .map(|n| LegacyPendingQuestionsEntry {
                thread: Some(ThreadId::new(format!("thr-other-{n}")).unwrap()),
                lane: false,
                count: 1,
            })
            .collect();
        entries.push(LegacyPendingQuestionsEntry {
            thread: Some(ThreadId::new("thr-1").unwrap()),
            lane: false,
            count: 3,
        });
        shared.cache.legacy_questions = Some(LegacyQuestions::Loaded(entries));
    }
    screen.harness.run_steps(4);

    screen
        .harness
        .get_by_label_contains("3 unanswered question(s) from before the update");
}

// Given: a group whose lane has three reports the core found but could not read
// When: the card is drawn, with and without readable reports around the group
// Then: one warning line says how many, above the question and once, and the question can
//       still be answered
#[test]
fn unreadable_lane_reports_are_warned_once_and_the_question_stays_answerable() {
    const WARNING: &str = "3 of the lane's reports could not be read";
    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    assert!(
        screen.harness.query_by_label_contains(WARNING).is_none(),
        "nothing is said while every report could be read"
    );

    for readable in [true, false] {
        let QuestionContext::Loaded { mut context, .. } = trio_context() else {
            unreachable!()
        };
        context.unreadable_reports = 3;
        if !readable {
            context.reports.clear();
        }
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .question_contexts
            .insert("qgroup-trio".into(), loaded(*context));
        screen.settle();
        assert_eq!(
            screen.harness.query_all_by_label_contains(WARNING).count(),
            1,
            "readable reports shown: {readable}"
        );
    }
    screen.answer_slot(0, "Production");
    screen.harness.get_by_label_contains("1/3 answers ready");
}

// Given: a group of five questions whose title and bodies are Japanese and at the 4,096-byte
//        maximum, as the core's views carry them
// When: each question's tab is opened and its card read to the end
// Then: the title and that body are shown whole, and the end of the body comes into view above
//       the composer
#[test]
fn a_group_at_the_maximum_length_is_shown_whole() {
    let title = japanese_title("見出し", 4096, "TITLE");
    let bodies: Vec<_> = (0..5)
        .map(|i| japanese_title("本文", 4096, &format!("BODY-{i}")))
        .collect();
    let mut screen = screen_asking(egui::vec2(900.0, 700.0), vec![]);
    for (index, body) in bodies.iter().enumerate() {
        let mut sent = question(&format!("q-{index}"), body, &[], index as u64 + 1);
        sent.group.id = QuestionGroupId::new("qgroup-max").unwrap();
        sent.group.title = title.clone();
        sent.group.index = index as u32;
        sent.group.size = 5;
        sent.heading = format!("Part {index}");
        sent.validate().unwrap();
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .snapshot(SnapshotItem::Question(sent));
    }
    screen.harness.run_steps(3);
    for (index, body) in bodies.iter().enumerate() {
        // The tabs scroll with the card, so the next one is out of sight: activate it directly.
        screen.dock_node(&format!("Part {index}")).click_accesskit();
        screen.harness.run_steps(3);
        let composer = screen.composer_top();
        let dock_top = screen.harness.get_by_label("Question for you").rect().min.y;
        for (end, whole) in [("TITLE", &title), (&format!("BODY-{index}"), body)] {
            let shown = screen.dock_node(end);
            let text = shown.accesskit_node().label().or_else(|| shown.value());
            assert_eq!(text.as_deref(), Some(whole.as_str()), "{end} is cut");
        }
        let end = format!("BODY-{index}");
        let mut reached = false;
        for _ in 0..60 {
            let rect = screen.dock_node(&end).rect();
            if rect.max.y > dock_top + 4.0 && rect.max.y <= composer {
                reached = true;
                break;
            }
            screen.dock_node("Send answers").scroll_down();
            screen.harness.run_steps(3);
        }
        assert!(reached, "the end of body {index} never came into view");
    }
}

// Given: a card that asked for its context, and a client queue of one action
// When: the card asks again into a full queue, the queue drains, and later the cut is replaced
// Then: the read that did not fit is asked again and sent once; the one left out while the cut
//       is replaced stays asked
#[test]
fn only_a_context_read_that_did_not_fit_the_queue_is_forgotten() {
    let mut screen = screen_from_outbox(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        1,
        |shared| {
            shared.cache.questions.clear();
            for question in trio(1) {
                shared.cache.snapshot(SnapshotItem::Question(question));
            }
        },
    );
    screen.settle();
    let group = QuestionGroupId::new("qgroup-trio").unwrap();
    let asked = |screen: &Screen| {
        let questions = &screen.harness.state().conversation.questions;
        questions.context_requested(&group)
    };
    let drain = |screen: &mut Screen| {
        let mut reads = 0;
        while let Ok(action) = screen.actions.try_recv() {
            reads += usize::from(matches!(action, Action::QuestionContext { .. }));
        }
        reads
    };
    // With room for one action, a frame's read may find the queue taken and be asked again.
    for _ in 0..5 {
        drain(&mut screen);
        screen.harness.step();
    }
    assert!(asked(&screen));

    // The read is answered and the tick passes: the card, shown in full, asks again.
    drain(&mut screen);
    let start = web_time::Instant::now();
    let elapsed = Arc::new(Mutex::new(std::time::Duration::ZERO));
    let clock = elapsed.clone();
    screen.harness.state_mut().conversation.questions.set_clock(
        crate::core_client::tool_activity::Clock::from_fn(move || start + *clock.lock().unwrap()),
    );
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .question_contexts
        .insert(
            "qgroup-trio".into(),
            QuestionContext::Failed {
                request: u64::MAX,
                reason: "answered".into(),
            },
        );
    *elapsed.lock().unwrap() = crate::core_client::features::lanes::BOARD_TICK * 2;
    let filler = Action::Receipts(ThreadId::new("filler").unwrap());
    screen.harness.state().actions.try_send(filler).unwrap();
    screen.harness.step();

    let mut reads = drain(&mut screen);
    assert_eq!(reads, 0, "the read did not fit the queue");
    for _ in 0..5 {
        screen.harness.step();
        reads += drain(&mut screen);
    }
    assert_eq!(reads, 1);

    // A card drawn while the cut is replaced asks for nothing, so only the effect of a frame
    // the resync overtook meets the drop: it is handed to the sink here.
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.begin_resync_at(web_time::Instant::now());
        let window = screen.harness.state_mut();
        let thread = ThreadId::new("thr-1").unwrap();
        crate::core_client::apply_effect(
            &window.actions,
            &mut window.dock,
            &mut window.side,
            &mut window.conversation,
            &mut window.run_tabs,
            &window.subagents,
            &mut shared,
            shell::Effect::Send(Box::new(Action::QuestionContext {
                thread,
                group: group.clone(),
                request: 99,
                projection: 0,
            })),
        );
    }
    assert_eq!(drain(&mut screen), 0);
    assert!(asked(&screen), "left out on purpose, not forgotten");
}

// Given: a question card whose lane reported a page of the selected conversation
// When: the page is read for the chip and the window's helper, played by hand, captures it
// Then: the chip shows the picture
#[cfg(target_os = "linux")]
#[test]
fn the_question_cards_page_gets_its_picture_through_the_snapshot_path() {
    use crate::core_client::connection::html_artifact::HtmlAction;
    use crate::core_client::features::Feature;
    use crate::core_client::local_preview::{LocalPreview, fake::Served};

    let mut screen = screen_with_trio(egui::vec2(1440.0, 1500.0));
    let (wake, woken) = std::sync::mpsc::channel();
    {
        let mut shared = screen.shared.lock().unwrap();
        let QuestionContext::Loaded { mut context, .. } = trio_context() else {
            unreachable!("the fixture is loaded");
        };
        context.reports[0].refs = vec![view(json!({
            "claim": {"kind": "artifact", "id": "page"},
            "resolution": {"state": "artifact", "metadata": {
                "reference": {"project": "proj-1", "thread": "thr-1", "artifact_id": "page",
                    "digest": "0".repeat(64)},
                "title": "page.html", "media_type": "text/html", "byte_len": 11,
            }},
        }))];
        shared
            .cache
            .question_contexts
            .insert("qgroup-trio".into(), loaded(*context));
        let browser = shared.features.browser_mut().expect("the browser feature");
        Feature::reset(browser);
        browser.configure_preview(
            std::env::temp_dir(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        );
        browser.attach_test_preview(LocalPreview::detached());
    }
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label_contains("Reported before the questions")
        .click();

    let png = {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(8, 4, image::Rgba([0, 0, 0, 255]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    };
    let mut captured = false;
    for _ in 0..20 {
        screen.harness.run_steps(2);
        while let Ok(action) = screen.actions.try_recv() {
            if let Action::Html(HtmlAction::Snapshot(scope, artifact)) = action {
                let page = Ok((artifact, b"<p>page</p>".to_vec()));
                screen
                    .shared
                    .lock()
                    .unwrap()
                    .features
                    .html_read(scope, page);
            }
        }
        let mut shared = screen.shared.lock().unwrap();
        let browser = shared.features.browser_mut().expect("the browser feature");
        let preview = browser.test_preview().expect("the fake owner");
        while let Some(served) = preview.serve_next() {
            if let Served::Snapshot { tab, html } = served {
                assert_eq!(html, b"<p>page</p>");
                preview.answer_snapshot(tab, Ok(png.clone()));
                captured = true;
            }
        }
        if captured {
            break;
        }
    }
    assert!(captured, "the chip asked for a picture of the page");
    screen.harness.run_steps(2);
    // The picture is reduced on a thread of its own, which wakes the window when it ends.
    while screen
        .harness
        .query_by_label("Preview of page.html")
        .is_none()
    {
        woken.recv().expect("the reduction signals when it ends");
        screen.harness.run_steps(2);
    }
}

// Given: a question card whose context read failed
// When: its thread is known not to be a lane, and when it is one
// Then: only the lane's card says so: an ordinary question card keeps its layout
#[test]
fn a_failed_context_read_is_said_only_on_a_lanes_card() {
    const WARNING: &str = "Could not read the lane's reports: refused";
    let mut screen = screen_asking(egui::vec2(1440.0, 900.0), trio(1));
    for lane in [false, true] {
        {
            let mut shared = screen.shared.lock().unwrap();
            shared.cache.threads.get_mut("thr-1").unwrap().lane = lane;
            shared.cache.question_contexts.insert(
                "qgroup-trio".into(),
                QuestionContext::Failed {
                    request: 0,
                    reason: "refused".into(),
                },
            );
        }
        screen.harness.run_steps(3);
        assert_eq!(
            screen.harness.query_by_label(WARNING).is_some(),
            lane,
            "lane: {lane}"
        );
    }
}
