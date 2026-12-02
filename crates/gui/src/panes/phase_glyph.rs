//! The line glyphs that tell a run's states apart by shape as well as colour: a moon for
//! Idle, a speech bubble for a question and a shield for an approval (both Needs you), a
//! checked circle for Done, a rounded square for Stopped and a triangle for Failed.
//!
//! The figures are the 16-unit drawings of the design mock, painted with [`egui::Painter`]
//! at [`GLYPH_SIZE`] logical points and a stroke of 1.8 units: no font glyph stands in for
//! them, and no SVG is parsed.
use egui::{
    Color32, CornerRadius, Pos2, Rect, Response, Sense, Shape, Stroke, StrokeKind, Ui, WidgetInfo,
    WidgetType, pos2, vec2,
};

use crate::theme::tokens::{ThreadRunPhase, phase_color, phase_hint};

/// Side of the square a glyph is painted in.
pub const GLYPH_SIZE: f32 = 14.0;
/// The side of the drawing's coordinate space.
const UNITS: f32 = 16.0;
/// Stroke width in drawing units, as in the mock.
const STROKE_UNITS: f32 = 1.8;
/// How far a sharp corner is cut back, in drawing units.
const CHAMFER: f32 = 0.45;
/// Points per curve; enough that a 14-point glyph shows no facets.
const CURVE_STEPS: usize = 14;

/// One drawn figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Glyph {
    Moon,
    Bubble,
    Shield,
    Check,
    Square,
    Triangle,
}

impl Glyph {
    /// The glyph a phase is drawn with; `None` where the surface keeps its own mark
    /// (spinner, dot).
    pub const fn of(phase: ThreadRunPhase) -> Option<Self> {
        match phase {
            ThreadRunPhase::Idle => Some(Self::Moon),
            ThreadRunPhase::Question => Some(Self::Bubble),
            ThreadRunPhase::Approval => Some(Self::Shield),
            ThreadRunPhase::Done => Some(Self::Check),
            ThreadRunPhase::Stopped => Some(Self::Square),
            ThreadRunPhase::Error => Some(Self::Triangle),
            ThreadRunPhase::Pending | ThreadRunPhase::Running | ThreadRunPhase::Waiting => None,
        }
    }
}

/// A part of a glyph, in drawing units.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Open(Vec<Pos2>),
    Closed(Vec<Pos2>),
    /// A zero-length round-capped stroke: a dot as wide as the stroke.
    Dot(Pos2),
    Circle {
        center: Pos2,
        radius: f32,
    },
    RoundedSquare {
        rect: Rect,
        radius: f32,
    },
}

/// The figure of `glyph` as the mock draws it.
pub fn parts(glyph: Glyph) -> Vec<Part> {
    match glyph {
        Glyph::Moon => vec![Part::Closed(moon())],
        Glyph::Bubble => vec![
            Part::Closed(vec![
                pos2(2.5, 3.5),
                pos2(13.5, 3.5),
                pos2(13.5, 11.0),
                pos2(8.0, 11.0),
                pos2(5.0, 13.5),
                pos2(5.0, 11.0),
                pos2(2.5, 11.0),
            ]),
            Part::Open(question_mark()),
            Part::Dot(pos2(8.0, 9.4)),
        ],
        Glyph::Shield => {
            let mut outline = vec![pos2(8.0, 1.8), pos2(13.0, 3.6), pos2(13.0, 7.6)];
            outline.extend(cubic(
                pos2(13.0, 7.6),
                pos2(13.0, 10.6),
                pos2(10.8, 12.8),
                pos2(8.0, 14.2),
            ));
            outline.extend(cubic(
                pos2(8.0, 14.2),
                pos2(5.2, 12.8),
                pos2(3.0, 10.6),
                pos2(3.0, 7.6),
            ));
            outline.push(pos2(3.0, 3.6));
            vec![
                Part::Closed(outline),
                Part::Open(vec![pos2(8.0, 5.5), pos2(8.0, 8.5)]),
                Part::Dot(pos2(8.0, 10.5)),
            ]
        }
        Glyph::Check => vec![
            Part::Circle {
                center: pos2(8.0, 8.0),
                radius: 6.0,
            },
            Part::Open(vec![pos2(5.3, 8.2), pos2(7.1, 10.0), pos2(10.7, 6.3)]),
        ],
        Glyph::Square => vec![Part::RoundedSquare {
            rect: Rect::from_min_size(pos2(4.0, 4.0), vec2(8.0, 8.0)),
            radius: 1.5,
        }],
        Glyph::Triangle => vec![
            Part::Closed(vec![pos2(8.0, 2.2), pos2(14.3, 13.0), pos2(1.7, 13.0)]),
            Part::Open(vec![pos2(8.0, 6.5), pos2(8.0, 9.5)]),
            Part::Dot(pos2(8.0, 11.3)),
        ],
    }
}

