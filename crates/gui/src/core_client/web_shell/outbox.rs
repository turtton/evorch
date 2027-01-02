//! What the tab shows of the messages it sent from the composer, until the core has them (plan v3
//! §2.3), as the page at `/` does.
//!
//! - **Sending**: the request is under way. The composer of the thread is locked and shows the
//!   words itself (see `conversation::locked_text`); nothing else draws them.
//! - **Accepted**: the core took the message in, and its row is not drawn yet. The words are drawn
//!   as an ordinary row of the person's; after [`ACCEPTED_BUBBLE_BOUND`] a notice above the
//!   composer says that the row is not shown (see `conversation::send_notice`).
//! - **Unconfirmed**: no answer came, so whether the core took the message is not known. It is
//!   never sent again by itself; **Resend** posts the very request that was sent, and only when the
//!   core that took it answers and has no record of it (see `connection::web::link`).
//! - **Not sent**: the core refused it, for good (a request it never saw, such as a body over its
//!   limit, counts too). **Restore to composer** adds the words to what the composer holds.
//! - **From another version**: a record this page cannot send again (it was made by a page that
//!   spoke another protocol). Its words are shown, to copy; only **Dismiss** is left.
//!
//! The words of a message are drawn in one place at a time (see [`Place`]): the pending row of an
//! accepted message is hidden while its row or its queue line draws them. The entry of a message
//! the core took in goes away once its row is drawn, or it was withdrawn; Dismiss and Restore to
//! composer remove a bubble's entry too, and the record of it in storage.
//!
//! The desktop keeps bubbles too, in its own mode (see [`Outbox::desktop`]): they are found by
//! the submission of the message only, are drawn by [`show_desktop`], and are never saved.
use workbench_protocol::ids::{RequestId, ThreadId};

use crate::core_client::conversation::Reattach;

/// How long after the core took a message in it is said that its row is not shown.
pub(in crate::core_client) const ACCEPTED_BUBBLE_BOUND: std::time::Duration =
    std::time::Duration::from_secs(30);

/// Where a thread view draws the words of a message this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::core_client) enum Place {
    /// Its committed row, words included.
    Row,
    /// The preview of its line in the queue.
    Queue,
    Bubble,
    /// Nowhere: it was withdrawn.
    Gone,
}

/// Where a message is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Sending,
    /// The core took it in (see [`Entry::accepted_at`]).
    Accepted,
    Unconfirmed,
    /// Refused for good, and why.
    NotSent(String),
    /// A record of a page of another version.
    Foreign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: u64,
    pub thread: ThreadId,
    pub text: String,
    pub state: State,
    /// The request that carried it, once it was sent (the key of its record).
    pub request: Option<RequestId>,
    /// The submission of the message, known when the bubble is made: what the record of a message
    /// that has no request yet (still sending, or refused before an answer) is found by. Dismiss
    /// and Restore drop that one record, never another one with the same words.
    pub submission: Option<String>,
    /// Sent by this page (a record of an earlier page is not what the results of this page's sends
    /// are about).
    pub live: bool,
    /// A Resend is under way.
    pub busy: bool,
    /// What the last Resend found, when it did not post (the core could not be asked, or is
    /// another one now).
    pub note: Option<String>,
    /// What the composer still had to have attached again when the message was sent, given back
    /// by Restore to composer. Empty for the Web's entries.
    pub reattach: Reattach,
    /// When the core was first known to have taken the message in.
    pub accepted_at: Option<web_time::Instant>,
}

impl Entry {
    fn accept(&mut self, now: web_time::Instant) {
        self.state = State::Accepted;
        self.accepted_at.get_or_insert(now);
        self.busy = false;
        self.note = None;
    }
}

/// What the person pressed on a bubble, or what drawing the conversation found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Resend(u64),
    Restore(u64),
    Dismiss(u64),
    /// The row of the message is drawn: the bubble is taken away, unless the pass that drew
    /// it is discarded (see `CoreClientScreen::ui`).
    Shown(u64),
}

#[derive(Debug, Default)]
pub struct Outbox {
    /// The tab sends through the Web adapter, so a message waits here.
    active: bool,
    /// The desktop's window draws this state (see [`Outbox::desktop`]).
    desktop: bool,
    next: u64,
    entries: Vec<Entry>,
    /// Records in storage that this page could not read at all, and so cannot show.
    unreadable: usize,
}

