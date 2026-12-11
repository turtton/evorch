//! The card of a presentation as the conversation draws it, and the request Open makes.
use std::collections::BTreeSet;

use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::ids::{ProjectId, ThreadId};

use super::super::tests::{State, history};
use super::super::{Scope, TranscriptView, transcript};
use super::*;
use crate::core_client::cache::Cache;

fn card(run: &str, index: u64, thread: &str, artifacts: serde_json::Value) -> CommittedMessage {
    serde_json::from_value(serde_json::json!({
        "thread": thread, "run": run, "index": index.to_string(), "role": "artifacts",
        "content": {"type": "inline", "payload": {"text": ""}},
        "presentation": {"title": "Compare", "caption": "Two renders", "artifacts": artifacts},
    }))
    .unwrap()
}

fn artifact(id: u8, title: &str, media_type: &str, caption: Option<&str>) -> serde_json::Value {
    let mut item = serde_json::json!({
        "artifact_id": format!("artifact-{id:032x}"), "digest": format!("{id:064x}"),
        "title": title, "media_type": media_type,
    });
    if let Some(caption) = caption {
        item["caption"] = caption.into();
    }
    item
}

fn summary(id: &str, project: &str) -> workbench_protocol::views::ThreadSummary {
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
                },
                |_| {},
                |_, _| {},
                &mut state.effects,
            );
        },
        state,
    )
}

fn opened(state: &mut State) -> Vec<OpenArtifact> {
    std::mem::take(&mut state.effects)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::OpenArtifact(open) => Some(open),
            _ => None,
        })
        .collect()
}

// Given: a presentation of an image and a page, the image listed twice, with captions
// Then: the card shows its title and caption and each artifact's title, caption and type with
//       its own Open, in the order they were presented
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
    assert_eq!(harness.get_all_by_label_contains("Open ").count(), 3);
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
// When: Open is pressed on the second of three artifacts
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
    harness.get_by_label("Open Report").click();
    harness.run_steps(2);
    let requests = opened(harness.state_mut());
    assert_eq!(
        requests,
        [OpenArtifact {
            reference: ArtifactRef {
                project: ProjectId::new("p-1").unwrap(),
                thread: ThreadId::new("thr").unwrap(),
                artifact_id: format!("artifact-{:032x}", 2),
                digest: format!("{:064x}", 2),
            },
            title: "Report".into(),
            media_type: "text/html".into(),
        }]
    );
    assert!(requests[0].is_page());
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

fn reference(id: u8) -> ArtifactRef {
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
        delta: egui::vec2(0.0, 80.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
    });
    harness.run_steps(6);
    assert!(
        (title(&harness).min.y - before).abs() > 1.0,
        "the conversation did not move"
    );
}

// Given: a page card
// When: Open is pressed
// Then: the pane request is the only effect it makes besides what the frame asks the picture for
#[test]
fn open_makes_the_pane_effect_and_nothing_else() {
    let mut harness = harness(cache(
        vec![card(
            "r",
            1,
            "thr",
            serde_json::json!([artifact(1, "Report", "text/html", None)]),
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
        .filter(|effect| !matches!(effect, Effect::SnapshotCandidate(_)))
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
            delta: egui::vec2(0.0, 300.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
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

// Given: a page card
// When: its frame is pressed
// Then: one request to open the artifact leaves, the one Open makes
#[test]
fn pressing_the_frame_opens_the_artifact_like_open() {
    let row = card(
        "r",
        1,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    );
    let mut harness = harness(cache(vec![row], &[("thr", "p-1")]));
    harness.run_steps(3);
    harness.get_by_label("Preview of Report").click();
    harness.run_steps(2);
    let requests = opened(harness.state_mut());
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].reference, reference(1));
    assert_eq!(requests[0].media_type, "text/html");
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
        delta: egui::vec2(0.0, 250.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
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
