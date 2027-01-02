//! The page's text inputs in a browser tab: the [`DomHost`] that makes the `<textarea>`,
//! `<input>` and `<button>` elements and keeps them over the rectangles egui laid out.
//!
//! The elements are added to the stage next to the canvas. Everything about how they look is set
//! through the CSSOM (`element.style.setProperty`), never as a `style` attribute, and nothing is
//! written as inline script: the policy of the page allows neither (K2). Their colours, sizes and
//! radii come from the theme's tokens with each field ([`Look`]); the text is never below 16px, or
//! iOS zooms the page when one takes the focus.
//!
//! Key events stop at the element: egui never sees them. What a pane needs is reported (see
//! [`crate::core_client::web_shell::dom`]). A button cancels `pointerdown` and `mousedown`, so
//! pressing it does not take the focus (and the on-screen keyboard) from the field it acts on (B4).
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use egui::{Color32, Modifiers, Rect};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use web_sys::{
    Event, EventTarget, HtmlElement, HtmlInputElement, HtmlTextAreaElement, InputEvent,
    KeyboardEvent,
};

use crate::core_client::web_shell::compact;
use crate::core_client::web_shell::dom::{
    self, ButtonSpec, DomHost, FieldReport, FieldSpec, Key, Kind, LINE_HEIGHT, Look,
};
use crate::theme::tokens::STATUS_STROKE;

const FONT_FAMILY: &str = "Inter, system-ui, -apple-system, \"Segoe UI\", sans-serif";

/// The attribute of a page button that names what a press of it acts on.
const TARGET_ATTRIBUTE: &str = "data-evorch-target";

/// What the events of an element leave for the next frame.
#[derive(Default)]
struct Events {
    /// The person typed, or something was pasted: the element's text is the pane's.
    dirty: Cell<bool>,
    /// The resizable textarea fit its contents at the last host layout.
    resize_on_overflow: Cell<bool>,
    composing: Cell<bool>,
    focused: Cell<bool>,
    submitted: Cell<bool>,
    pressed: Cell<bool>,
    /// The name the button showed when it was pressed: a press that is read after the button
    /// changed (Queue turned into Stop) is not a press of the button now shown.
    pressed_as: RefCell<Option<String>>,
    /// What the button was drawn for when the pointer went down, and when the click came: the
    /// command is made on the next frame, so a press is the button's only if it was drawn for the same
    /// target then too.
    down_target: RefCell<Option<String>>,
    pressed_target: RefCell<Option<String>>,
    live: Cell<bool>,
    mount: Cell<u64>,
    deferred_paste: RefCell<Vec<String>>,
    /// The element is read-only: nothing that happens in it is an edit or a submit.
    locked: Cell<bool>,
}

type Listener = Closure<dyn FnMut(Event)>;

struct Element {
    node: HtmlElement,
    events: Rc<Events>,
    /// The key of the field a paste button writes to.
    target: Rc<RefCell<Option<String>>>,
    /// What was last set on the element, so that an unchanged one costs no style change.
    applied: RefCell<String>,
    /// The text the height was last measured for, and the width.
    measured: RefCell<(String, f32)>,
    content_height: Cell<f32>,
    editor_geometry: Cell<Option<EditorGeometry>>,
    /// The focus was asked for and the element has not been shown yet (egui lays a new popup out
    /// in a frame that is not drawn): `Some(select)` until it takes the focus.
    focus_wanted: Cell<Option<bool>>,
    /// Whether the current pass placed the field inside its clip rectangle.
    shown: Cell<bool>,
    /// A paste committed when this field left the screen, for its previous draft owner.
    edit_on_hide: RefCell<Option<String>>,
    /// The picture, count and tone a button was last given, so that an unchanged one costs no DOM
    /// work.
    picture: RefCell<Option<(dom::Icon, Option<usize>, bool)>>,
    _listeners: Vec<Listener>,
}

#[derive(Clone, Copy)]
struct EditorGeometry {
    size: egui::Vec2,
    pad_y: f32,
}

impl EditorGeometry {
    fn shrank_since(self, previous: Self) -> bool {
        self.size.x < previous.size.x || self.size.y < previous.size.y
    }
}

impl Element {
    /// Pending browser text wins over the pane. A sync on a clean field can send a pane edit
    /// back, but a live IME conversion always owns the value and selection.
    fn sync_text(&self, current: &str, write_clean: bool) -> Option<String> {
        if self.events.locked.get() {
            self.events.dirty.set(false);
            if write_clean && value_of(&self.node) != current {
                set_value(&self.node, current);
            }
            return None;
        }
        let composing = self.events.composing.get();
        if !composing {
            // Compositionend and its final input can be delivered in either order. Insert only
            // when the next UI pass reads the now-committed text and selection.
            insert_deferred_paste(&self.node, &self.events);
        }
        let read_edit = self.events.dirty.replace(false) || composing;
        if !read_edit && !write_clean {
            return None;
        }
        let now = value_of(&self.node);
        if now == current {
            return None;
        }
        if read_edit {
            Some(now)
        } else {
            set_value(&self.node, current);
            None
        }
    }

    fn take_text(&self, current: &str) -> Option<String> {
        if self.events.locked.get() {
            None
        } else if self.events.live.get() {
            self.sync_text(current, false)
        } else {
            self.edit_on_hide.take().filter(|text| text != current)
        }
    }

