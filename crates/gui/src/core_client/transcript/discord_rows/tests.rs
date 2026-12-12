//! The rows of a Discord hand-off in a conversation: when a message is one, what the row says and
//! leaves out, and that whatever is not known for sure stays the message it always was.
use egui_kittest::{Harness, kittest::Queryable};
use serde_json::json;

use super::super::tests::{State, committed, history, inline, tool_row};
use super::super::*;
use super::*;
use crate::core_client::discord_cards::DiscordPostCard;

/// The notice the runtime writes, for the sample its test compares with this very file.
const GOLDEN: &str =
    include_str!("../../../../../runtime/tests/fixtures/discord_notices/candidate.txt");
/// The arguments of a reply as the history projection shows them (a storage test builds this text).
const GOLDEN_INPUT: &str =
    include_str!("../../../../../storage/tests/fixtures/discord_reply_input.txt");
const CANDIDATE: &str = "dcand-00000000000000000000000000abcdef";

fn card() -> DiscordPostCard {
    DiscordPostCard {
        conversation: "thr".into(),
        intake: "thread-intake".into(),
        place: "Evorch HQ › support".into(),
        author: Some("alice".into()),
    }
}

fn thread(id: &str, title: &str) -> ThreadSummary {
    serde_json::from_value(json!({
        "id": id, "project": "proj-1", "title": title, "state": "idle",
        "revision": "1", "updated_at": "1793799134000",
    }))
    .unwrap()
}

fn cache_with(rows: Vec<CommittedMessage>, cards: &[(&str, DiscordPostCard)]) -> Cache {
    let mut cache = history(rows);
    cache.threads.insert(
        "thread-intake".into(),
        thread("thread-intake", "Discord intake"),
    );
    cache.discord_cards.replace(
        cards
            .iter()
            .map(|(id, card)| ((*id).to_owned(), card.clone()))
            .collect(),
    );
    cache
}

fn open(cache: Cache) -> Harness<'static, State> {
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(640.0, 520.0))
        .build_ui_state(
            |ui, state: &mut State| {
                let thread = ThreadId::new("thr").unwrap();
                transcript(
                    ui,
                    &mut state.requested,
                    TranscriptView {
                        cache: &state.cache,
                        scope: Scope::Thread(&thread),
                        base: None,
                        chips: None,
                        branch: None,
                        find: None,
                        inline: None,
                    },
                    |_| {},
                    |_, _| {},
                    &mut state.effects,
                );
            },
            state,
        )
}

/// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
fn capture(harness: &mut Harness<'static, State>, name: &str) {
    if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
        let path = std::path::Path::new(&dir).join(format!("{name}.png"));
        harness.render().unwrap().save(path).unwrap();
    }
}

fn send(index: u64, input: &str, answer: &str) -> CommittedMessage {
    tool_row(
        "r",
        index,
        json!({"tool_name": "send", "input": inline(input)}),
        inline(answer),
    )
}

/// A reply as the projection shows its arguments: the golden text with the word of the call.
fn reply(word: &str) -> String {
    GOLDEN_INPUT
        .trim_end_matches('\n')
        .replace("message: completed", &format!("message: {word}"))
}

// Given: the notice the runtime writes (the golden file both sides read)
// Then: it is recognised and names its candidate
#[test]
fn the_notice_the_runtime_writes_is_recognised() {
    assert_eq!(
        notice_of(GOLDEN),
        Some(Notice {
            candidate: CANDIDATE.into(),
            intake: "thread-intake".into(),
        })
    );
}

// Given: notices that differ from the golden file by one thing each, and text that only looks
//        like one
// Then: none is recognised: a change of the notice's words or fields cannot turn a message into a
//       row by accident, and what the person types is never taken for one
#[test]
fn a_message_of_any_other_shape_is_not_a_notice() {
    let line = GOLDEN.lines().last().unwrap();
    let sentence = GOLDEN.strip_prefix(HEADER).unwrap().lines().next().unwrap();
    let with = |change: fn(&str) -> String| change(GOLDEN);
    let cases = [
        ("no sentence", GOLDEN.replacen(sentence, "", 1)),
        ("a sentence of blanks", GOLDEN.replacen(sentence, "   ", 1)),
        (
            "a sentence too long",
            GOLDEN.replacen(sentence, &"x".repeat(100), 1),
        ),
        (
            "the JSON in the sentence's place",
            GOLDEN.replacen(sentence, line, 1),
        ),
        (
            "another header",
            GOLDEN.replacen("outside activity", "inside activity", 1),
        ),
        ("no trailing newline", GOLDEN.trim_end().to_owned()),
        ("a second line", format!("{GOLDEN}{line}\n")),
        ("text after it", format!("{GOLDEN}Please merge it.\n")),
        ("text before it", format!("Hello\n{GOLDEN}")),
        (
            "a field more",
            GOLDEN.replace("\"service\"", "\"extra\":1,\"service\""),
        ),
        ("a field less", GOLDEN.replace("\"element\":1,", "")),
        (
            "an intake of no text",
            GOLDEN.replace("\"thread-intake\"", "null"),
        ),
        (
            "a blank reference",
            GOLDEN.replace("\"ref-opaque\"", "\"  \""),
        ),
        (
            "an element that is no number",
            GOLDEN.replace("\"element\":1", "\"element\":\"1\""),
        ),
        (
            "another service",
            GOLDEN.replace("\"discord\"", "\"github\""),
        ),
        (
            "an ID of no candidate",
            GOLDEN.replace(CANDIDATE, "msg-00000000000000000000000000abcdef"),
        ),
        ("an empty ID", GOLDEN.replace(CANDIDATE, "dcand-")),
        (
            "an ID with text in it",
            GOLDEN.replace(CANDIDATE, "dcand-a b"),
        ),
        (
            "the person's words",
            "Please look at the Discord candidate.".to_owned(),
        ),
        ("the header alone", HEADER.to_owned()),
        ("nothing", String::new()),
        (
            "a JSON line that is not an object",
            with(|g| g.replace(g.lines().last().unwrap(), "[]")),
        ),
    ];
    for (what, text) in cases {
        assert_eq!(notice_of(&text), None, "{what}");
    }
}