impl Outbox {
    /// The tab keeps a bubble per message from now on.
    pub fn activate(&mut self) {
        self.active = true;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// The window is the desktop's (or, with `false`, the page at `/`).
    pub fn set_desktop(&mut self, on: bool) {
        self.desktop = on;
    }

    /// A desktop window keeps a bubble per composer message until the core accepts it. Never
    /// while the Web adapter sends.
    pub fn desktop(&self) -> bool {
        self.desktop && !self.active
    }

    /// The desktop's bubble of the message of `submission`.
    fn desktop_entry(&mut self, submission: &str) -> Option<&mut Entry> {
        if !self.desktop() {
            return None;
        }
        self.entries
            .iter_mut()
            .find(|entry| entry.submission.as_deref() == Some(submission))
    }

    /// A message of the desktop's composer goes out. The entry is not `live`: what the Web's
    /// methods do by thread never touches it.
    pub fn begin_desktop(
        &mut self,
        thread: ThreadId,
        text: String,
        submission: String,
        reattach: Reattach,
    ) {
        self.push(thread, text, State::Sending);
        if let Some(entry) = self.entries.last_mut() {
            entry.submission = Some(submission);
            entry.reattach = reattach;
        }
    }

    pub fn has_desktop(&self, submission: &str) -> bool {
        self.desktop()
            && self
                .entries
                .iter()
                .any(|entry| entry.submission.as_deref() == Some(submission))
    }

    /// No answer came for the message of `submission`, which was sent as `request`.
    pub fn desktop_unconfirmed(&mut self, submission: &str, request: &RequestId) {
        if let Some(entry) = self.desktop_entry(submission)
            && entry.state == State::Sending
        {
            entry.state = State::Unconfirmed;
            entry.request = Some(request.clone());
        }
    }

    /// The message of `submission` was not sent, or the core refused it for good.
    pub fn desktop_refused(&mut self, submission: &str, reason: &str) {
        if let Some(entry) = self.desktop_entry(submission)
            && matches!(entry.state, State::Sending | State::Unconfirmed)
        {
            entry.state = State::NotSent(reason.to_owned());
        }
    }

    /// The message of `thread` that is being put to the core now: the composer of the thread is
    /// locked while there is one. A record recovered from storage is never one.
    pub fn sending(&self, thread: &ThreadId) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| &entry.thread == thread && entry.state == State::Sending)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn of_thread<'a>(&'a self, thread: &'a ThreadId) -> impl Iterator<Item = &'a Entry> {
        self.entries
            .iter()
            .filter(move |entry| &entry.thread == thread)
    }

    pub fn unreadable(&self) -> usize {
        self.unreadable
    }

    pub fn set_unreadable(&mut self, count: usize) {
        self.unreadable = count;
    }

    fn push(&mut self, thread: ThreadId, text: String, state: State) -> u64 {
        self.next += 1;
        self.entries.push(Entry {
            id: self.next,
            thread,
            text,
            state,
            request: None,
            submission: None,
            live: false,
            busy: false,
            note: None,
            reattach: Reattach::default(),
            accepted_at: None,
        });
        self.next
    }

    /// A message of `thread` goes out, as the submission `submission`.
    pub fn begin(&mut self, thread: ThreadId, text: String, submission: Option<String>) -> u64 {
        let id = self.push(thread, text, State::Sending);
        if let Some(entry) = self.entries.last_mut() {
            entry.live = true;
            entry.submission = submission;
        }
        id
    }

