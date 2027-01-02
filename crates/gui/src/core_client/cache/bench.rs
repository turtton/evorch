//! Frames of the thread view over synthetic histories, for the measurement of issue #1766
//! (docs/dev/transcript-bench.md). Only `render_transcript` and a plain text field are drawn:
//! no composer, side panel, connection or platform input, so a frame time here is a budget of
//! the transcript pane, not of the window.
//!
//! A caller runs, for each frame, [`Bench::prepare`] (data changes and input, not to be timed),
//! [`Bench::frame`] (the `run_ui` to be timed) and [`Bench::report`].

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};
use web_time::Instant;
use workbench_protocol::namespaces::conversation::ComposingPreview;
use workbench_protocol::{
    ids::{RunId, ThreadId},
    views::CommittedMessage,
};

use super::Cache;
use crate::core_client::{
    find::{Find, Target},
    shell::Effect,
    transcript::{
        FrameTotals, Scope, TranscriptView, UnitKind, render_transcript, take_frame_totals,
    },
    web_shell::{Layout, WebShell},
};
use crate::panes::markdown_render;

/// The rows of the histories: a thread of the usual large size, and the two largest.
pub const SIZES: [usize; 3] = [357, 9852, 11293];
pub const MODES: [&str; 9] = [
    "cold",
    "warm",
    "scroll",
    "width",
    "find",
    "append",
    "stream_one_paragraph",
    "typing",
    "stream_paragraphs",
];
/// Frames of a scenario that are run and not counted, then the ones counted.
pub const WARMUP: usize = 5;
pub const SAMPLES: usize = 20;

const COLD: usize = 0;
const SCROLL: usize = 2;
const WIDTH: usize = 3;
const FIND: usize = 4;
const APPEND: usize = 5;
const STREAM_ONE_PARAGRAPH: usize = 6;
const TYPING: usize = 7;
const STREAM_PARAGRAPHS: usize = 8;

const SCREEN: egui::Vec2 = egui::vec2(960.0, 800.0);
const SCROLL_STEP: f32 = 580.0;
const SALT: (&str, &str) = ("core-transcript", "thr");

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// A third of the assistant messages keep their text in a body that is not read.
    pub detached: bool,
    /// Some folded groups of tool calls are open, and some calls belong to a run that stopped
    /// without a reply, so their group never folds.
    pub tool_states: bool,
    /// Every text handed to a markdown viewer is parsed once more and timed. The frame times
    /// of such a run include that and are not to be compared.
    pub parse_probe: bool,
}

pub struct Bench {
    options: Options,
    state: Option<State>,
    scenario: (usize, usize, usize),
}

struct State {
    ctx: egui::Context,
    cache: Cache,
    web: WebShell,
    find: Find,
    requested: BTreeSet<String>,
    draft: String,
    /// The calls of the history, to open some of their groups in the first frame.
    calls: Vec<(String, u64)>,
    /// The id the scroll area keeps its state under, once a frame was drawn.
    scroll_area: Option<egui::Id>,
    /// The offset at the end of the history, read when scrolling starts.
    end_offset: f32,
    scroll_to: Option<f32>,
    input: Option<egui::RawInput>,
    output: Option<egui::FullOutput>,
    ui_passes: usize,
}

impl Bench {
    pub fn new(options: Options) -> Self {
        markdown_render::counters::set_parse_probe(options.parse_probe);
        Self {
            options,
            state: None,
            scenario: (0, 0, 0),
        }
    }

