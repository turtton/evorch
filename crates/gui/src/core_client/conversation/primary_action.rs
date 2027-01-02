//! The one round button at the right end of the composer.
//!
//! It is Stop, Continue, Stop agents, Queue or Send, whichever the thread and the draft call for:
//!
//! | | the draft is empty | the draft has words or files |
//! |---|---|---|
//! | the run works | Stop | Queue |
//! | it failed after an automatic restart | Stop (so it is not restarted again) | Send |
//! | it stopped, with or without subagents still working | Continue | Send |
//! | no run to continue | Send (off) | Send |
//!
//! Stopping only subagents is in the More menu (and, on the desktop, Escape).
//!
//! The accessible name is the same word the buttons had before (Stop, Stop agents, Queue, Send);
//! the picture only replaces the text.
use egui::{Align2, Color32, FontId, Sense, Ui, Vec2};
use workbench_protocol::commands::{ObservedStop, StopChat};
use workbench_protocol::ids::ThreadId;

use crate::theme::icons;
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, button_spinner, button_spinner_in};

/// After a message is sent, the button stays off for this long. Queue turns into Stop as soon as
/// the draft is empty, so a second press of a double tap must not stop the run.
pub(super) const SEND_LOCK_SECONDS: f64 = 0.8;

/// The side of the button on the desktop, where the pointer is a mouse. The Web draws it
/// [`WEB_CONTROL`] wide wherever it is drawn, and takes presses as far out as a finger needs
/// ([`TOUCH_TARGET`]).
const DESKTOP_SIDE: f32 = 28.0;

/// The size of the stop-agents count on the desktop's button, its radius and where its centre is
/// from the button's top right corner.
const BADGE_FONT: f32 = 10.0;
const BADGE_RADIUS: f32 = 7.0;
const BADGE_OFFSET: egui::Vec2 = egui::vec2(-4.0, 4.0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Primary {
    Stop,
    /// Stops a root that an automatic wake restarted and that failed again, so that nothing
    /// restarts it once more. Drawn and named as Stop; Escape does not press it.
    StopAutoRestart,
    StopAgents(usize),
    /// Resumes the conversation without a new message (what the header's Continue did).
    Continue,
    Queue,
    Send,
}

impl Primary {
    /// What the button stops or sends for this state of the thread and the draft.
    pub(super) fn choose(
        stop: Option<&StopChat>,
        has_content: bool,
        queues: bool,
        continuable: bool,
    ) -> Self {
        if !has_content {
            match stop.map(|stop| &stop.expected) {
                Some(ObservedStop::RootOnly) => return Self::Stop,
                Some(ObservedStop::AutomaticWakeFailure { .. }) => return Self::StopAutoRestart,
                _ if continuable => return Self::Continue,
                Some(ObservedStop::Subagents { live_descendants }) => {
                    return Self::StopAgents(live_descendants.len());
                }
                None => {}
            }
        }
        if queues { Self::Queue } else { Self::Send }
    }

    /// The accessible name and, on the Web, the whole of the page button's text.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Stop | Self::StopAutoRestart => "Stop",
            Self::Continue => "Continue",
            Self::StopAgents(_) => "Stop agents",
            Self::Queue => "Queue",
            Self::Send => "Send",
        }
    }

    pub(super) fn stops(self) -> bool {
        matches!(
            self,
            Self::Stop | Self::StopAutoRestart | Self::StopAgents(_)
        )
    }

    pub(super) fn badge(self) -> Option<usize> {
        match self {
            Self::StopAgents(count) => Some(count),
            _ => None,
        }
    }

    fn tooltip(self) -> String {
        match self {
            Self::Stop => {
                "Stop the run (Esc). Its subagents keep running until stopped separately."
                    .to_owned()
            }
            Self::StopAutoRestart => {
                "Stop the run so it is not restarted automatically. Its subagents keep running until stopped separately."
                    .to_owned()
            }
            Self::Continue => "Resume the conversation without a new message".to_owned(),
            Self::StopAgents(1) => "Stop the running subagent (Esc)".to_owned(),
            Self::StopAgents(count) => format!("Stop all {count} running subagents (Esc)"),
            Self::Queue => "Queue as a follow-up (Enter)".to_owned(),
            Self::Send => "Send".to_owned(),
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Self::Stop | Self::StopAutoRestart | Self::StopAgents(_) => icons::STOP,
            Self::Continue => icons::PLAY,
            Self::Queue => icons::QUEUE,
            Self::Send => icons::PAPER_PLANE_RIGHT,
        }
    }

    pub(super) fn web_icon(self) -> crate::core_client::web_shell::dom::Icon {
        use crate::core_client::web_shell::dom::Icon;
        match self {
            Self::Stop | Self::StopAutoRestart | Self::StopAgents(_) => Icon::Stop,
            Self::Continue => Icon::Play,
            Self::Queue => Icon::Queue,
            Self::Send => Icon::Send,
        }
    }
}

