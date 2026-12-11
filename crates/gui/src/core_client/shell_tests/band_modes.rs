//! The modes of the stacked panes in the default dock: a pane shows its run's transcript,
//! or the page of its browser, or its shell jobs, with the last two lines of the transcript
//! kept under the last two. The browser is the real feature, answered by a scripted core.
use super::band::{KIDS, bare_window, name_of, transcript};
use super::*;
use std::collections::HashMap;
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult},
    namespaces::{
        browser::{
            BrowserCommand, BrowserQuery, BrowserReply, BrowserResult,
            observation::{
                ObservationId, ObservationReply, ObservationResult, ObservationScope,
                ObservationSnapshot, ObservationState, ObservationTab,
            },
        },
        execution::shell::{ShellJobView, ShellOutput},
    },
};

use egui::{Rect, vec2};
use egui_kittest::kittest::NodeT;

const TAB: &str = "Subagents tab content";
const RUNNING: [(&str, &str); 3] = [
    ("run-1-a", "running"),
    ("run-1-b", "waiting_for_user"),
    ("run-1-c", "running"),
];

fn oid(n: u64) -> ObservationId {
    ObservationId::new(format!("{n:032x}")).unwrap()
}

fn scope(run: &str) -> ObservationScope {
    ObservationScope {
        project: ProjectId::new("proj-1").unwrap(),
        thread: ThreadId::new("thr-1").unwrap(),
        run: RunId::new(run).unwrap(),
        incarnation: RunId::new("inc-1").unwrap(),
        core_epoch: 7,
        browser_generation: 1,
        page_generation: 1,
    }
}

/// A scripted core for the browser feature: it lists `scopes`, registers subscriptions and
/// notes what the feature asked, in order.
#[derive(Default)]
struct Browser {
    scopes: Vec<ObservationScope>,
    asked: Vec<FeatureRequest>,
    subscriptions: HashMap<ObservationId, ObservationScope>,
    serial: u64,
    /// The runs whose page the core answers as revoked when it is read.
    revoked: Vec<String>,
}

impl Browser {
    fn listing(runs: &[&str]) -> Self {
        Self {
            scopes: runs.iter().map(|run| scope(run)).collect(),
            ..Self::default()
        }
    }

    fn answer(&mut self, request: &FeatureRequest) -> FeatureReply {
        let observation = |reply| {
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                reply,
            ))))
        };
        let command = |result| {
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Browser(
                BrowserResult::AgentObservation(result),
            ))))
        };
        match request {
            FeatureRequest::Query(Query::Browser(BrowserQuery::ListAgentRuns { .. })) => {
                observation(ObservationReply::Runs {
                    scopes: self.scopes.clone(),
                })
            }
            FeatureRequest::Query(Query::Browser(BrowserQuery::GetAgentSubscription {
                subscription,
            })) => {
                self.serial += 1;
                observation(ObservationReply::Subscription {
                    subscription: subscription.clone(),
                    scope: self.subscriptions[subscription].clone(),
                    token: Some(oid(900 + self.serial)),
                    state: ObservationState::Starting,
                })
            }
            FeatureRequest::Query(Query::Browser(BrowserQuery::GetAgentObservation { scope }))
                if self.revoked.iter().any(|run| run == scope.run.as_str()) =>
            {
                observation(ObservationReply::State(ObservationState::Revoked))
            }
            FeatureRequest::Query(Query::Browser(BrowserQuery::GetAgentObservation { scope })) => {
                observation(ObservationReply::Snapshot(Box::new(ObservationSnapshot {
                    scope: scope.clone(),
                    revision: 1,
                    state: ObservationState::Live,
                    tabs: vec![ObservationTab {
                        id: oid(1),
                        title: "Example".into(),
                        url: "https://example.test".into(),
                    }],
                    active_tab: Some(oid(1)),
                    activity: Vec::new(),
                })))
            }
            FeatureRequest::Command(Command::Browser(BrowserCommand::SubscribeAgentFrames {
                scope,
            })) => {
                self.serial += 1;
                let id = oid(100 + self.serial);
                self.subscriptions.insert(id.clone(), scope.clone());
                command(ObservationResult::Subscribed {
                    subscription: id,
                    state: ObservationState::Starting,
                })
            }
            FeatureRequest::Command(Command::Browser(BrowserCommand::UnsubscribeAgentFrames {
                subscription,
            })) => {
                self.subscriptions.remove(subscription);
                command(ObservationResult::Unsubscribed {})
            }
            other => panic!("the browser feature asked {other:?}"),
        }
    }

    /// The runs a subscribe was asked for, in order.
    fn subscribed(&self) -> Vec<String> {
        self.asked
            .iter()
            .filter_map(|request| match request {
                FeatureRequest::Command(Command::Browser(
                    BrowserCommand::SubscribeAgentFrames { scope },
                )) => Some(scope.run.to_string()),
                _ => None,
            })
            .collect()
    }

    fn unsubscribed(&self) -> usize {
        self.asked
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    FeatureRequest::Command(Command::Browser(
                        BrowserCommand::UnsubscribeAgentFrames { .. }
                    ))
                )
            })
            .count()
    }

    fn listed(&self) -> usize {
        self.asked
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    FeatureRequest::Query(Query::Browser(BrowserQuery::ListAgentRuns { .. }))
                )
            })
            .count()
    }
}

