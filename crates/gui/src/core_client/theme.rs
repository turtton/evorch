//! The theme picker under ⚙ → Theme: the embedded workbench's modal, a live preview, and
//! the chosen preset written back to `ui.toml`.
use std::path::PathBuf;

use crate::panes::theme_widgets::{NO_SETTINGS_PATH, ThemeModal, theme_settings_modal};
use crate::theme::style::ThemePreset;

pub struct ThemePicker {
    pub open: bool,
    preset: ThemePreset,
    path: Option<PathBuf>,
    /// The Web keeps the preset in the browser instead of `ui.toml`.
    web: Option<crate::core_client::web_shell::theme_store::SavePreset>,
    /// A preset restored before the first frame, installed by that frame.
    restored: Option<ThemePreset>,
    error: Option<String>,
}

impl Default for ThemePicker {
    fn default() -> Self {
        Self::new(None, ThemePreset::Graphite)
    }
}

impl ThemePicker {
    pub fn new(path: Option<PathBuf>, preset: ThemePreset) -> Self {
        Self {
            open: false,
            preset,
            path,
            web: None,
            restored: None,
            error: None,
        }
    }

    /// The Web's picker: `preset` is the one the browser kept, installed by the first frame, and
    /// a choice is kept by `save` (the browser's storage) rather than written to `ui.toml`.
    pub fn for_web(
        preset: ThemePreset,
        save: crate::core_client::web_shell::theme_store::SavePreset,
    ) -> Self {
        Self {
            web: Some(save),
            restored: Some(preset),
            ..Self::new(None, preset)
        }
    }

    /// Installs the preset restored before the first frame, once.
    pub fn apply_restored(&mut self, ctx: &egui::Context) {
        if let Some(preset) = self.restored.take() {
            crate::theme::style::install_preset(ctx, preset);
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let ThemeModal { selected, close } =
            theme_settings_modal(ctx, self.preset, self.error.as_deref());
        if let Some(preset) = selected {
            crate::theme::style::install_preset(ctx, preset);
            self.preset = preset;
            self.error = match (&self.web, &self.path) {
                (Some(save), _) => save(preset).err(),
                (None, None) => Some(NO_SETTINGS_PATH.into()),
                (None, Some(path)) => crate::ui_settings::save_theme_preset(path, preset)
                    .err()
                    .map(|error| {
                        tracing::error!(%error, "UI settings save failed");
                        error.to_string()
                    }),
            };
        }
        if close {
            self.open = false;
        }
    }
}
