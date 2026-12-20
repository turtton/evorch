//! The Update tab of the Core dialog.
//!
//! The states and their wording are those of the approved mock (U1 to U15).
#[cfg(unix)]
use super::preset_form::{self, FormEvent, PresetForm};
use super::{
    Choice, Counts, FlowView, Line, Prepared, StepState, Tone, UpdateAction, UpdateState, View,
    install,
};
use crate::core_client::connection::Action;
use crate::theme::{
    icons,
    text::{medium, muted},
    tokens::palette,
    widgets::{ghost, primary_button, spinner_with, surface_frame},
};
use egui::{Color32, RichText};

/// What the tab needs to know of the window besides the update itself.
#[derive(Clone, Copy)]
pub struct Env {
    pub connected: bool,
    pub syncing: bool,
    pub stop_started: bool,
    /// The core offers safe restart (and so the update facade).
    pub available: bool,
    pub projection: u64,
}

fn send(tx: &tokio::sync::mpsc::Sender<Action>, action: UpdateAction) {
    let _ = tx.try_send(Action::Update(action));
}

fn tone_color(tone: Tone) -> Color32 {
    let p = palette();
    match tone {
        Tone::Info => p.INFO,
        Tone::Ok => p.SUCCESS,
        Tone::Warn => p.WARNING_FG,
        Tone::Error => p.ERROR_FG,
        Tone::Spin => p.RUNNING,
    }
}

fn line(ui: &mut egui::Ui, line: &Line) {
    ui.horizontal_wrapped(|ui| {
        let color = tone_color(line.tone);
        match line.tone {
            Tone::Spin => {
                spinner_with(ui, 14.0, Some(color));
            }
            Tone::Ok => {
                ui.label(RichText::new(icons::CHECK).color(color));
            }
            Tone::Error => {
                ui.label(RichText::new(icons::X).color(color));
            }
            Tone::Warn => {
                ui.label(RichText::new(icons::WARNING).color(color));
            }
            Tone::Info => {
                ui.label(RichText::new(icons::INFO).color(color));
            }
        }
        ui.vertical(|ui| {
            // Only the failure tones are coloured: an information line keeps the text colour.
            if line.tone == Tone::Info {
                ui.label(&line.text);
            } else {
                ui.colored_label(color, &line.text);
            }
            if let Some(sub) = &line.sub {
                ui.label(muted(sub));
            }
        });
    });
}

fn glyph(ui: &mut egui::Ui, state: StepState) {
    let p = palette();
    match state {
        StepState::Done => {
            ui.label(RichText::new(icons::CHECK).color(p.SUCCESS))
                .on_hover_text("Done");
        }
        StepState::Running => {
            spinner_with(ui, 14.0, Some(p.RUNNING));
        }
        StepState::Failed => {
            ui.label(RichText::new(icons::X).color(p.ERROR_FG))
                .on_hover_text("Failed");
        }
        StepState::Warn => {
            ui.label(RichText::new(icons::WARNING).color(p.WARNING_FG))
                .on_hover_text("Stopped");
        }
        StepState::Pending => {
            ui.label(RichText::new(icons::CIRCLE).color(p.TEXT_MUTED))
                .on_hover_text("Not started");
        }
    }
}

const STEP_NAMES: [&str; 3] = ["Stop core", "Start new core", "Open new window"];

fn steps(ui: &mut egui::Ui, flow: &FlowView) {
    for (index, name) in STEP_NAMES.iter().enumerate() {
        ui.horizontal(|ui| {
            glyph(ui, flow.steps[index]);
            if flow.steps[index] == StepState::Pending {
                ui.label(muted(*name));
            } else {
                ui.label(*name);
            }
            if let Some(sub) = &flow.subs[index] {
                ui.label(muted(sub));
            }
        });
    }
}

fn current_row(ui: &mut egui::Ui, prepared_current: &str) {
    ui.horizontal(|ui| {
        ui.label(muted("Current"));
        ui.label(RichText::new(prepared_current).monospace());
    });
}

