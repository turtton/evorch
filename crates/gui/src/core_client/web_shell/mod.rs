//! The Web's shell: what a browser tab draws of the core client.
//!
//! A wide window (from [`WEB_DOCK_MIN_WIDTH`] by [`WEB_DOCK_MIN_HEIGHT`] points) draws the
//! desktop's dock with the panes and features the person approved ([`allow`]) and an Inbox pane
//! of its own; a narrower one draws one column ([`compact`]): a screen at a time, with a top bar,
//! reached and left by the address hash ([`Route`]). The desktop window never builds this, and
//! its dock, menus and files stay as they were.
pub mod allow;
#[cfg(target_arch = "wasm32")]
pub mod browser;
pub(in crate::core_client) mod compact;
pub mod dom;
pub mod drafts;
#[cfg(test)]
mod instance_tests;
pub mod outbox;
pub mod route;
pub mod sheet;
pub mod theme_store;
pub mod viewport;

use egui::Vec2;
use workbench_protocol::ids::{ProjectId, ThreadId};

use super::ReloadNotice;
use super::features::FeatureId;
use super::shell::CoreTab;

pub use route::Route;

use crate::theme::tokens::{WEB_DOCK_MIN_HEIGHT, WEB_DOCK_MIN_WIDTH};

pub(super) fn reload_banner(ui: &mut egui::Ui, notice: ReloadNotice) {
    use crate::theme::tokens::{SP_2, SP_3, TOUCH_TARGET, palette};

    let label = match notice {
        ReloadNotice::CoreChanged => "The core changed.",
        ReloadNotice::Incompatible { .. } => "This page does not match the core.",
    };
    let p = palette();
    egui::Panel::top("web-reload-banner")
        .frame(
            egui::Frame::new()
                .fill(p.WARNING_SURFACE)
                .inner_margin(egui::Margin::symmetric(SP_3 as i8, SP_2 as i8)),
        )
        .show(ui, |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_sized([TOUCH_TARGET, TOUCH_TARGET], egui::Button::new("Reload"))
                    .clicked()
                {
                    #[cfg(target_arch = "wasm32")]
                    browser::reload();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(label).color(p.WARNING_FG)).wrap());
                });
            });
        });
}

/// How the Web draws the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// The dock of the desktop, over its footer.
    Dock,
    /// One screen at a time, under a top bar.
    Compact,
}

/// The layout for a window of `size` points: the dock wants room for its columns and for the
/// conversation between them, and a phone on its side is wide enough but not tall enough.
pub fn layout_for(size: Vec2) -> Layout {
    if size.x >= WEB_DOCK_MIN_WIDTH && size.y >= WEB_DOCK_MIN_HEIGHT {
        Layout::Dock
    } else {
        Layout::Compact
    }
}

/// What the panes can ask the Web shell about itself while they are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Surface {
    layout: Layout,
    /// A finger is the pointer: text is not selected by dragging, and each message has a Copy.
    coarse: bool,
    /// How many questions and approvals wait, for the Decisions button of the footer.
    decisions: usize,
}

const SURFACE: &str = "core-client-web-surface";

fn set_surface(ctx: &egui::Context, surface: Surface) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(SURFACE), surface));
}

fn surface(ctx: &egui::Context) -> Option<Surface> {
    ctx.data(|data| data.get_temp(egui::Id::unique(SURFACE)))
}

/// Whether the window is the Web's. The desktop window never marks itself.
pub(crate) fn is_web(ctx: &egui::Context) -> bool {
    surface(ctx).is_some()
}

/// Whether the Web draws one column.
pub(in crate::core_client) fn compact(ctx: &egui::Context) -> bool {
    surface(ctx).is_some_and(|surface| surface.layout == Layout::Compact)
}

/// Whether the Web draws one column (`Some(true)`) or the dock (`Some(false)`); `None` off the Web.
pub(in crate::core_client) fn compact_layout(ctx: &egui::Context) -> Option<bool> {
    surface(ctx).map(|surface| surface.layout == Layout::Compact)
}

/// Whether the pointer is a finger (see [`Surface::coarse`]).
pub(crate) fn coarse_pointer(ctx: &egui::Context) -> bool {
    surface(ctx).is_some_and(|surface| surface.coarse)
}

/// What waits in Decisions, for the footer's button; `None` unless the Web draws its dock.
pub(in crate::core_client) fn dock_decisions_count(ctx: &egui::Context) -> Option<usize> {
    surface(ctx)
        .filter(|surface| surface.layout == Layout::Dock)
        .map(|surface| surface.decisions)
}

/// Tells the panes how many questions and approvals wait.
pub(super) fn set_decisions_count(ctx: &egui::Context, count: usize) {
    if let Some(surface) = surface(ctx) {
        set_surface(
            ctx,
            Surface {
                decisions: count,
                ..surface
            },
        );
    }
}