impl Screen {
    /// Settles the window and answers what the browser feature asks until it asks no more.
    fn serve_browser(&mut self, core: &mut Browser, kids: &[(&str, &str)]) {
        for _ in 0..16 {
            let mut answered = false;
            for action in self.list_kids(kids) {
                let Action::Feature(FeatureAction {
                    feature: FeatureId::Browser,
                    tag,
                    request,
                }) = action
                else {
                    continue;
                };
                let reply = core.answer(&request);
                core.asked.push(request);
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(FeatureId::Browser, tag, reply);
                answered = true;
            }
            if !answered {
                return;
            }
        }
        panic!("the browser feature kept asking");
    }

    fn show_mode(&self, mode: &str, run: &str) -> String {
        format!("Show {mode} of {}", name_of(run))
    }

    /// The pane's mode control: the button of a wide pane, or the menu of a narrow one that
    /// names the mode shown.
    fn view_control(&self, run: &str) -> Option<Rect> {
        let name = name_of(run);
        let button = format!("Show Transcript of {name}");
        let menu = format!("View of {name}:");
        self.harness
            .query_by_label(&button)
            .or_else(|| self.harness.query_by_label_contains(&menu))
            .map(|node| node.rect())
    }

    /// Opens the narrow pane's menu; false when the pane has buttons.
    fn open_view_menu(&mut self, run: &str) -> bool {
        let name = name_of(run);
        if self
            .harness
            .query_by_label(&format!("Show Transcript of {name}"))
            .is_some()
        {
            return false;
        }
        self.harness
            .get_by_label_contains(&format!("View of {name}:"))
            .click();
        self.harness.run_steps(3);
        true
    }

    fn mode_enabled(&mut self, mode: &str, run: &str) -> bool {
        let label = self.show_mode(mode, run);
        let opened = self.open_view_menu(run);
        let enabled = self.pane_enabled(&label);
        if opened {
            self.harness.key_press(egui::Key::Escape);
            self.harness.run_steps(3);
        }
        enabled
    }

    fn press_mode(&mut self, mode: &str, run: &str) {
        let label = self.show_mode(mode, run);
        self.open_view_menu(run);
        self.press_pane(&label);
    }

    fn pane_enabled(&self, label: &str) -> bool {
        !self
            .harness
            .get_by_label(label)
            .accesskit_node()
            .is_disabled()
    }

    fn press_pane(&mut self, label: &str) {
        self.harness.get_by_label(label).click();
        self.harness.run_steps(4);
    }
}

fn job(run: &str, uid: &str, handle: &str, seq: u64) -> ShellJobView {
    view(json!({
        "thread": "thr-1", "run": run, "job_uid": uid, "handle": handle,
        "command": format!("cargo test -p {uid}"), "state": "running", "observed_seq": seq.to_string(),
    }))
}

fn give_output(screen: &Screen, job: &ShellJobView, text: &str) {
    let mut shared = screen.shared.lock().unwrap();
    let key = crate::core_client::transcript_shell_output::key_of(job);
    shared.cache.shell_output_begin(&key);
    shared.cache.shell_tails.read(ShellOutput {
        thread: job.thread.clone(),
        run: job.run.clone(),
        job_uid: job.job_uid.clone(),
        available_from: 0,
        offset: 0,
        chunk: text.to_owned(),
        output_end: text.len() as u64,
    });
}

