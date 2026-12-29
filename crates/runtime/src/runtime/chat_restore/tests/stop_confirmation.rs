//! The user's confirmation of an unconfirmed old session stop reaches the provider only from an
//! explicit Continue (ContinueChat) of a confirmed root, and only for the refusal that was observed with it.

use super::resume::wait_for_waiting;
use super::*;
use providers::provider::claude_agent_sdk::{
    current_refusal, install_host_services, refuse_stop_for_tests, stop_hold_for_tests,
};
use std::sync::OnceLock;

/// The services of the SDK backend, installed once: its holds are per process, and installing
/// again would drop the holds of a test running beside this one. Another test that installs them
/// again (`compose::tests::run_backend`) is kept apart only by the runner's one process per test
/// (nextest), not by this cell.
pub(super) fn host_services() {
    static INSTALLED: OnceLock<tempfile::TempDir> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let base = tempfile::tempdir().unwrap();
        install_host_services(sandbox::SpawnLedger::new(), base.path()).unwrap();
        base
    });
}

async fn stopped_root(fixture: &Fixture) -> RunId {
    host_services();
    let runtime = &fixture.runtime;
    let run = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "original request".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    wait_for_waiting(runtime, run).await;
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    runtime.wait(run).await.unwrap();
    run
}

async fn stop_again(runtime: &AgentRuntime, run: RunId) {
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    runtime.wait(run).await.unwrap();
}

fn refuse(run: RunId) -> u64 {
    refuse_stop_for_tests(&run.to_string())
}

fn granted(run: RunId) -> Option<u64> {
    stop_hold_for_tests(&run.to_string()).and_then(|hold| hold.granted)
}

/// What kind of corrupt context a failed restore reports, if it is one.
fn corrupt_kind(result: &Result<RunId, RuntimeError>) -> Option<crate::CorruptContextKind> {
    match result {
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::CorruptContext(error),
            ..
        }) => Some(error.kind()),
        _ => None,
    }
}

/// Whether a failed restore is the saved descriptor that cannot be decoded.
fn undecodable_descriptor(result: &Result<RunId, RuntimeError>) -> bool {
    matches!(
        result,
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::DescriptorFormatMismatch(_),
            ..
        })
    )
}

// Given: a stopped root whose restart summary was refused for its old session's stop
// When: the user continues it explicitly, observed after the refusal
// Then: the refusal's number is handed to the provider once and the hold is granted; the same
//       resume made without the explicit mark hands over nothing
#[tokio::test]
async fn an_explicit_continue_grants_only_after_the_root_is_confirmed() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let run = stopped_root(&fixture).await;
    let refusal = refuse(run);
    assert_eq!(current_refusal(&run.to_string()), Some(refusal));

    runtime.resume_chat(run, RunConfig::default()).unwrap();
    assert!(stop_confirmation_observer::seen(run).is_empty());
    assert_eq!(granted(run), None);
    wait_for_waiting(runtime, run).await;
    stop_again(runtime, run).await;

    let observation = runtime.observe_chat_resume(run).confirming_stop();
    runtime
        .resume_chat_observed(run, RunConfig::default(), observation)
        .unwrap();
    assert_eq!(stop_confirmation_observer::seen(run), vec![refusal]);
    assert_eq!(granted(run), Some(refusal));
    wait_for_waiting(runtime, run).await;
    stop_again(runtime, run).await;
}

// Given: a stopped root with a refusal, a plain resume (what a lane's resume is) and a Followup
// When: each restores the run
// Then: none hands a confirmation over, whatever refusal the run holds (a wake restores only a
//       run that was not stopped by the operator, which this one was, and an activation passes no
//       resume fence at all)
#[tokio::test]
async fn a_plain_resume_and_a_followup_never_grant() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let run = stopped_root(&fixture).await;
    refuse(run);

    runtime.resume_chat(run, RunConfig::default()).unwrap();
    stop_again(runtime, run).await;
    runtime
        .continue_goal(run, "followup".into(), RunConfig::default())
        .unwrap();
    stop_again(runtime, run).await;

    assert!(stop_confirmation_observer::seen(run).is_empty());
    assert_eq!(granted(run), None);
}