    /// The message of `thread` that is being put to the core now: at most one, whatever older ones
    /// wait for.
    fn in_flight(&mut self, thread: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| {
            entry.live && entry.thread.as_str() == thread && entry.state == State::Sending
        })
    }

    /// The core took the message of `submission` in. A bubble that waited for that now waits
    /// for its row; one that said it was not sent goes away.
    pub fn accepted(&mut self, submission: &str, now: web_time::Instant) {
        let found = |entry: &Entry| entry.submission.as_deref() == Some(submission);
        if let Some(at) = self.entries.iter().position(found) {
            self.accept_at(at, now);
        }
    }

    /// The core took the request in. A record recovered from storage knows no submission, so
    /// no row can be matched with it: its bubble ends.
    pub fn accepted_request(&mut self, request: &RequestId, now: web_time::Instant) {
        let found = |entry: &Entry| entry.request.as_ref() == Some(request);
        if let Some(at) = self.entries.iter().position(found) {
            self.accept_at(at, now);
        }
    }

    fn accept_at(&mut self, at: usize, now: web_time::Instant) {
        let entry = &mut self.entries[at];
        match entry.state {
            State::Sending | State::Unconfirmed if entry.submission.is_some() => entry.accept(now),
            State::Accepted => {}
            _ => {
                self.entries.remove(at);
            }
        }
    }

    /// No answer came for the message of `thread`, which was sent as `request`.
    pub fn unconfirmed(&mut self, thread: &str, request: &RequestId) {
        if let Some(entry) = self.in_flight(thread) {
            entry.state = State::Unconfirmed;
            entry.request = Some(request.clone());
            entry.busy = false;
        }
    }

    /// The core refused the message of `thread`, for good.
    pub fn refused(&mut self, thread: &str, reason: &str) {
        if let Some(entry) = self.in_flight(thread) {
            entry.state = State::NotSent(reason.to_owned());
            entry.busy = false;
        }
    }

    /// The message of `thread` was not put to the core at all (the connection was down, or its cut
    /// was being replaced). Its words go back where they came from: the entry is gone, and they
    /// are returned for the composer, which takes them when it holds none of its own. When it
    /// does, the message stays as not sent.
    pub fn unsent(&mut self, thread: &str, reason: &str, composer_empty: bool) -> Option<String> {
        let at = self.entries.iter().position(|entry| {
            entry.live && entry.thread.as_str() == thread && entry.state == State::Sending
        })?;
        if composer_empty {
            return Some(self.entries.remove(at).text);
        }
        self.entries[at].state = State::NotSent(reason.to_owned());
        None
    }

    /// The message of `thread` and of this submission that this page sent and that is still waiting
    /// (sending, unconfirmed or refused) is taken out of the bubbles and its words returned: for a
    /// screen that draws no bubble (a new conversation), where the words go back to the composer.
    /// Another message of the same thread that is also waiting stays where it is. Without a
    /// submission, the first one waiting.
    pub fn take_waiting(&mut self, thread: &str, submission: Option<&str>) -> Option<String> {
        let at = self.entries.iter().position(|entry| {
            entry.live
                && entry.thread.as_str() == thread
                && !matches!(entry.state, State::Foreign | State::Accepted)
                && submission.is_none_or(|wanted| entry.submission.as_deref() == Some(wanted))
        })?;
        Some(self.entries.remove(at).text)
    }

    /// A record found in storage when the page opened.
    pub fn recovered(&mut self, thread: ThreadId, text: String, request: RequestId, state: State) {
        let id = self.push(thread, text, state);
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.request = Some(request);
        }
    }

    pub fn request_state(&mut self, request: &RequestId, state: State) {
        if let Some(entry) = self.by_request(request) {
            entry.state = state;
            entry.busy = false;
        }
    }

    fn by_request(&mut self, request: &RequestId) -> Option<&mut Entry> {
        self.entries
            .iter_mut()
            .find(|entry| entry.request.as_ref() == Some(request))
    }

    /// A Resend of `request` starts, or ends with what it found.
    pub fn resending(&mut self, request: &RequestId, busy: bool, note: Option<String>) {
        if let Some(entry) = self.by_request(request) {
            entry.busy = busy;
            entry.note = note;
        }
    }

    /// Takes the bubble of `request` away: the core took it in, or it was refused for good.
    pub fn take_request(&mut self, request: &RequestId) -> Option<Entry> {
        let at = self
            .entries
            .iter()
            .position(|entry| entry.request.as_ref() == Some(request))?;
        Some(self.entries.remove(at))
    }

    pub fn entry(&self, id: u64) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Takes a bubble away (Dismiss, or Restore to composer).
    pub fn remove(&mut self, id: u64) -> Option<Entry> {
        let at = self.entries.iter().position(|entry| entry.id == id)?;
        Some(self.entries.remove(at))
    }
}

/// What the core took in and does not show yet, said above the composer after
/// [`ACCEPTED_BUBBLE_BOUND`].
pub(in crate::core_client) const NOT_SHOWN_YET: &str = "Sent — not shown yet";

/// What a bubble says of where its message is. A message on its way or taken in has no bubble.
fn status(state: &State) -> Option<(String, egui::Color32)> {
    let palette = crate::theme::tokens::palette();
    match state {
        State::Sending | State::Accepted => None,
        State::Unconfirmed => Some((
            "Unconfirmed: no answer came, so it is not known whether the core has this message. \
             It is not sent again by itself."
                .to_owned(),
            palette.WARNING_FG,
        )),
        State::NotSent(reason) => Some((format!("Not sent: {reason}"), palette.ERROR_FG)),
        State::Foreign => Some((
            "Not sent: this message was made by a page of another version and cannot be sent \
             again from this one."
                .to_owned(),
            palette.ERROR_FG,
        )),
    }
}

