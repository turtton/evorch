//! Protocol-only surface around the embedded model picker.
use std::collections::BTreeMap;

use crate::model::model_attributes::attributes_label;
use crate::model::model_picker::ModelPickerState;
use crate::model::model_picker::ProfileSummary;
use workbench_protocol::commands::{ModelChoice, ModelPreference};
use workbench_protocol::namespaces::settings::{ModelCapabilities, ProjectModelChoices};

/// Widest the model button grows in the composer; a longer model name is elided.
pub const MAX_BUTTON_WIDTH: f32 = 260.0;

/// What the model lists of the saved providers say, by profile (see
/// `SettingsFeature::model_capabilities`).
pub type ModelDetails = BTreeMap<String, Vec<ModelCapabilities>>;

#[derive(Default)]
pub struct CoreModelPicker {
    state: ModelPickerState,
    opened_in_new_draft: bool,
}

pub struct PickerAvailability {
    pub enabled: bool,
    pub suggest_effort: bool,
}

/// The core's choices joined with what the model lists say of their models. A model list
/// adds labels and offers to the models the core lists; it adds no model.
pub fn profiles(catalog: &ProjectModelChoices, details: &ModelDetails) -> Vec<ProfileSummary> {
    catalog
        .profiles
        .iter()
        .map(|p| ProfileSummary {
            name: p.name.clone(),
            provider_type: p.provider_type,
            models: p.models.clone(),
            default_model: p.default_model.clone(),
            effort_levels: p.effort_levels.clone(),
            attributes: p.attributes,
            details: if p.attributes.catalog {
                details
                    .get(&p.name)
                    .into_iter()
                    .flatten()
                    .map(|model| (model.id.clone(), model.clone()))
                    .collect()
            } else {
                BTreeMap::new()
            },
        })
        .collect()
}

fn preference(choice: &ModelChoice) -> Option<ModelPreference> {
    match choice {
        ModelChoice::RoleDefault => None,
        ModelChoice::Explicit(p) => Some(p.clone()),
    }
}

fn choice(preference: Option<ModelPreference>) -> ModelChoice {
    preference.map_or(ModelChoice::RoleDefault, ModelChoice::Explicit)
}

impl CoreModelPicker {
    pub fn close(&mut self) {
        self.state.close();
    }

    /// The profiles whose model lists the open picker offers from: their reads are asked for
    /// while it is open, and only then.
    pub fn wanted_lists(&self, catalog: Option<&ProjectModelChoices>) -> Vec<String> {
        if !self.state.open {
            return Vec::new();
        }
        catalog
            .into_iter()
            .flat_map(|catalog| &catalog.profiles)
            .filter(|profile| profile.attributes.catalog)
            .map(|profile| profile.name.clone())
            .collect()
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        catalog: Option<&ProjectModelChoices>,
        details: &ModelDetails,
        selected: &ModelChoice,
        orchestrator: bool,
        availability: PickerAvailability,
    ) -> Option<ModelChoice> {
        if self.state.open && self.opened_in_new_draft && !availability.suggest_effort {
            // An unconfirmed draft must not become a write to a thread that just started.
            self.close();
        }
        let profiles = catalog
            .map(|catalog| profiles(catalog, details))
            .unwrap_or_default();
        let preference = preference(selected);
        let default = catalog.map(|c| {
            if orchestrator {
                &c.orchestrator
            } else {
                &c.worker
            }
        });
        let default_label = default.map(|d| {
            let mut parts = vec![d.model.clone()];
            parts.extend(d.reasoning_effort.clone());
            parts.extend(attributes_label(d.speed, d.daybreak));
            parts.join(" · ")
        });
        // The note that used to be a line under the button is its hover text, so the
        // picker takes no row of its own beside the role and team buttons.
        let hover_note = if matches!(selected, ModelChoice::RoleDefault) {
            "Role default · Applies to next message"
        } else {
            "Applies to next message"
        };
        let was_open = self.state.open;
        let chosen = super::model_picker::model_picker_with(
            ui,
            super::model_picker::ModelPickerContext {
                profiles: &profiles,
                preference: preference.as_ref(),
                default_model: default_label.as_deref(),
                enabled: availability.enabled,
                suggest_effort: availability.suggest_effort,
            },
            &mut self.state,
            super::model_picker::ButtonStyle {
                max_width: Some(MAX_BUTTON_WIDTH),
                hover_note: Some(hover_note),
            },
        )
        .map(choice);
        if self.state.open && !was_open {
            self.opened_in_new_draft = availability.suggest_effort;
            // The model lists are asked for in the settings feature's next pass.
            ui.ctx().request_repaint();
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;
    use workbench_protocol::namespaces::settings::RoleModelChoice;

    // Given: a model name far wider than the button's cap, after a button on a wrapping
    //        row, in a row narrower and wider than the cap
    // When: the picker is drawn
    // Then: its button is capped and ends inside the row, whichever row it is drawn in
    #[test]
    fn the_button_never_extends_past_its_row() {
        let long =
            "a-provider/an-extraordinarily-long-model-name-that-keeps-going-and-going-and-going";
        let catalog = ProjectModelChoices {
            project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
            profiles: Vec::new(),
            worker: RoleModelChoice {
                model: long.into(),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            },
            orchestrator: RoleModelChoice {
                model: long.into(),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            },
        };
        for row in [160.0, 240.0, 400.0] {
            let mut picker = CoreModelPicker::default();
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(600.0, 200.0))
                .build_ui(|ui| {
                    ui.scope(|ui| {
                        ui.set_max_width(row);
                        ui.horizontal_wrapped(|ui| {
                            let _ = ui.button("Worker");
                            picker.show(
                                ui,
                                Some(&catalog),
                                &ModelDetails::new(),
                                &ModelChoice::RoleDefault,
                                false,
                                PickerAvailability {
                                    enabled: true,
                                    suggest_effort: false,
                                },
                            );
                        });
                    });
                });
            harness.run_steps(3);
            let left = harness.get_by_label("Worker").rect().min.x;
            let model = harness.get_by_label_contains("a-provider").rect();
            assert!(
                model.max.x <= left + row + 0.5,
                "row {row}: {model:?} from {left}"
            );
            assert!(
                model.width() <= MAX_BUTTON_WIDTH + 0.5,
                "row {row}: {model:?}"
            );
            assert!(model.width() > 1.0, "row {row}: {model:?}");
        }
    }

    #[test]
    fn protocol_choices_preserve_profile_default_and_custom_effort() {
        for value in [
            ModelChoice::RoleDefault,
            ModelChoice::Explicit(ModelPreference {
                profile: "p".into(),
                model: None,
                reasoning_effort: Some("custom".into()),
                daybreak: Default::default(),
                speed: Default::default(),
            }),
        ] {
            assert_eq!(choice(preference(&value)), value);
        }
    }
}
