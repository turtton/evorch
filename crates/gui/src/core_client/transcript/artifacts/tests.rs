//! The card of a presentation as the conversation draws it, and the request Open makes.
use std::collections::BTreeSet;

use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::ids::{ProjectId, ThreadId};

use super::super::tests::{State, history};
use super::super::{Scope, TranscriptView, transcript};
use super::*;
use crate::core_client::cache::Cache;
use crate::core_client::inline_live::{
    CardKey, Declared, InlineHost, InlineSignal, InlineView, Stage,
};

pub(super) fn card(
    run: &str,
    index: u64,
    thread: &str,
    artifacts: serde_json::Value,
) -> CommittedMessage {
    serde_json::from_value(serde_json::json!({
        "thread": thread, "run": run, "index": index.to_string(), "role": "artifacts",
        "content": {"type": "inline", "payload": {"text": ""}},
        "presentation": {"title": "Compare", "caption": "Two renders", "artifacts": artifacts},
    }))
    .unwrap()
}

pub(super) fn artifact(
    id: u8,
    title: &str,
    media_type: &str,
    caption: Option<&str>,
) -> serde_json::Value {
    let mut item = serde_json::json!({
        "artifact_id": format!("artifact-{id:032x}"), "digest": format!("{id:064x}"),
        "title": title, "media_type": media_type,
    });
    if let Some(caption) = caption {
        item["caption"] = caption.into();
    }
    item
}

pub(super) fn summary(id: &str, project: &str) -> workbench_protocol::views::ThreadSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "project": project, "title": "T", "state": "idle",
        "revision": "1", "updated_at": "1",
    }))
    .unwrap()
}

fn cache(rows: Vec<CommittedMessage>, threads: &[(&str, &str)]) -> Cache {
    let mut cache = history(rows);
    for (id, project) in threads {
        cache.threads.insert((*id).into(), summary(id, project));
    }
    cache
}

fn harness(cache: Cache) -> Harness<'static, State> {
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder().allow_missing_glyphs().build_ui_state(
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

pub(super) fn opened(state: &mut State) -> Vec<OpenArtifact> {
    std::mem::take(&mut state.effects)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::OpenArtifact(open) => Some(open),
            _ => None,
        })
        .collect()
}

/// The pages the person asked to open in the default app, in the effects of the frames so far.
pub(super) fn in_default_app(state: &mut State) -> Vec<OpenArtifact> {
    std::mem::take(&mut state.effects)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::OpenInDefaultApp(open) => Some(open),
            _ => None,
        })
        .collect()
}

/// Presses the primary button at `pos` and lets it go.
pub(super) fn press_at<S>(harness: &mut Harness<'_, S>, pos: egui::Pos2) {
    harness.hover_at(pos);
    harness.run_steps(1);
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_steps(2);
}

/// A point in the middle of the frame under the title of the page card `title`.
pub(super) fn over_frame_of<S>(harness: &Harness<'_, S>, title: &str) -> egui::Pos2 {
    let at = harness.get_by_label(title).rect();
    egui::pos2(at.center().x, at.max.y + MIN_PREVIEW_HEIGHT / 2.0)
}

// Given: a presentation of an image and a page, the image listed twice, with captions
// Then: the card shows its title and caption and each artifact's title, caption and type, in the
//       order they were presented, with an Open on each image and none on the page (a page is
//       opened from the row's menu)
#[test]
fn a_card_shows_what_was_presented_in_order() {
    let row = card(
        "r",
        3,
        "thr",
        serde_json::json!([
            artifact(1, "Before", "image/png", Some("the old one")),
            artifact(2, "Report", "text/html", None),
            artifact(1, "Before again", "image/png", None),
        ]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1")]));
    harness.run_steps(2);
    harness.get_by_label_contains("Compare");
    harness.get_by_label("Two renders");
    harness.get_by_label("the old one");
    harness.get_by_label("Report");
    harness.get_by_label("text/html");
    assert_eq!(harness.get_all_by_label("image/png").count(), 2);
    assert_eq!(harness.get_all_by_label_contains("Open ").count(), 2);
    assert!(harness.query_by_label("Open Report").is_none());
    let titles = ["Before", "Report", "Before again"];
    let ys: Vec<_> = titles
        .iter()
        .map(|title| harness.get_by_label(title).rect().min.y)
        .collect();
    assert!(ys.windows(2).all(|w| w[0] < w[1]), "{ys:?}");
}

// Given: a presentation with no artifacts
// Then: the card stays and says so
#[test]
fn an_empty_presentation_keeps_its_card() {
    let mut harness = harness(cache(
        vec![card("r", 0, "thr", serde_json::json!([]))],
        &[("thr", "p-1")],
    ));
    harness.run_steps(2);
    harness.get_by_label("No artifacts were presented.");
}

// Given: two conversations of different projects and a card committed to the first
// When: Open is pressed on an image of the card
// Then: the request names that artifact in the card's conversation and in that conversation's
//       project, whatever else is selected
#[test]
fn open_names_the_artifact_of_the_card_in_its_threads_project() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([
            artifact(1, "Before", "image/png", None),
            artifact(2, "Report", "text/html", None),
            artifact(3, "After", "image/png", None),
        ]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1"), ("other", "p-2")]));
    harness.run_steps(2);
    harness.get_by_label("Open After").click();
    harness.run_steps(2);
    let requests = opened(harness.state_mut());
    assert_eq!(
        requests,
        [OpenArtifact {
            reference: ArtifactRef {
                project: ProjectId::new("p-1").unwrap(),
                thread: ThreadId::new("thr").unwrap(),
                artifact_id: format!("artifact-{:032x}", 3),
                digest: format!("{:064x}", 3),
            },
            title: "After".into(),
            media_type: "image/png".into(),
        }]
    );
    assert!(!requests[0].is_page());
}

// Given: a page row in a transcript that offers no live page (a Run tab, the Subagents tab)
// When: the row is right-clicked and "Open in default app" is chosen
// Then: one request leaves naming that artifact in the card's conversation and project; nothing
//       else is asked, and the page is not opened in a pane
#[test]
fn the_menu_of_a_page_row_opens_it_in_the_default_app() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([
            artifact(1, "Before", "image/png", None),
            artifact(2, "Report", "text/html", None),
        ]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1"), ("other", "p-2")]));
    harness.run_steps(3);
    assert!(
        harness
            .query_by_label("Open Report in default app")
            .is_none()
    );
    harness.get_by_label("Report").click_secondary();
    harness.run_steps(3);
    assert!(
        harness.query_by_label("Expand").is_none(),
        "nothing is enlarged where no page runs"
    );
    harness.state_mut().effects.clear();
    harness.get_by_label("Open Report in default app").click();
    harness.run_steps(2);
    let effects = std::mem::take(&mut harness.state_mut().effects);
    let asked: Vec<_> = effects
        .iter()
        .filter(|effect| {
            !matches!(
                effect,
                Effect::SnapshotCandidate(_) | Effect::ImageCandidate(_)
            )
        })
        .collect();
    let [Effect::OpenInDefaultApp(open)] = asked.as_slice() else {
        panic!("{} effects", asked.len());
    };
    assert_eq!(open.reference, reference(2));
    assert_eq!(open.reference.project, ProjectId::new("p-1").unwrap());
    assert_eq!(open.title, "Report");
    assert!(open.is_page());

    // An image row has no such item.
    harness.get_by_label("Before").click_secondary();
    harness.run_steps(3);
    assert!(
        harness
            .query_by_label("Open Before in default app")
            .is_none()
    );
}

// Given: a page row of a card the conversation only inherits, and one whose conversation's
//        project is not known
// Then: neither has the menu item
#[test]
fn the_menu_is_not_offered_for_an_inherited_card_or_an_unknown_project() {
    let page = |thread: &str| {
        card(
            "r",
            1,
            thread,
            serde_json::json!([artifact(2, "Report", "text/html", None)]),
        )
    };
    let mut inherited = harness(cache(
        vec![page("parent")],
        &[("thr", "p-1"), ("parent", "p-1")],
    ));
    inherited.run_steps(3);
    inherited.get_by_label("Report").click_secondary();
    inherited.run_steps(3);
    assert!(
        inherited
            .query_by_label("Open Report in default app")
            .is_none()
    );

    let mut unknown = harness(cache(vec![page("thr")], &[("other", "p-2")]));
    unknown.run_steps(3);
    unknown.get_by_label("Report").click_secondary();
    unknown.run_steps(3);
    assert!(
        unknown
            .query_by_label("Open Report in default app")
            .is_none()
    );
}

// Given: a card whose conversation the client has no summary of
// Then: Open is off, and nothing is requested
#[test]
fn open_is_off_without_the_conversations_project() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Before", "image/png", None)]),
    );
    let mut harness = harness(cache(vec![row], &[("other", "p-2")]));
    harness.run_steps(2);
    harness.get_by_label("Open Before").click();
    harness.run_steps(2);
    assert!(opened(harness.state_mut()).is_empty());
    assert!(harness.state().effects.is_empty());
}

