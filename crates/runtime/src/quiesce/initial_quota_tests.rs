//! A new run whose first request is held back by a quota stop, through the real agent loop and
//! the restart coordinator. The model is a stub (`GateModel`) that reports the stop of its
//! profile and counts every call; the verdicts are put into the registry directly.
//!
//! Every wait is event-driven: the registry announces a run held back or released through its
//! watch channel, the stub signals entry into its preparation and its request, and the restart
//! coordinator acknowledges through `wait_quiesced`. Nothing sleeps. The one test of time uses
//! the paused tokio clock.
use super::fixture::Fixture;
use crate::budget_tracker::{BudgetSettings, ResourceLimit};
use crate::{ProviderCapacity, Role, RunConfig, RunId};
use event_bus::{AgentRunPhase, EventKind, EventReceiver, LifecycleEvent};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;

fn capacity() -> ProviderCapacity {
    let mut config = config::Config::default();
    config.providers.insert(
        "test".into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: Some(90),
            ..Default::default()
        },
    );
    ProviderCapacity::from_config(&config)
}

fn set_stop(capacity: &ProviderCapacity, stopped: bool) {
    let (version, _) = capacity.applied_stop_profiles();
    let stops = stopped
        .then(|| ("test".to_owned(), "quota 92% ≥ 90%".to_owned()))
        .into_iter()
        .collect();
    assert!(capacity.replace_quota_stops(version, stops));
}

/// A fixture whose model reports the stop of `capacity`, with the profile stopped or not.
fn fixture(stopped: bool) -> (Fixture, ProviderCapacity) {
    let f = Fixture::new(0);
    let capacity = capacity();
    *f.model.quota.lock().unwrap() = Some(capacity.clone());
    set_stop(&capacity, stopped);
    (f, capacity)
}

/// Returns once `ready` holds, looking again whenever the runs held back change.
async fn until(changes: &mut watch::Receiver<u64>, ready: impl Fn() -> bool) {
    while !ready() {
        changes.changed().await.unwrap();
    }
}

/// The reason of the run's terminal transition to Error.
fn error_reason(events: &mut EventReceiver, run: RunId) -> Option<String> {
    let run = run.to_string();
    events
        .drain_pending_snapshot()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error,
                reason,
                ..
            }) if run_id == run => reason,
            _ => None,
        })
}

// Given: a new run whose profile is stopped
// Then: it is held back before anything is prepared: no preparation, no request, and the wait is
//       shown. When the stop lifts it prepares and sends once.
#[tokio::test]
async fn a_held_run_prepares_and_sends_nothing_until_the_stop_lifts() {
    let (f, capacity) = fixture(true);
    let mut waiting = capacity.subscribe_quota_waiting();
    let run = f.start();
    let id = run.to_string();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;
    assert_eq!(f.model.prepare_calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);

    set_stop(&capacity, false);
    f.model.entered.notified().await;
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.model.prepare_calls.load(Ordering::SeqCst), 1);
    assert!(!capacity.is_quota_waiting(&id));
    f.model.release.add_permits(1);
    f.cleanup(run).await;
}

// Given: a run held back, and a restart whose quiesce begins
// Then: the run acknowledges while it is held (the held run is quiesced with its profile still
//       stopped), nothing is prepared or sent meanwhile, and when the restart is cancelled it
//       is held back again until the stop lifts
#[tokio::test]
async fn a_held_run_acknowledges_a_restart_quiesce_and_goes_on_waiting_when_it_is_cancelled() {
    let (f, capacity) = fixture(true);
    let mut waiting = capacity.subscribe_quota_waiting();
    let run = f.start();
    let id = run.to_string();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;

    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    f.runtime.wait_quiesced().await.unwrap();
    assert_eq!(f.model.prepare_calls.load(Ordering::SeqCst), 0);
    f.runtime.cancel_restart_quiesce(&attempt).unwrap();
    assert!(
        capacity.is_quota_waiting(&id),
        "still held after the restart is cancelled"
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);

    set_stop(&capacity, false);
    f.model.entered.notified().await;
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    f.model.release.add_permits(1);
    f.cleanup(run).await;
}

