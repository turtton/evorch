//! Dragging a lane row onto the root Orchestrator that leads it next.
//!
//! A managed lane (a nested row) or a detached lane (a row of its own) is picked up by its
//! title. Every row drawn while it is held records where it is and whether it may lead the lane;
//! once the sidebar is drawn, [`drive`] paints what a release would do and reports it. Only the
//! lanes feature decides whether the move is sent: the sidebar only says where the lane went.
use crate::core_client::features::lanes::{LaneIntent, LaneObserved};
use crate::theme::tokens::{FONT_SMALL, palette};
use egui::{Area, Context, CursorIcon, Id, Order, Rect, Stroke, StrokeKind, vec2};
use workbench_protocol::{
    ids::{ProjectId, RunId, ThreadId},
    views::RunRole,
};

pub(super) const SAME_PROJECT: &str = "A lane can only be attached within the same project.";
pub(super) const LANE_ROOT: &str = "A lane root cannot lead another lane.";
pub(super) const NOT_ORCHESTRATOR: &str =
    "The destination must be a root Orchestrator, not a Worker or other role.";
pub(super) const ROOT_UNKNOWN: &str =
    "The destination's root run is not known yet; refresh and drag again.";
pub(super) const UNPIN: &str = "Unpin the detached lane before attaching it.";

/// The lane held in the air: what the sidebar showed of it when it was picked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LaneDrag {
    pub thread: ThreadId,
    pub project: ProjectId,
    pub observed: LaneObserved,
    /// A detached lane has a pin of its own, which has to be lifted before it is attached.
    pub pinned: bool,
    pub title: String,
}

/// What releasing the held lane on a row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The lane goes to this row.
    Eligible,
    /// The row cannot lead it, for this reason.
    Refused(&'static str),
    /// The lane itself or the lead it already has: nothing to offer, nothing to refuse.
    Skip,
}

/// What a row is, as far as leading a lane goes.
pub(super) struct Candidate<'a> {
    pub project: &'a ProjectId,
    pub is_lane: bool,
    /// The root run of the thread, when this window can tell which it is.
    pub root: Option<&'a RunId>,
    /// The role of that run, when the cache holds it.
    pub role: Option<RunRole>,
}

pub(super) fn drop_verdict(drag: &LaneDrag, target: &ThreadId, row: &Candidate<'_>) -> Verdict {
    if *target == drag.thread || drag.observed == LaneObserved::Lead(target.clone()) {
        return Verdict::Skip;
    }
    if *row.project != drag.project {
        return Verdict::Refused(SAME_PROJECT);
    }
    if row.is_lane {
        return Verdict::Refused(LANE_ROOT);
    }
    if row.root.is_none() {
        return Verdict::Refused(ROOT_UNKNOWN);
    }
    if row.role.is_some_and(|role| role != RunRole::Orchestrator) {
        return Verdict::Refused(NOT_ORCHESTRATOR);
    }
    if drag.observed == LaneObserved::Detached && drag.pinned {
        return Verdict::Refused(UNPIN);
    }
    Verdict::Eligible
}

/// A row drawn while a lane is held.
#[derive(Debug, Clone)]
pub(super) struct LaneDropSlot {
    pub rect: Rect,
    pub target: ThreadId,
    pub root: Option<RunId>,
    pub title: String,
    pub verdict: Verdict,
}

/// The lane being held, when there is one.
pub(super) fn held(ctx: &Context) -> Option<LaneDrag> {
    egui::DragAndDrop::payload::<LaneDrag>(ctx).map(|drag| (*drag).clone())
}

/// Paints what a release would do and returns what it did: the drop, a refusal, or nothing for
/// a release where no row is. Escape puts the lane back. `viewport` is the part of the list
/// that shows. Call it once every row is drawn.
pub(super) fn drive(ctx: &Context, slots: &[LaneDropSlot], viewport: Rect) -> Option<LaneIntent> {
    let drag = held(ctx)?;
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        egui::DragAndDrop::clear_payload(ctx);
        return None;
    }
    let pointer = ctx.pointer_latest_pos()?;
    let hovered = viewport
        .contains(pointer)
        .then(|| slots.iter().find(|slot| slot.rect.contains(pointer)))
        .flatten()
        .filter(|slot| slot.verdict != Verdict::Skip);
    if ctx.input(|input| input.pointer.any_released()) {
        egui::DragAndDrop::clear_payload(ctx);
        let slot = hovered?;
        return match &slot.verdict {
            Verdict::Eligible => Some(LaneIntent::Drop {
                thread: drag.thread,
                observed: drag.observed,
                target: slot.target.clone(),
                target_root: slot.root.clone()?,
            }),
            Verdict::Refused(reason) => Some(LaneIntent::DropRefused {
                reason: (*reason).to_owned(),
            }),
            Verdict::Skip => None,
        };
    }
    let painter = ctx
        .layer_painter(egui::LayerId::new(
            Order::Foreground,
            Id::unique("sidebar-lane-drop"),
        ))
        .with_clip_rect(viewport);
    for slot in slots {
        let (color, width) = match &slot.verdict {
            Verdict::Eligible => (
                palette().ACCENT,
                if hovered_is(hovered, slot) { 2.0 } else { 1.0 },
            ),
            Verdict::Refused(_) if hovered_is(hovered, slot) => (palette().WARNING_FG, 1.5),
            _ => continue,
        };
        painter.rect_stroke(
            slot.rect,
            egui::CornerRadius::same(6),
            Stroke::new(width, color),
            StrokeKind::Inside,
        );
    }
    let ghost = match hovered.map(|slot| (&slot.verdict, slot)) {
        Some((Verdict::Eligible, slot)) => {
            let verb = match drag.observed {
                LaneObserved::Detached => "Attach to",
                LaneObserved::Lead(_) => "Move to",
            };
            ctx.set_cursor_icon(CursorIcon::Grabbing);
            format!("{verb} \u{201c}{}\u{201d}", slot.title)
        }
        Some((Verdict::Refused(reason), _)) => {
            ctx.set_cursor_icon(CursorIcon::NotAllowed);
            (*reason).to_owned()
        }
        _ => {
            ctx.set_cursor_icon(CursorIcon::Grabbing);
            drag.title.clone()
        }
    };
    Area::new(Id::unique("sidebar-lane-ghost"))
        .order(Order::Tooltip)
        .fixed_pos(pointer + vec2(12.0, 8.0))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(egui::RichText::new(ghost).size(FONT_SMALL + 1.0));
            });
        });
    None
}