// Given: an artifact id of the wrong shape that a damaged row could carry
// Then: no request leaves the card
#[test]
fn a_malformed_reference_is_never_requested() {
    let item: PresentedArtifactView = serde_json::from_value(serde_json::json!({
        "artifact_id": "artifact-1", "digest": "ff", "title": "x", "media_type": "image/png",
    }))
    .unwrap();
    let project = ProjectId::new("p").unwrap();
    assert!(open_request(Some(&project), &ThreadId::new("thr").unwrap(), &item).is_none());
}

// Given: a presentation changed in place
// Then: the data the view keeps its place by differs, so the messages in view stay where they are
#[test]
fn the_fingerprint_follows_what_changes_the_height_of_a_card() {
    let hashed = |row: &CommittedMessage| {
        use std::hash::{DefaultHasher, Hasher};
        let mut hasher = DefaultHasher::new();
        fingerprint(row.presentation.as_ref().unwrap(), &mut hasher);
        hasher.finish()
    };
    let one = card(
        "r",
        0,
        "thr",
        serde_json::json!([artifact(1, "A", "image/png", None)]),
    );
    let captioned = card(
        "r",
        0,
        "thr",
        serde_json::json!([artifact(1, "A", "image/png", Some("more text"))]),
    );
    let two = card(
        "r",
        0,
        "thr",
        serde_json::json!([
            artifact(1, "A", "image/png", None),
            artifact(2, "B", "image/png", None)
        ]),
    );
    assert_ne!(hashed(&one), hashed(&captioned));
    assert_ne!(hashed(&one), hashed(&two));
    let flat = card(
        "r",
        0,
        "thr",
        serde_json::json!([artifact(1, "A", "image/png", Some("ab cd"))]),
    );
    let broken = card(
        "r",
        0,
        "thr",
        serde_json::json!([artifact(1, "A", "image/png", Some("ab\ncd"))]),
    );
    assert_ne!(
        hashed(&flat),
        hashed(&broken),
        "the same length, another shape"
    );
    assert_eq!(hashed(&one), hashed(&one.clone()));
}

pub(super) fn reference(id: u8) -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("p-1").unwrap(),
        thread: ThreadId::new("thr").unwrap(),
        artifact_id: format!("artifact-{id:032x}"),
        digest: format!("{id:064x}"),
    }
}

fn candidates(state: &mut State) -> Vec<ArtifactRef> {
    std::mem::take(&mut state.effects)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::SnapshotCandidate(artifact) => Some(artifact),
            _ => None,
        })
        .collect()
}

/// A conversation of `count` cards, each presenting one page (`artifact-{n}`), in a window
/// too small to show them all.
fn long_conversation(count: u8, read_only: bool) -> Harness<'static, State> {
    long_conversation_logged(count, read_only, std::rc::Rc::default())
}

/// As [`long_conversation`], and `log` gets the number of candidates each pass left in the
/// effects (a pass that is only measured must leave none).
fn long_conversation_logged(
    count: u8,
    read_only: bool,
    log: std::rc::Rc<std::cell::RefCell<Vec<usize>>>,
) -> Harness<'static, State> {
    let rows = (1..=count)
        .map(|n| {
            card(
                "r",
                u64::from(n),
                "thr",
                serde_json::json!([artifact(n, &format!("Page {n}"), "text/html", None)]),
            )
        })
        .collect();
    let state = State {
        cache: cache(rows, &[("thr", "p-1")]),
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(480.0, 360.0))
        .build_ui_state(
            move |ui, state: &mut State| {
                let thread = ThreadId::new("thr").unwrap();
                super::super::render_transcript(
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
                    read_only,
                );
                log.borrow_mut().push(
                    state
                        .effects
                        .iter()
                        .filter(|effect| matches!(effect, Effect::SnapshotCandidate(_)))
                        .count(),
                );
            },
            state,
        )
}

// Given: a card of two pages and an image, a picture in each state the first page can have
// Then: the rows below the first page's frame sit where they sat, whatever the frame shows,
//       and only the pages get a frame
#[test]
fn a_page_row_keeps_one_frame_height_in_every_state() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([
            artifact(1, "First", "text/html", None),
            artifact(2, "Second", "text/html", None),
            artifact(3, "Plain", "image/png", None),
        ]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1")]));
    let board = harness.state().cache.card_snapshots.handle();
    harness.run_steps(3);
    let second = |harness: &Harness<'_, State>| harness.get_by_label("Second").rect().min.y;
    let plain = |harness: &Harness<'_, State>| harness.get_by_label("Plain").rect().min.y;
    let (before, before_plain) = (second(&harness), plain(&harness));
    let first_to_second = before - harness.get_by_label("First").rect().min.y;
    assert!(
        first_to_second >= MIN_PREVIEW_HEIGHT,
        "the first page's frame is between the rows: {first_to_second}"
    );
    let picture = || egui::ColorImage::filled([32, 18], egui::Color32::RED);
    let states: [Box<dyn Fn()>; 4] = [
        Box::new(|| board.making(&reference(1))),
        Box::new(|| board.failed(&reference(1))),
        Box::new(|| board.unavailable(&reference(1))),
        Box::new(|| {
            assert!(board.ready(&reference(1), picture(), &[]));
        }),
    ];
    for set in states {
        board.clear();
        set();
        harness.run_steps(3);
        assert_eq!(second(&harness), before);
        assert_eq!(plain(&harness), before_plain);
    }
}

// Given: a long conversation of page cards in a small window
// When: it settles
// Then: only the cards whose frame is in view ask for a picture, none of those above the view,
//       and the newest is among them
#[test]
fn only_the_frames_in_view_ask_for_a_picture() {
    let mut harness = long_conversation(12, false);
    harness.run_steps(6);
    candidates(harness.state_mut());
    harness.step();
    let asked = candidates(harness.state_mut());
    assert!(asked.contains(&reference(12)), "{asked:?}");
    assert!(!asked.contains(&reference(1)), "{asked:?}");
    assert!(asked.len() < 12);
}

// Given: a conversation drawn for the first time
// When: only that first frame (which measures) has run
// Then: nothing is asked for; the next frames do
#[test]
fn a_frame_that_is_only_measured_asks_for_nothing() {
    let log = std::rc::Rc::default();
    let mut harness = long_conversation_logged(3, false, std::rc::Rc::clone(&log));
    harness.run_steps(6);
    let log = log.borrow();
    assert_eq!(
        log[0], 0,
        "the pass that only measures asks for nothing: {log:?}"
    );
    assert!(
        log.iter().any(|&n| n > 0),
        "the passes after it do: {log:?}"
    );
}

// Given: the same conversation as a held cut (read only)
// Then: no frame in it asks for anything
#[test]
fn a_held_cut_asks_for_nothing() {
    let mut harness = long_conversation(6, true);
    harness.run_steps(6);
    assert!(harness.state().effects.is_empty());
}

// Given: a picture frame under the pointer
// When: the wheel turns over it
// Then: the conversation scrolls, as it does anywhere else
#[test]
fn the_wheel_over_a_frame_scrolls_the_conversation() {
    let mut harness = long_conversation(12, false);
    harness.run_steps(6);
    let title = |harness: &Harness<'_, State>| harness.get_by_label("Page 12").rect();
    let at = title(&harness);
    let over_frame = egui::pos2(at.center().x, at.max.y + MIN_PREVIEW_HEIGHT / 2.0);
    harness.hover_at(over_frame);
    harness.run_steps(1);
    let before = title(&harness).min.y;
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, 80.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    harness.run_steps(6);
    assert!(
        (title(&harness).min.y - before).abs() > 1.0,
        "the conversation did not move"
    );
}

// Given: an image card
// When: Open is pressed
// Then: the request for the artifacts feature is the only effect it makes
#[test]
fn open_makes_the_artifacts_effect_and_nothing_else() {
    let mut harness = harness(cache(
        vec![card(
            "r",
            1,
            "thr",
            serde_json::json!([artifact(1, "Report", "image/png", None)]),
        )],
        &[("thr", "p-1")],
    ));
    harness.run_steps(3);
    harness.state_mut().effects.clear();
    harness.get_by_label("Open Report").click();
    harness.run_steps(2);
    let others: Vec<_> = harness
        .state_mut()
        .effects
        .drain(..)
        .filter(|effect| {
            !matches!(
                effect,
                Effect::SnapshotCandidate(_) | Effect::ImageCandidate(_)
            )
        })
        .collect();
    assert!(
        matches!(others.as_slice(), [Effect::OpenArtifact(open)] if open.reference == reference(1))
    );
}

// Given: the widths and view heights around the limits
// Then: the frame is 16:9 of the width, held to 0.7 of the view and at least 120, the least
//       winning where the two meet
#[test]
fn the_frame_is_sixteen_by_nine_within_the_view_and_the_least() {
    assert_eq!(frame_height(480.0, 600.0), 270.0);
    assert_eq!(frame_height(960.0, 600.0), 420.0);
    assert_eq!(frame_height(160.0, 600.0), 120.0);
    assert_eq!(frame_height(480.0, 150.0), 120.0);
    assert_eq!(frame_height(960.0, 150.0), 120.0);
    assert_eq!(frame_height(960.0, 171.0), 120.0);
    assert!((frame_height(960.0, 172.0) - 120.4).abs() < 1e-3);
}