// Given: a run held back whose stop lifts, and a preparation that is paused
// When: the profile is stopped again before the request is sent
// Then: the run ends with the reason, without sending, and is no longer shown as waiting
#[tokio::test]
async fn a_run_stopped_again_while_it_prepares_ends_with_the_reason_and_sends_nothing() {
    let (f, capacity) = fixture(true);
    f.model.gate_prepare.store(true, Ordering::SeqCst);
    let mut events = f.runtime.shared.bus.subscribe();
    let mut waiting = capacity.subscribe_quota_waiting();
    let run = f.start();
    let id = run.to_string();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;

    set_stop(&capacity, false);
    f.model.prepare_entered.notified().await;
    assert!(!capacity.is_quota_waiting(&id), "released: it prepares now");
    set_stop(&capacity, true);
    f.model.prepare_release.add_permits(1);

    assert_eq!(f.runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
    let reason = error_reason(&mut events, run).expect("an error reason");
    assert!(reason.contains("stopped again"), "{reason}");
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    let snapshot = storage::Database::open(&f.config)
        .unwrap()
        .run_context(&id)
        .unwrap()
        .expect("the run that ends here leaves a terminal snapshot");
    let messages: Vec<providers::Message> = serde_json::from_str(&snapshot.messages_json).unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message.role == providers::Role::User),
        "the snapshot keeps the run's first message, so it is not empty: {messages:?}"
    );
}

