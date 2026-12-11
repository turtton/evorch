//! What a stacked pane shows besides its transcript: the choices that are kept, a page's
//! still picture and its label, and the shell job a pane picks.
use std::cell::Cell;
use std::time::Duration;

use egui::{ColorImage, TextureOptions, Vec2};
use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::ids::RunId;
use workbench_protocol::namespaces::execution::shell::ShellJobView;

use super::browser_mode::{self, Page, age_text};
use super::modes::{Modes, PaneMode};
use super::shell_mode;
use crate::core_client::features::browser::observation::{Availability, PaneView};

fn run(id: &str) -> RunId {
    RunId::new(id).unwrap()
}

// Given: ages of a still picture
// When: they are written
// Then: seconds, then minutes, then hours, rounded down
#[test]
fn an_age_is_written_in_the_largest_whole_unit() {
    assert_eq!(age_text(Duration::from_millis(900)), "0s ago");
    assert_eq!(age_text(Duration::from_secs(59)), "59s ago");
    assert_eq!(age_text(Duration::from_secs(60)), "1m ago");
    assert_eq!(age_text(Duration::from_secs(3599)), "59m ago");
    assert_eq!(age_text(Duration::from_secs(7200)), "2h ago");
}

// Given: choices for two runs, one with a job and a page
// When: one run ends and the thread then changes
// Then: the ended run's choices go, the other's stay, and a change of thread clears all; the
//       transcript is the default and is not kept as a choice
#[test]
fn the_choices_of_a_run_go_with_the_run_and_with_the_thread() {
    let mut modes = Modes::default();
    assert_eq!(modes.get(&run("a")), PaneMode::Transcript);
    assert_eq!(modes.foot_lines(), 0);
    modes.set(&run("a"), PaneMode::Browser);
    modes.set(&run("b"), PaneMode::Shell);
    modes.select_job(&run("b"), "job-1");
    assert_eq!(modes.foot_lines(), 2);

    modes.retain(|r| r.as_str() == "b");
    assert_eq!(modes.get(&run("a")), PaneMode::Transcript);
    assert_eq!(modes.get(&run("b")), PaneMode::Shell);
    assert_eq!(modes.job(&run("b")), Some("job-1"));

    modes.set(&run("b"), PaneMode::Transcript);
    assert_eq!(modes.foot_lines(), 0, "no pane shows a foot any more");
    modes.set(&run("a"), PaneMode::Shell);
    modes.clear();
    assert_eq!(modes.get(&run("a")), PaneMode::Transcript);
    assert_eq!(modes.job(&run("b")), None);
}

fn job(uid: &str, handle: &str) -> ShellJobView {
    serde_json::from_value(serde_json::json!({
        "thread": "t1", "run": "a", "job_uid": uid, "handle": handle,
        "state": "running", "observed_seq": "1",
    }))
    .unwrap()
}

// Given: two jobs, the newest first
// When: a pane shows with no choice, a choice, and a choice of a job that is gone
// Then: the newest, the chosen, and the newest again
#[test]
fn a_pane_shows_the_chosen_job_else_the_newest() {
    let (new, old) = (job("uid-2", "job-2"), job("uid-1", "job-1"));
    let jobs = [&new, &old];
    assert_eq!(shell_mode::shown(&jobs, None).unwrap().job_uid, "uid-2");
    assert_eq!(
        shell_mode::shown(&jobs, Some("uid-1")).unwrap().job_uid,
        "uid-1"
    );
    assert_eq!(
        shell_mode::shown(&jobs, Some("gone")).unwrap().job_uid,
        "uid-2"
    );
    assert!(shell_mode::shown(&[], Some("uid-1")).is_none());
}

/// What a page drew, and whether Observe this run was pressed.
struct Drawn {
    observed: Cell<bool>,
}

/// Draws a page in a column `width` wide, with a picture or none, as `parts` says it stands.
fn page(
    width: f32,
    availability: Availability,
    parts: PaneViewParts,
    with_picture: bool,
) -> (Harness<'static>, std::rc::Rc<Drawn>) {
    let drawn = std::rc::Rc::new(Drawn {
        observed: Cell::new(false),
    });
    let seen = drawn.clone();
    let mut texture = None;
    let harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(Vec2::new(width, 240.0))
        .build_ui(move |ui| {
            let handle = texture.get_or_insert_with(|| {
                ui.ctx()
                    .load_texture("picture", ColorImage::example(), TextureOptions::LINEAR)
            });
            let page = Page {
                name: "agent a",
                availability,
                view: PaneView {
                    texture: with_picture.then_some(&*handle),
                    live: parts.live,
                    waiting: parts.waiting,
                    age: parts.age,
                    note: parts.note,
                },
            };
            if browser_mode::draw(ui, &page) {
                seen.observed.set(true);
            }
        });
    (harness, drawn)
}

#[derive(Clone, Copy)]
struct PaneViewParts {
    live: bool,
    waiting: bool,
    age: Option<Duration>,
    note: Option<&'static str>,
}

const STILL: PaneViewParts = PaneViewParts {
    live: false,
    waiting: false,
    age: Some(Duration::from_secs(12)),
    note: None,
};

// Given: a pane that is not the watched one, with a still picture taken 12 seconds ago, at the
//        narrowest width the panes are used at and at a wide one
// When: it is drawn and the button is pressed
// Then: it says "12s ago" and offers Observe this run, which asks to watch its run
#[test]
fn a_still_picture_says_how_old_it_is_and_offers_to_watch_its_run() {
    for width in [300.0, 760.0] {
        let (mut harness, drawn) = page(width, Availability::Available, STILL, true);
        harness.run();
        harness.get_by_label("12s ago");
        harness.get_by_label("Observe this run, agent a").click();
        harness.run();
        assert!(drawn.observed.get(), "{width}");
    }
}

// Given: the watched pane, a pane that never had a picture, one that waits for its first
//        frame, and one whose list of runs is not known
// When: they are drawn
// Then: the watched one says it is live and offers nothing; the empty one says it has no
//       image and offers the watch; the waiting one says so and offers nothing; the unknown
//       one has the button disabled
#[test]
fn a_pane_says_what_it_has_and_offers_the_watch_only_when_it_can_be_taken() {
    let (mut live, _) = page(
        400.0,
        Availability::Available,
        PaneViewParts {
            live: true,
            waiting: false,
            age: None,
            note: None,
        },
        true,
    );
    live.run();
    live.get_by_label("Live");
    assert!(live.query_by_label("Observe this run, agent a").is_none());

    let (mut empty, _) = page(
        400.0,
        Availability::Available,
        PaneViewParts { age: None, ..STILL },
        false,
    );
    empty.run();
    empty.get_by_label("No image");
    empty.get_by_label("Observe this run, agent a");

    let (mut waiting, _) = page(
        400.0,
        Availability::Available,
        PaneViewParts {
            waiting: true,
            ..STILL
        },
        true,
    );
    waiting.run();
    waiting.get_by_label("Waiting for a frame…");
    assert!(
        waiting
            .query_by_label("Observe this run, agent a")
            .is_none()
    );

    let (mut unknown, drawn) = page(400.0, Availability::Unknown, STILL, true);
    unknown.run();
    unknown.get_by_label("Observe this run, agent a").click();
    unknown.run();
    assert!(!drawn.observed.get(), "a disabled button does not ask");
}