/// A sheet that closed, until the field it was opened for takes what it closed with.
#[derive(Debug, Clone)]
struct Closed {
    key: String,
    instance: u64,
    generation: u64,
    outcome: sheet::Outcome,
}

/// A field that asks for the edit sheet.
#[derive(Debug, Clone)]
struct Request {
    key: String,
    instance: u64,
    generation: u64,
    label: String,
    value: String,
    fullscreen: bool,
}

/// What a pane and the sheet pass each other within a frame: the fields that ask for the edit
/// sheet, and the outcomes of the sheets closed since the fields last looked.
///
/// An outcome is the field's only while it is the instance of the field that opened the sheet (a
/// field of the same key that was not drawn in between is another instance: the dialog of another
/// conversation, or the same one opened again), and only on the screen it was opened on (see
/// [`WebShell::generation`]).
#[derive(Debug, Clone, Default)]
struct Mailbox {
    /// The screen the person is on, as of this frame.
    generation: u64,
    requests: Vec<Request>,
    closed: Vec<Closed>,
    /// For each field key: its current instance and the pass it was last drawn in.
    instances: std::collections::BTreeMap<String, (u64, u64)>,
    last_instance: u64,
}

const MAILBOX: &str = "core-client-web-edit-mailbox";

fn with_mailbox<R>(ctx: &egui::Context, f: impl FnOnce(&mut Mailbox) -> R) -> R {
    ctx.data_mut(|data| f(data.get_temp_mut_or_default(egui::Id::unique(MAILBOX))))
}

/// The instance of the field `key` that is drawn now: a field drawn in the pass before is the same
/// instance, one that was not is a new one.
fn field_instance(ctx: &egui::Context, key: &str) -> u64 {
    let pass = ctx.cumulative_pass_nr();
    with_mailbox(ctx, |mailbox| {
        let continues = mailbox
            .instances
            .get(key)
            .is_some_and(|(_, seen)| *seen + 1 >= pass);
        if !continues {
            mailbox.last_instance += 1;
            let instance = mailbox.last_instance;
            mailbox.instances.insert(key.to_owned(), (instance, pass));
        }
        let entry = mailbox.instances.get_mut(key).expect("just inserted");
        entry.1 = pass;
        entry.0
    })
}

/// Opens the edit sheet for the field `key`, which `label` names, over `value`; its outcome
/// comes back through [`take_closed`]. Not tied to an instance of the field: for the fields a
/// screen draws once.
pub(in crate::core_client) fn ask_edit(ctx: &egui::Context, key: &str, label: &str, value: &str) {
    ask_edit_for(ctx, key, 0, label, value);
}

pub(in crate::core_client) fn ask_fullscreen_edit(
    ctx: &egui::Context,
    key: &str,
    label: &str,
    value: &str,
) {
    ask_sized_edit(ctx, key, 0, label, value, true);
}

fn ask_edit_for(ctx: &egui::Context, key: &str, instance: u64, label: &str, value: &str) {
    ask_sized_edit(ctx, key, instance, label, value, false);
}

fn ask_sized_edit(
    ctx: &egui::Context,
    key: &str,
    instance: u64,
    label: &str,
    value: &str,
    fullscreen: bool,
) {
    with_mailbox(ctx, |mailbox| {
        let request = Request {
            key: key.to_owned(),
            instance,
            generation: mailbox.generation,
            label: label.to_owned(),
            value: value.to_owned(),
            fullscreen,
        };
        mailbox.requests.push(request);
    });
    ctx.request_repaint();
}

/// The outcome of a sheet closed for a field whose key starts with `prefix`, once.
pub(in crate::core_client) fn take_closed(
    ctx: &egui::Context,
    prefix: &str,
) -> Option<(String, sheet::Outcome)> {
    with_mailbox(ctx, |mailbox| {
        let at = mailbox
            .closed
            .iter()
            .position(|closed| closed.key.starts_with(prefix))?;
        let closed = mailbox.closed.remove(at);
        Some((closed.key, closed.outcome))
    })
}