/// The side of the round buttons of the composer.
pub(super) fn side(ui: &Ui) -> f32 {
    if crate::core_client::web_shell::is_web(ui.ctx()) {
        WEB_CONTROL
    } else {
        DESKTOP_SIDE
    }
}

fn lock_id(thread: &ThreadId) -> egui::Id {
    egui::Id::unique(("composer-primary-lock", thread.as_str()))
}

/// A message of `thread` was just sent: the button is off from now.
pub(super) fn lock(ui: &Ui, thread: &ThreadId) {
    let until = ui.input(|input| input.time) + SEND_LOCK_SECONDS;
    ui.data_mut(|data| data.insert_temp(lock_id(thread), until));
}

/// Whether the button is still off after a send. The frame it comes back in is asked for.
pub(super) fn locked(ui: &Ui, thread: &ThreadId) -> bool {
    let now = ui.input(|input| input.time);
    let Some(until) = ui.data(|data| data.get_temp::<f64>(lock_id(thread))) else {
        return false;
    };
    if now >= until {
        ui.data_mut(|data| data.remove::<f64>(lock_id(thread)));
        return false;
    }
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs_f64(until - now));
    true
}

/// The button's role changed while the draft stayed as it was, between the roles that act on the
/// run (Stop became Continue, or the other way round), or the composer's send just ended: it is
/// off for a moment, so that a second press of a double tap, or a click aimed at what was there a
/// moment ago, lands on nothing.
pub(super) fn lock_on_change(
    ui: &Ui,
    thread: &ThreadId,
    has_content: bool,
    primary: Primary,
    sending: bool,
) {
    let id = egui::Id::unique(("composer-primary-role", thread.as_str()));
    let before = ui.data_mut(|data| {
        let before = data.get_temp::<(bool, Primary, bool)>(id);
        data.insert_temp(id, (has_content, primary, sending));
        before
    });
    let acts_on_the_run = |primary: Primary| primary.stops() || primary == Primary::Continue;
    if before.is_some_and(|(was_content, was, was_sending)| {
        (was_sending && !sending)
            || (was_content == has_content
                && was != primary
                && acts_on_the_run(was)
                && acts_on_the_run(primary))
    }) {
        lock(ui, thread);
    }
}

/// A round button of the composer: `glyph` in a circle of `side`, named `label` for assistive
/// technology and `tooltip` for the pointer. Stops are drawn in the colours of an error, the
/// button that sends in the accent, and one that is off in muted colours.
pub(super) fn round_button(
    ui: &mut Ui,
    side: f32,
    (glyph, label, tooltip): (&str, &str, &str),
    (enabled, stops, accent): (bool, bool, bool),
    badge: Option<usize>,
    target: &str,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    // A press has to find the same widget on the frame it is released: the id does not depend on
    // how many widgets the row drew before this one, and it names what the button acts on, so a
    // press that began on the button of one run or thread is not a click of another's.
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    // A finger takes presses past the circle; two neighbours share the gap between them.
    let web = crate::core_client::web_shell::is_web(ui.ctx());
    let response = ui.interact(
        if web { rect.expand(WEB_HIT_SLOP) } else { rect },
        egui::Id::unique(("core-client-composer-primary", target)),
        sense,
    );
    let p = palette();
    let (fill, ink, stroke) = if !enabled {
        (p.INPUT, ui.visuals().weak_text_color(), p.BORDER)
    } else if stops {
        (p.ERROR_SURFACE, p.ERROR_FG, p.ERROR_FG)
    } else if accent {
        (p.ACCENT, p.ACCENT_FG, p.ACCENT)
    } else {
        (p.INPUT, p.TEXT, p.BORDER)
    };
    let fill = if enabled && response.hovered() {
        fill.lerp_to_gamma(Color32::WHITE, 0.12)
    } else {
        fill
    };
    let painter = ui.painter_at(rect.expand(2.0));
    painter.circle(
        rect.center(),
        side / 2.0,
        fill,
        egui::Stroke::new(STATUS_STROKE, stroke),
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(if web { FONT_ICON + 2.0 } else { FONT_ICON }),
        ink,
    );
    if let Some(count) = badge {
        let at = rect.right_top() + BADGE_OFFSET;
        painter.circle_filled(at, BADGE_RADIUS, ink);
        painter.text(
            at,
            Align2::CENTER_CENTER,
            if count > 9 {
                "9+".to_owned()
            } else {
                count.to_string()
            },
            FontId::proportional(BADGE_FONT),
            fill,
        );
    }
    accessible(&response, label);
    response
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
}

