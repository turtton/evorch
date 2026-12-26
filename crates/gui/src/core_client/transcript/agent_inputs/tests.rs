use egui_kittest::{Harness, kittest::Queryable};
use serde_json::json;

use super::super::tests::{State, body, committed, history, inline, tool_row};
use super::super::*;
use super::{asked, line};
use crate::core_client::web_shell::{Layout, WebShell};

const BOTH_MODES: [Option<Layout>; 2] = [None, Some(Layout::Dock)];

fn input(
    run: &str,
    index: u64,
    source: serde_json::Value,
    content: serde_json::Value,
) -> CommittedMessage {
    let row: CommittedMessage = serde_json::from_value(json!({
        "thread": "thr", "run": run, "index": index.to_string(), "role": "agent_input",
        "content": content, "agent_input": source,
    }))
    .unwrap();
    row.validate().unwrap();
    row
}

/// A lane notification whose text is a body named `body-<index>`.
fn notice(index: u64, topic: &str, summary: &str) -> CommittedMessage {
    let source = json!({
        "kind": "lane_notification", "topic": topic, "summary": summary,
        "sender_thread": "thr-lane", "lane": "lane-run-2", "item_id": format!("note-{index}"),
    });
    input("r", index, source, body(&format!("body-{index}")))
}

fn view(source: serde_json::Value) -> AgentInputView {
    serde_json::from_value(source).unwrap()
}

fn run_summary(id: &str, role: &str) -> RunSummary {
    serde_json::from_value(json!({
        "id": id, "thread": "thr", "role": role, "phase": "running", "revision": "1",
    }))
    .unwrap()
}

fn thread_summary(id: &str, title: &str) -> ThreadSummary {
    serde_json::from_value(json!({
        "id": id, "project": "p", "title": title, "state": "idle",
        "revision": "1", "updated_at": "1",
    }))
    .unwrap()
}

/// The transcript of `scope` as the desktop (`web` is `None`) or the Web draws it.
fn harness_of(
    cache: Cache,
    web: Option<Layout>,
    size: egui::Vec2,
    run: Option<&'static str>,
) -> Harness<'static, State> {
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    let mut web = web.map(|layout| (WebShell::default(), layout));
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(size)
        .build_ui_state(
            move |ui, state: &mut State| {
                crate::theme::install(ui.ctx());
                if let Some((shell, layout)) = &mut web {
                    shell.begin_frame(ui.ctx(), *layout);
                }
                let thread = ThreadId::new("thr").unwrap();
                let run = run.map(|run| RunId::new(run).unwrap());
                transcript(
                    ui,
                    &mut state.requested,
                    TranscriptView {
                        cache: &state.cache,
                        scope: match &run {
                            Some(run) => Scope::Run {
                                thread: &thread,
                                run,
                            },
                            None => Scope::Thread(&thread),
                        },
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
                // The shell admits what the Web offers to read, once.
                for effect in &state.effects {
                    if let Effect::ReadWebBodies(ids) = effect {
                        for id in ids {
                            state.cache.web_body_queued(id.to_string());
                        }
                    }
                }
            },
            state,
        )
}

fn harness(cache: Cache, web: Option<Layout>) -> Harness<'static, State> {
    harness_of(cache, web, egui::vec2(900.0, 700.0), None)
}