    fn end_composition(&self) {
        let _ = self.node.blur();
        self.events.composing.set(false);
    }

    /// Forgets what waits to be read from the element; a paste that has started resolves into
    /// nothing.
    fn drop_pending(&self) {
        self.events.mount.update(|mount| mount.wrapping_add(1));
        self.events.deferred_paste.borrow_mut().clear();
        self.events.dirty.set(false);
        self.events.submitted.set(false);
        self.edit_on_hide.take();
    }

    /// The element takes no input from now on.
    fn lock(&self) {
        if self.events.locked.replace(true) {
            return;
        }
        self.drop_pending();
        // Only an open conversion is closed by taking the focus away: a field without one keeps
        // it, and its on-screen keyboard.
        if self.events.composing.get() {
            self.end_composition();
        }
        let _ = self.node.set_attribute("readonly", "");
        let _ = self.node.set_attribute("aria-readonly", "true");
    }

    /// The element takes input again, starting from `value`: nothing of the locked time is an
    /// edit.
    fn unlock(&self, value: &str) {
        if !self.events.locked.replace(false) {
            return;
        }
        self.drop_pending();
        self.events.composing.set(false);
        set_value(&self.node, value);
        let _ = self.node.remove_attribute("readonly");
        let _ = self.node.remove_attribute("aria-readonly");
    }

    fn keep_paste_on_hide(&self) -> bool {
        if !self.events.live.get() || self.events.deferred_paste.borrow().is_empty() {
            return false;
        }
        self.end_composition();
        insert_deferred_paste(&self.node, &self.events);
        *self.edit_on_hide.borrow_mut() = Some(value_of(&self.node));
        true
    }

    fn hide(&self) {
        if self.events.live.replace(false) {
            self.events.mount.update(|mount| mount.wrapping_add(1));
            self.events.composing.set(false);
            self.events.deferred_paste.borrow_mut().clear();
        }
    }
}

/// The page's elements. Install one with [`BrowserDom::install`].
pub struct BrowserDom {
    ctx: egui::Context,
    stage: HtmlElement,
    fields: Rc<RefCell<HashMap<String, Element>>>,
    buttons: RefCell<HashMap<String, Element>>,
    sizer: RefCell<Option<HtmlTextAreaElement>>,
    touched: RefCell<HashSet<String>>,
    keys: Rc<RefCell<Vec<Key>>>,
    focused: Rc<RefCell<Option<String>>>,
}

impl BrowserDom {
    /// Makes the page's elements the place text is typed, over the canvas inside `stage`.
    pub fn install(ctx: &egui::Context, stage: HtmlElement) {
        let host = Rc::new(Self {
            ctx: ctx.clone(),
            stage,
            fields: Rc::default(),
            buttons: RefCell::default(),
            sizer: RefCell::default(),
            touched: RefCell::default(),
            keys: Rc::default(),
            focused: Rc::default(),
        });
        dom::install(host);
    }

    fn document(&self) -> Option<web_sys::Document> {
        web_sys::window()?.document()
    }

    fn new_sizer(&self) -> Option<HtmlTextAreaElement> {
        let node: HtmlTextAreaElement = self
            .document()?
            .create_element("textarea")
            .ok()?
            .dyn_into()
            .ok()?;
        node.set_rows(1);
        node.set_attribute("aria-hidden", "true").ok()?;
        node.set_tab_index(-1);
        base_style(node.as_ref(), Kind::Multiline);
        for (name, value) in [
            ("visibility", "hidden"),
            ("display", "block"),
            ("left", "0px"),
            ("top", "0px"),
            ("height", "0px"),
        ] {
            let _ = node.style().set_property(name, value);
        }
        self.stage.append_child(&node).ok()?;
        Some(node)
    }

    fn measure(&self, spec: &FieldSpec<'_>, text: &str) -> Option<f32> {
        let mut slot = self.sizer.borrow_mut();
        if slot.is_none() {
            *slot = self.new_sizer();
        }
        let node = slot.as_ref()?;
        let style = node.style();
        let _ = style.set_property("width", &format!("{}px", spec.rect.width()));
        for (name, value) in text_box_metrics(&spec.look) {
            let _ = style.set_property(name, &value);
        }
        node.set_placeholder(spec.hint);
        node.set_value(text);
        let height = node.scroll_height() as f32 + 2.0 * STATUS_STROKE;
        node.set_value("");
        Some(height)
    }