type Panel = std::rc::Rc<std::cell::Cell<f32>>;

/// Page cards above a bottom panel (the composer's place) of the height `panel` holds, which
/// the test may change between frames.
fn above_a_panel(rows: Vec<CommittedMessage>, panel: Panel) -> Harness<'static, State> {
    let state = State {
        cache: cache(rows, &[("thr", "p-1")]),
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(480.0, 400.0))
        .build_ui_state(
            move |ui, state: &mut State| {
                egui::Panel::bottom("composer")
                    .resizable(false)
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        ui.allocate_space(egui::vec2(ui.available_width(), panel.get()));
                    });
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
                        inline: Some(InlineHost {
                            live: None,
                            can_run: true,
                        }),
                    },
                    |_| {},
                    |_, _| {},
                    &mut state.effects,
                );
            },
            state,
        )
}

fn page_rows(count: u8) -> Vec<CommittedMessage> {
    (1..=count)
        .map(|n| {
            card(
                "r",
                u64::from(n),
                "thr",
                serde_json::json!([artifact(n, &format!("Page {n}"), "text/html", None)]),
            )
        })
        .collect()
}

fn frame_of(harness: &Harness<'_, State>, title: &str) -> egui::Rect {
    harness.get_by_label(&format!("Preview of {title}")).rect()
}

// Given: a frame limited by the view, and a panel under the transcript (the composer)
// When: the panel grows
// Then: the frame is 0.7 of what the transcript has left, so it shrinks by 0.7 of the growth
#[test]
fn the_view_the_frame_is_held_to_is_the_transcripts_not_the_windows() {
    let panel = Panel::new(std::cell::Cell::new(60.0));
    let mut harness = above_a_panel(page_rows(1), Panel::clone(&panel));
    harness.run_steps(4);
    let before = frame_of(&harness, "Page 1");
    assert!(
        before.height() < before.width() * 9.0 / 16.0 - 1.0,
        "{before:?}"
    );
    panel.set(200.0);
    harness.run_steps(4);
    let after = frame_of(&harness, "Page 1");
    assert!(
        (before.height() - after.height() - 0.7 * 140.0).abs() < 1.0,
        "{} -> {}",
        before.height(),
        after.height()
    );
}

// Given: a conversation scrolled to a row below frames limited by the view
// When: the panel under it changes height, which changes the view and so every frame
// Then: the row in view stays where it was on the screen
#[test]
fn a_change_of_the_view_keeps_the_row_in_view_in_place() {
    let panel = Panel::new(std::cell::Cell::new(60.0));
    let mut harness = above_a_panel(page_rows(12), Panel::clone(&panel));
    harness.run_steps(6);
    harness.hover_at(egui::pos2(240.0, 200.0));
    for _ in 0..3 {
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            source: egui::MouseWheelSource::Wheel,
            delta: egui::vec2(0.0, 300.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        });
        harness.run_steps(6);
    }
    // The first card whose top is in view is the one the view keeps in place.
    let first_in_view = |harness: &Harness<'_, State>| {
        (1..=12u8)
            .filter_map(|n| {
                let title = format!("Page {n}");
                let at = harness.query_by_label(&title)?.rect().min.y;
                (at >= 60.0).then_some((title, at))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("a row in view")
    };
    let (title, was) = first_in_view(&harness);
    panel.set(160.0);
    harness.run_steps(6);
    let now = harness.get_by_label(&title).rect().min.y;
    assert!((now - was).abs() < 1.0, "{title} moved from {was} to {now}");
}

// Given: a page card in a transcript that offers no live page (a Run tab, the Subagents tab)
// When: its frame is pressed
// Then: nothing is asked: a page is not opened in a pane from a card
#[test]
fn pressing_the_frame_where_no_live_page_is_offered_asks_for_nothing() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1")]));
    harness.run_steps(3);
    assert!(harness.query_by_label("Preview of Report").is_none());
    let at = over_frame_of(&harness, "Report");
    harness.state_mut().effects.clear();
    press_at(&mut harness, at);
    let asked: Vec<_> = std::mem::take(&mut harness.state_mut().effects)
        .into_iter()
        .filter(|effect| {
            !matches!(
                effect,
                Effect::SnapshotCandidate(_) | Effect::ImageCandidate(_)
            )
        })
        .collect();
    assert!(asked.is_empty(), "{} effects", asked.len());
}

// Given: a page card whose conversation's project is not known
// When: its frame is pressed
// Then: nothing is requested, and the frame is not offered as a control
#[test]
fn a_frame_without_a_project_is_not_pressable() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = harness(cache(vec![row], &[("other", "p-2")]));
    harness.run_steps(3);
    assert!(harness.query_by_label("Preview of Report").is_none());
    let at = harness.get_by_label("Report").rect();
    let over_frame = egui::pos2(at.center().x, at.max.y + MIN_PREVIEW_HEIGHT / 2.0);
    harness.hover_at(over_frame);
    harness.run_steps(1);
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos: over_frame,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_steps(2);
    assert!(opened(harness.state_mut()).is_empty());
}

// Given: a conversation scrolled to a little above its end, below frames limited by the view
// When: the view shrinks, so the content gets shorter than the old offset allowed
// Then: the row in view stays where it was on the screen (the offset is moved from where it was
//       laid out, not from the one egui had already held to the new end)
#[test]
fn a_view_that_shrinks_near_the_end_keeps_the_row_in_view_in_place() {
    let panel = Panel::new(std::cell::Cell::new(60.0));
    let mut harness = above_a_panel(page_rows(12), Panel::clone(&panel));
    harness.run_steps(6);
    harness.hover_at(egui::pos2(240.0, 200.0));
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, 250.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    harness.run_steps(8);
    let first_in_view = |harness: &Harness<'_, State>| {
        (1..=12u8)
            .filter_map(|n| {
                let title = format!("Page {n}");
                let at = harness.query_by_label(&title)?.rect().min.y;
                (at >= 60.0).then_some((title, at))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("a row in view")
    };
    let (title, was) = first_in_view(&harness);
    panel.set(160.0);
    harness.run_steps(8);
    let now = harness.get_by_label(&title).rect().min.y;
    assert!((now - was).abs() < 1.0, "{title} moved from {was} to {now}");
}

// Given: a card a branch inherits (committed to its parent conversation, shown in the branch)
// When: its frame is pressed
// Then: the frame is not offered as a control and nothing is requested, as the shell would drop
//       the request; the card itself is still drawn
#[test]
fn an_inherited_cards_frame_is_not_pressable() {
    let row = card(
        "r",
        1,
        "parent",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1"), ("parent", "p-1")]));
    harness.run_steps(3);
    harness.get_by_label("Report");
    assert!(harness.query_by_label("Preview of Report").is_none());
    let at = harness.get_by_label("Report").rect();
    let over_frame = egui::pos2(at.center().x, at.max.y + MIN_PREVIEW_HEIGHT / 2.0);
    harness.hover_at(over_frame);
    harness.run_steps(1);
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos: over_frame,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_steps(2);
    assert!(opened(harness.state_mut()).is_empty());
}

// Given: a conversation that follows its end (nothing scrolled), below frames limited by the view
// When: the view shrinks, and then a reply arrives
// Then: the newest frame ends at the view's end both times, so the reply is not left out of
//       sight
#[test]
fn a_view_following_the_end_keeps_following_when_it_shrinks() {
    let panel = Panel::new(std::cell::Cell::new(60.0));
    let mut harness = above_a_panel(page_rows(12), Panel::clone(&panel));
    harness.run_steps(8);
    // The view ends where the panel under it begins.
    let view_end = |panel: &Panel| 400.0 - panel.get();
    let ends_in_view = |harness: &Harness<'_, State>, title: &str, panel: &Panel| {
        let frame = frame_of(harness, title);
        (frame.max.y <= view_end(panel) + 1.0, frame.max.y)
    };
    assert!(ends_in_view(&harness, "Page 12", &panel).0);
    panel.set(160.0);
    harness.run_steps(8);
    let (in_view, at) = ends_in_view(&harness, "Page 12", &panel);
    assert!(in_view, "the newest frame ends at {at} after the shrink");
    harness
        .state_mut()
        .cache
        .history
        .get_mut("thr")
        .unwrap()
        .push(card(
            "r",
            13,
            "thr",
            serde_json::json!([artifact(13, "Page 13", "text/html", None)]),
        ));
    harness.run_steps(8);
    let (in_view, at) = ends_in_view(&harness, "Page 13", &panel);
    assert!(
        in_view,
        "the reply ends at {at}, view ends at {}",
        view_end(&panel)
    );
}

// ---- the live page of the conversation ---------------------------------------------------

/// How far the feature says the live page has come, owned by the test.
#[derive(Clone)]
pub(super) enum LiveStage {
    Loading,
    Live,
    Lost(String),
    Unavailable(String),
}

/// What the feature hands the cards about the live page.
pub(super) struct Live {
    pub(super) card: CardKey,
    pub(super) stage: LiveStage,
    pub(super) frame: Option<egui::TextureHandle>,
    pub(super) still: Option<egui::TextureHandle>,
}

/// What another part of the window draws in a frame.
pub(super) type Draw = Box<dyn FnMut(&egui::Context)>;

pub(super) struct LiveState {
    pub(super) state: State,
    /// The conversation offers the live page (the thread transcript of the Conversation tab).
    pub(super) host: bool,
    /// A renderer can run a page in this window.
    pub(super) can_run: bool,
    /// The live page is shown enlarged, as the page named by `epoch`.
    pub(super) enlarged: bool,
    pub(super) epoch: u64,
    pub(super) live: Option<Live>,
    /// Drawn in the window before the conversation, and after it: whatever else a window shows.
    pub(super) before: Option<Draw>,
    pub(super) after: Option<Draw>,
}

pub(super) fn key(index: u64, item: usize) -> CardKey {
    CardKey {
        run: "r".to_owned(),
        index,
        item,
    }
}

pub(super) fn texture(harness: &Harness<'_, LiveState>, name: &str) -> egui::TextureHandle {
    harness.ctx.load_texture(
        name,
        egui::ColorImage::filled([4, 2], Color32::RED),
        egui::TextureOptions::LINEAR,
    )
}

pub(super) fn live_harness(
    rows: Vec<CommittedMessage>,
    size: egui::Vec2,
) -> Harness<'static, LiveState> {
    let state = LiveState {
        state: State {
            cache: cache(rows, &[("thr", "p-1")]),
            requested: BTreeSet::new(),
            effects: Vec::new(),
        },
        host: true,
        can_run: true,
        enlarged: false,
        epoch: 1,
        live: None,
        before: None,
        after: None,
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(size)
        .build_ui_state(
            |ui, live: &mut LiveState| {
                if let Some(draw) = live.before.as_mut() {
                    draw(ui.ctx());
                }
                let thread = ThreadId::new("thr").unwrap();
                let shown = live.live.as_ref().map(|l| InlineView {
                    card: &l.card,
                    stage: match &l.stage {
                        LiveStage::Loading => Stage::Loading,
                        LiveStage::Live => Stage::Live,
                        LiveStage::Lost(why) => Stage::Lost(why),
                        LiveStage::Unavailable(why) => Stage::Unavailable(why),
                    },
                    frame: l.frame.as_ref(),
                    still: l.still.as_ref(),
                    enlarged: live.enlarged,
                    epoch: live.epoch,
                });
                let inline = live.host.then_some(InlineHost {
                    live: shown,
                    can_run: live.can_run,
                });
                super::super::render_transcript(
                    ui,
                    &mut live.state.requested,
                    TranscriptView {
                        cache: &live.state.cache,
                        scope: Scope::Thread(&thread),
                        base: None,
                        chips: None,
                        branch: None,
                        find: None,
                        inline,
                    },
                    |_| {},
                    |_, _| {},
                    &mut live.state.effects,
                    false,
                );
                if let Some(draw) = live.after.as_mut() {
                    draw(ui.ctx());
                }
            },
            state,
        )
}

pub(super) fn signals(harness: &mut Harness<'_, LiveState>) -> Vec<InlineSignal> {
    crate::core_client::inline_live::take_signals(&mut harness.state_mut().state.effects)
}

pub(super) fn declared_of(signals: &[InlineSignal]) -> Vec<&Declared> {
    signals
        .iter()
        .filter_map(|signal| match signal {
            InlineSignal::Declared(declared) => Some(&**declared),
            _ => None,
        })
        .collect()
}

fn two_cards_of_one_page() -> Vec<CommittedMessage> {
    vec![card(
        "r",
        1,
        "thr",
        serde_json::json!([
            artifact(1, "Report", "text/html", None),
            artifact(1, "Again", "text/html", None),
        ]),
    )]
}

pub(super) fn click_at(harness: &mut Harness<'_, LiveState>, pos: egui::Pos2) {
    harness.hover_at(pos);
    harness.run_steps(1);
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_steps(2);
}

fn wheel(harness: &mut Harness<'_, LiveState>, pos: egui::Pos2, dy: f32) {
    harness.hover_at(pos);
    harness.run_steps(1);
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, dy),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    harness.run_steps(4);
}

