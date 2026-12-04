//! The geometry of the Subagents tab, apart from drawing: where the list ends and the rest
//! begins, how tall each stacked pane is, and which of them are in view.
//!
//! The heights are decided before anything below the list is laid out, so a pane out of
//! view costs only its space: its heading, its text and its last lines are not drawn.
use std::ops::Range;

use egui::{TextStyle, Ui};

use crate::theme::tokens::{SP_1, SP_2};

/// The text lines every stacked pane keeps in view, at the least: the lines of its text
/// alone, not its heading, its margins or the last lines a Browser or Shell body keeps.
pub const MIN_BODY_LINES: usize = 4;

/// The share of the tab the list takes when the tab splits. It is where the border starts;
/// the person's drag moves it, and it is not forced again.
pub const SPLIT_FRACTION: f32 = 0.40;

/// The band's width up to which (this one too) the finished runs are one dropdown; wider,
/// they are laid out in a row.
pub const DROPDOWN_WIDTH: f32 = 760.0;

/// A pane narrower than this has its heading on two rows.
pub const NARROW_PANE: f32 = 340.0;

/// The least the list keeps: enough to work it. When the tab is too short for this and
/// what is below, the list keeps it and what is below is scrolled to.
pub const LIST_MIN_HEIGHT: f32 = 96.0;

/// A pane is at least this tall, or as tall as its heading, its text and its margins need.
pub const PANE_MIN_HEIGHT: f32 = 112.0;

/// The most lines of a run a Browser or Shell body keeps under it, outside its scrolling.
pub const BOTTOM_LINES: usize = 2;

/// Whether the finished runs of a band `width` wide are one dropdown.
pub fn dropdown(width: f32) -> bool {
    width <= DROPDOWN_WIDTH
}

/// What the text sizes make of the heights below.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// One line of body text.
    pub line: f32,
    /// One row of a heading, or of the band.
    pub row: f32,
    pub gap: f32,
}

impl Metrics {
    pub fn of(ui: &Ui) -> Self {
        let line = ui.text_style_height(&TextStyle::Body);
        Self {
            line,
            row: line.max(ui.spacing().interact_size.y),
            gap: SP_1,
        }
    }

    /// The row of the band, with the space around it.
    pub fn band_row(self) -> f32 {
        self.row + 2.0 * SP_1
    }

    /// A pane's heading: one row, or two when the pane is narrow.
    pub fn heading(self, two_rows: bool) -> f32 {
        let rows = if two_rows { 2.0 } else { 1.0 };
        rows * self.row + self.gap
    }

    /// The room under a pane's body for `lines` last lines of its run's text.
    pub fn foot(self, lines: usize) -> f32 {
        lines as f32 * (self.line + self.gap)
    }

    /// What a pane's text keeps at the least, with `bottom_lines` lines under it.
    pub fn body_min(self, bottom_lines: usize) -> f32 {
        MIN_BODY_LINES as f32 * self.line + self.foot(bottom_lines)
    }

    /// The least height of a pane: it keeps [`MIN_BODY_LINES`] lines of text.
    pub fn pane_min(self, two_rows: bool, bottom_lines: usize) -> f32 {
        PANE_MIN_HEIGHT.max(self.heading(two_rows) + self.body_min(bottom_lines) + 2.0 * SP_2)
    }
}

/// The width each pane of a column drawn in `ui` gets: what is left of it beside the
/// column's scroll bar.
pub fn pane_width(ui: &Ui) -> f32 {
    ui.available_width() - ui.spacing().scroll.allocated_width()
}

/// Whether a pane `width` wide has its heading on two rows.
pub fn two_row_heading(width: f32) -> bool {
    width < NARROW_PANE
}

/// What is below the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Below {
    /// The band's row is drawn.
    pub band: bool,
    /// A finished run's text is open under it.
    pub open: bool,
    /// Subagents that work or wait are stacked.
    pub running: bool,
}

impl Below {
    /// Whether anything below uses height, so that the list gives some up: panes that run,
    /// or text that is open. A band that is only a row is not that: the list keeps the rest
    /// of the tab.
    pub fn splits(self) -> bool {
        self.open || self.running
    }
}

/// How a split tab gives its height to the list: where its border starts and the range the
/// person may drag it in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitRange {
    pub default: f32,
    pub min: f32,
    pub max: f32,
}

/// The list's height range in a tab `total` tall. The upper end leaves what is below its
/// least: the band's row, the open text's least and, only when a pane is stacked, a pane's.
/// `head` is what the list draws above its cards (the filter): the border starts that much
/// lower, so the cards keep the room they had; the least the list keeps does not grow.
pub fn split_range(
    total: f32,
    below: Below,
    metrics: Metrics,
    pane_min: f32,
    head: f32,
) -> SplitRange {
    let needed = if below.band { metrics.band_row() } else { 0.0 }
        + if below.open { pane_min } else { 0.0 }
        + if below.running { pane_min } else { 0.0 };
    // A tab too short for both keeps the list usable, and what is below is scrolled to.
    let max = (total - needed).max(LIST_MIN_HEIGHT);
    let min = LIST_MIN_HEIGHT.min(max);
    SplitRange {
        default: (total * SPLIT_FRACTION + head).clamp(min, max),
        min,
        max,
    }
}

/// The height of the finished run's text open under the band, in `remaining` tall: all of
/// it when no pane is stacked, else half, leaving the panes their least when it can.
pub fn open_height(remaining: f32, running: bool, pane_min: f32) -> f32 {
    if !running {
        return remaining;
    }
    let open_min = pane_min.min(remaining);
    let most = (remaining - pane_min).max(open_min);
    (remaining * 0.5).clamp(open_min.min(most), most)
}

