//! The conversation ids an assistant message names, pressed in the window: the click opens
//! the history the Projects tab would open, in the right project, and moves nothing when the
//! id cannot be placed.
use super::super::conversation_links::UNAVAILABLE;
use super::*;
use workbench_protocol::namespaces::{LanesQuery, lanes::LaneDetail};

const THREAD: &str = "lane-thread-run-01m8xt9sr12g5cssq9y65dy13c";
const CHILD_RUN: &str = "run-01m8y3k3vj27ep5608x8vpbmhm";
const LANE: &str = "lane-run-01m8y28f0taaxjh2jt235pbsq7";
const ESCALATION: &str = "escalation-run-01m8y28f0taaxjh2jt235pbsq7";
const GONE_LANE: &str = "lane-run-01m8y2b0n6yfkxpwfm1s2vt3h7";

fn text() -> String {
    format!(
        "Started {THREAD}; its child {CHILD_RUN} and the lane {LANE} follow. See \
         [the website thread](evorch://thread/thr-8), [gone](evorch://thread/thr-gone), \
         [missing lane](evorch://lane/{GONE_LANE}) and [docs](https://example.com/x)."
    )
}

/// thr-1 ends with a message naming ids: a lane thread and an escalation thread of the same
/// project, a child run of the other project's thr-8, and the lane the ledger places at the
/// escalation thread.
fn linking_screen() -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    screen_from(egui::vec2(1440.0, 900.0), local, |shared| {
        for id in [THREAD, ESCALATION] {
            let thread: ThreadSummary = view(json!({
                "id": id, "project": "proj-1", "title": format!("Thread {id}"), "state": "idle",
                "revision": "3", "updated_at": "1",
            }));
            shared.cache.threads.insert(id.into(), thread);
            BRANCH_THREADS.with_borrow_mut(|known| known.insert(id.into()));
        }
        let run: RunSummary = view(json!({
            "id": CHILD_RUN, "thread": "thr-8", "parent_run": "run-6", "role": "worker",
            "phase": "done", "revision": "4",
        }));
        shared.cache.runs.insert(CHILD_RUN.into(), run);
        let history = shared.cache.history.get_mut("thr-1").unwrap();
        history.push(message(5, "assistant", &text()));
    })
}

fn selection(screen: &Screen) -> (Option<String>, Option<String>) {
    let state = screen.harness.state();
    (
        state.project.as_ref().map(|project| project.to_string()),
        state.selected.as_ref().map(|thread| thread.to_string()),
    )
}

fn selected(project: &str, thread: &str) -> (Option<String>, Option<String>) {
    (Some(project.into()), Some(thread.into()))
}

fn status(screen: &Screen) -> String {
    screen.shared.lock().unwrap().status.clone()
}

fn open_urls(screen: &Screen) -> Vec<String> {
    screen
        .harness
        .output()
        .platform_output
        .commands
        .iter()
        .filter_map(|command| match command {
            egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
            _ => None,
        })
        .collect()
}

/// A command would resume, reconnect or create something; opening a history sends none.
fn assert_no_command(actions: &[Action]) {
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Command { .. } | Action::Reconnect)),
        "{} actions",
        actions.len()
    );
}

fn history_asked(actions: &[Action], thread: &str) -> bool {
    actions.iter().any(
        |action| matches!(action, Action::History(asked, None, false) if asked.as_str() == thread),
    )
}

fn lane_detail(lane: &str, thread: &str) -> serde_json::Value {
    json!({
        "summary": {"lane_id": lane, "thread_id": thread, "lead_thread_id": "thr-6",
            "policy": "attached", "management_revision": "5", "brief_revision": "2",
            "objective_preview": "An objective", "generation": "1", "start": "started",
            "last_activity_at": "1", "revision": "1"},
        "delivery": {"held": false, "pending_count": 0},
        "attention": [],
    })
}

