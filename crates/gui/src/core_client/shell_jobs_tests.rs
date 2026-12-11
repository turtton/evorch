use super::*;
use egui_kittest::{Harness, kittest::Queryable};
use std::time::Duration;
use web_time::Instant;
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
        observed_seq: 0,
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
        .allow_missing_glyphs()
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
        .allow_missing_glyphs()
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
// Given: every state the core can report, with a known and an unknown observed time, and a
// long command / When: a row is laid out at the width a 220 pt panel gives it
// Then: the status and the time are whole and fit before the command, and the row height does
// not change; the detail of a failed job (exit code included) stays inside the panel.
#[test]
fn in_a_narrow_panel_every_state_and_time_stay_whole_and_only_the_command_is_cut() {
    use crate::theme::style::{ThemePreset, visuals_for};
    let (clock, now) = fake_clock();
    let mut catalog = JobCatalog::with_clock(clock);
    let states = [
        (ShellJobState::Completed, Some(0)),
        (ShellJobState::Completed, Some(127)),
        (ShellJobState::Failed, Some(127)),
        (ShellJobState::Failed, None),
        (ShellJobState::TimedOut, None),
        (ShellJobState::Cancelled, None),
        (ShellJobState::Interrupted, None),
    ];
    let mut uid = 0;
    let mut add = |catalog: &mut JobCatalog, state, exit_code, known: Option<Duration>| {
        uid += 1;
        let mut j = job("run", &format!("uid-{uid}"), ShellJobState::Running);
        j.command = Some("x".repeat(500));
        j.exit_code = exit_code;
        if let Some(took) = known {
            catalog.insert(j.clone());
            *now.lock().unwrap() += took;
        }
        j.state = state;
        catalog.insert(j.clone());
        j
    };
    let mut jobs = Vec::new();
    for took in [
        Some(Duration::from_secs(65)),
        Some(Duration::from_secs(43_140)),
        None,
    ] {
        for (state, code) in states {
            jobs.push(add(&mut catalog, state, code, took));
        }
    }
    let live = add(
        &mut catalog,
        ShellJobState::Running,
        None,
        Some(Duration::ZERO),
    );
    *now.lock().unwrap() += Duration::from_secs(65);
    jobs.push(live);
    let durations: Vec<_> = jobs
        .iter()
        .map(|j| catalog.duration(&(j.run.clone(), j.job_uid.clone())))
        .collect();
    assert!(durations.iter().any(Option::is_none));

    let mut harness = panel_harness(
        {
            let mut one = JobCatalog::default();
            one.insert(jobs[0].clone());
            one
        },
        220.0,
    );
    harness.run();
    let ctx = harness.ctx.clone();
    let font = egui::TextStyle::Button.resolve(&ctx.global_style());
    let visuals = visuals_for(ThemePreset::Graphite);
    let palette = ThemePreset::Graphite.palette();
    let probe = Row::layout(
        &ctx,
        &font,
        &|tone| tone_color(&palette, &visuals, tone),
        egui::Color32::WHITE,
        &jobs[0],
        None,
        0.0,
    );
    let width = harness.get_by_label(&probe.label).rect().width();
    let mut height = None;
    // A running job whose start was not observed cannot come from the catalog, but the row must
    // still fit it.
    let mut cases: Vec<_> = jobs.iter().cloned().zip(durations).collect();
    cases.push((job("run", "unseen", ShellJobState::Running), None));
    for (view, duration) in &cases {
        let (view, duration) = (view, *duration);
        let row = Row::layout(
            &ctx,
            &font,
            &|tone| tone_color(&palette, &visuals, tone),
            egui::Color32::WHITE,
            view,
            duration,
            width,
        );
        let (status, _) = status(view);
        assert_eq!(row.status.rows[0].row.text(), status);
        assert_eq!(row.seen.rows[0].row.text(), seen(duration));
        assert!(
            row.fixed_width() <= width,
            "{}: status and time need {} of {width}",
            row.label,
            row.fixed_width()
        );
        assert!(
            row.tail.is_some(),
            "{}: no room is left for the command",
            row.label
        );
        assert_eq!(*height.get_or_insert(row.height()), row.height());
    }

    let mut failed = job("run", "failed", ShellJobState::Failed);
    failed.exit_code = Some(127);
    let mut catalog = JobCatalog::default();
    catalog.insert(failed);
    let mut harness = panel_harness(catalog, 220.0);
    harness.run();
    harness.get_by_label_contains("failed · seen —").click();
    harness.run();
    for label in ["failed", "exit 127", "seen —", "job-1"] {
        let rect = harness.get_by_label(label).rect();
        assert!(
            rect.right() <= 220.0,
            "{label} sticks out of the panel: {rect:?}"
        );
    }
}
// Given: a running job with a long command, a clock moved across the places where the observed
//        time gains a digit or a unit (up to ten days), at the width of a wide and of a narrow
//        (220 pt) panel, in the fonts egui brings and in the ones the app installs
// Then: the handle and the command start at the same place and the row is as high at every
//       time; the status and the time are whole, and neither the time nor the status overlaps
//       the handle; while the time fits in what the width leaves it besides the handle, the
//       command is elided at the same place too; a job that ended keeps its time right before
//       the command
#[test]
fn a_running_rows_command_does_not_move_with_the_observed_time() {
    let (clock, now) = fake_clock();
    let start = *now.lock().unwrap();
    let mut catalog = JobCatalog::with_clock(clock);
    let mut live = job("run", "live", ShellJobState::Running);
    live.command = Some("cargo build --workspace --all-targets --release && cargo test".into());
    catalog.insert(live.clone());
    let key = key("run", "live");
    let times = [
        (400, "seen 400ms"),
        (999, "seen 999ms"),
        (1_000, "seen 1.0s"),
        (9_900, "seen 9.9s"),
        (10_000, "seen 10.0s"),
        (59_900, "seen 59.9s"),
        (60_000, "seen 1m"),
        (65_000, "seen 1m 5s"),
        (3_599_000, "seen 59m 59s"),
        (3_600_000, "seen 1h"),
        (86_399_000, "seen 23h 59m"),
        (86_400_000, "seen 1d"),
        (90_000_000, "seen 1d 1h"),
        (863_999_000, "seen 9d 23h 59m"),
        (950_399_000, "seen 10d 23h 59m"),
    ];
    let thread = ThreadId::new("thread").unwrap();
    let catalog = std::sync::Arc::new(catalog);
    let mut moved = Vec::new();
    for (width, product) in [(460.0, false), (220.0, false), (460.0, true), (220.0, true)] {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(width, 300.0))
            .build_ui_state(
                {
                    let catalog = catalog.clone();
                    let thread = thread.clone();
                    move |ui, panel: &mut ShellJobsPanel| {
                        if product {
                            crate::theme::install(ui.ctx());
                        }
                        panel.render(ui, Some(&thread), &catalog)
                    }
                },
                ShellJobsPanel::default(),
            );
        harness.run_steps(3);
        let ctx = harness.ctx.clone();
        let font = egui::TextStyle::Button.resolve(&ctx.global_style());
        let palette = crate::theme::style::ThemePreset::Graphite.palette();
        let visuals = crate::theme::style::visuals_for(crate::theme::style::ThemePreset::Graphite);
        let layout = |view: &ShellJobView, duration, row_width| {
            Row::layout(
                &ctx,
                &font,
                &|tone| tone_color(&palette, &visuals, tone),
                egui::Color32::WHITE,
                view,
                duration,
                row_width,
            )
        };
        // The width the list gives a row, as drawn.
        let row_width = harness
            .get_by_label_contains("running · seen")
            .rect()
            .width();
        let mut rows = Vec::new();
        for (ms, text) in times {
            *now.lock().unwrap() = start + Duration::from_millis(ms);
            harness.run();
            if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR")
                && !product
            {
                let name = format!("shell_panel_running_{width}_{}.png", text.replace(' ', "_"));
                harness
                    .render()
                    .unwrap()
                    .save(std::path::Path::new(&dir).join(name))
                    .unwrap();
            }
            let row = layout(&live, catalog.duration(&key), row_width);
            assert_eq!(row.seen.rows[0].row.text(), text);
            let seen_left = row_width - ROW_PAD - row.seen.size().x;
            let status_right = ROW_PAD + row.status.size().x;
            let tail_right = row.tail_offset() + row.tail.as_ref().map_or(0.0, |t| t.size().x);
            let case = format!("width {width} (app fonts: {product}), {text}");
            if status_right > row.tail_offset()
                || tail_right > seen_left
                || seen_left < status_right
            {
                moved.push(format!("{case}: the columns overlap or are cut"));
            }
            rows.push((
                text,
                row.tail_offset(),
                row.tail.as_ref().map(|tail| tail.size().x),
                row.height(),
                row.fixed_width() <= row_width,
                row.seen_slot,
            ));
        }
        let first = rows[0];
        for row in &rows {
            if (row.1, row.3) != (first.1, first.3) {
                moved.push(format!(
                    "width {width} (app fonts: {product}): at {} the command starts at {} and the row is {} high, at {} {} and {}",
                    row.0, row.1, row.3, first.0, first.1, first.3
                ));
            }
            // The elision moves only once the time is wider than the room it was given.
            let given = rows.iter().map(|r| r.5).fold(f32::MAX, f32::min);
            if row.5 <= given && row.2 != first.2 {
                moved.push(format!(
                    "width {width} (app fonts: {product}): at {} the command is elided at {:?}, at {} at {:?}",
                    row.0, row.2, first.0, first.2
                ));
            }
            if !row.4 {
                moved.push(format!(
                    "width {width} (app fonts: {product}): at {} the status and time do not fit the row",
                    row.0
                ));
            }
        }

        let mut done = live.clone();
        done.state = ShellJobState::Completed;
        let ended = layout(&done, Some(Duration::from_millis(400)), row_width);
        assert!(
            ended.seen_slot == ended.seen.size().x && !ended.running,
            "a job that ended is given no more room than its time takes"
        );
    }
    assert!(moved.is_empty(), "the command moved:\n{}", moved.join("\n"));
}