/// The bodies asked for since the last call, in order and with repeats.
fn reads(harness: &mut Harness<'_, State>) -> Vec<String> {
    std::mem::take(&mut harness.state_mut().effects)
        .into_iter()
        .flat_map(|effect| match effect {
            Effect::ReadWebBodies(ids) => ids,
            Effect::Send(action) => match *action {
                Action::Body(id) => vec![id],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        })
        .map(|id| id.to_string())
        .collect()
}

fn push(harness: &mut Harness<'_, State>, message: CommittedMessage) {
    let rows = harness.state_mut().cache.history.get_mut("thr").unwrap();
    rows.push(message);
}

fn press(harness: &mut Harness<'_, State>, label: &str) {
    harness.get_by_label_contains(label).click();
    harness.run_steps(4);
}

fn shape(rows: &[CommittedMessage]) -> Vec<String> {
    items(&rows.iter().collect::<Vec<_>>())
        .iter()
        .map(|item| match item {
            Item::Inputs(rows) => format!("inputs({})", rows.len()),
            Item::Tools { rows, folded } => format!("calls({},{folded})", rows.len()),
            Item::Message(m) => format!("{:?}", m.role),
            Item::Footer(_) => "footer".to_owned(),
        })
        .collect()
}

// G1. Given: lane notifications in a row, one of another run, one after a message from an agent
//     and one after a reply
// Then: only those next to each other in one run share an item
#[test]
fn only_consecutive_lane_notifications_of_a_run_are_grouped() {
    let send = json!({"kind": "send", "sender_run": "run-1", "summary": "hello"});
    let mut other_run = notice(2, "ready", "done");
    other_run.run = RunId::new("s").unwrap();
    let rows = [
        notice(0, "milestone", "working"),
        notice(1, "ready", "done"),
        other_run,
        notice(3, "failed", "broke"),
        input("r", 4, send, inline("hello")),
        notice(5, "closed", "closed"),
        committed("r", 6, "assistant", "ok"),
        notice(7, "ready", "done"),
    ];
    assert_eq!(
        shape(&rows),
        [
            "inputs(2)",
            "inputs(1)",
            "inputs(1)",
            "AgentInput",
            "inputs(1)",
            "Assistant",
            "inputs(1)"
        ]
    );
}

// G2. Given: a burst with every topic, whose milestones report work, waiting and a blocker
// Then: the header counts each topic, all the milestones as milestones, and never says "working"
#[test]
fn a_groups_header_counts_topics_and_never_turns_a_milestone_into_a_status() {
    let mut rows = vec![
        notice(0, "milestone", "working: reading"),
        notice(1, "milestone", "waiting: for review"),
        notice(2, "milestone", "blocked: no access"),
        notice(3, "failed", "failed: broke"),
        notice(4, "ready", "ready: done"),
        notice(5, "ready", "ready: done too"),
        notice(6, "closed", "closed"),
        notice(7, "supplement", "also check"),
        notice(8, "brief_revision", "new goal"),
        notice(9, "nudge", "nudge"),
    ];
    let mut screen = harness(history(rows.clone()), None);
    screen.run_steps(3);
    screen.get_by_label(
        "10 lane notifications: 1 failed, 2 ready, 1 closed, 3 milestones, 1 supplement, \
         1 brief revision, 1 other",
    );
    for status in ["working", "waiting", "blocked"] {
        assert!(screen.query_by_label_contains(status).is_none(), "{status}");
    }

    press(&mut screen, "10 lane notifications");
    for status in [
        "working: reading",
        "waiting: for review",
        "blocked: no access",
    ] {
        screen.get_by_label(&format!("Lane milestone from thr-lane: {status}"));
    }

    rows.push(notice(10, "question", "2 questions"));
    let mut screen = harness(history(rows), None);
    screen.run_steps(3);
    screen.get_by_label_contains("11 lane notifications: 1 failed, 1 question, 2 ready");
}

// G3. Given: a group the person closed, and one that never held a question
// When: a question, and then something else, arrives
// Then: the question opens the group; what is not a question leaves it as the person has it
#[test]
fn a_question_opens_its_group_also_when_it_arrives_live() {
    let rows = vec![notice(0, "ready", "one"), notice(1, "milestone", "two")];
    let mut screen = harness(history(rows), None);
    screen.run_steps(3);
    assert!(screen.query_by_label_contains("Lane ready").is_none());

    push(&mut screen, notice(2, "question", "which key"));
    screen.run_steps(4);
    screen.get_by_label_contains("Lane ready");
    screen.get_by_label_contains("Lane question from thr-lane: which key");
    assert_eq!(reads(&mut screen), ["body-2"], "only the question is open");

    press(&mut screen, "lane notifications");
    push(&mut screen, notice(3, "ready", "three"));
    screen.run_steps(4);
    screen.get_by_label_contains("4 lane notifications");
    assert!(
        screen
            .query_by_label_contains("Lane question from")
            .is_none()
    );

    push(&mut screen, notice(4, "question", "which data"));
    screen.run_steps(4);
    screen.get_by_label_contains("Lane question from thr-lane: which data");
}

// G3. Given: a question of a subagent and an answer, neither a lane's
// Then: the question starts open and the answer closed
#[test]
fn a_subagents_question_starts_open_and_other_inputs_closed() {
    let question = json!({"kind": "question_notice", "sender_run": "run-1", "item_id": "q-1"});
    let answer = json!({"kind": "parent_answer", "sender_run": "run-2", "summary": "Both"});
    let rows = vec![
        input("r", 0, question, inline("the whole question")),
        input("r", 1, answer, inline("the whole answer")),
    ];
    let mut screen = harness(history(rows), None);
    screen.run_steps(3);
    screen.get_by_label("the whole question");
    assert!(screen.query_by_label("the whole answer").is_none());
    press(&mut screen, "Question from run-1: q-1");
    assert!(screen.query_by_label("the whole question").is_none());
}

// G4. Then: a sender is named by its role or title when the cache knows it, by the end of its id
//     otherwise, and as the system only when the row names nobody
#[test]
fn a_sender_is_named_by_what_is_known_of_it() {
    let mut cache = Cache::default();
    let known = "run-01marh63x1mjf0zvw6ca9sa7d9";
    cache
        .runs
        .insert(known.into(), run_summary(known, "explorer"));
    cache.threads.insert(
        "thread-1".into(),
        thread_summary("thread-1", "Fix the cards"),
    );
    let of = |source: serde_json::Value| line(&cache, &view(source));
    let long_thread = "thread-01marh63x1mjf0zvw6ca9sa7d9";
    for (source, expected) in [
        (
            json!({"kind": "send", "sender_run": known, "sender_thread": "thread-1"}),
            "Message from explorer \u{2026}9sa7d9",
        ),
        (
            json!({"kind": "send", "sender_run": "run-01marj2z4kx1akqfqye50895xd"}),
            "Message from run \u{2026}0895xd",
        ),
        (
            json!({"kind": "lane_notification", "sender_thread": "thread-1"}),
            "Lane notification from Fix the cards",
        ),
        (
            json!({"kind": "lane_notification", "sender_thread": long_thread}),
            "Lane notification from thread \u{2026}9sa7d9",
        ),
        (
            json!({"kind": "lane_notification", "lane": "lane-run-7"}),
            "Lane notification from lane-run-7",
        ),
        (
            json!({"kind": "workspace_update", "summary": "added ~/x"}),
            "Workspace update from System: added ~/x",
        ),
    ] {
        assert_eq!(of(source), expected);
    }
}

// G5. Given: a kind and a topic this build does not know
// Then: each is still a line that says it is an input or a lane notification
#[test]
fn an_unknown_kind_or_topic_is_still_a_line() {
    let unknown = json!({"kind": "telegram", "sender_run": "run-1", "summary": "stop"});
    let mut rows = vec![input("r", 0, unknown, inline("stop"))];
    rows.push(notice(1, "telepathy", "hm"));
    let mut screen = harness(history(rows), None);
    screen.run_steps(3);
    screen.get_by_label("Input from run-1: stop");
    screen.get_by_label("Lane notification from thr-lane: hm");
}

// G6. Given: a run's calls with inputs of both forms between them, then its reply
// Then: the reply folds the calls on every side of them, and another run's inputs end the walk
#[test]
fn a_reply_folds_the_calls_on_both_sides_of_the_inputs() {
    let call = |index| tool_row("r", index, json!({}), inline("done"));
    let send = json!({"kind": "send", "sender_run": "run-1"});
    let mut rows = vec![
        call(0),
        notice(1, "ready", "done"),
        call(2),
        input("r", 3, send, inline("hello")),
        call(4),
        notice(5, "ready", "done"),
    ];
    assert_eq!(
        shape(&rows),
        [
            "calls(1,false)",
            "inputs(1)",
            "calls(1,false)",
            "AgentInput",
            "calls(1,false)",
            "inputs(1)"
        ]
    );
    rows.push(committed("r", 6, "assistant", "ok"));
    assert_eq!(
        shape(&rows),
        [
            "calls(1,true)",
            "inputs(1)",
            "calls(1,true)",
            "AgentInput",
            "calls(1,true)",
            "inputs(1)",
            "Assistant"
        ]
    );
    rows[1].run = RunId::new("s").unwrap();
    assert_eq!(shape(&rows)[0], "calls(1,false)");
}

// G7. Given: an input and a group whose texts are not read yet, on the desktop and on the Web
// When: they are drawn closed, then opened one after the other
// Then: nothing is read while they are closed, and each text once when its own row is opened
#[test]
fn a_text_is_read_once_and_only_when_its_row_is_opened() {
    for web in BOTH_MODES {
        let send = json!({"kind": "send", "sender_run": "run-1", "summary": "hello"});
        let rows = vec![
            input("r", 0, send, body("body-0")),
            notice(1, "ready", "one"),
            notice(2, "failed", "two"),
        ];
        let mut screen = harness(history(rows), web);
        screen.run_steps(6);
        assert_eq!(reads(&mut screen), [""; 0], "{web:?}: closed");

        press(&mut screen, "Message from run-1");
        assert_eq!(reads(&mut screen), ["body-0"], "{web:?}");
        press(&mut screen, "2 lane notifications");
        assert_eq!(reads(&mut screen), [""; 0], "{web:?}: its rows are closed");
        press(&mut screen, "Lane failed");
        assert_eq!(reads(&mut screen), ["body-2"], "{web:?}");

        for (id, text) in [("body-0", "the message"), ("body-2", "the report")] {
            screen.state_mut().cache.body_read(id, text.into());
        }
        screen.run_steps(4);
        screen.get_by_label("the message");
        screen.get_by_label("the report");
        press(&mut screen, "Message from run-1");
        press(&mut screen, "Message from run-1");
        assert_eq!(reads(&mut screen), [""; 0], "{web:?}: read already");
    }
}

// G9. Given: a lane notification the person opened, on the desktop and on the Web
// When: another arrives and makes a group of them
// Then: the item keeps its place's id, and the row stays open under the header
#[test]
fn a_notification_keeps_its_place_and_state_when_another_joins_it() {
    let rows = [notice(3, "ready", "one"), notice(4, "failed", "two")];
    let base = egui::Id::unique("transcript");
    let alone = items(&[&rows[0]])[0].unit_id(base);
    let refs: Vec<_> = rows.iter().collect();
    assert_eq!(items(&refs)[0].unit_id(base), alone);

    for web in BOTH_MODES {
        let mut cache = history(vec![rows[0].clone()]);
        cache.body_read("body-3", "the report".into());
        let mut screen = harness(cache, web);
        screen.run_steps(3);
        press(&mut screen, "Lane ready");
        screen.get_by_label("the report");
        push(&mut screen, rows[1].clone());
        screen.run_steps(4);
        screen.get_by_label_contains("2 lane notifications");
        screen.get_by_label("the report");
    }
}

// G10. Given: an input whose stored text is a shortened copy
// Then: the opened row says so with the size of the whole text; one stored whole says nothing
#[test]
fn a_shortened_text_says_how_long_it_was() {
    for (bytes, said) in [(Some("307200"), true), (None, false)] {
        let source = json!({
            "kind": "send", "sender_run": "run-1", "summary": "hello",
            "truncated_from_bytes": bytes,
        });
        let mut screen = harness(history(vec![input("r", 0, source, inline("start"))]), None);
        screen.run_steps(3);
        assert!(screen.query_by_label_contains("Shortened").is_none());
        press(&mut screen, "Message from run-1");
        screen.get_by_label("start");
        assert_eq!(
            screen.query_by_label_contains("300.0 KiB").is_some(),
            said,
            "{bytes:?}"
        );
    }
}

// G11. Given: a task and a lane brief whose writer gave no summary
// Then: the line is what it is and the ids known, and never a piece of the text
#[test]
fn an_input_without_a_summary_shows_its_kind_and_ids() {
    let brief = json!({
        "kind": "lane_brief", "sender_run": "run-1", "sender_thread": "thr-lead",
        "lane": "lane-run-2",
    });
    let rows = vec![
        input(
            "r",
            0,
            json!({"kind": "task_prompt", "sender_run": "run-1"}),
            inline("[header]\nthe task"),
        ),
        input("r", 1, brief, inline("{\"objective\":\"x\"}")),
    ];
    let mut screen = harness(history(rows), None);
    screen.run_steps(3);
    screen.get_by_label("Task from run-1");
    screen.get_by_label("Lane brief from run-1: lane-run-2");
    for text in ["header", "objective"] {
        assert!(screen.query_by_label_contains(text).is_none(), "{text}");
    }
}

/// The reference line of a lane's question notice, as every build has written it.
const REFERENCE: &str = r#"{"notification_id":"note-0","lane_id":"lane-run-2","management_revision":1,"source_thread_id":"thr-lane","destination_thread_id":"thr","kind":{"kind":"question","question_id":"q-1","routing_revision":1},"report_seq":null,"created_at_ns":1}"#;

// Given: the forms a lane's question notice has had: the whole group, the group without its
//        texts, the reference line alone, and the detail line of builds before #2097
// Then: a group is drawn as its questions, and any other form as the text the run received
#[test]
fn every_form_of_a_lanes_question_notice_is_shown() {
    let full = json!({"question_group": {
        "group_id": "g", "title": "Two decisions", "management_revision": 1, "routing_revision": 1,
        "questions": [
            {"question_id": "q-1", "heading": "Key", "body": "Which id?",
             "options": ["notice", "delivery"], "blocking": true},
            {"question_id": "q-2", "heading": "Old rows", "body": "Rewrite them?",
             "options": [], "blocking": true},
        ],
    }});
    let short = json!({"question_group": {
        "group_id": "g", "title": "Two decisions", "management_revision": 1, "routing_revision": 1,
        "questions": [
            {"question_id": "q-1", "heading": "Key"},
            {"question_id": "q-2", "heading": "Old rows"},
        ],
        "truncated": "bodies and options omitted; read lane_questions",
    }});
    let old = format!("{{\"notification\":{REFERENCE}}}");
    let unknown = r#"{"question_group":{"questions":"later"}}"#;
    let row = |text: &str| {
        let mut row = notice(0, "question", "Two decisions");
        row.content = serde_json::from_value(inline(text)).unwrap();
        row
    };
    let drawn = |text: &str| {
        let mut screen = harness(history(vec![row(text)]), None);
        screen.run_steps(3);
        screen
    };

    let screen = drawn(&format!("{REFERENCE}\n{full}\n"));
    for text in [
        "Two decisions",
        "Key",
        "Which id?",
        "\u{2022} notice",
        "\u{2022} delivery",
        "Old rows",
        "Rewrite them?",
    ] {
        screen.get_by_label(text);
    }
    assert!(screen.query_by_label_contains("notification_id").is_none());
    assert!(screen.query_by_label_contains("left out").is_none());

    let screen = drawn(&format!("{REFERENCE}\n{short}\n"));
    screen.get_by_label("Key");
    screen.get_by_label("Old rows");
    screen.get_by_label_contains("left out");

    for text in [
        REFERENCE.to_owned(),
        format!("{REFERENCE}\n{old}"),
        format!("{REFERENCE}\n{unknown}"),
    ] {
        assert!(asked(&row(&text), &text).is_none());
        drawn(&text).get_by_label(&text);
    }

    // The same line in what an agent wrote is its text, not a question put to the run.
    let send = json!({"kind": "send", "sender_run": "run-1"});
    let quoted = full.to_string();
    assert!(asked(&input("r", 0, send, inline(&quoted)), &quoted).is_none());
}

// Given: a view above the end whose first rows are a group, closed or open for its question
// When: older notifications are put in front of the group and become part of it
// Then: what the person was reading stays where it was
#[test]
fn older_rows_that_join_a_group_do_not_move_the_view() {
    for open in [false, true] {
        let topic = if open { "question" } else { "ready" };
        let mut rows = vec![notice(10, "ready", "ten"), notice(11, topic, "eleven")];
        rows.extend((12..60).map(|i| committed("r", i, "assistant", &format!("Line {i}"))));
        let mut screen = harness_of(history(rows), None, egui::vec2(700.0, 300.0), None);
        screen.run_steps(3);
        screen.hover_at(egui::pos2(300.0, 150.0));
        screen.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            source: egui::MouseWheelSource::Wheel,
            delta: egui::vec2(0.0, 10_000.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        });
        screen.run_steps(20);
        let was = screen.get_by_label("Line 12").rect().top();
        let rows = screen.state_mut().cache.history.get_mut("thr").unwrap();
        rows.splice(
            0..0,
            (0..10).map(|i| {
                if i < 8 {
                    committed("r", i, "assistant", &format!("Line {i}"))
                } else {
                    notice(i, "ready", "older")
                }
            }),
        );
        screen.run_steps(4);
        screen.get_by_label_contains("4 lane notifications");
        let now = screen.get_by_label("Line 12").rect().top();
        assert!((now - was).abs() <= 1.0, "open {open}: {was} -> {now}");
    }
}