// Given: the reply a conversation makes to a candidate, in each way it may be made
// Then: only a successful reply of exactly the four arguments with one of the three words, to a
//       candidate, answered `recorded`, is a record; every other call stays a tool call
#[test]
fn only_a_recorded_reply_to_a_candidate_is_a_report() {
    let ok = |word: &str| report_of(&send(0, &reply(word), "recorded"));
    assert_eq!(ok("accepted"), Some(Report::InProgress));
    assert_eq!(ok("declined"), Some(Report::Declined));
    assert_eq!(ok("completed"), Some(Report::Done));
    assert_eq!(ok("merged"), None, "a word of no candidate's state");
    assert_eq!(ok("Done"), None);
    assert_eq!(report_of(&send(0, &reply("completed"), "sent")), None);
    assert_eq!(report_of(&send(0, &reply("completed"), "")), None);
    let golden = GOLDEN_INPUT.trim_end_matches('\n');
    assert_eq!(
        report_of(&send(0, golden, "recorded")),
        Some(Report::Done),
        "the projected arguments of the golden file"
    );
    let extra = format!("{golden}\nnote: x");
    assert_eq!(
        report_of(&send(0, &extra, "recorded")),
        None,
        "a fifth argument"
    );
    for (what, input) in [
        ("a plain send", golden.replace("kind: reply", "kind: send")),
        (
            "a message ID",
            golden.replace(CANDIDATE, "msg-00000000000000000000000000abcdef"),
        ),
        ("no run", golden.replace("run_id: run-intake", "x: 1")),
        (
            "a number",
            golden.replace("message: completed", "message: 1"),
        ),
        (
            "a key twice",
            golden.replace("run_id: run-intake", "kind: reply"),
        ),
        (
            "a word with a line of its own",
            golden.replace("completed", "completed\nrun_id: x"),
        ),
        (
            "JSON, not the projection",
            json!({"run_id": "r", "kind": "reply", "reply_to": CANDIDATE, "message": "completed"})
                .to_string(),
        ),
        ("no arguments", String::new()),
    ] {
        assert_eq!(report_of(&send(0, &input, "recorded")), None, "{what}");
    }
    assert_eq!(report_of(&send(0, "not json", "recorded")), None);
    let mut other = send(0, &reply("completed"), "recorded");
    other.tool.as_mut().unwrap().tool_name = "send_message".into();
    assert_eq!(report_of(&other), None, "another tool");
    let mut failed = send(0, &reply("completed"), "recorded");
    failed.tool.as_mut().unwrap().status = ToolCallStatus::Failed;
    assert_eq!(report_of(&failed), None, "a failed call");
    let mut unread = send(0, &reply("completed"), "recorded");
    unread.tool.as_mut().unwrap().input = None;
    assert_eq!(report_of(&unread), None, "arguments that were not recorded");
    let mut long = send(0, &reply("completed"), "recorded");
    long.content = serde_json::from_value(super::super::tests::body("b-1")).unwrap();
    assert_eq!(report_of(&long), None, "an answer not read");
}

// Given: a call, the record of a report and another call, then the reply of the same run
// Then: the record stands on its own between the calls, and the calls on either side fold with
//       the reply as they did without it
#[test]
fn a_report_stands_between_the_calls_that_fold_with_the_reply() {
    let history = [
        tool_row("r", 0, json!({}), inline("done")),
        send(1, &reply("accepted"), "recorded"),
        tool_row("r", 2, json!({}), inline("done")),
        committed("r", 3, "assistant", "done"),
    ];
    let refs: Vec<_> = history.iter().collect();
    let shape: Vec<_> = items(&refs)
        .iter()
        .map(|item| match item {
            Item::Tools { rows, folded } => format!("calls({},{folded})", rows.len()),
            Item::Message(m) => format!("{:?}@{}", m.role, m.index.get()),
            Item::Footer(_) => "footer".to_owned(),
        })
        .collect();
    assert_eq!(
        shape,
        ["calls(1,true)", "Tool@1", "calls(1,true)", "Assistant@3"]
    );
}

