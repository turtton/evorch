//! Font stack: bundled Inter for UI text, Phosphor for icons, and a system
//! CJK font as fallback.
//!
//! Inter ships as a variable font, so weights are selected per text through
//! the `wght` axis (see [`super::text`]) instead of separate font files.
//! egui's default font set (Hack/Ubuntu) has no Japanese glyphs, so CJK
//! strings would render as tofu. A system CJK sans font is resolved via
//! the Windows fonts directory or fontconfig and inserted right after the primary text font of each family,
//! so Latin glyphs keep Inter/Hack metrics while Japanese thread names,
//! project names, goal text, and error messages still render natively.

use std::sync::{Arc, OnceLock};

use egui::{FontData, FontDefinitions, FontFamily};

pub const FONT_QUERY: &str = "sans:lang=ja:charset=3042";
pub const CJK_FONT_NAME: &str = "system-cjk-sans";
pub const INTER_FONT_NAME: &str = "inter";
pub const ICON_FONT_NAME: &str = "phosphor";
/// Filled Phosphor glyphs (same codepoints as the outline set), selected by
/// family through [`super::icons::filled`].
pub const ICON_FILL_FONT_NAME: &str = "phosphor-fill";

const INTER: &[u8] = include_bytes!("../../assets/fonts/InterVariable.ttf");

fn generation_id() -> egui::Id {
    egui::Id::unique("evorch.theme.fonts.generation")
}

pub(crate) fn generation(ctx: &egui::Context) -> u64 {
    ctx.data(|data| data.get_temp(generation_id()).unwrap_or_default())
}

pub fn install(ctx: &egui::Context) {
    // All presets share a font stack. Reloading a preset (or a harness frame)
    // must not rerun fontconfig, reread CJK data, or compare entire TTF buffers.
    let installed = egui::Id::unique("evorch.theme.fonts.installed");
    if ctx.data(|data| data.get_temp::<bool>(installed).unwrap_or(false)) {
        return;
    }
    static FONTS: OnceLock<FontDefinitions> = OnceLock::new();
    let fonts = FONTS.get_or_init(|| {
        let cjk = resolve_cjk_font();
        if cjk.is_some() {
            tracing::info!("installed system CJK font");
        } else {
            tracing::warn!(
                "no usable system Japanese font found. Install a Japanese language font or Noto Sans CJK."
            );
        }
        definitions(cjk)
    });
    ctx.set_fonts(fonts.clone());
    ctx.data_mut(|data| {
        data.insert_temp(installed, true);
        *data.get_temp_mut_or_default::<u64>(generation_id()) += 1;
    });
}

fn definitions(cjk: Option<FontData>) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        INTER_FONT_NAME.to_owned(),
        Arc::new(FontData::from_static(INTER)),
    );
    fonts.font_data.insert(
        ICON_FONT_NAME.to_owned(),
        Arc::new(egui_phosphor::Variant::Regular.font_data()),
    );
    fonts.font_data.insert(
        ICON_FILL_FONT_NAME.to_owned(),
        Arc::new(egui_phosphor::Variant::Fill.font_data()),
    );
    if let Some(data) = cjk {
        fonts
            .font_data
            .insert(CJK_FONT_NAME.to_owned(), Arc::new(data));
    }
    let has_cjk = fonts.font_data.contains_key(CJK_FONT_NAME);

    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    proportional.insert(0, INTER_FONT_NAME.to_owned());
    proportional.insert(1, ICON_FONT_NAME.to_owned());
    if has_cjk {
        proportional.insert(2, CJK_FONT_NAME.to_owned());
    }

    // Monospace keeps egui's Hack first so code columns stay aligned.
    let monospace = fonts.families.entry(FontFamily::Monospace).or_default();
    let after_primary = monospace.len().min(1);
    monospace.insert(after_primary, ICON_FONT_NAME.to_owned());
    if has_cjk {
        monospace.insert(after_primary + 1, CJK_FONT_NAME.to_owned());
    }

    // The filled set resolves icons first and falls back to the text stack.
    let mut filled = vec![ICON_FILL_FONT_NAME.to_owned()];
    filled.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(ICON_FILL_FONT_NAME.into()), filled);
    fonts
}

