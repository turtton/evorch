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
        cut: 3,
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
        tail: None,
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

mod tail {
    use super::super::*;
    use crate::context::{AfterBatch, CompactionCheckpoint, DrawnColumn, SdkProjection};
    use providers::{Message, ToolResultContent};

    fn say(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn call(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "read".into(),
                input: serde_json::json!({}),
            }],
        }
    }

    fn result_block(id: &str) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text {
                text: "done".into(),
            }],
            is_error: false,
        }
    }

    fn result(id: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![result_block(id)],
        }
    }

    fn user(text: &str) -> Message {
        say(Role::User, text)
    }

    fn context(messages: Vec<Message>) -> crate::AgentContext {
        let mut context = crate::AgentContext::new(crate::RunId::new(1), agents::Role::Worker);
        context.messages = messages;
        context
    }

    fn checkpointed(
        messages: Vec<Message>,
        range: (usize, usize),
        projection: Option<SdkProjection>,
    ) -> crate::AgentContext {
        let mut context = context(messages);
        context.apply_checkpoint(CompactionCheckpoint {
            id: "ckpt-1".into(),
            summary: user("[COMPACTION CHECKPOINT ckpt-1]"),
            range,
            protects_history: true,
            sdk_projection: projection,
        });
        context
    }

    fn drawn(first: usize, last: usize) -> SdkProjection {
        SdkProjection {
            after_batch: Some(AfterBatch {
                first,
                room: 1_000,
                drawn: Some(DrawnColumn {
                    last,
                    text: "the column".into(),
                }),
            }),
            ..Default::default()
        }
    }

    // Given: the histories a stopped boundary can be found in, and the cut it recorded
    // When: the input saved after it is looked for
    // Then: plain user input after the cut (and after a drawn column) gives the raw index it
    //       begins at, System messages are not counted, nothing after the cut and tool results
    //       alone are the existing path, and a cut inside a checkpoint, a summary, a column or
    //       beyond the history, input mixed with tool results or other blocks, model output and
    //       a plain input after a batch with no complete results are refused with a reason
    #[test]
    fn the_input_saved_after_a_stopped_boundary_is_told_apart() {
        let goal = || user("goal");
        let answer = || say(Role::Assistant, "answer");
        let anthropic = ContentBlock::Anthropic {
            block: serde_json::json!({"type": "thinking"}),
            prefix_hash: None,
        };
        let image = ContentBlock::Image {
            media_type: "image/png".into(),
            data: "AA==".into(),
        };
        let text = ContentBlock::Text { text: "x".into() };
        let sys = || say(Role::System, "system");

        // (a) after a checkpoint, a plain input
        let after = checkpointed(
            vec![sys(), goal(), answer(), user("next"), user("plain")],
            (1, 3),
            None,
        );
        assert_eq!(tail_of(&after, 2), Ok(Some(4)));
        // (b) the cut is the summary, or inside the range the checkpoint replaced
        assert!(tail_of(&after, 0).is_err());
        assert!(tail_of(&after, 1).is_ok(), "the next input is the tail");
        // (c) the cut is a drawn column, (c') the input after it is not
        let column = checkpointed(
            vec![sys(), goal(), call("c1"), result("c1"), user("plain")],
            (1, 2),
            Some(drawn(2, 3)),
        );
        assert!(
            tail_of(&column, 1).is_err(),
            "the column is not a raw message"
        );
        assert_eq!(tail_of(&column, 2), Ok(Some(4)));
        // (d) the history is shorter than the cut, (e) nothing follows it
        let plain = context(vec![sys(), goal(), answer(), user("plain")]);
        assert!(tail_of(&plain, 9).is_err());
        assert_eq!(tail_of(&plain, 3), Ok(None));
        assert_eq!(tail_of(&plain, 2), Ok(Some(3)));
        // (f) only tool results follow: the existing path
        let results = context(vec![sys(), goal(), call("c1"), result("c1")]);
        assert_eq!(tail_of(&results, 2), Ok(None));
        // (g) results and plain input, in two messages or in one
        let mixed = context(vec![sys(), goal(), call("c1"), result("c1"), user("plain")]);
        assert!(tail_of(&mixed, 2).is_err());
        let one = context(vec![
            sys(),
            goal(),
            answer(),
            Message {
                role: Role::User,
                content: vec![text.clone(), result_block("c1")],
            },
        ]);
        assert!(tail_of(&one, 2).is_err());
        // (g') text with a block the SDK cannot deliver as user input; an image is delivered
        let other = context(vec![
            goal(),
            answer(),
            Message {
                role: Role::User,
                content: vec![text.clone(), anthropic],
            },
        ]);
        assert!(tail_of(&other, 2).is_err());
        let pictured = context(vec![
            goal(),
            answer(),
            Message {
                role: Role::User,
                content: vec![text, image],
            },
        ]);
        assert_eq!(tail_of(&pictured, 2), Ok(Some(2)));
        // (h) model output after the cut
        let output = context(vec![goal(), answer(), user("x"), answer()]);
        assert!(tail_of(&output, 2).is_err());
        // (i) plain input after a batch that has no complete results, (j) after one that has
        let open = context(vec![goal(), call("c1"), user("plain")]);
        assert!(tail_of(&open, 2).is_err());
        let complete = context(vec![goal(), call("c1"), result("c1"), user("plain")]);
        assert_eq!(tail_of(&complete, 3), Ok(Some(3)));
        // (k) a System message in between is neither counted nor the start of the tail
        let between = context(vec![goal(), answer(), sys(), user("plain")]);
        assert_eq!(tail_of(&between, 2), Ok(Some(3)));
        // A cut anywhere, including far beyond the history, is judged and never panics.
        for context in [&after, &column, &plain, &one, &open, &complete, &between] {
            for cut in 0..12 {
                let _ = tail_of(context, cut);
            }
        }
    }
}
