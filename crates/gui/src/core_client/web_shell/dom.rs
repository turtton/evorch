//! The page's text inputs, for the Web (plan v3 §2.5, B).
//!
//! A browser tab gives egui's own text edit no keyboard, so every text a person types on the Web
//! goes through an element of the page (`<textarea>` or `<input>`) that sits over the canvas where
//! egui laid the field out. The element is the page's; the text it holds is mirrored into the
//! `String` the pane owns, and what the pane writes into that `String` (a cleared composer, a
//! restored message) is mirrored back. The elements, and the buttons that stay pressed without
//! taking the keyboard from them (Send, Paste), are made and moved by a [`DomHost`]: the browser's
//! (`browser::dom`) or, in the tests of the desktop, [`fake::FakeDom`].
//!
//! Key events of an element are not handed to egui. What a pane needs of them is reported:
//! `submitted` (Ctrl/Cmd+Enter in a multi-line field, Enter in a single line, never while an IME
//! conversion is open) and the few keys a bar or a list of the page answers to (Enter, Escape, the
//! arrows of a single line, and the chords Ctrl/Cmd+K and Ctrl/Cmd+F), which a pane asks for with
//! [`consume_key`].
use std::cell::RefCell;
use std::rc::Rc;

use egui::{Color32, Id, Modifiers, Rect, Response, Sense, Ui, vec2};

use crate::theme::tokens::{self, *};

/// One line or several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Single,
    Multiline,
}

/// How an element looks. Everything is taken from the theme's tokens when the field is drawn; the
/// page sets it through the CSSOM, never as an inline style attribute (the page's policy refuses
/// those).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub fill: Color32,
    pub text: Color32,
    pub border: Color32,
    pub radius: u8,
    /// In CSS pixels: never below [`WEB_INPUT_FONT`], or iOS zooms the page on focus.
    pub font_px: f32,
    pub pad_x: f32,
    pub pad_y: f32,
    /// The text of a button that is the primary action.
    pub accent: Color32,
    pub accent_text: Color32,
}

impl Look {
    /// The look of a field of one line in a row [`ROW_COMPACT`] high (a bar, a list's filter).
    pub fn line() -> Self {
        let height = WEB_INPUT_FONT * LINE_HEIGHT + 2.0 * STATUS_STROKE;
        Self {
            pad_y: ((ROW_COMPACT - height) / 2.0).max(0.0),
            ..Self::field()
        }
    }

    /// The look of the input fields of the current preset.
    pub fn field() -> Self {
        let p = tokens::palette();
        Self {
            fill: p.INPUT,
            text: p.TEXT,
            border: p.BORDER,
            radius: R_SM,
            font_px: WEB_INPUT_FONT,
            pad_x: SP_3,
            pad_y: SP_2,
            accent: p.ACCENT,
            accent_text: p.ACCENT_FG,
        }
    }
}

/// A field, as the page is told of it each frame it is drawn.
#[derive(Debug, Clone)]
pub struct FieldSpec<'a> {
    pub key: &'a str,
    /// Where egui laid it out, in points.
    pub rect: Rect,
    /// The part of `rect` that is not clipped away, in points; empty when none of it shows.
    pub shown: Rect,
    pub kind: Kind,
    /// The text the pane holds.
    pub text: &'a str,
    pub hint: &'a str,
    /// The accessible name.
    pub label: &'a str,
    /// Take the keyboard focus now.
    pub focus: bool,
    /// Select the text when the focus is taken (a bar that was opened over what it held).
    pub select: bool,
    /// Measure the text height for a field that grows with its text.
    pub measure_content: bool,
    pub look: Look,
    /// The element takes no input: its value is `text`, and nothing typed, pasted or submitted
    /// in it is reported. What was pending on it when it became read-only is dropped.
    pub read_only: bool,
    /// Drawn dimmed, as everything is while the window is not connected.
    pub faded: bool,
}

/// What the page says of a field since the last frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FieldReport {
    /// The text, when the person changed it since the last frame.
    pub text: Option<String>,
    pub focused: bool,
    /// An IME conversion is open.
    pub composing: bool,
    /// Ctrl/Cmd+Enter of a multi-line field, or Enter of a single line, outside a conversion.
    pub submitted: bool,
    /// The height of the text in points, for a field that grows with it.
    pub content_height: f32,
}

