//! The Update tab's way to add Nix flake targets, including its empty-state message.
//!
//! Drawn only. Reading the config file, choosing the ID, sending the save and reporting its
//! outcome (through [`PresetForm::failed`]) are for the caller; so is where the form sits.
use super::{
    install::Installation,
    preset::{self, InputError, NixFlake, Preset},
};
use crate::theme::{
    icons,
    text::{h4, muted},
    tokens::{R_SM, SP_1, SP_2, palette},
    widgets::{empty_state, ghost, labeled, primary_button},
};
use std::path::PathBuf;

const ADD_TARGET: &str = "Add Nix flake target…";
/// The built-in preset builds `#evorch-gui-cef`, which the flake exports for Linux only; elsewhere
/// the tab points to a configured Update target instead (ADR 0054 owner decision 8).
pub(super) const PRESET_OFFERED: bool = cfg!(target_os = "linux");
pub(super) const CONFIGURE_TARGET: &str =
    "Add an Update target to the configuration (see Update in the documentation).";

/// The tab when there is no update target. Returns whether the person asked to add one, which
/// only a Nix build offers: for any other installation there is nothing to preset.
pub fn no_target(ui: &mut egui::Ui, installation: Installation) -> bool {
    if !PRESET_OFFERED {
        empty_state(ui, "No update target", CONFIGURE_TARGET, None);
        return false;
    }
    match installation {
        Installation::Nix => empty_state(
            ui,
            "No update target",
            "Installed with Nix.",
            Some(ADD_TARGET),
        ),
        Installation::Unknown => {
            empty_state(ui, "No update target", "Update needs Nix.", None);
            false
        }
    }
}

pub fn add_target_button(ui: &mut egui::Ui, installation: Installation) -> bool {
    PRESET_OFFERED && installation == Installation::Nix && ui.button(ADD_TARGET).clicked()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormEvent {
    Add(NixFlake),
    Cancel,
}

pub struct PresetForm {
    flake: String,
    nix: String,
    nix_choices: Vec<PathBuf>,
    failure: Option<String>,
}

impl PresetForm {
    /// The flake starts as the one evorch is published from and `nix` as the first one found.
    pub fn new(nix_choices: Vec<PathBuf>) -> Self {
        Self {
            flake: preset::DEFAULT_FLAKE.to_owned(),
            nix: nix_choices
                .first()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            nix_choices,
            failure: None,
        }
    }

    /// What went wrong with the save, shown under the form until the form is changed.
    pub fn failed(&mut self, message: impl Into<String>) {
        self.failure = Some(message.into());
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn input(&self) -> NixFlake {
        NixFlake {
            flake: self.flake.clone(),
            nix: self.nix.clone(),
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, saving: bool) -> Option<FormEvent> {
        let palette = palette();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(icons::CHECK_CIRCLE).color(palette.SUCCESS));
            ui.label("Installed with Nix");
        });
        ui.label(h4("Add Nix flake target"));
        let before = (self.flake.clone(), self.nix.clone());
        let flake_error = preset::validate_flake(&self.flake).err();
        let nix_error = preset::validate_nix(&self.nix).err();
        egui::Grid::new("update-preset-form")
            .num_columns(2)
            .spacing([SP_2, SP_1])
            .show(ui, |ui| {
                let label = ui.label("Flake");
                ui.horizontal(|ui| {
                    let edit = text_field(ui, &mut self.flake, flake_error.is_some());
                    edit.labelled_by(label.id);
                    ui.label(
                        egui::RichText::new(format!("#{}", preset::PACKAGE))
                            .monospace()
                            .color(palette.TEXT_MUTED),
                    )
                    .on_hover_text("Added automatically");
                });
                ui.end_row();
                if let Some(error) = &flake_error {
                    ui.label("");
                    error_text(ui, &error.to_string());
                    ui.end_row();
                }
                let label = ui.label("nix");
                ui.horizontal(|ui| {
                    let edit = text_field(ui, &mut self.nix, nix_error.is_some());
                    edit.labelled_by(label.id);
                    self.nix_menu(ui);
                });
                ui.end_row();
                if nix_error.is_some() && !self.nix.is_empty() {
                    ui.label("");
                    error_text(ui, &InputError::NixPath.to_string());
                    ui.end_row();
                }
            });
        self.target_rows(ui);
        if (self.flake.clone(), self.nix.clone()) != before {
            self.failure = None;
        }
        if let Some(failure) = &self.failure {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(icons::X_CIRCLE).color(palette.ERROR_FG));
                ui.label(egui::RichText::new(failure).color(palette.ERROR_FG));
            });
        }
        let mut event = None;
        let valid = flake_error.is_none() && nix_error.is_none();
        ui.horizontal(|ui| {
            let add = ui.add_enabled_ui(valid && !saving, |ui| primary_button(ui, "Add target"));
            if add.inner.clicked() {
                event = Some(FormEvent::Add(self.input()));
            }
            if ui.add_enabled(!saving, ghost("Cancel")).clicked() {
                event = Some(FormEvent::Cancel);
            }
        });
        event
    }

    /// What will be registered, one row each, before anything is saved: the name it is saved
    /// under (a number is added to a name that is taken) and what it builds.
    fn target_rows(&self, ui: &mut egui::Ui) {
        let id = Preset::NixFlake.id_base();
        ui.label("Update target (GUI and core)");
        ui.label(muted(format!(
            "{id} · builds {}#{}",
            self.flake,
            preset::PACKAGE
        )));
        ui.label(muted("A name that is taken gets a number."));
    }

    fn nix_menu(&mut self, ui: &mut egui::Ui) {
        if self.nix_choices.is_empty() {
            return;
        }
        let menu = ui.menu_button(icons::CARET_DOWN, |ui| {
            for choice in &self.nix_choices {
                let text = choice.display().to_string();
                if ui.button(&text).clicked() {
                    self.nix = text;
                    ui.close();
                }
            }
        });
        labeled(menu.response, "Choose nix");
    }
}