// Given: a conversation that offers the live page, and a page card with a still frame
// When: the frame is pressed
// Then: the card asks to become the live page, named by where it is drawn and with the size of
//       its frame, and asks for nothing else (no pane Open)
#[test]
fn pressing_a_still_frame_asks_to_make_it_the_live_page() {
    let row = card(
        "r",
        7,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness.run_steps(3);
    let frame = harness.get_by_label("Preview of Report").rect();
    harness.get_by_label("Preview of Report").click();
    harness.run_steps(2);
    let said = signals(&mut harness);
    let activations: Vec<_> = said
        .iter()
        .filter_map(|signal| match signal {
            InlineSignal::Activate {
                card,
                artifact,
                viewport,
            } => Some((card, artifact, viewport)),
            _ => None,
        })
        .collect();
    assert_eq!(activations.len(), 1, "{said:?}");
    let (card, artifact, viewport) = activations[0];
    assert_eq!(*card, key(7, 0));
    assert_eq!(*artifact, reference(1));
    assert_eq!(viewport.width, frame.width().round() as u32);
    assert_eq!(viewport.height, frame.height().round() as u32);
    assert!(opened(&mut harness.state_mut().state).is_empty());
}

// Given: a page no renderer can run here (its card says "Preview not available")
// When: its frame is pressed
// Then: nothing is asked: no live page, and no pane
#[test]
fn a_page_without_a_renderer_takes_no_press() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness
        .state()
        .state
        .cache
        .card_snapshots
        .unavailable(&reference(1));
    harness.run_steps(3);
    harness.get_by_label("Preview of Report").click();
    harness.run_steps(2);
    assert!(signals(&mut harness).is_empty());
    assert!(opened(&mut harness.state_mut().state).is_empty());
    assert!(in_default_app(&mut harness.state_mut().state).is_empty());
}

// Given: a window whose renderer is not configured, so no picture was ever taken (Q-F)
// When: the card is first drawn, then its button is pressed
// Then: the button is there from the first frame; it hands the page to the default app once;
//       the still picture itself still takes no press, and no pane is asked for
#[test]
fn a_page_without_a_renderer_offers_the_default_app_from_the_first_frame() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness.state_mut().can_run = false;
    harness.run_steps(2);
    let button = harness.get_by_label("Open Report in default app").rect();
    harness.get_by_label("Open Report in default app").click();
    harness.run_steps(2);
    let state = &mut harness.state_mut().state;
    assert_eq!(in_default_app(state).len(), 1);
    assert!(opened(state).is_empty());
    // The still picture, above the button, takes no press.
    let over_frame = egui::pos2(button.center().x, button.min.y - 30.0);
    harness.hover_at(over_frame);
    harness.run_steps(1);
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos: over_frame,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    harness.run_steps(2);
    assert!(signals(&mut harness).is_empty());
    assert!(in_default_app(&mut harness.state_mut().state).is_empty());
}

// Given: a card that is not offered the default app: a Run tab or Subagents card (no live host),
//        a card the conversation only inherits
// When: it is drawn where no renderer can run
// Then: it has no such button
#[test]
fn the_default_app_button_is_not_offered_to_a_card_without_a_host_or_an_inherited_one() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row.clone()], egui::vec2(480.0, 360.0));
    harness.state_mut().host = false;
    harness.run_steps(2);
    assert!(
        harness
            .query_by_label("Open Report in default app")
            .is_none()
    );

    let inherited = card(
        "r",
        1,
        "parent",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![inherited.clone()], egui::vec2(480.0, 360.0));
    harness.state_mut().state.cache = cache(vec![inherited], &[("thr", "p-1"), ("parent", "p-1")]);
    harness.state_mut().can_run = false;
    harness.run_steps(2);
    assert!(
        harness
            .query_by_label("Open Report in default app")
            .is_none()
    );
}