// Given: a run that was not held and is preparing its first request
// When: a restart begins, the run parks at the last safe point before the request, the profile
//       is stopped, and the restart is cancelled
// Then: the run, released from the park, does not send: it ends with the reason
#[tokio::test]
async fn a_run_stopped_while_parked_before_its_request_does_not_send_when_released() {
    let (f, capacity) = fixture(false);
    f.model.gate_prepare.store(true, Ordering::SeqCst);
    let mut events = f.runtime.shared.bus.subscribe();
    let run = f.start();
    f.model.prepare_entered.notified().await;

    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    f.model.prepare_release.add_permits(1);
    f.runtime.wait_quiesced().await.unwrap();
    assert_eq!(
        f.model.calls.load(Ordering::SeqCst),
        0,
        "parked before the request"
    );
    set_stop(&capacity, true);
    f.runtime.cancel_restart_quiesce(&attempt).unwrap();

    assert_eq!(f.runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
    let reason = error_reason(&mut events, run).expect("an error reason");
    assert!(reason.contains("stopped again"), "{reason}");
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
}

// Given: a run held back for hours of virtual time, with a time budget of one hour
// Then: the hours are not counted: the run, once released, still gets its second iteration
#[tokio::test(start_paused = true)]
async fn the_time_a_run_is_held_back_is_not_counted_against_its_time_budget() {
    let f = Fixture::new(1);
    let capacity = capacity();
    *f.model.quota.lock().unwrap() = Some(capacity.clone());
    set_stop(&capacity, true);
    let mut waiting = capacity.subscribe_quota_waiting();
    let run = f.runtime.delegate_background(
        Role::Worker,
        "work".into(),
        RunConfig {
            budget: BudgetSettings {
                max_elapsed: ResourceLimit::Bounded(Duration::from_secs(3_600)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let id = run.to_string();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;
    tokio::time::advance(Duration::from_secs(8 * 3_600)).await;

    set_stop(&capacity, false);
    // Had the wait counted, the run would end before its first request.
    tokio::select! {
        () = f.model.entered.notified() => {}
        phase = f.runtime.wait(run) => panic!("the run ended before it sent: {phase:?}"),
    }
    f.model.release.add_permits(1);
    let mut entered = f.entered;
    entered.recv().await.unwrap();
    f.release[0].add_permits(1);
    // A second request means the budget still held: had the wait counted, the run would end first.
    tokio::select! {
        () = f.model.entered.notified() => {}
        phase = f.runtime.wait(run) => panic!("the run ended instead of continuing: {phase:?}"),
    }
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 2);
    f.model.release.add_permits(1);
    f.runtime.cancel(run).unwrap();
}

// Given: a run bound to a goal and held back
// Then: the goal's request count does not move while it waits, and moves once when it sends
#[tokio::test]
async fn a_goal_counts_a_held_runs_request_once_when_it_is_sent() {
    let (f, capacity) = fixture(true);
    let root = f.runtime.reserve_run_id();
    f.runtime.bind_thread_root("thread", root).unwrap();
    f.runtime
        .create_thread_goal("thread", root, "Goal".into(), vec!["Evidence".into()])
        .unwrap();
    let requests = || {
        f.runtime
            .thread_goal("thread")
            .unwrap()
            .usage
            .model_requests
    };
    let before = requests();
    let mut waiting = capacity.subscribe_quota_waiting();
    f.runtime
        .spawn_reserved(root, None, Role::Worker, "work", RunConfig::default())
        .unwrap();
    let id = root.to_string();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;
    assert_eq!(requests(), before, "nothing is counted before it sends");
    set_stop(&capacity, false);
    f.model.entered.notified().await;
    assert_eq!(requests(), before + 1);
    f.model.release.add_permits(1);
    f.runtime.cancel(root).unwrap();
}

// Given: a goal with a token limit, and a run held back
// When: the goal's shared budget is used up while it waits
// Then: the run ends with the goal's reason when released, and sends nothing
#[tokio::test]
async fn a_goal_budget_used_up_while_a_run_is_held_back_ends_it_without_sending() {
    let (f, capacity) = fixture(true);
    let mut events = f.runtime.shared.bus.subscribe();
    let root = f.runtime.reserve_run_id();
    f.runtime.bind_thread_root("thread", root).unwrap();
    f.runtime
        .create_thread_goal("thread", root, "Goal".into(), vec!["Evidence".into()])
        .unwrap();
    let mut waiting = capacity.subscribe_quota_waiting();
    f.runtime
        .spawn_reserved(
            root,
            None,
            Role::Worker,
            "work",
            RunConfig {
                budget: BudgetSettings {
                    max_tokens: ResourceLimit::Bounded(100),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
    let id = root.to_string();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;
    f.runtime
        .goal_usage(
            root,
            crate::RunPurpose::General,
            providers::Usage {
                input_tokens: 150,
                ..Default::default()
            },
        )
        .unwrap();

    set_stop(&capacity, false);
    assert_eq!(f.runtime.wait(root).await.unwrap(), AgentRunPhase::Error);
    let reason = error_reason(&mut events, root).expect("an error reason");
    assert!(
        reason.contains("Goal cumulative budget exhausted"),
        "{reason}"
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
}

/// A restored run, with nothing sent, held back on a core whose model a reload can replace. The
/// run is started held, stopped, and resumed: its saved context has only what it was started with.
async fn restored_held_run(f: &Fixture, capacity: &ProviderCapacity) -> RunId {
    let mut waiting = capacity.subscribe_quota_waiting();
    let run = f.start();
    let id = run.to_string();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;
    f.runtime.cancel(run).unwrap();
    f.runtime.wait(run).await.unwrap();
    until(&mut waiting, || !capacity.is_quota_waiting(&id)).await;
    f.runtime
        .resume_chat(
            run,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    until(&mut waiting, || capacity.is_quota_waiting(&id)).await;
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    run
}

/// The generation a reload installs: a second stub over the same registry.
fn next_generation(capacity: &ProviderCapacity) -> Arc<super::fixture::GateModel> {
    let next = Arc::new(super::fixture::GateModel::new(false, 0));
    *next.quota.lock().unwrap() = Some(capacity.clone());
    next
}

// Given: a run restored with nothing sent and held back, released with its preparation paused
// When: a reload installs a new generation of the model before the first request
// Then: the preparation and the first request use the generation the wait ended on, and the
//       new one is not called
#[tokio::test]
async fn a_restored_run_sends_on_the_generation_it_was_released_on() {
    let (f, capacity) = (Fixture::with_live_model(0), capacity());
    *f.model.quota.lock().unwrap() = Some(capacity.clone());
    set_stop(&capacity, true);
    let run = restored_held_run(&f, &capacity).await;
    let next = next_generation(&capacity);

    f.model.gate_prepare.store(true, Ordering::SeqCst);
    set_stop(&capacity, false);
    f.model.prepare_entered.notified().await;
    f.live.as_ref().unwrap().replace(next.clone());
    f.model.prepare_release.add_permits(1);
    tokio::select! {
        () = f.model.entered.notified() => {}
        () = next.entered.notified() => {}
    }
    f.model.release.add_permits(1);
    next.release.add_permits(1);

    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert_eq!(next.calls.load(Ordering::SeqCst), 0);
    assert_eq!(next.prepare_calls.load(Ordering::SeqCst), 0);
    f.cleanup(run).await;
}

// Given: the same, and the profile is stopped again after the new generation is installed
// Then: the run ends with the reason and sends nothing on either generation
#[tokio::test]
async fn a_restored_run_stopped_again_after_a_reload_ends_with_the_reason_and_sends_nothing() {
    let (f, capacity) = (Fixture::with_live_model(0), capacity());
    *f.model.quota.lock().unwrap() = Some(capacity.clone());
    set_stop(&capacity, true);
    let run = restored_held_run(&f, &capacity).await;
    let next = next_generation(&capacity);
    let mut events = f.runtime.shared.bus.subscribe();

    f.model.gate_prepare.store(true, Ordering::SeqCst);
    set_stop(&capacity, false);
    f.model.prepare_entered.notified().await;
    f.live.as_ref().unwrap().replace(next.clone());
    set_stop(&capacity, true);
    f.model.prepare_release.add_permits(1);

    assert_eq!(f.runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
    let reason = error_reason(&mut events, run).expect("an error reason");
    assert!(reason.contains("stopped again"), "{reason}");
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    assert_eq!(next.calls.load(Ordering::SeqCst), 0);
}
