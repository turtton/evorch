use super::super::compaction::MAX_LIVE_COMPACTIONS;
use super::*;
use event_bus::{CompactionEvent, CompactionMode, CompactionReason};
use workbench_protocol::limits::MAX_NAME_BYTES;
use workbench_protocol::namespaces::conversation::{CompactionLiveState, CompactionPath};

fn started(run: &str, operation: &str) -> Event {
    Event::new(LifecycleEvent::RunProgress {
        run_id: run.into(),
        activity: event_bus::RunActivity::Compaction,
        compaction_operation_id: Some(operation.into()),
        context: None,
    })
}

fn progress(
    operation: &str,
    mode: CompactionMode,
    attempt: u64,
    revision: u64,
    delta: &str,
) -> Event {
    Event::new(CompactionEvent::Progress {
        run_id: "run".into(),
        operation_id: operation.into(),
        mode,
        attempt,
        revision,
        delta: delta.into(),
    })
}

fn aborted(run: &str, operation: &str) -> Event {
    Event::new(CompactionEvent::Aborted {
        run_id: run.into(),
        operation_id: operation.into(),
    })
}

fn compacted(run: &str, operation: &str) -> Event {
    Event::new(CompactionEvent::Compacted {
        operation_id: operation.into(),
        run_id: run.into(),
        reason: CompactionReason::Manual,
        threshold: 0.4,
        context_window_tokens: 200_000,
        window_source: Default::default(),
        estimated_tokens_before: 100,
        estimated_tokens_after: 10,
        compacted_range_start: 1,
        compacted_range_end: 4,
        checkpoint_id: "ckpt".into(),
        summary: "summary".into(),
    })
}

fn running(mode: Option<CompactionPath>, preview: &str, truncated: bool) -> CompactionLiveState {
    CompactionLiveState::Running {
        mode,
        preview: preview.into(),
        preview_truncated: truncated,
    }
}

/// What the subscription received so far, as `(run, operation, state)`.
fn drain(
    sub: &mut crate::subscriptions::Subscription,
) -> Vec<(String, String, CompactionLiveState)> {
    let mut seen = Vec::new();
    // Publication is synchronous, so what an observation published is already queued.
    while let Some(Some(envelope)) = futures_util::FutureExt::now_or_never(sub.recv()) {
        if let UiEvent::Conversation(ConversationEvent::CompactionChanged(view)) = envelope.event {
            seen.push((view.run.to_string(), view.operation, view.state));
        }
    }
    seen
}

fn subscribe(p: &Projection, scope: SubscriptionScope) -> crate::subscriptions::Subscription {
    p.subscribe_with_snapshot(&Subscribe { scope, after: None })
        .unwrap()
}

fn thread_scope(thread: &str) -> SubscriptionScope {
    SubscriptionScope::Thread {
        thread: ThreadId::new(thread).unwrap(),
    }
}