/// Validate the selected face with the same font reader egui uses.
/// Fontconfig can return a web font or a Latin fallback for a missing
/// language. Installing unsupported bytes makes egui panic at first paint.
fn japanese_face(bytes: Vec<u8>, index: u32) -> Option<FontData> {
    use skrifa::MetadataProvider;
    let face = skrifa::FontRef::from_index(&bytes, index).ok()?;
    let map = face.charmap();
    map.map('あ')?;
    map.map('日')?;
    let mut data = FontData::from_owned(bytes);
    data.index = index;
    Some(data)
}

#[cfg(windows)]
fn resolve_cjk_font() -> Option<FontData> {
    let dir = std::path::PathBuf::from(std::env::var_os("WINDIR")?).join("Fonts");
    [
        "YuGothR.ttc",
        "meiryo.ttc",
        "msgothic.ttc",
        "NotoSansCJK-Regular.ttc",
        "NotoSansJP-Regular.ttf",
    ]
    .iter()
    .find_map(|name| japanese_face(std::fs::read(dir.join(name)).ok()?, 0))
}

#[cfg(not(windows))]
fn resolve_cjk_font() -> Option<FontData> {
    let output = std::process::Command::new("fc-match")
        .args(["--sort", "--format=%{index}\t%{file}\n", FONT_QUERY])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // Keep startup I/O bounded even on systems with no CJK coverage.
    std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .take(4)
        .find_map(|line| {
            let (index, path) = line.split_once('\t')?;
            japanese_face(std::fs::read(path).ok()?, index.parse().ok()?)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: the fontconfig query that picks the system CJK font
    // Then: it asks for the sans family with Japanese language coverage, whatever fonts the host has
    #[test]
    fn the_cjk_lookup_asks_for_japanese_sans() {
        let mut parts = FONT_QUERY.split(':');
        assert_eq!(parts.next(), Some("sans"));
        assert!(parts.any(|property| property == "lang=ja"), "{FONT_QUERY}");
    }

    #[test]
    fn unsupported_or_unrelated_faces_are_never_installed_as_japanese() {
        assert!(japanese_face(b"wOF2".to_vec(), 0).is_none());
        assert!(japanese_face(INTER.to_vec(), 0).is_none());
        assert!(japanese_face(INTER.to_vec(), 42).is_none());
    }

    #[test]
    fn text_fonts_lead_and_cjk_falls_back() {
        // Given: a CJK font is available.
        let fonts = definitions(Some(FontData::from_static(INTER)));
        // Then: Inter/Hack keep Latin metrics, icons and CJK follow as fallbacks.
        let proportional = &fonts.families[&FontFamily::Proportional];
        assert_eq!(
            &proportional[..3],
            [INTER_FONT_NAME, ICON_FONT_NAME, CJK_FONT_NAME]
        );
        let monospace = &fonts.families[&FontFamily::Monospace];
        assert_eq!(monospace[0], "Hack");
        assert_eq!(&monospace[1..3], [ICON_FONT_NAME, CJK_FONT_NAME]);
        let filled = &fonts.families[&FontFamily::Name(ICON_FILL_FONT_NAME.into())];
        assert_eq!(filled[0], ICON_FILL_FONT_NAME);
    }

    #[test]
    fn missing_cjk_font_still_installs_text_and_icon_fonts() {
        let fonts = definitions(None);
        let proportional = &fonts.families[&FontFamily::Proportional];
        assert_eq!(&proportional[..2], [INTER_FONT_NAME, ICON_FONT_NAME]);
        assert!(!proportional.iter().any(|name| name == CJK_FONT_NAME));
    }
}
