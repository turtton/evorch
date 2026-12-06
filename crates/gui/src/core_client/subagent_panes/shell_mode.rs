//! A pane showing the shell jobs of its run: the job chosen in this pane, its state and
//! command, and its output. The choice is the pane's own: the Jobs tab's selection and
//! another pane's are not touched, and a job of another run is never offered, whatever its
//! handle. The output is the one a conversation's cards read: one read per job and
//! projection, however many places show it.
use egui::{Label, RichText, ScrollArea, Ui, WidgetInfo, WidgetType};
use workbench_protocol::ids::{RunId, ThreadId};
use workbench_protocol::namespaces::execution::shell::ShellJobView;

use crate::core_client::cache::Cache;
use crate::core_client::shell::Effect;
use crate::core_client::shell_jobs::{command_line, status_text};
use crate::core_client::transcript_shell_output::{ReadState, key_of};
use crate::theme::text::muted;
use crate::theme::tokens::{FONT_SMALL, SP_1};

/// What a pane shows of its run's shell jobs.
pub struct Jobs<'a> {
    pub cache: &'a Cache,
    pub thread: &'a ThreadId,
    pub run: &'a RunId,
    pub name: &'a str,
    /// The run's jobs, the newest first.
    pub jobs: &'a [&'a ShellJobView],
    /// The job the person chose in this pane, if it is still there.
    pub chosen: Option<&'a str>,
}

/// The job a pane shows: the one chosen if it is still known, else the newest.
pub fn shown<'a>(jobs: &'a [&'a ShellJobView], chosen: Option<&str>) -> Option<&'a ShellJobView> {
    chosen
        .and_then(|uid| jobs.iter().copied().find(|job| job.job_uid == uid))
        .or_else(|| jobs.first().copied())
}

/// Draws the jobs in `ui`; returns the unique id of the job the person picked.
pub fn draw(ui: &mut Ui, jobs: &Jobs<'_>, effects: &mut Vec<Effect>) -> Option<String> {
    let current = shown(jobs.jobs, jobs.chosen)?;
    let mut picked = None;
    if jobs.jobs.len() > 1 {
        ScrollArea::horizontal()
            .id_salt(("shell-jobs", jobs.thread, jobs.run))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for job in jobs.jobs {
                        let on = job.job_uid == current.job_uid;
                        let (status, _) = status_text(ui.visuals(), job);
                        let response = ui.selectable_label(on, job.handle.as_str());
                        let label = format!("Shell job {}, {status}, {}", job.handle, jobs.name);
                        response.widget_info(|| {
                            WidgetInfo::selected(WidgetType::SelectableLabel, true, on, &label)
                        });
                        if response.on_hover_text(&label).clicked() && !on {
                            picked = Some(job.job_uid.clone());
                        }
                    }
                });
            });
    }
    ui.horizontal(|ui| {
        let (status, color) = status_text(ui.visuals(), current);
        ui.add(Label::new(RichText::new(status).color(color)).selectable(false));
        let command = command_line(current);
        ui.add(
            Label::new(RichText::new(command.as_str()).monospace().size(FONT_SMALL))
                .truncate()
                .selectable(false),
        )
        .on_hover_text(current.command.as_deref().unwrap_or("command unavailable"));
    });
    let key = key_of(current);
    let view = jobs.cache.shell_tails.view(&key);
    if let Some(view) = &view {
        if view.gap {
            ui.add(Label::new(muted("Earlier output omitted")).selectable(false));
        }
        if let ReadState::Failed(reason) = view.read {
            ui.add(Label::new(muted(format!("The output could not be read: {reason}"))).truncate())
                .on_hover_text(reason);
        }
    }
    ScrollArea::vertical()
        .id_salt((
            "shell-output",
            jobs.thread,
            jobs.run,
            current.job_uid.as_str(),
        ))
        .stick_to_bottom(true)
        .auto_shrink([false, false])
        .show(ui, |ui| match &view {
            Some(view) if !view.text.is_empty() => {
                ui.add(Label::new(RichText::new(view.text).monospace().size(FONT_SMALL)).wrap());
            }
            Some(view) => {
                let note = match view.read {
                    ReadState::Asked => "Reading the output…",
                    ReadState::Done => "No output yet",
                    ReadState::Failed(_) => "The output is not available",
                };
                ui.add(Label::new(muted(note)).selectable(false));
            }
            None => {
                ui.add(Label::new(muted("Reading the output…")).selectable(false));
            }
        });
    if view.is_none()
        && !crate::core_client::reads_held(ui.ctx())
        && ui.is_rect_visible(ui.max_rect())
    {
        effects.push(Effect::ShellOutput(key));
    }
    ui.add_space(SP_1);
    picked
}
