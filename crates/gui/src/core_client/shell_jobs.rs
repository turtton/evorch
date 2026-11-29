//! Read-only shell jobs in the execution panel. Output lives only for the selection.
use super::tool_activity::Clock;
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};
use workbench_protocol::{
    ids::{RunId, ThreadId},
    namespaces::execution::{ExecutionEvent, shell::*},
};

pub(crate) type JobKey = (RunId, String);
/// When this client saw a job run. The protocol carries no job timestamps, so the time shown
/// is the one observed here; `started` is only set for a job first seen running.
#[derive(Clone, Copy)]
struct Observed {
    started: Option<Instant>,
    ended: Option<Instant>,
}
#[derive(Default, Clone)]
pub struct JobCatalog {
    pub(crate) jobs: BTreeMap<JobKey, ShellJobView>,
    terminal: VecDeque<JobKey>,
    observed: BTreeMap<JobKey, Observed>,
    clock: Clock,
}
impl JobCatalog {
    #[cfg(test)]
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            clock,
            ..Self::default()
        }
    }
    pub fn insert(&mut self, job: ShellJobView) {
        let key = (job.run.clone(), job.job_uid.clone());
        let running = job.state == ShellJobState::Running;
        let now = self.clock.now();
        let seen = self.observed.entry(key.clone()).or_insert(Observed {
            started: running.then_some(now),
            ended: None,
        });
        if !running {
            seen.ended.get_or_insert(now);
            if !self.terminal.contains(&key) {
                self.terminal.push_back(key.clone());
            }
        }
        self.jobs.insert(key, job);
        while self.terminal.len() > MAX_RETAINED_SHELL_JOBS {
            let old = self.terminal.pop_front().unwrap();
            self.jobs.remove(&old);
            self.observed.remove(&old);
        }
    }
    /// Time a job ran as this client saw it: so far while running, the whole run once ended.
    /// `None` for a job first seen already ended, whose start was never observed.
    fn duration(&self, key: &JobKey) -> Option<Duration> {
        let seen = self.observed.get(key)?;
        let started = seen.started?;
        let end = seen.ended.unwrap_or_else(|| self.clock.now());
        Some(end.saturating_duration_since(started))
    }
}