fn add_job(screen: &Screen, job: &ShellJobView) {
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .shell_jobs
        .insert(job.clone());
}

fn say(screen: &Screen, run: &str, lines: &str) {
    screen.shared.lock().unwrap().cache.run_history.insert(
        run.to_owned(),
        vec![view(json!({
            "thread": "thr-1", "run": run, "index": "0", "role": "assistant",
            "content": {"type": "inline", "payload": {"text": lines}},
        }))],
    );
}

// Given: three subagents at work, a browser page listed for the first only, a shell job
//        for the second only
// When: the window is drawn
// Then: every pane has Transcript, Browser and Shell; Browser is enabled where a page is
//       listed and Shell where a job is known, and Transcript always
#[test]
fn browser_and_shell_are_enabled_only_where_the_run_has_a_page_or_a_job() {
    let mut screen = open(vec2(1440.0, 900.0), &RUNNING);
    add_job(&screen, &job("run-1-b", "job-b1", "job-1", 1));
    let mut core = Browser::listing(&["run-1-a"]);
    screen.serve_browser(&mut core, &RUNNING);
    for run in ["run-1-a", "run-1-b"] {
        assert!(screen.mode_enabled("Transcript", run), "{run}");
    }
    assert!(screen.mode_enabled("Browser", "run-1-a"));
    assert!(!screen.mode_enabled("Browser", "run-1-b"));
    assert!(!screen.mode_enabled("Shell", "run-1-a"));
    assert!(screen.mode_enabled("Shell", "run-1-b"));
    assert!(screen.run_tabs().is_empty());
    assert_eq!(core.subscribed().len(), 0, "listing subscribes to nothing");
    assert_eq!(core.listed(), 1);
}

// Given: two panes with a page each
// When: Browser is chosen in the first, then in the second, then Observe this run in the
//       first, and finally the first goes back to its transcript
// Then: only the last chosen is subscribed at a time; the other keeps its place with
//       "No image" and the button; leaving the transcript releases the watch and the second
//       is not watched in its place
#[test]
fn one_browser_is_watched_and_the_others_offer_to_take_over() {
    let mut screen = open(vec2(1440.0, 1800.0), &RUNNING);
    let mut core = Browser::listing(&["run-1-a", "run-1-b"]);
    screen.serve_browser(&mut core, &RUNNING);

    screen.press_mode("Browser", "run-1-a");
    screen.serve_browser(&mut core, &RUNNING);
    assert_eq!(core.subscribed(), ["run-1-a"]);
    screen.harness.get_by_label("Waiting for a frame…");

    screen.press_mode("Browser", "run-1-b");
    screen.serve_browser(&mut core, &RUNNING);
    assert_eq!(core.subscribed(), ["run-1-a", "run-1-b"]);
    assert_eq!(core.unsubscribed(), 1, "the first was let go");
    screen
        .harness
        .get_by_label(&format!("Observe this run, {}", name_of("run-1-a")));

    screen.press_pane(&format!("Observe this run, {}", name_of("run-1-a")));
    screen.serve_browser(&mut core, &RUNNING);
    assert_eq!(core.subscribed(), ["run-1-a", "run-1-b", "run-1-a"]);
    assert_eq!(core.unsubscribed(), 2);

    screen.press_mode("Transcript", "run-1-a");
    screen.serve_browser(&mut core, &RUNNING);
    assert_eq!(
        core.unsubscribed(),
        3,
        "a pane that shows no page watches none"
    );
    assert_eq!(
        core.subscribed().len(),
        3,
        "the other pane is not watched in its place"
    );
    assert!(screen.run_tabs().is_empty());
}

// Given: a page watched in the first of three panes in the 1024×768 dock
// When: the column is scrolled until that pane is out of view
// Then: the watch is released, as the pane is not drawn
#[test]
fn a_pane_scrolled_out_of_view_does_not_hold_the_watch() {
    let mut screen = open(vec2(1024.0, 768.0), &RUNNING);
    let mut core = Browser::listing(&["run-1-a"]);
    screen.serve_browser(&mut core, &RUNNING);
    screen.press_mode("Browser", "run-1-a");
    screen.serve_browser(&mut core, &RUNNING);
    assert_eq!(core.subscribed(), ["run-1-a"]);
    assert_eq!(core.unsubscribed(), 0);

    let at = screen.view_control("run-1-a").unwrap().center();
    screen.harness.hover_at(at);
    screen.harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -4000.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Default::default(),
    });
    screen.harness.run_steps(30);
    screen.serve_browser(&mut core, &RUNNING);
    assert!(screen.view_control("run-1-a").is_none());
    assert_eq!(core.unsubscribed(), 1);
}