/// The crescent: a short arc and a long arc between the same two points.
fn moon() -> Vec<Pos2> {
    let tip = pos2(6.4, 3.0);
    let end = pos2(13.0, 9.6);
    let mut points = arc(end, tip, 5.5, false, true);
    // The second arc starts where the first ended and returns to the first point; the closed
    // outline repeats neither.
    points.extend(arc(tip, end, 5.5, true, false).into_iter().skip(1));
    points.pop();
    chamfer_sharp_corners(&points)
}

/// Cuts each corner sharper than 60 degrees by [`CHAMFER`] units on both sides. The painter joins
/// strokes with a miter, which at the crescent's tips throws a spike across the glyph; the mock
/// rounds the join instead.
fn chamfer_sharp_corners(points: &[Pos2]) -> Vec<Pos2> {
    let count = points.len();
    let mut cut = Vec::with_capacity(count);
    for (index, point) in points.iter().enumerate() {
        let before = (points[(index + count - 1) % count] - *point).normalized();
        let after = (points[(index + 1) % count] - *point).normalized();
        if before.dot(after) > 0.5 {
            cut.push(*point + before * CHAMFER);
            cut.push(*point + after * CHAMFER);
        } else {
            cut.push(*point);
        }
    }
    cut
}

/// The hook and stem of the question mark.
fn question_mark() -> Vec<Pos2> {
    let mut points = arc(pos2(6.6, 5.9), pos2(8.6, 7.3), 1.5, true, true);
    points.extend(cubic(
        pos2(8.6, 7.3),
        pos2(8.2, 7.5),
        pos2(8.0, 7.8),
        pos2(8.0, 8.2),
    ));
    points
}

fn cubic(from: Pos2, c1: Pos2, c2: Pos2, to: Pos2) -> Vec<Pos2> {
    (1..=CURVE_STEPS)
        .map(|step| {
            let t = step as f32 / CURVE_STEPS as f32;
            let u = 1.0 - t;
            let weight = |a: f32, b: f32, c: f32, d: f32| {
                u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d
            };
            pos2(
                weight(from.x, c1.x, c2.x, to.x),
                weight(from.y, c1.y, c2.y, to.y),
            )
        })
        .collect()
}

/// An SVG circular arc (`A r r 0 large sweep`) from `from` to `to`, `from` included.
/// `sweep` runs in the direction of increasing angle, clockwise on screen.
fn arc(from: Pos2, to: Pos2, radius: f32, large: bool, sweep: bool) -> Vec<Pos2> {
    let half = (to - from) * 0.5;
    let half_chord = half.length();
    let radius = radius.max(half_chord);
    let offset = (radius * radius - half_chord * half_chord).max(0.0).sqrt();
    let sign = if large == sweep { -1.0 } else { 1.0 };
    let center = from + half + vec2(-half.y, half.x) * (sign * offset / half_chord);
    let start = (from - center).angle();
    let mut span = (to - center).angle() - start;
    if sweep && span < 0.0 {
        span += std::f32::consts::TAU;
    } else if !sweep && span > 0.0 {
        span -= std::f32::consts::TAU;
    }
    (0..=CURVE_STEPS)
        .map(|step| {
            let angle = start + span * step as f32 / CURVE_STEPS as f32;
            center + vec2(angle.cos(), angle.sin()) * radius
        })
        .collect()
}

/// The shapes of `glyph` in `rect`, stroked in `color`.
pub fn shapes(glyph: Glyph, rect: Rect, color: Color32) -> Vec<Shape> {
    let scale = rect.width() / UNITS;
    let width = STROKE_UNITS * scale;
    let stroke = Stroke::new(width, color);
    let map = |point: Pos2| rect.min + point.to_vec2() * scale;
    parts(glyph)
        .into_iter()
        .map(|part| match part {
            Part::Open(points) => Shape::line(points.into_iter().map(map).collect(), stroke),
            Part::Closed(points) => {
                Shape::closed_line(points.into_iter().map(map).collect(), stroke)
            }
            Part::Dot(center) => Shape::circle_filled(map(center), width / 2.0, color),
            Part::Circle { center, radius } => {
                Shape::circle_stroke(map(center), radius * scale, stroke)
            }
            Part::RoundedSquare {
                rect: square,
                radius,
            } => Shape::rect_stroke(
                Rect::from_min_max(map(square.min), map(square.max)),
                CornerRadius::same((radius * scale).round() as u8),
                stroke,
                StrokeKind::Middle,
            ),
        })
        .collect()
}

/// Paints `glyph` centred in a [`GLYPH_SIZE`] square at `rect`'s centre.
pub fn paint(painter: &egui::Painter, rect: Rect, glyph: Glyph, color: Color32) {
    let square = Rect::from_center_size(rect.center(), vec2(GLYPH_SIZE, GLYPH_SIZE));
    painter.extend(shapes(glyph, square, color));
}

