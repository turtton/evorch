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
pub(in crate::core_client) mod inbox;
pub mod route;
pub mod sheet;
pub mod theme_store;

use egui::Vec2;
use workbench_protocol::ids::{ProjectId, ThreadId};

use super::features::FeatureId;
use super::shell::CoreTab;

pub use route::Route;

use crate::theme::tokens::{WEB_DOCK_MIN_HEIGHT, WEB_DOCK_MIN_WIDTH};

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
    /// How many questions and approvals wait, for the Inbox button of the footer.
    inbox: usize,
}

const SURFACE: &str = "core-client-web-surface";

fn set_surface(ctx: &egui::Context, surface: Surface) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(SURFACE), surface));
}

fn surface(ctx: &egui::Context) -> Option<Surface> {
    ctx.data(|data| data.get_temp(egui::Id::unique(SURFACE)))
}

/// Whether the window is the Web's. The desktop window never marks itself.
pub(in crate::core_client) fn is_web(ctx: &egui::Context) -> bool {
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
pub(in crate::core_client) fn coarse_pointer(ctx: &egui::Context) -> bool {
    surface(ctx).is_some_and(|surface| surface.coarse)
}

/// What waits in the Inbox, for the footer's button; `None` unless the Web draws its dock.
pub(in crate::core_client) fn dock_inbox_count(ctx: &egui::Context) -> Option<usize> {
    surface(ctx)
        .filter(|surface| surface.layout == Layout::Dock)
        .map(|surface| surface.inbox)
}

/// Tells the panes how many questions and approvals wait.
pub(super) fn set_inbox_count(ctx: &egui::Context, count: usize) {
    if let Some(surface) = surface(ctx) {
        set_surface(
            ctx,
            Surface {
                inbox: count,
                ..surface
            },
        );
    }
}

/// What a pane and the sheet pass each other within a frame: the fields that ask for the edit
/// sheet, and the outcomes of the sheets closed since the fields last looked.
#[derive(Debug, Clone, Default)]
struct Mailbox {
    requests: Vec<(String, String, String)>,
    closed: Vec<(String, sheet::Outcome)>,
}

const MAILBOX: &str = "core-client-web-edit-mailbox";

fn with_mailbox<R>(ctx: &egui::Context, f: impl FnOnce(&mut Mailbox) -> R) -> R {
    ctx.data_mut(|data| f(data.get_temp_mut_or_default(egui::Id::unique(MAILBOX))))
}

/// Opens the edit sheet for the field `key`, which `label` names, over `value`; its outcome
/// comes back through [`take_closed`].
pub(in crate::core_client) fn ask_edit(ctx: &egui::Context, key: &str, label: &str, value: &str) {
    let (key, label, value) = (key.to_owned(), label.to_owned(), value.to_owned());
    with_mailbox(ctx, |mailbox| mailbox.requests.push((key, label, value)));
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
            .position(|(key, _)| key.starts_with(prefix))?;
        Some(mailbox.closed.remove(at))
    })
}

/// A text field of a pane, on the Web: the text as it stands, and a tap that opens the edit
/// sheet over it. Egui's own text edit gets no focus in a browser tab, so the Web's panes edit
/// through the sheet. The text is written back when the sheet closes with Done, and stays as it
/// was on Cancel.
pub(in crate::core_client) fn edit_through_sheet(
    ui: &mut egui::Ui,
    key: &str,
    label: &str,
    hint: &str,
    text: &mut String,
) {
    let ctx = ui.ctx().clone();
    let done = with_mailbox(&ctx, |mailbox| {
        let at = mailbox
            .closed
            .iter()
            .position(|(closed, _)| closed == key)?;
        Some(mailbox.closed.remove(at).1)
    });
    if let Some(sheet::Outcome::Done(edited)) = done {
        *text = edited;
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
        ask_edit(&ctx, key, label, text);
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
    /// What the sheet last closed with, until the field it was opened for takes it.
    edited: Option<(String, sheet::Outcome)>,
    /// The project and thread the address was last made to match.
    seen: Option<Selection>,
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
            edited: None,
            seen: None,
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

    pub fn route(&self) -> &Route {
        &self.route
    }

    /// The person went to `route`: it is a new entry of the history.
    pub fn go(&mut self, route: Route) {
        if self.route != route {
            self.route = route;
            self.pushed = true;
            self.changed = true;
        }
    }

    /// The address bar changed (a link, or the back button): follow it without adding to the
    /// history.
    pub fn apply_hash(&mut self, hash: &str) {
        self.route = Route::parse(hash);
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
        egui_commonmark::text_observer::set_finger_pointer(ctx, self.coarse);
        set_surface(
            ctx,
            Surface {
                layout,
                coarse: self.coarse,
                inbox: surface(ctx).map_or(0, |surface| surface.inbox),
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
            CoreTab::Inbox => Route::Inbox,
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
        self.sheet.open(key, label, value);
        self.changed = true;
    }

    /// What the edit sheet closed with, once: the field it was opened for and Done with the text
    /// to write back, or Cancelled.
    pub fn take_edit(&mut self) -> Option<(String, sheet::Outcome)> {
        self.edited.take()
    }

    pub(super) fn show_sheet(&mut self, ctx: &egui::Context) {
        let requests = with_mailbox(ctx, |mailbox| std::mem::take(&mut mailbox.requests));
        for (key, label, value) in requests {
            self.sheet.open(key, label, &value);
        }
        if let Some(edited) = self.sheet.show(ctx) {
            with_mailbox(ctx, |mailbox| mailbox.closed.push(edited.clone()));
            self.edited = Some(edited);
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