// Given: two runs whose shell jobs have the same handle, one of them with a second job
// When: Shell is chosen in both panes and the second job is picked in the first
// Then: each pane shows only its own run's jobs and output, the pick changes only its pane,
//       and no tab is added
#[test]
fn each_pane_shows_the_jobs_of_its_own_run_whatever_the_handle() {
    let mut screen = open(vec2(1440.0, 1000.0), &RUNNING);
    let a1 = job("run-1-a", "job-a1", "job-1", 1);
    let a2 = job("run-1-a", "job-a2", "job-2", 3);
    let b1 = job("run-1-b", "job-b1", "job-1", 2);
    for job in [&a1, &a2, &b1] {
        add_job(&screen, job);
    }
    give_output(&screen, &a1, "output of a one");
    give_output(&screen, &a2, "output of a two");
    give_output(&screen, &b1, "output of b one");
    let mut core = Browser::listing(&[]);
    screen.serve_browser(&mut core, &RUNNING);

    screen.press_mode("Shell", "run-1-a");
    screen.press_mode("Shell", "run-1-b");
    screen.harness.get_by_label("output of a two");
    screen.harness.get_by_label("output of b one");
    assert!(screen.harness.query_by_label("output of a one").is_none());

    screen.press_pane(&format!("Shell job job-1, running, {}", name_of("run-1-a")));
    screen.harness.get_by_label("output of a one");
    screen.harness.get_by_label("output of b one");
    assert!(screen.harness.query_by_label("output of a two").is_none());
    assert!(screen.run_tabs().is_empty());
}

// Given: a run whose last reply has three lines
// When: its pane shows Browser or Shell
// Then: the last two lines stay under the body, oldest first, in at most two rows of the
//       pane, and the transcript's own text is not drawn twice
#[test]
fn browser_and_shell_keep_the_last_two_lines_under_them() {
    let mut screen = open(vec2(1440.0, 900.0), &RUNNING);
    say(&screen, "run-1-a", "one\ntwo\nthree");
    add_job(&screen, &job("run-1-a", "job-a1", "job-1", 1));
    let mut core = Browser::listing(&["run-1-a"]);
    screen.serve_browser(&mut core, &RUNNING);
    for mode in ["Shell", "Browser"] {
        screen.press_mode(mode, "run-1-a");
        screen.serve_browser(&mut core, &RUNNING);
        let foot = screen.rect(&format!("Last lines of {}", name_of("run-1-a")));
        let line = screen.rect("two");
        assert!(foot.contains_rect(line), "{mode}: {foot:?} {line:?}");
        assert!(screen.rect("three").top() > line.top());
        assert!(screen.harness.query_by_label("one").is_none(), "{mode}");
        let page = screen.rect(&match mode {
            "Shell" => format!("Shell jobs of {}", name_of("run-1-a")),
            _ => format!("Browser page of {}", name_of("run-1-a")),
        });
        assert!(
            page.bottom() <= foot.top() + 1.0,
            "{mode}: {page:?} {foot:?}"
        );
        assert!(
            foot.height() < 3.0 * line.height(),
            "{mode}: {}",
            foot.height()
        );
        assert!(
            screen
                .harness
                .query_by_label(&transcript("run-1-a"))
                .is_none(),
            "{mode}: the transcript is not drawn as well"
        );
    }
}