/// A glyph of its own size in the layout, painted in `color`; hover only.
pub fn glyph(ui: &mut Ui, glyph: Glyph, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(GLYPH_SIZE, GLYPH_SIZE), Sense::hover());
    if ui.is_rect_visible(rect) {
        paint(ui.painter(), rect, glyph, color);
    }
    response
}

/// The mark of a phase that has a glyph, named and explained by its hover text. `None`
/// when the phase keeps the surface's own mark.
pub fn phase_glyph(ui: &mut Ui, phase: ThreadRunPhase) -> Option<Response> {
    phase_glyph_in(ui, phase, phase_color(phase), None)
}

/// [`phase_glyph`] drawn in `color`, for a mark on a filled surface. The name is registered on
/// the figure itself, so a question and an approval differ without a hover. `beside` is the
/// visible text next to the figure: a hint that only repeats it is not named a second time.
pub fn phase_glyph_in(
    ui: &mut Ui,
    phase: ThreadRunPhase,
    color: Color32,
    beside: Option<&str>,
) -> Option<Response> {
    let shape = Glyph::of(phase)?;
    let response = glyph(ui, shape, color);
    let hint = phase_hint(phase);
    if beside != Some(hint) {
        response.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, hint));
    }
    Some(response.on_hover_text(hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Glyph; 6] = [
        Glyph::Moon,
        Glyph::Bubble,
        Glyph::Shield,
        Glyph::Check,
        Glyph::Square,
        Glyph::Triangle,
    ];

    fn extent(points: &[Pos2]) -> Rect {
        Rect::from_points(points)
    }

    #[test]
    fn every_figure_stays_inside_the_drawing_space() {
        let space = Rect::from_min_max(pos2(0.0, 0.0), pos2(UNITS, UNITS));
        for glyph in ALL {
            for part in parts(glyph) {
                let points = match part {
                    Part::Open(points) | Part::Closed(points) => points,
                    Part::Dot(point) => vec![point],
                    Part::Circle { center, radius } => {
                        vec![center - vec2(radius, radius), center + vec2(radius, radius)]
                    }
                    Part::RoundedSquare { rect, .. } => vec![rect.min, rect.max],
                };
                let bounds = extent(&points);
                assert!(space.contains_rect(bounds), "{glyph:?} {bounds:?}");
            }
        }
    }

    // The arcs are worked out from the SVG endpoint form, so check the points the mock's
    // path data names: the crescent's two tips and the shield's bottom.
    #[test]
    fn arcs_and_curves_end_where_the_mock_path_ends() {
        let moon = moon();
        let near = |tip: Pos2| {
            moon.iter()
                .map(|p| (*p - tip).length())
                .fold(f32::MAX, f32::min)
        };
        // Both tips are cut back by the chamfer, no further.
        assert!(near(pos2(6.4, 3.0)) <= CHAMFER + 1e-3);
        assert!(near(pos2(13.0, 9.6)) <= CHAMFER + 1e-3);
        // The long arc bulges to the lower left of the crescent's tips.
        let bounds = extent(&moon);
        assert!(bounds.min.x < 3.0 && bounds.max.y > 12.0, "{bounds:?}");
        let Part::Closed(shield) = &parts(Glyph::Shield)[0] else {
            panic!("the shield is a closed outline");
        };
        assert!(
            shield
                .iter()
                .any(|p| (*p - pos2(8.0, 14.2)).length() < 1e-3)
        );
        let question = question_mark();
        assert!((question[0] - pos2(6.6, 5.9)).length() < 1e-3);
        assert!((*question.last().unwrap() - pos2(8.0, 8.2)).length() < 1e-3);
    }

    #[test]
    fn the_glyphs_differ_in_form() {
        let figures: std::collections::HashSet<String> = ALL
            .iter()
            .map(|glyph| format!("{:?}", parts(*glyph)))
            .collect();
        assert_eq!(figures.len(), ALL.len());
    }

    #[test]
    fn a_painted_glyph_scales_its_stroke_with_its_size() {
        let color = Color32::RED;
        let small = shapes(
            Glyph::Square,
            Rect::from_min_size(Pos2::ZERO, vec2(16.0, 16.0)),
            color,
        );
        let large = shapes(
            Glyph::Square,
            Rect::from_min_size(Pos2::ZERO, vec2(32.0, 32.0)),
            color,
        );
        let width = |shapes: &[Shape]| match &shapes[0] {
            Shape::Rect(rect) => rect.stroke.width,
            other => panic!("{other:?}"),
        };
        assert_eq!(width(&small), STROKE_UNITS);
        assert_eq!(width(&large), 2.0 * STROKE_UNITS);
    }
}
