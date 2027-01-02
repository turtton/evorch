//! The sandbox review of one conversation: the shield in the composer's row, the dialog it
//! opens, and what the first message of a new
//! conversation asks the core for.
//!
//! The global setting is edited in Features. Here a thread is given its own setting or
//! released from it. A conversation the core does not have yet keeps the person's choice as a
//! draft of its own screen; nothing reaches the core before the first message, so looking at
//! the dialog never creates a thread.
use egui::Ui;
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::settings::{SandboxEscalationFeature, SandboxEscalationMode};
use workbench_protocol::namespaces::workspace::{
    NewThreadReview, ThreadReviewOrigin, ThreadSandboxReview,
};

use super::{ConversationIo, ConversationPane};
use crate::core_client::features::settings::{review_choices, review_mode_name};
use crate::core_client::shell::Effect;
use crate::theme::icons;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::*;

/// What the screen knows of the selected conversation's setting; set every frame.
#[derive(Default)]
pub(in crate::core_client) struct ReviewView {
    /// The conversation the core has: its own setting, once its detail was read (the outer
    /// `None` is "not read yet", which is not "follows the global setting").
    pub thread: Option<Option<ThreadSandboxReview>>,
    /// A choice of this thread waits for the core.
    pub pending: bool,
    /// A new conversation: what the project's next thread starts with, once the core said.
    pub default: Option<Option<SandboxEscalationFeature>>,
}

/// The choice made on a new conversation's screen, kept until its first message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::core_client) enum DraftReview {
    Set(SandboxEscalationFeature),
    Reset,
}

/// Where the setting in force comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// The thread has none of its own.
    Global,
    /// A person chose it for this thread.
    Own,
    /// It was copied when the thread was created.
    Carried,
}

#[derive(Clone, Copy, Debug)]
struct Standing {
    value: SandboxEscalationFeature,
    source: Source,
}

/// The setting in force for the selected conversation, or `None` while it is not known.
fn standing(
    pane: &ConversationPane,
    io: &ConversationIo<'_>,
    thread: &ThreadId,
    exists: bool,
) -> Option<Standing> {
    let global = io.escalation.running;
    let following = |source| global.map(|value| Standing { value, source });
    let held = |review: ThreadSandboxReview| match review.origin {
        ThreadReviewOrigin::Explicit => Standing {
            value: review.value,
            source: Source::Own,
        },
        ThreadReviewOrigin::Inherited => Standing {
            value: review.value,
            source: Source::Carried,
        },
    };
    if exists {
        return match pane.review.thread? {
            Some(review) => Some(held(review)),
            None => following(Source::Global),
        };
    }
    match pane.draft_reviews.get(thread.as_str()) {
        Some(DraftReview::Set(value)) => Some(Standing {
            value: *value,
            source: Source::Own,
        }),
        Some(DraftReview::Reset) => following(Source::Global),
        None => match pane.review.default? {
            Some(value) => Some(Standing {
                value,
                source: Source::Carried,
            }),
            None => following(Source::Global),
        },
    }
}

/// What the first message of a new conversation tells the core about its setting: the
/// person's choice, or the default the screen showed (a precondition, not a value). `None`
/// while that default is not known: the message waits for it.
pub(super) fn creation(pane: &ConversationPane, thread: &ThreadId) -> Option<NewThreadReview> {
    Some(match pane.draft_reviews.get(thread.as_str()) {
        Some(DraftReview::Set(value)) => NewThreadReview::Set { value: *value },
        Some(DraftReview::Reset) => NewThreadReview::Reset,
        None => NewThreadReview::Inherit {
            expected_default: pane.review.default?,
        },
    })
}

pub(super) const WAITING_FOR_DEFAULT: &str =
    "Reading the project's sandbox review default. The message is sent as soon as it is known.";
pub(super) const DRAFT_CHANGED_WHILE_WAITING: &str = "The message changed while the project's sandbox review default was read, so it was not sent. Send it again.";
pub(super) const YOLO_DEFAULT_APPEARED: &str =
    "The project's default is Yolo, so this starts in Yolo. Send it again to start it.";

/// A message sent before the project's default was known, as it was when it was sent: the
/// draft's revision, its files and its role. It is released only while all three are
/// unchanged.
pub(in crate::core_client) struct WaitingSend {
    pub thread: ThreadId,
    pub revision: u64,
    pub attachments: Vec<workbench_protocol::ids::AttachmentId>,
    pub role: workbench_protocol::commands::ComposerRole,
    /// A `/run`: the new thread takes the project's default whatever this screen chose.
    pub inherits: bool,
}