// Given: a presentation that shows the same page twice, the second card being the live page
// When: the pointer moves over the first card, the wheel turns over it, and keys are pressed
// Then: everything the cards say is said by the second card alone, and the first asks for nothing
// When: the first card's frame is then pressed
// Then: it asks to become the live page (and the page moves to it as soon as the feature says so),
//       after which the second says nothing and the first speaks
#[test]
fn only_the_card_that_is_the_page_speaks_for_it_and_a_press_moves_it() {
    let mut harness = live_harness(two_cards_of_one_page(), egui::vec2(480.0, 700.0));
    harness.state_mut().live = Some(Live {
        card: key(1, 1),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    harness.run_steps(4);
    let first = harness.get_by_label("Preview of Report").rect();
    harness.get_by_label("Live preview of Again");
    harness.state_mut().state.effects.clear();

    harness.hover_at(first.center());
    harness.run_steps(2);
    harness.event(egui::Event::PointerMoved(
        first.center() + egui::vec2(5.0, 5.0),
    ));
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, 3.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    harness.event(egui::Event::Key {
        key: egui::Key::A,
        physical_key: Some(egui::Key::A),
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(3);
    let said = signals(&mut harness);
    assert!(!said.is_empty());
    for signal in &said {
        match signal {
            InlineSignal::Declared(declared) => assert_eq!(declared.card, key(1, 1)),
            other => panic!("the first card said {other:?}"),
        }
    }

    click_at(&mut harness, first.center());
    let said = signals(&mut harness);
    assert!(
        said.iter().any(|signal| matches!(
            signal,
            InlineSignal::Activate { card, .. } if *card == key(1, 0)
        )),
        "{said:?}"
    );
    harness.state_mut().live.as_mut().unwrap().card = key(1, 0);
    harness.run_steps(3);
    let said = signals(&mut harness);
    assert!(declared_of(&said).iter().all(|d| d.card == key(1, 0)));
    assert!(!declared_of(&said).is_empty());
    harness.get_by_label("Live preview of Report");
    harness.get_by_label("Preview of Again");
}

// Given: the live page, running, whose first card is partly out of view
// Then: the page's own card says whether it is in view, whatever the other card is
#[test]
fn the_page_is_in_view_by_its_own_frame_not_by_another_cards() {
    let mut harness = live_harness(two_cards_of_one_page(), egui::vec2(480.0, 260.0));
    harness.state_mut().live = Some(Live {
        card: key(1, 1),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    harness.run_steps(6);
    let said = signals(&mut harness);
    let declared = declared_of(&said);
    assert!(declared.iter().all(|d| d.card == key(1, 1)));
    let last = declared.last().expect("the live card speaks every pass");
    assert!(last.visible, "the second card is at the end, in view");
    assert!(!last.focused);
}

// Given: a live page that is running, its frame pressed
// Then: the page has the keyboard (the window sees it, the input method follows the frame), and
//       what it says carries the events and where the pointer is
#[test]
fn a_press_on_the_running_page_gives_it_the_keyboard() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    let frame = texture(&harness, "frame");
    harness.state_mut().live = Some(Live {
        card: key(1, 0),
        stage: LiveStage::Live,
        frame: Some(frame.clone()),
        still: None,
    });
    harness.run_steps(4);
    let rect = harness.get_by_label("Live preview of Report").rect();
    assert!(!crate::core_client::inline_live::page_has_focus(
        &harness.ctx
    ));
    click_at(&mut harness, rect.center());
    assert!(crate::core_client::inline_live::page_has_focus(
        &harness.ctx
    ));
    assert!(crate::core_client::inline_live::inline_page_has_focus(
        &harness.ctx
    ));
    let ime = harness
        .output()
        .platform_output
        .ime
        .expect("an input method rect");
    assert_eq!(ime.rect, rect);
    harness.state_mut().state.effects.clear();
    harness.run_steps(2);
    let said = signals(&mut harness);
    let last = declared_of(&said).last().copied().unwrap().clone();
    assert!(last.focused && last.visible);
    assert!(last.surface.unwrap().hovered);
    assert_eq!(last.viewport.width, rect.width().round() as u32);
    assert!(painted_textures(&harness).contains(&frame.id()));
}

fn painted_textures(harness: &Harness<'_, LiveState>) -> Vec<egui::TextureId> {
    fn collect(shape: &egui::Shape, out: &mut Vec<egui::TextureId>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
            egui::Shape::Mesh(mesh) => out.push(mesh.texture_id),
            egui::Shape::Rect(rect) => {
                if let Some(brush) = &rect.brush {
                    out.push(brush.fill_texture_id);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &harness.output().shapes {
        collect(&clipped.shape, &mut out);
    }
    out
}

// Given: a page that is still opening (and one that was lost), its frame pressed and the wheel
//        turned over it
// Then: it takes no keyboard and the wheel scrolls the conversation; what it says is "not in
//       reach": no focus, no events, no surface
#[test]
fn a_page_that_is_not_running_takes_neither_the_keyboard_nor_the_wheel() {
    for stage in [LiveStage::Loading, LiveStage::Lost("gone".to_owned())] {
        let mut harness = live_harness(page_rows(12), egui::vec2(480.0, 360.0));
        harness.state_mut().live = Some(Live {
            card: key(12, 0),
            stage,
            frame: None,
            still: None,
        });
        harness.run_steps(6);
        let frame = harness.get_by_label("Page 12").rect();
        let over = egui::pos2(frame.center().x, frame.max.y + MIN_PREVIEW_HEIGHT / 2.0);
        click_at(&mut harness, over);
        assert!(!crate::core_client::inline_live::page_has_focus(
            &harness.ctx
        ));
        let before = harness.get_by_label("Page 12").rect().min.y;
        wheel(&mut harness, over, 80.0);
        assert!(
            (harness.get_by_label("Page 12").rect().min.y - before).abs() > 1.0,
            "the conversation did not move"
        );
        let said = signals(&mut harness);
        let last = declared_of(&said).last().copied().unwrap().clone();
        assert!(!last.focused && last.surface.is_none() && last.events.is_empty());
    }
}

// Given: the running page with the keyboard, at the end of a long conversation
// When: the wheel turns outside the page, and then over it
// Then: outside, the conversation scrolls and nothing reaches the page; over it, the page gets
//       the wheel and the conversation stays
#[test]
fn the_wheel_goes_to_the_page_only_while_it_has_the_keyboard_and_the_pointer_is_over_it() {
    let mut harness = live_harness(page_rows(12), egui::vec2(480.0, 360.0));
    harness.state_mut().live = Some(Live {
        card: key(12, 0),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    harness.run_steps(6);
    let page = harness.get_by_label("Live preview of Page 12").rect();
    click_at(&mut harness, page.center());
    assert!(crate::core_client::inline_live::inline_page_has_focus(
        &harness.ctx
    ));

    harness.state_mut().state.effects.clear();
    let at = || egui::pos2(page.center().x, page.center().y);
    let title = |harness: &Harness<'_, LiveState>| harness.get_by_label("Page 12").rect().min.y;
    // Over the page: it takes the wheel.
    let before = title(&harness);
    wheel(&mut harness, at(), 40.0);
    assert!(
        (title(&harness) - before).abs() < 1.0,
        "the conversation moved"
    );
    let said = signals(&mut harness);
    assert!(
        declared_of(&said).iter().any(|d| d
            .events
            .iter()
            .any(|e| matches!(e, egui::Event::MouseWheel { .. }))
            && d.surface.is_some_and(|s| s.hovered)),
        "the page was not given the wheel"
    );

    // Outside it (over the card's title row above): the conversation scrolls, the page does not
    // see it as its own.
    let outside = egui::pos2(page.center().x, page.min.y - 30.0);
    wheel(&mut harness, outside, 60.0);
    assert!(
        (title(&harness) - before).abs() > 1.0,
        "the conversation stayed"
    );
    let said = signals(&mut harness);
    assert!(
        declared_of(&said)
            .iter()
            .all(|d| d.surface.is_none_or(|s| !s.hovered)),
        "the page was told the pointer was over it"
    );
}

// Given: a conversation following its end, and the page with the keyboard
// When: a message arrives
// Then: the conversation does not move (the page stays where the person looks at it); without the
//       keyboard on the page it follows the end as before
#[test]
fn the_conversation_stops_following_its_end_while_the_page_has_the_keyboard() {
    let follow = |focused: bool| {
        let mut harness = live_harness(page_rows(12), egui::vec2(480.0, 360.0));
        harness.state_mut().live = Some(Live {
            card: key(12, 0),
            stage: LiveStage::Live,
            frame: None,
            still: None,
        });
        harness.run_steps(6);
        if focused {
            let page = harness.get_by_label("Live preview of Page 12").rect();
            click_at(&mut harness, page.center());
            harness.hover_at(egui::pos2(1.0, 1.0));
            harness.run_steps(2);
        }
        let before = harness.get_by_label("Page 12").rect().min.y;
        harness
            .state_mut()
            .state
            .cache
            .history
            .get_mut("thr")
            .unwrap()
            .push(card(
                "r",
                13,
                "thr",
                serde_json::json!([artifact(13, "Page 13", "text/html", None)]),
            ));
        harness.run_steps(6);
        harness.get_by_label("Page 12").rect().min.y - before
    };
    assert!(follow(false).abs() > 1.0, "it follows its end by default");
    assert!(
        follow(true).abs() < 1.0,
        "it stays while the page has the keyboard"
    );
}

// Given: a live page in each state
// Then: it offers "Stop live page", and the buttons of the lost and the unavailable ones say what
//       they do; pressing each says so
#[test]
fn the_live_card_has_its_controls() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness.state_mut().live = Some(Live {
        card: key(1, 0),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    harness.run_steps(4);
    harness.get_by_label("Stop live page").click();
    harness.run_steps(2);
    assert!(
        signals(&mut harness)
            .iter()
            .any(|s| matches!(s, InlineSignal::Stop))
    );

    harness.state_mut().live.as_mut().unwrap().stage = LiveStage::Lost("gone".to_owned());
    harness.run_steps(3);
    harness.get_by_label("Open again").click();
    harness.run_steps(2);
    assert!(
        signals(&mut harness)
            .iter()
            .any(|s| matches!(s, InlineSignal::Reopen))
    );

    harness.state_mut().live.as_mut().unwrap().stage = LiveStage::Unavailable("no".to_owned());
    harness.run_steps(3);
    harness.state_mut().state.effects.clear();
    harness.get_by_label("Open in default app").click();
    harness.run_steps(2);
    let state = &mut harness.state_mut().state;
    let asked = std::mem::take(&mut state.effects);
    let pages: Vec<_> = asked
        .iter()
        .filter(|effect| matches!(effect, Effect::OpenInDefaultApp(_)))
        .collect();
    assert_eq!(pages.len(), 1, "{} effects", asked.len());
    assert!(!asked.iter().any(|e| matches!(e, Effect::OpenArtifact(_))));
}

// Given: the transcript of a run (no live page offered)
// Then: a page card there stays a still picture that takes no press, and its row's menu opens
//       the page in the default app
#[test]
fn where_no_live_page_is_offered_a_press_asks_for_nothing_and_the_menu_opens_the_default_app() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness.state_mut().host = false;
    harness.run_steps(3);
    assert!(harness.query_by_label("Preview of Report").is_none());
    let at = over_frame_of(&harness, "Report");
    press_at(&mut harness, at);
    assert!(signals(&mut harness).is_empty());
    assert!(opened(&mut harness.state_mut().state).is_empty());
    harness.get_by_label("Report").click_secondary();
    harness.run_steps(3);
    harness.get_by_label("Open Report in default app").click();
    harness.run_steps(2);
    assert_eq!(in_default_app(&mut harness.state_mut().state).len(), 1);
}

// Given: the running page with the keyboard
// When: "Stop live page" is pressed
// Then: the button is in the card's header, outside the page's frame, and the press it makes is
//       not inside the surface the page was told about, so it never reaches the page as a click
#[test]
fn stop_live_page_is_pressed_outside_the_pages_input_area() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness.state_mut().live = Some(Live {
        card: key(1, 0),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    harness.run_steps(4);
    let page = harness.get_by_label("Live preview of Report").rect();
    click_at(&mut harness, page.center());
    assert!(crate::core_client::inline_live::inline_page_has_focus(
        &harness.ctx
    ));
    let stop = harness.get_by_label("Stop live page").rect();
    assert!(
        !stop.intersects(page),
        "Stop {stop:?} is over the page {page:?}"
    );
    harness.state_mut().state.effects.clear();

    click_at(&mut harness, stop.center());
    let said = signals(&mut harness);
    assert!(said.iter().any(|s| matches!(s, InlineSignal::Stop)));
    let presses: Vec<_> = declared_of(&said)
        .into_iter()
        .flat_map(|d| {
            let rect = d.surface.map(|s| s.rect);
            d.events.iter().filter_map(move |event| match event {
                egui::Event::PointerButton {
                    pos, pressed: true, ..
                } => Some((*pos, rect)),
                _ => None,
            })
        })
        .collect();
    assert!(!presses.is_empty(), "the press was not seen at all");
    for (pos, rect) in presses {
        assert!(
            rect.is_none_or(|rect| !rect.contains(pos)),
            "the press of Stop at {pos:?} is inside the page {rect:?}"
        );
    }
}

// Given: a page card as a still picture, and the same card as the live page
// Then: the frame is in the same place and the card is as tall, the Stop button in the header
//       taking no more room than the row already had
#[test]
fn the_stop_button_does_not_move_the_frame() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness.run_steps(4);
    let still = harness.get_by_label("Preview of Report").rect();
    harness.state_mut().live = Some(Live {
        card: key(1, 0),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    harness.run_steps(4);
    assert_eq!(harness.get_by_label("Live preview of Report").rect(), still);
}

// Given: the live card, its page with the keyboard, in a conversation that is measured anew
//        (a pass is to be thrown away and drawn again, as when the composer's draft wraps
//        differently)
// When: a key is typed, and a press lands on the page, in such a frame
// Then: the page keeps the keyboard, and each reaches it once: the first pass carries the input
//       and is the one that is thrown away, which does not make the page out of view
#[test]
fn a_pass_that_is_drawn_again_neither_takes_the_keyboard_nor_the_input_from_the_live_card() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = live_harness(vec![row], egui::vec2(480.0, 360.0));
    harness.state_mut().live = Some(Live {
        card: key(1, 0),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    let again = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = again.clone();
    harness.state_mut().before = Some(Box::new(move |ctx| {
        if flag.get() && ctx.current_pass_index() == 0 {
            ctx.request_discard("the composer was measured anew");
        }
    }));
    harness.run_steps(4);
    let page = harness.get_by_label("Live preview of Report").rect();
    click_at(&mut harness, page.center());
    assert!(crate::core_client::inline_live::inline_page_has_focus(
        &harness.ctx
    ));
    signals(&mut harness);

    again.set(true);
    harness.event(egui::Event::Text("x".to_owned()));
    harness.step();
    let typed = signals(&mut harness);
    assert!(crate::core_client::inline_live::inline_page_has_focus(
        &harness.ctx
    ));
    harness.event(egui::Event::PointerButton {
        pos: page.center(),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    harness.step();
    let pressed = signals(&mut harness);
    again.set(false);

    let count = |said: &[InlineSignal], pick: fn(&egui::Event) -> bool| {
        declared_of(said)
            .iter()
            .flat_map(|d| d.events.iter())
            .filter(|event| pick(event))
            .count()
    };
    assert_eq!(declared_of(&typed).len(), 2, "two passes: {typed:?}");
    assert_eq!(
        count(&typed, |e| matches!(e, egui::Event::Text(t) if t == "x")),
        1,
        "{typed:?}"
    );
    assert_eq!(
        count(&pressed, |e| matches!(
            e,
            egui::Event::PointerButton { pressed: true, .. }
        )),
        1,
        "{pressed:?}"
    );
    assert!(crate::core_client::inline_live::inline_page_has_focus(
        &harness.ctx
    ));
}

fn image_candidates(state: &mut State) -> Vec<ArtifactRef> {
    std::mem::take(&mut state.effects)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::ImageCandidate(artifact) => Some(artifact),
            _ => None,
        })
        .collect()
}

fn image_card_harness(size: egui::Vec2) -> Harness<'static, State> {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Shot", "image/png", Some("A screenshot"))]),
    );
    rows_harness(vec![row], size, false)
}

/// A conversation of `rows` in a view of `size`, drawn as the Web draws it when `web`.
fn rows_harness(
    rows: Vec<CommittedMessage>,
    size: egui::Vec2,
    web: bool,
) -> Harness<'static, State> {
    let mut shell = crate::core_client::web_shell::WebShell::default();
    let state = State {
        cache: cache(rows, &[("thr", "p-1")]),
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(size)
        .build_ui_state(
            move |ui, state: &mut State| {
                if web {
                    let ctx = ui.ctx().clone();
                    shell.begin_frame(&ctx, crate::core_client::web_shell::Layout::Dock);
                }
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

// Given: a card of an image, a page and an image type no picture is made of
// When: the card is drawn in view
// Then: the image holds a place and asks for its picture; the page asks for its snapshot and
//       not a picture; the other type has neither
#[test]
fn only_an_image_in_view_asks_for_its_picture_and_a_page_keeps_asking_for_its_snapshot() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([
            artifact(1, "Shot", "image/png", None),
            artifact(2, "Report", "text/html", None),
            artifact(3, "Drawing", "image/svg+xml", None),
        ]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1")]));
    harness.run_steps(3);
    let effects = std::mem::take(&mut harness.state_mut().effects);
    let images: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::ImageCandidate(artifact) => Some(artifact.clone()),
            _ => None,
        })
        .collect();
    let pages: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::SnapshotCandidate(artifact) => Some(artifact.clone()),
            _ => None,
        })
        .collect();
    assert!(!images.is_empty() && images.iter().all(|a| *a == reference(1)));
    assert!(!pages.is_empty() && pages.iter().all(|a| *a == reference(2)));
    let place = harness.get_by_label("Preview of Shot").rect();
    assert_eq!(place.height(), PREVIEW_PLACEHOLDER_HEIGHT);
    assert!(harness.query_by_label("Preview of Drawing").is_none());
    assert!(harness.query_by_label("Open Shot").is_some());
}

// Given: the picture of an image is on the board
// Then: it is shown whole in proportion, never larger than it is, at most 640 by 480
#[test]
fn a_picture_is_shown_in_proportion_within_640_by_480() {
    let mut harness = image_card_harness(egui::vec2(900.0, 700.0));
    let board = harness.state().cache.card_snapshots.handle();
    for (size, shown) in [
        ([32, 18], (32.0, 18.0)),
        ([1280, 960], (640.0, 480.0)),
        ([1280, 100], (640.0, 50.0)),
        ([100, 960], (50.0, 480.0)),
    ] {
        board.clear();
        assert!(board.ready(
            &reference(1),
            egui::ColorImage::filled(size, egui::Color32::RED),
            &[]
        ));
        harness.run_steps(3);
        let rect = harness.get_by_label("Preview of Shot").rect();
        assert_eq!((rect.width(), rect.height()), shown, "{size:?}");
    }
}

// Given: a conversation narrower than 640
// Then: the picture is as wide as the conversation allows and keeps its proportions
#[test]
fn a_picture_is_held_to_the_width_of_the_conversation() {
    let mut harness = image_card_harness(egui::vec2(300.0, 500.0));
    let board = harness.state().cache.card_snapshots.handle();
    assert!(board.ready(
        &reference(1),
        egui::ColorImage::filled([1280, 960], egui::Color32::RED),
        &[]
    ));
    harness.run_steps(3);
    let rect = harness.get_by_label("Preview of Shot").rect();
    assert!(rect.width() < 300.0, "{rect:?}");
    assert!(
        (rect.width() / rect.height() - 4.0 / 3.0).abs() < 0.01,
        "{rect:?}"
    );
}

// Given: a picture shown on a card
// When: the picture is pressed
// Then: the artifact is opened as Open does it, and nothing else is asked
#[test]
fn pressing_the_picture_opens_the_artifact() {
    let mut harness = image_card_harness(egui::vec2(900.0, 700.0));
    let board = harness.state().cache.card_snapshots.handle();
    assert!(board.ready(
        &reference(1),
        egui::ColorImage::filled([64, 48], egui::Color32::RED),
        &[]
    ));
    harness.run_steps(3);
    image_candidates(harness.state_mut());
    harness.get_by_label("Preview of Shot").click();
    harness.run_steps(2);
    let requests = opened(harness.state_mut());
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].reference, reference(1));
    assert_eq!(requests[0].media_type, "image/png");
}

// Given: an image that could not be made into a picture (too large, unreadable)
// Then: the card is as it was before: Open only, no place held, nothing asked again
#[test]
fn a_failed_image_leaves_open_only() {
    let mut harness = image_card_harness(egui::vec2(900.0, 700.0));
    let board = harness.state().cache.card_snapshots.handle();
    harness.run_steps(3);
    assert!(harness.query_by_label("Preview of Shot").is_some());
    board.failed(&reference(1));
    harness.run_steps(3);
    image_candidates(harness.state_mut());
    harness.run_steps(3);
    assert!(harness.query_by_label("Preview of Shot").is_none());
    assert!(image_candidates(harness.state_mut()).is_empty());
    assert!(harness.query_by_label("Open Shot").is_some());
}

// Given: a card of a conversation whose project is not known
// Then: nothing is asked for and no place is held
#[test]
fn an_image_without_the_conversations_project_asks_for_nothing() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Shot", "image/png", None)]),
    );
    let mut harness = harness(cache(vec![row], &[]));
    harness.run_steps(3);
    assert!(image_candidates(harness.state_mut()).is_empty());
    assert!(harness.query_by_label("Preview of Shot").is_none());
}

// Given: the Web, which carries no data to read a picture from
// When: an image card is drawn, even with a picture on the board
// Then: it is the card of before: Open only, no place held, nothing asked for
#[test]
fn on_the_web_an_image_card_keeps_open_only() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Shot", "image/png", None)]),
    );
    let mut harness = rows_harness(vec![row], egui::vec2(900.0, 700.0), true);
    harness.run_steps(3);
    assert!(image_candidates(harness.state_mut()).is_empty());
    assert!(harness.query_by_label("Preview of Shot").is_none());
    assert!(harness.query_by_label("Open Shot").is_some());
    let board = harness.state().cache.card_snapshots.handle();
    assert!(board.ready(
        &reference(1),
        egui::ColorImage::filled([64, 48], egui::Color32::RED),
        &[]
    ));
    harness.run_steps(3);
    assert!(harness.query_by_label("Preview of Shot").is_none());
    assert!(image_candidates(harness.state_mut()).is_empty());
}

// Given: an image card whose top is above the view and rows below it that start in view
// When: its picture arrives, and later is pushed off the board
// Then: the first row in view stays where it was (the card above it grows and shrinks)
#[test]
fn the_view_keeps_its_rows_in_place_when_a_picture_arrives_or_goes() {
    let mut rows = vec![card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Shot", "image/png", None)]),
    )];
    rows.extend((2..=12u8).map(|n| {
        card(
            "r",
            u64::from(n),
            "thr",
            serde_json::json!([artifact(n, &format!("Page {n}"), "text/html", None)]),
        )
    }));
    let mut harness = rows_harness(rows, egui::vec2(480.0, 360.0), false);
    harness.run_steps(6);
    harness.hover_at(egui::pos2(240.0, 200.0));
    // To the top of the conversation, then a little way down: the image card spans the top.
    for delta in [300.0; 12].into_iter().chain([-60.0]) {
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            source: egui::MouseWheelSource::Wheel,
            delta: egui::vec2(0.0, delta),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        });
        harness.run_steps(4);
    }
    harness.run_steps(6);
    let first_page = |harness: &Harness<'_, State>| {
        (2..=12u8)
            .filter_map(|n| {
                let title = format!("Page {n}");
                let at = harness.query_by_label(&title)?.rect().min.y;
                (at >= 60.0).then_some((title, at))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("a row in view")
    };
    let (title, was) = first_page(&harness);
    let shot_top = harness.get_by_label("Shot").rect().min.y;
    assert!(shot_top < was, "the image card is above {title}");
    let board = harness.state().cache.card_snapshots.handle();
    assert!(board.ready(
        &reference(1),
        egui::ColorImage::filled([640, 480], egui::Color32::RED),
        &[]
    ));
    harness.run_steps(6);
    let grown = harness.get_by_label(&title).rect().min.y;
    assert!(
        (grown - was).abs() < 1.0,
        "{title} moved from {was} to {grown}"
    );
    board.clear();
    harness.run_steps(6);
    let gone = harness.get_by_label(&title).rect().min.y;
    assert!(
        (gone - was).abs() < 1.0,
        "{title} moved from {was} to {gone}"
    );
}

// ---- the split button of a card whose conversation is shown in the View pane ------------

/// A conversation `thread` (the card's) drawn with the View pane offered (`inline` set), or
/// as a Run tab draws it when `view` is false.
fn view_harness(
    rows: Vec<CommittedMessage>,
    threads: &[(&str, &str)],
    view: bool,
) -> Harness<'static, State> {
    let state = State {
        cache: cache(rows, threads),
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui_state(
            move |ui, state: &mut State| {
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
                        inline: view.then_some(InlineHost {
                            live: None,
                            can_run: true,
                        }),
                    },
                    |_| {},
                    |_, _| {},
                    &mut state.effects,
                );
            },
            state,
        )
}