impl Screen {
    /// Answers the `GetLane` reads the screen holds: the lanes of `placed` as the ledger
    /// lists them, any other as unknown. Returns the lanes asked for.
    fn answer_lane_reads(&mut self, placed: &[(&str, &str)]) -> Vec<String> {
        let mut asked = Vec::new();
        for (tag, query) in HELD_LANE_QUERIES.take() {
            let Query::Lanes(LanesQuery::GetLane { lane_id }) = query else {
                continue;
            };
            asked.push(lane_id.to_string());
            let reply = match placed.iter().find(|(lane, _)| *lane == lane_id.as_str()) {
                Some((lane, thread)) => {
                    let detail: LaneDetail = view(lane_detail(lane, thread));
                    FeatureReply::Query(Ok(QueryReply::Lanes(
                        workbench_protocol::namespaces::LanesReply::Lane(Box::new(detail)),
                    )))
                }
                None => FeatureReply::Query(Err(FeatureError::new("unknown lane"))),
            };
            self.shared
                .lock()
                .unwrap()
                .features
                .reply(FeatureId::Lanes, tag, reply);
        }
        self.harness.run_steps(3);
        asked
    }
}

// Given: a message naming a lane thread, which the client holds
// When: the bare id is pressed
// Then: the conversation opens as a sidebar click would, its history is asked for, no url is
//       opened and nothing is sent that resumes or creates
#[test]
fn a_bare_thread_id_opens_its_history() {
    let mut screen = linking_screen();
    screen.settle();
    screen.capture("before");
    screen.harness.get_by_label(THREAD).click();
    screen.harness.step();
    assert!(open_urls(&screen).is_empty());
    let actions = screen.settle();
    assert_eq!(selection(&screen), selected("proj-1", THREAD));
    screen.harness.run_steps(2);
    screen.capture("after");
    assert!(history_asked(&actions, THREAD), "{} actions", actions.len());
    assert_no_command(&actions);
}

// Given: a bare run id of a child run whose thread belongs to another project, an explicit
//        link with its own label to a thread of that project
// When: each is pressed
// Then: the run's own thread opens in that project, and the labelled link opens the same way
#[test]
fn a_child_run_and_a_labelled_link_open_in_their_own_project() {
    let mut screen = linking_screen();
    screen.settle();
    screen.harness.get_by_label(CHILD_RUN).click();
    let actions = screen.settle();
    assert_eq!(selection(&screen), selected("proj-2", "thr-8"));
    assert!(history_asked(&actions, "thr-8"));

    screen.harness.get_by_label("Fix login redirect").click();
    screen.settle();
    assert_eq!(selection(&screen), selected("proj-1", "thr-1"));
    screen.harness.get_by_label("the website thread").click();
    screen.harness.step();
    assert!(open_urls(&screen).is_empty());
    let actions = screen.settle();
    assert_eq!(selection(&screen), selected("proj-2", "thr-8"));
    assert!(history_asked(&actions, "thr-8"));
}

// Given: a lane id the client has not listed, which the ledger places at its escalation thread
// When: the id is pressed and the ledger answers
// Then: the escalation thread opens, not a thread named after the lane id, and nothing is
//       resumed
#[test]
fn a_lane_id_opens_the_thread_the_ledger_names() {
    let mut screen = linking_screen();
    screen.settle();
    screen.harness.get_by_label(LANE).click();
    screen.harness.run_steps(3);
    let before = screen.settle();
    assert_eq!(
        selection(&screen),
        selected("proj-1", "thr-1"),
        "not before the answer"
    );
    assert_no_command(&before);
    let asked = screen.answer_lane_reads(&[(LANE, ESCALATION)]);
    assert_eq!(asked, [LANE]);
    let actions = screen.settle();
    assert_eq!(selection(&screen), selected("proj-1", ESCALATION));
    assert!(
        history_asked(&actions, ESCALATION),
        "{} actions",
        actions.len()
    );
    assert_no_command(&actions);
}

// Given: ids the client cannot place: an unknown thread and a lane the ledger refuses
// When: each is pressed
// Then: the selection stays, the status says so and no command is sent
#[test]
fn an_unplaceable_id_keeps_the_selection_and_says_so() {
    let mut screen = linking_screen();
    screen.settle();
    screen.harness.get_by_label("gone").click();
    let actions = screen.settle();
    assert_eq!(selection(&screen), selected("proj-1", "thr-1"));
    assert_eq!(status(&screen), UNAVAILABLE);
    assert_no_command(&actions);

    screen.shared.lock().unwrap().status = "Connected".into();
    screen.harness.get_by_label("missing lane").click();
    screen.harness.run_steps(3);
    screen.settle();
    assert_eq!(
        screen.answer_lane_reads(&[]),
        [GONE_LANE],
        "the ledger is asked once"
    );
    let actions = screen.settle();
    assert_eq!(selection(&screen), selected("proj-1", "thr-1"));
    assert_eq!(status(&screen), UNAVAILABLE);
    assert_no_command(&actions);
}

