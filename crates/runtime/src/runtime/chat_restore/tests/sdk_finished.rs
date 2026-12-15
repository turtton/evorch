//! A finished run served by the Claude Agent SDK backend cannot be continued: its session ended
//! with it. The refusal is judged from the saved backend facts, never from a provider name.
use super::*;

fn pin(chain: &str, position: usize, model: &str) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: chain.into(),
        position,
        profile: "claude".into(),
        model: model.into(),
        attributes: config::ModelAttributes::default(),
    }
}

/// The pins a run saves once the SDK backend has answered in its history.
fn sdk_answered() -> Vec<crate::RoutePinRecord> {
    vec![
        pin("@backend", 0, "agent-sdk"),
        pin("@first-sdk-end", 2, ""),
    ]
}

/// Rewrites the saved route pins of `run`, as another backend's run would have saved them.
fn save_pins(fixture: &Fixture, run: RunId, pins: Vec<crate::RoutePinRecord>) {
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    descriptor.route_pins = pins;
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

// Given: a Done root whose history the SDK backend answered in, and whose SDK session is gone
// When: a follow-up is sent to it
// Then: it is refused with the reason before any run is registered or model input is sent
#[tokio::test]
async fn follow_up_to_a_finished_sdk_root_is_refused_with_a_reason() {
    let fixture = Fixture::new();
    let run = fixture.terminal().await;
    save_pins(&fixture, run, sdk_answered());

    let result = fixture
        .runtime
        .continue_goal(run, "again".into(), RunConfig::default());

    let Err(RuntimeError::RunRestoreFailed {
        reason: RunRestoreFailure::UnsupportedConfig(reason),
        ..
    }) = result
    else {
        panic!("expected a refused restore, got {result:?}");
    };
    assert!(reason.contains("Claude Agent SDK") && reason.contains("new run or thread"));
    assert_eq!(
        *fixture.runtime.entry(run).unwrap().phase_rx.borrow(),
        AgentRunPhase::Done
    );
}

// Given: Done roots that never saw an SDK answer: no backend facts, a native pin, and an SDK pin
//        the run never used
// When: a follow-up is sent to each
// Then: all continue exactly as before
#[tokio::test]
async fn follow_up_to_a_finished_non_sdk_root_still_continues() {
    for pins in [
        Vec::new(),
        vec![pin("@backend", 0, "native")],
        vec![pin("@backend", 0, "agent-sdk")],
    ] {
        let fixture = Fixture::new();
        let run = fixture.terminal().await;
        save_pins(&fixture, run, pins);

        fixture
            .runtime
            .continue_goal(run, "again".into(), RunConfig::default())
            .unwrap();
    }
}

// Given: a finished child whose history the SDK backend answered in, and one that it did not
// When: its parent asks whether it can be continued
// Then: only the SDK child is not continuable, with a reason; sending to it is refused too
#[tokio::test]
async fn finished_sdk_child_is_not_continuable_and_says_why() {
    let fixture = Fixture::new();
    let parent = fixture.terminal().await;
    let spawn_child = || {
        fixture
            .runtime
            .spawn_reserved(
                fixture.runtime.reserve_run_id(),
                Some(parent),
                Role::Worker,
                "child",
                RunConfig::default(),
            )
            .unwrap()
    };
    let sdk_child = spawn_child();
    let native_child = spawn_child();
    for child in [sdk_child, native_child] {
        fixture.runtime.wait(child).await.unwrap();
    }
    save_pins(&fixture, sdk_child, sdk_answered());
    save_pins(&fixture, native_child, vec![pin("@backend", 0, "native")]);

    let reason = fixture
        .runtime
        .continuation_availability(parent, sdk_child)
        .unwrap_err();
    assert!(reason.contains("Claude Agent SDK") && reason.contains("new run or thread"));
    fixture
        .runtime
        .continuation_availability(parent, native_child)
        .unwrap();

    let store = fixture.runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(sdk_child).unwrap().unwrap();
    let descriptor: RunRestoreDescriptor =
        serde_json::from_str(&bundle.record.config_json).unwrap();
    let refusal = fixture.runtime.renewed_child_state(&bundle, &descriptor);
    assert!(matches!(
        refusal,
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::UnsupportedConfig(_),
            ..
        })
    ));
}