// Given: a line narrower than its sender and summary together need
// Then: the summary keeps the room, and the sender is still in the line's words and its details
#[test]
fn a_narrow_line_drops_the_sender_not_the_summary() {
    let texts = |width: f32| {
        let cache = history(vec![notice(0, "ready", "all done")]);
        let mut screen = harness_of(cache, None, egui::vec2(width, 400.0), None);
        screen.run_steps(3);
        screen.get_by_label("Lane ready from thr-lane: all done");
        let shapes = &screen.output().shapes;
        shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect::<String>()
    };
    assert!(texts(900.0).contains("thr-lane"));
    let narrow = texts(360.0);
    assert!(
        !narrow.contains("thr-lane") && narrow.contains("all done"),
        "{narrow}"
    );
}

// Given: a closed line
// When: it is reached and pressed with the keyboard
// Then: it opens, and closes again
#[test]
fn a_line_opens_with_the_keyboard() {
    let send = json!({"kind": "send", "sender_run": "run-1", "summary": "hello"});
    let mut screen = harness(history(vec![input("r", 0, send, inline("the text"))]), None);
    screen.run_steps(3);
    screen.get_by_label_contains("Message from run-1").focus();
    screen.run_steps(2);
    for shown in [true, false] {
        screen.key_press(egui::Key::Enter);
        screen.run_steps(3);
        assert_eq!(screen.query_by_label("the text").is_some(), shown);
    }
}

/// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
fn capture(harness: &mut Harness<'static, State>, name: &str) {
    if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
        let path = std::path::Path::new(&dir).join(format!("{name}.png"));
        harness.render().unwrap().save(path).unwrap();
    }
}

const LEAD: &str = "run-01marh2hd3k1ats9t2phb3z80";
const EXPLORER: &str = "run-01marh2jx8k1ats9t2phb3zq4";

/// A conversation with a subagent and three lanes, whose runs and threads are known.
fn working_cache() -> Cache {
    let mut cache = Cache::default();
    cache
        .runs
        .insert(LEAD.into(), run_summary(LEAD, "orchestrator"));
    let mut explorer = run_summary(EXPLORER, "explorer");
    explorer.parent_run = Some(RunId::new(LEAD).unwrap());
    cache.runs.insert(EXPLORER.into(), explorer);
    for (id, title) in [
        ("thr-cards", "Fix duplicate notification cards"),
        ("thr-docs", "Tidy the connection docs"),
        ("thr-keys", "Keyboard use of the settings"),
        ("thr", "Reconnect bugs"),
    ] {
        cache.threads.insert(id.into(), thread_summary(id, title));
    }
    cache
}

fn lane_note(run: &str, index: u64, thread: &str, topic: &str, summary: &str) -> CommittedMessage {
    let source = json!({
        "kind": "lane_notification", "topic": topic, "summary": summary,
        "sender_thread": thread, "lane": "lane-run-01marh2k7qk1ats9t2phb3zd1",
        "item_id": format!("note-{index}"),
    });
    input(run, index, source, inline(REFERENCE))
}

