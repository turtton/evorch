//! A page's elements for the tests of the desktop: what a browser would hold, driven by the test.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use egui::{Modifiers, Rect};

use super::{ButtonSpec, DomHost, FieldReport, FieldSpec, Key, Kind, Look};

#[derive(Debug, Clone)]
pub struct FieldState {
    pub rect: Rect,
    pub shown: Rect,
    pub kind: Kind,
    pub hint: String,
    pub label: String,
    pub look: Look,
    /// What the element holds.
    pub value: String,
    /// The element takes no input (see the page's `Events::locked`).
    pub read_only: bool,
    pub faded: bool,
    /// Grows whenever a paste that has started is to resolve into nothing.
    pub mount: u64,
    edited: bool,
    composing: bool,
    submitted: bool,
    deferred_paste: String,
    edit_on_hide: Option<String>,
    live: bool,
    drawn: bool,
}

impl FieldState {
    fn drop_pending(&mut self) {
        self.mount += 1;
        self.deferred_paste.clear();
        self.edited = false;
        self.submitted = false;
        self.edit_on_hide = None;
    }

    /// As the page's `lock`; whether an open conversion was closed, which takes the focus.
    fn lock(&mut self) -> bool {
        if std::mem::replace(&mut self.read_only, true) {
            return false;
        }
        self.drop_pending();
        std::mem::take(&mut self.composing)
    }

    fn unlock(&mut self, value: &str) {
        if !std::mem::replace(&mut self.read_only, false) {
            return;
        }
        self.drop_pending();
        self.composing = false;
        value.clone_into(&mut self.value);
    }

    fn apply_deferred_paste(&mut self) {
        if self.read_only {
            self.deferred_paste.clear();
        }
        if !self.deferred_paste.is_empty() {
            self.value
                .push_str(&std::mem::take(&mut self.deferred_paste));
            self.edited = true;
        }
    }

    fn sync_text(&mut self, current: &str, write_clean: bool) -> Option<String> {
        if self.read_only {
            self.edited = false;
            if write_clean && self.value != current {
                current.clone_into(&mut self.value);
            }
            return None;
        }
        if !self.composing {
            self.apply_deferred_paste();
        }
        if std::mem::take(&mut self.edited) || self.composing {
            (self.value != current).then(|| self.value.clone())
        } else {
            if write_clean && self.value != current {
                current.clone_into(&mut self.value);
            }
            None
        }
    }

    fn take_text(&mut self, current: &str) -> Option<String> {
        if self.read_only {
            None
        } else if self.live {
            self.sync_text(current, false)
        } else {
            self.edit_on_hide.take().filter(|text| text != current)
        }
    }
}

#[derive(Debug, Clone)]
pub struct ButtonState {
    /// Where the page takes presses; the button is drawn [`Self::inset`] inside it.
    pub rect: Rect,
    pub inset: f32,
    pub shown: Rect,
    pub label: String,
    pub enabled: bool,
    pub primary: bool,
    pub paste_into: Option<String>,
    pub icon: Option<super::Icon>,
    pub danger: bool,
    pub badge: Option<usize>,
    pub target: Option<String>,
    pub busy: bool,
    pub faded: bool,
    pressed: bool,
    /// What the button was drawn for when it was pressed (see the page's `Events::pressed_target`).
    pressed_target: Option<String>,
    /// What the button was drawn for when the pointer went down on it.
    down_target: Option<Option<String>>,
    /// The name the button showed when it was pressed (see the page's `Events::pressed_as`).
    pressed_as: String,
    drawn: bool,
}

#[derive(Default)]
struct Inner {
    fields: BTreeMap<String, FieldState>,
    buttons: BTreeMap<String, ButtonState>,
    keys: Vec<Key>,
    focused: Option<String>,
    focus_requests: Vec<String>,
    clipboard: String,
    /// Clipboard reads under way: the field, its mount when the read began, and the text.
    pastes: Vec<(String, u64, String)>,
}