fn text_field(ui: &mut egui::Ui, value: &mut String, invalid: bool) -> egui::Response {
    let stroke = if invalid {
        egui::Stroke::new(1.0, palette().ERROR_FG)
    } else {
        egui::Stroke::NONE
    };
    egui::Frame::new()
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(R_SM))
        .show(ui, |ui| {
            ui.add(egui::TextEdit::singleline(value).font(egui::TextStyle::Monospace))
        })
        .inner
}

fn error_text(ui: &mut egui::Ui, message: &str) {
    ui.label(
        egui::RichText::new(message)
            .size(crate::theme::tokens::FONT_SMALL)
            .color(palette().ERROR_FG),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};
    use std::{cell::RefCell, rc::Rc};

    struct Screen {
        form: PresetForm,
        event: Option<FormEvent>,
        saving: bool,
    }

    fn screen(choices: &[&str]) -> Harness<'static, Rc<RefCell<Screen>>> {
        let state = Rc::new(RefCell::new(Screen {
            form: PresetForm::new(choices.iter().map(PathBuf::from).collect()),
            event: None,
            saving: false,
        }));
        Harness::builder().allow_missing_glyphs().build_ui_state(
            |ui, state: &mut Rc<RefCell<Screen>>| {
                let mut screen = state.borrow_mut();
                if let Some(event) = {
                    let saving = screen.saving;
                    screen.form.show(ui, saving)
                } {
                    screen.event = Some(event);
                }
            },
            state,
        )
    }

    #[test]
    fn a_nix_build_offers_to_add_a_target_and_any_other_says_what_it_needs() {
        let cases = if PRESET_OFFERED {
            [
                (Installation::Nix, "Installed with Nix.", true),
                (Installation::Unknown, "Update needs Nix.", false),
            ]
        } else {
            [
                (Installation::Nix, CONFIGURE_TARGET, false),
                (Installation::Unknown, CONFIGURE_TARGET, false),
            ]
        };
        for (installation, text, offers) in cases {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    assert!(!no_target(ui, installation));
                });
            harness.run();
            harness.get_by_label("No update target");
            harness.get_by_label(text);
            assert_eq!(harness.query_by_label(ADD_TARGET).is_some(), offers);
        }
        if !PRESET_OFFERED {
            return;
        }
        let asked = Rc::new(RefCell::new(false));
        let seen = asked.clone();
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .build_ui(move |ui| {
                if no_target(ui, Installation::Nix) {
                    *seen.borrow_mut() = true;
                }
            });
        harness.run();
        harness.get_by_label(ADD_TARGET).click();
        harness.run();
        assert!(*asked.borrow());
    }

    // Given: a Mac with Apple Silicon and a build installed with Nix
    // When: the tab lists no target, or lists targets
    // Then: the built-in preset is offered in neither (owner decision 8)
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_mac_never_offers_the_preset_with_or_without_targets() {
        let mut empty = Harness::builder()
            .allow_missing_glyphs()
            .build_ui(|ui| assert!(!no_target(ui, Installation::Nix)));
        empty.run();
        empty.get_by_label(
            "Add an Update target to the configuration (see Update in the documentation).",
        );
        assert!(empty.query_by_label("Add Nix flake target…").is_none());

        let mut populated = Harness::builder()
            .allow_missing_glyphs()
            .build_ui(|ui| assert!(!add_target_button(ui, Installation::Nix)));
        populated.run();
        assert!(populated.query_by_label("Add Nix flake target…").is_none());
    }

    #[test]
    fn the_form_starts_ready_to_add_with_the_published_flake_and_the_first_nix_found() {
        let mut harness = screen(&["/run/current-system/sw/bin/nix", "/usr/bin/nix"]);
        harness.run();
        harness.get_by_label("Installed with Nix");
        harness.get_by_label("Update target (GUI and core)");
        harness.get_by_label("nix-flake · builds github:turtton/evorch#evorch-gui-cef");
        for restart in [
            "Restart target (core only)",
            "nix-core · builds github:turtton/evorch#evorch",
        ] {
            assert!(harness.query_by_label(restart).is_none(), "{restart}");
        }
        assert_eq!(
            harness.get_by_label("Flake").value().as_deref(),
            Some("github:turtton/evorch")
        );
        assert_eq!(
            harness.get_by_label("nix").value().as_deref(),
            Some("/run/current-system/sw/bin/nix")
        );
        harness.get_by_label("#evorch-gui-cef");
        harness.get_by_label("Add target").click();
        harness.run();
        let event = harness.state().borrow().event.clone();
        assert_eq!(
            event,
            Some(FormEvent::Add(NixFlake {
                flake: "github:turtton/evorch".into(),
                nix: "/run/current-system/sw/bin/nix".into(),
            }))
        );
    }

    #[test]
    fn a_flake_with_an_attribute_says_why_and_cannot_be_added() {
        let mut harness = screen(&["/usr/bin/nix"]);
        harness.run();
        let flake = harness.get_by_label("Flake");
        flake.click();
        flake.type_text("#evorch-gui-cef");
        harness.run();
        harness.get_by_label("Remove '#…'. The package is added for you.");
        harness.get_by_label("Add target").click();
        harness.run();
        assert_eq!(harness.state().borrow().event, None);
        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(harness.state().borrow().event, Some(FormEvent::Cancel));
    }

    #[test]
    fn without_a_nix_the_form_waits_for_a_path_and_a_failed_save_stays_until_the_form_changes() {
        let mut harness = screen(&[]);
        harness.run();
        assert!(harness.query_by_label("Choose nix").is_none());
        harness.get_by_label("Add target").click();
        harness.run();
        assert_eq!(harness.state().borrow().event, None, "no nix path yet");
        let nix = harness.get_by_label("nix");
        nix.click();
        nix.type_text("nix");
        harness.run();
        harness.get_by_label("Enter the full path of nix.");

        let mut harness = screen(&["/usr/bin/nix"]);
        harness
            .state()
            .borrow_mut()
            .form
            .failed("Nothing was saved.");
        harness.run();
        harness.get_by_label("Nothing was saved.");
        harness.get_by_label("Choose nix");
        let flake = harness.get_by_label("Flake");
        flake.click();
        flake.type_text("x");
        harness.run();
        assert!(harness.query_by_label("Nothing was saved.").is_none());
    }

    #[test]
    fn a_nix_in_usr_bin_alone_is_enough_to_add_the_target_as_it_stands() {
        let found = crate::core_client::update::install::nix_candidates(None, |path| {
            path == std::path::Path::new("/usr/bin/nix")
        });
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui_state(
            |ui, state: &mut (PresetForm, Option<FormEvent>)| {
                if let Some(event) = state.0.show(ui, false) {
                    state.1 = Some(event);
                }
            },
            (PresetForm::new(found), None),
        );
        harness.run();
        harness.get_by_label("Add target").click();
        harness.run();
        assert_eq!(
            harness.state().1,
            Some(FormEvent::Add(NixFlake {
                flake: "github:turtton/evorch".into(),
                nix: "/usr/bin/nix".into(),
            }))
        );
    }

    #[test]
    fn while_a_save_is_under_way_neither_button_can_be_pressed() {
        let mut harness = screen(&["/usr/bin/nix"]);
        harness.state().borrow_mut().saving = true;
        harness.run();
        harness.get_by_label("Add target").click();
        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(harness.state().borrow().event, None);
    }
}