fn lead_rows() -> Vec<CommittedMessage> {
    let question = json!({"question_group": {
        "group_id": "g", "title": "Two decisions", "management_revision": 1, "routing_revision": 1,
        "questions": [
            {"question_id": "q-1", "heading": "What identifies a duplicate",
             "body": "Is the same delivery recognised by the notification id or the delivery id?",
             "options": ["Notification id", "Delivery id"], "blocking": true},
            {"question_id": "q-2", "heading": "Rows already stored twice",
             "body": "Should they only be merged on screen, or rewritten in storage too?",
             "options": ["On screen only", "Rewrite storage"], "blocking": true},
        ],
    }});
    let mut asked = lane_note(
        LEAD,
        4,
        "thr-cards",
        "question",
        "Two decisions, 2 questions",
    );
    asked.content = serde_json::from_value(inline(&format!("{REFERENCE}\n{question}"))).unwrap();
    let of = |index, kind: &str, summary: &str, text: &str| {
        let source = json!({"kind": kind, "sender_run": EXPLORER, "summary": summary,
                            "item_id": format!("msg-{index}")});
        input(LEAD, index, source, inline(text))
    };
    vec![
        committed(
            LEAD,
            0,
            "user",
            "Fix the dropped reconnects, and give the duplicate cards to a lane.",
        ),
        tool_row(LEAD, 1, json!({"tool_name": "delegate"}), inline("ok")),
        tool_row(LEAD, 2, json!({"tool_name": "lane_create"}), inline("ok")),
        committed(
            LEAD,
            3,
            "assistant",
            "The Explorer looks for the cause; the cards are with a lane.",
        ),
        asked,
        committed(LEAD, 5, "assistant", "Notification id, and on screen only."),
        of(
            6,
            "completion_notice",
            "finished: The close of the old connection removes the new one",
            "[agent message id=msg-6 from=run-01marh2jx8k1ats9t2phb3zq4 kind=send]\nThe close of \
             the old connection removes the new one.\n\nIt also happens on the Web.",
        ),
        of(
            7,
            "reply",
            "Yes, the Web goes through the same function",
            "Yes, the Web goes through the same function.",
        ),
        lane_note(
            LEAD,
            8,
            "thr-keys",
            "milestone",
            "working: listed the tab order",
        ),
        lane_note(
            LEAD,
            9,
            "thr-docs",
            "milestone",
            "blocked: the file moved in another PR",
        ),
        lane_note(
            LEAD,
            10,
            "thr-keys",
            "ready",
            "ready: every setting is reachable by keyboard",
        ),
        lane_note(
            LEAD,
            11,
            "thr-docs",
            "failed",
            "failed: the working tree could not be updated",
        ),
        lane_note(LEAD, 12, "thr-cards", "closed", "closed by the user"),
        committed(LEAD, 13, "assistant", "One lane is ready and one failed."),
        input(
            LEAD,
            14,
            json!({"kind": "harness_notice", "summary": "PR #2093: gui-tests failed",
                   "item_id": "pr-notice-1"}),
            inline("CI failed"),
        ),
        input(
            LEAD,
            15,
            json!({"kind": "workspace_update", "summary": "added ~/.cargo/targets (read-write)"}),
            inline("[workspace update]"),
        ),
    ]
}

