//! What the conversation's artifact cards and the browser feature say to each other about the
//! one live page of the window.
//!
//! A card names itself by where it is drawn ([`CardKey`]), never by the artifact it shows: the
//! same artifact may be presented twice, and only the card that was pressed becomes the page.
//! The feature hands the cards a read-only [`InlineView`]; the cards answer with
//! [`InlineSignal`]s, which the shell takes after the conversation is drawn and gives back to
//! the feature. Nothing here sends anything or holds a lock.
// In the wasm32 build no page runs: only the cards use these types, and what the feature reads
// of them is not compiled.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]
use egui::{Event, Pos2, Rect, Response, TextureHandle, Ui, vec2};
use workbench_protocol::namespaces::artifacts::ArtifactRef;

use super::shell::Effect;

/// The size a page is to be laid out at, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageSize {
    pub width: u32,
    pub height: u32,
}

/// Where a card is drawn: its row (run and position in it) and its place in the presentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardKey {
    pub run: String,
    pub index: u64,
    pub item: usize,
}

/// How far the live page of the card has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage<'a> {
    /// Waiting for the page to be read, handed to the renderer and shown for the first time.
    Loading,
    /// The page runs; frames arrive while the card is in view.
    Live,
    /// Gone for good; opening it again is the person's decision.
    Lost(&'a str),
    /// No renderer can run the page here.
    Unavailable(&'a str),
}

/// The live page of the window as the card that holds it draws it.
#[derive(Clone, Copy)]
pub struct InlineView<'a> {
    pub card: &'a CardKey,
    pub stage: Stage<'a>,
    /// The latest frame of the page, while one is on screen.
    pub frame: Option<&'a TextureHandle>,
    /// The picture the card showed before it became live.
    pub still: Option<&'a TextureHandle>,
    /// The page is shown enlarged in the window's modal; its card holds the place.
    pub enlarged: bool,
    /// Names this page as it is now: another for every page and for every enlargement, so what a
    /// card kept about an earlier one is never taken for this one's.
    pub epoch: u64,
}

/// What a conversation tells its cards about the live page: that a card may become it, and
/// which card is it now. Only the thread transcript of the Conversation tab has one.
#[derive(Clone, Copy, Default)]
pub struct InlineHost<'a> {
    pub live: Option<InlineView<'a>>,
    /// A renderer can run a page in this window, worked out for the frame being drawn. Without
    /// one a card offers no live page, and a press opens the artifact in the pane as Open does.
    pub can_run: bool,
}

/// Where the page is on screen and where the pointer is, for turning input into the page's.
#[derive(Clone, Copy, Debug)]
pub struct PageSurface {
    pub rect: Rect,
    /// The pointer is over the page and the page has the keyboard.
    pub hovered: bool,
    pub time: f64,
    pub hover_pos: Option<Pos2>,
}

/// What the live card said in one frame.
#[derive(Clone, Debug)]
pub struct Declared {
    pub card: CardKey,
    /// The page is in view (a part of at least 8 points each way).
    pub visible: bool,
    pub focused: bool,
    pub surface: Option<PageSurface>,
    pub events: Vec<Event>,
    /// The size the page is to be laid out at: the card's frame.
    pub viewport: PageSize,
}

#[derive(Clone, Debug)]
pub enum InlineSignal {
    /// A still picture was pressed: that card becomes the live page.
    Activate {
        card: CardKey,
        artifact: ArtifactRef,
        viewport: PageSize,
    },
    Declared(Box<Declared>),
    /// "Stop live page" was pressed: the card shows its still picture again.
    Stop,
    /// "Open again" was pressed on a page that was lost.
    Reopen,
    /// A card's Expand was pressed: the page of that card is shown in the window's modal. A page
    /// that already runs in the card is moved, not made again.
    Enlarge {
        card: CardKey,
        artifact: ArtifactRef,
        /// The size the modal gives the page.
        viewport: PageSize,
    },
    /// The modal was closed: the page stays where it runs, in its card.
    Shrink,
}

/// The signals the cards sent in this frame, taken out of `effects`.
pub fn take_signals(effects: &mut Vec<Effect>) -> Vec<InlineSignal> {
    let mut signals = Vec::new();
    let mut rest = Vec::with_capacity(effects.len());
    for effect in effects.drain(..) {
        match effect {
            Effect::Inline(signal) => signals.push(signal),
            other => rest.push(other),
        }
    }
    *effects = rest;
    signals
}

fn page_focus_key() -> egui::Id {
    egui::Id::unique("core-browser-page-focus")
}

fn inline_focus_key() -> egui::Id {
    egui::Id::unique("core-inline-page-focus")
}

fn marked_focused(ctx: &egui::Context, key: egui::Id) -> bool {
    ctx.data(|data| data.get_temp::<egui::Id>(key))
        .is_some_and(|id| ctx.memory(|memory| memory.has_focus(id)))
}

/// Whether a preview page (the pane's or the live card's) has the keyboard: a page keeps its
/// own Ctrl+F.
pub(in crate::core_client) fn page_has_focus(ctx: &egui::Context) -> bool {
    marked_focused(ctx, page_focus_key()) || marked_focused(ctx, inline_focus_key())
}

/// Whether the live page of the conversation has the keyboard. The conversation then stays
/// where the person has it instead of following its end.
pub(in crate::core_client) fn inline_page_has_focus(ctx: &egui::Context) -> bool {
    marked_focused(ctx, inline_focus_key())
}

/// The egui side of a page that takes the keyboard: a press gives it the focus, the keys egui
/// would use to move the focus are the page's, and the input method follows `rect`. True when
/// the page has the focus. `inline` says which page it is.
pub(in crate::core_client) fn focus_page(
    ui: &mut Ui,
    response: &Response,
    rect: Rect,
    inline: bool,
) -> bool {
    if response.clicked() || response.drag_started() {
        response.request_focus();
    }
    let focused = response.has_focus();
    if focused {
        let key = if inline {
            inline_focus_key()
        } else {
            page_focus_key()
        };
        ui.ctx().data_mut(|data| data.insert_temp(key, response.id));
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });
        ui.ctx().output_mut(|output| {
            output.ime = Some(egui::output::IMEOutput {
                purpose: egui::IMEPurpose::Normal,
                rect,
                cursor_rect: Rect::from_min_size(rect.min, vec2(1.0, 16.0)),
                should_interrupt_composition: false,
            })
        });
    }
    focused
}
