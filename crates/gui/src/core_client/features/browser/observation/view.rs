//! What the observation shows. Observation only: the run list, the tab list and
//! the activity are labels; nothing here changes the page or the agent's tab.
use workbench_protocol::namespaces::browser::observation::{
    ObservationActivity, ObservationScope, ObservationSnapshot, ObservationTarget,
};

use super::{ObservationFeature, Runs, Shown, pixels::one_line};
use crate::theme::text::{medium, muted};
use crate::theme::tokens::palette;
use crate::theme::widgets::reason_label;

/// The newest activity lines laid over the picture, as the previous pane did.
const OVERLAY_LINES: usize = 6;

pub(super) enum Click {
    View(ObservationTarget),
    /// Read the list of runs again, from nothing on screen to the answer. A hold stays.
    RetryList,
    /// Watch the run again after a refusal or an end the page does not recover from.
    RetryObservation,
}

/// What is on screen for the run being watched: the live watch, or the still
/// picture it left.
struct Current<'a> {
    snapshot: Option<&'a ObservationSnapshot>,
    shown: Option<&'a Shown>,
    live: bool,
    note: Option<&'a str>,
}

impl ObservationFeature {
    fn current(&self) -> Option<Current<'_>> {
        let run = &self.target.as_ref()?.run;
        let stopped = self.stopped.iter().find(|s| s.scope.run == *run);
        if let Some(live) = self.live.as_ref().filter(|l| l.scope.run == *run) {
            return Some(match (&live.shown, stopped) {
                (None, Some(stopped)) => Current {
                    snapshot: stopped.snapshot.as_ref(),
                    shown: Some(&stopped.shown),
                    live: true,
                    note: None,
                },
                _ => Current {
                    snapshot: live.snapshot.as_ref(),
                    shown: live.shown.as_ref(),
                    live: true,
                    note: None,
                },
            });
        }
        Some(Current {
            snapshot: stopped.and_then(|s| s.snapshot.as_ref()),
            shown: stopped.map(|s| &s.shown),
            live: false,
            note: stopped.and_then(|s| s.note.as_deref()),
        })
    }

    pub(super) fn apply(&mut self, click: Click) {
        match click {
            Click::View(target) => self.choose(target, false),
            Click::RetryList => self.relist = true,
            Click::RetryObservation => {
                self.hold = None;
                self.reset_cross();
                self.relist = true;
            }
        }
    }

    pub(super) fn draw(&self, ui: &mut egui::Ui) -> Option<Click> {
        let mut click = None;
        ui.label(medium("Agent browser"));
        let selected = self.target.as_ref().map(|t| &t.run);
        match &self.runs {
            Runs::Unknown | Runs::Loading => {
                ui.label(muted("Looking for agent pages..."));
            }
            Runs::Failed(message) => {
                reason_label(ui, palette().ERROR_FG, one_line(message));
                if ui.button("Retry list").clicked() {
                    click = Some(Click::RetryList);
                }
            }
            Runs::Loaded(scopes) => {
                if scopes.is_empty() && self.stopped.is_empty() {
                    ui.label(muted(
                        "No agent page is open in this conversation. A page appears here when an agent uses the browser tools.",
                    ));
                }
                ui.horizontal_wrapped(|ui| {
                    for scope in scopes {
                        self.run_label(ui, scope, selected, false, &mut click);
                    }
                    for stopped in &self.stopped {
                        let here = self
                            .lead
                            .as_ref()
                            .is_none_or(|lead| *lead == stopped.scope.thread);
                        if here && !scopes.iter().any(|s| s.run == stopped.scope.run) {
                            self.run_label(ui, &stopped.scope, selected, true, &mut click);
                        }
                    }
                });
            }
        }
        // A period read that failed leaves the runs found before on screen.
        if let Some(message) = &self.list_error {
            reason_label(ui, palette().ERROR_FG, one_line(message));
            if ui.button("Retry list").clicked() {
                click = Some(Click::RetryList);
            }
        }
        let current = self.current();
        if let Some(hold) = &self.hold
            && current
                .as_ref()
                .is_none_or(|c| c.note != Some(hold.message.as_str()))
        {
            reason_label(ui, palette().ERROR_FG, one_line(&hold.message));
        }
        if self.hold.is_some() && ui.button("Retry observation").clicked() {
            click = Some(Click::RetryObservation);
        }
        if let Some(current) = current {
            self.draw_current(ui, &current);
        }
        click
    }

    fn run_label(
        &self,
        ui: &mut egui::Ui,
        scope: &ObservationScope,
        selected: Option<&workbench_protocol::ids::RunId>,
        stopped: bool,
        click: &mut Option<Click>,
    ) {
        let name = one_line(scope.run.as_str());
        let text = if stopped {
            format!("{name} (stopped)")
        } else {
            name
        };
        let on = selected == Some(&scope.run);
        let tab = ui.scope(|ui| {
            crate::theme::widgets::readable_selection(ui);
            ui.selectable_label(on, text)
        });
        if tab.inner.clicked() && !on {
            *click = Some(Click::View(ObservationTarget {
                project: scope.project.clone(),
                thread: scope.thread.clone(),
                run: scope.run.clone(),
            }));
        }
    }

    fn draw_current(&self, ui: &mut egui::Ui, current: &Current<'_>) {
        let snapshot = current.snapshot;
        let shown_tab = current.shown.map(|s| &s.tab);
        let active = shown_tab.or_else(|| snapshot.and_then(|s| s.active_tab.as_ref()));
        if let Some(snapshot) = snapshot {
            if let Some(tab) = snapshot.tabs.iter().find(|t| Some(&t.id) == active) {
                ui.label(muted(format!(
                    "Showing the active tab {} ({})",
                    one_line(&tab.title),
                    one_line(&tab.url)
                )));
            }
            if snapshot.tabs.len() > 1 {
                for tab in &snapshot.tabs {
                    let mark = if Some(&tab.id) == active { "> " } else { "  " };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "{mark}{} {}",
                                one_line(&tab.title),
                                one_line(&tab.url)
                            ))
                            .weak(),
                        )
                        .truncate(),
                    );
                }
            }
        }
        if let Some(note) = current.note {
            ui.label(muted(one_line(note)));
        }
        let activity = snapshot.map_or(&[][..], |s| s.activity.as_slice());
        let recent = &activity[activity.len().saturating_sub(OVERLAY_LINES)..];
        match current.shown.and_then(|s| s.picture.texture()) {
            Some(texture) => {
                let image = ui.add(
                    egui::Image::new(texture)
                        .max_size(ui.available_size())
                        .maintain_aspect_ratio(true),
                );
                if !recent.is_empty() {
                    overlay(ui, image.rect, recent);
                }
            }
            None => {
                if current.live {
                    ui.label(muted("Waiting for the first frame of this page..."));
                }
                // No picture, so no dark overlay: the lines sit on the pane's own background.
                activity_lines(ui, recent, palette().TEXT);
            }
        }
    }
}

