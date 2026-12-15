//! A scroll area that follows the end of its content shows the end in the frame the content
//! changed, not one frame later.
//!
//! `ScrollArea::stick_to_bottom` takes the new end only after the content is laid out: the
//! pass that grew the content was laid out at the old offset, so its newest line is out of
//! view, and the pass that shrank it leaves a gap below the last line. Until now the next
//! frame (the next repaint) corrected it; here the pass is laid out again at once.
use egui::{ScrollArea, Ui, scroll_area::ScrollAreaOutput};

/// What a pass of a followed scroll area found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Settle {
    /// Laid out where it is held: nothing to do.
    Kept,
    /// Laid out elsewhere, and this pass is discarded and drawn again.
    Rerun,
    /// Laid out elsewhere and egui cannot draw another pass: this one is shown, and the next
    /// frame is asked for at once.
    NextFrame,
}

/// Tells whether the pass `out` is laid out where an area held to its end now stands.
/// `laid_out_at` is the offset the pass was laid out at (the `viewport.min.y` it was given).
pub(super) fn settle<R>(ui: &Ui, out: &ScrollAreaOutput<R>, laid_out_at: f32) -> Settle {
    let ppp = ui.pixels_per_point();
    let max = (out.content_size.y - out.inner_rect.height()).max(0.0);
    let next = out.state.unclamped_offset().y;
    let held_to_end = next + 0.5 / ppp >= max;
    // Where the content starts on the screen, in pixels: what differs between two offsets only
    // when something moves.
    let px = |offset: f32| ((out.inner_rect.min.y - offset) * ppp).round();
    // At a deep, fractional-DPR Web offset a re-layout can move the rounded end back and
    // forth by a pixel. Treat that as settled so retries cannot keep the browser painting.
    let web = super::web_shell::is_web(ui.ctx());
    let tolerance = if web { 1.0 } else { 0.0 };
    if !held_to_end || (px(laid_out_at) - px(next)).abs() <= tolerance {
        return Settle::Kept;
    }
    ui.ctx().request_discard("show the end of a followed area");
    if ui.ctx().will_discard() {
        Settle::Rerun
    } else {
        if web {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_nanos(1));
        } else {
            ui.ctx().request_repaint();
        }
        Settle::NextFrame
    }
}

