//! "Explain this": the part of a committed assistant reply that the person has selected
//! on screen, offered back as a button at the end of the selection.
//!
//! What is quoted is what egui highlights, read back from the frame's own paint list. The
//! viewer of a reply reports every text widget it draws (see
//! `egui_commonmark::text_observer`); a selection that egui has painted shows in those
//! galleys as a rectangle in the selection colour, and the characters it covers are read
//! off that rectangle. So the quote follows every way of changing a selection (drag, Shift,
//! double click, keys, Esc) without tracking input, and needs neither the clipboard nor the
//! accessibility tree. A selection counts only when the drag began and ended in the same reply
//! (where the pointer was, tracked per frame), and only the part in view of a widget's clip is
//! quoted. A selection that cannot be attributed to one reply (it runs into
//! another reply, the person's text, a card or the composer) gives no quote.
use std::hash::{Hash, Hasher};

use egui::epaint::text::cursor::CCursor;
use egui::text::CCursorRange;
use egui::{Color32, Context, Id, Pos2, Rect, Ui, vec2};
use egui_commonmark::text_observer::{self, Fragment};
use workbench_protocol::ids::ThreadId;
use workbench_protocol::views::CommittedMessage;

use crate::theme::widgets::primary_button;

/// The label of the button.
pub(in crate::core_client) const BUTTON: &str = "Explain this";

/// What a side question quoting `selection` asks for.
pub(in crate::core_client) fn request(selection: &str) -> String {
    // Every line is quoted, the empty ones too: a selection that ends at the start of the next
    // line ends with the line break the person highlighted.
    let quoted: Vec<String> = selection
        .split('\n')
        .map(|line| format!("> {line}").trim_end().to_owned())
        .collect();
    format!(
        "Explain this part of your earlier reply in more detail: the assumptions it rests on \
         and the background needed to follow it.\n\n{}",
        quoted.join("\n")
    )
}

/// Marks the frame's transcript as observed until [`finish`].
pub(in crate::core_client) fn begin(ctx: &Context) {
    text_observer::begin(ctx);
    ctx.data_mut(|d| d.insert_temp(regions_slot(), Regions::default()));
}

/// Where each observed reply is on screen this frame.
#[derive(Clone, Default)]
struct Regions(Vec<(Id, Rect)>);

fn regions_slot() -> Id {
    Id::new("explain-this-regions")
}

/// Draws the Markdown of one committed assistant reply, reporting its text and its area.
pub(super) fn owned(ui: &mut Ui, message: &CommittedMessage, draw: impl FnOnce(&mut Ui)) {
    let owner = Id::new(("explain-reply", message.run.as_str(), message.index.get()));
    text_observer::owned_by(ui, owner, |ui| {
        draw(ui);
        // The reply's width and the height it took, as far as it is in view.
        let local = Rect::from_x_y_ranges(ui.max_rect().x_range(), ui.min_rect().y_range())
            .intersect(ui.clip_rect());
        let area = ui
            .ctx()
            .layer_transform_to_global(ui.layer_id())
            .unwrap_or_default()
            * local;
        ui.ctx().data_mut(|d| {
            if let Some(mut regions) = d.get_temp::<Regions>(regions_slot()) {
                regions.0.push((owner, area));
                d.insert_temp(regions_slot(), regions);
            }
        });
    });
}

/// Where the person's last drag of a selection began and ended: which reply, if any, each end
/// was over. A highlight is only a quote when both ends are in the one reply it is of; the
/// highlight alone cannot tell, as the end of a drag that lies at the edge of another text
/// paints nothing there.
#[derive(Clone, Default)]
pub(super) struct Gesture {
    anchor: Option<Id>,
    anchor_at: Pos2,
    head: Option<Id>,
    head_at: Pos2,
    /// The press began on the button, which is not a selection.
    on_button: bool,
    /// The pointer moved since the highlight it made was last looked at.
    moved: bool,
    /// The highlight was made towards its start, so the pointer is at that end. Decided when
    /// the pointer moves: afterwards scrolling moves the highlight but not the pointer.
    towards_start: bool,
}

fn gesture_slot() -> Id {
    Id::new("explain-this-gesture")
}

impl Gesture {
    fn follow(&mut self, ctx: &Context, regions: &Regions, on_button: bool) {
        let (pressed, dragging, shift, pointer) = ctx.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down() || i.pointer.primary_released(),
                i.modifiers.shift,
                i.pointer.latest_pos(),
            )
        });
        let Some(at) = pointer else {
            return;
        };
        let over = regions
            .0
            .iter()
            .find(|(_, area)| area.contains(at))
            .map(|(owner, _)| *owner);
        if pressed {
            self.on_button = on_button;
            if !on_button {
                // Shift extends the selection that was there, from where it began.
                if !(shift && self.anchor.is_some()) {
                    self.anchor = over;
                    self.anchor_at = at;
                }
                self.head = over;
                self.head_at = at;
                self.moved = true;
            }
        } else if dragging && !self.on_button {
            self.head = over;
            self.head_at = at;
            self.moved = true;
        }
        if !ctx.input(|i| i.pointer.primary_down()) {
            self.on_button = false;
        }
    }

    /// Decides, from where the pointer is now, which end of the highlight it is at.
    fn look_at(&mut self, start: Pos2, end: Pos2) {
        if self.moved {
            self.moved = false;
            self.towards_start = self.head_at.distance(self.anchor_at) > 2.0
                && self.head_at.distance(start) < self.head_at.distance(end);
        }
    }
}

