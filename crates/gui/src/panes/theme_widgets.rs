//! The theme settings modal, shared by the embedded workbench and the core client.
//!
//! Pure drawing: the caller passes the preset in effect and the last save error, and
//! gets back what was pressed. Installing the preset and saving it stay with the owner.
use crate::theme::style::ThemePreset;
use crate::theme::tokens::{PROVIDER_MODAL_MAX_WIDTH, SP_2, SP_4, palette};
use crate::theme::widgets::{radio, surface_frame};

pub const PRESETS: [(&str, &str, ThemePreset); 4] = [
    ("graphite", "Graphite", ThemePreset::Graphite),
    ("tokyo-night", "Tokyo Night", ThemePreset::TokyoNight),
    (
        "catppuccin-mocha",
        "Catppuccin Mocha",
        ThemePreset::CatppuccinMocha,
    ),
    ("high-contrast", "High Contrast", ThemePreset::HighContrast),
];

pub const NO_SETTINGS_PATH: &str = "No UI settings path is configured; theme is not saved";

/// High Contrast is Graphite's palette with its own selection highlight; it does not raise
/// text contrast, so its hover says so.
pub const HIGH_CONTRAST_HINT: &str =
    "Same colors as Graphite; only the selection highlight differs";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThemeModal {
    pub selected: Option<ThemePreset>,
    pub close: bool,
}

pub fn theme_settings_modal(
    ctx: &egui::Context,
    current: ThemePreset,
    error: Option<&str>,
) -> ThemeModal {
    let mut selected = None;
    let mut close = false;
    let modal = egui::Modal::new(egui::Id::unique("theme-settings"))
        .backdrop_color(palette().OVERLAY)
        .frame(surface_frame(palette().SURFACE_RAISED))
        .show(ctx, |ui| {
            ui.set_width(
                (ctx.viewport_rect().width() * 0.6).min(PROVIDER_MODAL_MAX_WIDTH) - SP_4 * 4.0,
            );
            ui.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
            ui.label(crate::theme::text::h3("Theme settings"));
            for (id, label, preset) in PRESETS {
                ui.push_id(id, |ui| {
                    let radio = ui.add(radio(current == preset, label));
                    if preset == ThemePreset::HighContrast {
                        radio.clone().on_hover_text(HIGH_CONTRAST_HINT);
                    }
                    if radio.clicked() {
                        selected = Some(preset);
                    }
                });
            }
            if let Some(error) = error {
                crate::theme::widgets::reason_label(ui, palette().ERROR_FG, error);
            }
            close = ui.button("Close").clicked();
        });
    ThemeModal {
        selected,
        close: close || modal.should_close(),
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    fn modal_harness() -> Harness<'static> {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(700.0, 460.0))
            .build_ui(|ui| {
                crate::theme::style::install_preset(ui.ctx(), ThemePreset::HighContrast);
                theme_settings_modal(ui.ctx(), ThemePreset::HighContrast, None);
            });
        harness.run_steps(3);
        harness
    }

    // Given: the theme settings modal
    // When: High Contrast is hovered
    // Then: it says it is Graphite's palette with another selection highlight; the other
    //       presets carry no such note
    #[test]
    fn high_contrast_says_it_only_changes_the_selection_highlight() {
        let mut harness = modal_harness();
        assert!(harness.query_by_label(HIGH_CONTRAST_HINT).is_none());
        harness.get_by_label("High Contrast").hover();
        harness.run_steps(5);
        assert_eq!(harness.query_all_by_label(HIGH_CONTRAST_HINT).count(), 1);

        for other in ["Graphite", "Tokyo Night", "Catppuccin Mocha"] {
            let mut harness = modal_harness();
            harness.get_by_label(other).hover();
            harness.run_steps(5);
            assert!(
                harness.query_by_label(HIGH_CONTRAST_HINT).is_none(),
                "{other}"
            );
        }
    }

    // Given: the hint on one radio / When: a preset is clicked
    // Then: the selection still reports that preset, with or without a hint
    #[test]
    fn a_preset_is_still_selected_by_click() {
        let mut picked = None;
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(700.0, 460.0))
            .build_ui(|ui| {
                crate::theme::style::install_preset(ui.ctx(), ThemePreset::Graphite);
                if let Some(preset) =
                    theme_settings_modal(ui.ctx(), ThemePreset::Graphite, None).selected
                {
                    picked = Some(preset);
                }
            });
        harness.run_steps(3);
        harness.get_by_label("High Contrast").click();
        harness.run_steps(3);
        drop(harness);
        assert_eq!(picked, Some(ThemePreset::HighContrast));
    }
}

#[cfg(test)]
mod capture {
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    // Saves the theme settings modal with the High Contrast radio hovered when
    // `EVORCH_GUI_CAPTURE_DIR` names a directory (for review); it asserts nothing.
    #[test]
    fn theme_settings_hover_capture() {
        let Some(dir) = std::env::var_os("EVORCH_GUI_CAPTURE_DIR") else {
            return;
        };
        for (current, name) in [
            (ThemePreset::Graphite, "graphite-selected"),
            (ThemePreset::HighContrast, "high-contrast-selected"),
        ] {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(700.0, 460.0))
                .build_ui(move |ui| {
                    crate::theme::style::install_preset(ui.ctx(), current);
                    theme_settings_modal(ui.ctx(), current, None);
                });
            harness.run_steps(3);
            harness.get_by_label("High Contrast").hover();
            harness.run_steps(8);
            harness
                .render()
                .unwrap()
                .save(
                    std::path::PathBuf::from(&dir)
                        .join(format!("theme-settings-hover-high-contrast-{name}.png")),
                )
                .unwrap();
        }
    }
}