/// The elements of a page, as a test sees them. Clones share what they hold.
#[derive(Clone, Default)]
pub struct FakeDom {
    inner: Rc<RefCell<Inner>>,
}

impl FakeDom {
    /// A fake that is the page's elements for the rest of the test.
    pub fn installed() -> Self {
        let dom = Self::default();
        super::install(Rc::new(dom.clone()));
        dom
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        f(&mut self.inner.borrow_mut())
    }

    /// Every field the last frame drew and showed.
    pub fn visible(&self) -> Vec<String> {
        self.with(|inner| {
            inner
                .fields
                .iter()
                .filter(|(_, field)| !field.shown.is_negative())
                .map(|(key, _)| key.clone())
                .collect()
        })
    }

    pub fn is_visible(&self, key: &str) -> bool {
        self.visible().iter().any(|visible| visible == key)
    }

    pub fn field(&self, key: &str) -> Option<FieldState> {
        self.with(|inner| inner.fields.get(key).cloned())
    }

    pub fn value(&self, key: &str) -> String {
        self.field(key).map(|field| field.value).unwrap_or_default()
    }

    pub fn button(&self, key: &str) -> Option<ButtonState> {
        self.with(|inner| inner.buttons.get(key).cloned())
    }

    pub fn visible_buttons(&self) -> Vec<String> {
        self.with(|inner| {
            inner
                .buttons
                .iter()
                .filter(|(_, button)| !button.shown.is_negative())
                .map(|(key, _)| key.clone())
                .collect()
        })
    }

    pub fn focused(&self) -> Option<String> {
        self.with(|inner| inner.focused.clone())
    }

    /// The person typed `text` at the end of the field: the element holds it and takes the
    /// focus. A read-only element takes the focus and no text.
    pub fn type_text(&self, key: &str, text: &str) {
        self.with(|inner| {
            let field = inner.fields.get_mut(key).expect("the field was drawn");
            if !field.read_only {
                field.value.push_str(text);
                field.edited = true;
            }
            inner.focused = Some(key.to_owned());
        });
    }

    /// The person replaced all of the field's text, or a script did: a read-only element holds
    /// what a script writes, and reports no edit.
    pub fn set_value(&self, key: &str, text: &str) {
        self.with(|inner| {
            let field = inner.fields.get_mut(key).expect("the field was drawn");
            field.value = text.to_owned();
            field.edited = !field.read_only;
            inner.focused = Some(key.to_owned());
        });
    }

    /// An IME conversion opens or closes in the field.
    pub fn compose(&self, key: &str, composing: bool) {
        self.with(|inner| {
            inner
                .fields
                .get_mut(key)
                .expect("the field was drawn")
                .composing = composing;
        });
    }

    /// The person pressed Enter (a single line) or Ctrl/Cmd+Enter (several lines) in the field; an
    /// open IME conversion takes it, as in a browser.
    pub fn press_submit(&self, key: &str) {
        self.with(|inner| {
            let field = inner.fields.get_mut(key).expect("the field was drawn");
            if !field.composing && !field.read_only {
                field.submitted = true;
            }
        });
    }

    /// A key the page's elements forward.
    pub fn press_key(&self, key: egui::Key, modifiers: Modifiers) {
        self.with(|inner| inner.keys.push(Key { key, modifiers }));
    }

    /// The person pressed the page's button. A button that is off or not shown takes nothing.
    pub fn press_button(&self, key: &str) {
        self.with(|inner| {
            let button = inner.buttons.get_mut(key).expect("the button was drawn");
            if button.enabled && !button.shown.is_negative() {
                button.pressed = true;
                button.pressed_as.clone_from(&button.label);
                button.pressed_target.clone_from(&button.target);
                if let Some(target) = &button.paste_into
                    && let Some(field) = inner.fields.get_mut(target)
                    && field.live
                    && !field.read_only
                    && !inner.clipboard.is_empty()
                {
                    field.deferred_paste.push_str(&inner.clipboard);
                    if !field.composing {
                        field.apply_deferred_paste();
                        inner.focused = Some(target.clone());
                    }
                }
            }
        });
    }