/// The selection of one reply as the screen shows it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Quote {
    owner: Id,
    /// What the replies' text on screen is, so that a changed reply is not quoted.
    body: u64,
    pub text: String,
    /// The bottom of the row the highlight is at the person's pointer: at its end for a
    /// selection made forwards, at its start for one made backwards.
    end: Pos2,
}

#[derive(Clone)]
struct Shown {
    thread: ThreadId,
    quote: Quote,
    button: Rect,
}

fn shown_slot() -> Id {
    Id::new("explain-this-button")
}

/// Ends the observation and, when the selection is a quotable one, offers the button.
/// Returns the quoted text once the button is pressed and released.
pub(in crate::core_client) fn finish(
    ui: &mut Ui,
    thread: &ThreadId,
    enabled: bool,
) -> Option<String> {
    let ctx = ui.ctx().clone();
    let fragments = text_observer::finish(&ctx);
    let regions = ctx
        .data_mut(|d| d.remove_temp::<Regions>(regions_slot()))
        .unwrap_or_default();
    let previous = ctx
        .data_mut(|d| {
            let shown = d.get_temp::<Shown>(shown_slot());
            d.remove::<Shown>(shown_slot());
            shown
        })
        .filter(|shown| &shown.thread == thread);
    let (down, released, pointer) = ctx.input(|i| {
        (
            i.pointer.primary_down(),
            i.pointer.primary_released(),
            i.pointer.latest_pos(),
        )
    });
    // Pressing the button deselects the text, so the quote it was made for is kept until
    // the press is over. A press that began elsewhere (a drag selecting) never counts.
    let pressing = (down || released)
        && previous
            .as_ref()
            .zip(pointer)
            .is_some_and(|(shown, pointer)| shown.button.contains(pointer));
    let mut gesture = ctx
        .data(|d| d.get_temp::<Gesture>(gesture_slot()))
        .unwrap_or_default();
    gesture.follow(&ctx, &regions, pressing);
    let quote = quote(&ctx, &fragments, &mut gesture);
    ctx.data_mut(|d| d.insert_temp(gesture_slot(), gesture));
    if !enabled {
        return None;
    }
    let quote = quote.or_else(|| {
        previous
            .filter(|_| pressing)
            .map(|shown| shown.quote)
            .filter(|held| body(&fragments, held.owner) == Some(held.body))
    })?;
    if down && !pressing {
        return None;
    }
    let area = egui::Area::new(shown_slot())
        .order(egui::Order::Foreground)
        .fixed_pos(quote.end + vec2(0.0, 4.0))
        .constrain_to(ctx.content_rect())
        .show(&ctx, |ui| {
            egui::Frame::popup(ui.style())
                .show(ui, |ui| primary_button(ui, BUTTON))
                .inner
        });
    if area.inner.clicked() {
        return Some(quote.text);
    }
    ctx.data_mut(|d| {
        d.insert_temp(
            shown_slot(),
            Shown {
                thread: thread.clone(),
                quote,
                button: area.response.rect,
            },
        );
    });
    None
}

fn body(fragments: &[Fragment], owner: Id) -> Option<u64> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut any = false;
    for fragment in fragments.iter().filter(|f| f.owner == owner) {
        fragment.galley.text().hash(&mut hasher);
        any = true;
    }
    any.then(|| hasher.finish())
}

/// The characters egui has highlighted in a galley that are in view, and where the whole
/// highlight begins and ends.
struct Highlight {
    /// From and to of what is in view of the highlight.
    visible: Option<(CCursor, CCursor)>,
    /// Bottom left of the highlight on screen.
    start: Pos2,
    /// Bottom right of the highlight on screen.
    end: Pos2,
    /// The height of the rows it begins and ends on.
    start_height: f32,
    end_height: f32,
}

/// The left and right of the rectangle egui painted for a row, in the row's own space.
fn selection_rect(row: &egui::epaint::text::PlacedRow, fill: Color32) -> Option<(f32, f32)> {
    let vertices = &row.row.visuals.mesh.vertices;
    // The rectangle is the last four vertices of the row: added after the glyphs.
    let rect = vertices.get(vertices.len().checked_sub(4)?..)?;
    let height = row.row.size.y;
    let full_height = rect.iter().all(|v| v.color == fill)
        && rect.iter().map(|v| v.pos.y).fold(f32::MAX, f32::min).abs() < 0.01
        && (rect.iter().map(|v| v.pos.y).fold(f32::MIN, f32::max) - height).abs() < 0.01;
    full_height.then(|| {
        let xs = rect.iter().map(|v| v.pos.x);
        (
            xs.clone().fold(f32::MAX, f32::min),
            xs.fold(f32::MIN, f32::max),
        )
    })
}

