//! The output of a shell job on the cards of the calls that belong to it.
//!
//! A call that started a job keeps its own result; the job's output is drawn beside it, in a
//! block of fixed height, while the job is observed. A `shell poll` that targets a job shows
//! the same output while it runs, and it is then the card open by default instead of the
//! call that started the job. Nothing is shown for a call that is merely waiting, since a
//! wait does not name its job.
use egui::{Align, Frame, Label, Layout, RichText, ScrollArea, Ui};
use std::collections::HashMap;
use std::time::Duration;
use web_time::Instant;
use workbench_protocol::{
    ids::RunId,
    namespaces::execution::shell::{ShellJobState, ShellJobView},
    views::CommittedMessage,
};

use super::Effect;
use super::cards::Env;
use crate::core_client::cache::Cache;
use crate::core_client::tool_activity::LiveTool;
use crate::core_client::transcript_shell_output::{
    ReadState, TailKey, job_of_call, job_of_handle, key_of,
};
use crate::theme::text::muted;
use crate::theme::tokens::*;

/// The block never changes height: not while the output is read, not when it cannot be.
const PREVIEW_HEIGHT: f32 = 120.0;

pub(super) fn running(job: &ShellJobView) -> bool {
    job.state == ShellJobState::Running
}

/// The one job the committed call started.
pub(super) fn job_of_row<'a>(
    cache: &'a Cache,
    message: &CommittedMessage,
) -> Option<&'a ShellJobView> {
    let tool = message.tool.as_ref()?;
    job_of_call(
        &cache.shell_jobs,
        &message.thread,
        &message.run,
        &tool.call_id,
    )
}

/// The job a running call shows: the one it started, or the one its poll targets while the
/// poll runs. A poll that ended shows its own result.
pub(super) fn job_of_live<'a>(cache: &'a Cache, live: &LiveTool) -> Option<&'a ShellJobView> {
    let tool = &live.tool;
    job_of_call(&cache.shell_jobs, &tool.thread, &tool.run, &tool.call_id).or_else(|| {
        let handle = tool
            .shell_poll_handle
            .as_deref()
            .filter(|_| live.running())?;
        job_of_handle(&cache.shell_jobs, &tool.thread, &tool.run, handle)
    })
}

/// The running polls shown, as far as they decide which card of a job is open by default: for
/// each job a running `shell poll` names (and names alone: the job is the one its handle
/// resolves to within the call's thread and run), the poll that stands for it. While one does,
/// the poll shows the job's output and the call that started the job does not, so the output
/// is not drawn twice. With several polls on one job, the newest running one stands for it:
/// the one that has run for the shortest time, as the order the calls were received in is not
/// the order they began in (a reconnect lists them by id).
#[derive(Default)]
pub(super) struct Polls {
    owners: HashMap<TailKey, (RunId, String)>,
}

impl Polls {
    /// The polls among `live` (the calls shown, oldest received first), at the time `now`.
    pub(super) fn of(cache: &Cache, live: &[&LiveTool], now: Instant) -> Self {
        let mut owners: HashMap<TailKey, (Duration, RunId, String)> = HashMap::new();
        for live in live.iter().filter(|live| live.running()) {
            let tool = &live.tool;
            let Some(handle) = tool.shell_poll_handle.as_deref() else {
                continue;
            };
            let Some(job) = job_of_handle(&cache.shell_jobs, &tool.thread, &tool.run, handle)
            else {
                continue;
            };
            let age = live.time(now).unwrap_or(Duration::MAX);
            let newer = owners
                .get(&key_of(job))
                .is_none_or(|(best, _, _)| age <= *best);
            if newer {
                owners.insert(key_of(job), (age, tool.run.clone(), tool.call_id.clone()));
            }
        }
        let owners = owners
            .into_iter()
            .map(|(key, (_, run, call_id))| (key, (run, call_id)))
            .collect();
        Self { owners }
    }

    /// Whether a poll stands for `job`.
    pub(super) fn covers(&self, job: &ShellJobView) -> bool {
        self.owners.contains_key(&key_of(job))
    }

    /// Whether `live` is the poll that stands for `job`.
    fn stands_for(&self, job: &ShellJobView, live: &LiveTool) -> bool {
        self.owners
            .get(&key_of(job))
            .is_some_and(|(run, call_id)| *run == live.tool.run && *call_id == live.tool.call_id)
    }
}

/// Whether the card of a running call is open until it is pressed. A poll that names a job
/// is open when it is the one standing for the job; the call that started a job a poll stands
/// for is closed; any other running call, and one whose job still runs, is open.
pub(super) fn live_keeps_open(
    cache: &Cache,
    polls: &Polls,
    live: &LiveTool,
    job: Option<&ShellJobView>,
) -> bool {
    let tool = &live.tool;
    let polled = tool
        .shell_poll_handle
        .as_deref()
        .filter(|_| live.running())
        .and_then(|handle| job_of_handle(&cache.shell_jobs, &tool.thread, &tool.run, handle));
    match (polled, job) {
        (Some(polled), _) => polls.stands_for(polled, live),
        (None, Some(job)) if polls.covers(job) => false,
        (None, job) => live.running() || job.is_some_and(running),
    }
}

