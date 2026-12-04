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
    /// The text the field opened with (what the snapshot showed): the field is edited while it
    /// differs from this.
    opened: String,
    text: String,
    error: Option<String>,
    /// The save that is running.
    pending: Option<OperationId>,
}

fn shown(view: &ProviderView) -> String {
    view.max_concurrent_requests
        .map(|limit| limit.to_string())
        .unwrap_or_default()
}

impl SettingsFeature {
    /// Draws the REQUESTS section of `view` and returns the limit to save when Save was pressed.
    pub(super) fn request_limit_section(
        &mut self,
        ui: &mut egui::Ui,
        view: &ProviderView,
        savable: bool,
    ) -> bool {
        let busy = self.running();
        let current = shown(view);
        let edit = match &mut self.limit_edit {
            Some(edit) if edit.provider == view.name => edit,
            slot => slot.insert(LimitEdit {
                provider: view.name.clone(),
                opened: current.clone(),
                text: current.clone(),
                error: None,
                pending: None,
            }),
        };
        // Follow the snapshot while nothing typed would be lost, and once it holds what was typed.
        if edit.text == current || (edit.text == edit.opened && edit.pending.is_none()) {
            edit.opened.clone_from(&current);
            edit.text.clone_from(&current);
        }
        ui.add_space(SP_2);
        ui.label(section("REQUESTS"));
        let editable = edit.pending.is_none() && !busy;
        let before = edit.text.clone();
        request_limit_field(ui, &mut edit.text, editable, edit.error.as_deref());
        if edit.text != before {
            edit.error = None;
        }
        let dirty = edit.text.trim() != edit.opened.trim();
        let mut save = false;
        ui.add_enabled_ui(dirty && editable && savable, |ui| {
            let button = ui.button(icons::with_icon(icons::FLOPPY_DISK, "Save limit"));
            crate::theme::widgets::accessible(&button, "Save limit");
            save = button.clicked();
        });
        save
    }

    /// Sends the limit typed for `view`, or says why it is not one.
    pub(super) fn save_request_limit(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        provider: &str,
        revision: SettingsRevision,
    ) {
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
        self.send(
            ctx,
            SettingsCommand::SaveProviderRequestLimit(SaveProviderRequestLimit {
                operation_id,
                expected_revision: revision,
                name: provider.to_owned(),
                max_concurrent_requests: limit,
            }),
        );
    }

    /// A save of the field ended. A refusal leaves the typed text for another try.
    pub(super) fn finish_request_limit_save(&mut self, id: &OperationId) {
        if let Some(edit) = &mut self.limit_edit
            && edit.pending.as_ref() == Some(id)
        {
            edit.pending = None;
        }
    }
}
