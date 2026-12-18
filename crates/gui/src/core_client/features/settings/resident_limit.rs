//! The Max resident sessions field: the limit on resident Claude Agent SDK sessions is one value
//! for the whole core, so it is shown in the form of each Claude subscription profile that runs
//! on the Agent SDK. Its own button saves the value and applies it to the running core in one
//! operation; the line under the field always says what the running core uses.
use super::*;
use crate::theme::text::{muted, section};
use crate::theme::widgets::info_mark;
use workbench_protocol::namespaces::settings::{ResidentSessionsView, SaveResidentSessionLimit};

const HELP: &str = "How many Agent SDK sessions the core keeps at once. When it is full, a new session is refused right away and can be started again once one ends; running sessions are never stopped.";

/// Always shown beside the save action: the reload also re-reads settings files whose changes
/// the screen cannot tell are waiting, so they are applied with the limit.
const RELOAD_NOTE: &str =
    "Saving reloads the settings, so any other saved changes are applied to the running core too.";

const REASON: &str = "Enter a whole number from 1 to 4294967295.";

const OTHER_CHANGES: &str = "Other saved changes are waiting for a reload. Saving this limit reloads the settings and applies them too.";

/// What is typed into the field.
pub(super) struct ResidentEdit {
    /// The revision of the settings the field was opened from; a save quotes this one, not the
    /// newest, so a change made since is refused instead of overwritten.
    based_on: SettingsRevision,
    /// The text the field opened with (what the snapshot showed): the field is edited while it
    /// differs from this.
    opened: String,
    text: String,
    error: Option<String>,
    /// The save that is running.
    pending: Option<OperationId>,
    /// The save wrote the file and waits for the snapshot that holds it.
    written: bool,
}

impl ResidentEdit {
    /// Whether something was typed and not saved.
    pub(super) fn dirty(&self) -> bool {
        if self.written {
            return false;
        }
        !same_limit(&self.text, &self.opened)
    }
}

/// Whether two texts of the field stand for the same limit: equal as numbers when both parse
/// (`04` is `4`), else equal as trimmed text.
fn same_limit(a: &str, b: &str) -> bool {
    match (parse_resident_limit(a), parse_resident_limit(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.trim() == b.trim(),
    }
}

/// The limit a text stands for: a whole number from 1 to `u32::MAX`. Anything else gets the
/// reason it is refused for.
pub(super) fn parse_resident_limit(text: &str) -> Result<u32, String> {
    let text = text.trim();
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse::<u32>().ok())
        .flatten()
        .filter(|limit| *limit > 0)
        .ok_or_else(|| REASON.to_owned())
}

/// What the user did with the field this frame.
pub(super) enum ResidentAction {
    Save,
    /// Drop what was typed and open the field again from the newest settings.
    Reopen,
}

