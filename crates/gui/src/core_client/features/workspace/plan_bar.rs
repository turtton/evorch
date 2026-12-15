//! The plan progress bar under a thread row's title: a 2 pt track from where the title
//! starts to the row's right inner margin, filled from the left by the completed share.
//!
//! The bar takes no layout space and no input: it is painted into the row that is already
//! laid out, so the row's height, the title's truncation, the selection outline and the
//! controls on the right keep their size and place with or without a plan.

use egui::{CornerRadius, Rect, Ui, pos2};
use workbench_protocol::views::ThreadPlanProgress;

use crate::theme::tokens::palette;

const BAR_HEIGHT: f32 = 2.0;
/// The gap between the bar and the row's bottom edge.
const BAR_BOTTOM_INSET: f32 = 3.0;
/// The unfinished part of the track, as a share of the muted text color.
const TRACK_STRENGTH: f32 = 0.3;

/// Where the track and its filled part go.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct BarRects {
    pub track: Rect,
    pub fill: Rect,
}

/// The rectangles of a row's bar, or `None` when the title leaves no width for it.
/// `row` is the row's content rectangle and `left` where the title starts. The track's width
/// follows the row, never the title's text, so an unfinished plan still reads as a track and
/// not as an underline.
pub(super) fn bar_rects(row: Rect, left: f32, progress: ThreadPlanProgress) -> Option<BarRects> {
    if progress.total == 0 || row.right() <= left {
        return None;
    }
    let bottom = row.bottom() - BAR_BOTTOM_INSET;
    let track = Rect::from_min_max(pos2(left, bottom - BAR_HEIGHT), pos2(row.right(), bottom));
    let share = progress.completed.min(progress.total) as f32 / progress.total as f32;
    let fill = Rect::from_min_size(track.min, egui::vec2(track.width() * share, track.height()));
    Some(BarRects { track, fill })
}

/// Paints the bar into the row `ui` is laying out, from the current cursor: call it after the
/// row's leading part and before the title. Clipped by the row's own clip rectangle.
pub(super) fn paint(ui: &Ui, progress: ThreadPlanProgress) {
    let Some(rects) = bar_rects(ui.max_rect(), ui.cursor().left(), progress) else {
        return;
    };
    if !ui.is_rect_visible(rects.track) {
        return;
    }
    let colors = palette();
    let radius = CornerRadius::same((BAR_HEIGHT / 2.0) as u8);
    let painter = ui.painter();
    painter.rect_filled(
        rects.track,
        radius,
        colors.TEXT_MUTED.gamma_multiply(TRACK_STRENGTH),
    );
    if rects.fill.width() > 0.0 {
        painter.rect_filled(rects.fill, radius, colors.SUCCESS);
    }
}