/// Where the words of each message of `thread` that the core took in are drawn, by entry. A pass
/// computes it once: the pending row and the notice above the composer share it.
pub(in crate::core_client) fn accepted_places(
    outbox: &Outbox,
    thread: &ThreadId,
    place_of: impl Fn(&str) -> Place,
) -> Vec<(u64, Place)> {
    outbox
        .of_thread(thread)
        .filter(|entry| entry.state == State::Accepted)
        .filter_map(|entry| Some((entry.id, place_of(entry.submission.as_deref()?))))
        .collect()
}

/// Where the accepted message of `entry` is drawn; one no place was found for is drawn here.
pub(in crate::core_client) fn place_in(places: &[(u64, Place)], entry: &Entry) -> Place {
    places
        .iter()
        .find(|(id, _)| *id == entry.id)
        .map_or(Place::Bubble, |(_, place)| *place)
}

/// Whether the thread view draws anything for `entry`: not a message on its way, whose words the
/// locked composer holds, and not one whose words are drawn elsewhere. A message the core took in
/// is taken away once its row draws them, or it was withdrawn.
fn in_bubble(
    entry: &Entry,
    places: &[(u64, Place)],
    effects: &mut Vec<crate::core_client::shell::Effect>,
) -> bool {
    use crate::core_client::shell::Effect;
    match entry.state {
        State::Sending => false,
        State::Accepted => {
            let place = place_in(places, entry);
            match place {
                Place::Row => effects.push(Effect::Outbox(Intent::Shown(entry.id))),
                Place::Gone => effects.push(Effect::Outbox(Intent::Dismiss(entry.id))),
                Place::Queue | Place::Bubble => {}
            }
            place == Place::Bubble
        }
        State::Unconfirmed | State::NotSent(_) | State::Foreign => true,
    }
}

/// Whether the deadline of the accepted message of `entry` passed; before it, the frame that
/// reaches it is asked for.
pub(in crate::core_client) fn overdue(
    ui: &egui::Ui,
    entry: &Entry,
    frame_at: web_time::Instant,
) -> bool {
    let Some(at) = entry.accepted_at else {
        return false;
    };
    let left = (at + ACCEPTED_BUBBLE_BOUND).saturating_duration_since(frame_at);
    if !left.is_zero() {
        ui.ctx().request_repaint_after(left);
    }
    left.is_zero()
}

/// The accessible name of what waits under the conversation.
const PENDING_MESSAGE: &str = "Message not yet in the conversation";

/// The words of an accepted message, as an ordinary row of the person's, until its own row is
/// drawn.
fn pending_row(ui: &mut egui::Ui, entry: &Entry) {
    // A message of attachments only has no words to show before its row.
    if entry.text.is_empty() {
        return;
    }
    let group = egui::UiBuilder::new()
        .id_salt(("pending-message", entry.id))
        .accessibility_label(PENDING_MESSAGE)
        .accessibility_role(egui::accesskit::Role::Group);
    ui.scope_builder(group, |ui| {
        crate::panes::transcript_widgets::user_bubble(ui, &entry.text, &[], None);
    });
}

/// The entries of `thread` that the view draws: the pending rows of accepted messages, and the
/// bubbles of the others.
fn drawn<'a>(
    outbox: &'a Outbox,
    thread: &'a ThreadId,
    places: &[(u64, Place)],
    effects: &mut Vec<crate::core_client::shell::Effect>,
) -> (Vec<&'a Entry>, Vec<&'a Entry>) {
    outbox
        .of_thread(thread)
        .filter(|entry| in_bubble(entry, places, effects))
        .partition(|entry| entry.state == State::Accepted)
}