// Given: running rows in panels narrower than the 220 pt one, down to a floating window's
//        smallest, with a short and a long time, in the fonts egui brings and the app's
// Then: the time is aligned to the right edge where it fits beside the status and starts after
//       the status where it does not: it never starts inside the status
#[test]
fn in_a_very_narrow_panel_the_time_never_overlaps_the_status() {
    for product in [false, true] {
        let (clock, now) = fake_clock();
        let start = *now.lock().unwrap();
        let mut catalog = JobCatalog::with_clock(clock);
        let mut live = job("run", "live", ShellJobState::Running);
        live.command = Some("cargo build --workspace --all-targets --release".into());
        catalog.insert(live.clone());
        let key = key("run", "live");
        let thread = ThreadId::new("thread").unwrap();
        let catalog = std::sync::Arc::new(catalog);
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(220.0, 120.0))
            .build_ui_state(
                {
                    let catalog = catalog.clone();
                    move |ui, panel: &mut ShellJobsPanel| {
                        if product {
                            crate::theme::install(ui.ctx());
                        }
                        panel.render(ui, Some(&thread), &catalog)
                    }
                },
                ShellJobsPanel::default(),
            );
        harness.run_steps(3);
        let ctx = harness.ctx.clone();
        let font = egui::TextStyle::Button.resolve(&ctx.global_style());
        let palette = crate::theme::style::ThemePreset::Graphite.palette();
        let visuals = crate::theme::style::visuals_for(crate::theme::style::ThemePreset::Graphite);
        for width in [200.0, 160.0, 130.0, 110.0, 90.0, 60.0] {
            for ms in [400, 10_000, 3_599_000, 863_999_000] {
                *now.lock().unwrap() = start + Duration::from_millis(ms);
                let row = Row::layout(
                    &ctx,
                    &font,
                    &|tone| tone_color(&palette, &visuals, tone),
                    egui::Color32::WHITE,
                    &live,
                    catalog.duration(&key),
                    width,
                );
                let status_right = ROW_PAD + row.status.size().x;
                let seen_at = row.seen_offset(width);
                let case = format!("app fonts {product}, width {width}, {ms} ms");
                assert!(
                    seen_at >= status_right,
                    "{case}: the time starts inside the status"
                );
                let right_aligned = width - ROW_PAD - row.seen.size().x;
                if right_aligned >= status_right + row.gap {
                    assert_eq!(seen_at, right_aligned, "{case}: not at the right edge");
                } else {
                    assert_eq!(
                        seen_at,
                        status_right + row.gap,
                        "{case}: not right after the status"
                    );
                }
            }
        }
    }
}

