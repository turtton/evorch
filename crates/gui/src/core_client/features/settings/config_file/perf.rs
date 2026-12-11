//! Frame-time measurements of the Config file text box against the plain `TextEdit` it replaced
//! (spec CFG-PERF). They only print a table and never fail: a wall-clock bound has no place in
//! a test that CI judges (see the test policy), so the table goes into the pull request.
//!
//! ```sh
//! cargo nextest run -p gui --lib --run-ignored only --no-capture config_file::perf
//! cargo nextest run -p gui --release --lib --run-ignored only --no-capture config_file::perf
//! ```
use std::time::Duration;
use web_time::Instant;

use egui::accesskit::Role;
use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::namespaces::settings::MAX_DOCUMENT_BYTES;

use super::editor::Editor;

const SAMPLES: usize = 100;
const FIRST_FRAME_RUNS: usize = 7;

struct Boxed {
    editor: Editor,
    text: String,
}

/// A settings-file-like text of about `bytes` bytes.
fn synthetic(bytes: usize) -> String {
    let mut text = String::from("version = 3\n# Synthetic settings for the frame-time table.\n");
    let mut at = 0;
    while text.len() < bytes {
        text.push_str(&format!(
            "\n[providers.\"lab-{at}\"]\nbase_url = \"https://llm.example.test/v1\" # endpoint\napi_protocol = \"openai-completions\"\nshow_quota = true\n"
        ));
        at += 1;
    }
    text.truncate(text.floor_char_boundary(bytes));
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn boxed(text: String) -> Harness<'static, Boxed> {
    Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, state: &mut Boxed| {
            egui::ScrollArea::vertical().show(ui, |ui| state.editor.show(ui, &mut state.text));
        },
        Boxed {
            editor: Editor::default(),
            text,
        },
    )
}

fn plain(text: String) -> Harness<'static, String> {
    Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, text: &mut String| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(text)
                        .code_editor()
                        .desired_width(f32::INFINITY),
                );
            });
        },
        text,
    )
}

fn timed<T>(run: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let out = run();
    (out, start.elapsed())
}

fn percentile(samples: &mut [Duration], percent: usize) -> Duration {
    samples.sort();
    samples[(samples.len() * percent / 100).min(samples.len() - 1)]
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// The frame that draws the text for the first time: the harness runs it while it is built, so the
/// build is what is timed (the same set-up cost sits in both sides of the comparison).
fn first_frame(bytes: usize) -> (Duration, Duration) {
    let (mut with, mut without) = (Vec::new(), Vec::new());
    for _ in 0..FIRST_FRAME_RUNS {
        let text = synthetic(bytes);
        without.push(timed(|| plain(text.clone())).1);
        with.push(timed(|| boxed(text)).1);
    }
    (percentile(&mut with, 50), percentile(&mut without, 50))
}

/// The frame after one typed character, for `SAMPLES` characters, as (p50, p95).
fn typing(bytes: usize) -> ((Duration, Duration), (Duration, Duration)) {
    // Leave room for the typed characters under the limit that is being measured.
    let bytes = bytes.min(MAX_DOCUMENT_BYTES - SAMPLES - 64);
    let mut harness = boxed(synthetic(bytes));
    harness.get_by_role(Role::MultilineTextInput).focus();
    harness.run_steps(4);
    let mut with = Vec::new();
    for _ in 0..SAMPLES {
        harness.event(egui::Event::Text("l".into()));
        with.push(timed(|| harness.step()).1);
    }
    let mut harness = plain(synthetic(bytes));
    harness.get_by_role(Role::MultilineTextInput).focus();
    harness.run_steps(4);
    let mut without = Vec::new();
    for _ in 0..SAMPLES {
        harness.event(egui::Event::Text("l".into()));
        without.push(timed(|| harness.step()).1);
    }
    (
        (percentile(&mut with, 50), percentile(&mut with, 95)),
        (percentile(&mut without, 50), percentile(&mut without, 95)),
    )
}

/// From the character that makes a candidate to the frame that shows it.
fn first_list(bytes: usize) -> Duration {
    let bytes = bytes.min(MAX_DOCUMENT_BYTES - 64);
    let mut text = synthetic(bytes);
    text.push_str("[diagnosti");
    let mut harness = boxed(text);
    harness.get_by_role(Role::MultilineTextInput).focus();
    harness.run_steps(4);
    harness.event(egui::Event::Text("c".into()));
    let mut total = Duration::ZERO;
    for _ in 0..6 {
        total += timed(|| harness.step()).1;
        if harness.query_by_label("diagnostics").is_some() {
            return total;
        }
    }
    panic!("the list never showed");
}

#[test]
#[ignore = "measurement: prints the frame-time table of the spec (CFG-PERF)"]
fn frame_times_against_the_plain_text_box() {
    println!(
        "profile: {}",
        if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        }
    );
    println!(
        "| size | (a) first frame: box / plain / increase (ms) | (b) typed char p50: box / plain (ms) | (b) p95: box / plain / increase (ms) | (c) first list (ms) |"
    );
    println!("|---|---|---|---|---|");
    for kib in [4_usize, 32, 128] {
        let bytes = kib * 1024;
        let (first_with, first_without) = first_frame(bytes);
        let (with, without) = typing(bytes);
        let list = first_list(bytes);
        println!(
            "| {kib} KiB | {:.2} / {:.2} / {:+.2} | {:.2} / {:.2} | {:.2} / {:.2} / {:+.2} | {:.2} |",
            ms(first_with),
            ms(first_without),
            ms(first_with) - ms(first_without),
            ms(with.0),
            ms(without.0),
            ms(with.1),
            ms(without.1),
            ms(with.1) - ms(without.1),
            ms(list),
        );
    }
}
