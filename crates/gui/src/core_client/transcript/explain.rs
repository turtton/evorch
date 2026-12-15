//! "Explain this": the part of a committed assistant reply that the person has selected
//! on screen, offered back as a button at the selection.
//!
//! What is quoted is what egui highlights, read back from the frame's own paint list. The
//! viewer of a reply reports every text widget it draws (see
//! `egui_commonmark::text_observer`); a selection that egui has painted shows in those
//! galleys as a rectangle in the selection colour, and the characters it covers are read
//! off that rectangle: the whole selection, as egui holds it, also where a scrolled code
//! block hides part of it. So the quote follows every way of changing a selection (drag,
//! Shift, double click, keys, Esc), and needs neither the clipboard nor the accessibility
//! tree. A highlight that is not wholly inside one reply (it runs into another reply, the
//! person's text, a card or the composer's own) gives no quote.
//!
//! Where the pointer made the selection is tracked only to put the button at the end the
//! person ended on; it never decides whether the button is offered.
use std::hash::{Hash, Hasher};

use egui::epaint::text::cursor::CCursor;
use egui::text::CCursorRange;
use egui::{Color32, Context, Galley, Id, LayerId, Pos2, Rect, Shape, Ui, vec2};
use egui_commonmark::text_observer::{self, Fragment};
use std::sync::Arc;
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
}

/// Draws the Markdown of one committed assistant reply, reporting its text.
pub(super) fn owned(ui: &mut Ui, message: &CommittedMessage, draw: impl FnOnce(&mut Ui)) {
    text_observer::owned_by(
        ui,
        Id::unique(("explain-reply", message.run.as_str(), message.index.get())),
        draw,
    );
}

/// Where the person's latest drag of a selection began and where the pointer is, to tell which
/// end of the highlight is the one the pointer made. It closes with the press and release.
#[derive(Clone, Default)]
pub(super) struct Gesture {
    anchor_at: Pos2,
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
    Id::unique("explain-this-gesture")
}

/// The rows a highlight begins and ends on: the bottom of each, and its height.
struct Ends {
    start: Pos2,
    start_height: f32,
    end: Pos2,
    end_height: f32,
}