/// A text field of a pane, on the Web.
///
/// One column (and a window without the page's elements): the text as it stands, and a tap that
/// opens the edit sheet over it, because egui's own text edit gets no keyboard in a browser tab.
/// The text is written back when the sheet closes with Done, and stays as it was on Cancel.
/// The dock: the page's own element over the field, edited in place.
pub(crate) fn edit_through_sheet(
    ui: &mut egui::Ui,
    key: &str,
    label: &str,
    hint: &str,
    text: &mut String,
) {
    let ctx = ui.ctx().clone();
    let instance = field_instance(&ctx, key);
    // What the sheet closed with belongs to this field whichever way it is drawn now: the window may
    // have been resized from one column to the dock while the sheet was open.
    let done = with_mailbox(&ctx, |mailbox| {
        let at = mailbox
            .closed
            .iter()
            .position(|closed| closed.key == key && closed.instance == instance)?;
        Some(mailbox.closed.remove(at).outcome)
    });
    if let Some(sheet::Outcome::Done(edited)) = done {
        *text = edited;
    }
    if dom::available(&ctx) && !compact(&ctx) {
        let size = egui::vec2(ui.available_width(), dom::field_height(2.0));
        dom::Field::new(key, dom::Kind::Multiline, label)
            .hint(hint)
            .show(ui, text, size);
        return;
    }
    let shown = if text.is_empty() { hint } else { text.as_str() };
    let colour = if text.is_empty() {
        crate::theme::tokens::palette().TEXT_MUTED
    } else {
        crate::theme::tokens::palette().TEXT
    };
    let field = egui::Button::new(egui::RichText::new(shown).color(colour))
        .wrap()
        .min_size(egui::vec2(
            ui.available_width(),
            crate::theme::tokens::TOUCH_TARGET,
        ));
    if ui.add(field).on_hover_text("Edit").clicked() {
        ask_edit_for(&ctx, key, instance, label, text);
    }
}

/// The Web shell's own state; a screen holds one only on the Web.

#[derive(Debug)]
pub struct WebShell {
    route: Route,
    /// The route the selection and the dock were last made to follow.
    applied: Option<Route>,
    /// The route changed by what the person pressed, not yet given to the address bar.
    pushed: bool,
    coarse: bool,
    /// The screen changed since the frame last asked: another frame is wanted to draw it.
    changed: bool,
    sheet: sheet::EditSheet,
    /// Counts the screens the person has been on: a sheet, and what one closed with, belong to the
    /// screen they were opened on and are dropped when the person leaves it (the back button, a
    /// link, another conversation).
    generation: u64,
    /// What the sheet last closed with, until the field it was opened for takes it.
    edited: Option<(String, sheet::Outcome)>,
    /// The project and thread the address was last made to match.
    seen: Option<Selection>,
    pub(super) thread_lists: compact::ThreadLists,
}

type Selection = (Option<ProjectId>, Option<ThreadId>);

impl Default for WebShell {
    fn default() -> Self {
        Self {
            route: Route::Projects,
            applied: None,
            pushed: false,
            coarse: false,
            changed: false,
            sheet: sheet::EditSheet::default(),
            generation: 0,
            edited: None,
            seen: None,
            thread_lists: Default::default(),
        }
    }
}

impl WebShell {
    /// The screen the address named when the page opened.
    #[must_use]
    pub fn with_route(mut self, route: Route) -> Self {
        self.route = route;
        self
    }

    /// Whether the page was opened on a device whose pointer is a finger (the media query
    /// `(pointer: coarse)`); a touch event also tells, whatever this says.
    #[must_use]
    pub fn with_coarse_pointer(mut self, coarse: bool) -> Self {
        self.coarse = coarse;
        self
    }

    /// The person leaves the screen: its sheet, and what a sheet closed with that no field has
    /// taken, are dropped, so that nothing typed on it reaches a field of the next one.
    fn leave_screen(&mut self) {
        self.generation += 1;
        self.sheet.discard();
        self.edited = None;
    }

    pub fn route(&self) -> &Route {
        &self.route
    }

    /// The person went to `route`: it is a new entry of the history.
    pub fn go(&mut self, route: Route) {
        if self.route != route {
            self.leave_screen();
            self.route = route;
            self.pushed = true;
            self.changed = true;
        }
    }

    /// The address bar changed (a link, or the back button): follow it without adding to the
    /// history.
    pub fn apply_hash(&mut self, hash: &str) {
        let route = Route::parse(hash);
        if self.route != route {
            self.leave_screen();
        }
        self.route = route;
        self.pushed = false;
        self.changed = true;
    }

    /// The hash to put in the address bar, once, after the person went somewhere.
    pub fn take_hash(&mut self) -> Option<String> {
        std::mem::take(&mut self.pushed).then(|| self.route.hash())
    }

    pub fn layout(&self, size: Vec2) -> Layout {
        layout_for(size)
    }