/// Draws what the page keeps of the messages of `thread`, under the conversation: the pending
/// rows, then the bubbles of the messages that were not taken in, with where each is and what can
/// be done about it. `locked` is whether the composer of the thread is locked, which Restore to
/// composer would write into. What is pressed goes to `effects`.
pub(in crate::core_client) fn show(
    ui: &mut egui::Ui,
    outbox: &Outbox,
    thread: &ThreadId,
    places: &[(u64, Place)],
    locked: bool,
    effects: &mut Vec<crate::core_client::shell::Effect>,
) {
    use crate::theme::tokens::*;
    let finger = crate::core_client::web_shell::coarse_pointer(ui.ctx());
    if outbox.unreadable() > 0 {
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!(
                    "{} unsent message(s) saved in this browser could not be read. They are left in its storage.",
                    outbox.unreadable()
                ))
                .size(FONT_SMALL)
                .color(palette().WARNING_FG),
            )
            .wrap(),
        );
    }
    let (rows, bubbles) = drawn(outbox, thread, places, effects);
    for entry in rows {
        pending_row(ui, entry);
    }
    for entry in bubbles {
        web_bubble(ui, entry, finger, locked, effects);
    }
}

/// One bubble of the page's.
fn web_bubble(
    ui: &mut egui::Ui,
    entry: &Entry,
    finger: bool,
    locked: bool,
    effects: &mut Vec<crate::core_client::shell::Effect>,
) {
    use crate::core_client::shell::Effect;
    use crate::theme::tokens::*;
    let palette = palette();
    ui.push_id(("web-outbox", entry.id), |ui| {
        egui::Frame::new()
            .fill(palette.SURFACE_RAISED)
            .stroke(egui::Stroke::new(STATUS_STROKE, palette.BORDER))
            .corner_radius(R_LG)
            .inner_margin(egui::Margin::symmetric(SP_3 as i8, SP_2 as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(egui::Label::new(egui::RichText::new(&entry.text)).wrap());
                if let Some((line, colour)) = status(&entry.state) {
                    ui.add(
                        egui::Label::new(egui::RichText::new(line).size(FONT_SMALL).color(colour))
                            .wrap(),
                    );
                }
                if let Some(note) = &entry.note {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(note)
                                .size(FONT_SMALL)
                                .color(palette.TEXT_MUTED),
                        )
                        .wrap(),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    if finger {
                        ui.spacing_mut().button_padding.y = (TOUCH_TARGET - FONT_BODY) / 2.0;
                    }
                    let button = |ui: &mut egui::Ui, label: &str, enabled: bool| {
                        ui.add_enabled(enabled, egui::Button::new(label)).clicked()
                    };
                    match entry.state {
                        State::Sending | State::Accepted => {}
                        State::Unconfirmed => {
                            if button(ui, "Resend", !entry.busy) {
                                effects.push(Effect::Outbox(Intent::Resend(entry.id)));
                            }
                        }
                        State::NotSent(_) => {
                            if button(ui, "Restore to composer", !locked) {
                                effects.push(Effect::Outbox(Intent::Restore(entry.id)));
                            }
                        }
                        State::Foreign => {}
                    }
                    if button(ui, "Copy", true) {
                        ui.ctx().copy_text(entry.text.clone());
                    }
                    if button(ui, "Dismiss", !entry.busy) {
                        effects.push(Effect::Outbox(Intent::Dismiss(entry.id)));
                    }
                });
            });
    });
}

/// Draws what `add` draws in a root `Ui` of its own, on the same layer and clip: egui cannot
/// enable a child of a disabled `Ui`, and the pane is disabled (and dimmed) while the window is
/// not connected.
pub(in crate::core_client) fn undimmed(
    ui: &mut egui::Ui,
    id: &str,
    add: impl FnOnce(&mut egui::Ui),
) {
    let area = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), f32::INFINITY),
    );
    let mut island = egui::Ui::new(
        ui.ctx().clone(),
        ui.unique_id().with(id),
        egui::UiBuilder::new()
            .layer_id(ui.layer_id())
            .style(ui.style().clone())
            .max_rect(area)
            .accessibility_parent(ui.unique_id()),
    );
    island.set_clip_rect(ui.clip_rect());
    add(&mut island);
    ui.allocate_rect(island.min_rect(), egui::Sense::hover());
}

/// Draws what the desktop keeps of the messages of `thread`: the pending rows, then the bubbles of
/// the messages that were not taken in.
///
/// The bubbles are drawn [`undimmed`], so that Restore to composer and Copy (which send nothing)
/// keep working while the window is not connected.
pub(in crate::core_client) fn show_desktop(
    ui: &mut egui::Ui,
    outbox: &Outbox,
    thread: &ThreadId,
    places: &[(u64, Place)],
    locked: bool,
    effects: &mut Vec<crate::core_client::shell::Effect>,
) {
    let (rows, bubbles) = drawn(outbox, thread, places, effects);
    for entry in rows {
        pending_row(ui, entry);
    }
    if bubbles.is_empty() {
        return;
    }
    undimmed(ui, "desktop-outbox", |ui| {
        for entry in bubbles {
            desktop_bubble(ui, entry, locked, effects);
        }
    });
}

