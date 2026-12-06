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
    /// The jobs of `thread`, the one the host observed last first: the host numbers a job
    /// when it first sees it, so state changes, output and reconnections never move a row.
    fn newest_first(&self, thread: Option<&ThreadId>) -> Vec<(&JobKey, &ShellJobView)> {
        let mut jobs: Vec<_> = self
            .jobs
            .iter()
            .filter(|(_, job)| Some(&job.thread) == thread)
            .collect();
        jobs.sort_by(|(a_key, a), (b_key, b)| {
            b.observed_seq
                .cmp(&a.observed_seq)
                .then_with(|| a_key.cmp(b_key))
        });
        jobs
    }
    /// The jobs `run` of `thread` ran, the one the host observed last first (see
    /// [`Self::newest_first`]).
    pub(crate) fn of_run(&self, thread: &ThreadId, run: &RunId) -> Vec<&ShellJobView> {
        let mut jobs: Vec<_> = self.run_jobs(thread, run).collect();
        jobs.sort_by(|a, b| {
            b.observed_seq
                .cmp(&a.observed_seq)
                .then_with(|| a.job_uid.cmp(&b.job_uid))
        });
        jobs
    }
    pub(crate) fn has_running_job(&self, thread: &ThreadId, run: &RunId) -> bool {
        self.run_jobs(thread, run)
            .any(|job| job.state == ShellJobState::Running)
    }

    fn run_jobs<'a>(
        &'a self,
        thread: &ThreadId,
        run: &RunId,
    ) -> impl Iterator<Item = &'a ShellJobView> {
        self.jobs
            .range((run.clone(), String::new())..)
            .take_while(move |(key, _)| &key.0 == run)
            .map(|(_, job)| job)
            .filter(move |job| &job.thread == thread)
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
        ShellJobState::Failed => ("failed".into(), Tone::Failure),
        ShellJobState::TimedOut => ("timed out".into(), Tone::Failure),
        ShellJobState::Cancelled => ("cancelled".into(), Tone::Stopped),
        ShellJobState::Interrupted => ("interrupted".into(), Tone::Stopped),
    }
}
/// The colour of a status word: the palette's `RUNNING` and `SUCCESS`, the same ones a thread
/// phase, a plan task and a lane use for those states; a failure and a stop keep the theme's
/// error and warning foregrounds.
fn tone_color(
    palette: &crate::theme::tokens::Palette,
    visuals: &egui::Visuals,
    tone: Tone,
) -> egui::Color32 {
    match tone {
        Tone::Running => palette.RUNNING,
        Tone::Success => palette.SUCCESS,
        Tone::Failure => visuals.error_fg_color,
        Tone::Stopped => visuals.warn_fg_color,
    }
}
/// How a job stands, as words and the colour the list gives them.
pub(crate) fn status_text(visuals: &egui::Visuals, job: &ShellJobView) -> (String, egui::Color32) {
    let (text, tone) = status(job);
    (
        text,
        tone_color(&crate::theme::tokens::palette(), visuals, tone),
    )
}
/// One line of a job's command, its first non-empty line, marked when more follows.
pub(crate) fn command_line(job: &ShellJobView) -> String {
    summary(job.command.as_deref())
}
/// Hover text on every observed time: it is not the core's run time.
const OBSERVED_NOTE: &str = "Time observed since the current subscription first saw this job running (not the core's run time). \
     — means the start was not seen, e.g. the job was already finished when first received.";
