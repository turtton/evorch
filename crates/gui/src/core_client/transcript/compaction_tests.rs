//! The compaction cards as a person sees them: what each state shows, what stays closed until
//! pressed, and what a card gives way to.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use web_time::Instant;

use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::namespaces::conversation::{CompactionLiveState, CompactionPath};
use workbench_protocol::views::{CompactionOrigin, CompactionView};

use super::tests::{State, body, committed, history};
use super::*;
use crate::core_client::live_compaction::LiveCompactions;
use crate::core_client::tool_activity::Clock;

fn harness(cache: Cache) -> Harness<'static, State> {
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(640.0, 560.0))
        .build_ui_state(
            |ui, state: &mut State| {
                let thread = ThreadId::new("thr").unwrap();
                transcript(
                    ui,
                    &mut state.requested,
                    TranscriptView {
                        cache: &state.cache,
                        scope: Scope::Thread(&thread),
                        base: None,
                        chips: None,
                        branch: None,
                        find: None,
                        inline: None,
                    },
                    |_| {},
                    |_, _| {},
                    &mut state.effects,
                );
            },
            state,
        )
}

/// A cache whose live compactions are timed by a clock the test moves, in milliseconds.
fn clocked(mut cache: Cache) -> (Cache, Arc<AtomicU64>) {
    let base = Instant::now();
    let moved = Arc::new(AtomicU64::new(0));
    let clock = Clock::from_fn({
        let moved = moved.clone();
        move || base + Duration::from_millis(moved.load(Ordering::SeqCst))
    });
    cache.live_compactions = LiveCompactions::with_clock(clock);
    (cache, moved)
}

fn live(cache: &mut Cache, run: &str, operation: &str, state: CompactionLiveState) {
    cache.live_compactions.observe(
        workbench_protocol::namespaces::conversation::CompactionLiveView {
            thread: ThreadId::new("thr").unwrap(),
            run: RunId::new(run).unwrap(),
            operation: operation.into(),
            state,
        },
        false,
    );
}

fn running(mode: Option<CompactionPath>, preview: &str) -> CompactionLiveState {
    CompactionLiveState::Running {
        mode,
        preview: preview.into(),
        preview_truncated: false,
    }
}

fn row(index: u64, content: serde_json::Value, origin: CompactionOrigin) -> CommittedMessage {
    let mut row: CommittedMessage = serde_json::from_value(serde_json::json!({
        "thread": "thr", "run": "r", "index": index.to_string(), "role": "compaction",
        "content": content,
    }))
    .unwrap();
    row.compaction = Some(CompactionView {
        origin,
        tokens_before: 182_000,
        tokens_after: 24_000,
        operation: Some(format!("op-{index}")),
        context_window_tokens: 200_000,
        threshold_percent: 80,
        range_start: 12,
        range_end: 40,
        checkpoint_id: "ckpt-1".into(),
        checkpoint_id_truncated: false,
    });
    row
}

fn inline_summary(text: &str) -> serde_json::Value {
    serde_json::json!({"type": "inline", "payload": {"text": text}})
}

fn capture(harness: &mut Harness<'_, State>, name: &str) {
    let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") else {
        return;
    };
    let path = std::path::PathBuf::from(path);
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    harness
        .render()
        .unwrap()
        .save(path.with_file_name(format!("{stem}-{name}.png")))
        .unwrap();
}

// Given: an operation whose way is not known yet, and then a model summary that is being written
// When: they are drawn, and the clock moves while the text grows
// Then: the first says it is compacting, with the time and no progress figure; the second says
//       it is summarizing and shows its text as it is, on one card that keeps its time
#[test]
fn a_running_card_shows_the_time_and_a_model_summary_its_text() {
    let (mut cache, moved) = clocked(history(vec![committed("r", 0, "user", "please continue")]));
    live(&mut cache, "r", "op-1", running(None, ""));
    moved.store(75_000, Ordering::SeqCst);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("Compacting context\u{2026}");
    harness.get_by_label("1m 15s");
    assert!(harness.query_by_label_contains("%").is_none());
    capture(&mut harness, "compacting");

    moved.store(80_000, Ordering::SeqCst);
    live(
        &mut harness.state_mut().cache,
        "r",
        "op-1",
        running(
            Some(CompactionPath::ModelSummary),
            "The goal is to port the compaction card.\nDecided: keep the key as (run, operation).",
        ),
    );
    harness.run_steps(3);
    assert!(
        harness
            .query_by_label("Compacting context\u{2026}")
            .is_none()
    );
    harness.get_by_label("Summarizing context\u{2026}");
    harness.get_by_label_contains("The goal is to port the compaction card.");
    harness.get_by_label("1m 20s");
    assert_eq!(
        harness
            .query_all_by_label("Summarizing context\u{2026}")
            .count(),
        1,
        "one card per operation"
    );
    capture(&mut harness, "summarizing");
}