/// What the button of a composer whose message is on its way says it waits for.
const SENDING: &str = "Sending the message";

/// The button of the composer for `primary`, as the desktop and the Web's canvas draw it. While
/// `waiting` names what it waits for, it is off and shows a spinner instead of its picture. While
/// `sending` the composer's message, it is off and spins in the colours it was pressed in.
pub(super) fn show(
    ui: &mut Ui,
    primary: Primary,
    (enabled, waiting): (bool, Option<&str>),
    sending: bool,
    side: f32,
    target: &str,
) -> egui::Response {
    let enabled = enabled && !sending;
    let waiting = waiting.or(sending.then_some(SENDING));
    let tooltip = waiting.map_or_else(|| primary.tooltip(), str::to_owned);
    let glyph = if waiting.is_some() {
        ""
    } else {
        primary.glyph()
    };
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            round_button(
                ui,
                side,
                (glyph, primary.label(), &tooltip),
                (enabled || sending, primary.stops(), true),
                primary.badge().filter(|_| waiting.is_none()),
                target,
            )
        })
        .inner;
    if let Some(progress) = waiting {
        if sending {
            button_spinner_in(ui, &response, progress, palette().ACCENT_FG);
        } else {
            button_spinner(ui, &response, progress);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::ids::RunId;

    fn stop(expected: ObservedStop) -> StopChat {
        StopChat {
            thread: ThreadId::new("thread-a").unwrap(),
            expected_root: RunId::new("run-a").unwrap(),
            expected,
        }
    }

    // Given: a run that works, one with only subagents left, and one with nothing running
    // When: the draft is empty and when it has words
    // Then: the button is the one the table of the module gives
    #[test]
    fn the_button_follows_the_thread_and_the_draft() {
        let root = stop(ObservedStop::RootOnly);
        let agents = stop(ObservedStop::Subagents {
            live_descendants: vec![RunId::new("run-b").unwrap(), RunId::new("run-c").unwrap()],
        });
        let auto = stop(ObservedStop::AutomaticWakeFailure {
            execution: RunId::new("run-e").unwrap(),
        });
        for (stop, has_content, queues, continuable, expected) in [
            (Some(&root), false, true, false, Primary::Stop),
            (Some(&root), true, true, false, Primary::Queue),
            (Some(&auto), false, false, false, Primary::StopAutoRestart),
            (Some(&auto), true, false, false, Primary::Send),
            // A stopped root with subagents left continues; stopping them is in the More menu.
            (Some(&agents), false, false, true, Primary::Continue),
            (Some(&agents), false, false, false, Primary::StopAgents(2)),
            (Some(&agents), true, false, true, Primary::Send),
            (None, false, false, true, Primary::Continue),
            (None, true, false, true, Primary::Send),
            (None, false, false, false, Primary::Send),
            (None, true, false, false, Primary::Send),
        ] {
            assert_eq!(
                Primary::choose(stop, has_content, queues, continuable),
                expected
            );
        }
    }

    // Given: the names the buttons had before the picture replaced their text
    // Then: they are kept, which is what a person with a screen reader and a test look for
    #[test]
    fn the_accessible_names_are_the_old_words() {
        let names = [
            Primary::Stop,
            Primary::StopAutoRestart,
            Primary::StopAgents(3),
            Primary::Continue,
            Primary::Queue,
            Primary::Send,
        ]
        .map(Primary::label);
        assert_eq!(
            names,
            ["Stop", "Stop", "Stop agents", "Continue", "Queue", "Send"]
        );
        // Escape is not how this Stop is pressed, so its tooltip does not offer it.
        assert!(!Primary::StopAutoRestart.tooltip().contains("Esc"));
        assert!(Primary::Stop.tooltip().contains("Esc"));
    }
}
