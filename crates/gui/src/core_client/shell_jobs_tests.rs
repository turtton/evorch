use super::*;
use egui_kittest::{Harness, kittest::Queryable};
use std::time::{Duration, Instant};
fn job(run: &str, uid: &str, state: ShellJobState) -> ShellJobView {
    ShellJobView {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new(run).unwrap(),
        job_uid: uid.into(),
        handle: "job-1".into(),
        source_call_id: Some("start".into()),
        command: Some("cargo check".into()),
        state,
        exit_code: (state == ShellJobState::Completed).then_some(0),
    }
}
fn output(run: &str, uid: &str, offset: u64, chunk: &str) -> ExecutionEvent {
    ExecutionEvent::ShellJobOutput {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new(run).unwrap(),
        job_uid: uid.into(),
        offset,
        chunk: chunk.into(),
    }
}
fn reply(run: &str, uid: &str, chunk: &str) -> ShellOutput {
    ShellOutput {
        thread: ThreadId::new("thread").unwrap(),
        run: RunId::new(run).unwrap(),
        job_uid: uid.into(),
        available_from: 0,
        offset: 0,
        chunk: chunk.into(),
        output_end: chunk.len() as u64,
    }
}
#[test]
fn tail_deduplicates_overlaps_marks_gaps_and_caps_utf8_bytes() {
    let mut tail = Tail::default();
    for (offset, chunk) in [(0, "abc"), (0, "abc"), (1, "bcde")] {
        tail.append(offset, chunk);
    }
    assert_eq!(tail.text, "abcde");
    assert!(!tail.gap);
    tail.append(10, "界z");
    assert_eq!(tail.text, "界z");
    assert!(tail.gap);
    let huge = "界".repeat(MAX_SHELL_TAIL_BYTES);
    tail.append(14, &huge);
    assert!(tail.text.len() <= MAX_SHELL_TAIL_BYTES);
    assert_eq!(tail.offset + tail.text.len() as u64, tail.end);
    let text = tail.text.clone();
    tail.append(u64::MAX, "bad");
    assert_eq!(tail.text, text);
}
#[test]
fn selection_reads_once_and_stale_reply_cannot_cross_run_or_session() {
    let mut catalog = JobCatalog::default();
    catalog.insert(job("run", "uid", ShellJobState::Running));
    catalog.insert(job("other", "uid", ShellJobState::Running));
    let thread = ThreadId::new("thread").unwrap();
    let mut panel = ShellJobsPanel::default();
    assert!(panel.request(Some(&thread), &catalog).is_none());
    panel.select((RunId::new("run").unwrap(), "uid".into()));
    let (generation, q) = panel.request(Some(&thread), &catalog).unwrap();
    assert_eq!(q.run.as_str(), "run");
    assert!(panel.request(Some(&thread), &catalog).is_none());
    panel.event(&output("other", "uid", 0, "wrong run"));
    assert!(panel.tail.text.is_empty());
    panel.event(&output("run", "uid", 3, "def"));
    panel.reply(generation, Ok(reply("run", "uid", "abcde")));
    assert_eq!(panel.tail.text, "abcdef"); // delayed read plus newer stream
    panel.reset();
    panel.reply(generation, Ok(reply("run", "uid", "stale")));
    assert!(panel.tail.text.is_empty());
    assert!(panel.request(Some(&thread), &catalog).is_some());
    panel.request(Some(&ThreadId::new("another-thread").unwrap()), &catalog);
    assert!(panel.selected.is_none());
    assert!(panel.tail.text.is_empty());
}
#[test]
fn terminal_catalog_uses_the_shared_count_bound_without_evicting_active_jobs() {
    let mut catalog = JobCatalog::default();
    catalog.insert(job("run", "active", ShellJobState::Running));
    for n in 0..MAX_RETAINED_SHELL_JOBS + 5 {
        catalog.insert(job("run", &format!("uid-{n}"), ShellJobState::Completed));
    }
    assert_eq!(catalog.jobs.len(), MAX_RETAINED_SHELL_JOBS + 1);
    assert!(
        catalog
            .jobs
            .contains_key(&(RunId::new("run").unwrap(), "active".into()))
    );
    assert!(
        !catalog
            .jobs
            .contains_key(&(RunId::new("run").unwrap(), "uid-0".into()))
    );
}
#[test]
fn panel_shows_command_state_exit_code_and_selected_live_output() {
    let thread = ThreadId::new("thread").unwrap();
    let mut catalog = JobCatalog::default();
    catalog.insert(job("run", "uid", ShellJobState::Completed));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(800.0, 500.0))
        .build_ui_state(
            move |ui, panel: &mut ShellJobsPanel| panel.render(ui, Some(&thread), &catalog),
            ShellJobsPanel::default(),
        );
    harness
        .get_by_label("exit 0 · seen — · job-1 · cargo check")
        .click();
    harness.run();
    harness
        .state_mut()
        .event(&output("run", "uid", 0, "hello from shell"));
    harness.run();
    harness.get_by_label("hello from shell");
}

