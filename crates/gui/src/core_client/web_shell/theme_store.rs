//! Where the Web keeps the appearance the person chose: one `localStorage` key holding the
//! preset's name. The desktop writes `ui.toml` instead and never reads this.
use std::sync::Arc;

use crate::theme::style::ThemePreset;

/// What `localStorage` keeps the preset under. A key of its own, apart from the layout's.
#[cfg(target_arch = "wasm32")]
const KEY: &str = "evorch:theme-preset";

/// Writes the preset the person chose; the reason when it could not be kept.
pub type SavePreset = Arc<dyn Fn(ThemePreset) -> Result<(), String> + Send + Sync>;

fn name(preset: ThemePreset) -> &'static str {
    match preset {
        ThemePreset::Graphite => "graphite",
        ThemePreset::HighContrast => "high_contrast",
        ThemePreset::TokyoNight => "tokyo_night",
        ThemePreset::CatppuccinMocha => "catppuccin_mocha",
    }
}

/// The preset a name stands for; nothing for a name this version does not know.
pub fn parse(text: &str) -> Option<ThemePreset> {
    ThemePreset::ALL
        .into_iter()
        .find(|preset| name(*preset) == text.trim())
}

/// The preset the person chose last, read from `localStorage`.
#[cfg(target_arch = "wasm32")]
pub fn browser_saved() -> Option<ThemePreset> {
    super::browser::storage_get(KEY).and_then(|text| parse(&text))
}

/// Keeps the chosen preset in `localStorage`.
#[cfg(target_arch = "wasm32")]
pub fn browser_save() -> SavePreset {
    Arc::new(|preset| super::browser::storage_set(KEY, name(preset)))
}

/// A store that keeps the preset in memory, for the tests; its `String` is what a browser
/// would hold under the key.
#[cfg(test)]
pub fn in_memory() -> (SavePreset, Arc<std::sync::Mutex<Option<String>>>) {
    let cell = Arc::new(std::sync::Mutex::new(None));
    let kept = cell.clone();
    let save: SavePreset = Arc::new(move |preset| {
        *kept.lock().unwrap() = Some(name(preset).to_owned());
        Ok(())
    });
    (save, cell)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: every preset
    // Then: its name reads back as it, a name a browser already holds keeps its preset, and an
    //       unknown name reads as nothing
    #[test]
    fn a_preset_is_read_back_from_its_name() {
        for preset in ThemePreset::ALL {
            assert_eq!(parse(name(preset)), Some(preset));
        }
        assert_eq!(parse("graphite"), Some(ThemePreset::Graphite));
        assert_eq!(parse("high_contrast"), Some(ThemePreset::HighContrast));
        assert_eq!(parse("tokyo_night"), Some(ThemePreset::TokyoNight));
        assert_eq!(parse("light"), None);
        assert_eq!(parse(""), None);
    }
}