fn minutes(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn ready_head(ui: &mut egui::Ui, prepared: &Prepared) {
    line(ui, &Line::new(Tone::Ok, "New build ready"));
    egui::Grid::new("update-builds")
        .num_columns(2)
        .show(ui, |ui| {
            ui.label(muted("Current"));
            ui.label(RichText::new(&prepared.current).monospace());
            ui.end_row();
            ui.label(muted("New"));
            ui.label(RichText::new(&prepared.new_name).monospace())
                .on_hover_text(prepared.root.display().to_string());
            ui.end_row();
            if let Some(upgrade) = &prepared.schema_upgrade {
                ui.label(muted("Database"));
                let p = palette();
                ui.label(
                    RichText::new(format!(
                        "{} upgrade v{} → v{}",
                        icons::DATABASE,
                        upgrade.from,
                        upgrade.to
                    ))
                    .color(p.WARNING_FG)
                    .background_color(p.WARNING_SURFACE),
                );
                ui.end_row();
            }
        });
}

fn count_text(counts: &Counts) -> String {
    let shell = match counts.shell_jobs {
        0 => String::new(),
        1 => " · 1 shell job".to_owned(),
        jobs => format!(" · {jobs} shell jobs"),
    };
    format!(
        "{} {} working{shell} · {} waiting for you",
        counts.working,
        if counts.working == 1 { "run" } else { "runs" },
        counts.waiting
    )
}

/// Why Build is not available, or `None`.
fn disabled_reason(env: &Env, state: &UpdateState) -> Option<&'static str> {
    if !cfg!(any(target_os = "linux", windows)) {
        Some("Update requires Linux or Windows.")
    } else if !env.connected {
        Some("Connect to the core to use Update.")
    } else if env.syncing {
        Some("Syncing… Try again when it finishes.")
    } else if env.stop_started {
        Some("A stop was already sent on this connection.")
    } else if !env.available || state.unavailable {
        Some("This core does not offer Update.")
    } else {
        None
    }
}

fn note(ui: &mut egui::Ui) {
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        let hint = if cfg!(windows) {
            "To use this build next time, open the new installation or update your shortcut."
        } else {
            "One-time switch. To keep it, update your profile or system config."
        };
        ui.label(muted(format!("{} {hint}", icons::INFO)));
    });
}

/// What the tab offers while there is no update target: the preset form for a Nix build, and
/// for any other installation what Update needs.
#[cfg(unix)]
fn no_target(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    tx: &tokio::sync::mpsc::Sender<Action>,
    installation: install::Installation,
) {
    if show_add_form(ui, state, tx) {
        return;
    }
    if preset_form::no_target(ui, installation) {
        state.add_form = Some(PresetForm::new(install::installed_nix()));
    }
}

#[cfg(unix)]
fn show_add_form(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    tx: &tokio::sync::mpsc::Sender<Action>,
) -> bool {
    let Some(form) = &mut state.add_form else {
        return false;
    };
    let (serial, saving) = (state.serial, state.add_saving);
    match form.show(ui, saving) {
        Some(FormEvent::Add(input)) => {
            state.add_saving = true;
            send(tx, UpdateAction::AddTarget { serial, input });
        }
        Some(FormEvent::Cancel) => state.add_form = None,
        None => {}
    }
    true
}

#[cfg(unix)]
fn add_target(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    tx: &tokio::sync::mpsc::Sender<Action>,
    installation: install::Installation,
) {
    if show_add_form(ui, state, tx) {
        return;
    }
    if preset_form::add_target_button(ui, installation) {
        state.add_form = Some(PresetForm::new(install::installed_nix()));
    }
}

