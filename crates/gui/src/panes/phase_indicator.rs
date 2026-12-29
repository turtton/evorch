use crate::theme::tokens::ThreadRunPhase;
use egui::Ui;

use super::phase_glyph;
use crate::theme::tokens::{
    FONT_BADGE, FONT_SMALL, SP_1, palette, phase_color, phase_hint, phase_label,
};
use crate::theme::widgets::{badge, state_badge_frame};

/// What the mark of a thread that has no run yet says on hover.
pub const NO_RUN_HINT: &str = "New — nothing has run yet";

/// The small mark of a phase: the spinner while it runs, the phase's glyph where it has
/// one, and a plain dot otherwise (Pending, any other wait, no run yet).
pub fn phase_circle(ui: &mut Ui, phase: Option<ThreadRunPhase>) {
    let response = match phase {
        Some(ThreadRunPhase::Running) => {
            crate::theme::widgets::spinner_with(ui, FONT_SMALL, Some(palette().RUNNING))
        }
        Some(phase) => {
            if phase_glyph::phase_glyph(ui, phase).is_some() {
                return;
            }
            crate::theme::widgets::status_dot(ui, phase_color(phase))
        }
        None => crate::theme::widgets::status_dot(ui, palette().TEXT_MUTED),
    };
    response.on_hover_text(phase.map_or(NO_RUN_HINT, phase_hint));
}

