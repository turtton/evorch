use egui::style::ScrollStyle;
use egui::{
    Color32, CornerRadius, FontFamily, FontId, Margin, Stroke, Style, TextStyle, Theme,
    ThemePreference, Visuals,
};

use super::tokens::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreset {
    Graphite,
    HighContrast,
    TokyoNight,
}

impl ThemePreset {
    pub const fn palette(self) -> Palette {
        match self {
            Self::Graphite | Self::HighContrast => Palette::graphite(),
            Self::TokyoNight => Palette::tokyo_night(),
        }
    }
}

pub fn visuals() -> Visuals {
    visuals_for(ThemePreset::Graphite)
}

pub fn visuals_for(preset: ThemePreset) -> Visuals {
    let p = preset.palette();
    let mut visuals = Visuals::dark();
    visuals.dark_mode = true;
    visuals.panel_fill = p.CANVAS;
    visuals.window_fill = p.OVERLAY;
    visuals.window_stroke = Stroke::new(1.0, p.BORDER);
    visuals.window_corner_radius = CornerRadius::same(R_LG);
    visuals.menu_corner_radius = CornerRadius::same(R_MD);
    visuals.extreme_bg_color = p.INPUT;
    visuals.faint_bg_color = p.SURFACE;
    visuals.code_bg_color = p.SURFACE_RAISED;
    visuals.text_edit_bg_color = Some(p.INPUT);
    visuals.selection.bg_fill = match preset {
        ThemePreset::Graphite => p.ACCENT,
        ThemePreset::HighContrast => p.WARNING_FG,
        ThemePreset::TokyoNight => p.SELECTED_ROW,
    };
    visuals.selection.stroke = Stroke::new(
        1.0,
        match preset {
            ThemePreset::Graphite => p.ACCENT_FG,
            ThemePreset::HighContrast | ThemePreset::TokyoNight => p.ACCENT,
        },
    );
    visuals.hyperlink_color = p.ACCENT;
    visuals.error_fg_color = p.ERROR_FG;
    visuals.warn_fg_color = p.WARNING_FG;
    visuals.weak_text_color = Some(p.TEXT_MUTED);

    visuals.widgets.noninteractive.bg_fill = p.SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = p.SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.TEXT_MUTED);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(R_SM);

    visuals.widgets.inactive.weak_bg_fill = p.SURFACE_RAISED;
    visuals.widgets.inactive.bg_fill = p.SURFACE_RAISED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, p.BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, p.TEXT);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(R_SM);

    visuals.widgets.hovered.bg_fill = p.HOVER_ROW;
    visuals.widgets.hovered.weak_bg_fill = p.HOVER_ROW;
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, p.TEXT);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, p.BORDER);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(R_SM);

    visuals.widgets.active.bg_fill = p.ACTIVE_ROW;
    visuals.widgets.active.weak_bg_fill = p.ACTIVE_ROW;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, p.TEXT);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, p.ACCENT);
    visuals.widgets.active.corner_radius = CornerRadius::same(R_SM);

    visuals.widgets.open = visuals.widgets.active;
    visuals.button_frame = true;
    visuals.striped = false;
    visuals.window_shadow = egui::Shadow {
        offset: [0, 2],
        blur: 8,
        spread: 0,
        color: Color32::from_black_alpha(160),
    };
    visuals.popup_shadow = visuals.window_shadow;
    visuals
}

pub fn style() -> Style {
    style_for(ThemePreset::Graphite)
}