    /// Everything frame `sample` of `mode` over `rows` rows needs. Sample 0 starts the
    /// scenario; every sample of the cold mode starts from nothing.
    pub fn prepare(&mut self, rows: usize, mode: usize, sample: usize) {
        assert!(mode < MODES.len(), "unknown mode {mode}");
        self.scenario = (rows, mode, sample);
        if sample == 0 || mode == COLD {
            self.state = None;
            markdown_render::clear_prepared();
            self.state = Some(State::new(rows, mode, self.options));
        }
        let state = self.state.as_mut().expect("sample 0 was prepared first");
        let thread = ThreadId::new("thr").expect("thread id");
        if mode == APPEND {
            state
                .cache
                .append(message(rows + sample, rows, self.options));
        }
        if mode == STREAM_ONE_PARAGRAPH || mode == STREAM_PARAGRAPHS {
            let sentence = "streaming **long** answer with inline `code` text. ";
            let text: String = (0..320 + sample * 4)
                .map(|at| {
                    if mode == STREAM_PARAGRAPHS && at % 8 == 7 {
                        format!("{sentence}\n\n")
                    } else {
                        sentence.to_owned()
                    }
                })
                .collect();
            state.cache.replace_composing(
                thread,
                RunId::new("r").expect("run id"),
                Some(ComposingPreview {
                    text: Some(text),
                    ..Default::default()
                }),
            );
        }
        if mode == SCROLL && sample >= WARMUP {
            if sample == WARMUP {
                let area = state.scroll_area.expect("warm-up frames were drawn");
                state.end_offset = egui::scroll_area::State::load(&state.ctx, area)
                    .expect("the transcript's scroll area keeps its state")
                    .unclamped_offset()
                    .y;
            }
            // Up from a page above the end, and again from there at the start of the history:
            // never past the content, which would add a pass that follows the end.
            let span = (state.end_offset - SCROLL_STEP).max(1.0);
            let moved = (sample - WARMUP) as f32 * SCROLL_STEP;
            state.scroll_to = Some(span - moved % span);
        }
        let width = if mode == WIDTH {
            SCREEN.x - (sample % 30) as f32 * 4.0
        } else {
            SCREEN.x
        };
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, SCREEN.y),
            )),
            time: Some(sample as f64 / 60.0),
            focused: true,
            ..Default::default()
        };
        if mode == TYPING {
            input.events.push(egui::Event::Text("x".to_owned()));
        }
        state.input = Some(input);
        state.output = None;
        take_frame_totals(&state.ctx);
        markdown_render::counters::take();
    }

    /// The frame that is timed: one `run_ui`, discarded passes included.
    pub fn frame(&mut self) {
        let mode = self.scenario.1;
        let state = self.state.as_mut().expect("prepare comes first");
        let input = state.input.take().expect("prepare comes before each frame");
        let ctx = state.ctx.clone();
        let mut passes = 0;
        let output = ctx.run_ui(input, |ui| {
            passes += 1;
            state.draw(ui, mode);
        });
        state.ui_passes = passes;
        state.output = Some(output);
    }

    /// One JSON object about the last frame, which took `ms`.
    pub fn report(&mut self, ms: f64) -> String {
        let (rows, mode, sample) = self.scenario;
        let state = self.state.as_mut().expect("prepare comes first");
        let mut output = state.output.take().expect("report comes after a frame");
        let started = Instant::now();
        std::hint::black_box(state.ctx.tessellate(output.shapes, output.pixels_per_point));
        let tessellate_ms = started.elapsed().as_secs_f64() * 1000.0;
        // Nothing paints: epaint asserts in debug builds that dropped texture deltas were taken.
        output.textures_delta.clear();
        let totals = take_frame_totals(&state.ctx);
        let markdown = markdown_render::counters::take();
        json!({
            "rows": rows,
            "mode": mode,
            "name": MODES[mode],
            "sample": sample,
            "ms": ms,
            "tessellate_ms": tessellate_ms,
            "ui_passes": state.ui_passes,
            "viewer_calls": markdown.viewer_calls,
            "markdown_ms": markdown.render.as_secs_f64() * 1000.0,
            "prepares": markdown.prepares,
            "parse_ms": markdown.parse.as_secs_f64() * 1000.0,
            "draft_bytes": state.draft.len(),
            "totals": totals_json(&totals),
            "kinds": kinds_json(&totals),
        })
        .to_string()
    }
}