fn hovered_is(hovered: Option<&LaneDropSlot>, slot: &LaneDropSlot) -> bool {
    hovered.is_some_and(|held| held.target == slot.target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(id: &str) -> ProjectId {
        ProjectId::new(id).unwrap()
    }
    fn thread(id: &str) -> ThreadId {
        ThreadId::new(id).unwrap()
    }
    fn drag(observed: LaneObserved, pinned: bool) -> LaneDrag {
        LaneDrag {
            thread: thread("lane"),
            project: project("p"),
            observed,
            pinned,
            title: "the lane".into(),
        }
    }
    /// A row of project `p` whose root is known, is no lane and is an Orchestrator, changed by
    /// `edit`.
    struct Row {
        project: ProjectId,
        is_lane: bool,
        root: Option<RunId>,
        role: Option<RunRole>,
    }
    fn verdict(drag: &LaneDrag, row: &str, edit: impl FnOnce(&mut Row)) -> Verdict {
        let mut row_ = Row {
            project: project("p"),
            is_lane: false,
            root: Some(RunId::new("run-1").unwrap()),
            role: Some(RunRole::Orchestrator),
        };
        edit(&mut row_);
        let candidate = Candidate {
            project: &row_.project,
            is_lane: row_.is_lane,
            root: row_.root.as_ref(),
            role: row_.role,
        };
        drop_verdict(drag, &thread(row), &candidate)
    }

    // Given: a held lane
    // When: each kind of row is asked whether it may lead it
    // Then: only a root Orchestrator of the same project with a known root does, and the lane
    //       itself and its lead are not offered
    #[test]
    fn only_a_root_orchestrator_of_the_same_project_with_a_known_root_may_lead_the_lane() {
        let managed = drag(LaneObserved::Lead(thread("old")), false);
        assert_eq!(verdict(&managed, "new", |_| {}), Verdict::Eligible);
        assert_eq!(verdict(&managed, "lane", |_| {}), Verdict::Skip);
        assert_eq!(verdict(&managed, "old", |_| {}), Verdict::Skip);
        assert_eq!(
            verdict(&managed, "new", |c| c.project = project("q")),
            Verdict::Refused(SAME_PROJECT)
        );
        assert_eq!(
            verdict(&managed, "new", |c| c.is_lane = true),
            Verdict::Refused(LANE_ROOT)
        );
        assert_eq!(
            verdict(&managed, "new", |c| c.root = None),
            Verdict::Refused(ROOT_UNKNOWN)
        );
        assert_eq!(
            verdict(&managed, "new", |c| c.role = Some(RunRole::Worker)),
            Verdict::Refused(NOT_ORCHESTRATOR)
        );
        assert_eq!(
            verdict(&managed, "new", |c| c.role = None),
            Verdict::Eligible,
            "a role the cache does not hold yet is not a refusal"
        );
    }

    // Given: a detached lane with a pin of its own
    // When: it is held over an eligible row
    // Then: it is refused until the pin is lifted; a pin does not matter to a managed lane
    #[test]
    fn a_detached_lane_with_its_own_pin_is_not_attached() {
        let pinned = drag(LaneObserved::Detached, true);
        assert_eq!(verdict(&pinned, "new", |_| {}), Verdict::Refused(UNPIN));
        let free = drag(LaneObserved::Detached, false);
        assert_eq!(verdict(&free, "new", |_| {}), Verdict::Eligible);
        let managed = drag(LaneObserved::Lead(thread("old")), true);
        assert_eq!(verdict(&managed, "new", |_| {}), Verdict::Eligible);
    }
}