/// The picture of a round button of the page. The page draws it as an SVG made with DOM calls
/// (no style attribute, no inline markup), so the page's policy is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Send,
    Queue,
    Stop,
    Paste,
    Play,
    /// A turning arc, for a button whose action is under way.
    Progress,
}

/// A button of the page that does not take the keyboard from the field that has it (its
/// `pointerdown` is cancelled, as the focus moves on `mousedown`).
#[derive(Debug, Clone)]
pub struct ButtonSpec<'a> {
    pub key: &'a str,
    pub rect: Rect,
    pub shown: Rect,
    /// The accessible name and the tooltip; with an `icon` it is also the whole of the text.
    pub label: &'a str,
    pub enabled: bool,
    pub primary: bool,
    pub look: Look,
    /// Pressing it reads the clipboard into this field, at the caret.
    pub paste_into: Option<&'a str>,
    /// A round button of this picture instead of the label's text.
    pub icon: Option<Icon>,
    /// Drawn in the colours of a stop.
    pub danger: bool,
    /// A count on the corner of the button.
    pub badge: Option<usize>,
    /// What a press of the button acts on (the run or thread it was drawn for). A press whose
    /// button was drawn for another target by the time the command is made is dropped.
    pub target: Option<&'a str>,
    /// How far `rect` reaches past the drawn button on each side: the part that only takes presses.
    pub inset: f32,
    /// What a press started is under way: the button is off, keeps its colours and spins.
    pub busy: bool,
    /// Drawn dimmed: off for a reason other than a send under way.
    pub faded: bool,
}

/// A key of an element that a pane asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub key: egui::Key,
    pub modifiers: Modifiers,
}