impl State {
    fn new(rows: usize, mode: usize, options: Options) -> Self {
        let ctx = egui::Context::default();
        crate::theme::install(&ctx);
        let history: Vec<_> = (0..rows).map(|i| message(i, rows, options)).collect();
        let calls = history
            .iter()
            .filter(|row| options.tool_states && row.tool.is_some())
            .map(|row| (row.run.as_str().to_owned(), row.index.get()))
            .collect();
        let mut cache = Cache::default();
        cache
            .revisions
            .threads
            .entry("thr".to_owned())
            .or_default()
            .replace(&history);
        cache.history.insert("thr".to_owned(), history);
        cache.runs.insert(
            "r".to_owned(),
            serde_json::from_value(json!({
                "id": "r", "thread": "thr", "role": "worker", "phase": "running",
                "revision": "1", "parent_run": null,
            }))
            .expect("a run summary"),
        );
        let mut find = Find::default();
        if mode == FIND {
            let thread = ThreadId::new("thr").expect("thread id");
            find.open_for_bench(Target::Thread(thread), "needle");
        }
        Self {
            ctx,
            cache,
            web: WebShell::default(),
            find,
            requested: BTreeSet::new(),
            draft: String::new(),
            calls,
            scroll_area: None,
            end_offset: 0.0,
            scroll_to: None,
            input: None,
            output: None,
            ui_passes: 0,
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui, mode: usize) {
        if cfg!(target_arch = "wasm32") {
            self.web.begin_frame(ui.ctx(), Layout::Dock);
        }
        egui::Panel::bottom("bench-input").show(ui, |ui| {
            let field = egui::TextEdit::multiline(&mut self.draft)
                .id(egui::Id::unique("bench-input-field"))
                .desired_rows(3)
                .desired_width(f32::INFINITY);
            let response = ui.add(field);
            if mode == TYPING {
                response.request_focus();
            }
        });
        let thread = ThreadId::new("thr").expect("thread id");
        let transcript = ui.make_persistent_id(SALT);
        self.scroll_area = Some(ui.make_persistent_id(egui::IdSalt::new(SALT)));
        // Every fourth call that ends a group: the others of the ids name no group.
        for (run, index) in self
            .calls
            .drain(..)
            .filter(|(_, index)| index.is_multiple_of(4))
        {
            let open = transcript.with(("tools-open", run.as_str(), index));
            ui.data_mut(|data| data.insert_temp(open, true));
        }
        if let Some(offset) = self.scroll_to {
            ui.data_mut(|data| {
                data.insert_temp(transcript.with("view-offset"), offset);
                data.insert_temp(transcript.with("view-moved"), true);
            });
        }
        let target = Target::Thread(thread.clone());
        let find = self.find.frame(&target);
        let mut effects: Vec<Effect> = Vec::new();
        render_transcript(
            ui,
            &mut self.requested,
            TranscriptView {
                cache: &self.cache,
                scope: Scope::Thread(&thread),
                base: None,
                chips: None,
                branch: None,
                find: find.as_ref(),
                inline: None,
            },
            |_| {},
            |_, _| {},
            &mut effects,
            false,
        );
        if let Some(find) = find {
            self.find.end_frame(ui.ctx(), find);
        }
    }
}

impl Cache {
    /// A committed row after the others, as the event of its commit adds it.
    fn append(&mut self, row: CommittedMessage) {
        self.revisions
            .threads
            .entry("thr".to_owned())
            .or_default()
            .update(&row);
        self.history
            .get_mut("thr")
            .expect("the history was seeded")
            .push(row);
    }
}

fn totals_json(totals: &FrameTotals) -> Value {
    json!({
        "passes": totals.passes,
        "inside": totals.inside,
        "unknown_outside": totals.unknown_outside,
        "skipped": totals.skipped,
        "forced": totals.forced,
        "coordinate_miss": totals.coordinate_miss,
        "top_same": totals.top_same,
        "band_same": totals.band_same,
        "neither": totals.neither,
    })
}

fn kinds_json(totals: &FrameTotals) -> Value {
    let kinds: Map<String, Value> = UnitKind::ALL
        .iter()
        .zip(&totals.kinds)
        .map(|(kind, totals)| {
            let value = json!({
                "units": totals.units, "skipped": totals.skipped, "ms": totals.ms,
            });
            (kind.name().to_owned(), value)
        })
        .collect();
    Value::Object(kinds)
}

/// Row `i` of a history of `rows` rows; `i >= rows` is a row appended to it. The roles and
/// lengths of each size are fixed counts in a fixed permutation, and the text is generated.
fn message(i: usize, rows: usize, options: Options) -> CommittedMessage {
    let k = i * 421 % rows;
    let (role, len) = if i >= rows {
        ("assistant", 300)
    } else if i == rows - 1 {
        ("assistant", 400)
    } else {
        match rows {
            357 => match k {
                0..253 => ("tool", 530),
                253..301 => ("turn_boundary", 0),
                _ => ("assistant", 340),
            },
            9852 => match k {
                0..3799 => ("tool", 1200),
                3799..5590 => ("reasoning", 370),
                5590..7420 => ("turn_boundary", 0),
                7420..9520 => ("assistant", 900),
                _ => ("notice", 360),
            },
            _ => match k {
                0..340 => ("tool", 320),
                340..508 => ("assistant", 870),
                508..642 => ("turn_boundary", 0),
                _ => ("error", 410),
            },
        }
    };
    let mut text = format!(
        "Result {i} **details** `src/lib.rs` {}",
        "the next item was checked against the expected value. ".repeat(30)
    );
    text.truncate(len);
    let fence_every = match rows {
        357 => 7,
        9852 => 43,
        _ => 41,
    };
    if role == "assistant" && i.is_multiple_of(fence_every) {
        text.push_str("\n```rust\nfn example() { println!(\"test\"); }\n```\n");
    }
    if i.is_multiple_of(23) && len > 0 {
        text.push_str(" needle");
    }
    let content = if options.detached && role == "assistant" && i.is_multiple_of(3) {
        let total = text.len().to_string();
        json!({"type": "body", "payload": {"body_id": format!("bench-{i}"), "total_bytes": total}})
    } else {
        json!({"type": "inline", "payload": {"text": text}})
    };
    // A call of a run of its own has no reply after it, so its group stays unfolded.
    let run = if options.tool_states && role == "tool" && k.is_multiple_of(20) {
        format!("stopped-{i}")
    } else {
        "r".to_owned()
    };
    let mut row = json!({
        "thread": "thr", "run": run, "index": i.to_string(), "role": role, "content": content,
    });
    if role == "tool" {
        row["tool"] = json!({
            "tool_name": "run_js", "call_id": format!("c{i}"),
            "input_summary": format!("read file {i}"), "status": "succeeded",
        });
    }
    serde_json::from_value(row).expect("a committed message")
}