impl Gesture {
    fn follow(&mut self, ctx: &Context, on_button: bool) {
        let (pressed, dragging, pointer) = ctx.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down() || i.pointer.primary_released(),
                i.pointer.latest_pos(),
            )
        });
        if let Some(at) = pointer {
            if pressed {
                self.on_button = on_button;
                if !on_button {
                    self.anchor_at = at;
                    self.head_at = at;
                    self.moved = true;
                }
            } else if dragging && !self.on_button {
                self.head_at = at;
                self.moved = true;
            }
        }
        if !ctx.input(|i| i.pointer.primary_down()) {
            self.on_button = false;
        }
    }

    /// Decides, from where the pointer is, which end of the highlight it made. On one line it
    /// is the end on the side of the pointer's start; across lines it is the end on the pointer's
    /// line, or else the nearer line.
    fn look_at(&mut self, ends: &Ends) {
        if !self.moved {
            return;
        }
        self.moved = false;
        if self.head_at.distance(self.anchor_at) <= 2.0 {
            self.towards_start = false;
            return;
        }
        let same_line = ends.start.y >= ends.end.y - ends.end_height * 0.5;
        self.towards_start = if same_line {
            self.head_at.x < self.anchor_at.x
        } else {
            let (start, end) = (
                (ends.start.y - ends.start_height * 0.5 - self.head_at.y).abs(),
                (ends.end.y - ends.end_height * 0.5 - self.head_at.y).abs(),
            );
            start < end
        };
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
    Id::unique("explain-this-button")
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
    gesture.follow(&ctx, pressing);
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

/// The characters egui has highlighted in a galley, and where the highlight begins and ends.
struct Highlight {
    from: CCursor,
    to: CCursor,
    ends: Ends,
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
    let bottom_at = |row: &egui::epaint::text::PlacedRow, x: f32| {
        Pos2::new(
            fragment.pos.x + (row.pos.x + x) * scale,
            fragment.pos.y + (row.pos.y + row.row.size.y) * scale,
        )
    };
    Some(Highlight {
        from: cursor_at(first, first_left),
        to: cursor_at(last, last_right),
        ends: Ends {
            start: bottom_at(first, first_left),
            start_height: first.row.size.y * scale,
            end: bottom_at(last, last_right),
            end_height: last.row.size.y * scale,
        },
    })
}

/// Whether a text that is not one of the observed \`fragments\` shows a selection.
fn unobserved_highlight(
    ctx: &Context,
    layer: LayerId,
    fragments: &[Fragment],
    fill: Color32,
) -> bool {
    ctx.graphics(|layers| {
        layers.get(layer).is_some_and(|list| {
            list.all_entries().any(|entry| match &entry.shape {
                Shape::Text(text) => {
                    !fragments
                        .iter()
                        .any(|f| Arc::ptr_eq(&f.galley, &text.galley))
                        && has_selection(&text.galley, fill)
                }
                _ => false,
            })
        })
    })
}

pub(super) fn has_selection(galley: &Galley, fill: Color32) -> bool {
    galley
        .rows
        .iter()
        .any(|row| selection_rect(row, fill).is_some())
}

/// Where the button of a quote hangs: the bottom of the row the person's pointer ended on. A
/// code block says it itself, by the cursor of its text edit; other text by where the
/// pointer went. Out of view, the point is moved to the nearest one that is in view.
fn button_at(gesture: &mut Gesture, selected: &[(&Fragment, Highlight)]) -> Option<Pos2> {
    let (first, first_highlight) = selected.first()?;
    let (last, last_highlight) = selected.last()?;
    let (fragment, at, height) = if let Some(primary) = first.primary.filter(|_| first.code) {
        let cursor = first.galley.pos_from_cursor(primary);
        (
            *first,
            Pos2::new(
                first.pos.x + cursor.left() * first.scale,
                first.pos.y + cursor.bottom() * first.scale,
            ),
            cursor.height() * first.scale,
        )
    } else {
        gesture.look_at(&Ends {
            start: first_highlight.ends.start,
            start_height: first_highlight.ends.start_height,
            end: last_highlight.ends.end,
            end_height: last_highlight.ends.end_height,
        });
        if gesture.towards_start {
            (
                *first,
                first_highlight.ends.start,
                first_highlight.ends.start_height,
            )
        } else {
            (
                *last,
                last_highlight.ends.end,
                last_highlight.ends.end_height,
            )
        }
    };
    let clip = fragment.clip;
    if clip.contains(at - vec2(0.0, height * 0.5)) {
        return Some(at);
    }
    // Room for the button below the point, so that it does not hang over what is beneath.
    const ROOM: f32 = 32.0;
    Some(Pos2::new(
        at.x.clamp(clip.left(), clip.right().max(clip.left())),
        at.y.clamp(clip.top(), (clip.bottom() - ROOM).max(clip.top())),
    ))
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
    // egui keeps one selection, in one layer: it cannot be of two replies, of a code block and
    // something else, or run into text that is not a reply's.
    if selected
        .iter()
        .any(|(f, _)| f.owner != owner || f.layer != layer)
        || (selected.len() > 1 && selected.iter().any(|(f, _)| f.code))
        || unobserved_highlight(ctx, layer, fragments, fill)
    {
        return None;
    }
    let mut text = String::new();
    let mut previous: Option<f32> = None;
    for (fragment, highlight) in &selected {
        let part = CCursorRange::two(highlight.from, highlight.to).slice_str(&fragment.galley);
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
    if text.trim().is_empty() {
        return None;
    }
    Some(Quote {
        owner,
        body: body(fragments, owner)?,
        text,
        end: button_at(gesture, &selected)?,
    })
}

#[cfg(test)]
mod tests;
