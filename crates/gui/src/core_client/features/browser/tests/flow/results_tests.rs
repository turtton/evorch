//! What the page of a preview leaves for the results under it (Capture, Notices, Inspect): all
//! of the pane when there are none, and no more than the results take when there are.
use super::*;

/// The height the page was asked to be at.
fn page_height(comp: &Comp) -> f32 {
    comp.with(|f| {
        f.previews[0]
            .want_viewport
            .expect("a size is wanted")
            .height as f32
    })
}

fn tools_row(comp: &Comp) -> egui::Rect {
    comp.harness.get_by_label("Capture").rect()
}

fn gap(comp: &Comp) -> f32 {
    comp.harness.ctx.global_style().spacing.item_spacing.y
}

/// How far the page's lower edge is above the pane's.
fn room_under_the_page(comp: &Comp, pane: f32) -> f32 {
    pane - (tools_row(comp).max.y + gap(comp) + page_height(comp))
}

/// The wheel over the pane moves nothing when the pane has nothing to scroll.
fn assert_nothing_scrolls(comp: &mut Comp) {
    let before = tools_row(comp);
    comp.harness
        .event(egui::Event::PointerMoved(before.center()));
    comp.harness.run_steps(2);
    comp.harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -120.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    comp.harness.run_steps(4);
    let after = tools_row(comp);
    assert!(
        (after.min.y - before.min.y).abs() < 0.5,
        "the pane scrolled: {before:?} then {after:?}"
    );
}

fn run(comp: &mut Comp, action: Action) {
    let id = comp.with(|f| f.previews[0].id);
    comp.with(|f| f.requests.push(UiRequest::Do(id, action)));
    comp.pump();
}

fn open_with_room() -> Comp {
    let mut comp = Comp::new();
    comp.open(1);
    comp.harness.run_steps(3);
    comp
}

// Given: a page with no results
// Then: it takes all that is left of the pane under the tools (the pane's own padding apart),
//       and the pane has nothing to scroll
#[test]
fn a_page_without_results_takes_what_is_left_of_the_pane_and_nothing_scrolls() {
    let mut comp = open_with_room();
    let room = room_under_the_page(&comp, SIZE.y);
    assert!((0.0..24.0).contains(&room), "{room}");
    assert_nothing_scrolls(&mut comp);
}

// Given: a pane lower than the least a page keeps with results (200 points)
// Then: the page is as high as what is left, not 200, and nothing scrolls
#[test]
fn a_low_pane_gives_the_page_what_is_left_and_not_more() {
    let mut comp = open_with_room();
    comp.harness.set_size(egui::vec2(SIZE.x, 220.0));
    comp.harness.run_steps(4);
    let height = page_height(&comp);
    assert!(height < 200.0, "{height}");
    let room = room_under_the_page(&comp, 220.0);
    assert!((0.0..24.0).contains(&room), "{room}");
    assert_nothing_scrolls(&mut comp);
}

// Given: a page with a capture
// Then: the page is lower than before and the captured image is inside the pane; when the
//       results go, the page has the whole height again
#[test]
fn a_capture_takes_its_room_from_the_page_and_gives_it_back() {
    let mut comp = open_with_room();
    let whole = page_height(&comp);
    run(&mut comp, Action::Capture);
    comp.with(|f| {
        if let Capture::Decoding(job) = &f.previews[0].capture {
            job.wait_ready();
        }
    });
    comp.pump();
    comp.harness.run_steps(4);
    let shrunk = page_height(&comp);
    assert!(shrunk < whole, "{shrunk} against {whole}");
    let captured = comp.harness.get_by_label("Captured image").rect();
    assert!(captured.max.y <= SIZE.y, "{captured:?}");
    assert!(
        comp.harness
            .query_by_label("Captured image")
            .is_some_and(|node| node.rect().max.y <= SIZE.y)
    );
    // The results go: nothing is left under the page, and it is whole again.
    comp.with(|f| {
        let p = &mut f.previews[0];
        p.capture = Capture::Idle;
        p.capture_picture = Default::default();
    });
    comp.harness.run_steps(4);
    assert_eq!(page_height(&comp), whole);
}

// Given: a page with notices only, and then one with an inspection only
// Then: each result is inside the pane
#[test]
fn notices_and_an_inspection_are_inside_the_pane() {
    let mut comp = open_with_room();
    let whole = page_height(&comp);
    run(&mut comp, Action::Notices);
    comp.harness.run_steps(4);
    assert!(page_height(&comp) < whole);
    let notices = comp.harness.get_by_label("Page notices").rect();
    assert!(notices.max.y <= SIZE.y, "{notices:?}");

    let mut comp = open_with_room();
    run(&mut comp, Action::Inspect(InspectKind::Layout));
    comp.harness.run_steps(4);
    assert!(page_height(&comp) < whole);
    let inspection = comp.harness.get_by_label("Inspection: Layout").rect();
    assert!(inspection.max.y <= SIZE.y, "{inspection:?}");
}

// Given: a page whose frames report a failure (the status line)
// Then: the line is among the tools and the page keeps its height
#[test]
fn the_status_is_with_the_tools_and_is_no_result() {
    let mut comp = open_with_room();
    let whole = page_height(&comp);
    comp.with(|f| f.previews[0].status = Some("The page stopped sending frames".into()));
    comp.harness.run_steps(4);
    let status = comp
        .harness
        .get_by_label("The page stopped sending frames")
        .rect();
    assert!((status.center().y - tools_row(&comp).center().y).abs() < 6.0);
    assert_eq!(page_height(&comp), whole);
}