    /// The person pressed the page's Paste button, and the clipboard read does not resolve
    /// until [`Self::resolve_pastes`].
    pub fn press_paste_later(&self, key: &str) {
        self.with(|inner| {
            let button = &inner.buttons[key];
            if !button.enabled || button.shown.is_negative() {
                return;
            }
            let Some(target) = button.paste_into.clone() else {
                return;
            };
            let field = &inner.fields[&target];
            if field.live && !field.read_only {
                let started = (target, field.mount, inner.clipboard.clone());
                inner.pastes.push(started);
            }
        });
    }

    /// The clipboard reads under way resolve.
    pub fn resolve_pastes(&self) {
        self.with(|inner| {
            for (target, mount, text) in std::mem::take(&mut inner.pastes) {
                if let Some(field) = inner.fields.get_mut(&target)
                    && field.live
                    && field.mount == mount
                    && !field.read_only
                {
                    field.deferred_paste.push_str(&text);
                    if !field.composing {
                        field.apply_deferred_paste();
                    }
                }
            }
        });
    }

    /// The pointer went down on the page's button: what it was drawn for is what the person meant.
    pub fn pointer_down(&self, key: &str) {
        self.with(|inner| {
            let button = inner.buttons.get_mut(key).expect("the button was drawn");
            button.down_target = Some(button.target.clone());
        });
    }

    /// The pointer is released on the page's button after [`Self::pointer_down`]. It is a press
    /// only if the button is still drawn for what the pointer went down on.
    pub fn release(&self, key: &str) {
        let same = self.with(|inner| {
            let button = inner.buttons.get_mut(key).expect("the button was drawn");
            button
                .down_target
                .take()
                .is_none_or(|down| down == button.target)
        });
        if same {
            self.press_button(key);
        }
    }

    pub fn set_clipboard(&self, text: &str) {
        self.with(|inner| inner.clipboard = text.to_owned());
    }

    /// The keys of the fields that were asked to take the focus, in order.
    pub fn focus_requests(&self) -> Vec<String> {
        self.with(|inner| inner.focus_requests.clone())
    }
}

impl DomHost for FakeDom {
    fn take_text(&self, key: &str, current: &str) -> Option<String> {
        self.with(|inner| {
            let field = inner.fields.get_mut(key)?;
            field.take_text(current)
        })
    }

    fn hold(&self, field: &str, send: &str, paste: &str) {
        self.with(|inner| {
            if let Some(state) = inner.fields.get_mut(field)
                && state.lock()
                && inner.focused.as_deref() == Some(field)
            {
                inner.focused = None;
            }
            if let Some(button) = inner.buttons.get_mut(send) {
                button.pressed = false;
                button.enabled = false;
                button.busy = true;
                button.icon = Some(super::Icon::Progress);
            }
            if let Some(button) = inner.buttons.get_mut(paste) {
                button.pressed = false;
                button.enabled = false;
            }
        });
    }

    fn release_field(&self, key: &str, submit: &str, current: &str) -> Option<String> {
        self.with(|inner| {
            if let Some(button) = inner.buttons.get_mut(submit) {
                button.pressed = false;
            }
            if inner.focused.as_deref() == Some(key) {
                inner.focused = None;
            }
            // A read under way belongs to the element that goes, not to the next one of the key.
            inner.pastes.retain(|(target, ..)| target != key);
            let mut field = inner.fields.remove(key)?;
            field.composing = false;
            field.take_text(current)
        })
    }

