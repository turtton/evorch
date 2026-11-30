//! "Explain this": the part of a committed assistant reply that the person has selected
//! on screen, offered back as a button at the end of the selection.
//!
//! What is quoted is what egui highlights, read back from the frame's own paint list. The
//! viewer of a reply reports every text widget it draws (see
//! `egui_commonmark::text_observer`); a selection that egui has painted shows in those
//! galleys as a rectangle in the selection colour, and the characters it covers are read
//! off that rectangle. So the quote follows every way of changing a selection (drag, Shift,
//! double click, keys, Esc) without tracking input, and needs neither the clipboard nor the
//! accessibility tree. A selection that cannot be attributed to one reply (it runs into
//! another reply, the person's text, a card or the composer) gives no quote.
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use egui::epaint::text::cursor::CCursor;
use egui::text::CCursorRange;
use egui::{Color32, Context, Galley, Id, LayerId, Pos2, Rect, Shape, Ui, vec2};
use egui_commonmark::text_observer::{self, Fragment};
use workbench_protocol::ids::ThreadId;
use workbench_protocol::views::CommittedMessage;

use crate::theme::widgets::primary_button;

/// The label of the button.
pub(in crate::core_client) const BUTTON: &str = "Explain this";

/// What a side question quoting `selection` asks for.
pub(in crate::core_client) fn request(selection: &str) -> String {
    let quoted: Vec<String> = selection.lines().map(|line| format!("> {line}")).collect();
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
        Id::new(("explain-reply", message.run.as_str(), message.index.get())),
        draw,
    );
}

/// The selection of one reply as the screen shows it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Quote {
    owner: Id,
    /// What the replies' text on screen is, so that a changed reply is not quoted.
    body: u64,
    pub text: String,
    /// The bottom of the row the highlight ends on, at its end.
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
    let previous = ctx
        .data_mut(|d| {
            let shown = d.get_temp::<Shown>(shown_slot());
            d.remove::<Shown>(shown_slot());
            shown
        })
        .filter(|shown| &shown.thread == thread);
    if !enabled {
        return None;
    }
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
    let quote = quote(&ctx, &fragments).or_else(|| {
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

/// The characters egui has highlighted in a galley, and where the highlight ends.
struct Highlight {
    from: CCursor,
    to: CCursor,
    /// Bottom right of the highlight on screen.
    end: Pos2,
}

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
    let mut rows = galley
        .rows
        .iter()
        .filter_map(|row| selection_rect(row, fill).map(|(left, right)| (row, left, right)));
    let (first, left, _) = rows.next()?;
    let (last, right) = match rows.next_back() {
        Some((last, _, right)) => (last, right),
        None => (first, selection_rect(first, fill)?.1),
    };
    let cursor_at = |row: &egui::epaint::text::PlacedRow, x: f32| {
        galley.cursor_from_pos(vec2(row.pos.x + x, row.pos.y + row.row.size.y * 0.5))
    };
    Some(Highlight {
        from: cursor_at(first, left),
        to: cursor_at(last, right),
        end: fragment.pos + (last.pos.to_vec2() + vec2(right, last.row.size.y)) * fragment.scale,
    })
}

/// Whether `galley` shows a selection that is not one of the observed `fragments`.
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

fn has_selection(galley: &Galley, fill: Color32) -> bool {
    galley
        .rows
        .iter()
        .any(|row| selection_rect(row, fill).is_some())
}

/// The text of the one reply that is highlighted on screen, if that is all that is.
pub(super) fn quote(ctx: &Context, fragments: &[Fragment]) -> Option<Quote> {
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
    let mut end = None;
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
        end = Some((highlight.end, fragment));
    }
    let (end, last) = end?;
    // The end of the selection must be in view, or the button has nowhere to be.
    let height = last.galley.rows.last().map_or(0.0, |row| row.height()) * last.scale;
    if text.trim().is_empty() || !last.clip.contains(end - vec2(0.0, height * 0.5)) {
        return None;
    }
    Some(Quote {
        owner,
        body: body(fragments, owner)?,
        text,
        end,
    })
}

#[cfg(test)]
mod tests;