fn idle(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    env: &Env,
    tx: &tokio::sync::mpsc::Sender<Action>,
    building: bool,
    installation: install::Installation,
) {
    current_row(ui, &super::current_name());
    if let Some(notice) = &mut state.notice {
        notice.show_line(ui);
    }
    if let Some(error) = &state.error {
        line(ui, &Line::new(Tone::Error, error.clone()));
        line(ui, &Line::new(Tone::Ok, "The core was not stopped."));
    }
    let reason = disabled_reason(env, state);
    if reason.is_none() && state.targets.as_ref().is_some_and(|t| t.ids.is_empty()) {
        #[cfg(unix)]
        no_target(ui, state, tx, installation);
        #[cfg(windows)]
        {
            let _ = installation;
            crate::theme::widgets::empty_state(
                ui,
                "No update target",
                "Add a trusted update command and both executable paths to [core.restart.targets] in your user config.toml.",
                None,
            );
        }
        note(ui);
        return;
    }
    let targets = state.targets.clone();
    let mut chosen = None;
    ui.add_enabled_ui(!building && reason.is_none(), |ui| {
        ui.horizontal(|ui| {
            let selected = state.selected.clone().unwrap_or_default();
            egui::ComboBox::from_label("Update target")
                .width(240.0)
                .selected_text(selected.clone())
                .show_ui(ui, |ui| {
                    for id in targets.iter().flat_map(|t| t.ids.iter()) {
                        if ui.selectable_label(*id == selected, id).clicked() {
                            chosen = Some(id.clone());
                        }
                    }
                });
        });
    });
    if let Some(id) = chosen {
        state.selected = Some(id);
    }
    if let View::Building { since } = &state.view {
        ui.horizontal(|ui| {
            spinner_with(ui, 16.0, Some(palette().RUNNING));
            let elapsed = since.map_or(0, |at| at.elapsed().as_secs());
            ui.label(format!("Building · {}", minutes(elapsed)));
        });
        ui.label(muted("The core keeps running."));
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));
    }
    let can_build = !building && reason.is_none() && state.selected.is_some();
    let build = ui.add_enabled(
        can_build,
        egui::Button::new(icons::with_icon(icons::HAMMER, "Build")),
    );
    crate::theme::widgets::accessible(&build, "Build");
    if build.clicked()
        && let Some(target) = state.selected.clone()
    {
        state.error = None;
        state.view = View::Building {
            since: Some(std::time::Instant::now()),
        };
        send(
            tx,
            UpdateAction::Build {
                target,
                serial: state.serial,
            },
        );
    }
    if let Some(reason) = reason {
        ui.label(muted(reason));
    }
    if reason.is_none() && state.targets.as_ref().is_some_and(|t| !t.ids.is_empty()) {
        #[cfg(unix)]
        add_target(ui, state, tx, installation);
    }
    note(ui);
}

fn confirm(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    env: &Env,
    tx: &tokio::sync::mpsc::Sender<Action>,
    prepared: Prepared,
    counts: Option<Counts>,
) {
    ready_head(ui, &prepared);
    surface_frame(palette().SURFACE_RAISED).show(ui, |ui| {
        ui.label(medium("Stop the core and switch to the new build?"));
        match &counts {
            None => {
                ui.label(muted("Reading what is running…"));
            }
            Some(counts) => {
                if counts.working == 0 && counts.waiting == 0 && counts.shell_jobs == 0 {
                    ui.label(muted(format!("{} No running work.", icons::LIST_CHECKS)));
                } else {
                    ui.label(format!("{} {}", icons::LIST_CHECKS, count_text(counts)));
                }
                if counts.others > 0 {
                    ui.label(format!(
                        "{} {} other clients connected",
                        icons::PLUGS,
                        counts.others
                    ));
                }
            }
        }
        line(
            ui,
            &Line::new(
                Tone::Warn,
                "Some work may not resume and may need your review.",
            ),
        );
        if let Some(upgrade) = &prepared.schema_upgrade {
            line(
                ui,
                &Line::new(
                    Tone::Warn,
                    format!(
                        "The database will be upgraded (v{} → v{}).",
                        upgrade.from, upgrade.to
                    ),
                )
                .detail("If the new build then fails to start, this build may not start either."),
            );
        }
        ui.horizontal(|ui| {
            let now = ui.add_enabled(
                counts.is_some() && env.connected && !env.syncing,
                egui::Button::new(medium("Update now").color(palette().ACCENT_FG))
                    .fill(palette().ACCENT)
                    .stroke(egui::Stroke::NONE),
            );
            crate::theme::widgets::accessible(&now, "Update now");
            if now.clicked()
                && let Some(counts) = counts
            {
                send(
                    tx,
                    UpdateAction::Start {
                        projection: env.projection,
                        serial: state.serial,
                        counts,
                    },
                );
            }
            if ui.add(ghost("Cancel")).clicked() {
                state.view = View::Prepared(Box::new(prepared.clone()));
            }
        });
    });
}

