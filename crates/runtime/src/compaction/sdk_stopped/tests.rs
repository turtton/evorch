use super::*;
use crate::compaction::policy::{CompactionSettings, TriggerDecision, should_trigger};
use crate::compose::UnconfiguredModel;

fn first(model: &str) -> SdkFirstRequest {
    SdkFirstRequest {
        route: routing::ResolvedRoute {
            profile: "sdk".into(),
            model_id: model.into(),
            attributes: config::ModelAttributes::default(),
        },
        max_tokens: None,
        reasoning_effort: None,
        edit_tool: config::EditToolConfig::Edit,
        tools: vec!["read".into()],
    }
}

fn held(refusal: Option<&str>) -> StoppedBoundary {
    StoppedBoundary {
        boundary_id: "boundary-1".into(),
        checkpoint: "ckpt-1".into(),
        refusal: refusal.map(str::to_owned),
    }
}

fn unreadable() -> UnsentError {
    UnsentError::Busy {
        run_id: "run-1".into(),
    }
}

// Given: every state of the provider's record of a run's stopped boundary and of the host's
//        checkpoints
// When: the run is classified
// Then: only a record of a boundary the host did not commit is completed first; one the host
//       committed is the next request's own business, a record that cannot be completed or read
//       stops the run, and the reason shown names the boundary
#[test]
fn a_stopped_boundary_is_completed_first_only_when_the_host_did_not_commit_it() {
    let committed = |id: &str| id == "ckpt-1";
    let uncommitted = |_: &str| false;
    assert_eq!(classify("run-1", &Ok(None), uncommitted), Class::Clear);
    assert_eq!(classify("run-1", &Ok(None), committed), Class::Clear);
    assert_eq!(
        classify("run-1", &Ok(Some(held(None))), committed),
        Class::Clear,
        "committed: completed by the next request"
    );
    assert_eq!(
        classify("run-1", &Ok(Some(held(None))), uncommitted),
        Class::Recover(held(None))
    );
    for check in [committed, uncommitted] {
        let Class::Stop(reason) = classify(
            "run-1",
            &Ok(Some(held(Some("the run's session record is gone")))),
            check,
        ) else {
            panic!("a record that cannot be completed stops the run");
        };
        assert!(
            reason.contains("boundary-1") && reason.contains("session record is gone"),
            "{reason}"
        );
    }
    let Class::Stop(reason) = classify("run-1", &Err(unreadable()), uncommitted) else {
        panic!("an unreadable record stops the run");
    };
    assert!(reason.contains("cannot be read"), "{reason}");
    let message = held_message("run-1", &held(None));
    assert!(
        message.contains("boundary-1")
            && message.contains("ckpt-1")
            && message.contains("continue the run without a new message"),
        "{message}"
    );
    let refused = input_refused_message("run-1", &held(None));
    assert!(
        refused.contains("boundary-1")
            && refused.contains("nothing was saved")
            && refused.contains("Continue the run without a new message"),
        "{refused}"
    );
}

// Given: the request a stopped boundary's completion was proved for, and the request, the
//        configuration generation and the prepared candidate as they are at the commit
// When: each of them differs alone, and all three do
// Then: each difference is named alone, none is named when nothing differs, and a request that
//       cannot be recomputed or has no destination counts as different
#[test]
fn boundary_drift_names_each_difference() {
    let expected = SdkRecoveryExpectation {
        first: first("model-a"),
        generation: 7,
    };
    let (same, other) = (first("model-a"), first("model-b"));
    let drift =
        |prepared: Option<&SdkFirstRequest>,
         recomputed: Result<Option<&SdkFirstRequest>, ()>,
         generation| boundary_drift(&expected, prepared, recomputed, generation);
    assert!(drift(Some(&same), Ok(Some(&same)), 7).is_empty());
    assert_eq!(
        drift(Some(&other), Ok(Some(&same)), 7),
        ["prepared request"]
    );
    assert_eq!(drift(None, Ok(Some(&same)), 7), ["prepared request"]);
    assert_eq!(
        drift(Some(&same), Ok(Some(&other)), 7),
        ["request at commit"]
    );
    assert_eq!(drift(Some(&same), Ok(None), 7), ["request at commit"]);
    assert_eq!(drift(Some(&same), Err(()), 7), ["request at commit"]);
    assert_eq!(drift(Some(&same), Ok(Some(&same)), 8), ["configuration"]);
    assert_eq!(
        drift(Some(&other), Ok(Some(&other)), 8),
        ["prepared request", "request at commit", "configuration"]
    );
    let mut limited = same.clone();
    limited.max_tokens = Some(1);
    assert_eq!(
        drift(Some(&same), Ok(Some(&limited)), 7),
        ["request at commit"],
        "an output limit is part of the request"
    );
}

