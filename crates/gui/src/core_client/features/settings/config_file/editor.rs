//! The text box of the Config file tab: the draft with TOML colours, and a list of
//! completions beside the cursor.
//!
//! The draft stays the one buffer ([`egui::TextEdit`] edits it as before); this adds the colours
//! (a `layouter`) and the list, and nothing else touches the text except accepting a
//! candidate, which is one ordinary edit. Nothing here asks the core for anything.
//!
//! Completions open while typing and with Ctrl+Space, and take no key while none is shown, so
//! Tab and Enter keep indenting and breaking lines. A text beyond what the core would save
//! ([`MAX_DOCUMENT_BYTES`]) is neither parsed nor completed: it is a plain box, as it was.
use std::sync::Arc;

use egui::text::{CCursor, CCursorRange};
use workbench_protocol::namespaces::settings::MAX_DOCUMENT_BYTES;

use super::catalog::Catalog;
use super::completion::{Completion, complete};
use super::syntax::{Analysis, layout_job};
use crate::composer_input::CompletionItem;
use crate::panes::completion_widgets::{completion_keys, completion_list};
use crate::panes::transcript_widgets::ime_composing;
use crate::theme::tokens::{SP_1, SP_2, palette};

/// The accessible name of the file editor, which has no visible label of its own.
const CONFIG_FILE_NAME: &str = "Config file";

/// How tall the list may grow before it scrolls.
const LIST_MAX_HEIGHT: f32 = 200.0;
const LIST_WIDTH: f32 = 300.0;

/// A list that is showing: what it was made from, so it is never applied to anything else.
struct Open {
    /// The draft it was made from.
    snapshot: String,
    /// Where the cursor was (a character index, as egui counts).
    cursor: usize,
    items: Vec<CompletionItem>,
    selected: usize,
    anchor: usize,
    /// Asked for with Ctrl+Space, so a word with no character yet still lists.
    explicit: bool,
}

#[derive(Default)]
pub(in crate::core_client::features::settings) struct Editor {
    /// The one document analysed last; a draft that did not change is not parsed again.
    analysis: Option<Analysis>,
    /// How many times a text was parsed, for the tests.
    parses: usize,
    open: Option<Open>,
    /// Esc closed the list: it stays closed until the next typed character or Ctrl+Space.
    dismissed: bool,
    /// Where the list was drawn last frame, so a click on it is not taken for leaving the box.
    popup: Option<egui::Rect>,
}

impl Editor {
    /// Forgets the document and any list, for when the draft goes away or is replaced.
    pub(in crate::core_client::features::settings) fn reset(&mut self) {
        self.analysis = None;
        self.open = None;
        self.dismissed = false;
        self.popup = None;
    }

    #[cfg(test)]
    pub(in crate::core_client::features::settings) fn parses(&self) -> usize {
        self.parses
    }

    #[cfg(test)]
    pub(in crate::core_client::features::settings) fn completion_labels(
        &self,
    ) -> Option<Vec<&str>> {
        self.open
            .as_ref()
            .map(|open| open.items.iter().map(|item| item.label.as_str()).collect())
    }

