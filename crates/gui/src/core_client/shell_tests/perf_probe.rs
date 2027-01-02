//! Ignored native-GUI measurement probe; it records timings and makes no performance assertions.
//!
//! `cargo nextest run --cargo-profile release -p gui --lib -E 'test(perf_probe)' --run-ignored only --no-capture`
use super::*;
use crate::core_client::transcript::{WindowMetrics, window_metrics};
use std::time::Instant;
use workbench_protocol::{
    ids::{RunId, ThreadId},
    namespaces::conversation::ComposingPreview,
    views::{RunPhase, ThreadState},
};

const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);
const WARMUP_FRAMES: usize = 8;
const MEASURED_FRAMES: usize = 40;

struct Samples {
    run_ui_ms: Vec<f64>,
    tessellate_ms: Vec<f64>,
    passes: Vec<usize>,
    primitives: Vec<usize>,
    window: Vec<WindowMetrics>,
}

fn millis(duration: std::time::Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn percentile(values: &[f64], percentile: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[((sorted.len() - 1) as f64 * percentile).round() as usize]
}

fn markdown_body() -> String {
    let mut body = String::from(
        "## Rendering notes\n\n\
         This is a representative assistant response with enough prose to wrap at the test width.\n\n\
         - Preserve the **stable layout** while new content arrives.\n\
         - Keep `source.rs` and [the report](https://example.invalid/report) readable.\n\n\
         ```rust\n\
         fn render_row(row: &Row) -> bool {\n\
             row.visible && row.height > 0.0\n\
         }\n\
         ```\n\n\
         The same paragraph follows the code sample and remains part of the Markdown document.\n\n",
    );
    const PADDING: &str = "Additional prose keeps this response close to one kilobyte without changing its structure. ";
    while body.len() + PADDING.len() <= 1024 {
        body.push_str(PADDING);
    }
    body.push_str(&PADDING[..1024 - body.len()]);
    body
}

fn mixed_history(rows: u64) -> Vec<CommittedMessage> {
    let markdown = markdown_body();
    (0..rows)
        .map(|index| match index % 4 {
            0 => message(
                index,
                "user",
                &format!("Please inspect item {index} and summarize the result."),
            ),
            1 => message(
                index,
                "tool",
                &format!("exit code: 0\nsrc/file_{index}.rs:42: result"),
            ),
            2 => message(index, "assistant", &markdown),
            _ => message(index, "assistant", &format!("Completed item {index}.")),
        })
        .collect()
}

fn repeated_history(rows: u64, markdown: bool) -> Vec<CommittedMessage> {
    let body = markdown_body();
    let body = if markdown {
        body
    } else {
        body.replace(['#', '*', '`', '[', ']', '(', ')', '-'], "")
    };
    (0..rows)
        .map(|index| message(index, "assistant", &body))
        .collect()
}

fn quiet(shared: &mut Shared) {
    shared.cache.questions.clear();
    shared.cache.approvals.clear();
    for thread in shared.cache.threads.values_mut() {
        thread.state = ThreadState::Idle;
    }
    for run in shared.cache.runs.values_mut() {
        run.phase = RunPhase::Done;
    }
}

fn screen_with_history(rows: Vec<CommittedMessage>, running: bool) -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(SIZE, local, |shared| {
        quiet(shared);
        shared.cache.seed_history("thr-1", rows);
        if running {
            shared.cache.threads.get_mut("thr-1").unwrap().state = ThreadState::Running;
            shared.cache.runs.get_mut("run-1").unwrap().phase = RunPhase::Running;
        }
    });
    screen.settle();
    screen
}