pub fn phase_indicator_with_ack(ui: &mut Ui, phase: ThreadRunPhase, unread: bool) {
    let label = phase_label(phase);
    ui.horizontal(|ui| match phase {
        ThreadRunPhase::Running => phase_circle(ui, Some(phase)),
        ThreadRunPhase::Pending => {
            badge(ui, label, phase_color(phase), palette().SURFACE_RAISED);
        }
        ThreadRunPhase::Stopped
        | ThreadRunPhase::Waiting
        | ThreadRunPhase::Idle
        | ThreadRunPhase::Question
        | ThreadRunPhase::Approval
        | ThreadRunPhase::Done
        | ThreadRunPhase::Error => {
            let accent = phase_color(phase);
            // Reading the tab does not answer the question or the approval, so a run that
            // needs the user keeps its filled badge whatever was acknowledged. Idle, Done and
            // Stopped are outlines read or not: the dock's unread dot carries that.
            let outline_only = matches!(
                phase,
                ThreadRunPhase::Idle | ThreadRunPhase::Done | ThreadRunPhase::Stopped
            );
            let filled = phase.needs_user() || (unread && !outline_only);
            let ink = if filled { palette().CANVAS } else { accent };
            state_badge_frame(accent, filled).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SP_1;
                    let hint = phase_hint(phase);
                    phase_glyph::phase_glyph_in(ui, phase, ink, Some(label));
                    ui.label(egui::RichText::new(label).size(FONT_BADGE).color(ink))
                        .on_hover_text(hint);
                });
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use egui::epaint::{ColorMode, Shape};
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    use super::*;
    use crate::panes::phase_glyph::{self, Glyph};
    use crate::theme::style::{ThemePreset, install_preset};
    use crate::theme::tokens::{
        APPROVAL_HINT, IDLE_HINT, QUESTION_HINT, STOPPED_HINT, ThreadRunPhase,
    };

    const PRESETS: [ThemePreset; 3] = [
        ThemePreset::Graphite,
        ThemePreset::TokyoNight,
        ThemePreset::CatppuccinMocha,
    ];

    const PHASES: [ThreadRunPhase; 9] = [
        ThreadRunPhase::Pending,
        ThreadRunPhase::Running,
        ThreadRunPhase::Waiting,
        ThreadRunPhase::Idle,
        ThreadRunPhase::Question,
        ThreadRunPhase::Approval,
        ThreadRunPhase::Done,
        ThreadRunPhase::Error,
        ThreadRunPhase::Stopped,
    ];

    fn badge_harness(preset: ThemePreset, phase: ThreadRunPhase, unread: bool) -> Harness<'static> {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .build_ui(move |ui| {
                install_preset(ui.ctx(), preset);
                phase_indicator_with_ack(ui, phase, unread);
            });
        // Animated widgets never settle; advance a bounded number of frames.
        harness.run_steps(2);
        harness
    }

    fn circle_harness(preset: ThemePreset, phase: Option<ThreadRunPhase>) -> Harness<'static> {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .build_ui(move |ui| {
                install_preset(ui.ctx(), preset);
                ui.horizontal(|ui| phase_circle(ui, phase));
            });
        harness.run_steps(2);
        harness
    }

    fn shapes<'a>(harness: &'a Harness<'_>) -> Vec<&'a Shape> {
        harness
            .output()
            .shapes
            .iter()
            .map(|clipped| &clipped.shape)
            .collect()
    }

    fn solid(mode: &ColorMode, color: egui::Color32) -> bool {
        matches!(mode, ColorMode::Solid(c) if *c == color)
    }

    /// How many of the shapes are drawn in `color` as a line, circle or outline.
    fn inked(harness: &Harness<'_>, color: egui::Color32) -> usize {
        shapes(harness)
            .into_iter()
            .filter(|shape| match shape {
                Shape::Path(path) => solid(&path.stroke.color, color),
                Shape::Circle(circle) => circle.stroke.color == color || circle.fill == color,
                Shape::Rect(rect) => {
                    rect.stroke.color == color
                        && rect.fill == egui::Color32::TRANSPARENT
                        && rect.rect.width() <= phase_glyph::GLYPH_SIZE
                }
                _ => false,
            })
            .count()
    }

    fn spinner_count(harness: &Harness<'_>) -> usize {
        shapes(harness)
            .into_iter()
            .filter(|shape| {
                matches!(shape, Shape::Path(path)
                    if !path.closed && solid(&path.stroke.color, palette().RUNNING))
            })
            .count()
    }

    fn filled(harness: &Harness<'_>, color: egui::Color32) -> bool {
        shapes(harness)
            .into_iter()
            .any(|shape| matches!(shape, Shape::Rect(rect) if rect.fill == color))
    }

    /// A shape's kind and size, so two glyphs of one colour can be compared by form.
    fn form(harness: &Harness<'_>, color: egui::Color32) -> Vec<String> {
        shapes(harness)
            .into_iter()
            .filter_map(|shape| match shape {
                Shape::Path(path) if solid(&path.stroke.color, color) => Some(format!(
                    "path closed={} points={}",
                    path.closed,
                    path.points.len()
                )),
                Shape::Circle(circle) if circle.stroke.color == color || circle.fill == color => {
                    Some(format!("circle filled={}", circle.fill == color))
                }
                Shape::Rect(rect)
                    if rect.stroke.color == color
                        && rect.fill == egui::Color32::TRANSPARENT
                        && rect.rect.width() <= phase_glyph::GLYPH_SIZE =>
                {
                    Some("rounded square".to_owned())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn phase_indicator_running_shows_spinner_without_badge() {
        // Given / When
        let harness = badge_harness(ThemePreset::Graphite, ThreadRunPhase::Running, false);
        // Then: only the spinner itself carries the name, as no text badge is drawn
        assert!(
            harness
                .query_all_by_label("Running")
                .all(|node| node.accesskit_node().role() == egui::Role::ProgressIndicator)
        );
        assert_eq!(spinner_count(&harness), 1);
        assert!(!filled(&harness, palette().SURFACE_RAISED));
    }

    // Given: each phase in both palettes, unread
    // When: its tab badge is drawn
    // Then: it carries its label, its colour and the figure of its glyph (a spinner for
    //       Running, none for Pending and a plain Waiting); Needs you, Waiting and Failed are
    //       a fill of the phase's colour, Idle, Done and Stopped an outline
    #[test]
    fn badges_draw_their_label_colour_and_glyph() {
        for preset in PRESETS {
            for phase in PHASES.into_iter().filter(|p| *p != ThreadRunPhase::Running) {
                let harness = badge_harness(preset, phase, true);
                let tag = format!("{preset:?} {phase:?}");
                harness.get_by_label(phase_label(phase));
                assert_eq!(spinner_count(&harness), 0, "{tag} shows no spinner");
                let expected = Glyph::of(phase).map_or(0, |glyph| phase_glyph::parts(glyph).len());
                match phase {
                    ThreadRunPhase::Pending => {
                        assert!(filled(&harness, palette().SURFACE_RAISED), "{tag} fill");
                    }
                    // Idle, Done and Stopped are outlines even unread: the dock's dot says so.
                    ThreadRunPhase::Idle | ThreadRunPhase::Done | ThreadRunPhase::Stopped => {
                        assert!(
                            !filled(&harness, phase_color(phase)),
                            "{tag} stays an outline"
                        );
                        assert_eq!(inked(&harness, phase_color(phase)), expected, "{tag} glyph");
                    }
                    _ => {
                        assert!(filled(&harness, phase_color(phase)), "{tag} badge fill");
                        assert_eq!(inked(&harness, palette().CANVAS), expected, "{tag} glyph");
                    }
                }
            }
        }
    }

    // Given: a run read already, in both palettes
    // When: its badge is drawn
    // Then: the outline carries the glyph in the phase's own colour with no fill, except a
    //       run that needs the user, which stays filled whatever was acknowledged
    #[test]
    fn a_read_badge_is_an_outline_but_needs_you_stays_filled() {
        for preset in PRESETS {
            for phase in [
                ThreadRunPhase::Idle,
                ThreadRunPhase::Done,
                ThreadRunPhase::Stopped,
                ThreadRunPhase::Error,
                ThreadRunPhase::Question,
                ThreadRunPhase::Approval,
            ] {
                let harness = badge_harness(preset, phase, false);
                let tag = format!("{preset:?} {phase:?}");
                let expected = phase_glyph::parts(Glyph::of(phase).unwrap()).len();
                if phase.needs_user() {
                    assert!(filled(&harness, phase_color(phase)), "{tag} stays filled");
                    assert_eq!(inked(&harness, palette().CANVAS), expected, "{tag}");
                } else {
                    assert!(!filled(&harness, phase_color(phase)), "{tag} outline only");
                    assert_eq!(inked(&harness, phase_color(phase)), expected, "{tag}");
                }
            }
        }
    }

    // Given: the three phases drawn in the warning colour, and Done and Pending
    // When: their small marks are drawn in both palettes
    // Then: the bubble, the shield and the rounded square differ in form, and Done's outlined
    //       circle is not Pending's filled dot
    #[test]
    fn same_coloured_marks_differ_in_form() {
        for preset in PRESETS {
            let forms: Vec<Vec<String>> = [
                ThreadRunPhase::Question,
                ThreadRunPhase::Approval,
                ThreadRunPhase::Stopped,
            ]
            .into_iter()
            .map(|phase| {
                let harness = circle_harness(preset, Some(phase));
                form(&harness, palette().WARNING_FG)
            })
            .collect();
            for (index, form) in forms.iter().enumerate() {
                assert!(!form.is_empty(), "{preset:?} {index} draws a glyph");
                for other in &forms[index + 1..] {
                    assert_ne!(form, other, "{preset:?}");
                }
            }
            let done = circle_harness(preset, Some(ThreadRunPhase::Done));
            let pending = circle_harness(preset, Some(ThreadRunPhase::Pending));
            let circle = |harness: &Harness<'_>, color| {
                shapes(harness).into_iter().any(|shape| {
                    matches!(shape,
                    Shape::Circle(circle) if circle.fill == color)
                })
            };
            assert!(
                !circle(&done, palette().SUCCESS),
                "Done is an outline, not a dot"
            );
            assert!(
                circle(&pending, palette().TEXT_MUTED),
                "Pending is a filled dot"
            );
        }
    }

    // Given: a thread with no run, a Pending run and a Waiting run with no reason
    // When: their small marks are drawn
    // Then: each keeps the plain dot of its surface and draws no glyph; Running its spinner
    #[test]
    fn marks_without_a_glyph_keep_their_dot_or_spinner() {
        for phase in [
            None,
            Some(ThreadRunPhase::Pending),
            Some(ThreadRunPhase::Waiting),
        ] {
            let harness = circle_harness(ThemePreset::Graphite, phase);
            let color = match phase {
                Some(ThreadRunPhase::Waiting) => palette().WAITING,
                _ => palette().TEXT_MUTED,
            };
            assert_eq!(spinner_count(&harness), 0);
            assert_eq!(inked(&harness, color), 1, "{phase:?}: one filled dot");
        }
        let running = circle_harness(ThemePreset::Graphite, Some(ThreadRunPhase::Running));
        assert_eq!(spinner_count(&running), 1);
    }

    // Given: the marks that carry a glyph
    // When: each is hovered
    // Then: it is named and explained by its hint (a question and an approval differ), and
    //       Stopped keeps telling how to resume
    #[test]
    fn a_glyph_mark_is_named_by_its_hint() {
        for (phase, hint) in [
            (ThreadRunPhase::Idle, IDLE_HINT),
            (ThreadRunPhase::Question, QUESTION_HINT),
            (ThreadRunPhase::Approval, APPROVAL_HINT),
            (ThreadRunPhase::Stopped, STOPPED_HINT),
        ] {
            let mut harness = circle_harness(ThemePreset::Graphite, Some(phase));
            harness.get_by_label(hint).hover();
            harness.run_steps(5);
            assert_eq!(
                harness.query_all_by_label(hint).count(),
                2,
                "{phase:?}: mark and tooltip"
            );
        }
        assert_ne!(QUESTION_HINT, APPROVAL_HINT);
    }

    // Given: a stopped run / When: its badge is hovered
    // Then: the hover says how to resume, since no banner does; a question and an approval
    //       say what they wait for, and the other phases keep their plain label
    // Given: the badges of a question and of an approval, both labelled "Needs you"
    // When: nothing is hovered
    // Then: each figure is named by its own words, so the two differ for a screen reader
    #[test]
    fn the_question_and_the_approval_badge_are_named_apart_without_a_hover() {
        for preset in PRESETS {
            for (phase, own, other) in [
                (ThreadRunPhase::Question, QUESTION_HINT, APPROVAL_HINT),
                (ThreadRunPhase::Approval, APPROVAL_HINT, QUESTION_HINT),
            ] {
                for unread in [false, true] {
                    let harness = badge_harness(preset, phase, unread);
                    harness.get_by_label("Needs you");
                    assert_eq!(harness.query_all_by_label(own).count(), 1, "{phase:?}");
                    assert_eq!(harness.query_all_by_label(other).count(), 0, "{phase:?}");
                }
            }
        }
    }

    #[test]
    fn badge_hover_explains_the_state() {
        for (phase, hint) in [
            (ThreadRunPhase::Stopped, STOPPED_HINT),
            (ThreadRunPhase::Question, QUESTION_HINT),
            (ThreadRunPhase::Approval, APPROVAL_HINT),
            (ThreadRunPhase::Idle, IDLE_HINT),
        ] {
            let mut badge = badge_harness(ThemePreset::Graphite, phase, true);
            badge.get_by_label(phase_label(phase)).hover();
            badge.run_steps(5);
            // The figure carries the name, and the hover tooltip repeats it.
            assert_eq!(badge.query_all_by_label(hint).count(), 2, "{phase:?}");
        }
        for phase in [
            ThreadRunPhase::Pending,
            ThreadRunPhase::Running,
            ThreadRunPhase::Waiting,
            ThreadRunPhase::Done,
            ThreadRunPhase::Error,
        ] {
            assert_eq!(phase_hint(phase), phase_label(phase));
        }
    }
}