    fn new_field(&self, key: &str, kind: Kind) -> Option<Element> {
        let tag = match kind {
            Kind::Single => "input",
            Kind::Multiline => "textarea",
        };
        let node: HtmlElement = self.document()?.create_element(tag).ok()?.dyn_into().ok()?;
        node.set_attribute("autocomplete", "off").ok()?;
        node.set_attribute("data-evorch-field", key).ok()?;
        match kind {
            Kind::Single => {
                node.set_attribute("type", "text").ok()?;
                node.set_attribute("enterkeyhint", "done").ok()?;
            }
            Kind::Multiline => {
                node.set_attribute("rows", "1").ok()?;
            }
        }
        base_style(&node, kind);
        self.stage.append_child(&node).ok()?;
        let events = Rc::new(Events::default());
        let mut listeners = Vec::new();
        let target: &EventTarget = node.as_ref();
        let keys = self.keys.clone();
        let ctx = self.ctx.clone();
        let for_keys = events.clone();
        listeners.push(listen(target, "keydown", move |event| {
            on_keydown(kind, &keys, &for_keys, &ctx, event);
        }));
        for name in ["keyup", "keypress", "paste", "copy", "cut"] {
            listeners.push(listen(target, name, |event| event.stop_propagation()));
        }
        let (for_input, ctx) = (events.clone(), self.ctx.clone());
        listeners.push(listen(target, "input", move |event| {
            if for_input.locked.get() {
                return;
            }
            for_input.dirty.set(true);
            let input = event.dyn_ref::<InputEvent>();
            if for_input.composing.get() || input.is_some_and(InputEvent::is_composing) {
                ctx.request_repaint();
            } else if input.is_some_and(|input| input.input_type() == "insertText")
                && !(for_input.resize_on_overflow.get() && textarea_overflows(&event))
            {
                // Let Blink paint the native glyph before laying out the canvas
                // for edits that do not change the surrounding composer.
                ctx.request_repaint_after(Duration::from_millis(16));
            } else {
                dom::request_single_repaint(&ctx);
            }
        }));
        let (for_start, ctx) = (events.clone(), self.ctx.clone());
        listeners.push(listen(target, "compositionstart", move |_| {
            for_start.composing.set(true);
            ctx.request_repaint();
        }));
        let (for_end, ctx) = (events.clone(), self.ctx.clone());
        listeners.push(listen(target, "compositionend", move |_| {
            for_end.composing.set(false);
            if !for_end.locked.get() {
                for_end.dirty.set(true);
            }
            ctx.request_repaint();
        }));
        let (for_focus, focused, ctx) = (events.clone(), self.focused.clone(), self.ctx.clone());
        let owner = key.to_owned();
        listeners.push(listen(target, "focus", move |_| {
            for_focus.focused.set(true);
            *focused.borrow_mut() = Some(owner.clone());
            ctx.request_repaint();
        }));
        let (for_blur, focused, ctx) = (events.clone(), self.focused.clone(), self.ctx.clone());
        let owner = key.to_owned();
        listeners.push(listen(target, "blur", move |_| {
            for_blur.focused.set(false);
            let mut slot = focused.borrow_mut();
            if slot.as_deref() == Some(owner.as_str()) {
                *slot = None;
            }
            ctx.request_repaint();
        }));
        Some(Element {
            node,
            events,
            target: Rc::default(),
            applied: RefCell::default(),
            measured: RefCell::default(),
            content_height: Cell::new(0.0),
            editor_geometry: Cell::default(),
            focus_wanted: Cell::new(None),
            shown: Cell::new(false),
            edit_on_hide: RefCell::default(),
            picture: RefCell::default(),
            _listeners: listeners,
        })
    }

    /// Draws `icon` on the button, with the count of `spec` when there is one.
    fn draw_picture(&self, element: &Element, icon: dom::Icon, spec: Option<&ButtonSpec<'_>>) {
        let badge = spec.and_then(|spec| spec.badge.map(|count| (count, spec.look)));
        let danger = spec.is_some_and(|spec| spec.danger);
        let wanted = (icon, badge.map(|(count, _)| count), danger);
        if *element.picture.borrow() == Some(wanted) {
            return;
        }
        let Some(document) = self.document() else {
            return;
        };
        let node = &element.node;
        // Takes away the label's text or the previous picture.
        node.set_text_content(None);
        if let Some(svg) = icon_svg(&document, icon) {
            let _ = node.append_child(&svg);
        }
        if let Some((count, look)) = badge
            && let Ok(badge) = document.create_element("span")
        {
            let text = if count > 9 {
                "9+".to_owned()
            } else {
                count.to_string()
            };
            badge.set_text_content(Some(&text));
            let _ = badge.set_attribute("aria-hidden", "true");
            if let Some(badge) = badge.dyn_ref::<HtmlElement>() {
                let style = badge.style();
                for (name, value) in [
                    ("position", "absolute"),
                    ("top", "2px"),
                    ("right", "2px"),
                    ("min-width", "16px"),
                    ("height", "16px"),
                    ("line-height", "16px"),
                    ("padding", "0 4px"),
                    ("box-sizing", "border-box"),
                    ("border-radius", "8px"),
                    ("font-size", "11px"),
                    ("font-weight", "700"),
                    ("pointer-events", "none"),
                ] {
                    let _ = style.set_property(name, value);
                }
                // The count is drawn in the button's fill, over a disc of its text colour.
                let _ = style.set_property("background-color", &css(look.text));
                let _ = style.set_property("color", &css(look.fill));
            }
            let _ = node.append_child(&badge);
        }
        *element.picture.borrow_mut() = Some(wanted);
    }