// Given: a model-written summary whose text arrives in pieces, and a run on another thread
// When: the operation starts, streams twice and completes
// Then: the thread sees the start with no way known, then each replacement of the preview in
//       order, then the completion once; the other thread sees nothing; a snapshot taken
//       midway holds the operation with its text, and one taken after holds none
#[test]
fn a_model_summary_streams_into_one_operation_and_ends_with_the_commit() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    let mut sub = subscribe(&p, thread_scope("thread"));
    let mut other = subscribe(&p, thread_scope("other-thread"));
    let summary = CompactionMode::ModelSummary;
    p.observe_compaction(&started("run", "op-1"));
    p.observe_compaction(&started("run", "op-1"));
    p.observe_compaction(&progress("op-1", summary, 1, 1, ""));
    p.observe_compaction(&progress("op-1", summary, 1, 2, "alpha "));
    p.observe_compaction(&progress("op-1", summary, 1, 2, "alpha "));
    p.observe_compaction(&progress("op-1", summary, 1, 3, "beta"));
    assert_eq!(
        drain(&mut sub),
        [
            ("run".into(), "op-1".into(), running(None, "", false)),
            (
                "run".into(),
                "op-1".into(),
                running(Some(CompactionPath::ModelSummary), "", false)
            ),
            (
                "run".into(),
                "op-1".into(),
                running(Some(CompactionPath::ModelSummary), "alpha ", false)
            ),
            (
                "run".into(),
                "op-1".into(),
                running(Some(CompactionPath::ModelSummary), "alpha beta", false)
            ),
        ],
        "a duplicate start or revision publishes nothing"
    );
    let midway = subscribe(&p, thread_scope("thread"));
    let items = midway.started.initial_page.unwrap().items;
    let held: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            SnapshotItem::Compaction(view) => Some(view.state.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        held,
        [running(
            Some(CompactionPath::ModelSummary),
            "alpha beta",
            false
        )]
    );

    p.observe_compaction(&compacted("run", "op-1"));
    assert_eq!(
        drain(&mut sub),
        [("run".into(), "op-1".into(), CompactionLiveState::Completed)]
    );
    assert!(drain(&mut other).is_empty());
    let after = subscribe(&p, thread_scope("thread"));
    assert!(
        !after
            .started
            .initial_page
            .unwrap()
            .items
            .iter()
            .any(|item| matches!(item, SnapshotItem::Compaction(_))),
        "an ended operation is not part of a snapshot"
    );
}

// Given: a model summary whose first attempt fails and is retried, a gap in the revisions, and
//        a fallback to the structural summary
// When: the events arrive
// Then: a new attempt replaces the text, an older attempt or revision is ignored, text after a
//       gap is never joined to the text before it, and a structural attempt shows no text
#[test]
fn a_retry_replaces_the_text_a_gap_freezes_it_and_a_structural_attempt_has_none() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    let mut sub = subscribe(&p, thread_scope("thread"));
    let summary = CompactionMode::ModelSummary;
    p.observe_compaction(&started("run", "op"));
    p.observe_compaction(&progress("op", summary, 1, 1, "first try"));
    p.observe_compaction(&progress("op", summary, 2, 1, "second "));
    p.observe_compaction(&progress("op", summary, 1, 2, "stale attempt"));
    p.observe_compaction(&progress("op", summary, 2, 2, "try"));
    p.observe_compaction(&progress("op", summary, 2, 4, " after a gap"));
    p.observe_compaction(&progress("op", CompactionMode::Structural, 3, 1, ""));
    let states: Vec<_> = drain(&mut sub).into_iter().map(|(_, _, s)| s).collect();
    let m = Some(CompactionPath::ModelSummary);
    assert_eq!(
        states,
        [
            running(None, "", false),
            running(m, "first try", false),
            running(m, "second ", false),
            running(m, "second try", false),
            // The skipped revision publishes no text: the preview stays what it was.
            running(Some(CompactionPath::Structural), "", false),
        ]
    );
}

// Given: more summary text than a preview holds, in multibyte characters
// When: it streams
// Then: the preview is the end of the text on a character boundary within the limit, and says
//       the beginning is gone
#[test]
fn a_long_summary_shows_its_end_on_a_character_boundary_and_says_so() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    let mut sub = subscribe(&p, thread_scope("thread"));
    let limit = workbench_protocol::limits::MAX_INLINE_MESSAGE_BYTES;
    p.observe_compaction(&started("run", "op"));
    for revision in 1..=6 {
        let delta = "あ".repeat(1_000);
        p.observe_compaction(&progress(
            "op",
            CompactionMode::ModelSummary,
            1,
            revision,
            &delta,
        ));
    }
    let last = drain(&mut sub).pop().unwrap().2;
    let CompactionLiveState::Running {
        preview,
        preview_truncated,
        ..
    } = last
    else {
        panic!("still running")
    };
    assert!(preview_truncated);
    assert!(preview.len() <= limit && preview.len() > limit - 3);
    assert!(preview.chars().all(|c| c == 'あ'));
}