// Given: a lane link pressed whose answer has not come
// When: the person opens another thread, and then the ledger answers
// Then: the answer does not move the selection from where the person went
#[test]
fn a_late_lane_answer_does_not_override_a_newer_selection() {
    let mut screen = linking_screen();
    screen.settle();
    screen.harness.get_by_label(LANE).click();
    screen.harness.run_steps(3);
    screen.settle();
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.settle();
    assert_eq!(selection(&screen), selected("proj-1", "thr-2"));
    // The read was sent while thr-1 was selected; it is answered now.
    HELD_LANE_QUERIES.with_borrow(|held| {
        assert!(
            held.iter().any(|(_, query)| matches!(
                query,
                Query::Lanes(LanesQuery::GetLane { lane_id }) if lane_id.as_str() == LANE
            )),
            "the lane read was sent"
        );
    });
    screen.answer_lane_reads(&[(LANE, ESCALATION)]);
    screen.settle();
    assert_eq!(selection(&screen), selected("proj-1", "thr-2"));
    assert_ne!(status(&screen), UNAVAILABLE);
}

// Given: a link in the Conversation naming an http page
// When: it is pressed
// Then: it goes the way it always did: the url is opened
#[test]
fn a_web_link_still_opens_in_the_browser() {
    let mut screen = linking_screen();
    screen.settle();
    screen.harness.get_by_label("docs").click();
    screen.harness.step();
    assert_eq!(open_urls(&screen), ["https://example.com/x"]);
    assert_eq!(selection(&screen), selected("proj-1", "thr-1"));
}

// Given: a subagent's run tab beside the Conversation, whose own message links a thread
// When: the link in the run tab is pressed
// Then: the thread opens and the Conversation tab is brought forward
#[test]
fn a_link_pressed_in_a_run_tab_opens_the_thread() {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(egui::vec2(1440.0, 900.0), local, |shared| {
        let child: RunSummary = view(json!({
            "id": "run-1a", "thread": "thr-1", "parent_run": "run-1", "role": "worker",
            "phase": "done", "revision": "4",
        }));
        shared.cache.runs.insert("run-1a".into(), child);
    });
    screen.settle_runs();
    screen.harness.get_by_label("Open pane").click();
    screen.settle_runs();
    let reply: CommittedMessage = view(json!({
        "thread": "thr-1", "run": "run-1a", "index": "0", "role": "assistant",
        "content": {"type": "inline", "payload": {
            "text": "Handed over: [the storage thread](evorch://thread/thr-2)"}},
    }));
    let page = Page {
        items: vec![reply],
        next_cursor: None,
        snapshot_revision: Revision(1),
    };
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .run_history_page("run-1a", page, false);
    screen.harness.run_steps(2);
    let tab = screen
        .harness
        .state()
        .dock
        .iter_all_tabs()
        .map(|(_, tab)| *tab)
        .find(|tab| matches!(tab, CoreTab::Run(_)))
        .expect("the run tab");
    let front = |screen: &Screen| {
        let dock = &screen.harness.state().dock;
        let path = dock.find_tab(&tab).unwrap();
        dock.leaf(path.node_path()).unwrap().tabs[dock.leaf(path.node_path()).unwrap().active.0]
    };
    assert_eq!(front(&screen), tab);

    screen.harness.get_by_label("the storage thread").click();
    let actions = screen.settle();

    assert_eq!(selection(&screen), selected("proj-1", "thr-2"));
    assert!(
        history_asked(&actions, "thr-2"),
        "{} actions",
        actions.len()
    );
    assert!(open_urls(&screen).is_empty());
    let dock = &screen.harness.state().dock;
    let path = dock.find_tab(&CoreTab::Conversation).unwrap();
    let leaf = dock.leaf(path.node_path()).unwrap();
    assert_eq!(leaf.tabs[leaf.active.0], CoreTab::Conversation);
}