/// `seen 1m 5s`: the time is what this client observed, so it reads `seen`; `—` when the start
/// was never seen.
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
const ROW_PAD: f32 = 4.0;
const ROW_GAP: f32 = 8.0;
/// The narrowest gap between the columns of a running row, which gives way to the room its
/// handle needs.
const ROW_GAP_MIN: f32 = 2.0;
/// A list row laid out for one width. The status and the observed time are whole, never cut;
/// only what is left of the width goes to the handle and the command, the command first. A row
/// that is not running reads status, time, then handle and command, the time as long as it is.
/// A running row reads status, then handle and command, then the time at the right edge: the
/// time keeps growing, so it is given room for the widest form it has before ten days, and the
/// handle and command stay where they are as it does. A width that cannot give that room and a
/// handle with it takes the room from the gaps and then from the time's spare room, never from
/// the time that is shown.
struct Row {
    status: std::sync::Arc<egui::Galley>,
    seen: std::sync::Arc<egui::Galley>,
    /// The width the observed time is given.
    seen_slot: f32,
    /// The gap between the columns.
    gap: f32,
    running: bool,
    tail: Option<std::sync::Arc<egui::Galley>>,
    label: String,
}
impl Row {
    fn layout(
        ctx: &egui::Context,
        font: &egui::FontId,
        status_color: &dyn Fn(Tone) -> egui::Color32,
        text_color: egui::Color32,
        job: &ShellJobView,
        duration: Option<Duration>,
        width: f32,
    ) -> Self {
        let (status, tone) = status(job);
        let seen = seen(duration);
        let tail = format!("{} · {}", job.handle, summary(job.command.as_deref()));
        let label = format!("{status} · {seen} · {tail}");
        let layout = |text: String, color| {
            let job = egui::text::LayoutJob::simple_singleline(text, font.clone(), color);
            ctx.fonts_mut(|fonts| fonts.layout_job(job))
        };
        let status = layout(status, status_color(tone));
        let seen = layout(seen, text_color);
        let running = job.state == ShellJobState::Running;
        let (seen_slot, gap) = if running {
            let widest = crate::theme::text::widest_number_width(
                ctx,
                font,
                &[
                    "seen ###ms",
                    "seen ##.#s",
                    "seen ##m ##s",
                    "seen #d ##h ##m",
                ],
            );
            // What the handle needs to be told apart, with the mark that the command goes on.
            let handle = layout(format!("{} · …", job.handle), text_color).size().x;
            let room = width - 2.0 * ROW_PAD - status.size().x - handle;
            let gap = ((room - widest) / 2.0).clamp(ROW_GAP_MIN, ROW_GAP);
            let spare = (room - 2.0 * gap).max(0.0);
            (widest.min(spare).max(seen.size().x), gap)
        } else {
            (seen.size().x, ROW_GAP)
        };
        let left = width - 2.0 * ROW_PAD - status.size().x - seen_slot - 2.0 * gap;
        let tail = (left > 0.0).then(|| {
            let mut job = egui::text::LayoutJob::simple_singleline(tail, font.clone(), text_color);
            job.wrap = egui::text::TextWrapping::truncate_at_width(left);
            ctx.fonts_mut(|fonts| fonts.layout_job(job))
        });
        Self {
            status,
            seen,
            seen_slot,
            gap,
            running,
            tail,
            label,
        }
    }
    /// Where the handle and the command start, from the left edge of the row.
    fn tail_offset(&self) -> f32 {
        let after_status = ROW_PAD + self.status.size().x + self.gap;
        if self.running {
            after_status
        } else {
            after_status + self.seen_slot + self.gap
        }
    }
    /// Width the status and time need, without the elided rest.
    #[cfg(test)]
    fn fixed_width(&self) -> f32 {
        2.0 * ROW_PAD + self.status.size().x + self.seen_slot + 2.0 * self.gap
    }
    fn height(&self) -> f32 {
        self.status.size().y
    }
    /// Where the observed time starts, from the left edge of a row `width` wide. A running
    /// row's time is aligned to the right edge while it fits beside the status, and starts after
    /// the status where it does not: it is the status that is never drawn over.
    fn seen_offset(&self, width: f32) -> f32 {
        let after_status = ROW_PAD + self.status.size().x + self.gap;
        if self.running {
            (width - ROW_PAD - self.seen.size().x).max(after_status)
        } else {
            after_status
        }
    }
    fn paint(&self, painter: &egui::Painter, rect: egui::Rect) {
        let painter = painter.with_clip_rect(rect);
        let galleys = [
            (rect.left() + ROW_PAD, Some(&self.status)),
            (
                rect.left() + self.seen_offset(rect.width()),
                Some(&self.seen),
            ),
            (rect.left() + self.tail_offset(), self.tail.as_ref()),
        ];
        for (x, galley) in galleys {
            let Some(galley) = galley else {
                continue;
            };
            let y = rect.center().y - galley.size().y / 2.0;
            painter.galley(egui::pos2(x, y), galley.clone(), egui::Color32::PLACEHOLDER);
        }
    }
}
/// The fill behind a selected row. The theme's selection fill is the accent in Graphite and the
/// warning colour in High Contrast, which a stopped job's colour there matches. Row text is the
/// palette's `TEXT`: the muted default falls under 3:1 on it in Tokyo Night.
fn selected_fill(palette: &crate::theme::tokens::Palette) -> egui::Color32 {
    palette.ACTIVE_ROW
}
/// The row outline: the accent when selected, a thicker text-coloured one while it has the
/// keyboard focus (also over a selected row, so Tab shows where Enter will act).
fn outline(
    selected: bool,
    focused: bool,
    palette: &crate::theme::tokens::Palette,
) -> Option<egui::Stroke> {
    if focused {
        Some(egui::Stroke::new(2.0, palette.TEXT))
    } else {
        selected.then(|| egui::Stroke::new(1.0, palette.ACCENT))
    }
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
        let jobs = catalog.newest_first(thread);
        if jobs.is_empty() {
            ui.weak("No observed shell jobs");
            return;
        }
        // A selection made in another thread is not this one's, whether the switch or
        // the `request` that drops it came first in the frame.
        let current = self
            .selected
            .clone()
            .filter(|key| jobs.iter().any(|(job, _)| *job == key));
        let mut running = false;
        egui::ScrollArea::vertical()
            .id_salt("shell-job-list")
            .max_height(130.0)
            .show(ui, |ui| {
                for (key, job) in jobs {
                    running |= job.state == ShellJobState::Running;
                    let palette = crate::theme::tokens::palette();
                    let selected = current.as_ref() == Some(key);
                    let font = egui::TextStyle::Button.resolve(ui.style());
                    let width = ui.available_width();
                    let row = Row::layout(
                        ui.ctx(),
                        &font,
                        &|tone| tone_color(&palette, ui.visuals(), tone),
                        palette.TEXT,
                        job,
                        catalog.duration(key),
                        width,
                    );
                    let size = egui::vec2(width, row.height().max(ui.spacing().interact_size.y));
                    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            true,
                            selected,
                            &row.label,
                        )
                    });
                    if ui.is_rect_visible(rect) {
                        let painter = ui.painter();
                        let round = ui.visuals().widgets.inactive.corner_radius;
                        if selected {
                            painter.rect_filled(rect, round, selected_fill(&palette));
                        } else if response.hovered() {
                            painter.rect_filled(
                                rect,
                                round,
                                ui.visuals().widgets.hovered.weak_bg_fill,
                            );
                        }
                        row.paint(painter, rect);
                        if let Some(stroke) = outline(selected, response.has_focus(), &palette) {
                            painter.rect_stroke(rect, round, stroke, egui::StrokeKind::Inside);
                        }
                    }
                    if response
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
        if let Some((key, job)) = current
            .as_ref()
            .and_then(|k| catalog.jobs.get(k).map(|j| (k, j)))
        {
            let (status, tone) = status(job);
            ui.horizontal_wrapped(|ui| {
                let palette = crate::theme::tokens::palette();
                ui.colored_label(tone_color(&palette, ui.visuals(), tone), status);
                if job.state == ShellJobState::Failed
                    && let Some(code) = job.exit_code
                {
                    ui.label(format!("exit {code}"));
                }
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
        if current.is_some() {
            if self.tail.gap {
                ui.weak("[Earlier output omitted / output gap]");
            }
            if !self.status.is_empty() {
                ui.label(&self.status);
            }
            egui::ScrollArea::both()
                .id_salt(("shell-job-output", &current))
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
    }
}

#[cfg(test)]
#[path = "shell_jobs_run_tests.rs"]
mod run_tests;
#[cfg(test)]
#[path = "shell_jobs_tests.rs"]
mod tests;