/// What makes and moves the page's elements.
pub trait DomHost {
    /// Consumes a pending edit, including a paste committed as the field was hidden.
    fn take_text(&self, key: &str, current: &str) -> Option<String>;
    /// A message of `field` goes out, now: the field becomes read-only, `send` busy and `paste`
    /// off, before the next frame draws them so.
    fn hold(&self, field: &str, send: &str, paste: &str);
    /// Retires a field and any pending submit before reusing their keys.
    /// `submit` is empty for a line without a separate submit button.
    /// Returns any final edit from the old field.
    fn release_field(&self, key: &str, submit: &str, current: &str) -> Option<String>;
    /// Called for each field drawn in this frame.
    fn field(&self, spec: &FieldSpec<'_>) -> FieldReport;
    /// Called for each button drawn in this frame; whether it was pressed since the last frame.
    fn button(&self, spec: &ButtonSpec<'_>) -> bool;
    /// The keys pressed in the elements since the last frame (see the module docs).
    fn take_keys(&self) -> Vec<Key>;
    /// The frame is drawn: what was not drawn in it is hidden.
    fn end_frame(&self);
    /// The key of the field that has the keyboard focus.
    fn focused(&self) -> Option<String>;
}

thread_local! {
    static HOST: RefCell<Option<Rc<dyn DomHost>>> = const { RefCell::new(None) };
}

/// Makes `host` the page's elements. The page installs it once; a test installs a fake.
pub fn install(host: Rc<dyn DomHost>) {
    HOST.with(|slot| *slot.borrow_mut() = Some(host));
}

/// Takes the page's elements away (the tests of the desktop end with it).
pub fn uninstall() {
    HOST.with(|slot| *slot.borrow_mut() = None);
}

fn host() -> Option<Rc<dyn DomHost>> {
    HOST.with(|slot| slot.borrow().clone())
}

/// Whether text goes through the page's elements in this frame: on the Web, once the page has
/// installed them. Without them (and on the desktop) the panes draw egui's own text edit.
pub fn available(ctx: &egui::Context) -> bool {
    super::is_web(ctx) && host().is_some()
}

/// Reads a pending browser edit without changing the field's size, focus, or submit event.
/// The desktop never has a page input to sample.
pub fn sync_text(ctx: &egui::Context, key: &str, current: &str) -> Option<String> {
    if !super::is_web(ctx) {
        return None;
    }
    host()?.take_text(key, current)
}

/// See [`DomHost::hold`].
pub fn hold(field: &str, send: &str, paste: &str) {
    if let Some(host) = host() {
        host.hold(field, send, paste);
    }
}

pub fn release_field(
    ctx: &egui::Context,
    key: &str,
    submit: &str,
    current: &str,
) -> Option<String> {
    if !super::is_web(ctx) {
        return None;
    }
    host()?.release_field(key, submit, current)
}

/// egui reserves a second paint for a zero-delay request. A positive delay of a nanosecond
/// still wakes the next Web RAF, but does not reserve a second paint.
#[track_caller]
pub(super) fn request_single_repaint(ctx: &egui::Context) {
    ctx.request_repaint_after(std::time::Duration::from_nanos(1));
}

const KEYS: &str = "core-client-web-dom-keys";

/// Starts a frame: the keys pressed in the page's elements since the last one become what
/// [`consume_key`] answers.
pub(in crate::core_client) fn begin_frame(ctx: &egui::Context) {
    let Some(host) = host() else { return };
    let keys = host.take_keys();
    ctx.data_mut(|data| data.insert_temp(Id::unique(KEYS), keys));
}

/// Ends a frame: the elements that were not drawn in it are hidden, and the keys nobody asked for
/// are dropped.
pub(in crate::core_client) fn end_frame(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove::<Vec<Key>>(Id::unique(KEYS)));
    if let Some(host) = host() {
        host.end_frame();
    }
}

/// Whether `key` with exactly `modifiers` was pressed in an element of the page since the last
/// frame; asking takes it. A pane asks next to egui's own `consume_key`.
pub fn consume_key(ctx: &egui::Context, modifiers: Modifiers, key: egui::Key) -> bool {
    if host().is_none() {
        return false;
    }
    ctx.data_mut(|data| {
        let keys = data.get_temp_mut_or_default::<Vec<Key>>(Id::unique(KEYS));
        let at = keys.iter().position(|pressed| {
            pressed.key == key && modifiers_match(pressed.modifiers, modifiers)
        });
        at.map(|at| keys.remove(at)).is_some()
    })
}

/// [`consume_key`], and egui's own `consume_key` for the keys the canvas gets: both are asked, so
/// that neither leaves the press behind.
pub fn consume_key_any(ctx: &egui::Context, modifiers: Modifiers, key: egui::Key) -> bool {
    let canvas = ctx.input_mut(|input| input.consume_key(modifiers, key));
    let page = consume_key(ctx, modifiers, key);
    canvas || page
}

fn modifiers_match(pressed: Modifiers, wanted: Modifiers) -> bool {
    pressed.shift == wanted.shift
        && pressed.alt == wanted.alt
        && (pressed.command || pressed.ctrl) == (wanted.command || wanted.ctrl)
}

/// Where a field is, and how much of it shows.
fn shown(ui: &Ui, rect: Rect) -> Rect {
    if !ui.is_visible() || !ui.is_rect_visible(rect) {
        return Rect::NOTHING;
    }
    let clipped = rect.intersect(ui.clip_rect());
    // Something laid over the field (a menu, a dialog of another layer) hides it: the element
    // of the page is above the whole canvas and would show through.
    let covered = [clipped.center(), clipped.left_top(), clipped.right_bottom()]
        .into_iter()
        .any(|at| {
            ui.ctx()
                .layer_id_at(at)
                .is_some_and(|layer| layer != ui.layer_id() && layer.order >= ui.layer_id().order)
        });
    if covered { Rect::NOTHING } else { clipped }
}

/// What drawing a field gave.
pub struct Edit {
    /// The field's rectangle, for the layout around it.
    pub response: Response,
    /// The person changed the text in this frame.
    pub changed: bool,
    pub focused: bool,
    /// The person pressed the field's submit key (see [`FieldReport::submitted`]).
    pub submitted: bool,
    pub composing: bool,
    /// The height of the text, in points (see [`FieldReport::content_height`]).
    pub content_height: f32,
}

/// What a field is drawn with.
pub struct Field<'a> {
    pub key: &'a str,
    pub kind: Kind,
    pub hint: &'a str,
    pub label: &'a str,
    pub focus: bool,
    pub select: bool,
    measure_content: bool,
    pub look: Look,
    read_only: bool,
    faded: bool,
}