/// The effects a press made, apart from the cards' own requests for pictures.
fn asked(state: &mut State) -> Vec<Effect> {
    std::mem::take(&mut state.effects)
        .into_iter()
        .filter(|effect| {
            !matches!(
                effect,
                Effect::SnapshotCandidate(_) | Effect::ImageCandidate(_)
            )
        })
        .collect()
}

fn image_and_page() -> Vec<CommittedMessage> {
    vec![card(
        "r",
        1,
        "thr",
        serde_json::json!([
            artifact(1, "Shot", "image/png", None),
            artifact(2, "Report", "text/html", None),
        ]),
    )]
}

// Given: a card of the conversation shown in the window, an image and a page on it
// Then: each row has the split button, named after its artifact, with its caret
#[test]
fn an_image_and_a_page_of_the_shown_conversation_have_the_split_button() {
    let mut harness = view_harness(image_and_page(), &[("thr", "p-1")], true);
    harness.run_steps(3);
    for title in ["Shot", "Report"] {
        harness.get_by_label(&format!("Open {title} in View"));
        harness.get_by_label(&format!("More ways to open {title}"));
    }
    assert!(harness.query_by_label("Open Shot").is_none());
}

// Given: the split button of an image
// When: its main part is pressed; then the caret is opened
// Then: the main part opens the image in View and nothing else; the menu holds View, Artifacts
//       and the default app in that order, and each of the last two makes its own request alone
#[test]
fn the_split_button_of_an_image_opens_in_view_in_artifacts_or_in_the_default_app() {
    let mut harness = view_harness(image_and_page(), &[("thr", "p-1")], true);
    harness.run_steps(3);
    asked(harness.state_mut());
    harness.get_by_label("Open Shot in View").click();
    harness.run_steps(2);
    let effects = asked(harness.state_mut());
    assert!(
        matches!(effects.as_slice(), [Effect::OpenInView(open)] if open.reference == reference(1)),
        "{} effects",
        effects.len()
    );

    harness.get_by_label("More ways to open Shot").click();
    harness.run_steps(3);
    let view = harness.get_by_label("Open in View").rect().min.y;
    let artifacts = harness.get_by_label("Open in Artifacts").rect().min.y;
    let default_app = harness
        .get_by_label("Open Shot in default app")
        .rect()
        .min
        .y;
    assert!(view < artifacts && artifacts < default_app);
    harness.get_by_label("Open in Artifacts").click();
    harness.run_steps(2);
    let effects = asked(harness.state_mut());
    assert!(
        matches!(effects.as_slice(), [Effect::OpenArtifact(open)] if open.reference == reference(1)),
        "{} effects",
        effects.len()
    );

    harness.get_by_label("More ways to open Shot").click();
    harness.run_steps(3);
    harness.get_by_label("Open Shot in default app").click();
    harness.run_steps(2);
    let effects = asked(harness.state_mut());
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::OpenInDefaultApp(open)]
                if open.reference == reference(1) && open.media_type == "image/png"
        ),
        "{} effects",
        effects.len()
    );
}