fn prepared_view(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    env: &Env,
    tx: &tokio::sync::mpsc::Sender<Action>,
    prepared: Prepared,
) {
    ready_head(ui, &prepared);
    if let Some(error) = &state.error {
        line(ui, &Line::new(Tone::Warn, error.clone()));
    }
    let enabled = disabled_reason(env, state).is_none();
    ui.horizontal(|ui| {
        let go = ui.add_enabled(
            enabled,
            egui::Button::new(medium("Update & restart…").color(palette().ACCENT_FG))
                .fill(palette().ACCENT)
                .stroke(egui::Stroke::NONE),
        );
        crate::theme::widgets::accessible(&go, "Update & restart…");
        if go.clicked() {
            state.error = None;
            state.view = View::Confirming {
                prepared: Box::new(prepared.clone()),
                counts: None,
            };
            send(
                tx,
                UpdateAction::Confirm {
                    serial: state.serial,
                },
            );
        }
        if ui.add(ghost("Discard")).clicked() {
            send(tx, UpdateAction::Discard);
        }
    });
    note(ui);
}

fn flow_view(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    env: &Env,
    tx: &tokio::sync::mpsc::Sender<Action>,
    flow: &FlowView,
    stopping: impl FnOnce(&mut egui::Ui),
) {
    steps(ui, flow);
    if flow.stopping {
        stopping(ui);
    }
    for entry in &flow.lines {
        line(ui, entry);
    }
    if let Some(note) = flow.note {
        ui.label(muted(note));
    }
    if let Some(until) = flow.hold_until {
        let left = until
            .saturating_duration_since(std::time::Instant::now())
            .as_secs();
        ui.label(muted(format!(
            "{} Auto-start by other clients paused · {} left",
            icons::CLOCK,
            minutes(left)
        )))
        .on_hover_text(
            "Until you choose or time runs out, other windows and clients do not start a core.",
        );
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));
    }
    if !flow.choices.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for (index, button) in flow.choices.iter().enumerate() {
                let response = if index == 0 && flow.primary {
                    primary_button(ui, button.label.clone())
                } else if button.choice == Choice::EndUpdate {
                    ui.add(ghost(button.label.clone()))
                } else {
                    ui.button(button.label.clone())
                };
                crate::theme::widgets::accessible(&response, &button.label);
                let response = match button.tip {
                    Some(tip) => response.on_hover_text(tip),
                    None => response,
                };
                if response.clicked()
                    && let Some(choices) = &state.choices
                {
                    let _ = choices.send(button.choice);
                }
            }
        });
    }
    if flow.reconnect {
        let reconnect = ui.add(egui::Button::new(icons::with_icon(
            icons::ARROWS_CLOCKWISE,
            "Reconnect",
        )));
        crate::theme::widgets::accessible(&reconnect, "Reconnect");
        if reconnect.clicked() {
            let _ = tx.try_send(Action::Reconnect);
        }
    }
    if flow.rebuild {
        let enabled = disabled_reason(env, state).is_none() && state.selected.is_some();
        let build = ui.add_enabled(
            enabled,
            egui::Button::new(icons::with_icon(icons::HAMMER, "Build")),
        );
        crate::theme::widgets::accessible(&build, "Build");
        if build.clicked()
            && let Some(target) = state.selected.clone()
        {
            state.view = View::Building {
                since: Some(std::time::Instant::now()),
            };
            send(
                tx,
                UpdateAction::Build {
                    target,
                    serial: state.serial,
                },
            );
        }
    }
    if flow.busy {
        ui.label(muted("Reconnect is paused until the update ends."));
    }
}

/// Draw the tab. `stopping` draws what the Stop tab shows while the core is stopping.
pub fn show(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    env: Env,
    tx: &tokio::sync::mpsc::Sender<Action>,
    stopping: impl FnOnce(&mut egui::Ui),
) {
    show_with_installation(ui, state, env, tx, install::current(), stopping);
}

pub(super) fn show_with_installation(
    ui: &mut egui::Ui,
    state: &mut UpdateState,
    env: Env,
    tx: &tokio::sync::mpsc::Sender<Action>,
    installation: install::Installation,
    stopping: impl FnOnce(&mut egui::Ui),
) {
    let usable = env.connected && env.available && cfg!(any(target_os = "linux", windows));
    if usable && state.targets_asked != Some(state.serial) {
        state.targets_asked = Some(state.serial);
        send(tx, UpdateAction::Targets);
    }
    match state.view.clone() {
        View::Idle => idle(ui, state, &env, tx, false, installation),
        View::Building { .. } => idle(ui, state, &env, tx, true, installation),
        View::Prepared(prepared) => prepared_view(ui, state, &env, tx, *prepared),
        View::Confirming { prepared, counts } => confirm(ui, state, &env, tx, *prepared, counts),
        View::Flow(flow) => flow_view(ui, state, &env, tx, &flow, stopping),
    }
}