    /// Marks the frame as the Web's for the panes, and learns whether a finger is the pointer.
    pub(super) fn begin_frame(&mut self, ctx: &egui::Context, layout: Layout) {
        let generation = self.generation;
        with_mailbox(ctx, |mailbox| {
            mailbox.generation = generation;
            mailbox
                .closed
                .retain(|closed| closed.generation == generation);
        });
        dom::begin_frame(ctx);
        if ctx.input(|input| {
            input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::Touch { .. }))
        }) {
            self.coarse = true;
        }
        if self.coarse && ctx.global_style().interaction.selectable_labels {
            // A drag that starts on a label selects its text, so a finger could not scroll.
            ctx.all_styles_mut(|style| style.interaction.selectable_labels = false);
        }
        // A code block is a read-only text edit, which takes the focus when clicked; on the Web no
        // egui text edit takes the keyboard (K10), whatever the pointer is, so it is drawn as text
        // that takes neither the focus nor a drag. Its Copy button stays.
        egui_commonmark::text_observer::set_finger_pointer(ctx, true);
        set_surface(
            ctx,
            Surface {
                layout,
                coarse: self.coarse,
                decisions: surface(ctx).map_or(0, |surface| surface.decisions),
            },
        );
    }

    /// The thread the dock follows, as a route.
    pub(super) fn dock_route(
        &self,
        project: Option<&workbench_protocol::ids::ProjectId>,
        thread: Option<&ThreadId>,
    ) -> Route {
        if self.route == Route::Admin {
            return Route::Admin;
        }
        match (thread, project) {
            (Some(thread), _) => Route::Conversation(thread.clone()),
            (None, Some(project)) => Route::Threads(project.clone()),
            (None, None) => Route::Projects,
        }
    }

    /// Records the selection the address matches.
    pub(super) fn note_selection(&mut self, now: Selection) {
        self.seen = Some(now);
    }

    /// Whether the selection is not the one the address matches, which it is from now on.
    pub(super) fn selection_moved(&mut self, now: Selection) -> bool {
        let moved = self.seen.as_ref() != Some(&now);
        self.seen = Some(now);
        moved
    }

    /// One column: the selection moved without the screen following (a link to a conversation,
    /// a branch that was made); the screen shows the conversation now selected.
    pub(super) fn follow_selection(&mut self, before: &Selection, now: &Selection) {
        if before == now {
            return;
        }
        let route = match now {
            (_, Some(thread)) => Route::Conversation(thread.clone()),
            (Some(project), None) => Route::Threads(project.clone()),
            (None, None) => Route::Projects,
        };
        self.go(route);
    }

    pub(super) fn set_derived(&mut self, route: Route) {
        if self.route != route {
            self.leave_screen();
            self.route = route;
            self.pushed = true;
        }
        self.applied = Some(self.route.clone());
    }

    /// Whether `route` is a screen the selection and the dock have not followed yet.
    pub(super) fn unapplied(&self) -> bool {
        self.applied.as_ref() != Some(&self.route)
    }

    pub(super) fn mark_applied(&mut self) {
        self.applied = Some(self.route.clone());
    }

    pub(super) fn take_screen_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// The pane a frame brought forward, as the screen to show in one column.
    pub(super) fn follow_tab(&mut self, tab: CoreTab, thread: Option<&ThreadId>) {
        let route = match tab {
            CoreTab::Projects => Route::Projects,
            CoreTab::Conversation => thread.map_or(Route::Projects, |thread| {
                Route::Conversation(thread.clone())
            }),
            CoreTab::Decisions => Route::Decisions,
            tab if allow::tab_allowed(&tab) => Route::Pane {
                thread: thread.filter(|_| has_thread(&tab)).cloned(),
                tab,
            },
            _ => return,
        };
        self.go(route);
    }

    /// Opens the edit sheet for the field `key`, which `label` names, over its text `value`.
    pub fn request_edit(&mut self, key: &str, label: &str, value: &str) {
        self.sheet.open(key, 0, label, value);
        self.changed = true;
    }

    /// What the edit sheet closed with, once: the field it was opened for and Done with the text
    /// to write back, or Cancelled.
    pub fn take_edit(&mut self) -> Option<(String, sheet::Outcome)> {
        self.edited.take()
    }

    pub(super) fn show_sheet(&mut self, ctx: &egui::Context) {
        let requests = with_mailbox(ctx, |mailbox| std::mem::take(&mut mailbox.requests));
        for request in requests {
            if request.generation == self.generation {
                self.sheet.open_sized(
                    request.key,
                    request.instance,
                    request.label,
                    &request.value,
                    request.fullscreen,
                );
            }
        }
        if let Some((key, instance, outcome)) = self.sheet.show(ctx) {
            let closed = Closed {
                key: key.clone(),
                instance,
                generation: self.generation,
                outcome: outcome.clone(),
            };
            with_mailbox(ctx, |mailbox| mailbox.closed.push(closed));
            self.edited = Some((key, outcome));
            ctx.request_repaint();
        }
    }
}

/// Whether a pane shows what belongs to one thread, so that its address names the thread.
fn has_thread(tab: &CoreTab) -> bool {
    matches!(
        tab,
        CoreTab::Plan
            | CoreTab::Context
            | CoreTab::ShellJobs
            | CoreTab::WorkingNote
            | CoreTab::Run(_)
            | CoreTab::Feature(
                FeatureId::Execution
                    | FeatureId::Lanes
                    | FeatureId::Artifacts
                    | FeatureId::PullRequests
            )
    )
}