/// Where the saved value comes from.
fn source_line(view: &ResidentSessionsView) -> String {
    match view.set_by.as_slice() {
        [] => "Default (no profile sets it).".to_owned(),
        [one] => format!("Set by providers.{one}."),
        several => format!(
            "Set by {}; saving changes each.",
            several
                .iter()
                .map(|name| format!("providers.{name}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

impl SettingsFeature {
    /// Whether the field holds text that was not saved while a profile that shows it is
    /// selected. It blocks choosing another provider and closing without a question, as an
    /// edited form does.
    pub(super) fn resident_edit_dirty(&self) -> bool {
        self.resident_edit.as_ref().is_some_and(|edit| {
            edit.dirty()
                && self
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.resident_sessions.as_ref())
                    .is_some_and(|view| {
                        self.selected
                            .as_ref()
                            .is_some_and(|name| view.profiles.contains(name))
                    })
        })
    }

    /// Draws the AGENT SDK SESSIONS section. `blocked` says why the field cannot be used now.
    pub(super) fn resident_limit_section(
        &mut self,
        ui: &mut egui::Ui,
        view: &ResidentSessionsView,
        snapshot: &SettingsSnapshot,
        blocked: Option<&str>,
    ) -> Option<ResidentAction> {
        let revision = &snapshot.revision;
        let current = view.saved.to_string();
        let edit = self.resident_edit.get_or_insert_with(|| ResidentEdit {
            based_on: revision.clone(),
            opened: current.clone(),
            text: current.clone(),
            error: None,
            pending: None,
            written: false,
        });
        // Follow the snapshot while nothing typed would be lost, and once it holds what was typed
        // (or a snapshot newer than the write came).
        let clean = edit.pending.is_none() && !edit.written && !edit.dirty();
        if clean || same_limit(&edit.text, &current) || (edit.written && edit.based_on != *revision)
        {
            edit.opened.clone_from(&current);
            edit.text.clone_from(&current);
            edit.based_on = revision.clone();
            edit.written = false;
        }
        let outdated = edit.based_on != *revision;
        let editable = blocked.is_none() && edit.pending.is_none();
        ui.add_space(SP_2);
        ui.label(section("AGENT SDK SESSIONS"));
        ui.label(muted(
            "One limit for the whole core: every Claude subscription profile on the Agent SDK shares it.",
        ));
        let width = ui.available_width();
        let label = ui
            .horizontal(|ui| {
                let label = ui.label("Max resident sessions");
                info_mark(ui, "About max resident sessions", HELP);
                label
            })
            .inner;
        let before = edit.text.clone();
        let field = ui
            .add_enabled(
                editable,
                egui::TextEdit::singleline(&mut edit.text)
                    .desired_width(width)
                    .background_color(palette().INPUT),
            )
            .labelled_by(label.id)
            .on_hover_text(HELP);
        if let Some(reason) = blocked {
            field.on_disabled_hover_text(reason);
        }
        if edit.text != before {
            edit.error = None;
        }
        if let Some(error) = &edit.error {
            crate::theme::widgets::reason_label(ui, palette().ERROR_FG, error);
        }
        let dirty = edit.dirty();
        ui.label(muted(source_line(view)));
        if let Some(running) = view.running {
            ui.label(format!("Running core uses: {running}"));
            if running != view.saved {
                ui.colored_label(
                    palette().WARNING_FG,
                    format!(
                        "The saved value ({}) is not applied to the running core yet.",
                        view.saved
                    ),
                );
            }
        }
        if snapshot.pending_apply() {
            ui.colored_label(palette().WARNING_FG, OTHER_CHANGES);
        }
        if let Some(reason) = blocked {
            ui.label(muted(reason));
        }
        let mut action = None;
        if outdated {
            ui.colored_label(
                palette().WARNING_FG,
                "The settings file changed after this field was edited; saving will be refused.",
            );
            if ui
                .add_enabled(
                    editable,
                    egui::Button::new("Reopen session limit with the latest settings"),
                )
                .clicked()
            {
                action = Some(ResidentAction::Reopen);
            }
        }
        ui.label(muted(RELOAD_NOTE));
        ui.horizontal(|ui| {
            ui.add_enabled_ui(dirty && editable, |ui| {
                let save = ui.button(icons::with_icon(
                    icons::FLOPPY_DISK,
                    "Save and apply session limit",
                ));
                crate::theme::widgets::accessible(&save, "Save and apply session limit");
                if save.clicked() {
                    action = Some(ResidentAction::Save);
                }
            });
            ui.add_enabled_ui(dirty && editable, |ui| {
                let discard = ui.button(icons::with_icon(
                    icons::ARROW_COUNTER_CLOCKWISE,
                    "Discard session limit",
                ));
                crate::theme::widgets::accessible(&discard, "Discard session limit");
                if discard.clicked() {
                    action = Some(ResidentAction::Reopen);
                }
            });
        });
        action
    }

    /// Sends the limit typed, or says why it is not one.
    pub(super) fn save_resident_limit(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(edit) = self.resident_edit.as_mut() else {
            return;
        };
        let limit = match parse_resident_limit(&edit.text) {
            Ok(limit) => limit,
            Err(reason) => {
                edit.error = Some(reason);
                return;
            }
        };
        edit.error = None;
        let operation_id = new_operation();
        edit.pending = Some(operation_id.clone());
        let expected_revision = edit.based_on.clone();
        self.send(
            ctx,
            SettingsCommand::SaveResidentSessionLimit(SaveResidentSessionLimit {
                operation_id,
                expected_revision,
                max_resident_sessions: limit,
            }),
        );
    }

    /// A save of the field ended. `written` says the file holds the value now (the core may
    /// still have failed to apply it). A refusal leaves the typed text for another try.
    pub(super) fn finish_resident_limit_save(&mut self, id: &OperationId, written: bool) {
        if let Some(edit) = &mut self.resident_edit
            && edit.pending.as_ref() == Some(id)
        {
            edit.pending = None;
            edit.written = written;
        }
    }
}