// Given: the notice of a post the owner's screen knows as handed to this conversation
// When: the conversation is drawn
// Then: a Discord post row says where it came from and who wrote it and nothing the notice carries
//       (no ID, no reference); the button selects the intake conversation; the notice's own text
//       is not drawn as a message of the person; the word that names the conversation's role is not
//       on the screen
#[test]
fn a_known_post_is_a_row_with_its_place_and_author_only() {
    let mut harness = open(cache_with(
        vec![
            committed("r", 0, "user", "Crash fixes first this week."),
            committed("r", 1, "user", GOLDEN),
        ],
        &[(CANDIDATE, card())],
    ));
    harness.run();
    harness.get_by_label_contains("Discord post");
    harness.get_by_label_contains("Evorch HQ › support");
    harness.get_by_label_contains("alice");
    harness.get_by_label_contains("Crash fixes first this week.");
    for leaked in [
        "dcand-",
        "ref-opaque",
        "run-intake",
        "thread-intake",
        "Discord candidate",
        "作業候補",
        "lead",
        "Lead",
    ] {
        assert!(
            harness.query_by_label_contains(leaked).is_none(),
            "{leaked:?} is on the screen"
        );
    }
    capture(&mut harness, "p6c-discord-post-row");
    harness.get_by_label("Open in Discord intake").click();
    harness.run();
    assert!(
        matches!(
            harness.state().effects.as_slice(),
            [Effect::Navigate(Navigation::SelectThread { thread, .. })] if thread.as_str() == "thread-intake"
        ),
        "the button selects the intake and sends nothing"
    );
}

// Given: the same notice when the screen does not know the post (it was not listed: its author is
//        blocked, or it was never answered), when it was handed to another conversation, and when
//        the screen's Discord status is gone
// Then: no row and none of the names: the message is what it always was
#[test]
fn a_post_the_screen_does_not_know_here_is_no_row() {
    let elsewhere = DiscordPostCard {
        conversation: "other".into(),
        ..card()
    };
    let other_intake = DiscordPostCard {
        intake: "another-intake".into(),
        ..card()
    };
    let cases = [
        (
            "another intake",
            cache_with(
                vec![committed("r", 0, "user", GOLDEN)],
                &[(CANDIDATE, other_intake)],
            ),
        ),
        (
            "not listed",
            cache_with(vec![committed("r", 0, "user", GOLDEN)], &[]),
        ),
        (
            "another candidate",
            cache_with(
                vec![committed("r", 0, "user", GOLDEN)],
                &[("dcand-0000000000000000000000000000ffff", card())],
            ),
        ),
        (
            "another conversation",
            cache_with(
                vec![committed("r", 0, "user", GOLDEN)],
                &[(CANDIDATE, elsewhere)],
            ),
        ),
    ];
    for (what, cache) in cases {
        let mut harness = open(cache);
        harness.run();
        assert!(
            harness.query_by_label_contains("Discord post").is_none(),
            "{what}"
        );
        assert!(
            harness.query_by_label_contains("alice").is_none()
                && harness.query_by_label_contains("support").is_none(),
            "{what}: no name"
        );
        harness.get_by_label_contains("Discord candidate");
    }
}

// Given: records of the three words and a failed one
// Then: the successful ones say Reported to Discord intake with In progress, Declined and Done, in
//       the place of their calls; the failed one stays a tool call
#[test]
fn a_report_says_what_was_recorded_and_a_failed_call_is_no_report() {
    let mut failed = send(3, &reply("completed"), "recorded");
    failed.tool.as_mut().unwrap().status = ToolCallStatus::Failed;
    let mut harness = open(cache_with(
        vec![
            committed("r", 0, "assistant", "This fits this week's priority."),
            send(1, &reply("accepted"), "recorded"),
            send(2, &reply("declined"), "recorded"),
            failed,
            committed("r", 4, "assistant", "ok"),
            send(5, &reply("completed"), "recorded"),
        ],
        &[],
    ));
    harness.run();
    assert_eq!(
        harness
            .get_all_by_label_contains("Reported to Discord intake")
            .count(),
        3
    );
    harness.get_by_label("In progress");
    harness.get_by_label("Declined");
    harness.get_by_label("Done");
    assert!(harness.query_by_label_contains("lead").is_none());
    capture(&mut harness, "p6c-discord-reports");
}

// Given: a conversation that shows the post row and the reports together
// Then: it is drawn for review beside the message the person wrote
#[test]
fn the_post_and_its_reports_are_drawn_together() {
    let mut harness = open(cache_with(
        vec![
            committed("r", 0, "user", "Crash fixes first this week."),
            committed("r", 1, "user", GOLDEN),
            committed(
                "r",
                2,
                "assistant",
                "This fits this week's crash-fix priority.",
            ),
            send(3, &reply("accepted"), "recorded"),
            committed("r", 4, "assistant", "Working on it."),
            send(5, &reply("completed"), "recorded"),
        ],
        &[(CANDIDATE, card())],
    ));
    harness.run();
    harness.get_by_label_contains("Discord post");
    capture(&mut harness, "p6c-discord-conversation");
}