// Given: the row of an image of the shown conversation
// When: it is right-clicked and its default app entry is chosen
// Then: the same request as the split button's is made, alone
#[test]
fn the_menu_of_an_image_row_has_the_default_app() {
    let mut harness = view_harness(image_and_page(), &[("thr", "p-1")], true);
    harness.run_steps(3);
    asked(harness.state_mut());
    harness.get_by_label("Shot").click_secondary();
    harness.run_steps(3);
    harness.get_by_label("Open in View");
    harness.get_by_label("Open in Artifacts");
    harness.get_by_label("Open Shot in default app").click();
    harness.run_steps(2);
    let effects = asked(harness.state_mut());
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::OpenInDefaultApp(open)]
                if open.reference == reference(1) && open.media_type == "image/png"
        ),
        "{} effects",
        effects.len()
    );
}

/// Right-clicks the row of the image and says whether its menu offers the default app.
fn image_menu_has_the_default_app(harness: &mut Harness<'static, State>) -> bool {
    harness.get_by_label("Shot").click_secondary();
    harness.run_steps(3);
    harness.query_by_label("Open Shot in default app").is_some()
}

// Given: the split button of a page
// When: the caret is opened
// Then: the menu holds View and the default app, and the default app makes its request alone
#[test]
fn the_menu_of_a_page_has_view_and_the_default_app() {
    let mut harness = view_harness(image_and_page(), &[("thr", "p-1")], true);
    harness.run_steps(3);
    asked(harness.state_mut());
    harness.get_by_label("More ways to open Report").click();
    harness.run_steps(3);
    harness.get_by_label("Open in View");
    assert!(harness.query_by_label("Open in Artifacts").is_none());
    harness.get_by_label("Open Report in default app").click();
    harness.run_steps(2);
    let effects = asked(harness.state_mut());
    assert!(
        matches!(effects.as_slice(), [Effect::OpenInDefaultApp(open)] if open.reference == reference(2)),
        "{} effects",
        effects.len()
    );

    harness.get_by_label("Open Report in View").click();
    harness.run_steps(2);
    let effects = asked(harness.state_mut());
    assert!(
        matches!(effects.as_slice(), [Effect::OpenInView(open)] if open.is_page()),
        "{} effects",
        effects.len()
    );
}