fn child_rows() -> Vec<CommittedMessage> {
    let from_lead = |index, kind: &str, summary: Option<&str>, text: &str| {
        let source = json!({"kind": kind, "sender_run": LEAD, "summary": summary});
        input(EXPLORER, index, source, inline(text))
    };
    vec![
        from_lead(
            0,
            "task_prompt",
            Some("Find why the reconnect drops the new connection"),
            "Find why the reconnect drops the new connection.\n\nReport the cause and a proposed \
             fix. Do not change any code.",
        ),
        committed(
            EXPLORER,
            1,
            "assistant",
            "I check the order of registration.",
        ),
        tool_row(EXPLORER, 2, json!({"tool_name": "grep"}), inline("ok")),
        from_lead(
            3,
            "parent_answer",
            Some("Both, the Web too"),
            "Both, the Web too.",
        ),
        tool_row(EXPLORER, 4, json!({"tool_name": "read"}), inline("ok")),
        from_lead(5, "send", Some("Also check Safari"), "Also check Safari."),
        from_lead(
            6,
            "steering",
            Some("Stop at the cause and a proposed fix"),
            "Stop at the cause and a proposed fix.",
        ),
        committed(EXPLORER, 7, "assistant", "Understood, I change no code."),
    ]
}

fn lane_rows() -> Vec<CommittedMessage> {
    let brief = json!({
        "kind": "lane_brief", "sender_run": LEAD, "sender_thread": "thr",
        "lane": "lane-run-01marh2k7qk1ats9t2phb3zd1",
    });
    let answer = json!({
        "kind": "lane_answer", "sender_run": LEAD, "sender_thread": "thr",
        "summary": "Notification id", "item_id": "q-1",
    });
    vec![
        input(
            "r",
            0,
            brief,
            inline("[lane brief]\n{\"objective\":\"One card each\"}"),
        ),
        committed(
            "r",
            1,
            "assistant",
            "I follow the projection of a redelivery.",
        ),
        committed("r", 2, "user", "Keep the look of the card as it is."),
        committed("r", 3, "assistant", "I ask the lead about two points."),
        input("r", 4, answer, inline("Notification id")),
        lane_note(
            "r",
            5,
            "thr",
            "supplement",
            "The child transcript uses the same rows",
        ),
        lane_note(
            "r",
            6,
            "thr",
            "brief_revision",
            "One card each, checked on screen",
        ),
        committed("r", 7, "assistant", "I check the child transcript as well."),
    ]
}

