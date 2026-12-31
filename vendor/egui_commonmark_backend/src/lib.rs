//! Shared code for egui_commonmark and egui_commonmark_macro. Breaking changes will happen and
//! should ideally not be relied upon. Only items that can been seen in this documentation
//! can be safely used directly.

#[doc(hidden)]
pub mod alerts;
#[doc(hidden)]
pub mod elements;
#[doc(hidden)]
pub mod misc;
#[doc(hidden)]
pub mod pulldown;
#[doc(hidden)]
pub mod search;

#[cfg(feature = "embedded_image")]
mod data_url_loader;

// For ease of use in proc macros
#[doc(hidden)]
pub use {
    alerts::{Alert, AlertBundle, alert_ui},
    // Pretty much every single element in this module is used by the proc macros
    elements::*,
    misc::{CodeBlock, CommonMarkOptions, Image, Link, prepare_show},
};

// The only structs that may be used directly. (If one does not need egui_commonmark)
pub use misc::CommonMarkCache;
#[cfg(feature = "regex")]
pub use misc::SearchOptions;

pub mod text_observer;

#[cfg(feature = "better_syntax_highlighting")]
pub use syntect;

/// Takes [`egui::Ui`], the math text to be rendered and whether it is inline
pub type RenderMathFn = dyn Fn(&mut egui::Ui, &str, bool);
/// Takes [`egui::Ui`] and the html text to be rendered/used
pub type RenderHtmlFn<'a> = dyn Fn(&mut egui::Ui, &str) + 'a;
/// Takes [`egui::Ui`] and the code block text to be rendered/used
pub type RenderCodeBlockFn = dyn Fn(&mut egui::Ui, String);
/// Takes [`egui::Ui`] of a link's context menu and the link destination
pub type RenderLinkMenuFn = dyn Fn(&mut egui::Ui, &str);
/// Takes a link destination and says whether it may be drawn as a clickable link
pub type LinkFilterFn = dyn Fn(&str) -> bool;

/// One piece of the text a viewer draws, handed to a [`TextMarksFn`] in the order the
/// viewer draws it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextPiece<'a> {
    /// Text drawn as it is: a run of one style, a link's text, the content of a code block.
    Text(&'a str),
    /// A soft line break, drawn as one space.
    Space,
    /// The start or end of a block, a hard line break or a rule: the text on either side
    /// is not one run.
    Break,
}

/// A byte range of a [`TextPiece`] to draw with a background, the color of the text on it
/// (`None` keeps the color the text has), and whether the viewer should scroll it into view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextMark {
    pub range: std::ops::Range<usize>,
    pub fill: egui::Color32,
    pub color: Option<egui::Color32>,
    pub reveal: bool,
}

/// Takes each piece of text the viewer draws, in drawing order, and says which parts of
/// it to mark. Text inside an image, which is only shown as a tooltip, is not offered.
pub type TextMarksFn<'a> = dyn Fn(TextPiece<'_>) -> Vec<TextMark> + 'a;