    fn new_button(&self, key: &str) -> Option<Element> {
        let node: HtmlElement = self
            .document()?
            .create_element("button")
            .ok()?
            .dyn_into()
            .ok()?;
        node.set_attribute("type", "button").ok()?;
        node.set_attribute("data-evorch-button", key).ok()?;
        base_style(&node, Kind::Single);
        let _ = node.style().set_property("cursor", "pointer");
        let _ = node.style().set_property("padding", "0");
        self.stage.append_child(&node).ok()?;
        let events = Rc::new(Events::default());
        let target_slot: Rc<RefCell<Option<String>>> = Rc::default();
        let mut listeners = Vec::new();
        let target: &EventTarget = node.as_ref();
        // Neither a touch nor a mouse press moves the focus off the field: its keyboard stays up. A
        // `touchstart` is left alone: cancelling it would also cancel the `click` that starts the
        // action, and `pointerdown` (cancelled) is what keeps the focus where it was.
        for name in ["pointerdown", "mousedown"] {
            listeners.push(listen_active(target, name, |event| {
                if event.cancelable() {
                    event.prevent_default();
                }
            }));
        }
        let (down, down_node) = (events.clone(), node.clone());
        listeners.push(listen(target, "pointerdown", move |_| {
            *down.down_target.borrow_mut() = down_node.get_attribute(TARGET_ATTRIBUTE);
        }));
        let (pressed, slot, ctx) = (events.clone(), target_slot.clone(), self.ctx.clone());
        let shown_as = node.clone();
        let fields = Rc::downgrade(&self.fields);
        listeners.push(listen(target, "click", move |_| {
            let now = shown_as.get_attribute(TARGET_ATTRIBUTE);
            let down = pressed.down_target.take();
            if down.is_some() && down != now {
                // Pressed on one target, released on another: neither is meant.
                ctx.request_repaint();
                return;
            }
            pressed.pressed.set(true);
            *pressed.pressed_as.borrow_mut() = shown_as.get_attribute("aria-label");
            *pressed.pressed_target.borrow_mut() = now;
            let target = slot.borrow().as_ref().and_then(|key| {
                let fields = fields.upgrade()?;
                let fields = fields.try_borrow().ok()?;
                let element = fields.get(key)?;
                (element.events.live.get() && !element.events.locked.get())
                    .then(|| (element.node.clone(), element.events.clone()))
            });
            if let Some((field, field_events)) = target {
                paste(field, field_events, ctx.clone());
            }
            ctx.request_repaint();
        }));
        Some(Element {
            node,
            events,
            target: target_slot,
            applied: RefCell::default(),
            measured: RefCell::default(),
            content_height: Cell::new(0.0),
            editor_geometry: Cell::default(),
            focus_wanted: Cell::new(None),
            shown: Cell::new(false),
            edit_on_hide: RefCell::default(),
            picture: RefCell::default(),
            _listeners: listeners,
        })
    }
}

const SVG_NS: &str = "http://www.w3.org/2000/svg";

/// One shape of an icon, made with DOM calls: attributes only, never a style attribute.
fn svg_shape(
    document: &web_sys::Document,
    tag: &str,
    attributes: &[(&str, &str)],
) -> Option<web_sys::Element> {
    let shape = document.create_element_ns(Some(SVG_NS), tag).ok()?;
    for (name, value) in attributes {
        shape.set_attribute(name, value).ok()?;
    }
    Some(shape)
}

/// The SVG of a round button's icon, in `currentColor` so that it follows the button's text.
fn icon_svg(document: &web_sys::Document, icon: dom::Icon) -> Option<web_sys::Element> {
    let svg = svg_shape(
        document,
        "svg",
        &[
            ("viewBox", "0 0 256 256"),
            ("width", "18"),
            ("height", "18"),
            ("aria-hidden", "true"),
            ("focusable", "false"),
        ],
    )?;
    let stroke = |d: &str| {
        svg_shape(
            document,
            "path",
            &[
                ("d", d),
                ("fill", "none"),
                ("stroke", "currentColor"),
                ("stroke-width", "20"),
                ("stroke-linecap", "round"),
                ("stroke-linejoin", "round"),
            ],
        )
    };
    let shapes = match icon {
        dom::Icon::Send => vec![stroke("M128 216V48M56 120l72-72 72 72")?],
        dom::Icon::Queue => vec![
            stroke("M40 72h176M40 128h104M40 184h88")?,
            stroke("M184 160v48M160 184h48")?,
        ],
        dom::Icon::Stop => vec![svg_shape(
            document,
            "rect",
            &[
                ("x", "64"),
                ("y", "64"),
                ("width", "128"),
                ("height", "128"),
                ("rx", "20"),
                ("fill", "currentColor"),
            ],
        )?],
        dom::Icon::Play => vec![svg_shape(
            document,
            "path",
            &[
                ("d", "M80 56v144l120-72z"),
                ("fill", "currentColor"),
                ("stroke", "currentColor"),
                ("stroke-width", "12"),
                ("stroke-linejoin", "round"),
            ],
        )?],
        dom::Icon::Paste => vec![
            stroke(
                "M168 56h24a16 16 0 0 1 16 16v152a16 16 0 0 1-16 16H64a16 16 0 0 1-16-16V72a16 16 0 0 1 16-16h24",
            )?,
            stroke(
                "M104 40h48a8 8 0 0 1 8 8v16a8 8 0 0 1-8 8h-48a8 8 0 0 1-8-8V48a8 8 0 0 1 8-8z",
            )?,
            stroke("M96 136h64M96 176h64")?,
        ],
        dom::Icon::Progress => {
            let arc = stroke("M128 40a88 88 0 1 1-88 88")?;
            // Turned by the page itself: no frame is drawn for it, and no style is written.
            let turn = svg_shape(
                document,
                "animateTransform",
                &[
                    ("attributeName", "transform"),
                    ("type", "rotate"),
                    ("from", "0 128 128"),
                    ("to", "360 128 128"),
                    ("dur", "1s"),
                    ("repeatCount", "indefinite"),
                ],
            )?;
            arc.append_child(&turn).ok()?;
            vec![arc]
        }
    };
    for shape in shapes {
        svg.append_child(&shape).ok()?;
    }
    Some(svg)
}