// Given: a success row with a summary, and one whose summary is a body not read yet
// When: they are drawn closed, then the first is pressed and the second opened with the keyboard
// Then: closed, only the reason and the sizes show and nothing is asked for; opened, the first
//       shows its summary and facts, the second asks for its body once
#[test]
fn a_success_row_keeps_its_summary_closed_until_pressed() {
    let rows = vec![
        row(
            1,
            inline_summary("The work so far, in short."),
            CompactionOrigin::Manual,
        ),
        row(
            2,
            body("summary-body"),
            CompactionOrigin::Idle { delay_minutes: 55 },
        ),
    ];
    let mut harness = harness(history(rows));
    harness.run_steps(3);
    assert_eq!(harness.query_all_by_label("Context compacted").count(), 2);
    harness.get_by_label("manual \u{b7} 182K \u{2192} 24K tokens");
    harness.get_by_label("while idle (55 min) \u{b7} 182K \u{2192} 24K tokens");
    assert!(harness.query_by_label("Summary").is_none());
    assert!(harness.query_by_label_contains("The work so far").is_none());
    assert!(
        harness.state().requested.is_empty(),
        "closed asks for nothing"
    );

    harness
        .query_all_by_label_contains("Details")
        .next()
        .unwrap()
        .click();
    harness.run_steps(3);
    harness.get_by_label("The work so far, in short.");
    harness.get_by_label_contains("Messages 12\u{2013}40 summarized at 80%");
    harness.get_by_label("Summary");
    assert!(harness.state().requested.is_empty());

    let second = harness
        .query_all_by_label_contains("Details")
        .nth(1)
        .unwrap();
    second.focus();
    harness.run_steps(1);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(3);
    assert!(harness.state().requested.contains("summary-body"));
    capture(&mut harness, "completed-details");
}

// Given: a provider-side compaction, whose row holds only the fixed note
// When: it is opened
// Then: the note is shown as an explanation, never as a summary
#[test]
fn a_provider_side_success_is_not_called_a_summary() {
    let rows = vec![row(
        1,
        inline_summary("[provider-side API compaction]"),
        CompactionOrigin::Automatic,
    )];
    let mut harness = harness(history(rows));
    harness.run_steps(3);
    harness.get_by_label_contains("Details").click();
    harness.run_steps(3);
    harness.get_by_label("[provider-side API compaction]");
    assert!(harness.query_by_label("Summary").is_none());
}

// Given: an operation that did not complete, with a run that goes on
// When: it is drawn, the run's next reply arrives, and a success whose row never came is drawn
// Then: the failure says so, with no time it never measured and a warning mark; the reply removes
//       it; the unconfirmed success is drawn as compacted until the reply
#[test]
fn a_failure_is_drawn_until_the_runs_reply_removes_it() {
    let (mut cache, moved) = clocked(history(vec![committed("r", 0, "user", "go")]));
    live(&mut cache, "r", "lost", CompactionLiveState::DidNotComplete);
    moved.store(10_000, Ordering::SeqCst);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("Context compaction did not complete");
    harness.get_by_label("Not completed");
    capture(&mut harness, "did-not-complete");

    live(
        &mut harness.state_mut().cache,
        "r",
        "unconfirmed",
        CompactionLiveState::Completed,
    );
    harness.run_steps(3);
    assert!(
        harness
            .query_by_label("Context compaction did not complete")
            .is_none(),
        "the next operation of the run ends the last failure"
    );
    harness.get_by_label("Context compacted");

    harness
        .state_mut()
        .cache
        .live_compactions
        .reply_committed("r");
    harness.run_steps(3);
    assert!(harness.query_by_label("Context compacted").is_none());
}

// Given: an operation first heard of from a snapshot
// When: its time is hovered
// Then: the time is said to be observed by this window
#[test]
fn a_snapshot_card_says_when_its_time_started() {
    let (mut cache, moved) = clocked(Cache::default());
    cache.live_compactions.observe(
        workbench_protocol::namespaces::conversation::CompactionLiveView {
            thread: ThreadId::new("thr").unwrap(),
            run: RunId::new("r").unwrap(),
            operation: "op".into(),
            state: running(None, ""),
        },
        true,
    );
    moved.store(3_000, Ordering::SeqCst);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("3.0s").hover();
    harness.run_steps(4);
    harness.get_by_label_contains("Time observed by this window");
}

// Given: a compaction that runs, with its header in view
// When: a frame is drawn on the desktop and on the Web
// Then: the card is redrawn at the next multiple of 100 ms on the desktop, and 50 ms later on the
//       Web, as a running call is; one that ended is not redrawn
#[test]
fn a_running_compaction_is_redrawn_like_a_running_call() {
    use super::live_tests::{is_about, tick_delays};
    let mut cache = Cache::default();
    live(&mut cache, "r", "op-1", running(None, "so far"));
    assert!(is_about(&tick_delays(&cache, 12.34, false), 60.0));
    assert!(is_about(&tick_delays(&cache, 12.34, true), 50.0));

    let mut ended = Cache::default();
    live(&mut ended, "r", "op-1", CompactionLiveState::DidNotComplete);
    assert!(tick_delays(&ended, 12.34, false).is_empty());
}
