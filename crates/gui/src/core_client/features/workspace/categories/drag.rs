//! Dragging projects and categories in the sidebar: where a drop would land, and what is drawn
//! while it is held.
//!
//! The rows record the places a drop can take (`Slots`) as they are drawn; the pointer's height
//! picks the nearest one. A drop that would leave the layout as it is has no place, so nothing
//! is drawn for it and releasing there does nothing.
use super::model::{CatPlace, DragItem, Drop, Layout, Place};
use crate::panes::category_widgets::{paint_category_line, paint_project_line};
use crate::theme::tokens::{FONT_SMALL, palette};
use egui::{Area, Context, Id, Order, Rect, Ui, vec2};

/// How far past the list a drop still counts, to the sides, above and below.
const REACH: f32 = 40.0;

/// What marks a place while it is the pick.
#[derive(Debug, Clone, PartialEq)]
pub enum Mark {
    /// A thin line between projects, with a name on it where the place is the Uncategorized.
    Line {
        y: f32,
        x: (f32, f32),
        label: Option<&'static str>,
    },
    /// A thick line between categories.
    Thick { y: f32, x: (f32, f32) },
    /// A folded heading or an empty row the project would go into.
    Into(Rect),
}

impl Mark {
    /// Whether the mark can be seen in `viewport`; a place that cannot be seen is not offered.
    fn shows_in(&self, viewport: Rect) -> bool {
        let rows = viewport.y_range().expand(0.5);
        match self {
            Mark::Line { y, .. } | Mark::Thick { y, .. } => rows.contains(*y),
            Mark::Into(rect) => viewport.intersects(*rect),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    /// The height the pointer is compared with.
    pub y: f32,
    pub mark: Mark,
    pub drop: Drop,
}

/// The places of this frame.
#[derive(Debug, Default)]
pub struct Slots {
    projects: Vec<Slot>,
    categories: Vec<Slot>,
}

impl Slots {
    pub fn clear(&mut self) {
        self.projects.clear();
        self.categories.clear();
    }

    pub fn project(&mut self, y: f32, mark: Mark, place: Place) {
        self.projects.push(Slot {
            y,
            mark,
            drop: Drop::Project(place),
        });
    }

    pub fn category(&mut self, y: f32, mark: Mark, place: CatPlace) {
        self.categories.push(Slot {
            y,
            mark,
            drop: Drop::Category(place),
        });
    }

    /// The place nearest to `y` for `item` among those whose mark shows in `viewport`, unless
    /// dropping there changes nothing in `layout`.
    pub fn pick(&self, item: &DragItem, layout: &Layout, y: f32, viewport: Rect) -> Option<&Slot> {
        let slots = match item {
            DragItem::Project(_) => &self.projects,
            DragItem::Category(_) => &self.categories,
        };
        let nearest = slots
            .iter()
            .filter(|slot| slot.mark.shows_in(viewport))
            .min_by(|a, b| (a.y - y).abs().total_cmp(&(b.y - y).abs()))?;
        (layout.dropped(item, &nearest.drop) != *layout).then_some(nearest)
    }
}

/// What the held item is called, and what it carries along.
pub struct Ghost {
    pub name: String,
    pub note: Option<String>,
}

/// The item being dragged, when there is one.
pub fn held(ctx: &Context) -> Option<DragItem> {
    egui::DragAndDrop::payload::<DragItem>(ctx).map(|item| (*item).clone())
}

/// How a held item ended up this frame.
pub enum Outcome {
    /// Still held, or nothing is.
    Held,
    /// Released over `drop`.
    Dropped(DragItem, Drop),
    /// Released with nowhere to go, or outside the list.
    Cancelled,
}

/// Draws what the held item would do and says whether it was released. `viewport` is the part of
/// the list that shows. Call it once the whole list is drawn.
pub fn drive(
    ui: &Ui,
    slots: &Slots,
    layout: Option<&Layout>,
    viewport: Rect,
    ghost: impl FnOnce(&DragItem) -> Ghost,
) -> Outcome {
    let ctx = ui.ctx();
    let Some(item) = held(ctx) else {
        return Outcome::Held;
    };
    let Some(pointer) = ctx.pointer_latest_pos() else {
        return Outcome::Held;
    };
    let reach = Rect::from_min_max(
        viewport.min - vec2(REACH, REACH),
        viewport.max + vec2(REACH, REACH),
    );
    let pick = layout
        .filter(|_| reach.contains(pointer))
        .and_then(|layout| slots.pick(&item, layout, pointer.y, viewport))
        .cloned();
    if ctx.input(|input| input.pointer.any_released()) {
        egui::DragAndDrop::clear_payload(ctx);
        return match pick {
            Some(slot) => Outcome::Dropped(item, slot.drop),
            None => Outcome::Cancelled,
        };
    }
    if let Some(slot) = &pick {
        let painter = ui.ctx().layer_painter(egui::LayerId::new(
            Order::Foreground,
            Id::unique("sidebar-category-drop"),
        ));
        let painter = painter.with_clip_rect(viewport.expand2(vec2(REACH, 0.0)));
        match &slot.mark {
            Mark::Line { y, x, label } => paint_project_line(&painter, *y, x.0, x.1, *label),
            Mark::Thick { y, x } => paint_category_line(&painter, *y, x.0, x.1),
            Mark::Into(rect) => {
                painter.rect_stroke(
                    *rect,
                    egui::CornerRadius::same(6),
                    egui::Stroke::new(1.5, palette().ACCENT),
                    egui::StrokeKind::Outside,
                );
            }
        }
    }
    let Ghost { name, note } = ghost(&item);
    Area::new(Id::unique("sidebar-category-ghost"))
        .order(Order::Tooltip)
        .fixed_pos(pointer + vec2(12.0, 8.0))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(egui::RichText::new(name).size(FONT_SMALL + 1.0));
                if let Some(note) = note {
                    ui.label(crate::theme::text::muted(note));
                }
            });
        });
    Outcome::Held
}

#[cfg(test)]
mod tests {
    use super::super::model::{Category, Section};
    use super::*;
    use egui::pos2;
    use workbench_protocol::ids::ProjectId;

    fn id(name: &str) -> ProjectId {
        ProjectId::new(name).unwrap()
    }

    fn line(y: f32) -> Mark {
        Mark::Line {
            y,
            x: (0.0, 100.0),
            label: None,
        }
    }

    // Given: a place whose mark lies below the visible part of the list
    // Then: it is not offered, however near the pointer is to it
    #[test]
    fn a_place_that_cannot_be_seen_is_not_offered() {
        let layout = Layout {
            uncategorized: vec![id("a")],
            categories: vec![Category {
                id: "w".into(),
                name: "Work".into(),
                projects: vec![id("b")],
            }],
        };
        let item = DragItem::Project(id("a"));
        let mut slots = Slots::default();
        slots.project(
            10.0,
            line(10.0),
            Place::Before(id("b"), Section::Category("w".into())),
        );
        slots.project(
            120.0,
            Mark::Into(Rect::from_min_max(pos2(0.0, 110.0), pos2(100.0, 130.0))),
            Place::End(Section::Category("w".into())),
        );
        let viewport = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 100.0));
        let seen = slots.pick(&item, &layout, 100.0, viewport).unwrap();
        assert_eq!(seen.y, 10.0);
        let taller = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 200.0));
        assert_eq!(slots.pick(&item, &layout, 100.0, taller).unwrap().y, 120.0);
    }
}