impl<'a> Field<'a> {
    pub fn new(key: &'a str, kind: Kind, label: &'a str) -> Self {
        Self {
            key,
            kind,
            hint: "",
            label,
            focus: false,
            select: false,
            measure_content: false,
            look: Look::field(),
            read_only: false,
            faded: false,
        }
    }

    /// A field of one line in a row [`ROW_COMPACT`] high.
    pub fn line(key: &'a str, label: &'a str) -> Self {
        Self {
            look: Look::line(),
            ..Self::new(key, Kind::Single, label)
        }
    }

    #[must_use]
    pub fn select_all(mut self, select: bool) -> Self {
        self.select = select;
        self
    }

    #[must_use]
    pub fn hint(mut self, hint: &'a str) -> Self {
        self.hint = hint;
        self
    }

    #[must_use]
    pub fn focus(mut self, focus: bool) -> Self {
        self.focus = focus;
        self
    }

    /// See [`FieldSpec::read_only`].
    #[must_use]
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// See [`FieldSpec::faded`].
    #[must_use]
    pub fn faded(mut self, faded: bool) -> Self {
        self.faded = faded;
        self
    }

    /// Report the content height to the caller so it can grow this field.
    pub fn measure_content(mut self) -> Self {
        self.measure_content = true;
        self
    }

    /// Draws the field in the space `size` of `ui`, mirroring `text` with the page's element.
    pub fn show(self, ui: &mut Ui, text: &mut String, size: egui::Vec2) -> Edit {
        let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
        self.show_in(ui, text, rect, response)
    }

    /// Draws the field in `rect`, which the caller laid out (and made `response` for).
    pub fn show_in(self, ui: &Ui, text: &mut String, rect: Rect, response: Response) -> Edit {
        let host = host().expect("a field is drawn only where the page's elements exist");
        let report = host.field(&FieldSpec {
            key: self.key,
            rect,
            shown: shown(ui, rect),
            kind: self.kind,
            text,
            hint: self.hint,
            label: self.label,
            focus: self.focus,
            select: self.select,
            measure_content: self.measure_content,
            look: self.look,
            read_only: self.read_only,
            faded: self.faded,
        });
        let mut changed = false;
        if !self.read_only
            && let Some(new) = report.text
            && *text != new
        {
            *text = new;
            changed = true;
        }
        let submitted = report.submitted && !self.read_only;
        if changed || submitted || report.composing != self.composing_before(ui) {
            request_single_repaint(ui.ctx());
        }
        ui.data_mut(|data| data.insert_temp(composing_id(self.key), report.composing));
        Edit {
            response,
            changed,
            focused: report.focused,
            submitted,
            composing: report.composing,
            content_height: report.content_height,
        }
    }

    fn composing_before(&self, ui: &Ui) -> bool {
        ui.data(|data| data.get_temp::<bool>(composing_id(self.key)))
            .unwrap_or(false)
    }
}

fn composing_id(key: &str) -> Id {
    Id::unique(("core-client-web-dom-composing", key))
}

/// What a field of one line gave: the [`Edit`], and whether it lost the focus in this frame.
pub struct Line {
    pub edit: Edit,
    pub blurred: bool,
}

fn line_focus_id(key: &str) -> Id {
    Id::unique(("core-client-web-dom-focused", key))
}

/// The dock's field is about to be hidden by a change of layout, not by the person finishing
/// the edit. Keep the pending text and resume focus if it owned the keyboard and no other field
/// took it. Forget the previous focus sample so that hiding is not a commit on return.
pub fn suspend_line(ctx: &egui::Context, key: &str, text: &mut String, focus: &mut bool) {
    if let Some(host) = host() {
        let pending = match host.focused().as_deref() {
            Some(owner) if owner == key => {
                *focus = true;
                host.take_text(key, text)
            }
            Some(_) => {
                *focus = false;
                // The hidden element can also have a pending focus request of its own.
                // Retire it without ending the pane's draft.
                host.release_field(key, "", text)
            }
            None => host.take_text(key, text),
        };
        if let Some(pending) = pending {
            *text = pending;
        }
        ctx.data_mut(|data| data.remove::<bool>(line_focus_id(key)));
    }
}