fn sample_frames(screen: &mut Screen, wheel: bool, update: impl FnMut(usize)) -> Samples {
    let ctx = screen.harness.ctx.clone();
    let state = screen.harness.state_mut();
    let mut time = 1000.0;
    let mut samples = Samples {
        run_ui_ms: Vec::with_capacity(MEASURED_FRAMES),
        tessellate_ms: Vec::with_capacity(MEASURED_FRAMES),
        passes: Vec::with_capacity(MEASURED_FRAMES),
        primitives: Vec::with_capacity(MEASURED_FRAMES),
        window: Vec::with_capacity(MEASURED_FRAMES),
    };
    let input = if wheel { Input::Wheel } else { Input::None };
    run_frames(
        &ctx,
        state,
        &mut time,
        WARMUP_FRAMES,
        Input::None,
        |_| {},
        None,
    );
    run_frames(
        &ctx,
        state,
        &mut time,
        MEASURED_FRAMES,
        input,
        update,
        Some(&mut samples),
    );
    samples
}

/// What arrives with each measured frame.
#[derive(Clone, Copy, PartialEq)]
enum Input {
    None,
    Wheel,
    Text,
}

fn run_frames(
    ctx: &egui::Context,
    screen: &mut CoreClientScreen,
    time: &mut f64,
    count: usize,
    arriving: Input,
    mut update: impl FnMut(usize),
    mut samples: Option<&mut Samples>,
) {
    for frame in 0..count {
        update(frame);
        *time += 1.0 / 60.0;
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)),
            time: Some(*time),
            focused: true,
            ..Default::default()
        };
        if arriving == Input::Text {
            input.events.push(egui::Event::Text("x".to_owned()));
        }
        if arriving == Input::Wheel {
            input.events.extend([
                egui::Event::PointerMoved(egui::pos2(760.0, 440.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, 34.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        let mut completed_passes = 0;
        let started = Instant::now();
        let mut output = ctx.run_ui(input, |ui| {
            completed_passes += 1;
            screen.ui(ui);
        });
        let run_ui = started.elapsed();
        // There is no renderer to upload textures to.
        output.textures_delta.clear();
        let started = Instant::now();
        let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
        let tessellate = started.elapsed();
        std::hint::black_box(&primitives);
        if let Some(samples) = samples.as_deref_mut() {
            samples.run_ui_ms.push(millis(run_ui));
            samples.tessellate_ms.push(millis(tessellate));
            samples.passes.push(completed_passes);
            samples.primitives.push(primitives.len());
            samples.window.push(window_metrics(ctx));
        }
    }
}

fn report(label: &str, samples: &Samples) {
    let pass_mean = samples.passes.iter().sum::<usize>() as f64 / samples.passes.len() as f64;
    let primitive_mean =
        samples.primitives.iter().sum::<usize>() as f64 / samples.primitives.len() as f64;
    println!(
        "PERF_PROBE {label}: screen={:.0}x{:.0} warmup={WARMUP_FRAMES} frames={} \
         run_ui p50={:.2}ms p95={:.2}ms; \
         tessellate p50={:.2}ms p95={:.2}ms; completed passes/frame mean={:.2} min={} max={}; \
         tessellated primitives/frame mean={:.1}",
        SIZE.x,
        SIZE.y,
        samples.run_ui_ms.len(),
        percentile(&samples.run_ui_ms, 0.50),
        percentile(&samples.run_ui_ms, 0.95),
        percentile(&samples.tessellate_ms, 0.50),
        percentile(&samples.tessellate_ms, 0.95),
        pass_mean,
        samples.passes.iter().min().unwrap(),
        samples.passes.iter().max().unwrap(),
        primitive_mean,
    );
    let mean = |field: fn(&WindowMetrics) -> usize| {
        samples.window.iter().map(field).sum::<usize>() as f64 / samples.window.len() as f64
    };
    println!(
        "PERF_WINDOW {label}: inside={:.1} unknown_outside={:.1} skipped={:.1} \
         horizontal={:.1} clipped_code={:.1} tables={:.1} images={:.1} growth={:.1} coordinate_miss={:.1} height_miss={:.1} \
         key_miss={:.1} overwrites={} over_one_pixel={} cold={} env_changed={}",
        mean(|s| s.inside),
        mean(|s| s.unknown_outside),
        mean(|s| s.skipped),
        mean(|s| s.horizontal_scroll),
        mean(|s| s.clipped_code),
        mean(|s| s.tables),
        mean(|s| s.images),
        mean(|s| s.horizontal_growth),
        mean(|s| s.coordinate_miss),
        mean(|s| s.touch_height_miss),
        mean(|s| s.key_miss),
        samples.window.iter().map(|s| s.overwrites).sum::<usize>(),
        samples
            .window
            .iter()
            .map(|s| s.over_one_pixel)
            .sum::<usize>(),
        samples.window.iter().filter(|s| s.cold).count(),
        samples
            .window
            .iter()
            .filter(|s| s.environment_changed)
            .count(),
    );
}

fn measure(label: &str, rows: Vec<CommittedMessage>, a11y: bool) {
    let mut screen = screen_with_history(rows, false);
    if a11y {
        screen.harness.ctx.enable_accesskit();
    } else {
        screen.harness.ctx.disable_accesskit();
    }
    let samples = sample_frames(&mut screen, false, |_| {});
    report(label, &samples);
}

/// Typing in the real composer while a committed reply arrives in every frame (the frames of
/// `input_busy`, timed).
#[test]
#[ignore = "measurement"]
fn perf_probe_typing_while_replies_arrive() {
    let mut screen = super::input_busy::busy_screen();
    screen.harness.ctx.disable_accesskit();
    let ctx = screen.harness.ctx.clone();
    let shared = screen.shared.clone();
    let mut time = 1000.0;
    let mut samples = Samples {
        run_ui_ms: Vec::new(),
        tessellate_ms: Vec::new(),
        passes: Vec::new(),
        primitives: Vec::new(),
        window: Vec::new(),
    };
    let mut index = 600;
    for (frames, measured) in [(WARMUP_FRAMES, false), (MEASURED_FRAMES, true)] {
        run_frames(
            &ctx,
            screen.harness.state_mut(),
            &mut time,
            frames,
            Input::Text,
            |_| {
                super::input_busy::commit_reply(&mut shared.lock().unwrap(), index);
                index += 1;
            },
            measured.then_some(&mut samples),
        );
    }
    assert_eq!(
        screen.draft("thr-1").len(),
        WARMUP_FRAMES + MEASURED_FRAMES,
        "every typed character is in the draft"
    );
    report("input-busy/600/a11y-off", &samples);
}

#[test]
#[ignore = "measurement"]
fn perf_probe_fixed_history_and_growing_tail() {
    for rows in [0, 50, 250, 1000] {
        measure(
            &format!("mixed/{rows}/a11y-off"),
            mixed_history(rows),
            false,
        );
    }
    measure("markdown/250/a11y-off", repeated_history(250, true), false);
    measure("plain/250/a11y-off", repeated_history(250, false), false);
    for (label, rows) in [
        ("wheel/mixed/1000/a11y-off", mixed_history(1000)),
        ("wheel/plain/1000/a11y-off", repeated_history(1000, false)),
    ] {
        let mut screen = screen_with_history(rows, false);
        screen.harness.ctx.disable_accesskit();
        let samples = sample_frames(&mut screen, true, |_| {});
        report(label, &samples);
    }
    for rows in [250, 1000] {
        measure(&format!("mixed/{rows}/a11y-on"), mixed_history(rows), true);
    }

    let mut screen = screen_with_history(mixed_history(250), true);
    screen.harness.ctx.disable_accesskit();
    let shared = screen.shared.clone();
    let thread = ThreadId::new("thr-1").unwrap();
    let run = RunId::new("run-1").unwrap();
    let mut preview = String::new();
    let samples = sample_frames(&mut screen, false, |frame| {
        preview.push_str(&format!("reply line {frame}\n"));
        shared.lock().unwrap().cache.replace_composing(
            thread.clone(),
            run.clone(),
            Some(ComposingPreview {
                text: Some(preview.clone()),
                ..Default::default()
            }),
        );
    });
    report("growing-tail/250/a11y-off", &samples);
}