fn listen(target: &EventTarget, name: &str, mut handler: impl FnMut(Event) + 'static) -> Listener {
    let listener = Closure::<dyn FnMut(Event)>::new(move |event: Event| handler(event));
    let _ = target.add_event_listener_with_callback(name, listener.as_ref().unchecked_ref());
    listener
}

/// A listener that may cancel the event (`passive: false`; a touch listener is passive by default).
fn listen_active(
    target: &EventTarget,
    name: &str,
    mut handler: impl FnMut(Event) + 'static,
) -> Listener {
    let listener = Closure::<dyn FnMut(Event)>::new(move |event: Event| handler(event));
    let options = web_sys::AddEventListenerOptions::new();
    options.set_passive(false);
    let _ = target.add_event_listener_with_callback_and_add_event_listener_options(
        name,
        listener.as_ref().unchecked_ref(),
        &options,
    );
    listener
}

/// Stage-local, like the canvas: a visual viewport pan must move both together without waiting
/// for an egui frame or assuming that a fixed element uses the same origin as a client rect.
fn base_style(node: &HtmlElement, kind: Kind) {
    let style = node.style();
    for (name, value) in [
        ("position", "absolute"),
        ("display", "none"),
        ("box-sizing", "border-box"),
        ("margin", "0"),
        ("z-index", "10"),
        ("font-family", FONT_FAMILY),
        ("-webkit-appearance", "none"),
        ("appearance", "none"),
    ] {
        let _ = style.set_property(name, value);
    }
    if kind == Kind::Multiline {
        for (name, value) in [("resize", "none"), ("overflow-y", "auto")] {
            let _ = style.set_property(name, value);
        }
    }
}

fn css(color: Color32) -> String {
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    format!("rgba({r},{g},{b},{:.3})", f32::from(a) / 255.0)
}

fn text_box_metrics(look: &Look) -> [(&'static str, String); 4] {
    [
        (
            "border",
            format!("{STATUS_STROKE}px solid {}", css(look.border)),
        ),
        ("font-size", format!("{}px", look.font_px)),
        ("line-height", format!("{LINE_HEIGHT}")),
        ("padding", format!("{}px {}px", look.pad_y, look.pad_x)),
    ]
}

/// The declarations of `rect` (clipped to `shown`) with `look`, for a field or a button.
fn declarations(rect: Rect, shown: Rect, look: &Look) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if shown.is_negative() || shown.width() <= 0.0 || shown.height() <= 0.0 {
        out.push(("display".to_owned(), "none".to_owned()));
        return out;
    }
    let clip = if shown == rect {
        "none".to_owned()
    } else {
        format!(
            "inset({}px {}px {}px {}px)",
            (shown.min.y - rect.min.y).max(0.0),
            (rect.max.x - shown.max.x).max(0.0),
            (rect.max.y - shown.max.y).max(0.0),
            (shown.min.x - rect.min.x).max(0.0),
        )
    };
    for (name, value) in [
        ("display", "block".to_owned()),
        ("left", format!("{}px", rect.min.x)),
        ("top", format!("{}px", rect.min.y)),
        ("width", format!("{}px", rect.width())),
        ("height", format!("{}px", rect.height())),
        ("clip-path", clip),
        ("background-color", css(look.fill)),
        ("color", css(look.text)),
        ("border-radius", format!("{}px", look.radius)),
    ]
    .into_iter()
    .chain(text_box_metrics(look))
    {
        out.push((name.to_owned(), value));
    }
    out
}

fn opacity(faded: bool) -> (String, String) {
    (
        "opacity".to_owned(),
        if faded { "0.5" } else { "1" }.to_owned(),
    )
}

fn apply(element: &Element, declarations: &[(String, String)]) {
    let signature = format!("{declarations:?}");
    if *element.applied.borrow() == signature {
        return;
    }
    let style = element.node.style();
    for (name, value) in declarations {
        let _ = style.set_property(name, value);
    }
    *element.applied.borrow_mut() = signature;
}