/// A field of one line of `width` for a pane that has no sheet of its own: the page's element
/// where there is one, `None` where the pane draws egui's own text edit.
pub fn line(
    ui: &mut Ui,
    (key, label, hint): (&str, &str, &str),
    focus: bool,
    text: &mut String,
    width: f32,
) -> Option<Line> {
    if !available(ui.ctx()) {
        return None;
    }
    let edit = Field::line(key, label).hint(hint).focus(focus).show(
        ui,
        text,
        egui::vec2(width, ROW_COMPACT),
    );
    let id = line_focus_id(key);
    let was = ui.data_mut(|data| {
        let was = data.get_temp::<bool>(id).unwrap_or(false);
        data.insert_temp(id, edit.focused);
        was
    });
    Some(Line {
        blurred: was && !edit.focused,
        edit,
    })
}

/// Whether an IME conversion is open in the field `key` as of its last frame.
pub fn composing(ctx: &egui::Context, key: &str) -> bool {
    ctx.data(|data| data.get_temp::<bool>(composing_id(key)))
        .unwrap_or(false)
}

/// Draws a button of the page in `size` of `ui`; whether it was pressed. A button of the page does
/// not take the keyboard from the field that has it.
pub fn button(ui: &mut Ui, spec: Button<'_>, size: egui::Vec2) -> bool {
    let (drawn, _) = ui.allocate_exact_size(size, Sense::hover());
    let inset = if spec.icon.is_some() {
        WEB_HIT_SLOP
    } else {
        0.0
    };
    let rect = drawn.expand(inset);
    let host = host().expect("a button is drawn only where the page's elements exist");
    let mut look = Look::field();
    if spec.danger {
        let p = tokens::palette();
        look.fill = p.ERROR_SURFACE;
        look.text = p.ERROR_FG;
        look.border = p.ERROR_FG;
    }
    host.button(&ButtonSpec {
        key: spec.key,
        rect,
        shown: shown(ui, rect),
        label: spec.label,
        enabled: spec.enabled,
        primary: spec.primary,
        look,
        paste_into: spec.paste_into,
        icon: spec.icon,
        danger: spec.danger,
        badge: spec.badge,
        target: spec.target,
        inset,
        busy: spec.busy,
        faded: !ui.is_enabled() || (!spec.enabled && !spec.busy && !spec.held),
    })
}

/// What a page button is drawn with.
pub struct Button<'a> {
    pub key: &'a str,
    pub label: &'a str,
    pub enabled: bool,
    pub primary: bool,
    pub paste_into: Option<&'a str>,
    pub icon: Option<Icon>,
    pub danger: bool,
    pub badge: Option<usize>,
    pub target: Option<&'a str>,
    /// See [`ButtonSpec::busy`].
    pub busy: bool,
    /// Off only because a send is under way: not dimmed.
    pub held: bool,
}

/// The line height of the page's inputs, as a multiple of their font size.
pub const LINE_HEIGHT: f32 = 1.4;

/// The height of a field of `rows` lines of text with the padding of [`Look::field`].
pub fn field_height(rows: f32) -> f32 {
    rows * WEB_INPUT_FONT * LINE_HEIGHT + 2.0 * (SP_2 + STATUS_STROKE)
}

/// The size of the page's round, icon-only button as drawn. Presses are taken [`WEB_HIT_SLOP`]
/// further out on each side, so the button is a touch target all the same.
pub fn round_button_size() -> egui::Vec2 {
    vec2(WEB_CONTROL, WEB_CONTROL)
}

/// The padding above and below the text of the composer's field.
pub const COMPOSER_FIELD_PAD_Y: f32 = 6.0;

/// The height of the composer's field of `rows` lines of text.
pub fn composer_field_height(rows: f32) -> f32 {
    rows * WEB_INPUT_FONT * LINE_HEIGHT + 2.0 * (COMPOSER_FIELD_PAD_Y + STATUS_STROKE)
}

/// The size of the page's button for `label`: its text and the padding of a touch target.
pub fn button_size(ctx: &egui::Context, label: &str) -> egui::Vec2 {
    let font = egui::FontId::proportional(WEB_INPUT_FONT);
    let width = ctx.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(label.to_owned(), font, Color32::WHITE)
            .size()
            .x
    });
    vec2((width + 2.0 * SP_3).max(TOUCH_TARGET), TOUCH_TARGET)
}

#[cfg(test)]
pub mod fake;
