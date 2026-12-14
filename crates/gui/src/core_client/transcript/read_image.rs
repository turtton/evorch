//! The image a successful `read` call returned, shown in its card.
//!
//! The card names the file in its details, which reach the client as the display text of the
//! history (one `key: value` line per entry, strings as they are): `path` and `media_type`. The
//! picture is drawn from that file through the bounded loader the file viewer uses (size, side
//! and pixel limits, decoded on a thread of its own), and only once the card has been in view.
//! Only an absolute path is shown: the client knows no working folder to resolve another one
//! against. What cannot be loaded, and every browser build (which has no local files), leaves the
//! card with its text.
use std::path::PathBuf;

use egui::{Id, Rect, Ui, vec2};
use workbench_protocol::views::{MessageContent, ToolCallStatus, ToolCallView};

use crate::panes::file_viewer::{image_uri, install_image_loader};
use crate::theme::text::muted;
use crate::theme::tokens::{FONT_SMALL, SP_1};

const MAX_WIDTH: f32 = 640.0;
const MAX_HEIGHT: f32 = 480.0;
/// The place held for the image until it is first in view and loaded.
const PLACEHOLDER_HEIGHT: f32 = 24.0;

/// The value of the first `key: value` line of the details text.
fn field<'a>(details: &'a str, key: &str) -> Option<&'a str> {
    details
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
}

/// The local file a finished `read` call returned as an image.
pub fn image_path(tool: &ToolCallView) -> Option<PathBuf> {
    if tool.tool_name != "read" || tool.status != ToolCallStatus::Succeeded {
        return None;
    }
    let Some(MessageContent::Inline { text }) = &tool.detail else {
        return None;
    };
    let is_image = field(text, "media_type").is_some_and(|media| media.starts_with("image/"));
    let path = PathBuf::from(field(text, "path")?);
    (is_image && path.is_absolute()).then_some(path)
}

/// Draws the picture of `tool` if it is a `read` that returned an image and the file can be
/// shown; anything else draws nothing.
pub(super) fn show(ui: &mut Ui, tool: &ToolCallView) {
    let Some(path) = image_path(tool) else {
        return;
    };
    let Some(uri) = image_uri(&path) else {
        return;
    };
    let ctx = ui.ctx().clone();
    install_image_loader(&ctx);
    ui.add_space(SP_1);
    let width = ui.available_width().min(MAX_WIDTH);
    // Nothing is read for a card that was never in view; one that was keeps its picture, so
    // scrolling it away does not change the height of what is above the view.
    let seen = Id::unique(("read-image-seen", &uri));
    let place = Rect::from_min_size(ui.cursor().min, vec2(width, PLACEHOLDER_HEIGHT));
    if !ctx
        .data(|data| data.get_temp::<bool>(seen))
        .unwrap_or(false)
    {
        if !ui.is_rect_visible(place) {
            ui.allocate_space(place.size());
            return;
        }
        ctx.data_mut(|data| data.insert_temp(seen, true));
    }
    let size = vec2(width, MAX_HEIGHT);
    let image = egui::Image::new(uri.as_str())
        .maintain_aspect_ratio(true)
        .max_size(size);
    match image.load_for_size(&ctx, size) {
        Ok(egui::load::TexturePoll::Ready { .. }) => {
            ui.add(image);
        }
        Ok(egui::load::TexturePoll::Pending { .. }) => {
            ui.label(muted("Loading image…").size(FONT_SMALL));
        }
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests;