// Given: a record picked by name at a cold resume whose run is a child (its descriptor or its
//        record names a parent) or whose parent cannot be confirmed (its configuration cannot be
//        decoded)
// When: the user continues it explicitly, with a refusal observed
// Then: the resume is refused before any confirmation is handed over: as a corrupt goal identity
//       when a parent is named, as an undecodable descriptor when it cannot be decoded
#[tokio::test]
async fn a_same_named_child_picked_at_cold_resume_is_refused_before_any_grant() {
    for damage in ["descriptor parent", "record parent", "both", "undecodable"] {
        let fixture = Fixture::new();
        let runtime = &fixture.runtime;
        let run = stopped_root(&fixture).await;
        let store = runtime.shared.run_store.get().unwrap();
        let mut record = store.restore_record(run).unwrap().unwrap();
        let mut descriptor: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
        let parent = serde_json::json!(RunId::new(u64::MAX - 7).to_string());
        if damage != "record parent" {
            descriptor["parent_run_id"] = parent.clone();
        }
        if matches!(damage, "record parent" | "both") {
            record.parent_run_id = parent.as_str().map(str::to_owned);
        }
        record.config_json = if damage == "undecodable" {
            r#"{"unexpected": true}"#.into()
        } else {
            serde_json::to_string(&descriptor).unwrap()
        };
        fixture
            .storage
            .handle()
            .upsert_run_context(&record)
            .unwrap();
        assert_eq!(runtime.latest_chat_run("thread").unwrap(), Some(run));
        let refusal = refuse(run);

        let observation = runtime.observe_chat_resume(run).confirming_stop();
        let result = runtime.resume_chat_observed(run, RunConfig::default(), observation);
        if damage == "undecodable" {
            assert!(undecodable_descriptor(&result), "{damage}: {result:?}");
        } else {
            assert_eq!(
                corrupt_kind(&result),
                Some(crate::CorruptContextKind::GoalIdentity),
                "{damage}: {result:?}"
            );
        }
        assert!(
            stop_confirmation_observer::seen(run).is_empty(),
            "{damage}: nothing handed over"
        );
        assert_eq!(granted(run), None, "{damage}");
        assert_eq!(current_refusal(&run.to_string()), Some(refusal));
    }
}

// Given: a refusal that came after the user's observation
// When: the user continues with that observation
// Then: nothing is granted: the user never saw this refusal
#[tokio::test]
async fn a_refusal_after_the_observation_grants_nothing() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let run = stopped_root(&fixture).await;
    let observation = runtime.observe_chat_resume(run).confirming_stop();
    assert_eq!(observation.observed_refusal(), None);
    let refusal = refuse(run);

    runtime
        .resume_chat_observed(run, RunConfig::default(), observation)
        .unwrap();
    assert!(stop_confirmation_observer::seen(run).is_empty());
    assert_eq!(
        stop_hold_for_tests(&run.to_string()).unwrap().refusal,
        refusal
    );
    assert_eq!(granted(run), None);
    wait_for_waiting(runtime, run).await;
    stop_again(runtime, run).await;
}

// Given: a refusal that the user observed, and a newer one for the same records
// When: the user continues with the observation of the older one
// Then: the number handed over is the observed one, so the newer refusal is not granted
#[tokio::test]
async fn a_newer_refusal_with_the_same_identity_grants_nothing() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let run = stopped_root(&fixture).await;
    let first = refuse(run);
    let observation = runtime.observe_chat_resume(run).confirming_stop();
    assert_eq!(observation.observed_refusal(), Some(first));
    let second = refuse(run);
    assert!(second > first);

    runtime
        .resume_chat_observed(run, RunConfig::default(), observation)
        .unwrap();
    assert_eq!(stop_confirmation_observer::seen(run), vec![first]);
    assert_eq!(
        stop_hold_for_tests(&run.to_string()).unwrap().refusal,
        second
    );
    assert_eq!(granted(run), None);
    wait_for_waiting(runtime, run).await;
    stop_again(runtime, run).await;
}

// Given: a Continue made while the run's graceful Stop is under way, so that it is deferred to
//        the terminal snapshot, and a refusal that comes before the run is terminal
// When: the deferred resume runs
// Then: it grants nothing for that later refusal, whether its observation held no refusal or an
//       older one
#[tokio::test]
async fn a_deferred_resume_during_graceful_stop_grants_nothing_for_a_later_refusal() {
    for earlier in [false, true] {
        let fixture = Fixture::new();
        let runtime = &fixture.runtime;
        host_services();
        let mut events = runtime.shared.bus.subscribe();
        let run = runtime
            .delegate_chat(
                "thread",
                Role::Worker,
                "original request".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        wait_for_waiting(runtime, run).await;
        let observed = earlier.then(|| refuse(run));
        // No await between Stop and the Continue: this executor cannot finish the run between.
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        let observation = runtime.observe_chat_resume(run).confirming_stop();
        runtime
            .resume_chat_observed(run, RunConfig::default(), observation)
            .unwrap();
        let later = refuse(run);

        runtime.wait(run).await.unwrap();
        // The first Waiting is the run's own, before the Stop; the second is the deferred
        // resume's, the one this test is about.
        let mut waiting = 0;
        while waiting < 2 {
            if matches!(events.recv().await.unwrap().kind,
                event_bus::EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Waiting, .. }) if run_id == run.to_string())
            {
                waiting += 1;
            }
        }
        assert_eq!(
            stop_confirmation_observer::seen(run),
            observed.into_iter().collect::<Vec<_>>(),
            "the deferred resume handed over what the user observed, and only that"
        );
        assert_eq!(
            stop_hold_for_tests(&run.to_string()).unwrap().refusal,
            later
        );
        assert_eq!(granted(run), None, "earlier observation: {earlier}");
        stop_again(runtime, run).await;
    }
}