/// `area.show(ui, add)` that [`settle`]s the pass.
pub(super) fn show<R>(
    ui: &mut Ui,
    area: ScrollArea,
    add: impl FnOnce(&mut Ui) -> R,
) -> ScrollAreaOutput<R> {
    let mut laid_out_at = 0.0;
    let out = area.show_viewport(ui, |ui, viewport| {
        laid_out_at = viewport.min.y;
        add(ui)
    });
    settle(ui, &out, laid_out_at);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::web_shell::{Layout, WebShell};
    use std::cell::Cell;
    use std::num::NonZeroUsize;

    const VIEW: f32 = 100.0;

    struct Frame {
        passes: usize,
        /// Where the content starts on the screen in the last pass, and where it must start for
        /// the end to be in view, both in pixels.
        shown: f32,
        held: f32,
        repaint_now: bool,
    }

    /// One frame of a followed area with `rows` lines. `follow` false leaves the area at the
    /// top, as one a person scrolled away from the end is.
    fn frame(
        ctx: &egui::Context,
        web: Option<&mut WebShell>,
        rows: &Cell<usize>,
        follow: bool,
    ) -> Frame {
        let ppp = ctx.pixels_per_point();
        let mut passes = 0;
        let mut shown = 0.0;
        let mut held = 0.0;
        let mut web = web;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 300.0),
                )),
                ..Default::default()
            },
            |ui| {
                if let Some(web) = web.as_deref_mut() {
                    web.begin_frame(ui.ctx(), Layout::Compact);
                }
                passes += 1;
                let mut origin = 0.0;
                let mut area = ScrollArea::vertical()
                    .id_salt("followed")
                    .max_height(VIEW)
                    .min_scrolled_height(VIEW)
                    .auto_shrink([false, false])
                    .stick_to_bottom(follow);
                if !follow {
                    area = area.vertical_scroll_offset(0.0);
                }
                let out = show(ui, area, |ui| {
                    origin = ui.cursor().min.y;
                    for n in 0..rows.get() {
                        ui.label(format!("line {n}"));
                    }
                });
                let max = (out.content_size.y - out.inner_rect.height()).max(0.0);
                shown = (origin * ppp).round();
                held = ((out.inner_rect.min.y - max) * ppp).round();
            },
        );
        output.textures_delta.clear();
        let root = &output.viewport_output[&egui::ViewportId::ROOT];
        Frame {
            passes,
            shown,
            held,
            repaint_now: root.repaint_delay.is_zero(),
        }
    }

    /// Frames until a frame takes one pass: the area has taken its end.
    fn settled(ctx: &egui::Context, mut web: Option<&mut WebShell>, rows: &Cell<usize>) {
        for _ in 0..8 {
            if frame(ctx, web.as_deref_mut(), rows, true).passes == 1 {
                return;
            }
        }
        panic!("the area never took one pass");
    }

    // Given: a followed area at its end, for each pixel ratio
    // When: its content grows, shrinks, shrinks below the view, or is cleared
    // Then: the frame that changed it is laid out again once, and shows the end
    #[test]
    fn a_followed_area_shows_its_end_in_the_frame_that_changed_it() {
        for ppp in [1.0, 1.25, 1.5] {
            for (from, to) in [(20, 25), (30, 12), (20, 2), (20, 0)] {
                let ctx = egui::Context::default();
                ctx.set_pixels_per_point(ppp);
                let rows = Cell::new(from);
                settled(&ctx, None, &rows);
                rows.set(to);
                let frame = frame(&ctx, None, &rows, true);
                assert_eq!(frame.passes, 2, "ppp {ppp}: {from} -> {to} rows");
                assert_eq!(frame.shown, frame.held, "ppp {ppp}: {from} -> {to} rows");
            }
        }
    }

    // Given: a followed area at its end
    // When: nothing changes, or the area is not held to the end
    // Then: the frame takes one pass
    #[test]
    fn a_frame_that_changes_nothing_takes_one_pass() {
        let ctx = egui::Context::default();
        let rows = Cell::new(20);
        settled(&ctx, None, &rows);
        assert_eq!(frame(&ctx, None, &rows, true).passes, 1);

        let above = egui::Context::default();
        let rows = Cell::new(20);
        frame(&above, None, &rows, false);
        rows.set(25);
        assert_eq!(frame(&above, None, &rows, false).passes, 1);
    }

    #[test]
    fn a_followed_web_area_shows_growth_and_shrinkage_in_the_same_frame() {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.6);
        let mut web = WebShell::default();
        let rows = Cell::new(20);
        settled(&ctx, Some(&mut web), &rows);
        for to in [25, 8, 0] {
            rows.set(to);
            let changed = frame(&ctx, Some(&mut web), &rows, true);
            assert_eq!(changed.passes, 2, "at {to} rows");
            assert_eq!(changed.shown, changed.held, "at {to} rows");
        }
    }

    #[test]
    fn the_followed_web_area_does_not_retry_for_one_physical_pixel() {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.6);
        let mut web = WebShell::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            web.begin_frame(ui.ctx(), Layout::Compact);
            let out = ScrollArea::vertical()
                .max_height(VIEW)
                .stick_to_bottom(true)
                .show(ui, |ui| ui.add_space(67_000.0));
            let next = out.state.unclamped_offset().y;
            assert!(next > 50_000.0, "the area did not reach the distant end");
            let pixel = 1.0 / ui.pixels_per_point();
            for sign in [-1.0, 1.0] {
                assert_eq!(settle(ui, &out, next + sign * pixel), Settle::Kept);
            }
            let expected = if ui.ctx().current_pass_index() == 0 {
                Settle::Rerun
            } else {
                Settle::NextFrame
            };
            assert_eq!(settle(ui, &out, next + 3.0 * pixel), expected);
        });
        output.textures_delta.clear();
        assert_eq!(output.platform_output.num_completed_passes, 2);
    }

    // Given: egui may draw one pass only
    // When: the content grows
    // Then: that pass is shown, the next frame is asked for at once, and it shows the end
    #[test]
    fn without_a_second_pass_the_next_frame_is_asked_for() {
        let ctx = egui::Context::default();
        ctx.options_mut(|options| options.max_passes = NonZeroUsize::new(1).unwrap());
        let rows = Cell::new(20);
        for _ in 0..4 {
            frame(&ctx, None, &rows, true);
        }
        rows.set(25);
        let grown = frame(&ctx, None, &rows, true);
        assert_eq!(grown.passes, 1);
        assert_ne!(
            grown.shown, grown.held,
            "the shown pass is not at the end yet"
        );
        assert!(grown.repaint_now, "the next frame is asked for at once");
        let next = frame(&ctx, None, &rows, true);
        assert_eq!(next.shown, next.held, "the next frame shows the end");
    }
}
