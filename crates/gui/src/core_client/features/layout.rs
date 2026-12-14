//! How the feature screens lay out lists of unbounded or large size.
//!
//! A feature screen fills a tab of the docked desktop (or a bounded section of a modal). A
//! list that grows without bound scrolls inside an area of bounded height, so that whatever
//! follows it stays in view. The bound is what the pane has left once what follows the list
//! has been given the height it really takes; nothing is reserved for what is not there.
//!
//! A list that is read page by page shows the rows it already holds a screenful at a time
//! ([`ListWindow`]), and its tail ([`list_tail`]) asks for the next page from the core only
//! once every held row is shown. What the list asks the core for does not depend on the
//! size of the window.

use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::{ROW_DENSE, palette};
use crate::theme::widgets::{accessible, ghost, icon_text, spinner};

/// The height at which a list starts to scroll when it is not in a pane, and at most the
/// height a list that has no pane to measure takes.
pub(super) const LIST_MAX_HEIGHT: f32 = 240.0;

/// The least height of a list, so that a long text after it leaves room for about two rows.
pub(super) const MIN_LIST_HEIGHT: f32 = 64.0;

/// The height of the visible part of a list assumed until it has been laid out once.
const DEFAULT_VIEWPORT: f32 = LIST_MAX_HEIGHT;

/// The pane the feature is drawn in: its presence tells a list that it may use the height
/// the pane has left, instead of [`LIST_MAX_HEIGHT`].
#[derive(Clone, Copy)]
struct InPane;

fn in_pane_id() -> egui::Id {
    egui::Id::unique("core-client-feature-in-pane")
}

/// A dock pane fills its tab. A bounded pane in a modal can shrink to leave room for
/// other sections, but tall content still scrolls instead of displacing those sections.
pub(super) fn in_pane<R>(
    ui: &mut egui::Ui,
    max_height: Option<f32>,
    body: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let previous = ui.ctx().data(|d| d.get_temp::<InPane>(in_pane_id()));
    ui.ctx().data_mut(|d| d.insert_temp(in_pane_id(), InPane));
    let inner = egui::ScrollArea::vertical()
        .id_salt("core-feature-tab")
        .max_height(max_height.unwrap_or(f32::INFINITY))
        .auto_shrink([false, max_height.is_some()])
        .show(ui, body)
        .inner;
    ui.ctx().data_mut(|d| {
        if previous.is_some() {
            d.insert_temp(in_pane_id(), InPane);
        } else {
            d.remove::<InPane>(in_pane_id());
        }
    });
    inner
}

/// The height the pane has left below the cursor, which is what a list and what follows it
/// share. A drawing with no pane, or one without a bound, is the stacked column: a list in it
/// takes at most [`LIST_MAX_HEIGHT`].
fn remainder(ui: &egui::Ui) -> f32 {
    let left = ui.available_height();
    let in_pane = ui
        .ctx()
        .data(|d| d.get_temp::<InPane>(in_pane_id()))
        .is_some();
    if left.is_finite() && in_pane {
        left.max(0.0)
    } else if left.is_finite() {
        left.clamp(0.0, LIST_MAX_HEIGHT)
    } else {
        LIST_MAX_HEIGHT
    }
}

fn following_id(ui: &egui::Ui, key: &'static str) -> egui::Id {
    ui.scope_id().with(("list-following", key))
}

fn content_id(ui: &egui::Ui, key: &'static str) -> egui::Id {
    ui.scope_id().with(("list-content", key))
}

/// What a list leaves for what follows it, drawn by `body` inside [`following`] under `key`.
/// The height is the one the last drawing measured, because the content cannot be run twice
/// to measure it: until there is one the list takes its least height. A list with nothing
/// after it does not call this and gets all the height left.
pub(super) fn following<R>(
    ui: &mut egui::Ui,
    key: &'static str,
    body: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let id = following_id(ui, key);
    let before = ui.cursor().min.y;
    let scope = ui.scope(body);
    let height = scope.response.rect.max.y - before + ui.spacing().item_spacing.y;
    store_measure(ui, id, height);
    scope.inner
}

/// The height `key` followed by a list took in the last drawing, if it was drawn.
pub(super) fn following_height(ui: &egui::Ui, key: &'static str) -> Option<f32> {
    ui.ctx().data(|d| d.get_temp::<f32>(following_id(ui, key)))
}