    fn analyse<'a>(
        analysis: &'a mut Option<Analysis>,
        parses: &mut usize,
        text: &str,
    ) -> &'a Analysis {
        if analysis
            .as_ref()
            .is_none_or(|current| current.text() != text)
        {
            *parses += 1;
            *analysis = Some(Analysis::new(text));
        }
        analysis.as_ref().expect("the analysis was just made")
    }

    /// Draws the box over `text` and handles the completion list.
    pub(in crate::core_client::features::settings) fn show(
        &mut self,
        ui: &mut egui::Ui,
        text: &mut String,
    ) {
        let height = ui.available_height();
        let id = ui.scope_id().with("config-file-editor");
        if text.len() > MAX_DOCUMENT_BYTES {
            self.reset();
            ui.add(
                egui::TextEdit::multiline(text)
                    .id(id)
                    .code_editor()
                    .desired_width(f32::INFINITY)
                    .min_size(egui::vec2(0.0, height)),
            )
            .accessible_name(CONFIG_FILE_NAME);
            return;
        }
        let ime_id = id.with("ime-composing");
        let ime = ime_composing(ui, ime_id);
        let focused = ui.memory(|memory| memory.has_focus(id));
        // A selection is not a cursor: no list shows for it, whatever the pointer is over.
        if cursor_of(ui.ctx(), id).is_some_and(|range| range.primary != range.secondary) {
            self.open = None;
        }
        if let Some(open) = &self.open {
            let pointer_on_list = self.popup.is_some_and(|rect| {
                ui.input(|input| {
                    input
                        .pointer
                        .hover_pos()
                        .is_some_and(|pos| rect.contains(pos))
                })
            });
            if open.snapshot != *text || ime || (!focused && !pointer_on_list) {
                self.open = None;
            }
        }

        // Keys first, so the box does not also act on the ones the list takes.
        let mut accepted = None;
        let mut explicit = false;
        if focused && !ime {
            explicit =
                ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::Space));
        }
        if self.open.is_some() && focused && !ime {
            if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                self.open = None;
                self.dismissed = true;
            } else if let Some(open) = &mut self.open {
                let tabs = take_tabs(ui);
                accepted = completion_keys(
                    ui,
                    &open.items,
                    text,
                    &mut open.selected,
                    tabs,
                    ime,
                    focused,
                );
            }
        }
        if let Some(item) = accepted {
            self.accept(ui.ctx(), id, text, &item);
        }

        let typed = ui.input(|input| {
            input.events.iter().any(|event| match event {
                egui::Event::Text(text) => !text.is_empty() && text != "\t",
                egui::Event::Ime(egui::ImeEvent::Commit(text)) => !text.is_empty(),
                _ => false,
            })
        });
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let line_height =
            ui.fonts_mut(|fonts| fonts.row_height(&font)) + ui.spacing().extra_text_line_spacing;
        let plain = ui.visuals().widgets.inactive.text_color();
        let (analysis, parses) = (&mut self.analysis, &mut self.parses);
        let mut layouter =
            |ui: &egui::Ui, buffer: &dyn egui::TextBuffer, wrap_width: f32| -> Arc<egui::Galley> {
                let text = buffer.as_str();
                let job = if text.len() > MAX_DOCUMENT_BYTES {
                    layout_job(text, &[], (font.clone(), line_height), plain, wrap_width)
                } else {
                    let analysis = Self::analyse(analysis, parses, text);
                    layout_job(
                        text,
                        analysis.highlights(),
                        (font.clone(), line_height),
                        plain,
                        wrap_width,
                    )
                };
                ui.fonts_mut(|fonts| fonts.layout_job(job))
            };
        // Esc is the list's while it shows; otherwise the box lets go of focus as before.
        let filter = egui::EventFilter {
            tab: true,
            horizontal_arrows: true,
            vertical_arrows: true,
            escape: self.open.is_some(),
        };
        let output = egui::TextEdit::multiline(text)
            .id(id)
            .code_editor()
            .event_filter(filter)
            .desired_width(f32::INFINITY)
            .min_size(egui::vec2(0.0, height))
            .layouter(&mut layouter)
            .show(ui);
        (*output.response).clone().accessible_name(CONFIG_FILE_NAME);
        let changed = output.response.changed();
        let focused = output.response.has_focus();
        ui.data_mut(|data| data.insert_temp(ime_id, ime && focused));

        let selecting = output
            .cursor_range
            .is_some_and(|range| range.primary != range.secondary);
        if text.len() > MAX_DOCUMENT_BYTES {
            // A paste took the draft over the limit: from here it is a plain box again.
            self.reset();
            return;
        }
        let range = output
            .cursor_range
            .filter(|range| range.primary == range.secondary);
        let cursor = range.map(|range| range.primary.index.0);
        if changed && typed {
            self.dismissed = false;
        }
        if explicit {
            self.dismissed = false;
        }
        match cursor {
            _ if selecting => self.open = None,
            Some(cursor) if focused && !ime => {
                let stale = self
                    .open
                    .as_ref()
                    .is_none_or(|open| open.cursor != cursor || open.snapshot != *text);
                if explicit || (changed && typed) {
                    self.open_at(text, cursor, explicit);
                } else if self.open.is_some() && stale {
                    self.reopen(text, cursor);
                }
            }
            _ if !self.popup_hovered(ui) => self.open = None,
            _ => {}
        }

        self.popup = None;
        let Some(open) = &mut self.open else {
            return;
        };
        let at = output
            .galley
            .pos_from_cursor(CCursor::new(open.cursor))
            .left_bottom();
        let mut picked = None;
        let area = egui::Area::new(id.with("completions"))
            .order(egui::Order::Foreground)
            .fixed_pos(output.galley_pos + at.to_vec2() + egui::vec2(0.0, SP_1))
            .constrain(true)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(LIST_WIDTH);
                    egui::ScrollArea::vertical()
                        .max_height(LIST_MAX_HEIGHT)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            picked = completion_list(ui, &open.items, open.selected);
                        });
                    ui.add_space(SP_2 / 2.0);
                    let hint = if open.items.len() == 1 {
                        "Tab or Enter accepts · Esc closes"
                    } else {
                        "Tab or ↑↓ selects · Enter accepts · Esc closes"
                    };
                    ui.label(
                        egui::RichText::new(hint)
                            .small()
                            .color(palette().TEXT_MUTED),
                    );
                });
            });
        self.popup = Some(area.response.rect);
        if let Some(item) = picked {
            self.accept(ui.ctx(), id, text, &item);
        }
    }

    fn popup_hovered(&self, ui: &egui::Ui) -> bool {
        self.popup.is_some_and(|rect| {
            ui.input(|input| {
                input
                    .pointer
                    .hover_pos()
                    .is_some_and(|pos| rect.contains(pos))
            })
        })
    }

    /// Lists what fits at `cursor` (a character index), or closes the list when nothing does.
    fn open_at(&mut self, text: &str, cursor: usize, explicit: bool) {
        if self.dismissed && !explicit {
            self.open = None;
            return;
        }
        let byte = byte_of(text, cursor);
        let analysis = Self::analyse(&mut self.analysis, &mut self.parses, text);
        let found = complete(analysis, byte, explicit, Catalog::bundled());
        self.open = found.map(|found| self.made(text, cursor, explicit, found));
    }

    /// Updates a list that is showing after the text or the cursor moved: it stays only for the
    /// word it was opened for.
    fn reopen(&mut self, text: &str, cursor: usize) {
        let Some(open) = &self.open else {
            return;
        };
        let (explicit, anchor, selected) = (open.explicit, open.anchor, open.selected);
        let byte = byte_of(text, cursor);
        let analysis = Self::analyse(&mut self.analysis, &mut self.parses, text);
        self.open = complete(analysis, byte, explicit, Catalog::bundled())
            .filter(|found| found.anchor == anchor)
            .map(|found| {
                let mut open = self.made(text, cursor, explicit, found);
                open.selected = selected.min(open.items.len().saturating_sub(1));
                open
            });
    }

    fn made(&self, text: &str, cursor: usize, explicit: bool, found: Completion) -> Open {
        Open {
            snapshot: text.to_owned(),
            cursor,
            anchor: found.anchor,
            items: found.items,
            selected: 0,
            explicit,
        }
    }

    /// Writes `item` into the draft as one edit and leaves the cursor after it, when the list
    /// is still the one the draft and cursor belong to.
    fn accept(
        &mut self,
        ctx: &egui::Context,
        id: egui::Id,
        text: &mut String,
        item: &CompletionItem,
    ) {
        let open = self.open.take();
        let current = cursor_of(ctx, id)
            .filter(|range| range.primary == range.secondary)
            .map(|range| range.primary.index.0);
        let valid = open
            .as_ref()
            .is_some_and(|open| open.snapshot == *text && Some(open.cursor) == current)
            && item.range.start <= item.range.end
            && text.is_char_boundary(item.range.start)
            && text.is_char_boundary(item.range.end.min(text.len()))
            && item.range.end <= text.len();
        if !valid {
            return;
        }
        text.replace_range(item.range.clone(), &item.replacement);
        let end = item.range.start + item.replacement.len();
        let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(CCursorRange::one(CCursor::new(
                text[..end].chars().count(),
            ))));
        state.store(ctx, id);
        ctx.memory_mut(|memory| memory.request_focus(id));
        ctx.request_repaint();
    }
}

fn cursor_of(ctx: &egui::Context, id: egui::Id) -> Option<CCursorRange> {
    egui::text_edit::TextEditState::load(ctx, id).and_then(|state| state.cursor.char_range())
}

/// The byte offset of a character index (the end of the text when it is past it).
fn byte_of(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(byte, _)| byte)
}

/// The Tab presses of this frame (`true` with Shift), taken so the box does not also indent.
fn take_tabs(ui: &egui::Ui) -> Vec<bool> {
    ui.input_mut(|input| {
        let mut tabs = Vec::new();
        input.events.retain(|event| match event {
            egui::Event::Key {
                key: egui::Key::Tab,
                pressed,
                repeat,
                modifiers,
                ..
            } if modifiers.is_none() || modifiers.shift_only() => {
                if *pressed && !repeat {
                    tabs.push(modifiers.shift);
                }
                false
            }
            egui::Event::Text(text) | egui::Event::Ime(egui::ImeEvent::Commit(text))
                if text == "\t" =>
            {
                false
            }
            _ => true,
        });
        tabs
    })
}