fn place_field(element: &Element, spec: &FieldSpec<'_>, compact: bool) {
    let mut look = spec.look;
    let mut follow_end = None;
    let mut adjust_scroll = None;
    if compact
        && spec.measure_content
        && let Some(area) = element.node.dyn_ref::<HtmlTextAreaElement>()
    {
        // The sizer keeps the normal padding. Trim the live padding only if that
        // lets all the text fit; a longer draft must still scroll at the row cap.
        let missing = (element.content_height.get() - spec.rect.height()).max(0.0);
        if missing <= 2.0 * look.pad_y {
            look.pad_y -= missing * 0.5;
        }

        let geometry = EditorGeometry {
            size: spec.rect.size(),
            pad_y: look.pad_y,
        };
        let previous = element.editor_geometry.replace(Some(geometry));
        if let Some(previous) = previous
            && element.events.focused.get()
        {
            if geometry.shrank_since(previous)
                && !element.events.composing.get()
                && let (Ok(Some(start)), Ok(Some(end))) =
                    (area.selection_start(), area.selection_end())
                && start == end
                && end == area.text_length()
                && area.scroll_top() + area.client_height() >= area.scroll_height() - 1
            {
                // A resize can leave the selection below the viewport. Preserve
                // a previously visible end without overriding a manual scroll.
                follow_end = Some(area);
            }
            let delta = geometry.pad_y - previous.pad_y;
            if delta != 0.0 {
                adjust_scroll = Some((area, delta));
            }
        }
    } else {
        element.editor_geometry.set(None);
    }
    let mut rules = declarations(spec.rect, spec.shown, &look);
    rules.push(opacity(spec.faded));
    apply(element, &rules);
    if let Some(area) = follow_end {
        area.set_scroll_top(area.scroll_height());
    } else if let Some((area, delta)) = adjust_scroll {
        // Restoring top padding moves the text even though the browser has
        // already scrolled the caret into view. Offset that movement only
        // once the new scroll range is available.
        area.set_scroll_top(area.scroll_top() + delta.ceil() as i32);
    }
}

fn value_of(node: &HtmlElement) -> String {
    if let Some(area) = node.dyn_ref::<HtmlTextAreaElement>() {
        area.value()
    } else if let Some(input) = node.dyn_ref::<HtmlInputElement>() {
        input.value()
    } else {
        String::new()
    }
}

fn set_value(node: &HtmlElement, value: &str) {
    if let Some(area) = node.dyn_ref::<HtmlTextAreaElement>() {
        area.set_value(value);
    } else if let Some(input) = node.dyn_ref::<HtmlInputElement>() {
        input.set_value(value);
    }
}

fn select_all(node: &HtmlElement) {
    if let Some(area) = node.dyn_ref::<HtmlTextAreaElement>() {
        area.select();
    } else if let Some(input) = node.dyn_ref::<HtmlInputElement>() {
        input.select();
    }
}

fn on_keydown(
    kind: Kind,
    keys: &Rc<RefCell<Vec<Key>>>,
    events: &Events,
    ctx: &egui::Context,
    event: Event,
) {
    event.stop_propagation();
    let Ok(event) = event.dyn_into::<KeyboardEvent>() else {
        return;
    };
    // Keys of an IME conversion are the IME's (Safari ends the conversion before the Enter that
    // confirmed it, but still reports key code 229 for it).
    if event.is_composing() || event.key_code() == 229 || events.composing.get() {
        return;
    }
    let command = event.ctrl_key() || event.meta_key();
    let modifiers = Modifiers {
        alt: event.alt_key(),
        ctrl: event.ctrl_key(),
        shift: event.shift_key(),
        mac_cmd: event.meta_key(),
        command,
    };
    let pressed = match (event.key().as_str(), kind) {
        ("Enter", Kind::Single) => {
            events.submitted.set(!events.locked.get());
            Some(egui::Key::Enter)
        }
        ("Enter", Kind::Multiline) if command => {
            events.submitted.set(!events.locked.get());
            event.prevent_default();
            ctx.request_repaint();
            return;
        }
        ("Escape", _) => Some(egui::Key::Escape),
        ("ArrowUp", Kind::Single) => Some(egui::Key::ArrowUp),
        ("ArrowDown", Kind::Single) => Some(egui::Key::ArrowDown),
        ("k" | "K", _) if command => Some(egui::Key::K),
        ("f" | "F", _) if command => Some(egui::Key::F),
        _ => None,
    };
    if let Some(key) = pressed {
        // The browser's own answer (its find bar, the caret's jump) is not wanted over a field.
        if key != egui::Key::Escape {
            event.prevent_default();
        }
        keys.borrow_mut().push(Key { key, modifiers });
        ctx.request_repaint();
    }
}

/// Reads the clipboard into `field` at the caret. It runs in the press of the button, which is the
/// gesture the browser asks for; a refusal leaves the field as it was.
fn paste(field: HtmlElement, events: Rc<Events>, ctx: egui::Context) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let clipboard =
        js_sys::Reflect::get(window.navigator().as_ref(), &JsValue::from_str("clipboard"))
            .ok()
            .filter(|value| !value.is_undefined() && !value.is_null());
    let Some(clipboard) = clipboard else {
        return;
    };
    let read = js_sys::Reflect::get(&clipboard, &JsValue::from_str("readText"))
        .ok()
        .and_then(|function| function.dyn_into::<js_sys::Function>().ok())
        .and_then(|function| function.call0(&clipboard).ok())
        .and_then(|promise| promise.dyn_into::<js_sys::Promise>().ok());
    let Some(read) = read else {
        return;
    };
    let mount = events.mount.get();
    wasm_bindgen_futures::spawn_local(async move {
        let Ok(text) = wasm_bindgen_futures::JsFuture::from(read).await else {
            return;
        };
        let Some(text) = text.as_string().filter(|text| !text.is_empty()) else {
            return;
        };
        if !events.live.get() || events.mount.get() != mount || events.locked.get() {
            return;
        }
        if events.composing.get() {
            events.deferred_paste.borrow_mut().push(text);
        } else {
            // A previous read may have resolved during composition and be awaiting this pass.
            insert_deferred_paste(&field, &events);
            insert_paste(&field, &events, &text);
            let _ = field.focus();
        }
        ctx.request_repaint();
    });
}