// Given: the row of an image and of a page
// When: the row is right-clicked
// Then: its menu has Open in View
#[test]
fn the_menu_of_a_row_has_open_in_view() {
    for title in ["Shot", "Report"] {
        let mut harness = view_harness(image_and_page(), &[("thr", "p-1")], true);
        harness.run_steps(3);
        asked(harness.state_mut());
        harness.get_by_label(title).click_secondary();
        harness.run_steps(3);
        harness.get_by_label("Open in View").click();
        harness.run_steps(2);
        let effects = asked(harness.state_mut());
        assert!(
            matches!(effects.as_slice(), [Effect::OpenInView(open)] if open.title == title),
            "{title}: {} effects",
            effects.len()
        );
    }
}

// Given: a card the conversation only inherits, a card of a conversation whose project is not
//        known, and a card drawn where no View is offered (a Run tab)
// Then: none has the split button; an image keeps its Open (off without the project)
#[test]
fn no_split_button_where_the_view_is_not_the_conversations() {
    let inherited = vec![card(
        "r",
        1,
        "parent",
        serde_json::json!([
            artifact(1, "Shot", "image/png", None),
            artifact(2, "Report", "text/html", None),
        ]),
    )];
    let mut harness = view_harness(inherited, &[("thr", "p-1"), ("parent", "p-1")], true);
    harness.run_steps(3);
    assert!(harness.query_by_label("Open Shot in View").is_none());
    assert!(harness.query_by_label("Open Report in View").is_none());
    harness.get_by_label("Open Shot");
    assert!(!image_menu_has_the_default_app(&mut harness), "inherited");

    let mut harness = view_harness(image_and_page(), &[("other", "p-2")], true);
    harness.run_steps(3);
    assert!(harness.query_by_label("Open Shot in View").is_none());
    harness.get_by_label("Open Shot");
    assert!(!image_menu_has_the_default_app(&mut harness), "no project");

    let mut harness = view_harness(image_and_page(), &[("thr", "p-1")], false);
    harness.run_steps(3);
    assert!(harness.query_by_label("Open Shot in View").is_none());
    assert!(harness.query_by_label("Open Report in View").is_none());
    harness.get_by_label("Open Shot");
    assert!(!image_menu_has_the_default_app(&mut harness), "a Run tab");
}

/// The shown conversation's cards as the Web draws them with the View offered: the Web's frame
/// and an `inline` host, as the dock builds them when it shows the conversation.
fn web_view_harness(
    rows: Vec<CommittedMessage>,
    threads: &[(&str, &str)],
) -> Harness<'static, State> {
    let mut shell = crate::core_client::web_shell::WebShell::default();
    let state = State {
        cache: cache(rows, threads),
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui_state(
            move |ui, state: &mut State| {
                let ctx = ui.ctx().clone();
                shell.begin_frame(&ctx, crate::core_client::web_shell::Layout::Dock);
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
                        inline: Some(InlineHost {
                            live: None,
                            can_run: true,
                        }),
                    },
                    |_| {},
                    |_, _| {},
                    &mut state.effects,
                );
            },
            state,
        )
}

// Given: the Web, with an `inline` host given (so the only thing that keeps View and the
//        default app off the image card is the Web check itself)
// Then: the image card of the shown conversation has no split button, and neither its caret
//       nor its row's menu offers the default app; it keeps its Open
#[test]
fn on_the_web_an_image_card_offers_no_default_app() {
    let mut harness = web_view_harness(image_and_page(), &[("thr", "p-1")]);
    harness.run_steps(3);
    assert!(harness.query_by_label("More ways to open Shot").is_none());
    assert!(harness.query_by_label("Open Shot in View").is_none());
    assert!(harness.query_by_label("Open Shot in default app").is_none());
    harness.get_by_label("Open Shot");
    assert!(
        !image_menu_has_the_default_app(&mut harness),
        "the row's menu"
    );
    assert!(harness.query_by_label("Open in Artifacts").is_none());
}

// Given: a picture shown on a card that has the split button
// When: the picture is pressed
// Then: the image opens in View, as the main part does
#[test]
fn pressing_the_picture_opens_the_image_in_view() {
    let mut harness = view_harness(image_and_page(), &[("thr", "p-1")], true);
    let board = harness.state().cache.card_snapshots.handle();
    assert!(board.ready(
        &reference(1),
        egui::ColorImage::filled([64, 48], egui::Color32::RED),
        &[]
    ));
    harness.run_steps(3);
    asked(harness.state_mut());
    harness.get_by_label("Preview of Shot").click();
    harness.run_steps(2);
    let effects = asked(harness.state_mut());
    assert!(
        matches!(effects.as_slice(), [Effect::OpenInView(open)] if open.reference == reference(1)),
        "{} effects",
        effects.len()
    );
}

/// A conversation `width` wide with the image card and the page card, drawn in View mode.
fn narrow_harness(width: f32) -> Harness<'static, State> {
    let state = State {
        cache: cache(image_and_page(), &[("thr", "p-1")]),
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width, 700.0))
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
                        inline: Some(InlineHost {
                            live: None,
                            can_run: true,
                        }),
                    },
                    |_| {},
                    |_, _| {},
                    &mut state.effects,
                );
            },
            state,
        )
}

// Given: a narrow conversation (320 wide)
// Then: the split button stays in one piece: the caret is on the main part's line
#[test]
fn the_split_button_is_not_cut_in_two_in_a_narrow_view() {
    let mut harness = narrow_harness(320.0);
    harness.run_steps(3);
    for title in ["Shot", "Report"] {
        let main = harness
            .get_by_label(&format!("Open {title} in View"))
            .rect();
        let caret = harness
            .get_by_label(&format!("More ways to open {title}"))
            .rect();
        assert!((main.center().y - caret.center().y).abs() < 1.0, "{title}");
        assert!(caret.left() >= main.right() - 1.0, "{title}");
    }
}

// Given: a conversation too narrow for a card's title and its whole split button on one line
// Then: the split button moves to the next line as one piece: both parts, and the line between
//       them, are inside the visible area and the caret is still joined to the main part
#[test]
fn the_split_button_wraps_as_one_piece_when_it_does_not_fit() {
    let width = 190.0;
    let mut harness = narrow_harness(width);
    harness.run_steps(3);
    let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 700.0));
    for title in ["Shot", "Report"] {
        let main = harness
            .get_by_label(&format!("Open {title} in View"))
            .rect();
        let caret = harness
            .get_by_label(&format!("More ways to open {title}"))
            .rect();
        assert!(
            area.contains_rect(main),
            "{title}: main {main:?} in {area:?}"
        );
        assert!(
            area.contains_rect(caret),
            "{title}: caret {caret:?} in {area:?}"
        );
        assert!((main.center().y - caret.center().y).abs() < 1.0, "{title}");
        assert!(caret.left() >= main.right() - 1.0, "{title}");
    }
}