fn desktop_bubble(
    ui: &mut egui::Ui,
    entry: &Entry,
    locked: bool,
    effects: &mut Vec<crate::core_client::shell::Effect>,
) {
    use crate::core_client::shell::Effect;
    use crate::theme::tokens::*;
    let palette = palette();
    let group = egui::UiBuilder::new()
        .id_salt(("desktop-bubble", entry.id))
        .accessibility_label(PENDING_MESSAGE)
        .accessibility_role(egui::accesskit::Role::Group);
    ui.scope_builder(group, |ui| {
        egui::Frame::new()
            .fill(palette.SURFACE_RAISED)
            .stroke(egui::Stroke::new(STATUS_STROKE, palette.BORDER))
            .corner_radius(R_LG)
            .inner_margin(egui::Margin::symmetric(SP_3 as i8, SP_2 as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // An unconfirmed message is folded to its status: the core may have it, and the
                // conversation may show it already.
                if entry.state != State::Unconfirmed && !entry.text.is_empty() {
                    ui.add(egui::Label::new(egui::RichText::new(&entry.text)).wrap());
                }
                if let Some((line, colour)) = status(&entry.state) {
                    ui.add(
                        egui::Label::new(egui::RichText::new(line).size(FONT_SMALL).color(colour))
                            .wrap(),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    if matches!(entry.state, State::NotSent(_))
                        && ui
                            .add_enabled(!locked, egui::Button::new("Restore to composer"))
                            .clicked()
                    {
                        effects.push(Effect::Outbox(Intent::Restore(entry.id)));
                    }
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(entry.text.clone());
                    }
                });
            });
    });
}

/// Where the records of the messages in storage are kept, for Dismiss and Restore to composer to
/// drop (the sending gate of the connection, in a page).
pub trait Records {
    fn forget(&self, request: &RequestId);
    /// The record of the message of this submission: the bubble of one that is still sending, or
    /// was refused the moment it was sent, knows no request.
    fn forget_submission(&self, submission: &str);
}