/// The first message of `thread` waits for the project's default. While the cut on screen is
/// being replaced (`syncing`) nothing is registered: the message is not sent, the person is
/// told so, and the draft and files stay for a new send after the replacement.
pub(super) fn wait_for_default(
    pane: &mut ConversationPane,
    syncing: bool,
    thread: &ThreadId,
    revision: u64,
    attachments: Vec<workbench_protocol::ids::AttachmentId>,
    role: workbench_protocol::commands::ComposerRole,
    inherits: bool,
) {
    if syncing {
        pane.notice(thread, crate::core_client::NOT_SENT_SYNCING.into());
        return;
    }
    pane.notice(thread, WAITING_FOR_DEFAULT.into());
    pane.review_send_waiting = Some(WaitingSend {
        thread: thread.clone(),
        revision,
        attachments,
        role,
        inherits,
    });
}

/// What a `/run` creates its thread against: the project's default as this screen shows it.
pub(super) fn inherited(pane: &ConversationPane) -> Option<NewThreadReview> {
    Some(NewThreadReview::Inherit {
        expected_default: pane.review.default?,
    })
}

/// The default needed for the message is known.
pub(super) fn default_known(pane: &ConversationPane, thread: &ThreadId, inherits: bool) -> bool {
    if inherits {
        inherited(pane).is_some()
    } else {
        creation(pane, thread).is_some()
    }
}

fn yolo(value: Option<SandboxEscalationFeature>) -> bool {
    value.is_some_and(|value| value.mode == SandboxEscalationMode::Yolo)
}

/// The message would start in a Yolo the person has not been shown: the default only became
/// known after the message was sent.
pub(super) fn unseen_yolo(pane: &ConversationPane, thread: &ThreadId, inherits: bool) -> bool {
    (inherits || !pane.draft_reviews.contains_key(thread.as_str()))
        && pane.review.default.is_some_and(yolo)
}

fn label(value: SandboxEscalationFeature) -> String {
    let name = review_mode_name(value.mode);
    if value.mode == SandboxEscalationMode::Auto && value.escalate_to_user_on_deny {
        format!("{name}, ask me when denied")
    } else {
        name.to_owned()
    }
}

/// What the shield shows, taken before the row is laid out.
pub(super) struct ShieldView {
    current: Option<Standing>,
    connected: bool,
    status: String,
}

pub(super) fn shield_view(
    pane: &ConversationPane,
    io: &ConversationIo<'_>,
    thread: &ThreadId,
    exists: bool,
) -> ShieldView {
    ShieldView {
        current: standing(pane, io, thread, exists).filter(|_| io.connected),
        connected: io.connected,
        status: io.escalation.status.clone(),
    }
}

/// The shield: the mode in force, a dot when the thread has a setting of its own. The row
/// never says where a carried-over setting came from. True when it was pressed.
pub(super) fn shield(ui: &mut Ui, view: &ShieldView, free: bool) -> bool {
    let current = view.current;
    let (text, accessible) = match current {
        None => (
            if view.connected {
                "unavailable"
            } else {
                "disconnected"
            }
            .to_owned(),
            "Sandbox review: unavailable".to_owned(),
        ),
        Some(now) => {
            let name = review_mode_name(now.value.mode).to_owned();
            let own = match now.source {
                Source::Global => "follows the global setting",
                Source::Own | Source::Carried => "own setting for this thread",
            };
            (name, format!("Sandbox review: {}, {own}", label(now.value)))
        }
    };
    let mut caption = egui::RichText::new(icons::with_icon(icons::SHIELD, text));
    if let Some(now) = current {
        if now.value.mode == SandboxEscalationMode::Yolo {
            caption = caption.color(palette().WARNING_FG);
        } else if now.source != Source::Global {
            caption = caption.color(palette().LINK);
        }
    }
    let response = ui
        .add_enabled(free && current.is_some(), egui::Button::new(caption))
        .on_hover_text("Sandbox review of this thread")
        .on_disabled_hover_text(if view.status.is_empty() {
            "Sandbox review of this thread"
        } else {
            view.status.as_str()
        });
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, free && current.is_some(), &accessible)
    });
    if current.is_some_and(|now| now.source != Source::Global) {
        ui.label(
            egui::RichText::new("\u{25CF}")
                .size(FONT_SMALL)
                .color(palette().LINK),
        );
    }
    response.clicked()
}