/// The count shown in the title's hover.
pub(super) fn hover_text(progress: ThreadPlanProgress) -> String {
    format!("Plan: {}/{}", progress.completed, progress.total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(completed: u32, total: u32) -> ThreadPlanProgress {
        ThreadPlanProgress { completed, total }
    }

    fn row(width: f32) -> Rect {
        Rect::from_min_size(pos2(10.0, 100.0), egui::vec2(width, 28.0))
    }

    #[test]
    fn the_track_spans_from_the_title_start_to_the_row_edge_inside_the_row() {
        for width in [220.0, 340.0] {
            let row = row(width);
            let rects = bar_rects(row, 50.0, progress(3, 7)).unwrap();
            assert_eq!(rects.track.left(), 50.0);
            assert_eq!(rects.track.right(), row.right());
            assert_eq!(rects.track.height(), BAR_HEIGHT);
            assert_eq!(rects.track.bottom(), row.bottom() - BAR_BOTTOM_INSET);
            assert!(row.contains_rect(rects.track));
        }
    }

    #[test]
    fn the_fill_follows_the_completed_share_of_the_track() {
        let row = row(300.0);
        let track_width = row.right() - 50.0;
        let half = bar_rects(row, 50.0, progress(1, 2)).unwrap();
        assert_eq!(half.fill.min, half.track.min);
        assert_eq!(half.fill.width(), track_width / 2.0);
        let all = bar_rects(row, 50.0, progress(4, 4)).unwrap();
        assert_eq!(all.fill, all.track);
    }

    #[test]
    fn nothing_completed_still_shows_the_track_without_a_fill() {
        let rects = bar_rects(row(300.0), 50.0, progress(0, 5)).unwrap();
        assert!(rects.track.width() > 0.0);
        assert_eq!(rects.fill.width(), 0.0);
    }

    #[test]
    fn no_room_or_no_tasks_draws_nothing() {
        let row = row(220.0);
        assert!(bar_rects(row, row.right(), progress(1, 3)).is_none());
        assert!(bar_rects(row, row.right() + 5.0, progress(1, 3)).is_none());
        assert!(bar_rects(row, 50.0, progress(0, 0)).is_none());
    }

    #[test]
    fn the_hover_names_the_two_counts() {
        assert_eq!(hover_text(progress(3, 7)), "Plan: 3/7");
    }
}

#[cfg(test)]
mod row_tests {
    use egui_kittest::kittest::Queryable;
    use workbench_protocol::{
        ids::{ProjectId, ThreadId},
        views::{ProjectSummary, ThreadState, ThreadSummary},
        wire::{Revision, UnixMillis},
    };

    use super::ThreadPlanProgress;
    use crate::core_client::cache::Cache;
    use crate::core_client::features::{
        DataInbox, Feature, FeatureContext, FeatureFrame, FeatureId, FeatureView, Selection,
        workspace::WorkspaceFeature,
    };

    const LONG_TITLE: &str = "Investigate why the nightly storage compaction job stalls";

    struct Screen {
        feature: WorkspaceFeature,
        cache: Cache,
        selection: Selection,
        frame: FeatureFrame,
        data: DataInbox,
    }

    fn draw(ui: &mut egui::Ui, screen: &mut Screen) {
        let Screen {
            feature,
            cache,
            selection,
            frame,
            data,
        } = screen;
        let mut ctx = FeatureContext {
            feature: FeatureId::Workspace,
            view: FeatureView {
                reads_held: false,
                connected: true,
                capabilities: &[],
                cache,
                selection,
            },
            frame,
            data,
        };
        feature.render_selector(ui, &mut ctx);
    }

    fn thread(id: &str, title: &str, plan: Option<(u32, u32)>) -> ThreadSummary {
        ThreadSummary {
            archived: false,
            pinned: false,
            tree: None,
            id: ThreadId::new(id).unwrap(),
            project: ProjectId::new("p").unwrap(),
            title: title.into(),
            state: ThreadState::Idle,
            lead_thread: None,
            branch_origin: None,
            lane: false,
            lane_delivery_scan_stalled: false,
            plan_progress: plan.map(|(completed, total)| ThreadPlanProgress { completed, total }),
            reminders: None,
            revision: Revision(1),
            updated_at: UnixMillis(1),
        }
    }

    /// A sidebar `width` points wide listing two threads: the first with `plan`, a long title
    /// and the actions of an ordinary row, the second right below it.
    fn sidebar(width: f32, plan: Option<(u32, u32)>) -> egui_kittest::Harness<'static, Screen> {
        let mut cache = Cache::default();
        cache.projects.insert(
            "p".into(),
            ProjectSummary {
                id: ProjectId::new("p").unwrap(),
                display_name: "evorch".into(),
                thread_count: 0,
                revision: Revision(1),
            },
        );
        cache
            .threads
            .insert("t1".into(), thread("t1", LONG_TITLE, plan));
        cache
            .threads
            .insert("t2".into(), thread("t2", "Second thread", None));
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(width, 480.0))
            .build_ui_state(
                draw,
                Screen {
                    feature: WorkspaceFeature::default(),
                    cache,
                    selection: Selection {
                        project: Some(ProjectId::new("p").unwrap()),
                        thread: None,
                    },
                    frame: FeatureFrame::default(),
                    data: DataInbox::default(),
                },
            );
        harness.run();
        harness
    }

    fn rect_of(harness: &egui_kittest::Harness<'_, Screen>, label: &str) -> egui::Rect {
        harness.get_by_label(label).rect()
    }

    // Given: a sidebar 220 and 340 points wide with a long title
    // When: the thread gains a plan
    // Then: the title, the next row and the row's controls keep their rectangles, and the
    //       hover names the two counts
    #[test]
    fn a_plan_does_not_move_anything_in_a_narrow_sidebar_and_hover_shows_the_counts() {
        for width in [220.0, 340.0] {
            let without = sidebar(width, None);
            let mut with = sidebar(width, Some((3, 7)));
            assert_eq!(
                rect_of(&without, LONG_TITLE),
                rect_of(&with, LONG_TITLE),
                "width {width}"
            );
            assert_eq!(
                rect_of(&without, "Second thread"),
                rect_of(&with, "Second thread"),
                "width {width}"
            );
            assert!(
                with.query_by_label_contains("Plan: 3/7").is_none(),
                "no tooltip before hovering"
            );
            with.get_by_label(LONG_TITLE).hover();
            with.run();
            assert!(
                with.query_by_label_contains("Plan: 3/7").is_some(),
                "width {width}"
            );
        }
    }

    // Given: a thread without a plan
    // When: its title is hovered
    // Then: no plan count is shown
    #[test]
    fn a_thread_without_a_plan_shows_no_count() {
        let mut harness = sidebar(340.0, None);
        harness.get_by_label(LONG_TITLE).hover();
        harness.run();
        assert!(harness.query_by_label_contains("thread ID: t1").is_some());
        assert!(harness.query_by_label_contains("Plan:").is_none());
    }

    // Given: a thread with a plan
    // When: the plan is cleared in the cache and the sidebar is drawn again
    // Then: the count is gone from the hover
    #[test]
    fn clearing_the_plan_removes_the_count() {
        let mut harness = sidebar(340.0, Some((3, 7)));
        harness
            .state_mut()
            .cache
            .threads
            .insert("t1".into(), thread("t1", LONG_TITLE, None));
        harness.run();
        harness.get_by_label(LONG_TITLE).hover();
        harness.run();
        assert!(harness.query_by_label_contains("Plan:").is_none());
    }
}