fn insert_deferred_paste(node: &HtmlElement, events: &Events) {
    // A read-only element is still written by scripts: a held paste must not be.
    if events.locked.get() {
        events.deferred_paste.borrow_mut().clear();
    }
    for text in events.deferred_paste.take() {
        insert_paste(node, events, &text);
    }
}

fn insert_paste(field: &HtmlElement, events: &Events, text: &str) {
    if let Some(area) = field.dyn_ref::<HtmlTextAreaElement>() {
        let start = area.selection_start().ok().flatten();
        let end = area.selection_end().ok().flatten();
        if let (Some(start), Some(end)) = (start, end) {
            let _ = area.set_range_text_with_start_and_end(text, start, end);
            let caret = start + text.encode_utf16().count() as u32;
            let _ = area.set_selection_range(caret, caret);
        } else {
            area.set_value(&(area.value() + text));
        }
    } else {
        set_value(field, &(value_of(field) + text));
    }
    events.dirty.set(true);
}

impl DomHost for BrowserDom {
    fn take_text(&self, key: &str, current: &str) -> Option<String> {
        self.fields.borrow().get(key)?.take_text(current)
    }

    fn hold(&self, field: &str, send: &str, paste: &str) {
        if let Some(element) = self.fields.borrow().get(field) {
            element.lock();
        }
        let buttons = self.buttons.borrow();
        if let Some(element) = buttons.get(send) {
            element.events.pressed.set(false);
            let _ = element.node.set_attribute("disabled", "");
            let _ = element.node.set_attribute("aria-busy", "true");
            self.draw_picture(element, dom::Icon::Progress, None);
        }
        if let Some(element) = buttons.get(paste) {
            element.events.pressed.set(false);
            let _ = element.node.set_attribute("disabled", "");
        }
    }

    fn release_field(&self, key: &str, submit: &str, current: &str) -> Option<String> {
        if let Some(button) = self.buttons.borrow().get(submit) {
            button.events.pressed.set(false);
        }
        let element = self.fields.borrow_mut().remove(key)?;
        element.end_composition();
        let text = element.take_text(current);
        element.hide();
        element.node.remove();
        text
    }

    fn field(&self, spec: &FieldSpec<'_>) -> FieldReport {
        let mut fields = self.fields.borrow_mut();
        if !fields.contains_key(spec.key) {
            let Some(element) = self.new_field(spec.key, spec.kind) else {
                return FieldReport::default();
            };
            fields.insert(spec.key.to_owned(), element);
        }
        let element = &fields[spec.key];
        self.touched.borrow_mut().insert(format!("f:{}", spec.key));
        if !element.events.live.replace(true) {
            element.edit_on_hide.take();
            element.events.dirty.set(false);
            element.events.submitted.set(false);
        }
        let node = &element.node;
        let _ = node.set_attribute("aria-label", spec.label);
        if node.get_attribute("placeholder").as_deref() != Some(spec.hint) {
            let _ = node.set_attribute("placeholder", spec.hint);
        }
        let shown = spec.shown.width() > 0.0 && spec.shown.height() > 0.0;
        element.shown.set(shown);

        if spec.read_only {
            element.lock();
        } else {
            element.unlock(spec.text);
        }
        // The text: what the person typed since the last frame is the pane's; what the pane
        // changed since is the element's (never in the middle of an IME conversion).
        let text = element.sync_text(spec.text, true);
        let current = text.as_deref().unwrap_or(spec.text);
        // Reading scrollHeight forces layout. Measure on a separate textarea so the
        // browser never lays out the live caret/IME target in a zero-height box.
        if spec.measure_content && shown {
            let width = spec.rect.width();
            let stale = {
                let measured = element.measured.borrow();
                measured.0 != current || (measured.1 - width).abs() > 0.5
            };
            if stale && let Some(height) = self.measure(spec, current) {
                element.content_height.set(height);
                *element.measured.borrow_mut() = (current.to_owned(), width);
            }
        }
        if shown {
            let compact = compact(&self.ctx);
            place_field(element, spec, compact);
            // Compact layout can trade unused padding for text height.
            let spare_padding = if compact { 2.0 * spec.look.pad_y } else { 0.0 };
            element.events.resize_on_overflow.set(
                spec.measure_content
                    && element.content_height.get() - spec.rect.height() <= spare_padding + 1.0,
            );
        }
        if spec.focus {
            element.focus_wanted.set(Some(spec.select));
        }
        if let Some(select) = element.focus_wanted.get()
            && shown
        {
            let _ = node.focus();
            if select {
                select_all(node);
            }
            element.focus_wanted.set(None);
        }
        FieldReport {
            text,
            focused: element.events.focused.get(),
            composing: element.events.composing.get(),
            submitted: element.events.submitted.replace(false),
            content_height: element.content_height.get(),
        }
    }