#[test]
fn snapshot_then_changed_event_update_the_shell_catalog_once() {
    use crate::core_client::cache::Cache;
    use workbench_protocol::{
        events::{EventCursor, EventEnvelope, SnapshotItem, UiEvent},
        ids::SubscriptionId,
        wire::{InstanceEpoch, Sequence},
    };
    let mut cache = Cache::default();
    cache.snapshot(SnapshotItem::ShellJob(job(
        "run",
        "uid",
        ShellJobState::Running,
    )));
    cache.at(EventCursor {
        core_epoch: InstanceEpoch(1),
        sequence: Sequence(0),
    });
    let event = EventEnvelope {
        subscription_id: SubscriptionId::new("sub").unwrap(),
        cursor: EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(1),
        },
        caused_by_request_id: None,
        event: UiEvent::Execution(ExecutionEvent::ShellJobChanged {
            job: job("run", "uid", ShellJobState::Completed),
        }),
    };
    assert!(cache.event(event.clone()));
    assert!(cache.event(event));
    assert_eq!(cache.shell_jobs.jobs.len(), 1);
    let projected = cache.shell_jobs.jobs.values().next().unwrap();
    assert_eq!(projected.state, ShellJobState::Completed);
    assert_eq!(projected.exit_code, Some(0));
}
fn fake_clock() -> (Clock, std::sync::Arc<std::sync::Mutex<Instant>>) {
    let now = std::sync::Arc::new(std::sync::Mutex::new(Instant::now()));
    let shared = now.clone();
    (Clock::from_fn(move || *shared.lock().unwrap()), now)
}
fn key(run: &str, uid: &str) -> JobKey {
    (RunId::new(run).unwrap(), uid.into())
}
#[test]
fn list_summary_is_one_line_and_marks_what_was_cut() {
    assert_eq!(summary(Some("cargo check")), "cargo check");
    assert_eq!(summary(Some("\n  set -e \ncargo check\n")), "set -e…");
    let long = "x".repeat(SUMMARY_CHARS + 10);
    let cut = summary(Some(&long));
    assert_eq!(cut.chars().count(), SUMMARY_CHARS + 1);
    assert!(cut.ends_with('…'));
    assert_eq!(summary(None), "command unavailable");
}
#[test]
fn status_tells_running_from_ended_and_success_from_failure() {
    let with = |state, exit_code| {
        let mut j = job("run", "uid", state);
        j.exit_code = exit_code;
        status(&j)
    };
    assert_eq!(
        with(ShellJobState::Running, None),
        ("running".into(), Tone::Running)
    );
    assert_eq!(
        with(ShellJobState::Completed, Some(0)),
        ("exit 0".into(), Tone::Success)
    );
    assert_eq!(
        with(ShellJobState::Completed, Some(2)),
        ("exit 2".into(), Tone::Failure)
    );
    assert_eq!(
        with(ShellJobState::Failed, None),
        ("failed".into(), Tone::Failure)
    );
    assert_eq!(
        with(ShellJobState::TimedOut, None),
        ("timed out".into(), Tone::Failure)
    );
    assert_eq!(
        with(ShellJobState::Cancelled, None),
        ("cancelled".into(), Tone::Stopped)
    );
    assert_eq!(
        with(ShellJobState::Interrupted, None),
        ("interrupted".into(), Tone::Stopped)
    );
}
#[test]
fn duration_runs_while_running_stops_at_the_end_and_is_unknown_for_unseen_starts() {
    let (clock, now) = fake_clock();
    let mut catalog = JobCatalog::with_clock(clock);
    catalog.insert(job("run", "live", ShellJobState::Running));
    assert_eq!(catalog.duration(&key("run", "live")), Some(Duration::ZERO));
    *now.lock().unwrap() += Duration::from_secs(5);
    catalog.insert(job("run", "live", ShellJobState::Running)); // a repeat keeps the start
    assert_eq!(
        catalog.duration(&key("run", "live")),
        Some(Duration::from_secs(5))
    );
    *now.lock().unwrap() += Duration::from_secs(7);
    catalog.insert(job("run", "live", ShellJobState::Completed));
    *now.lock().unwrap() += Duration::from_secs(100);
    assert_eq!(
        catalog.duration(&key("run", "live")),
        Some(Duration::from_secs(12))
    );
    catalog.insert(job("run", "late", ShellJobState::Completed));
    assert_eq!(catalog.duration(&key("run", "late")), None);
}
const SCRIPT: &str = "set -e\ncargo build\ncargo test";
/// A running job with a three-line script, a finished one, and one first seen already
/// stopped (as from a snapshot), 65 s after the first two started.
fn mixed_catalog() -> JobCatalog {
    let (clock, now) = fake_clock();
    let mut catalog = JobCatalog::with_clock(clock);
    let mut live = job("run", "live", ShellJobState::Running);
    live.command = Some(SCRIPT.into());
    catalog.insert(live);
    catalog.insert(job("run", "done", ShellJobState::Running));
    *now.lock().unwrap() += Duration::from_secs(65);
    catalog.insert(job("run", "done", ShellJobState::Completed));
    catalog.insert(job("run", "late", ShellJobState::Interrupted));
    catalog
}
const LIVE_ROW: &str = "running · seen 1m 5s · job-1 · set -e…";
fn panel_harness(catalog: JobCatalog, width: f32) -> Harness<'static, ShellJobsPanel> {
    let thread = ThreadId::new("thread").unwrap();
    Harness::builder()
        .with_size(egui::vec2(width, 300.0))
        .build_ui_state(
            move |ui, panel: &mut ShellJobsPanel| panel.render(ui, Some(&thread), &catalog),
            ShellJobsPanel::default(),
        )
}
#[test]
fn list_row_is_one_line_with_status_and_observed_time_and_detail_holds_the_whole_script() {
    let mut harness = panel_harness(mixed_catalog(), 800.0);
    harness.get_by_label(LIVE_ROW);
    harness.get_by_label("exit 0 · seen 1m 5s · job-1 · cargo check");
    harness.get_by_label("interrupted · seen — · job-1 · cargo check");
    assert!(harness.query_by_label(SCRIPT).is_none());
    harness.get_by_label(LIVE_ROW).click();
    harness.run();
    harness.get_by_label(SCRIPT);
    harness.get_by_label("seen 1m 5s");
    harness.get_by_label("job-1");
    harness
        .get_by_label("interrupted · seen — · job-1 · cargo check")
        .click();
    harness.run();
    harness.get_by_label("seen —");
}
// Given: a 220 pt panel and long commands / When: the rows are drawn
// Then: each row stays one line high, and the text actually shown (laid out with the row's
// own width) keeps the status and the observed time whole, cutting only handle and command.
#[test]
fn in_a_narrow_panel_status_and_time_stay_whole_and_only_the_command_is_cut() {
    use crate::theme::style::visuals_for;
    let mut catalog = mixed_catalog();
    let mut failed = job("run", "failed", ShellJobState::Completed);
    failed.exit_code = Some(127);
    failed.command = Some("x".repeat(500));
    catalog.insert(failed);
    let mut long = job("run", "long", ShellJobState::Running);
    long.command = Some("y".repeat(500));
    catalog.insert(long);
    let views: Vec<_> = catalog.jobs.values().cloned().collect();
    let durations: Vec<_> = catalog
        .jobs
        .keys()
        .map(|key| catalog.duration(key))
        .collect();
    let mut harness = panel_harness(catalog, 220.0);
    harness.run();
    let visuals = visuals_for(crate::theme::style::ThemePreset::Graphite);
    let style = harness.ctx.global_style();
    let font = egui::TextStyle::Button.resolve(&style);
    let mut height = None;
    for (view, duration) in views.iter().zip(durations) {
        let full = row_job(font.clone(), &visuals, egui::Color32::WHITE, view, duration);
        let label = full.text.clone();
        let node = harness.get_by_label(&label);
        let rect = node.rect();
        assert_eq!(*height.get_or_insert(rect.height()), rect.height());
        let mut cut = full.clone();
        cut.wrap = egui::text::TextWrapping::truncate_at_width(
            rect.width() - 2.0 * style.spacing.button_padding.x,
        );
        let galley = harness.ctx.fonts_mut(|fonts| fonts.layout_job(cut));
        let shown = galley.rows[0].row.text();
        let (status, _) = status(view);
        let head = format!("{status} · {}", seen(duration));
        assert!(shown.starts_with(&head), "{shown:?} cuts {head:?}");
    }
    harness.get_by_label_contains("exit 127 ").click();
    harness.run();
    for label in ["exit 127", "seen —", "job-1"] {
        let right = harness.get_by_label(label).rect().right();
        assert!(right <= 220.0, "{label} sticks out of the panel: {right}");
    }
}
/// WCAG-style contrast ratio between two opaque colours.
fn contrast(a: egui::Color32, b: egui::Color32) -> f32 {
    let lum = |c: egui::Color32| {
        let lin = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    };
    let (x, y) = (lum(a) + 0.05, lum(b) + 0.05);
    x.max(y) / x.min(y)
}
// Given: every preset's status colours / When: a row is selected
// Then: each status and the row text stay readable on the selected row's fill, which is
// not the theme's selection fill (the accent in Graphite, the warning colour in High Contrast).
#[test]
fn status_stays_readable_on_the_selected_row_in_every_theme() {
    use crate::theme::style::{ThemePreset, visuals_for};
    for preset in [
        ThemePreset::Graphite,
        ThemePreset::HighContrast,
        ThemePreset::TokyoNight,
    ] {
        let (visuals, palette) = (visuals_for(preset), preset.palette());
        let fill = selected_fill(&palette);
        for tone in [Tone::Running, Tone::Success, Tone::Failure, Tone::Stopped] {
            let ratio = contrast(tone_color(&visuals, tone), fill);
            assert!(ratio >= 3.0, "{tone:?} on the selected row: {ratio}");
        }
        let ratio = contrast(palette.TEXT, fill);
        assert!(ratio >= 3.0, "row text on the selected row: {ratio}");
    }
}
// Given: the product themes / When: the running or the interrupted job is selected
// Then: the frame is saved to `EVORCH_CORE_CLIENT_CAPTURE` with `-<preset>-<job>-<width>` on the
// stem, when that variable is set.
#[test]
fn selected_row_capture_in_every_theme() {
    use crate::theme::style::{ThemePreset, install_preset};
    let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") else {
        return;
    };
    let rows = [
        ("running", LIVE_ROW),
        ("interrupted", "interrupted · seen — · job-1 · cargo check"),
    ];
    for (name, preset) in [
        ("graphite", ThemePreset::Graphite),
        ("high-contrast", ThemePreset::HighContrast),
        ("tokyo-night", ThemePreset::TokyoNight),
    ] {
        for ((job, row), width) in rows.iter().flat_map(|&r| [(r, 460.0), (r, 220.0)]) {
            let mut harness = panel_harness(mixed_catalog(), width);
            install_preset(&harness.ctx, preset);
            harness.run();
            harness.get_by_label(row).click();
            harness.run();
            let mut path = std::path::PathBuf::from(&path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            path.set_file_name(format!("{stem}-{name}-{job}-{width}.png"));
            harness.render().unwrap().save(path).unwrap();
        }
    }
}