/// The height of each of `count` stacked panes in a column `viewport` tall: they share it
/// while each keeps `pane_min`, and the column scrolls when they cannot.
pub fn pane_height(viewport: f32, count: usize, pane_min: f32) -> f32 {
    if count == 0 {
        return pane_min;
    }
    (viewport / count as f32).max(pane_min)
}

/// The panes of `count`, `height` tall each, that meet the part of the column from `top`
/// to `bottom` (measured from its start): the only ones to draw.
pub fn visible_panes(height: f32, count: usize, top: f32, bottom: f32) -> Range<usize> {
    if count == 0 || height <= 0.0 || bottom <= top {
        return 0..0;
    }
    let first = (top.max(0.0) / height).floor() as usize;
    let end = ((bottom / height).ceil() as usize).min(count);
    first.min(end)..end
}

#[cfg(test)]
mod tests {
    use super::*;

    const METRICS: Metrics = Metrics {
        line: 18.0,
        row: 22.0,
        gap: SP_1,
    };

    fn below(band: bool, open: bool, running: bool) -> Below {
        Below {
            band,
            open,
            running,
        }
    }

    #[test]
    fn the_dropdown_ends_at_760_and_includes_it() {
        assert!(dropdown(300.0) && dropdown(760.0));
        assert!(!dropdown(760.5) && !dropdown(800.0));
    }

    #[test]
    fn a_band_that_is_only_a_row_does_not_split_the_tab() {
        assert!(!below(true, false, false).splits());
        assert!(below(true, true, false).splits());
        assert!(below(false, false, true).splits());
    }

    // Given: a tab 400 tall with panes stacked, and the band
    // When: the list's range is asked for
    // Then: it starts at 40%, ends where the band's row and one pane still fit, and keeps
    //       the list's least at the other end
    #[test]
    fn the_list_starts_at_forty_percent_and_leaves_room_for_a_pane() {
        let pane_min = METRICS.pane_min(false, 0);
        let range = split_range(400.0, below(true, false, true), METRICS, pane_min, 0.0);
        assert_eq!(range.default, 160.0);
        assert_eq!(range.min, LIST_MIN_HEIGHT);
        assert_eq!(range.max, 400.0 - METRICS.band_row() - pane_min);
    }

    // Given: a finished run opened with no pane stacked
    // When: the range is asked for
    // Then: the upper end leaves no room for a pane that does not exist
    #[test]
    fn without_a_pane_the_upper_end_reserves_none() {
        let pane_min = METRICS.pane_min(false, 0);
        let open_only = split_range(400.0, below(true, true, false), METRICS, pane_min, 0.0);
        let with_pane = split_range(400.0, below(true, true, true), METRICS, pane_min, 0.0);
        assert_eq!(open_only.max, 400.0 - METRICS.band_row() - pane_min);
        assert!(with_pane.max < open_only.max);
        assert_eq!(open_only.max - with_pane.max, pane_min);
    }

    // Given: a tab too short for the list's least and what is below
    // When: the range is asked for
    // Then: the list keeps its least (it wins), and the default stays inside the range
    #[test]
    fn a_tab_too_short_keeps_the_list_usable() {
        let pane_min = METRICS.pane_min(false, 0);
        let range = split_range(150.0, below(true, false, true), METRICS, pane_min, 0.0);
        assert_eq!(range.min, LIST_MIN_HEIGHT);
        assert_eq!(range.max, LIST_MIN_HEIGHT);
        assert_eq!(range.default, LIST_MIN_HEIGHT);
    }

    #[test]
    fn a_pane_keeps_four_lines_of_text_under_its_heading() {
        for two_rows in [false, true] {
            for bottom in [0, BOTTOM_LINES] {
                let min = METRICS.pane_min(two_rows, bottom);
                let body = min - METRICS.heading(two_rows);
                assert!(
                    body >= (MIN_BODY_LINES + bottom) as f32 * METRICS.line,
                    "{two_rows} {bottom}: {body}"
                );
                assert!(min >= PANE_MIN_HEIGHT);
            }
        }
    }

    // Given: a column 300 tall
    // When: one, two and many panes share it
    // Then: few share it equally, many keep their least and the column scrolls
    #[test]
    fn panes_share_the_column_and_scroll_past_their_least() {
        let min = 112.0;
        assert_eq!(pane_height(300.0, 1, min), 300.0);
        assert_eq!(pane_height(300.0, 2, min), 150.0);
        assert_eq!(pane_height(300.0, 9, min), min);
    }

    // Given: nine panes of 112 in a column viewed from 200 to 520
    // When: the panes in view are asked for
    // Then: only those that meet the view are returned, and an empty view has none
    #[test]
    fn only_the_panes_that_meet_the_view_are_drawn() {
        assert_eq!(visible_panes(112.0, 9, 200.0, 520.0), 1..5);
        assert_eq!(visible_panes(112.0, 9, 0.0, 112.0), 0..1);
        assert_eq!(visible_panes(112.0, 9, 900.0, 1500.0), 8..9);
        assert_eq!(visible_panes(112.0, 9, 5000.0, 5100.0), 9..9);
        assert_eq!(visible_panes(112.0, 0, 0.0, 100.0), 0..0);
        assert_eq!(visible_panes(112.0, 9, 50.0, 50.0), 0..0);
    }

    #[test]
    fn the_open_text_takes_the_rest_without_panes_and_half_with_them() {
        assert_eq!(open_height(300.0, false, 112.0), 300.0);
        assert_eq!(open_height(300.0, true, 112.0), 150.0);
        // Too short for both: the open text keeps its least, the panes are scrolled to.
        assert_eq!(open_height(200.0, true, 112.0), 112.0);
    }
}