/// The dialog of the selected conversation, while it is open.
pub(super) fn dialog(
    ui: &mut Ui,
    pane: &mut ConversationPane,
    io: &ConversationIo<'_>,
    project: &ProjectId,
    thread: &ThreadId,
    exists: bool,
    effects: &mut Vec<Effect>,
) {
    let _ = project;
    match &pane.review_dialog {
        None => return,
        Some(open) if open != thread => {
            pane.review_dialog = None;
            return;
        }
        Some(_) => {}
    }
    let Some(now) = standing(pane, io, thread, exists).filter(|_| io.connected) else {
        pane.review_dialog = None;
        return;
    };
    // What the person is looking at; a choice is decided on this, not on a newer value.
    let seen = if exists {
        pane.review.thread.flatten()
    } else {
        None
    };
    let editable = io.connected && !pane.review.pending;
    let mut choice: Option<Option<SandboxEscalationFeature>> = None;
    let mut close = false;
    let modal = egui::Modal::new(egui::Id::unique("sandbox-review-dialog"))
        .backdrop_color(palette().OVERLAY)
        .frame(crate::theme::widgets::surface_frame(palette().SURFACE_RAISED))
        .show(ui.ctx(), |ui| {
            ui.set_max_width(420.0);
            ui.label(h3("Sandbox review"));
            ui.add_space(SP_1);
            crate::core_client::features::settings::sandbox_level_note(
                ui,
                io.escalation.tool_sandbox,
            );
            let (state, hint) = match now.source {
                Source::Global => (
                    "This thread follows the global setting.",
                    "Choose a mode to give this thread its own.",
                ),
                Source::Own => (
                    "This thread has its own setting.",
                    "The global setting does not change it.",
                ),
                Source::Carried => (
                    "Carried over when this thread was created.",
                    "It is this thread's own copy now; the global setting does not change it.",
                ),
            };
            ui.label(state);
            ui.label(muted(hint));
            ui.label(muted(format!(
                "Global setting: {}",
                io.escalation
                    .running
                    .map_or_else(|| "unavailable".to_owned(), label)
            )));
            ui.separator();
            ui.add_enabled_ui(editable, |ui| {
                let mut edited = now.value;
                if review_choices(ui, &mut edited) {
                    choice = Some(Some(edited));
                }
            });
            ui.label(muted(
                "Your choice is also used for the next new thread in this project.",
            ));
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                let reset = ui
                    .add_enabled(
                        editable && now.source != Source::Global,
                        egui::Button::new(icons::with_icon(
                            icons::ARROW_COUNTER_CLOCKWISE,
                            "Follow the global setting",
                        )),
                    )
                    .on_hover_text("Also clears what the next new thread in this project starts with")
                    .on_disabled_hover_text("This thread already follows the global setting");
                reset.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Button,
                        editable && now.source != Source::Global,
                        "Follow the global setting and clear the next thread's default",
                    )
                });
                if reset.clicked() {
                    choice = Some(None);
                }
                if ui.button("Close").clicked() {
                    close = true;
                }
            });
            ui.label(muted(
                "Follow the global setting also clears what the next new thread in this project starts with.",
            ));
        });
    if modal.should_close() {
        close = true;
    }
    if let Some(value) = choice {
        if exists {
            // Choosing what the thread already holds is still said: it also becomes the project's
            // next default, and the core settles that a no-op changes nothing.
            effects.push(Effect::SandboxReview {
                thread: thread.clone(),
                value,
                seen,
            });
        } else {
            pane.draft_reviews.insert(
                thread.to_string(),
                match value {
                    Some(value) => DraftReview::Set(value),
                    None => DraftReview::Reset,
                },
            );
        }
    }
    if close {
        pane.review_dialog = None;
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;
    use crate::theme::style::{
        ThemePreset, install_preset,
        tests::{drawn_contrast, grounds},
    };

    // Given: a thread with a setting of its own, chosen or carried over, on every ground, in every
    //        preset
    // When: the shield is at rest, hovered and focused, framed or as a ghost button
    // Then: its text reads at 4.5:1 on what is painted under it
    #[test]
    fn the_shield_of_a_thread_with_its_own_setting_is_readable_in_every_preset() {
        for preset in ThemePreset::ALL {
            for (ground, fill) in grounds(&preset.palette()) {
                for (source, ghost) in [(Source::Own, false), (Source::Carried, true)] {
                    let mut harness =
                        Harness::builder()
                            .allow_missing_glyphs()
                            .build_ui(move |ui| {
                                install_preset(ui.ctx(), preset);
                                if ghost {
                                    crate::theme::widgets::ghost_hover(ui);
                                }
                                let value = SandboxEscalationFeature {
                                    mode: SandboxEscalationMode::Auto,
                                    escalate_to_user_on_deny: false,
                                };
                                let view = ShieldView {
                                    current: Some(Standing { value, source }),
                                    connected: true,
                                    status: String::new(),
                                };
                                shield(ui, &view, true);
                            });
                    for state in ["at rest", "hovered", "focused"] {
                        let button = harness.get_by_label_contains("Sandbox review: Auto");
                        match state {
                            "hovered" => button.hover(),
                            "focused" => button.focus(),
                            _ => {}
                        }
                        harness.run_steps(3);
                        let ratio = drawn_contrast(&harness, "Auto", fill);
                        assert!(
                            ratio >= 4.5,
                            "{preset:?} {source:?} {state} on {ground}: {ratio}"
                        );
                    }
                }
            }
        }
    }
}