    fn field(&self, spec: &FieldSpec<'_>) -> FieldReport {
        self.with(|inner| {
            let key = spec.key.to_owned();
            let field = inner
                .fields
                .entry(key.clone())
                .or_insert_with(|| FieldState {
                    rect: spec.rect,
                    shown: spec.shown,
                    kind: spec.kind,
                    hint: String::new(),
                    label: String::new(),
                    look: spec.look,
                    value: String::new(),
                    read_only: false,
                    faded: false,
                    mount: 0,
                    edited: false,
                    composing: false,
                    submitted: false,
                    deferred_paste: String::new(),
                    edit_on_hide: None,
                    live: false,
                    drawn: true,
                });
            field.rect = spec.rect;
            field.shown = spec.shown;
            field.kind = spec.kind;
            spec.hint.clone_into(&mut field.hint);
            spec.label.clone_into(&mut field.label);
            field.look = spec.look;
            field.faded = spec.faded;
            field.drawn = true;
            if !std::mem::replace(&mut field.live, true) {
                field.edit_on_hide = None;
                field.edited = false;
                field.submitted = false;
            }
            let mut closed_conversion = false;
            if spec.read_only {
                closed_conversion = field.lock();
            } else {
                field.unlock(spec.text);
            }
            let mut report = FieldReport {
                composing: field.composing,
                submitted: std::mem::take(&mut field.submitted),
                content_height: field.value.lines().count().max(1) as f32 * 20.0,
                ..FieldReport::default()
            };
            report.text = field.sync_text(spec.text, true);
            if closed_conversion && inner.focused.as_deref() == Some(key.as_str()) {
                inner.focused = None;
            }
            if spec.focus {
                inner.focus_requests.push(key.clone());
                inner.focused = Some(key.clone());
            }
            report.focused = inner.focused.as_deref() == Some(key.as_str());
            report
        })
    }

    fn button(&self, spec: &ButtonSpec<'_>) -> bool {
        self.with(|inner| {
            let button = inner
                .buttons
                .entry(spec.key.to_owned())
                .or_insert_with(|| ButtonState {
                    rect: spec.rect,
                    inset: spec.inset,
                    shown: spec.shown,
                    label: String::new(),
                    enabled: spec.enabled,
                    primary: spec.primary,
                    paste_into: None,
                    icon: None,
                    danger: false,
                    badge: None,
                    target: None,
                    busy: false,
                    faded: false,
                    pressed: false,
                    pressed_target: None,
                    down_target: None,
                    pressed_as: String::new(),
                    drawn: true,
                });
            button.rect = spec.rect;
            button.inset = spec.inset;
            button.shown = spec.shown;
            spec.label.clone_into(&mut button.label);
            button.enabled = spec.enabled;
            button.primary = spec.primary;
            button.busy = spec.busy;
            button.faded = spec.faded;
            button.paste_into = spec.paste_into.map(str::to_owned);
            button.icon = if spec.busy {
                spec.icon.map(|_| super::Icon::Progress)
            } else {
                spec.icon
            };
            button.danger = spec.danger;
            button.badge = spec.badge;
            button.target = spec.target.map(str::to_owned);
            button.drawn = true;
            let pressed = std::mem::take(&mut button.pressed);
            let pressed_target = button.pressed_target.take();
            pressed
                && !spec.busy
                && spec.paste_into.is_none()
                && button.pressed_as == spec.label
                && pressed_target.as_deref() == spec.target
        })
    }

    fn take_keys(&self) -> Vec<Key> {
        self.with(|inner| std::mem::take(&mut inner.keys))
    }

    fn end_frame(&self) {
        self.with(|inner| {
            let mut gone = Vec::new();
            for (key, field) in &mut inner.fields {
                if !std::mem::take(&mut field.drawn) {
                    if field.live && !field.deferred_paste.is_empty() {
                        field.apply_deferred_paste();
                        field.edit_on_hide = Some(field.value.clone());
                    }
                    if std::mem::replace(&mut field.live, false) {
                        field.mount += 1;
                    }
                    field.composing = false;
                    field.deferred_paste.clear();
                    field.shown = Rect::NOTHING;
                    gone.push(key.clone());
                }
            }
            for button in inner.buttons.values_mut() {
                if !std::mem::take(&mut button.drawn) {
                    button.pressed = false;
                    button.shown = Rect::NOTHING;
                }
            }
            if inner
                .focused
                .as_ref()
                .is_some_and(|focused| gone.contains(focused))
            {
                inner.focused = None;
            }
        });
    }

    fn focused(&self) -> Option<String> {
        self.with(|inner| inner.focused.clone())
    }
}