// Given: the default dock at 1024×768 and at 1440×900 (a narrow pane), a page and a job for
//        the first pane
// When: the window is drawn, and the menu of the heading is opened
// Then: the menu that names the mode shown is one control inside the tab, on the row of the
//       pane's title, the modes can be chosen in it, and the pane keeps four lines of its text
#[test]
fn a_narrow_pane_offers_its_modes_in_one_menu_on_the_row_of_its_title() {
    for size in [vec2(1024.0, 768.0), vec2(1440.0, 900.0)] {
        let mut screen = open(size, &KIDS);
        add_job(&screen, &job("run-1-a", "job-a1", "job-1", 1));
        let mut core = Browser::listing(&["run-1-a"]);
        screen.serve_browser(&mut core, &KIDS);
        let tab = screen.rect(TAB);
        let menu = screen.view_control("run-1-a").expect("the menu is drawn");
        assert!(
            screen
                .harness
                .query_by_label("Show Browser of agent a")
                .is_none(),
            "{size:?}: the buttons are not drawn as well"
        );
        assert!(
            tab.contains_rect(menu.shrink(0.5)),
            "{size:?}: {menu:?} is outside {tab:?}"
        );
        let on_the_row = screen
            .harness
            .get_all_by_label("agent a")
            .any(|title| (title.rect().center().y - menu.center().y).abs() < 2.0);
        assert!(
            on_the_row,
            "{size:?}: the title and the menu {menu:?} share a row"
        );
        assert!(screen.mode_enabled("Transcript", "run-1-a"));
        assert!(screen.mode_enabled("Shell", "run-1-a"));
        let text = screen.rect(&transcript("run-1-a")).intersect(tab);
        let lines = 4.0 * screen.body_font_size();
        assert!(
            text.height() >= lines,
            "{size:?}: {} of text",
            text.height()
        );
    }
}

// Given: a pane in Shell mode whose last job goes away
// When: the cache drops it
// Then: the pane goes back to its transcript
#[test]
fn a_mode_whose_jobs_are_gone_gives_way_to_the_transcript() {
    let mut screen = open(vec2(1440.0, 900.0), &RUNNING);
    let only = job("run-1-a", "job-a1", "job-1", 1);
    add_job(&screen, &only);
    screen.serve_browser(&mut Browser::listing(&[]), &RUNNING);
    screen.press_mode("Shell", "run-1-a");
    screen
        .harness
        .get_by_label(&format!("Shell jobs of {}", name_of("run-1-a")));

    screen.shared.lock().unwrap().cache.shell_jobs = Default::default();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(&transcript("run-1-a"));
    assert!(!screen.mode_enabled("Shell", "run-1-a"));
}

/// A window of `size` that has not been settled yet, so that the first requests of the
/// browser feature reach [`Screen::serve_browser`].
fn open(size: egui::Vec2, kids: &[(&str, &str)]) -> Screen {
    bare_window(size, 256, kids)
}

// Given: a page watched in the first pane, which the core then answers as revoked
// When: the watch reads its snapshot
// Then: the pane goes back to its transcript and Browser is disabled, with no new list of
//       runs read to find that out
#[test]
fn a_revoked_page_sends_its_pane_back_to_the_transcript_before_the_next_list() {
    let mut screen = open(vec2(1440.0, 900.0), &RUNNING);
    let mut core = Browser::listing(&["run-1-a"]);
    screen.serve_browser(&mut core, &RUNNING);
    core.revoked.push("run-1-a".to_owned());
    screen.press_mode("Browser", "run-1-a");
    screen.serve_browser(&mut core, &RUNNING);
    screen.harness.run_steps(4);
    screen.harness.get_by_label(&transcript("run-1-a"));
    assert!(!screen.mode_enabled("Browser", "run-1-a"));
    assert_eq!(core.listed(), 1);
}

// Given: a page watched in the first of three panes in the 1024×768 dock
// When: the column is scrolled until only the foot of that pane is in view
// Then: the pane's body is not drawn and the watch is released, though part of the pane is
//       still in view
#[test]
fn a_pane_whose_body_is_out_of_view_does_not_hold_the_watch_though_its_foot_is_in_view() {
    let mut screen = open(vec2(1024.0, 768.0), &RUNNING);
    let mut core = Browser::listing(&["run-1-a"]);
    screen.serve_browser(&mut core, &RUNNING);
    screen.press_mode("Browser", "run-1-a");
    screen.serve_browser(&mut core, &RUNNING);
    assert_eq!(core.unsubscribed(), 0);

    let page = format!("Browser page of {}", name_of("run-1-a"));
    let foot = format!("Last lines of {}", name_of("run-1-a"));
    let tab = screen.rect(TAB);
    let at = screen.rect(&page).center();
    screen.harness.hover_at(at);
    let mut foot_only = false;
    for _ in 0..400 {
        screen.harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -6.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        });
        screen.harness.run_steps(2);
        if screen.harness.query_by_label(&page).is_none()
            && screen
                .harness
                .query_by_label(&foot)
                .is_some_and(|foot| foot.rect().intersects(tab))
        {
            foot_only = true;
            break;
        }
    }
    assert!(foot_only, "a scroll position with only the foot in view");
    screen.serve_browser(&mut core, &RUNNING);
    assert_eq!(
        core.unsubscribed(),
        1,
        "the page is not in view, so not watched"
    );
}