/// The longest command text a list row keeps before the row's own width cuts it.
const SUMMARY_CHARS: usize = 120;
/// One line of a command for the list: its first non-empty line, marked when more follows.
fn summary(command: Option<&str>) -> String {
    let Some(command) = command else {
        return "command unavailable".into();
    };
    let mut lines = command.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    let more = lines.next().is_some();
    let mut out: String = first.chars().take(SUMMARY_CHARS).collect();
    if more || first.chars().count() > SUMMARY_CHARS {
        out.push('…');
    }
    out
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tone {
    Running,
    Success,
    Failure,
    Stopped,
}
/// How a job stands, in words and tone, from the state and exit code the core reported.
fn status(job: &ShellJobView) -> (String, Tone) {
    let code = job.exit_code;
    match job.state {
        ShellJobState::Running => ("running".into(), Tone::Running),
        ShellJobState::Completed => match code {
            Some(c) if c != 0 => (format!("exit {c}"), Tone::Failure),
            _ => (format!("exit {}", code.unwrap_or(0)), Tone::Success),
        },
        ShellJobState::Failed => (
            code.map_or("failed".into(), |c| format!("failed (exit {c})")),
            Tone::Failure,
        ),
        ShellJobState::TimedOut => ("timed out".into(), Tone::Failure),
        ShellJobState::Cancelled => ("cancelled".into(), Tone::Stopped),
        ShellJobState::Interrupted => ("interrupted".into(), Tone::Stopped),
    }
}
fn tone_color(visuals: &egui::Visuals, tone: Tone) -> egui::Color32 {
    match tone {
        Tone::Running => visuals.hyperlink_color,
        Tone::Success => egui::Color32::from_rgb(80, 180, 100),
        Tone::Failure => visuals.error_fg_color,
        Tone::Stopped => visuals.warn_fg_color,
    }
}
/// Hover text on every observed time: it is not the core's run time.
const OBSERVED_NOTE: &str = "Time this connection observed the job running (not the core's run time). \
     — means the start was not seen, e.g. the job was already finished when first received.";
/// `seen 1m 5s`: the time is what this client observed, so it reads `seen`; `—` when the start
/// was never seen. A row puts it right after the status, so a narrow row cuts the handle and
/// the command before it.
fn seen(duration: Option<Duration>) -> String {
    let text = duration.map_or("—".into(), |d| {
        if d < Duration::from_secs(60) {
            crate::format::latency(d.as_secs_f64() * 1_000.0)
        } else {
            crate::format::duration(d)
        }
    });
    format!("seen {text}")
}
/// A list row: the coloured status, then the time, handle and the command's first line.
fn row_job(
    font: egui::FontId,
    visuals: &egui::Visuals,
    text_color: egui::Color32,
    job: &ShellJobView,
    duration: Option<Duration>,
) -> egui::text::LayoutJob {
    let (status, tone) = status(job);
    let mut text = egui::text::LayoutJob::default();
    text.append(
        &status,
        0.0,
        egui::TextFormat::simple(font.clone(), tone_color(visuals, tone)),
    );
    let rest = format!(
        " · {} · {} · {}",
        seen(duration),
        job.handle,
        summary(job.command.as_deref())
    );
    text.append(&rest, 0.0, egui::TextFormat::simple(font, text_color));
    text
}
/// The fill behind a selected row. The theme's selection fill is the accent in Graphite and the
/// warning colour in High Contrast, which the status colours there match. Row text is the
/// palette's `TEXT`: the muted default falls under 3:1 on it in Tokyo Night.
fn selected_fill(palette: &crate::theme::tokens::Palette) -> egui::Color32 {
    palette.ACTIVE_ROW
}
fn selected_style(visuals: &mut egui::Visuals, palette: &crate::theme::tokens::Palette) {
    visuals.selection.bg_fill = selected_fill(palette);
}
#[derive(Default, Clone)]
pub(crate) struct Tail {
    pub(crate) text: String,
    offset: u64,
    end: u64,
    pub(crate) gap: bool,
}
fn boundary(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}
impl Tail {
    pub(crate) fn append(&mut self, offset: u64, chunk: &str) {
        let Some(end) = offset.checked_add(chunk.len() as u64) else {
            return;
        };
        if end <= self.end {
            return;
        }
        if offset > self.end {
            self.text.clear();
            self.offset = offset;
            self.end = offset;
            self.gap = true;
        }
        let skip = boundary(chunk, (self.end - offset) as usize);
        if skip > (self.end - offset) as usize {
            self.text.clear();
            self.offset = offset + skip as u64;
            self.gap = true;
        }
        self.text.push_str(&chunk[skip..]);
        self.end = end;
        if self.text.len() > MAX_SHELL_TAIL_BYTES {
            let drop = boundary(&self.text, self.text.len() - MAX_SHELL_TAIL_BYTES);
            self.text.drain(..drop);
            self.offset += drop as u64;
            self.gap = true;
        }
    }
    pub(crate) fn read(&mut self, output: ShellOutput) {
        let old = std::mem::take(self);
        self.append(output.offset, &output.chunk);
        if old.end > self.end {
            self.append(old.offset, &old.text);
        }
        self.gap |= output.available_from > 0;
    }
}
#[derive(Default)]
pub(crate) struct ShellJobsPanel {
    thread: Option<ThreadId>,
    selected: Option<JobKey>,
    generation: u64,
    asked: bool,
    tail: Tail,
    status: String,
}
impl ShellJobsPanel {
    pub fn reset(&mut self) {
        self.generation += 1;
        self.asked = false;
        self.tail = Tail::default();
        self.status.clear();
    }
    pub fn event(&mut self, event: &ExecutionEvent) {
        if let ExecutionEvent::ShellJobOutput {
            run,
            job_uid,
            offset,
            chunk,
            ..
        } = event
            && self
                .selected
                .as_ref()
                .is_some_and(|key| &key.0 == run && &key.1 == job_uid)
        {
            self.tail.append(*offset, chunk);
        }
    }
    fn select(&mut self, key: JobKey) {
        if self.selected.as_ref() != Some(&key) {
            self.selected = Some(key);
            self.reset();
        }
    }
    pub fn request(
        &mut self,
        thread: Option<&ThreadId>,
        catalog: &JobCatalog,
    ) -> Option<(u64, ReadShellOutput)> {
        if self.thread.as_ref() != thread {
            self.thread = thread.cloned();
            self.selected = None;
            self.reset();
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|key| !catalog.jobs.contains_key(key))
        {
            self.selected = None;
            self.reset();
        }
        let key = self.selected.as_ref()?;
        if self.asked {
            return None;
        }
        let job = catalog.jobs.get(key)?;
        self.asked = true;
        Some((
            self.generation,
            ReadShellOutput {
                thread: job.thread.clone(),
                run: key.0.clone(),
                job_uid: key.1.clone(),
                offset: 0,
                max_bytes: MAX_SHELL_TAIL_BYTES as u32,
            },
        ))
    }
    pub fn reply(&mut self, generation: u64, result: Result<ShellOutput, String>) {
        if generation != self.generation {
            return;
        }
        match result {
            Ok(output)
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|k| k.0 == output.run && k.1 == output.job_uid) =>
            {
                self.tail.read(output)
            }
            Ok(_) => (),
            Err(message) => self.status = message,
        }
    }
    pub fn render(&mut self, ui: &mut egui::Ui, thread: Option<&ThreadId>, catalog: &JobCatalog) {
        egui::CollapsingHeader::new("Shell jobs")
            .id_salt("core-shell-jobs")
            .default_open(true)
            .show(ui, |ui| {
                let jobs: Vec<_> = catalog
                    .jobs
                    .iter()
                    .filter(|(_, j)| Some(&j.thread) == thread)
                    .collect();
                if jobs.is_empty() {
                    ui.weak("No observed shell jobs");
                    return;
                }
                let mut running = false;
                egui::ScrollArea::vertical()
                    .id_salt("shell-job-list")
                    .max_height(130.0)
                    .show(ui, |ui| {
                        for (key, job) in jobs {
                            running |= job.state == ShellJobState::Running;
                            let palette = crate::theme::tokens::palette();
                            let text = row_job(
                                egui::TextStyle::Button.resolve(ui.style()),
                                ui.visuals(),
                                palette.TEXT,
                                job,
                                catalog.duration(key),
                            );
                            let selected = self.selected.as_ref() == Some(key);
                            let row = ui
                                .scope(|ui| {
                                    let mut button =
                                        egui::Button::selectable(selected, text).truncate();
                                    if selected {
                                        selected_style(ui.visuals_mut(), &palette);
                                        button =
                                            button.stroke(egui::Stroke::new(1.0, palette.ACCENT));
                                    }
                                    ui.add(button)
                                })
                                .inner;
                            if row
                                .on_hover_text(format!(
                                    "run {} · {}\n{OBSERVED_NOTE}",
                                    job.run, job.job_uid
                                ))
                                .clicked()
                            {
                                self.select(key.clone());
                            }
                        }
                    });
                if running {
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }
                if let Some((key, job)) = self
                    .selected
                    .as_ref()
                    .and_then(|k| catalog.jobs.get(k).map(|j| (k, j)))
                {
                    let (status, tone) = status(job);
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(tone_color(ui.visuals(), tone), status);
                        ui.label(seen(catalog.duration(key)))
                            .on_hover_text(OBSERVED_NOTE);
                        ui.label(&job.handle);
                    });
                    match job.command.as_deref() {
                        Some(command) => {
                            egui::ScrollArea::both()
                                .id_salt(("shell-job-command", key))
                                .max_height(100.0)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(egui::RichText::new(command).monospace())
                                            .selectable(true)
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    );
                                });
                        }
                        None => {
                            ui.weak("command unavailable");
                        }
                    }
                }
                if self.selected.is_some() {
                    if self.tail.gap {
                        ui.weak("[Earlier output omitted / output gap]");
                    }
                    if !self.status.is_empty() {
                        ui.label(&self.status);
                    }
                    egui::ScrollArea::both()
                        .id_salt(("shell-job-output", &self.selected))
                        .max_height(200.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&self.tail.text).monospace())
                                    .selectable(true)
                                    .wrap_mode(egui::TextWrapMode::Extend),
                            );
                        });
                }
            });
    }
}

#[cfg(test)]
#[path = "shell_jobs_tests.rs"]
mod tests;