// Given: the 220 pt panel, in the fonts the app installs and in egui's, and two running jobs
//        with the same long command whose handles differ in their last digit
// Then: the handle of each is whole and tells the jobs apart in what the row draws (the
//       command is what is elided), from a fraction of a second to a day and an hour (a job
//       observed for days leaves the 220 pt row no room for the handle beside its time, which
//       stays whole); the status and the time are whole
#[test]
fn in_a_narrow_panel_a_running_rows_handle_can_be_told_apart() {
    for product in [false, true] {
        let (clock, now) = fake_clock();
        let start = *now.lock().unwrap();
        let mut catalog = JobCatalog::with_clock(clock);
        let command = "cargo build --workspace --all-targets --release && cargo test";
        let mut views = Vec::new();
        for (uid, handle) in [("a", "job-1"), ("b", "job-2")] {
            let mut view = job("run", uid, ShellJobState::Running);
            view.handle = handle.into();
            view.command = Some(command.into());
            catalog.insert(view.clone());
            views.push(view);
        }
        let thread = ThreadId::new("thread").unwrap();
        let catalog = std::sync::Arc::new(catalog);
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(220.0, 300.0))
            .build_ui_state(
                {
                    let catalog = catalog.clone();
                    move |ui, panel: &mut ShellJobsPanel| {
                        if product {
                            crate::theme::install(ui.ctx());
                        }
                        panel.render(ui, Some(&thread), &catalog)
                    }
                },
                ShellJobsPanel::default(),
            );
        harness.run_steps(3);
        let row_width = harness
            .get_by_label_contains("job-1 · cargo")
            .rect()
            .width();
        let ctx = harness.ctx.clone();
        let font = egui::TextStyle::Button.resolve(&ctx.global_style());
        let palette = crate::theme::style::ThemePreset::Graphite.palette();
        let visuals = crate::theme::style::visuals_for(crate::theme::style::ThemePreset::Graphite);
        for ms in [
            400, 9_900, 65_000, 3_599_000, 7_200_000, 43_140_000, 86_399_000, 86_400_000,
            90_000_000,
        ] {
            *now.lock().unwrap() = start + Duration::from_millis(ms);
            for view in &views {
                let key = (view.run.clone(), view.job_uid.clone());
                let row = Row::layout(
                    &ctx,
                    &font,
                    &|tone| tone_color(&palette, &visuals, tone),
                    egui::Color32::WHITE,
                    view,
                    catalog.duration(&key),
                    row_width,
                );
                let drawn = row
                    .tail
                    .as_ref()
                    .map(|tail| tail.rows[0].row.text())
                    .unwrap_or_default();
                assert!(
                    drawn.starts_with(&view.handle),
                    "app fonts {product}, {ms} ms, width {row_width}: the row draws `{drawn}` for {}",
                    view.handle
                );
                assert_eq!(row.status.rows[0].row.text(), "running");
                assert!(row.fixed_width() <= row_width);
            }
        }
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
            let ratio = contrast(tone_color(&palette, &visuals, tone), fill);
            assert!(ratio >= 3.0, "{tone:?} on the selected row: {ratio}");
        }
        let ratio = contrast(palette.TEXT, fill);
        assert!(ratio >= 3.0, "row text on the selected row: {ratio}");
    }
}
// Given: every preset / When: a running, a successful, a failed and a stopped job get their colour
// Then: running and success are that preset's own `RUNNING` and `SUCCESS`, the ones thread phases,
// plan tasks and lanes use, and a failure and a stop are still the theme's error and warning
// foregrounds, in the list row and in the subagent pane's `status_text`.
#[test]
fn status_colours_follow_the_state_colours_of_the_preset() {
    use crate::theme::{
        style::{ThemePreset, visuals_for},
        tokens::install_palette,
    };
    let ctx = egui::Context::default();
    let mut first = ctx.run_ui(egui::RawInput::default(), |_| {});
    first.textures_delta.clear();
    let font = egui::FontId::monospace(12.0);
    for preset in [
        ThemePreset::Graphite,
        ThemePreset::HighContrast,
        ThemePreset::TokyoNight,
    ] {
        let (visuals, palette) = (visuals_for(preset), preset.palette());
        install_palette(palette);
        let cases = [
            (ShellJobState::Running, palette.RUNNING),
            (ShellJobState::Completed, palette.SUCCESS),
            (ShellJobState::Failed, visuals.error_fg_color),
            (ShellJobState::TimedOut, visuals.error_fg_color),
            (ShellJobState::Cancelled, visuals.warn_fg_color),
            (ShellJobState::Interrupted, visuals.warn_fg_color),
        ];
        for (state, expected) in cases {
            let view = job("run", "uid", state);
            let row = Row::layout(
                &ctx,
                &font,
                &|tone| tone_color(&palette, &visuals, tone),
                palette.TEXT,
                &view,
                None,
                400.0,
            );
            let painted = row.status.job.sections[0].format.color;
            assert_eq!(painted, expected, "{preset:?} {state:?} row");
            assert_eq!(
                status_text(&visuals, &view).1,
                expected,
                "{preset:?} {state:?}"
            );
        }
        let mut nonzero = job("run", "uid", ShellJobState::Completed);
        nonzero.exit_code = Some(2);
        assert_eq!(status_text(&visuals, &nonzero).1, visuals.error_fg_color);
    }
}
// Given: the list drawn under Tokyo Night, not the thread's default Graphite / When: it is shown
// Then: the painted status words of a running and a successful job are Tokyo Night's own
// `RUNNING` and `SUCCESS`.
#[test]
fn the_drawn_list_paints_status_words_in_the_installed_presets_colours() {
    use crate::theme::style::{ThemePreset, install_preset};
    let palette = ThemePreset::TokyoNight.palette();
    let mut harness = panel_harness(mixed_catalog(), 460.0);
    install_preset(&harness.ctx, ThemePreset::TokyoNight);
    harness.run();
    let painted = |word: &str| {
        harness
            .output()
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == word => {
                    Some(text.galley.job.sections[0].format.color)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{word:?} was not painted"))
    };
    assert_eq!(painted("running"), palette.RUNNING);
    assert_eq!(painted("exit 0"), palette.SUCCESS);
}
// Given: the product themes / When: the running, the completed or the interrupted job is selected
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
        ("completed", "exit 0 · seen 1m 5s · job-1 · cargo check"),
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
// Given: the rows are drawn by hand / When: Tab moves through them and Enter acts
// Then: the focused row is the one Enter selects, and its outline differs from a selected row's.
#[test]
fn keyboard_focus_moves_with_tab_selects_with_enter_and_is_outlined() {
    use crate::theme::tokens::palette;
    let mut harness = panel_harness(mixed_catalog(), 800.0);
    harness.run();
    assert!(harness.query_by_label("job-1").is_none());
    // Tab lands on each row in turn.
    harness.key_press(egui::Key::Tab);
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    harness.get_by_label("seen 1m 5s");
    harness.key_press(egui::Key::Tab);
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    harness.get_by_label("seen —");
    let p = palette();
    let selected = outline(true, false, &p);
    let focused = outline(false, true, &p);
    assert!(selected.is_some() && focused.is_some());
    assert_ne!(selected, focused);
    assert_ne!(outline(true, true, &p), selected);
    assert_eq!(outline(false, false, &p), None);
}
/// A job the host numbered `seq`, whose command is its own uid so the rows tell apart.
fn numbered(run: &str, uid: &str, state: ShellJobState, seq: u64) -> ShellJobView {
    let mut numbered = job(run, uid, state);
    numbered.command = Some(format!("cmd-{uid}"));
    numbered.observed_seq = seq;
    numbered
}
/// The commands of the rows from the top of the list down.
fn row_order(harness: &Harness<'_, ShellJobsPanel>, uids: &[&str]) -> Vec<String> {
    let mut rows: Vec<_> = uids
        .iter()
        .map(|uid| {
            let command = format!("cmd-{uid}");
            let top = harness.get_by_label_contains(&command).rect().min.y;
            (top, command)
        })
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.into_iter().map(|(_, command)| command).collect()
}

// Given: jobs whose ids sort the other way round from the order the host first saw them, one
// of them in another thread / When: the list is drawn, a job changes state, and the client
// reconnects (a new catalog filled in a different order)
// Then: the newest is on top, a state change moves nothing, and the other thread's job is absent
#[test]
fn jobs_are_listed_newest_first_and_a_state_change_or_a_reconnect_keeps_the_order() {
    let jobs = [
        numbered("run", "a", ShellJobState::Completed, 0),
        numbered("run", "b", ShellJobState::Running, 1),
        numbered("other-run", "c", ShellJobState::Completed, 2),
    ];
    let mut elsewhere = numbered("run", "z", ShellJobState::Running, 9);
    elsewhere.thread = ThreadId::new("another-thread").unwrap();
    let uids = ["a", "b", "c"];
    let expected = ["cmd-c", "cmd-b", "cmd-a"];

    let mut catalog = JobCatalog::default();
    for job in &jobs {
        catalog.insert(job.clone());
    }
    catalog.insert(elsewhere.clone());
    let harness = panel_harness(catalog.clone(), 800.0);
    assert_eq!(row_order(&harness, &uids), expected);
    assert!(harness.query_by_label_contains("cmd-z").is_none());

    // The oldest job ends and a newer one starts to fail: neither row moves.
    catalog.insert(numbered("run", "a", ShellJobState::Failed, 0));
    catalog.insert(numbered("run", "b", ShellJobState::Completed, 1));
    let harness = panel_harness(catalog, 800.0);
    assert_eq!(row_order(&harness, &uids), expected);

    // A new subscription's snapshot arrives in whatever order the host lists it.
    let mut reconnected = JobCatalog::default();
    for job in [&jobs[1], &jobs[2], &jobs[0]] {
        reconnected.insert(job.clone());
    }
    let mut after = panel_harness(reconnected, 800.0);
    assert_eq!(row_order(&after, &uids), expected);

    // The first Tab stop is the newest job, and Enter selects that one.
    after.key_press(egui::Key::Tab);
    after.run();
    after.key_press(egui::Key::Enter);
    after.run();
    assert_eq!(
        after.state().selected,
        Some((RunId::new("other-run").unwrap(), "c".into()))
    );
}