pub fn style_for(preset: ThemePreset) -> Style {
    let mut style = Style {
        visuals: visuals_for(preset),
        ..Default::default()
    };
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(FONT_SMALL, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Body,
        FontId::new(FONT_BODY, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(FONT_BODY, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(FONT_H1, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(FONT_MONO, FontFamily::Monospace),
    );
    style.text_styles.insert(
        text_style_h2(),
        FontId::new(FONT_H2, FontFamily::Proportional),
    );
    style.text_styles.insert(
        text_style_h3(),
        FontId::new(FONT_H3, FontFamily::Proportional),
    );
    style.text_styles.insert(
        text_style_h4(),
        FontId::new(FONT_H4, FontFamily::Proportional),
    );
    style.text_styles.insert(
        text_style_badge(),
        FontId::new(FONT_BADGE, FontFamily::Proportional),
    );

    style.spacing.item_spacing = egui::vec2(SP_2, SP_1);
    style.spacing.button_padding = egui::vec2(SP_2, SP_1);
    style.spacing.menu_margin = Margin::same(SP_2 as i8);
    style.spacing.window_margin = Margin::same(SP_2 as i8);
    style.spacing.indent = SP_4;
    style.spacing.interact_size = egui::vec2(INTERACT_MIN_WIDTH, INTERACT_MIN_HEIGHT);
    style.spacing.text_edit_width = 280.0;
    style.spacing.scroll = ScrollStyle::thin();
    style
}

pub fn install(ctx: &egui::Context) {
    install_preset(ctx, ThemePreset::Graphite);
}

pub fn install_preset(ctx: &egui::Context, preset: ThemePreset) {
    install_palette(preset.palette());
    ctx.set_theme(ThemePreference::Dark);
    ctx.set_style_of(Theme::Dark, style_for(preset));
    // A stray light preference should still render the dark design.
    ctx.set_style_of(Theme::Light, style_for(preset));
    super::fonts::install(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: the presets whose selection draws text over the selection fill
    // Then: that text reads at 4.5:1; High Contrast keeps its accent-coloured selection text
    // (its own contrast is a known colour issue outside this check)
    #[test]
    fn selected_text_contrasts_with_the_selection_fill() {
        for preset in [ThemePreset::Graphite, ThemePreset::TokyoNight] {
            let visuals = visuals_for(preset);
            assert!(
                contrast_ratio(visuals.selection.stroke.color, visuals.selection.bg_fill) >= 4.5,
                "{preset:?}"
            );
        }
        assert_eq!(
            visuals_for(ThemePreset::Graphite).selection.stroke.color,
            Palette::graphite().ACCENT_FG
        );
        assert_eq!(
            visuals_for(ThemePreset::HighContrast)
                .selection
                .stroke
                .color,
            Palette::graphite().ACCENT
        );
    }

    // Given: Tokyo Night and Graphite
    // Then: the surfaces a person sees first (canvas, windows, inputs, rows, buttons, links and
    // the active outline) are Tokyo Night's own, so a preset cannot fall back to Graphite's look
    #[test]
    fn tokyo_night_shows_its_own_surfaces_not_graphites() {
        let night = visuals_for(ThemePreset::TokyoNight);
        let graphite = visuals_for(ThemePreset::Graphite);
        for (what, tokyo, other) in [
            ("canvas", night.panel_fill, graphite.panel_fill),
            ("window", night.window_fill, graphite.window_fill),
            ("input", night.extreme_bg_color, graphite.extreme_bg_color),
            ("row", night.faint_bg_color, graphite.faint_bg_color),
            (
                "selection",
                night.selection.bg_fill,
                graphite.selection.bg_fill,
            ),
            ("link", night.hyperlink_color, graphite.hyperlink_color),
            (
                "button",
                night.widgets.inactive.bg_fill,
                graphite.widgets.inactive.bg_fill,
            ),
            (
                "hovered button",
                night.widgets.hovered.bg_fill,
                graphite.widgets.hovered.bg_fill,
            ),
            (
                "active outline",
                night.widgets.active.bg_stroke.color,
                graphite.widgets.active.bg_stroke.color,
            ),
        ] {
            assert_ne!(tokyo, other, "{what}");
        }
    }

    fn contrast_ratio(foreground: Color32, background: Color32) -> f32 {
        fn luminance(color: Color32) -> f32 {
            fn linearize(channel: u8) -> f32 {
                let channel = f32::from(channel) / 255.0;
                if channel <= 0.04045 {
                    channel / 12.92
                } else {
                    ((channel + 0.055) / 1.055).powf(2.4)
                }
            }

            0.2126 * linearize(color.r())
                + 0.7152 * linearize(color.g())
                + 0.0722 * linearize(color.b())
        }

        let foreground = luminance(foreground);
        let background = luminance(background);
        (foreground.max(background) + 0.05) / (foreground.min(background) + 0.05)
    }

    // Given: every preset, built without installing any process-global palette
    // When: its visuals are read the way egui draws widgets, text, links and selections
    // Then: each text colour stays readable on the fills it is drawn over (a button's fill and
    // weak fill, a static label's panel), and the full style carries those same visuals.
    // Body text is held to 4.5:1. The 3:1 used for muted text and for Graphite's link is a
    // floor that detects a regression of the current colours, not WCAG AA for body text.
    #[test]
    fn every_preset_keeps_its_text_readable_on_the_fills_it_is_drawn_over() {
        for preset in [
            ThemePreset::Graphite,
            ThemePreset::HighContrast,
            ThemePreset::TokyoNight,
        ] {
            let v = visuals_for(preset);
            assert!(v.dark_mode, "{preset:?}");
            let widgets = [
                ("noninteractive", v.widgets.noninteractive),
                ("inactive", v.widgets.inactive),
                ("hovered", v.widgets.hovered),
                ("active", v.widgets.active),
                ("open", v.widgets.open),
            ];
            for (state, widget) in widgets {
                let least = if state == "noninteractive" { 3.0 } else { 4.5 };
                for (fill_name, fill) in
                    [("fill", widget.bg_fill), ("weak fill", widget.weak_bg_fill)]
                {
                    assert!(
                        contrast_ratio(widget.fg_stroke.color, fill) >= least,
                        "{preset:?} {state} text on its {fill_name}"
                    );
                }
            }
            let link_least = if preset == ThemePreset::TokyoNight {
                4.5
            } else {
                3.0
            };
            for (what, color, least) in [
                ("hyperlink", v.hyperlink_color, link_least),
                ("error", v.error_fg_color, 4.5),
                ("warning", v.warn_fg_color, 4.5),
                (
                    "weak text",
                    v.weak_text_color.expect("weak text colour"),
                    3.0,
                ),
                (
                    "static label",
                    v.widgets.noninteractive.fg_stroke.color,
                    3.0,
                ),
            ] {
                assert!(
                    contrast_ratio(color, v.panel_fill) >= least,
                    "{preset:?} {what} on the panel"
                );
            }
            assert_eq!(style_for(preset).visuals, v, "{preset:?}");
        }
    }
}
