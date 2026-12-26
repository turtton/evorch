//! What the tab shows of the messages it sent from the composer, until the core has them (plan v3
//! §2.3), as the page at `/` does: the composer is emptied when a message goes out and its words
//! wait under the conversation in a bubble that says where it is.
//!
//! - **Sending**: the request is under way.
//! - **Unconfirmed**: no answer came, so whether the core took the message is not known. It is
//!   never sent again by itself; **Resend** posts the very request that was sent, and only when the
//!   core that took it answers and has no record of it (see `connection::web::link`).
//! - **Not sent**: the core refused it, for good (a request it never saw, such as a body over its
//!   limit, counts too). **Restore to composer** adds the words to what the composer holds.
//! - **From another version**: a record this page cannot send again (it was made by a page that
//!   spoke another protocol). Its words are shown, to copy; only **Dismiss** is left.
//!
//! The bubble of a message the core took in goes away; Dismiss and Restore to composer remove it
//! too, and the record of it in storage.
//!
//! The desktop keeps bubbles too, in its own mode (see [`Outbox::desktop`]): they are found by
//! the submission of the message only, are drawn by [`show_desktop`], and are never saved.
use workbench_protocol::ids::{RequestId, ThreadId};

use crate::core_client::conversation::Reattach;

/// Where a message is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Sending,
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
}