// Given: a model selection that has not produced a request yet
// When: it is read against the member the run's instructions were frozen for, or else the member
//       and editing tool of its last request
// Then: only the same member (and the same editing tool where a last request gives one) is the
//       stopped session's; another member, another editing tool and no record at all are not,
//       each with its reason
#[test]
fn returning_to_the_stopped_member_needs_the_same_member_and_edit() {
    let proved = first("model-a");
    let same = proved.route.member_key();
    let other = first("model-b").route.member_key();
    let edit = config::EditToolConfig::Edit;
    let patch = config::EditToolConfig::ApplyPatch;
    assert_eq!(
        returns_to_stopped_member(Some(&same), None, &proved),
        Ok(())
    );
    assert_eq!(
        returns_to_stopped_member(Some(&same), Some((&other, &patch)), &proved),
        Err("the editing tool differs from the stopped session's"),
        "the frozen member wins, the last request's editing tool is compared"
    );
    assert_eq!(
        returns_to_stopped_member(None, Some((&same, &edit)), &proved),
        Ok(())
    );
    assert_eq!(
        returns_to_stopped_member(None, Some((&other, &edit)), &proved),
        Err("the selected member is not the stopped session's")
    );
    assert_eq!(
        returns_to_stopped_member(Some(&other), None, &proved),
        Err("the selected member is not the stopped session's")
    );
    assert_eq!(
        returns_to_stopped_member(None, None, &proved),
        Err("nothing records the member the stopped session was started for")
    );
}

// Given: the outcomes of completing a stopped boundary, and a run with and without an open tool
//        batch
// When: the loop reads each outcome
// Then: a completed or committed boundary hands the run on and holds every other compaction until
//       its first request is answered, whether or not a batch is open; a refusal or a secret
//       hands the outcome back and changes nothing
#[test]
fn a_recovered_boundary_holds_every_compaction_until_its_first_request_is_answered() {
    let settings = CompactionSettings::default();
    let recovered = || Recovered {
        first: first("model-a"),
        generation: std::sync::Arc::new(UnconfiguredModel) as std::sync::Arc<dyn AgentModel>,
    };
    for open in [None, Some(3)] {
        for make in [Recovery::Recovered, Recovery::Committed] {
            let mut state = CompactionLoopState {
                sdk_open_batch: open,
                ..Default::default()
            };
            assert!(
                !state.restart_b_pending
                    && should_trigger(&state, &settings, 1_000_000, 1_000)
                        == TriggerDecision::Trigger
            );
            assert!(take_recovered(make(Box::new(recovered())), &mut state).is_ok());
            assert!(state.restart_b_pending, "open batch {open:?}");
            assert_eq!(
                should_trigger(&state, &settings, 1_000_000, 1_000),
                TriggerDecision::AwaitingFirstRequest
            );
        }
        for outcome in [Recovery::Secret, Recovery::Stopped("why".into())] {
            let mut state = CompactionLoopState {
                sdk_open_batch: open,
                ..Default::default()
            };
            assert!(take_recovered(outcome, &mut state).is_err());
            assert!(!state.restart_b_pending);
        }
    }
}