// Given: the transcripts of a lead, of its subagent and of a lane, with inputs of many kinds
// Then: only what the person typed is a bubble, and each of the others is its line (the captures
//       are for review)
#[test]
fn the_transcripts_of_a_lead_a_child_and_a_lane_read_as_lines() {
    for (width, suffix) in [(900.0, ""), (390.0, "-narrow")] {
        let size = egui::vec2(width, 760.0);
        let mut cache = working_cache();
        cache.history.insert("thr".into(), lead_rows());
        let mut lead = harness_of(cache, None, size, None);
        lead.run_steps(6);
        lead.get_by_label("What identifies a duplicate");
        let group = "5 lane notifications: 1 failed, 1 ready, 1 closed, 2 milestones";
        lead.get_by_label(group);
        lead.get_by_label("Harness notice from System: PR #2093: gui-tests failed");
        capture(&mut lead, &format!("lead{suffix}"));
        press(&mut lead, group);
        press(&mut lead, "Completion from explorer");
        lead.get_by_label_contains("Lane milestone from Tidy the connection docs: blocked");
        capture(&mut lead, &format!("lead-open{suffix}"));

        let mut cache = working_cache();
        cache.run_history.insert(EXPLORER.into(), child_rows());
        let mut child = harness_of(cache, None, size, Some(EXPLORER));
        child.run_steps(6);
        press(&mut child, "Task from orchestrator");
        child.get_by_label_contains("Do not change any code.");
        child.get_by_label_contains("Steering from orchestrator");
        capture(&mut child, &format!("child{suffix}"));

        let mut cache = working_cache();
        cache.history.insert("thr".into(), lane_rows());
        let mut lane = harness_of(cache, None, size, None);
        lane.run_steps(6);
        lane.get_by_label("2 lane notifications: 1 supplement, 1 brief revision");
        assert!(lane.query_by_label_contains("objective").is_none());
        capture(&mut lane, &format!("lane{suffix}"));
    }
}
