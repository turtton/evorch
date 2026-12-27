//! The question asked when the window is closed: close only the window, which leaves the core
//! running, or stop the core too, by the clean stop of the Core dialog.
use egui::{Context, RichText, ViewportCommand};

use super::clean_stop::{Panel, StopStatus};
use super::connection::Action;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, primary_button, spinner_with, surface_frame};

/// What the question shows of the core and its work.
#[derive(Clone, Copy)]
pub(super) struct CloseFacts {
    pub connected: bool,
    pub syncing: bool,
    /// The core offers a clean stop.
    pub offered: bool,
    pub projection: u64,
    pub running: usize,
    pub waiting: usize,
}

#[derive(Default)]
pub(super) struct CloseConfirm {
    open: bool,
    /// "Stop core and close" was pressed in this question: the window closes when the core
    /// accepts the stop.
    asked: bool,
    /// The window is closing: the next close request is let through.
    closing: bool,
    /// The default button takes the focus when the question opens.
    focus_default: bool,
}

impl CloseConfirm {
    /// Turns a close request of the window into the question, and shows the window for it:
    /// a minimized or covered one is brought back. A window that is already closing is let go.
    pub fn observe(&mut self, ctx: &Context) {
        if self.closing || !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        ctx.request_repaint();
        if !self.open {
            self.open = true;
            self.asked = false;
            self.focus_default = true;
        }
    }

    pub(super) fn close_window(&mut self, ctx: &Context) {
        self.closing = true;
        self.open = false;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn dismiss(&mut self) {
        self.open = false;
        self.asked = false;
    }

    pub fn show(
        &mut self,
        ctx: &Context,
        panel: &mut Panel,
        facts: CloseFacts,
        tx: &tokio::sync::mpsc::Sender<Action>,
    ) {
        if !self.open {
            return;
        }
        let status = panel.status();
        if self.asked && status == StopStatus::Accepted {
            self.close_window(ctx);
            return;
        }
        let asking = self.asked && status == StopStatus::Asking;
        let mut stop = false;
        let mut close_only = false;
        let mut cancel = false;
        let focus_default = std::mem::take(&mut self.focus_default);
        let modal = egui::Modal::new(egui::Id::unique("close-window"))
            .backdrop_color(palette().OVERLAY)
            .frame(surface_frame(palette().SURFACE_RAISED))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 48.0).clamp(0.0, 460.0));
                ui.heading("Close the evorch window?");
                if asking {
                    ui.add_space(SP_1);
                    ui.horizontal(|ui| {
                        spinner_with(ui, 14.0, None);
                        ui.label("Asking the core to stop\u{2026}");
                    });
                    ui.label(muted("This window closes when the core accepts the stop."));
                    ui.add_space(SP_2);
                    if ui
                        .button(icons::with_icon(
                            icons::SIGN_OUT,
                            "Close window without waiting",
                        ))
                        .clicked()
                    {
                        close_only = true;
                    }
                    ui.label(muted("The stop request stays with the core."));
                    return;
                }
                let refused = match (&status, self.asked) {
                    (StopStatus::Refused(reason), true) => Some(reason.clone()),
                    (StopStatus::Unconfirmed, true) => {
                        Some("the connection closed before the core answered".to_owned())
                    }
                    _ => None,
                };
                if let Some(reason) = &refused {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(icons::WARNING).color(palette().WARNING_FG));
                        let reason = reason.trim_end_matches('.');
                        ui.label(
                            RichText::new(format!("The core did not stop: {reason}."))
                                .color(palette().WARNING_FG),
                        );
                    });
                } else {
                    ui.label(muted(if status == StopStatus::Accepted {
                        "The core accepted the stop request."
                    } else {
                        "The core keeps running unless you stop it."
                    }));
                    facts_rows(ui, &facts);
                }
                let unavailable = stop_unavailable(&facts, &status, self.asked);
                ui.add_space(SP_2);
                // A core that took a stop (from the Core dialog's Stop tab) is not left running.
                let close_label = if status == StopStatus::Accepted {
                    "Close window"
                } else {
                    "Close window only"
                };
                ui.horizontal(|ui| {
                    let only = primary_button(ui, icons::with_icon(icons::SIGN_OUT, close_label));
                    if focus_default {
                        only.request_focus();
                    }
                    close_only = only.clicked();
                    if refused.is_none() {
                        let button = egui::Button::new(
                            RichText::new(icons::with_icon(icons::POWER, "Stop core and close"))
                                .color(palette().ERROR_FG),
                        )
                        .stroke(egui::Stroke::new(1.0, palette().ERROR_FG))
                        .fill(palette().ERROR_SURFACE);
                        let response = ui.add_enabled(unavailable.is_none(), button);
                        accessible(&response, "Stop core and close");
                        let response = match &unavailable {
                            Some(reason) => response.on_disabled_hover_text(reason),
                            None => response,
                        };
                        stop = response.clicked();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        cancel = ui.button("Cancel").clicked();
                    });
                });
            });
        if close_only {
            self.close_window(ctx);
        } else if stop {
            self.asked = true;
            panel.ask_for_close(tx, facts.projection, facts.syncing);
        } else if cancel || modal.should_close() {
            self.dismiss();
        }
    }
}

/// Why "Stop core and close" cannot be pressed, in words that name what cannot be done.
fn stop_unavailable(facts: &CloseFacts, status: &StopStatus, asked: bool) -> Option<String> {
    if !facts.connected {
        return Some("Can't stop the core: not connected".to_owned());
    }
    if !facts.offered {
        return Some("Can't stop the core: this core does not offer a clean stop".to_owned());
    }
    if !asked && !matches!(status, StopStatus::Ready | StopStatus::Refused(_)) {
        return Some("Can't stop the core: a stop is already under way".to_owned());
    }
    None
}

/// What the core is doing, a row each; a count of none has no row.
fn facts_rows(ui: &mut egui::Ui, facts: &CloseFacts) {
    if !facts.connected {
        ui.horizontal(|ui| {
            ui.label(RichText::new(icons::WARNING).color(palette().WARNING_FG));
            ui.label(muted("Not connected to the core"));
        });
        return;
    }
    if facts.running > 0 {
        ui.horizontal(|ui| {
            spinner_with(ui, 14.0, None);
            ui.label(plural(facts.running, "thread running", "threads running"));
        });
    }
    if facts.waiting > 0 {
        ui.horizontal(|ui| {
            ui.label(RichText::new(icons::CHAT_CIRCLE).color(palette().WARNING_FG));
            ui.label(format!("{} waiting for you", facts.waiting));
        });
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}