/// What the person pressed on a bubble.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Resend(u64),
    Restore(u64),
    Dismiss(u64),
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

    /// The core accepted the message of `submission`: its bubble ends.
    pub fn desktop_settled(&mut self, submission: &str) {
        if self.desktop() {
            self.entries
                .retain(|entry| entry.submission.as_deref() != Some(submission));
        }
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

    /// The core took the message of `thread` that was being put to it in.
    pub fn settled(&mut self, thread: &str) {
        self.entries.retain(|entry| {
            !(entry.live && entry.thread.as_str() == thread && entry.state == State::Sending)
        });
    }

    /// The core took the request in.
    pub fn settled_request(&mut self, request: &RequestId) {
        self.entries
            .retain(|entry| entry.request.as_ref() != Some(request));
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
                && entry.state != State::Foreign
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

/// What a bubble says of where its message is.
fn status(state: &State) -> (String, egui::Color32) {
    let palette = crate::theme::tokens::palette();
    match state {
        State::Sending => ("Sending…".to_owned(), palette.TEXT_MUTED),
        State::Unconfirmed => (
            "Unconfirmed: no answer came, so it is not known whether the core has this message. \
             It is not sent again by itself."
                .to_owned(),
            palette.WARNING_FG,
        ),
        State::NotSent(reason) => (format!("Not sent: {reason}"), palette.ERROR_FG),
        State::Foreign => (
            "Not sent: this message was made by a page of another version and cannot be sent \
             again from this one."
                .to_owned(),
            palette.ERROR_FG,
        ),
    }
}

/// Draws the bubbles of the messages in `entries`, under the conversation: the words, where the
/// message is, and what can be done about it. What is pressed goes to `effects`.
pub(in crate::core_client) fn show(
    ui: &mut egui::Ui,
    outbox: &Outbox,
    thread: &ThreadId,
    effects: &mut Vec<crate::core_client::shell::Effect>,
) {
    use crate::core_client::shell::Effect;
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
    for entry in outbox.of_thread(thread) {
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
                    let (line, colour) = status(&entry.state);
                    ui.add(
                        egui::Label::new(egui::RichText::new(line).size(FONT_SMALL).color(colour))
                            .wrap(),
                    );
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
                            State::Sending => {}
                            State::Unconfirmed => {
                                if button(ui, "Resend", !entry.busy) {
                                    effects.push(Effect::Outbox(Intent::Resend(entry.id)));
                                }
                            }
                            State::NotSent(_) => {
                                if button(ui, "Restore to composer", true) {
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
}

/// The accessible name of a desktop bubble.
const DESKTOP_BUBBLE: &str = "Message not yet in the conversation";

/// What a desktop bubble shows of one message: the one held until the next pass, or an entry.
struct DesktopBubble<'a> {
    /// `None` for the held message, which is not an entry yet.
    id: Option<u64>,
    text: &'a str,
    state: &'a State,
}

/// Draws the desktop's bubbles of `thread`, and the message `held` for it until the next pass.
///
/// The pane around them is disabled while the window is not connected, and egui cannot enable a
/// child of a disabled `Ui`: they are drawn into a root `Ui` of their own, on the same layer and
/// clip, so that Restore to composer and Copy (which send nothing) keep working.
pub(in crate::core_client) fn show_desktop(
    ui: &mut egui::Ui,
    outbox: &Outbox,
    thread: &ThreadId,
    held: Option<&str>,
    effects: &mut Vec<crate::core_client::shell::Effect>,
) {
    let mut bubbles = outbox
        .of_thread(thread)
        .map(|entry| DesktopBubble {
            id: Some(entry.id),
            text: &entry.text,
            state: &entry.state,
        })
        .chain(held.map(|text| DesktopBubble {
            id: None,
            text,
            state: &State::Sending,
        }))
        .peekable();
    if bubbles.peek().is_none() {
        return;
    }
    let area = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), f32::INFINITY),
    );
    let mut island = egui::Ui::new(
        ui.ctx().clone(),
        ui.unique_id().with("desktop-outbox"),
        egui::UiBuilder::new()
            .layer_id(ui.layer_id())
            .style(ui.style().clone())
            .max_rect(area)
            .accessibility_parent(ui.unique_id()),
    );
    island.set_clip_rect(ui.clip_rect());
    for bubble in bubbles {
        desktop_bubble(&mut island, &bubble, effects);
    }
    ui.allocate_rect(island.min_rect(), egui::Sense::hover());
}

fn desktop_bubble(
    ui: &mut egui::Ui,
    bubble: &DesktopBubble<'_>,
    effects: &mut Vec<crate::core_client::shell::Effect>,
) {
    use crate::core_client::shell::Effect;
    use crate::theme::tokens::*;
    let palette = palette();
    let group = egui::UiBuilder::new()
        .id_salt(("desktop-bubble", bubble.id))
        .accessibility_label(DESKTOP_BUBBLE)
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
                if *bubble.state != State::Unconfirmed && !bubble.text.is_empty() {
                    ui.add(egui::Label::new(egui::RichText::new(bubble.text)).wrap());
                }
                let (line, colour) = status(bubble.state);
                ui.add(
                    egui::Label::new(egui::RichText::new(line).size(FONT_SMALL).color(colour))
                        .wrap(),
                );
                ui.horizontal_wrapped(|ui| {
                    if let (Some(id), State::NotSent(_)) = (bubble.id, bubble.state)
                        && ui.button("Restore to composer").clicked()
                    {
                        effects.push(Effect::Outbox(Intent::Restore(id)));
                    }
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(bubble.text.to_owned());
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
    // When: the second is unconfirmed, then settled, and the Web's by-thread methods run
    // Then: only the entry of the submission changes
    #[test]
    fn desktop_methods_act_by_submission_only() {
        let mut outbox = desktop();
        outbox.settled("t");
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
        outbox.desktop_settled("two");
        assert_eq!(states(&outbox), [("one", &State::Sending)]);
        assert!(outbox.has_desktop("one") && !outbox.has_desktop("two"));
    }

    #[test]
    fn desktop_mode_is_off_while_the_web_outbox_is_active() {
        let mut outbox = desktop();
        outbox.activate();
        assert!(!outbox.desktop() && !outbox.has_desktop("one"));
        outbox.desktop_unconfirmed("one", &request("r1"));
        outbox.desktop_refused("one", "no");
        outbox.desktop_settled("two");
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
}