fn store_measure(ui: &egui::Ui, id: egui::Id, height: f32) {
    let changed = ui
        .ctx()
        .data(|d| d.get_temp::<f32>(id))
        .is_none_or(|previous| (previous - height).abs() > 0.5);
    if changed {
        ui.ctx().data_mut(|d| d.insert_temp(id, height));
        ui.ctx().request_repaint();
    }
}

/// Scrolls `rect`, the top of what was just selected, into the view of the pane once per
/// `token`: a pane too short to show it next to the list leaves the person at the selection
/// they made. Later scrolling is theirs.
pub(super) fn reveal_once(ui: &mut egui::Ui, key: &'static str, token: u64, rect: egui::Rect) {
    let id = ui.scope_id().with(("list-revealed", key));
    if ui.ctx().data(|d| d.get_temp::<u64>(id)) != Some(token) {
        ui.ctx().data_mut(|d| d.insert_temp(id, token));
        ui.scroll_to_rect(rect, None);
    }
}

/// The height of a list that shares what the pane has left with what follows it, which is
/// measured under the `follows` keys: all that is left minus those, and at least
/// [`MIN_LIST_HEIGHT`]. With no key nothing follows. A key not measured yet counts for as
/// much as leaves the list its least height.
pub(super) fn list_height(ui: &egui::Ui, follows: &[&'static str]) -> f32 {
    let left = remainder(ui);
    let mut below = 0.0;
    for key in follows {
        match following_height(ui, key) {
            Some(height) => below += height,
            None => return MIN_LIST_HEIGHT,
        }
    }
    (left - below)
        .max(MIN_LIST_HEIGHT)
        .min(left.max(MIN_LIST_HEIGHT))
}

/// What a list gets from `left` once `reserved` is kept for what follows it, never less than
/// [`MIN_LIST_HEIGHT`] and never more than `left`, except that a pane shorter than the
/// least height scrolls.
pub(super) fn after_reserving(left: f32, reserved: f32) -> f32 {
    (left - reserved)
        .max(MIN_LIST_HEIGHT)
        .min(left.max(MIN_LIST_HEIGHT))
}

/// Set by [`list_tail`] while the list it ends continues: rows held and not shown, a next
/// page, or a read on its way. [`list_of_height`] reads it for the list it just drew.
#[derive(Clone, Copy, Default)]
struct AwaitsMore;

fn awaiting_id() -> egui::Id {
    egui::Id::unique("core-client-feature-list-awaits-more")
}

/// The height of the list `key` as it was last drawn, with the tail it ends in.
pub(super) fn content_height(ui: &egui::Ui, key: &'static str) -> Option<f32> {
    ui.ctx().data(|d| d.get_temp::<f32>(content_id(ui, key)))
}

/// A list that scrolls in the height `height`, or in less if its rows take less. The size of
/// the visible part is told to `window` for the next drawing.
pub(super) fn list_of_height<R>(
    ui: &mut egui::Ui,
    key: &'static str,
    height: f32,
    window: Option<&mut ListWindow>,
    rows: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.ctx().data_mut(|d| d.remove::<AwaitsMore>(awaiting_id()));
    // The scope's rect is where egui takes the wheel for the list: settled to its rows and with
    // its scroll bar. The `inner_rect` of the output is the one the list began with, before it
    // shrank to short rows and without the bar.
    let scope = ui.scope(|ui| {
        egui::ScrollArea::vertical()
            .id_salt(key)
            .max_height(height)
            .show(ui, rows)
    });
    let list_rect = scope.response.rect;
    let output = scope.inner;
    // The list took the scroll it could use; what is left is a push past its end. While the end
    // waits for more rows, that push belongs to the list, not to the pane around it.
    let awaits = ui
        .ctx()
        .data_mut(|d| d.remove_temp::<AwaitsMore>(awaiting_id()))
        .is_some();
    if awaits && ui.rect_contains_pointer(list_rect) {
        ui.input_mut(|input| input.smooth_scroll_delta.y = input.smooth_scroll_delta.y.max(0.0));
    }
    let id = content_id(ui, key);
    store_measure(ui, id, output.content_size.y);
    if let Some(window) = window {
        let viewport = output.inner_rect.intersect(ui.clip_rect()).height();
        if window.note_viewport(viewport) {
            ui.ctx().request_repaint();
        }
    }
    output.inner
}

/// The rows of a list in the height the pane has left once what follows it (measured under
/// `follows`, none for nothing) has its own.
pub(super) fn list_area<R>(
    ui: &mut egui::Ui,
    key: &'static str,
    follows: &[&'static str],
    window: Option<&mut ListWindow>,
    rows: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let height = list_height(ui, follows);
    list_of_height(ui, key, height, window, rows)
}

/// How many of the rows a list holds it shows. A screenful more is shown each time the end
/// of the shown rows comes into view; the window only counts rows, and the size of the pane
/// only decides how many a step adds. A window is per list and per scope: it forgets
/// what it showed once the scope changes ([`ListWindow::reset`]).
#[derive(Default)]
pub(super) struct ListWindow {
    shown: usize,
    /// The first measure of the pane has not corrected the first step yet.
    recalibrate: bool,
    /// A step was added: from then on the size of the pane only decides the next step.
    revealed: bool,
    viewport: f32,
}

impl ListWindow {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    fn viewport(&self) -> f32 {
        if self.viewport > 0.0 {
            self.viewport
        } else {
            DEFAULT_VIEWPORT
        }
    }

    /// The rows a step adds: the visible rows of the list, and two more.
    fn step(&self, pitch: f32) -> usize {
        (self.viewport() / pitch.max(1.0)).floor() as usize + 2
    }

    /// How many of `loaded` rows to draw: the first step, which the first measure of the pane
    /// corrects once, and then what was shown, never taken back when the pane gets
    /// smaller.
    pub(super) fn visible(&mut self, loaded: usize, pitch: f32) -> usize {
        if self.shown == 0 || (self.recalibrate && !self.revealed) {
            self.shown = self.step(pitch);
            self.recalibrate = false;
        }
        self.shown.min(loaded)
    }

    /// Shows one more step of rows. Asks nothing of the core.
    pub(super) fn reveal(&mut self, pitch: f32) {
        self.shown += self.step(pitch);
        self.revealed = true;
    }

    /// Whether the size changed enough to matter.
    fn note_viewport(&mut self, height: f32) -> bool {
        if self.viewport <= 0.0 && height > 0.0 {
            self.recalibrate = true;
        }
        if height <= 0.0 || (self.viewport - height).abs() <= 0.5 {
            return false;
        }
        self.viewport = height;
        true
    }
}

/// The height of `lines` lines of a row of a list, with the space between rows: what a
/// list of rows of that size counts a step in.
pub(super) fn row_pitch(ui: &egui::Ui, lines: u8) -> f32 {
    (ROW_DENSE + ui.spacing().item_spacing.y) * f32::from(lines.max(1))
}

/// What the end of a list knows.
#[derive(Default)]
pub(super) struct Tail<'a> {
    /// Rows the list holds and does not show yet.
    pub(super) unshown: bool,
    /// The core holds rows past the ones read.
    pub(super) more: bool,
    /// A read of the list is asked for or on its way.
    pub(super) reading: bool,
    /// Why the last read failed; the list asks no more until told to.
    pub(super) failure: Option<&'a str>,
    /// The list has been read and holds rows: the end can be told.
    pub(super) finished: bool,
    /// What the end says instead of `End of list`.
    pub(super) end_note: Option<&'a str>,
    /// What the button that reads again says.
    pub(super) retry: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TailAction {
    None,
    /// Show more of the rows the list holds.
    Reveal,
    /// Ask the core for the next page, once.
    Next,
    /// The person asked to read again after a failure.
    Retry,
}

/// The end of a list's rows, drawn inside its area. Its answer is one action at a time:
/// more of the held rows while there are any, then the next page, once, while the core has
/// one and nothing is being read; a failure waits for the button.
pub(super) fn list_tail(ui: &mut egui::Ui, tail: &Tail<'_>) -> TailAction {
    list_tail_in(ui, tail, None, false)
}

/// [`list_tail`] that tells a failure by a small retry icon instead of a line of text: `failure`
/// is then its hover text and `retry` its accessible name.
pub(super) fn list_tail_icon(ui: &mut egui::Ui, tail: &Tail<'_>) -> TailAction {
    list_tail_in(ui, tail, None, true)
}

/// A small warning-colored retry icon that tells `why` on hover; `label` is its accessible name.
/// Returns whether it was pressed.
pub(super) fn retry_icon(ui: &mut egui::Ui, why: &str, label: &str) -> bool {
    let response = ui.add(ghost(
        icon_text(icons::ARROW_CLOCKWISE).color(palette().WARNING_FG),
    ));
    accessible(&response, label);
    response.on_hover_text(format!("{why}\n{label}")).clicked()
}

/// [`list_tail`] of a list in an area that scrolls sideways and is `width` wide. Its end is then
/// as wide as the list, so that it counts as in view whichever way the area is scrolled, and
/// what it says stays at the left edge of the view.
pub(super) fn list_tail_sideways(ui: &mut egui::Ui, tail: &Tail<'_>, width: f32) -> TailAction {
    list_tail_in(ui, tail, Some(width), false)
}

fn list_tail_in(
    ui: &mut egui::Ui,
    tail: &Tail<'_>,
    sideways: Option<f32>,
    icon: bool,
) -> TailAction {
    let mut action = TailAction::None;
    let mut say = |ui: &mut egui::Ui| {
        if let Some(failure) = tail.failure {
            if icon {
                if retry_icon(ui, failure, tail.retry) {
                    action = TailAction::Retry;
                }
                return;
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(muted(failure));
                if ui.add(ghost(tail.retry)).clicked() {
                    action = TailAction::Retry;
                }
            });
        } else if tail.reading {
            ui.horizontal(|ui| {
                spinner(ui);
                ui.label(muted("Loading…"));
            });
        } else if !tail.unshown && !tail.more && tail.finished {
            ui.label(muted(tail.end_note.unwrap_or("End of list")));
        }
    };
    let rect = ui
        .scope(|ui| {
            ui.set_min_height(ui.spacing().interact_size.y);
            let Some(width) = sideways else {
                say(ui);
                return;
            };
            ui.set_min_width(width);
            let view = ui.clip_rect();
            let indent = (view.left() - ui.max_rect().left()).max(0.0);
            ui.horizontal_top(|ui| {
                ui.add_space(indent);
                ui.vertical(|ui| {
                    ui.set_max_width(view.width().max(1.0));
                    say(ui);
                });
            });
        })
        .response
        .rect;
    if action == TailAction::None && tail.failure.is_none() && ui.is_rect_visible(rect) {
        if tail.unshown {
            action = TailAction::Reveal;
        } else if tail.more && !tail.reading {
            action = TailAction::Next;
        }
    }
    if matches!(action, TailAction::Reveal | TailAction::Next) {
        ui.ctx().request_repaint();
    }
    if tail.failure.is_none() && (tail.unshown || tail.more || tail.reading) {
        ui.ctx()
            .data_mut(|d| d.insert_temp(awaiting_id(), AwaitsMore));
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    const PANE: f32 = 600.0;

    fn rows(ui: &mut egui::Ui, count: usize) {
        for n in 0..count {
            ui.add_sized([100.0, 26.0], egui::Label::new(format!("row {n}")));
        }
    }

    /// What a list in a pane drew last: the bottom of its visible part and its height.
    #[derive(Default)]
    struct Drawn {
        list_bottom: f32,
        list_height: f32,
        heights: Vec<f32>,
    }

    fn pane_harness(
        size: egui::Vec2,
        below: Option<f32>,
        wrapped: bool,
    ) -> Harness<'static, Drawn> {
        Harness::builder()
            .allow_missing_glyphs()
            .with_size(size)
            .build_ui_state(
                move |ui, drawn: &mut Drawn| {
                    in_pane(ui, None, |ui| {
                        let follows: &[&str] = if below.is_some() { &["after"] } else { &[] };
                        list_area(ui, "rows", follows, None, |ui| {
                            drawn.list_bottom = ui.clip_rect().max.y;
                            drawn.list_height = ui.clip_rect().height();
                            rows(ui, 500);
                        });
                        drawn.heights.push(drawn.list_height);
                        if let Some(height) = below {
                            following(ui, "after", |ui| {
                                if wrapped {
                                    ui.label(
                                        "a long hint that wraps when the pane gets narrow "
                                            .repeat(6),
                                    );
                                } else {
                                    ui.allocate_space(egui::vec2(10.0, height));
                                }
                                ui.label("after the list");
                            });
                        }
                    });
                },
                Drawn::default(),
            )
    }

    // Given: a pane whose list has nothing after it
    // When: it is drawn
    // Then: the list fills the pane down to its bottom edge, leaving no unused band
    #[test]
    fn a_list_with_nothing_after_it_fills_the_pane() {
        let mut harness = pane_harness(egui::vec2(800.0, PANE), None, false);
        harness.run();
        let drawn = harness.state();
        assert!(
            drawn.list_bottom > PANE * 0.97,
            "the list ends at {} of a {PANE} tall pane",
            drawn.list_bottom
        );
    }

    // Given: a pane whose list is followed by 100 points of content
    // When: it is drawn / Then: the list takes what is left and what follows stays in view
    #[test]
    fn a_list_leaves_the_height_what_follows_it_takes() {
        let mut harness = pane_harness(egui::vec2(800.0, PANE), Some(100.0), false);
        harness.run();
        let after = harness.get_by_label("after the list").rect();
        let drawn = harness.state();
        assert!(after.max.y <= PANE, "what follows is in view: {after:?}");
        assert!(
            drawn.list_bottom > PANE - 100.0 - 40.0 && drawn.list_bottom < PANE - 100.0,
            "the list takes the rest: it ends at {}",
            drawn.list_bottom
        );
    }

    // Given: what follows the list is taller than the pane
    // When: it is drawn / Then: the list keeps its least height and the rest is scrolled to
    #[test]
    fn a_list_keeps_its_least_height_when_what_follows_it_is_too_tall() {
        let mut harness = pane_harness(egui::vec2(800.0, PANE), Some(900.0), false);
        harness.run();
        let height = harness.state().list_height;
        assert!(
            (height - MIN_LIST_HEIGHT).abs() < 1.0,
            "the list is {height} tall"
        );
    }

    // Given: a measured list with a hint after it that wraps at a narrow width
    // When: the pane is resized again and again
    // Then: no drawing falls back to the least height: the last measure is used until the
    //       hint has been measured at the new width
    #[test]
    fn resizing_does_not_shrink_the_list_to_its_least_height() {
        let mut harness = pane_harness(egui::vec2(800.0, PANE), Some(0.0), true);
        harness.run();
        let settled = harness.state().heights.len();
        for width in [700.0, 500.0, 300.0, 220.0, 400.0, 800.0] {
            harness.set_size(egui::vec2(width, PANE));
            harness.run_steps(3);
        }
        let heights = &harness.state().heights[settled..];
        assert!(!heights.is_empty());
        assert!(
            heights.iter().all(|height| *height > PANE * 0.5),
            "a drawing fell back to the least height: {heights:?}"
        );
    }

    // Given: a list outside a pane, as in the stacked column
    // When: it is drawn / Then: it is bounded at LIST_MAX_HEIGHT
    #[test]
    fn a_list_outside_a_pane_is_bounded() {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(800.0, PANE))
            .build_ui_state(
                |ui, height: &mut f32| {
                    list_area(ui, "rows", &[], None, |ui| {
                        *height = ui.clip_rect().height();
                        rows(ui, 500);
                    });
                },
                0.0_f32,
            );
        harness.run();
        assert!(*harness.state() <= LIST_MAX_HEIGHT + 1.0);
    }

    /// A list of `loaded` rows 30 points apart whose tail reports what it asks for.
    struct Paged {
        loaded: usize,
        more: bool,
        reading: bool,
        failure: Option<String>,
        window: ListWindow,
        shown: usize,
        reveals: usize,
        nexts: usize,
        retries: usize,
    }

    impl Paged {
        fn new(loaded: usize, more: bool) -> Self {
            Self {
                loaded,
                more,
                reading: false,
                failure: None,
                window: ListWindow::default(),
                shown: 0,
                reveals: 0,
                nexts: 0,
                retries: 0,
            }
        }
    }

    fn paged_harness(state: Paged) -> Harness<'static, Paged> {
        Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(800.0, 240.0))
            .build_ui_state(
                |ui, paged: &mut Paged| {
                    let pitch = 30.0;
                    paged.shown = paged.window.visible(paged.loaded, pitch);
                    let tail = Tail {
                        unshown: paged.shown < paged.loaded,
                        more: paged.more && paged.failure.is_none(),
                        reading: paged.reading,
                        failure: paged.failure.as_deref(),
                        finished: paged.loaded > 0,
                        end_note: None,
                        retry: "Retry",
                    };
                    let shown = paged.shown;
                    let mut action = TailAction::None;
                    list_area(ui, "paged", &[], Some(&mut paged.window), |ui| {
                        rows(ui, shown);
                        action = list_tail(ui, &tail);
                    });
                    match action {
                        TailAction::Reveal => {
                            paged.window.reveal(pitch);
                            paged.reveals += 1;
                        }
                        TailAction::Next => {
                            paged.reading = true;
                            paged.nexts += 1;
                        }
                        TailAction::Retry => paged.retries += 1,
                        TailAction::None => {}
                    }
                },
                state,
            )
    }

    fn scroll_down(harness: &mut Harness<'static, Paged>) {
        harness.hover_at(egui::pos2(100.0, 100.0));
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -5000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(4);
    }

    // Given: 50 rows held, a pane about 240 points tall and rows 30 points apart
    // When: it is drawn, then scrolled to its end again and again
    // Then: a screenful and two rows are shown at first; each arrival at the end shows more of the rows held
    //       and asks for nothing; only once all 50 are shown is the next page asked for, once
    #[test]
    fn the_held_rows_are_shown_by_steps_before_the_next_page_is_asked_for() {
        let mut harness = paged_harness(Paged::new(50, true));
        harness.run();
        let first = harness.state().shown;
        assert!(
            (8..=10).contains(&first),
            "a screenful and two rows: {first}"
        );
        assert!(
            harness
                .query_by_label(&format!("row {}", first - 1))
                .is_some()
        );
        assert!(harness.query_by_label(&format!("row {first}")).is_none());
        assert_eq!(harness.state().reveals + harness.state().nexts, 0);

        while harness.state().nexts == 0 {
            let before = harness.state().reveals;
            scroll_down(&mut harness);
            assert!(
                harness.state().reveals > before || harness.state().nexts > 0,
                "the end did not come into view"
            );
            assert!(
                harness.state().nexts == 0 || harness.state().shown == 50,
                "a page is asked for only once every held row is shown"
            );
        }
        for _ in 0..3 {
            scroll_down(&mut harness);
        }
        assert_eq!(harness.state().nexts, 1, "once, while it is being read");
        assert_eq!(harness.state().shown, 50);
        harness.get_by_label("Loading…");
    }

    // Given: the window of a list grew, then the pane was resized
    // When: the list is drawn again / Then: what was shown stays shown
    #[test]
    fn the_first_measure_corrects_the_first_step_and_later_sizes_only_the_next_ones() {
        let mut window = ListWindow::default();
        assert_eq!(window.visible(50, 30.0), 10, "the size is not known yet");
        assert!(window.note_viewport(90.0));
        assert_eq!(window.visible(50, 30.0), 5, "the first measure corrects it");
        assert!(window.note_viewport(240.0));
        assert_eq!(window.visible(50, 30.0), 5, "once, not on each resize");
        window.reveal(30.0);
        assert_eq!(window.visible(50, 30.0), 15);
        assert!(window.note_viewport(90.0));
        assert_eq!(
            window.visible(50, 30.0),
            15,
            "a smaller pane takes nothing back"
        );
        assert!(window.note_viewport(600.0));
        assert_eq!(
            window.visible(50, 30.0),
            15,
            "a larger pane shows nothing by itself"
        );
        window.reveal(30.0);
        assert_eq!(
            window.visible(50, 30.0),
            37,
            "the next step follows the pane"
        );
        assert_eq!(window.visible(7, 30.0), 7);
        window.reset();
        assert_eq!(window.visible(50, 30.0), 10);
    }

    // Given: every row is shown, the core has more, and the last read failed
    // When: the end is in view / Then: nothing is asked for until Retry is pressed
    #[test]
    fn a_failed_read_is_not_repeated_until_retry() {
        let mut state = Paged::new(3, true);
        state.failure = Some("the core went away".into());
        let mut harness = paged_harness(state);
        harness.run();
        for _ in 0..3 {
            harness.run_steps(4);
        }
        assert_eq!(harness.state().nexts, 0);
        harness.get_by_label("the core went away");
        harness.get_by_label("Retry").click();
        harness.run_steps(2);
        assert_eq!(harness.state().retries, 1);
        assert_eq!(harness.state().nexts, 0);
    }

    /// Where the pointer rests over a list while it is scrolled past its end.
    #[derive(Clone, Copy)]
    enum Over {
        Rows,
        ScrollBar,
        BelowRows,
    }

    // Given: every row is shown, no page is left, and an outer pane that scrolls
    // When: the pointer is over the list's rows or its scroll bar and it is scrolled past its end
    // Then: the outer pane follows (the control of the next tests)
    #[test]
    fn a_finished_list_passes_scrolling_past_its_end_to_the_pane() {
        for over in [Over::Rows, Over::ScrollBar] {
            assert!(outer_offset_after_scrolling_past_the_end(false, false, 5, over) > 0.0);
        }
    }

    // Given: the same, but the core has more rows or the next page is being read
    // When: scrolled past the end of the list again and again, over its rows or its scroll bar
    // Then: the outer pane stays where it is, so the rows about to arrive stay in view
    #[test]
    fn a_list_waiting_for_more_rows_keeps_scrolling_past_its_end_to_itself() {
        for (more, reading) in [(true, true), (true, false), (false, true)] {
            for over in [Over::Rows, Over::ScrollBar] {
                assert_eq!(
                    outer_offset_after_scrolling_past_the_end(more, reading, 5, over),
                    0.0,
                    "more {more}, reading {reading}"
                );
            }
        }
    }

    // Given: a waiting list whose few rows end above the height it may take
    // When: the pane is scrolled with the pointer below the last row
    // Then: the outer pane follows, as nothing of the list is under the pointer
    #[test]
    fn scrolling_below_a_short_waiting_list_reaches_the_pane() {
        assert!(outer_offset_after_scrolling_past_the_end(true, true, 1, Over::BelowRows) > 0.0);
    }

    /// The offset an outer pane ends at when a list of `list_rows` rows in it, ending as `more`
    /// and `reading` tell, is scrolled past its end with the pointer at `over`.
    fn outer_offset_after_scrolling_past_the_end(
        more: bool,
        reading: bool,
        list_rows: usize,
        over: Over,
    ) -> f32 {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(800.0, 240.0))
            .build_ui_state(
                move |ui, drawn: &mut (f32, egui::Rect)| {
                    // The theme's scroll bars take room beside the rows.
                    ui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
                    let output = egui::ScrollArea::vertical()
                        .id_salt("outer")
                        .max_height(240.0)
                        .show(ui, |ui| {
                            drawn.1 = ui
                                .scope(|ui| {
                                    list_of_height(ui, "inner", 100.0, None, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        rows(ui, list_rows);
                                        let tail = Tail {
                                            more,
                                            reading,
                                            finished: true,
                                            ..Tail::default()
                                        };
                                        list_tail(ui, &tail);
                                    });
                                })
                                .response
                                .rect;
                            ui.allocate_space(egui::vec2(10.0, 1000.0));
                        });
                    drawn.0 = output.state.unclamped_offset().y;
                },
                (0.0_f32, egui::Rect::ZERO),
            );
        harness.run_steps(4);
        let list = harness.state().1;
        harness.hover_at(match over {
            Over::Rows => egui::pos2(list.left() + 10.0, list.top() + 20.0),
            Over::ScrollBar => egui::pos2(list.right() - 1.0, list.top() + 20.0),
            Over::BelowRows => egui::pos2(list.left() + 10.0, list.bottom() + 20.0),
        });
        for _ in 0..3 {
            harness.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -5000.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run_steps(4);
        }
        harness.state().0
    }

    // Given: all rows shown and no page left / When: it is drawn / Then: it says it ends,
    //        and asks for nothing
    #[test]
    fn the_end_of_a_list_is_told_and_asks_for_nothing() {
        let mut harness = paged_harness(Paged::new(3, false));
        harness.run();
        harness.get_by_label("End of list");
        assert_eq!(harness.state().nexts + harness.state().reveals, 0);
    }
}