thread_local! {
    static RECORDS: std::cell::RefCell<Option<std::rc::Rc<dyn Records>>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes `records` where the records of the messages are dropped from.
pub fn install_records(records: std::rc::Rc<dyn Records>) {
    RECORDS.with(|slot| *slot.borrow_mut() = Some(records));
}

pub fn uninstall_records() {
    RECORDS.with(|slot| *slot.borrow_mut() = None);
}

/// Drops the record of the message of `entry`, in this tab and in storage.
pub fn forget(entry: &Entry) {
    let Some(records) = RECORDS.with(|slot| slot.borrow().clone()) else {
        return;
    };
    match (&entry.request, &entry.submission) {
        (Some(request), _) => records.forget(request),
        (None, Some(submission)) => records.forget_submission(submission),
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread() -> ThreadId {
        ThreadId::new("t").unwrap()
    }

    fn request(id: &str) -> RequestId {
        RequestId::new(id).unwrap()
    }

    fn desktop() -> Outbox {
        let mut outbox = Outbox::default();
        outbox.set_desktop(true);
        for submission in ["one", "two"] {
            outbox.begin_desktop(
                thread(),
                "same words".into(),
                submission.into(),
                Reattach::default(),
            );
        }
        outbox
    }

    fn states(outbox: &Outbox) -> Vec<(&str, &State)> {
        outbox
            .entries()
            .iter()
            .map(|entry| (entry.submission.as_deref().unwrap(), &entry.state))
            .collect()
    }

    // Given: two waiting messages with the same words in one thread
    // When: the second is unconfirmed, then accepted, and the Web's by-thread methods run
    // Then: only the entry of the submission changes
    #[test]
    fn desktop_methods_act_by_submission_only() {
        let mut outbox = desktop();
        outbox.refused("t", "no");
        assert_eq!(outbox.unsent("t", "no", true), None);
        outbox.unconfirmed("t", &request("r0"));
        assert_eq!(
            states(&outbox),
            [("one", &State::Sending), ("two", &State::Sending)]
        );
        outbox.desktop_unconfirmed("two", &request("r2"));
        assert_eq!(
            states(&outbox),
            [("one", &State::Sending), ("two", &State::Unconfirmed)]
        );
        outbox.accepted("two", web_time::Instant::now());
        assert_eq!(
            states(&outbox),
            [("one", &State::Sending), ("two", &State::Accepted)]
        );
    }

    #[test]
    fn desktop_mode_is_off_while_the_web_outbox_is_active() {
        let mut outbox = desktop();
        outbox.activate();
        assert!(!outbox.desktop() && !outbox.has_desktop("one"));
        outbox.desktop_unconfirmed("one", &request("r1"));
        outbox.desktop_refused("one", "no");
        assert_eq!(
            states(&outbox),
            [("one", &State::Sending), ("two", &State::Sending)]
        );
    }

    #[test]
    fn a_refusal_only_moves_sending_or_unconfirmed_to_not_sent() {
        let mut outbox = desktop();
        outbox.desktop_unconfirmed("two", &request("r2"));
        outbox.desktop_refused("one", "first");
        outbox.desktop_refused("two", "second");
        outbox.desktop_refused("one", "later");
        assert_eq!(
            states(&outbox),
            [
                ("one", &State::NotSent("first".into())),
                ("two", &State::NotSent("second".into()))
            ]
        );
        // Nor does a late lost reply make a refused message unconfirmed.
        outbox.desktop_unconfirmed("one", &request("r1"));
        assert_eq!(states(&outbox)[0].1, &State::NotSent("first".into()));
    }

    fn accepted_at(outbox: &Outbox) -> Vec<Option<web_time::Instant>> {
        outbox.entries().iter().map(|e| e.accepted_at).collect()
    }

    // Given: a sending and an unconfirmed message
    // When: the core is known to have taken them in, and this is heard again later
    // Then: both wait for their rows since the first time, and no late failure moves them
    #[test]
    fn an_accepted_message_keeps_the_moment_of_its_first_accept() {
        let mut outbox = desktop();
        outbox.desktop_unconfirmed("two", &request("r2"));
        let first = web_time::Instant::now();
        let later = first + ACCEPTED_BUBBLE_BOUND;
        outbox.accepted("one", first);
        outbox.accepted_request(&request("r2"), first);
        outbox.accepted("one", later);
        outbox.accepted("two", later);
        outbox.desktop_unconfirmed("one", &request("r1"));
        outbox.desktop_refused("one", "late");
        assert_eq!(
            states(&outbox),
            [("one", &State::Accepted), ("two", &State::Accepted)]
        );
        assert_eq!(accepted_at(&outbox), [Some(first), Some(first)]);
    }

    // Given: a refused message, one of another version and a record recovered from storage
    // When: the core is found to have taken each in
    // Then: each bubble ends, as no row can replace it
    #[test]
    fn an_accept_ends_a_bubble_that_waits_for_no_row() {
        let mut outbox = desktop();
        outbox.desktop_refused("one", "no");
        let now = web_time::Instant::now();
        outbox.accepted("one", now);
        assert_eq!(states(&outbox), [("two", &State::Sending)]);

        let mut outbox = Outbox::default();
        outbox.activate();
        outbox.recovered(thread(), "old".into(), request("r1"), State::Unconfirmed);
        outbox.recovered(thread(), "older".into(), request("r2"), State::Foreign);
        outbox.accepted_request(&request("r1"), now);
        outbox.accepted_request(&request("r2"), now);
        assert!(outbox.entries().is_empty());
    }

    // Given: a message of the page being sent again after a lost answer, and a newer one
    // When: the core takes the first one in
    // Then: that one alone is accepted, no longer busy, and the newer one can still come back
    #[test]
    fn a_web_accept_acts_on_its_own_message_and_ends_the_resend() {
        let mut outbox = Outbox::default();
        outbox.activate();
        outbox.begin(thread(), "A".into(), Some("a".into()));
        outbox.unconfirmed("t", &request("ra"));
        outbox.resending(&request("ra"), true, Some("asked".into()));
        outbox.begin(thread(), "B".into(), Some("b".into()));
        outbox.accepted_request(&request("ra"), web_time::Instant::now());
        assert_eq!(
            states(&outbox),
            [("a", &State::Accepted), ("b", &State::Sending)]
        );
        let first = &outbox.entries()[0];
        assert!(!first.busy && first.note.is_none());
        assert_eq!(outbox.take_waiting("t", None).as_deref(), Some("B"));
        assert_eq!(outbox.take_waiting("t", Some("a")), None);
    }

    // Given: an accepted message of the desktop and of the page, in a wide and a phone-wide column
    // Then: it is drawn as a row of the person's words, with no status and no button
    #[test]
    fn an_accepted_message_is_drawn_as_a_row_with_no_status_or_button() {
        use egui_kittest::kittest::Queryable;
        for width in [1440.0, 360.0] {
            for web in [false, true] {
                let mut outbox = Outbox::default();
                if web {
                    outbox.activate();
                    outbox.begin(thread(), "words".into(), Some("one".into()));
                } else {
                    outbox.set_desktop(true);
                    outbox.begin_desktop(
                        thread(),
                        "words".into(),
                        "one".into(),
                        Reattach::default(),
                    );
                }
                outbox.accepted("one", web_time::Instant::now());
                let mut harness = egui_kittest::Harness::builder()
                    .with_size(egui::vec2(width, 400.0))
                    .build_ui(move |ui| {
                        let mut effects = Vec::new();
                        let thread = thread();
                        if web {
                            show(ui, &outbox, &thread, &[], false, &mut effects);
                        } else {
                            show_desktop(ui, &outbox, &thread, &[], false, &mut effects);
                        }
                    });
                harness.run_steps(2);
                harness
                    .get_by_label(PENDING_MESSAGE)
                    .get_by_label("You: words");
                for label in ["Copy", "Dismiss", "Restore to composer", "Sending…"] {
                    assert!(
                        harness.query_by_label(label).is_none(),
                        "{label}, web {web}, {width}"
                    );
                }
            }
        }
    }

    // Given: an accepted message a second before its deadline
    // Then: the frame that reaches the deadline is asked for, or nothing would draw it
    #[test]
    fn the_frame_of_the_deadline_is_asked_for() {
        let mut outbox = desktop();
        let accepted = web_time::Instant::now();
        outbox.accepted("one", accepted);
        let ctx = egui::Context::default();
        let second = std::time::Duration::from_secs(1);
        let frame = |draw: &dyn Fn(&egui::Ui)| {
            let mut output = ctx.run_ui(Default::default(), |ui| draw(ui));
            // Nothing paints it.
            output.textures_delta.clear();
            output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
        };
        // A new context asks for frames of its own at first.
        for _ in 0..3 {
            frame(&|_| ());
        }
        let settled = frame(&|_| ());
        assert!(settled > ACCEPTED_BUBBLE_BOUND, "{settled:?}");
        let delay = frame(&|ui| {
            assert!(!overdue(
                ui,
                &outbox.entries()[0],
                accepted + ACCEPTED_BUBBLE_BOUND - second
            ));
        });
        assert!(delay > second / 2 && delay <= second, "{delay:?}");
    }

    // Given: a message on its way and an accepted one
    // When: the view finds the row of the accepted one drawn, or its withdrawal
    // Then: the one on its way is drawn nowhere and stays; the accepted one leaves, and only the
    //       row's removal depends on the pass being shown
    #[test]
    fn only_a_drawn_row_waits_for_a_shown_pass() {
        use crate::core_client::shell::Effect;
        use crate::core_client::waits_for_shown_pass;
        let mut outbox = desktop();
        outbox.accepted("two", web_time::Instant::now());
        let [waiting, accepted] = outbox.entries() else {
            panic!("two entries");
        };
        for (place, shown) in [(Place::Row, true), (Place::Gone, false)] {
            let mut effects = Vec::new();
            let places = [(accepted.id, place)];
            assert!(!in_bubble(waiting, &places, &mut effects));
            assert!(effects.is_empty());
            assert!(!in_bubble(accepted, &places, &mut effects));
            let [effect] = effects.as_slice() else {
                panic!("one effect for {place:?}");
            };
            match effect {
                Effect::Outbox(Intent::Shown(id)) if shown => assert_eq!(*id, accepted.id),
                Effect::Outbox(Intent::Dismiss(id)) if !shown => assert_eq!(*id, accepted.id),
                _ => panic!("wrong effect for {place:?}"),
            }
            assert_eq!(waits_for_shown_pass(effect), shown);
        }
        for intent in [Intent::Dismiss(1), Intent::Restore(1), Intent::Resend(1)] {
            assert!(!waits_for_shown_pass(&Effect::Outbox(intent)), "{intent:?}");
        }
    }
}