fn overlay(ui: &mut egui::Ui, image: egui::Rect, recent: &[ObservationActivity]) {
    let height = (recent.len() as f32 * 18.0 + 12.0).min(image.height());
    let area = egui::Rect::from_min_max(
        egui::pos2(image.left(), image.bottom() - height),
        image.right_bottom(),
    );
    ui.painter()
        .rect_filled(area, 0.0, egui::Color32::from_black_alpha(170));
    // The one fixed pair: the page picture is arbitrary, so the dark scrim and white text are
    // chosen against each other and not against the theme.
    ui.scope_builder(egui::UiBuilder::new().max_rect(area.shrink(6.0)), |ui| {
        activity_lines(ui, recent, egui::Color32::WHITE);
    });
}

pub(super) fn activity_text(entry: &ObservationActivity) -> (String, bool) {
    match entry {
        ObservationActivity::Action { label, error: None } => (one_line(label), false),
        ObservationActivity::Action {
            label,
            error: Some(error),
        } => (
            format!("{} failed: {}", one_line(label), one_line(error)),
            true,
        ),
        ObservationActivity::Blocked(request) => (format!("blocked {}", one_line(request)), true),
        ObservationActivity::Dialog(dialog) => (format!("dialog {}", one_line(dialog)), false),
    }
}

