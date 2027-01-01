use egui::style::{CodeVisuals, KineticScrollStyle, ScrollStyle, TableStyle};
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
    CatppuccinMocha,
}

impl ThemePreset {
    pub const ALL: [Self; 4] = [
        Self::Graphite,
        Self::HighContrast,
        Self::TokyoNight,
        Self::CatppuccinMocha,
    ];

    pub const fn palette(self) -> Palette {
        match self {
            Self::Graphite | Self::HighContrast => Palette::graphite(),
            Self::TokyoNight => Palette::tokyo_night(),
            Self::CatppuccinMocha => Palette::catppuccin_mocha(),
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
    // egui 0.38 moved the inline-code look into `Visuals::code`; this keeps the 0.36 one: a flat
    // background that reaches 1pt past the text on every side without taking layout room.
    visuals.code = CodeVisuals {
        bg_color: p.SURFACE_RAISED,
        stroke: Stroke::NONE,
        text_color: None,
        corner_radius: CornerRadius::ZERO,
        margin: Margin {
            left: 0,
            right: 0,
            top: 1,
            bottom: 1,
        },
    };
    visuals.text_edit_bg_color = Some(p.INPUT);
    visuals.selection.bg_fill = match preset {
        ThemePreset::Graphite => p.ACCENT,
        ThemePreset::HighContrast => HIGH_CONTRAST_SELECTION,
        ThemePreset::TokyoNight | ThemePreset::CatppuccinMocha => p.SELECTED_ROW,
    };
    // Also painted without the fill: the outline of a focused text field, a selected icon button.
    visuals.selection.stroke = Stroke::new(
        1.0,
        match preset {
            ThemePreset::Graphite | ThemePreset::HighContrast => p.ACCENT_FG,
            ThemePreset::TokyoNight | ThemePreset::CatppuccinMocha => p.ACCENT,
        },
    );
    visuals.hyperlink_color = p.LINK;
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
    // 0.38 stripes tables by default and pads their cells; 0.36 did neither (a table or grid that
    // wants stripes asks for them).
    visuals.grid.striped = false;
    visuals.table = TableStyle {
        striped: false,
        cell_margin: Margin::ZERO,
        ..TableStyle::default()
    };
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
    style.spacing.scroll = ScrollStyle {
        // 0.38 coasts after a drag and lets trackpad scrolling overshoot the edge; 0.36 did not.
        kinetic: KineticScrollStyle {
            decay_time: 0.0,
            rubber_band: false,
            ..KineticScrollStyle::default()
        },
        ..ScrollStyle::thin()
    };
    style
}

pub fn install(ctx: &egui::Context) {
    install_preset(ctx, ThemePreset::Graphite);
}

/// A text field as egui 0.36 drew it. egui 0.38 pads it like a button and keeps it as tall as one,
/// which makes every field taller and its text start further in, and pushes a form's last rows out
/// of view.
struct TextFieldStyle;

impl egui::theme::StyleProvider<egui::widget_style::TextEditStyle> for TextFieldStyle {
    fn style(
        &mut self,
        args: &egui::widget_style::StyleArgs<'_>,
    ) -> egui::widget_style::TextEditStyle {
        let mut style: egui::widget_style::TextEditStyle = egui::theme::DefaultStyle.style(args);
        let frame = &mut style.atom_layout.frame;
        frame.inner_margin = frame.inner_margin
            - egui::Margin::from(args.style.spacing.button_padding)
            + egui::Margin::symmetric(4, 2);
        style.atom_layout.min_size = egui::Vec2::ZERO;
        style
    }
}

/// egui's checkbox with a border that shows against the ground and the box's own fill. `BORDER`,
/// which every other widget keeps, is a decorative line and nearly the colour of both. A pressed or
/// focused checkbox keeps its accent border.
struct CheckboxBorderStyle;

impl egui::theme::StyleProvider<egui::widget_style::CheckboxStyle> for CheckboxBorderStyle {
    fn style(
        &mut self,
        args: &egui::widget_style::StyleArgs<'_>,
    ) -> egui::widget_style::CheckboxStyle {
        let mut style: egui::widget_style::CheckboxStyle = egui::theme::DefaultStyle.style(args);
        if args.state != egui::widget_style::WidgetState::Active {
            style.checkbox_frame.stroke.color = args.style.visuals.weak_text_color();
        }
        style
    }
}

pub fn install_preset(ctx: &egui::Context, preset: ThemePreset) {
    ctx.replace_widget_theme::<egui::widget_style::TextEditStyle>(TextFieldStyle);
    ctx.replace_widget_theme::<egui::widget_style::CheckboxStyle>(CheckboxBorderStyle);
    install_palette(preset.palette());
    ctx.set_theme(ThemePreference::Dark);
    ctx.set_style_of(Theme::Dark, style_for(preset));
    // A stray light preference should still render the dark design.
    ctx.set_style_of(Theme::Light, style_for(preset));
    super::fonts::install(ctx);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Given: the Graphite theme / When: a single-line text field is drawn / Then: it is as tall as its
    //       text plus the 2 points above and below that egui 0.36 gave it, not as tall as a button
    #[test]
    fn a_text_field_is_not_padded_like_a_button() {
        let measured = std::cell::Cell::new((0.0, 0.0));
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_accessibility_check(false)
            .build_ui(|ui| {
                install_preset(ui.ctx(), ThemePreset::Graphite);
                let mut text = String::from("local");
                let field = ui.add(egui::TextEdit::singleline(&mut text)).rect.height();
                measured.set((field, ui.text_style_height(&egui::TextStyle::Body)));
            });
        harness.run_steps(2);
        let (field, line) = measured.get();
        assert!(
            (field - (line + 4.0)).abs() < 1.0,
            "{field} for a line of {line}"
        );
        assert!(field < INTERACT_MIN_HEIGHT, "{field}");
    }

    // Given: every preset
    // Then: selected text reads at 4.5:1 on the selection fill; in Graphite and High Contrast its
    // colour also reads without the fill (a field's focus outline, a selected icon button), and
    // High Contrast keeps a highlight of its own that shows at 3:1 on every ground and semantic
    // surface
    #[test]
    fn selected_text_contrasts_with_the_selection_fill() {
        for preset in ThemePreset::ALL {
            let selection = visuals_for(preset).selection;
            let ratio = contrast_ratio(selection.stroke.color, selection.bg_fill);
            assert!(ratio >= 4.5, "{preset:?}: {ratio}");
        }
        let graphite = visuals_for(ThemePreset::Graphite).selection;
        let high_contrast = visuals_for(ThemePreset::HighContrast).selection;
        assert_ne!(high_contrast.bg_fill, graphite.bg_fill);
        let p = ThemePreset::HighContrast.palette();
        for (ground, fill) in grounds(&p).into_iter().chain(semantic_surfaces(&p)) {
            for (preset, selection) in [("Graphite", &graphite), ("High Contrast", &high_contrast)]
            {
                let ratio = contrast_ratio(selection.stroke.color, fill);
                assert!(
                    ratio >= 4.5,
                    "{preset} without the fill on {ground}: {ratio}"
                );
            }
            let ratio = contrast_ratio(high_contrast.bg_fill, fill);
            assert!(ratio >= 3.0, "High Contrast highlight on {ground}: {ratio}");
        }
    }

    // Given: every preset
    // Then: link text reaches WCAG AA (4.5:1) on every ground and semantic surface
    #[test]
    fn links_reach_aa_on_every_ground_in_every_preset() {
        for preset in ThemePreset::ALL {
            let p = preset.palette();
            let link = visuals_for(preset).hyperlink_color;
            for (ground, fill) in grounds(&p).into_iter().chain(semantic_surfaces(&p)) {
                let ratio = contrast_ratio(link, fill);
                assert!(ratio >= 4.5, "{preset:?} link on {ground}: {ratio}");
            }
        }
    }

    pub(crate) fn grounds(p: &Palette) -> [(&'static str, Color32); 8] {
        [
            ("CANVAS", p.CANVAS),
            ("SURFACE", p.SURFACE),
            ("SURFACE_RAISED", p.SURFACE_RAISED),
            ("OVERLAY", p.OVERLAY),
            ("INPUT", p.INPUT),
            ("HOVER_ROW", p.HOVER_ROW),
            ("ACTIVE_ROW", p.ACTIVE_ROW),
            ("SELECTED_ROW", p.SELECTED_ROW),
        ]
    }

    fn semantic_surfaces(p: &Palette) -> [(&'static str, Color32); 5] {
        [
            ("ERROR_SURFACE", p.ERROR_SURFACE),
            ("WARNING_SURFACE", p.WARNING_SURFACE),
            ("QUESTION_SURFACE", p.QUESTION_SURFACE),
            ("UNREAD_SURFACE", p.UNREAD_SURFACE),
            ("EXTERNAL_WORKING_SURFACE", p.EXTERNAL_WORKING_SURFACE),
        ]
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

    // Given: Catppuccin Mocha
    // Then: every text colour reaches WCAG AA (4.5:1) on every ground, and each foreground on
    // the surface or accent it is paired with
    #[test]
    fn catppuccin_mocha_text_reaches_aa_on_every_ground() {
        let p = Palette::catppuccin_mocha();
        let texts = [
            ("TEXT", p.TEXT),
            ("TEXT_MUTED", p.TEXT_MUTED),
            ("ACCENT", p.ACCENT),
            ("ERROR_FG", p.ERROR_FG),
            ("WARNING_FG", p.WARNING_FG),
            ("SUCCESS", p.SUCCESS),
            ("INFO", p.INFO),
            ("RUNNING", p.RUNNING),
            ("WAITING", p.WAITING),
            ("QUESTION_FG", p.QUESTION_FG),
            ("EXTERNAL_WORKING_FG", p.EXTERNAL_WORKING_FG),
            ("MERGED_FG", p.MERGED_FG),
        ];
        let grounds = [
            ("CANVAS", p.CANVAS),
            ("SURFACE", p.SURFACE),
            ("SURFACE_RAISED", p.SURFACE_RAISED),
            ("OVERLAY", p.OVERLAY),
            ("INPUT", p.INPUT),
            ("HOVER_ROW", p.HOVER_ROW),
            ("ACTIVE_ROW", p.ACTIVE_ROW),
            ("SELECTED_ROW", p.SELECTED_ROW),
        ];
        for (text, color) in texts {
            for (ground, fill) in grounds {
                let ratio = contrast_ratio(color, fill);
                assert!(ratio >= 4.5, "{text} on {ground}: {ratio}");
            }
        }
        for (pair, color, fill) in [
            ("accent", p.ACCENT_FG, p.ACCENT),
            ("sync band", p.ACCENT_FG, p.INFO),
            ("error", p.ERROR_FG, p.ERROR_SURFACE),
            ("warning", p.WARNING_FG, p.WARNING_SURFACE),
            ("question", p.QUESTION_FG, p.QUESTION_SURFACE),
            ("unread", p.UNREAD_FG, p.UNREAD_SURFACE),
            (
                "external",
                p.EXTERNAL_WORKING_FG,
                p.EXTERNAL_WORKING_SURFACE,
            ),
        ] {
            let ratio = contrast_ratio(color, fill);
            assert!(ratio >= 4.5, "{pair}: {ratio}");
        }
    }

    // Given: Tokyo Night
    // Then: muted, warning and error text reach WCAG AA (4.5:1) on every ground and semantic
    // surface
    #[test]
    fn tokyo_night_muted_warning_and_error_text_reach_aa_on_every_ground() {
        let p = Palette::tokyo_night();
        for (text, color) in [
            ("TEXT_MUTED", p.TEXT_MUTED),
            ("WARNING_FG", p.WARNING_FG),
            ("ERROR_FG", p.ERROR_FG),
        ] {
            for (ground, fill) in [
                ("CANVAS", p.CANVAS),
                ("SURFACE", p.SURFACE),
                ("SURFACE_RAISED", p.SURFACE_RAISED),
                ("OVERLAY", p.OVERLAY),
                ("INPUT", p.INPUT),
                ("HOVER_ROW", p.HOVER_ROW),
                ("ACTIVE_ROW", p.ACTIVE_ROW),
                ("SELECTED_ROW", p.SELECTED_ROW),
                ("ERROR_SURFACE", p.ERROR_SURFACE),
                ("WARNING_SURFACE", p.WARNING_SURFACE),
                ("QUESTION_SURFACE", p.QUESTION_SURFACE),
                ("UNREAD_SURFACE", p.UNREAD_SURFACE),
                ("EXTERNAL_WORKING_SURFACE", p.EXTERNAL_WORKING_SURFACE),
            ] {
                let ratio = contrast_ratio(color, fill);
                assert!(ratio >= 4.5, "{text} on {ground}: {ratio}");
            }
        }
        // The Features cards' "unavailable" chip: muted text on an 18% tint of itself.
        let chip = p.SURFACE.blend(p.TEXT_MUTED.gamma_multiply(0.18));
        let ratio = contrast_ratio(p.TEXT_MUTED, chip);
        assert!(ratio >= 4.5, "TEXT_MUTED on its own tint: {ratio}");
    }

    // Given: every preset, and an unchecked checkbox and an unselected radio button at rest, hovered
    // and focused, and an empty task-list box in Markdown, which has no such states
    // Then: the border painted reaches 3:1 (WCAG non-text contrast) on the control's own fill and
    // on every ground it can stand on
    #[test]
    fn an_empty_checkbox_radio_and_task_box_border_reaches_three_to_one_in_every_preset() {
        let every_state = ["at rest", "hovered", "focused"];
        for preset in ThemePreset::ALL {
            border_reaches_three_to_one(preset, "checkbox", &every_state, |ui| {
                ui.checkbox(&mut false, "Empty");
            });
            border_reaches_three_to_one(preset, "radio button", &every_state, |ui| {
                ui.add(crate::theme::widgets::radio(false, "Empty"));
            });
            border_reaches_three_to_one(preset, "task-list box", &["at rest"], |ui| {
                crate::panes::markdown_render::render_markdown(ui, "- [ ] Empty", "task");
            });
        }
    }

    fn border_reaches_three_to_one(
        preset: ThemePreset,
        control: &str,
        states: &[&str],
        draw: fn(&mut egui::Ui),
    ) {
        use egui_kittest::kittest::Queryable as _;
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .build_ui(move |ui| {
                install_preset(ui.ctx(), preset);
                draw(ui);
            });
        let p = preset.palette();
        for state in states {
            match *state {
                "hovered" => harness.get_by_label("Empty").hover(),
                "focused" => harness.get_by_label("Empty").focus(),
                _ => {}
            }
            harness.run_steps(3);
            let bordered: Vec<_> = harness
                .output()
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(rect) if !rect.stroke.is_empty() => {
                        Some((rect.stroke.color, rect.fill))
                    }
                    egui::Shape::Circle(circle) if !circle.stroke.is_empty() => {
                        Some((circle.stroke.color, circle.fill))
                    }
                    _ => None,
                })
                .collect();
            let [(border, own_fill)] = bordered[..] else {
                panic!("{preset:?} {control} {state}: one border, not {bordered:?}");
            };
            for (ground, fill) in [
                ("its fill", own_fill),
                ("CANVAS", p.CANVAS),
                ("SURFACE", p.SURFACE),
                ("SURFACE_RAISED", p.SURFACE_RAISED),
                ("OVERLAY", p.OVERLAY),
                ("INPUT", p.INPUT),
                ("HOVER_ROW", p.HOVER_ROW),
                ("ACTIVE_ROW", p.ACTIVE_ROW),
                ("SELECTED_ROW", p.SELECTED_ROW),
            ] {
                let ratio = contrast_ratio(border, fill);
                assert!(
                    ratio >= 3.0,
                    "{preset:?} {control} {state} on {ground}: {ratio}"
                );
            }
        }
    }

    /// The contrast of the text that contains `label` with what is painted under it, over
    /// `ground`. Panics when the text is not drawn.
    pub(crate) fn drawn_contrast(
        harness: &egui_kittest::Harness<'_>,
        label: &str,
        ground: Color32,
    ) -> f32 {
        let (color, under) = drawn_colors(harness, label, ground);
        contrast_ratio(color, under)
    }

    /// The colour of the text that contains `label`, and the colour under its centre: `ground`
    /// with every fill painted there before the text blended over it.
    pub(crate) fn drawn_colors(
        harness: &egui_kittest::Harness<'_>,
        label: &str,
        ground: Color32,
    ) -> (Color32, Color32) {
        let shapes = &harness.output().shapes;
        let (at, text) = shapes
            .iter()
            .enumerate()
            .find_map(|(at, clipped)| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text().contains(label) => Some((at, text)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label:?} is not drawn"));
        let own = text.galley.job.sections[0].format.color;
        let color = text
            .override_text_color
            .unwrap_or(if own == Color32::PLACEHOLDER {
                text.fallback_color
            } else {
                own
            });
        let center = text.visual_bounding_rect().center();
        let under = shapes[..at]
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) if rect.rect.contains(center) => Some(rect.fill),
                _ => None,
            })
            .fold(ground, Color32::blend);
        (color, under)
    }

    pub(crate) fn contrast_ratio(foreground: Color32, background: Color32) -> f32 {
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
    // Body text is held to 4.5:1. The 3:1 used for muted text is a floor that
    // detects a regression of the current colours, not WCAG AA for body text.
    #[test]
    fn every_preset_keeps_its_text_readable_on_the_fills_it_is_drawn_over() {
        for preset in ThemePreset::ALL {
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
            for (what, color, least) in [
                ("hyperlink", v.hyperlink_color, 4.5),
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