    fn button(&self, spec: &ButtonSpec<'_>) -> bool {
        let mut buttons = self.buttons.borrow_mut();
        if !buttons.contains_key(spec.key) {
            let Some(element) = self.new_button(spec.key) else {
                return false;
            };
            buttons.insert(spec.key.to_owned(), element);
        }
        let element = &buttons[spec.key];
        self.touched.borrow_mut().insert(format!("b:{}", spec.key));
        let node = &element.node;
        match spec.icon {
            Some(icon) => {
                let icon = if spec.busy { dom::Icon::Progress } else { icon };
                self.draw_picture(element, icon, Some(spec));
            }
            None => {
                *element.picture.borrow_mut() = None;
                if node.text_content().as_deref() != Some(spec.label) {
                    node.set_text_content(Some(spec.label));
                }
            }
        }
        let _ = node.set_attribute("aria-label", spec.label);
        let _ = node.set_attribute("title", spec.label);
        match spec.target {
            Some(target) => {
                let _ = node.set_attribute(TARGET_ATTRIBUTE, target);
            }
            None => {
                let _ = node.remove_attribute(TARGET_ATTRIBUTE);
            }
        }
        let _ = node.toggle_attribute_with_force("disabled", !spec.enabled || spec.busy);
        if spec.busy {
            let _ = node.set_attribute("aria-busy", "true");
        } else {
            let _ = node.remove_attribute("aria-busy");
        }
        let mut look = spec.look;
        if spec.primary && (spec.enabled || spec.busy) {
            look.fill = look.accent;
            look.text = look.accent_text;
            look.border = look.accent;
        }
        let mut rules = declarations(spec.rect, spec.shown, &look);
        if spec.icon.is_some() {
            let displayed = rules
                .iter()
                .any(|(name, value)| name == "display" && value == "block");
            if displayed {
                for (name, value) in [
                    ("display", "flex"),
                    ("align-items", "center"),
                    ("justify-content", "center"),
                    ("border-radius", "50%"),
                    ("padding", "0"),
                ] {
                    rules.push((name.to_owned(), value.to_owned()));
                }
                if spec.inset > 0.0 {
                    // The element takes presses `inset` further out than the circle shows: the
                    // fill stops at the padding box, inside a transparent border that is the
                    // slop, and the circle's own outline is drawn on that box's inside.
                    let outline = format!("inset 0 0 0 {STATUS_STROKE}px {}", css(look.border));
                    for (name, value) in [
                        ("border", format!("{}px solid transparent", spec.inset)),
                        ("background-clip", "padding-box".to_owned()),
                        ("box-shadow", outline),
                    ] {
                        rules.push((name.to_owned(), value));
                    }
                }
            }
        }
        rules.push(opacity(spec.faded));
        apply(element, &rules);
        let mut target = element.target.borrow_mut();
        if target.as_deref() != spec.paste_into {
            *target = spec.paste_into.map(str::to_owned);
        }
        let pressed = element.events.pressed.replace(false);
        let pressed_as = element.events.pressed_as.take();
        let pressed_target = element.events.pressed_target.take();
        pressed
            && spec.enabled
            && !spec.busy
            && pressed_as.is_none_or(|name| name == spec.label)
            && pressed_target.as_deref() == spec.target
    }

    fn take_keys(&self) -> Vec<Key> {
        std::mem::take(&mut self.keys.borrow_mut())
    }

    fn end_frame(&self) {
        let touched = std::mem::take(&mut *self.touched.borrow_mut());
        // A pass discarded during resize or composer growth may clip a field, but
        // display:none blurs it immediately. Hide only when the layout is committed.
        if self.ctx.will_discard() {
            return;
        }
        for (key, element) in self.fields.borrow().iter() {
            let drawn = touched.contains(&format!("f:{key}"));
            if !drawn {
                if element.keep_paste_on_hide() {
                    // The next frame can save this edit to the old draft even without a composer.
                    dom::request_single_repaint(&self.ctx);
                }
                element.hide();
            }
            if !drawn || !element.shown.get() {
                let style = element.node.style();
                if drawn && element.events.focused.get() && compact(&self.ctx) {
                    // A transient viewport can leave even a reserved row no room.
                    // Clip the old rectangle (including hit testing), but don't dismiss the IME.
                    let _ = style.set_property("clip-path", "inset(50%)");
                } else {
                    let _ = style.set_property("display", "none");
                }
                element.applied.borrow_mut().clear();
                element.editor_geometry.set(None);
            }
        }
        for (key, element) in self.buttons.borrow().iter() {
            if !touched.contains(&format!("b:{key}")) {
                element.events.pressed.set(false);
                let _ = element.node.style().set_property("display", "none");
                element.applied.borrow_mut().clear();
            }
        }
    }

    fn focused(&self) -> Option<String> {
        self.focused.borrow().clone()
    }
}

fn textarea_overflows(event: &Event) -> bool {
    // An extra line that no longer fits needs the host's sizing pass, not
    // another native paint into the old bounds.
    event
        .target()
        .and_then(|target| target.dyn_into::<HtmlTextAreaElement>().ok())
        .is_some_and(|field| field.scroll_height() > field.client_height() + 1)
}