// Given: a Subagents tab wider than the narrow range (a pane over 760 points), with a page, a
//        job and a reply of three lines for the first pane
// When: the heading's buttons choose Shell, Browser and Transcript in turn
// Then: each choice shows its body, the last two lines stay under Shell and Browser, and the
//       three buttons are in order inside the tab
#[test]
fn a_wide_pane_switches_its_view_and_keeps_the_last_two_lines() {
    let mut screen = open(vec2(3300.0, 1200.0), &RUNNING);
    say(&screen, "run-1-a", "one\ntwo\nthree");
    add_job(&screen, &job("run-1-a", "job-a1", "job-1", 1));
    give_output(&screen, &job("run-1-a", "job-a1", "job-1", 1), "built fine");
    let mut core = Browser::listing(&["run-1-a"]);
    screen.serve_browser(&mut core, &RUNNING);
    let tab = screen.rect(TAB);
    assert!(tab.width() > 760.0, "the pane is {} wide", tab.width());

    let rects: Vec<Rect> = ["Transcript", "Browser", "Shell"]
        .iter()
        .map(|mode| screen.rect(&screen.show_mode(mode, "run-1-a")))
        .collect();
    assert!(rects.iter().all(|rect| tab.contains_rect(rect.shrink(0.5))));
    assert!(rects[0].right() <= rects[1].left() + 1.0 && rects[1].right() <= rects[2].left() + 1.0);
    assert_eq!(rects[0].top(), rects[2].top(), "one row at this width");

    let foot = format!("Last lines of {}", name_of("run-1-a"));
    for (mode, body, shown) in [
        (
            "Shell",
            format!("Shell jobs of {}", name_of("run-1-a")),
            "built fine",
        ),
        (
            "Browser",
            format!("Browser page of {}", name_of("run-1-a")),
            "Waiting for a frame…",
        ),
    ] {
        screen.press_mode(mode, "run-1-a");
        screen.serve_browser(&mut core, &RUNNING);
        screen.harness.get_by_label(shown);
        let (foot, body) = (screen.rect(&foot), screen.rect(&body));
        assert!(body.bottom() <= foot.top() + 1.0, "{mode}");
        assert!(foot.contains_rect(screen.rect("two")), "{mode}");
        assert!(foot.contains_rect(screen.rect("three")), "{mode}");
        assert!(screen.harness.query_by_label("one").is_none(), "{mode}");
    }
    screen.press_mode("Transcript", "run-1-a");
    screen.serve_browser(&mut core, &RUNNING);
    screen.harness.get_by_label(&transcript("run-1-a"));
}

// Given: one run whose Shell pane holds a finished job (exit 0, the newest) and a running one
// When: Shell is chosen in the pane, then the running job is picked
// Then: both frames are saved to `EVORCH_CORE_CLIENT_CAPTURE` with `-subagent-shell-exit0` and
// `-subagent-shell-running` on the stem, when that variable is set.
#[test]
fn subagent_shell_capture() {
    if std::env::var("EVORCH_CORE_CLIENT_CAPTURE").is_err() {
        return;
    }
    let mut screen = open(vec2(1100.0, 700.0), &RUNNING);
    let running = job("run-1-a", "job-a1", "job-1", 1);
    let finished = view(json!({
        "thread": "thr-1", "run": "run-1-a", "job_uid": "job-a2", "handle": "job-2",
        "command": "cargo test -p job-a2", "state": "completed", "exit_code": 0,
        "observed_seq": "3",
    }));
    for job in [&running, &finished] {
        add_job(&screen, job);
    }
    give_output(&screen, &running, "output of a one");
    give_output(&screen, &finished, "output of a two");
    let mut core = Browser::listing(&[]);
    screen.serve_browser(&mut core, &RUNNING);
    screen.press_mode("Shell", "run-1-a");
    screen.harness.get_by_label("output of a two");
    screen.capture("subagent-shell-exit0");
    screen.press_pane(&format!("Shell job job-1, running, {}", name_of("run-1-a")));
    screen.harness.get_by_label("output of a one");
    screen.capture("subagent-shell-running");
}