fn highlight(fragment: &Fragment, fill: Color32) -> Option<Highlight> {
    let galley = &fragment.galley;
    let scale = fragment.scale;
    let rows: Vec<_> = galley
        .rows
        .iter()
        .filter_map(|row| selection_rect(row, fill).map(|(left, right)| (row, left, right)))
        .collect();
    let (first, first_left, _) = *rows.first()?;
    let (last, _, last_right) = *rows.last()?;
    let cursor_at = |row: &egui::epaint::text::PlacedRow, x: f32| {
        galley.cursor_from_pos(vec2(row.pos.x + x, row.pos.y + row.row.size.y * 0.5))
    };
    let top_of = |row: &egui::epaint::text::PlacedRow| fragment.pos.y + row.pos.y * scale;
    // What is not drawn inside the widget's clip is not highlighted for the person, so it
    // is not quoted: the rows that are in view, each cut to the width that is.
    let clip = fragment.clip;
    let reach = |x: f32| (x - fragment.pos.x) / scale;
    let visible: Vec<_> = rows
        .iter()
        .filter_map(|&(row, left, right)| {
            let (top, bottom) = (top_of(row), top_of(row) + row.row.size.y * scale);
            if bottom <= clip.top() || top >= clip.bottom() {
                return None;
            }
            let left = left.max(reach(clip.left()) - row.pos.x);
            let right = right.min(reach(clip.right()) - row.pos.x);
            (left < right).then_some((row, left, right))
        })
        .collect();
    let visible =
        visible
            .first()
            .zip(visible.last())
            .map(|(&(first, left, _), &(last, _, right))| {
                (cursor_at(first, left), cursor_at(last, right))
            });
    let screen = |row: &egui::epaint::text::PlacedRow, x: f32| {
        Pos2::new(
            fragment.pos.x + (row.pos.x + x) * scale,
            top_of(row) + row.row.size.y * scale,
        )
    };
    Some(Highlight {
        visible,
        start: screen(first, first_left),
        end: screen(last, last_right),
        start_height: first.row.size.y * scale,
        end_height: last.row.size.y * scale,
    })
}

/// The text of the one reply that is highlighted on screen, if that is all that is.
pub(super) fn quote(ctx: &Context, fragments: &[Fragment], gesture: &mut Gesture) -> Option<Quote> {
    let fill = ctx.global_style().visuals.selection.bg_fill;
    let selected: Vec<(&Fragment, Highlight)> = fragments
        .iter()
        .filter_map(|f| Some((f, highlight(f, fill)?)))
        .collect();
    let (first, _) = selected.first()?;
    let (owner, layer) = (first.owner, first.layer);
    // The person must have dragged from the reply to the reply. egui keeps one selection, in
    // one layer: it cannot be of two replies or of a code block and something else.
    if gesture.anchor != Some(owner)
        || gesture.head != Some(owner)
        || selected
            .iter()
            .any(|(f, _)| f.owner != owner || f.layer != layer)
        || (selected.len() > 1 && selected.iter().any(|(f, _)| f.code))
    {
        return None;
    }
    let mut text = String::new();
    let mut previous: Option<f32> = None;
    for (fragment, highlight) in &selected {
        let Some((from, to)) = highlight.visible else {
            continue;
        };
        let part = CCursorRange::two(from, to).slice_str(&fragment.galley);
        if part.is_empty() {
            continue;
        }
        let top = fragment.pos.y;
        // egui joins what it copies by where the widgets sit: a line break between
        // widgets on different lines, a blank line for a gap, a space otherwise.
        if let Some(bottom) = previous {
            if bottom <= top {
                text.push('\n');
                let row = fragment
                    .galley
                    .rows
                    .first()
                    .map_or(fragment.galley.size().y, |row| row.height());
                if row * fragment.scale * 0.5 < top - bottom {
                    text.push('\n');
                }
            } else if text.chars().last().is_some_and(|c| !c.is_whitespace())
                && !part.starts_with(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
            {
                text.push(' ');
            }
        }
        text.push_str(part);
        previous = Some(top + fragment.galley.size().y * fragment.scale);
    }
    // The end the person's pointer is at must be in view, or the button has nowhere to be.
    let (first, first_highlight) = selected.first()?;
    let (last, last_highlight) = selected.last()?;
    gesture.look_at(
        first_highlight.start - vec2(0.0, first_highlight.start_height * 0.5),
        last_highlight.end - vec2(0.0, last_highlight.end_height * 0.5),
    );
    let (fragment, at, height) = if gesture.towards_start {
        (first, first_highlight.start, first_highlight.start_height)
    } else {
        (last, last_highlight.end, last_highlight.end_height)
    };
    if text.trim().is_empty() || !fragment.clip.contains(at - vec2(0.0, height * 0.5)) {
        return None;
    }
    Some(Quote {
        owner,
        body: body(fragments, owner)?,
        text,
        end: at,
    })
}

#[cfg(test)]
mod tests;