/// Whether a card is drawn open until it is pressed because its job still runs, unless a
/// running poll stands for the job: then the poll is the card to open.
pub(super) fn row_keeps_open(cache: &Cache, polls: &Polls, message: &CommittedMessage) -> bool {
    job_of_row(cache, message).is_some_and(|job| running(job) && !polls.covers(job))
}

/// Whether the call this row records started a job still running whose output a poll now
/// shows instead (so the call's card and its group are no longer open by default).
pub(super) fn row_handed_to_poll(cache: &Cache, polls: &Polls, message: &CommittedMessage) -> bool {
    job_of_row(cache, message).is_some_and(|job| running(job) && polls.covers(job))
}

/// What makes the card of a call taller or shorter without a body arriving: whether it has
/// a job to show, whether that job runs, and whether a poll stands for it (either opens or
/// closes the card by default).
pub(super) fn row_presence(
    cache: &Cache,
    polls: &Polls,
    message: &CommittedMessage,
) -> Option<(bool, bool)> {
    job_of_row(cache, message).map(|job| (running(job), polls.covers(job)))
}

pub(super) fn live_presence(
    cache: &Cache,
    polls: &Polls,
    live: &LiveTool,
) -> Option<(bool, bool, bool)> {
    job_of_live(cache, live)
        .map(|job| (running(job), polls.covers(job), polls.stands_for(job, live)))
}

/// Takes back what that frame asked for from `from` on, as a frame that is only measured or
/// thrown away is not what the person sees: the shell output reads and the page pictures.
pub(super) fn drop_reads(effects: &mut Vec<Effect>, from: usize) {
    let drawn: Vec<_> = effects.drain(from..).collect();
    effects.extend(drawn.into_iter().filter(|effect| {
        !matches!(
            effect,
            Effect::ShellOutput(_) | Effect::SnapshotCandidate(_) | Effect::ImageCandidate(_)
        )
    }));
}

/// Draws the output of `job`. When it is in view and the projection has not read it yet, the
/// read is asked for (once: the cache remembers that it was).
pub(super) fn preview(ui: &mut Ui, env: &mut Env<'_, '_>, job: &ShellJobView) {
    let key = key_of(job);
    let cache = env.cache;
    let view = cache.shell_tails.view(&key);
    let view_is_missing = view.is_none();
    let title = format!("Shell output · {} · {:?}", job.handle, job.state);
    let mut notes = Vec::new();
    if let Some(view) = &view {
        if matches!(view.read, ReadState::Failed(_)) {
            notes.push("could not be read");
        }
        if view.gap {
            notes.push("earlier output omitted");
        }
    }
    let note = (!notes.is_empty()).then(|| notes.join(" · "));
    let status = match &note {
        Some(note) => format!("{title} · {note}"),
        None => title.clone(),
    };
    ui.add_space(SP_1);
    // One row however narrow: the title and the note truncate, and the tooltip says it all.
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some(note) = note {
                ui.add(
                    Label::new(muted(note).size(FONT_SMALL))
                        .truncate()
                        .selectable(false),
                )
                .on_hover_text(&status);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    Label::new(muted(title).size(FONT_SMALL))
                        .truncate()
                        .selectable(false),
                )
                .on_hover_text(&status);
            });
        });
    });
    let block = Frame::new()
        .fill(palette().SURFACE_RAISED)
        .corner_radius(R_SM)
        .inner_margin(SP_2)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ScrollArea::vertical()
                .id_salt(("shell-output", job.job_uid.as_str()))
                .stick_to_bottom(true)
                .min_scrolled_height(PREVIEW_HEIGHT)
                .max_height(PREVIEW_HEIGHT)
                .auto_shrink([false, false])
                .show(ui, |ui| match view {
                    Some(view) if !view.text.is_empty() => {
                        ui.add(
                            Label::new(RichText::new(view.text).monospace().size(FONT_SMALL))
                                .wrap(),
                        );
                    }
                    Some(view) => {
                        let note = match view.read {
                            ReadState::Asked => "Reading the output…",
                            ReadState::Done => "No output yet",
                            ReadState::Failed(_) => "The output is not available",
                        };
                        ui.add(Label::new(muted(note).size(FONT_SMALL)).selectable(false));
                    }
                    None => {
                        ui.add(
                            Label::new(muted("Reading the output…").size(FONT_SMALL))
                                .selectable(false),
                        );
                    }
                });
        });
    if view_is_missing
        && !crate::core_client::reads_held(ui.ctx())
        && ui.is_rect_visible(block.response.rect)
    {
        env.effects.push(Effect::ShellOutput(key));
    }
}

#[cfg(test)]
#[path = "shell_output_tests.rs"]
mod tests;
