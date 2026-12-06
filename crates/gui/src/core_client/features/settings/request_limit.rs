//! The Max concurrent requests field of a provider the form cannot write back (an OpenAI API,
//! OpenRouter or GitHub Copilot profile). The rest of such a provider stays read-only; the
//! field has its own Save button and its own command, which writes that one key.
use super::provider_form::{parse_request_limit, request_limit_field};
use super::*;
use crate::theme::text::section;
use workbench_protocol::namespaces::settings::SaveProviderRequestLimit;

/// What is typed into the field of the selected read-only provider.
pub(super) struct LimitEdit {
    provider: String,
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
    /// The save worked and waits for the snapshot that holds it.
    written: bool,
}

impl LimitEdit {
    /// Whether something was typed and not saved.
    pub(super) fn dirty(&self) -> bool {
        if self.written {
            return false;
        }
        !same_limit(&self.text, &self.opened)
    }
}

/// Whether two texts of the field stand for the same limit: equal as numbers when both parse
/// (`03` is `3`), else equal as trimmed text.
fn same_limit(a: &str, b: &str) -> bool {
    match (parse_request_limit(a), parse_request_limit(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.trim() == b.trim(),
    }
}

/// What the user did with the field this frame.
pub(super) enum LimitAction {
    Save,
    /// Drop what was typed and open the field again from the newest settings.
    Reopen,
}

fn shown(view: &ProviderView) -> String {
    view.max_concurrent_requests
        .map(|limit| limit.to_string())
        .unwrap_or_default()
}

impl SettingsFeature {
    /// Whether the field of the selected provider holds text that was not saved. It blocks
    /// choosing another provider and closing without a question, as an edited form does.
    pub(super) fn limit_edit_dirty(&self) -> bool {
        self.limit_edit.as_ref().is_some_and(|edit| {
            edit.dirty()
                && self.selected.as_deref() == Some(edit.provider.as_str())
                && self.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .providers
                        .iter()
                        .any(|view| view.name == edit.provider)
                })
        })
    }

    /// Draws the REQUESTS section of `view`, a provider of the snapshot at `revision`.
    pub(super) fn request_limit_section(
        &mut self,
        ui: &mut egui::Ui,
        view: &ProviderView,
        revision: &SettingsRevision,
    ) -> Option<LimitAction> {
        let editable = !self.running() && !self.waiting_for_saved_write();
        let current = shown(view);
        let edit = match &mut self.limit_edit {
            Some(edit) if edit.provider == view.name => edit,
            slot => slot.insert(LimitEdit {
                provider: view.name.clone(),
                based_on: revision.clone(),
                opened: current.clone(),
                text: current.clone(),
                error: None,
                pending: None,
                written: false,
            }),
        };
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
        ui.add_space(SP_2);
        ui.label(section("REQUESTS"));
        let editable = editable && edit.pending.is_none();
        let before = edit.text.clone();
        let reason = (!editable).then_some("Saving…");
        request_limit_field(ui, &mut edit.text, editable, edit.error.as_deref(), reason);
        if edit.text != before {
            edit.error = None;
        }
        let dirty = edit.dirty();
        let mut action = None;
        if outdated {
            ui.colored_label(
                palette().WARNING_FG,
                "The settings file changed after this field was edited; saving will be refused.",
            );
            if ui
                .add_enabled(
                    editable,
                    egui::Button::new("Reopen with the latest settings"),
                )
                .clicked()
            {
                action = Some(LimitAction::Reopen);
            }
        }
        ui.horizontal(|ui| {
            ui.add_enabled_ui(dirty && editable, |ui| {
                let save = ui.button(icons::with_icon(icons::FLOPPY_DISK, "Save limit"));
                crate::theme::widgets::accessible(&save, "Save limit");
                if save.clicked() {
                    action = Some(LimitAction::Save);
                }
            });
            ui.add_enabled_ui(dirty && editable, |ui| {
                let discard = ui.button(icons::with_icon(
                    icons::ARROW_COUNTER_CLOCKWISE,
                    "Discard limit",
                ));
                crate::theme::widgets::accessible(&discard, "Discard limit");
                if discard.clicked() {
                    action = Some(LimitAction::Reopen);
                }
            });
        });
        action
    }

    /// Sends the limit typed for `provider`, or says why it is not one.
    pub(super) fn save_request_limit(&mut self, ctx: &mut FeatureContext<'_>, provider: &str) {
        let Some(edit) = self
            .limit_edit
            .as_mut()
            .filter(|edit| edit.provider == provider)
        else {
            return;
        };
        let limit = match parse_request_limit(&edit.text) {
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
            SettingsCommand::SaveProviderRequestLimit(SaveProviderRequestLimit {
                operation_id,
                expected_revision,
                name: provider.to_owned(),
                max_concurrent_requests: limit,
            }),
        );
    }

    /// A save of the field ended. A refusal leaves the typed text for another try.
    pub(super) fn finish_request_limit_save(&mut self, id: &OperationId, worked: bool) {
        if let Some(edit) = &mut self.limit_edit
            && edit.pending.as_ref() == Some(id)
        {
            edit.pending = None;
            edit.written = worked;
        }
    }
}
