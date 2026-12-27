//! The Cloud (Fly.io) card of Features: the token cloud lanes will use. Its buttons send at once;
//! the card is no part of the modal's draft and Save.
use super::*;
use crate::core_client::features::auth::cloud_token::{self, CloudAction, CloudToken};
use crate::theme::text::muted;
use crate::theme::widgets::reason_label;
use workbench_protocol::namespaces::auth::{CloudTokenState, SecretValue};

const TOKEN_LABEL: &str = "Fly.io API token";

pub(super) fn cloud_card(ui: &mut egui::Ui, cloud: &mut CloudToken) -> Option<CloudAction> {
    let mut action = None;
    card_with(
        ui,
        (icons::CLOUD, "Cloud (Fly.io)"),
        Chip::Applies,
        (
            "The Fly.io token cloud lanes will use.",
            "The core keeps it in its credential store and never shows it again. It is not checked with Fly.io here.",
        ),
        None,
        true,
        |ui| token_row(ui, cloud, &mut action),
    );
    action
}

fn token_row(ui: &mut egui::Ui, cloud: &mut CloudToken, action: &mut Option<CloudAction>) {
    let state = cloud.state();
    let set = state == Some(CloudTokenState::Set);
    let busy = cloud.busy();
    match state.unwrap_or(CloudTokenState::Unchecked) {
        CloudTokenState::Unchecked => {
            ui.label(muted("The token has not been checked yet."));
        }
        CloudTokenState::Unset => {
            ui.label(muted("No Fly.io token is stored."));
        }
        // The "stored" mark beside the field says it.
        CloudTokenState::Set => {}
        CloudTokenState::Unavailable => {
            ui.label(
                muted("There is no usable credential store (start or unlock a Secret Service).")
                    .color(palette().WARNING_FG),
            );
        }
    }
    let typed = !cloud.token.trim().is_empty();
    ui.horizontal(|ui| {
        if set {
            ui.label(
                muted(icons::with_icon(icons::CHECK_CIRCLE, "stored")).color(palette().SUCCESS),
            );
        }
        // Room for the buttons after the field: Replace and Remove, or Store alone.
        let buttons = if set { 200.0 } else { 100.0 };
        let width = (ui.available_width() - buttons).max(120.0);
        ui.add_enabled(
            !busy,
            egui::TextEdit::singleline(&mut cloud.token)
                .id(cloud_token::field_id())
                .password(true)
                .hint_text(TOKEN_LABEL)
                .desired_width(width),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, !busy, TOKEN_LABEL));
        let (icon, label) = if set {
            (icons::SWAP, "Replace")
        } else {
            (icons::KEY, "Store")
        };
        let store = ui.add_enabled(
            typed && !busy,
            egui::Button::new(icons::with_icon(icon, label)),
        );
        if store.clicked() {
            let value = SecretValue::new(std::mem::take(&mut cloud.token));
            egui::text_edit::TextEditState::default().store(ui.ctx(), cloud_token::field_id());
            cloud.scrub_pending = true;
            *action = Some(CloudAction::Store(value));
        }
        if set
            && ui
                .add_enabled(
                    !busy,
                    egui::Button::new(icons::with_icon(icons::TRASH, "Remove")),
                )
                .clicked()
        {
            cloud.confirm_remove = true;
        }
    });
    if !set
        && ui
            .add_enabled(!busy, egui::Button::new("Check again"))
            .clicked()
    {
        *action = Some(CloudAction::Check);
    }
    if cloud.confirm_remove && set {
        ui.label(muted(
            "Remove the stored Fly.io token? Nothing else is changed.",
        ));
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Remove token"))
                .clicked()
            {
                *action = Some(CloudAction::Remove);
            }
            if ui.button("Keep").clicked() {
                cloud.confirm_remove = false;
            }
        });
    }
    for note in cloud.notes() {
        let color = if note.ok {
            palette().SUCCESS
        } else {
            palette().ERROR_FG
        };
        reason_label(ui, color, &note.text);
    }
}