// Given: an operation that is cut short, one that is cut short before anything streamed, and
//        two runs compacting at once
// When: their events arrive
// Then: each ends as did-not-complete on its own, the other run's operation is untouched, and a
//       failure diagnostic alone ends nothing
#[test]
fn only_an_abort_or_a_commit_ends_an_operation() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    let mut sub = subscribe(&p, SubscriptionScope::All);
    p.observe_compaction(&started("run", "op-a"));
    p.observe_compaction(&started("other-run", "op-b"));
    p.observe_compaction(&Event::new(event_bus::DiagnosticEvent {
        source: "compaction".into(),
        severity: event_bus::DiagnosticSeverity::Warning,
        code: event_bus::event::diagnostic_codes::COMPACTION_FAILED.into(),
        detail: "official compaction failed; falling back".into(),
        run_id: Some("run".into()),
        thread_id: None,
        call_id: None,
    }));
    p.observe_compaction(&aborted("run", "op-a"));
    let seen = drain(&mut sub);
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen[2],
        (
            "run".into(),
            "op-a".into(),
            CompactionLiveState::DidNotComplete
        )
    );
    let held = p.state.lock().unwrap().compactions.views().count();
    assert_eq!(held, 1, "the other run's operation is still running");
    p.observe_compaction(&aborted("other-run", "op-b"));
    assert_eq!(p.state.lock().unwrap().compactions.views().count(), 0);
}

// Given: more operations than are shown at once
// When: they all start
// Then: those past the limit are not shown and the held state stays bounded, while an operation
//       already shown can still end; an operation id longer than a name may be is not shown
#[test]
fn the_live_state_is_bounded() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    for n in 0..(MAX_LIVE_COMPACTIONS + 8) {
        p.observe_compaction(&started("run", &format!("op-{n}")));
    }
    p.observe_compaction(&started("run", &"x".repeat(MAX_NAME_BYTES + 1)));
    assert_eq!(
        p.state.lock().unwrap().compactions.views().count(),
        MAX_LIVE_COMPACTIONS
    );
    p.observe_compaction(&aborted("run", "op-0"));
    assert_eq!(
        p.state.lock().unwrap().compactions.views().count(),
        MAX_LIVE_COMPACTIONS - 1
    );
}

// Given: a projection with a running operation
// When: its epoch changes
// Then: the operation is forgotten, so a later snapshot never shows it
#[test]
fn an_epoch_change_forgets_running_operations() {
    let (_rt, _dir, _store, p, _now, _bus) = activity_fixture();
    p.observe_compaction(&started("run", "op"));
    p.invalidate();
    assert_eq!(p.state.lock().unwrap().compactions.views().count(), 0);
}

// Given: the bus delivers compaction progress
// When: a progress event arrives
// Then: it is published without reloading the models, which only a commit or a start does
#[tokio::test(start_paused = true)]
async fn progress_alone_never_reloads_the_models() {
    let (p, bus) = make(&tokio::runtime::Handle::current(), 128, Default::default());
    let mut sub = p.subscribe_with_snapshot(&all(None)).unwrap();
    let mut drained = p.model_event_batches.subscribe();
    let refreshes = p.model_refreshes.subscribe();
    p.state.lock().unwrap().models.runs.insert(
        "run".into(),
        RunSummary {
            id: RunId::new("run").unwrap(),
            thread: ThreadId::new("thread").unwrap(),
            parent_run: None,
            role: RunRole::Worker,
            phase: RunPhase::Running,
            waiting_kind: None,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            context: None,
            revision: Revision(1),
        },
    );
    drained.borrow_and_update();
    bus.emit(progress("op", CompactionMode::ModelSummary, 1, 1, "text"));
    drained.changed().await.unwrap();
    let UiEvent::Conversation(ConversationEvent::CompactionChanged(view)) =
        sub.recv().await.unwrap().event
    else {
        panic!("the progress is published")
    };
    assert_eq!(view.operation, "op");
    assert_eq!(*refreshes.borrow(), 0);
}