/// The activity lines in `normal`; a failed or blocked line is the theme's error colour.
fn activity_lines(ui: &mut egui::Ui, recent: &[ObservationActivity], normal: egui::Color32) {
    for entry in recent {
        let (text, failed) = activity_text(entry);
        let color = if failed {
            ui.visuals().error_fg_color
        } else {
            normal
        };
        ui.add(egui::Label::new(egui::RichText::new(text).color(color).monospace()).truncate());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{
        style::{ThemePreset, install_preset, visuals_for},
        tokens::install_palette,
    };
    use egui_kittest::Harness;

    fn activity() -> Vec<ObservationActivity> {
        vec![
            ObservationActivity::Action {
                label: "click ok".into(),
                error: None,
            },
            ObservationActivity::Action {
                label: "type name".into(),
                error: Some("no such field".into()),
            },
            ObservationActivity::Blocked("https://blocked.example".into()),
        ]
    }

    /// The colour each line was painted in, keyed by its text.
    fn painted(harness: &Harness<'_>) -> Vec<(String, egui::Color32)> {
        harness
            .output()
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((
                    text.galley.text().to_string(),
                    text.galley.job.sections[0].format.color,
                )),
                _ => None,
            })
            .collect()
    }

    fn colour_of(painted: &[(String, egui::Color32)], line: &str) -> egui::Color32 {
        painted
            .iter()
            .find(|(text, _)| text == line)
            .unwrap_or_else(|| panic!("{line:?} was not painted: {painted:?}"))
            .1
    }

    // Given: every preset and a picture-less pane with activity / When: it is drawn
    // Then: a normal line is the preset's `TEXT`, which reads on its background, and a failed or
    // blocked line is its error colour.
    #[test]
    fn without_a_picture_a_normal_line_is_the_theme_text_in_every_preset() {
        for preset in [
            ThemePreset::Graphite,
            ThemePreset::HighContrast,
            ThemePreset::TokyoNight,
        ] {
            let (palette, visuals) = (preset.palette(), visuals_for(preset));
            install_palette(palette);
            let lines = activity();
            let mut harness = Harness::new_ui(move |ui| {
                install_preset(ui.ctx(), preset);
                activity_lines(ui, &lines, palette.TEXT);
            });
            harness.run();
            let painted = painted(&harness);
            assert_eq!(colour_of(&painted, "click ok"), palette.TEXT, "{preset:?}");
            for failed in [
                "type name failed: no such field",
                "blocked https://blocked.example",
            ] {
                assert_eq!(colour_of(&painted, failed), visuals.error_fg_color);
            }
        }
    }

    // Given: a picture's overlay in every preset / When: it is drawn
    // Then: the normal line stays white on the dark scrim whatever the theme, and failures keep
    // the error colour.
    #[test]
    fn over_a_picture_a_normal_line_stays_white_in_every_preset() {
        for preset in [
            ThemePreset::Graphite,
            ThemePreset::HighContrast,
            ThemePreset::TokyoNight,
        ] {
            let visuals = visuals_for(preset);
            install_palette(preset.palette());
            let lines = activity();
            let mut harness = Harness::new_ui(move |ui| {
                install_preset(ui.ctx(), preset);
                let image =
                    egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(300.0, 200.0));
                overlay(ui, image, &lines);
            });
            harness.run();
            let painted = painted(&harness);
            assert_eq!(
                colour_of(&painted, "click ok"),
                egui::Color32::WHITE,
                "{preset:?}"
            );
            assert_eq!(
                colour_of(&painted, "type name failed: no such field"),
                visuals.error_fg_color
            );
        }
    }
}
