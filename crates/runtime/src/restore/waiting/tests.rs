use super::*;
use crate::quiesce::{ObservedGeneration, WaitContinuation, WaitPayload};
use providers::{Role, ToolResultContent};
use serde_json::json;

fn fixture() -> (storage::RunContextRecord, Vec<DurableWait>, Vec<Message>) {
    let run = crate::RunId::new(1);
    let input = json!({"run_ids":["run-2","run-3"],"mode":"all"});
    let legacy = json!({"run_id":"run-2","timeout_ms":99});
    let messages = vec![
        Message {
            role: Role::System,
            content: vec![ContentBlock::Text {
                text: "stable instructions".into(),
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "work".into(),
            }],
        },
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolUse {
                    id: "read-0".into(),
                    name: "read".into(),
                    input: json!({"path":"a"}),
                },
                ContentBlock::ToolUse {
                    id: "wait-1".into(),
                    name: "wait".into(),
                    input: input.clone(),
                },
                ContentBlock::ToolUse {
                    id: "wait-2".into(),
                    name: "wait".into(),
                    input: legacy.clone(),
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "read-0".into(),
                content: vec![ToolResultContent::Text {
                    text: "done".into(),
                }],
                is_error: false,
            }],
        },
    ];
    let waits: Vec<_> = [("wait-1", input, 1), ("wait-2", legacy, 2)]
        .into_iter()
        .map(|(id, input, position)| {
            let (targets, mode, legacy_result) = wait_targets(&input).unwrap();
            DurableWait {
                requester: run,
                targets,
                mode,
                tool_call_id: id.into(),
                completions: vec![ObservedGeneration {
                    id: "run-2".into(),
                    generation: 7,
                }],
                questions: vec![ObservedGeneration {
                    id: "q".into(),
                    generation: 11,
                }],
                answers: vec![ObservedGeneration {
                    id: "a".into(),
                    generation: 12,
                }],
                continuation: WaitContinuation {
                    tool_name: "wait".into(),
                    legacy_result,
                    consume_mailbox: true,
                    payload: Some(WaitPayload {
                        position,
                        input,
                        kind: WaitKind::Runs,
                    }),
                },
            }
        })
        .collect();
    let descriptor: RunRestoreDescriptor = serde_json::from_value(json!({
        "role":"worker","name":null,"parent_run_id":null,"interactive":false,"keep_alive":false,
        "category":null,"load_skills":[],"model_preference":null,"restorable":true,
        "non_restorable_reason":null,"recovery_boundary":"tools_waiting","recovery_waits":waits,
    }))
    .unwrap();
    let record = storage::RunContextRecord {
        run_id: run.to_string(),
        role: "worker".into(),
        name: "worker".into(),
        parent_run_id: None,
        config_json: serde_json::to_string(&descriptor).unwrap(),
        messages_json: serde_json::to_string(&messages).unwrap(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Checkpoint".into(),
        restorable: true,
        updated_at_ns: 1,
        host_inputs_json: "[\"prompt-1\"]".into(),
    };
    (record, waits, messages)
}

#[test]
fn explicit_human_continue_appends_abort_results_without_rewriting_or_observing_waits() {
    let (record, waits, messages) = fixture();
    let bundle = storage::thread_index::SnapshotBundle {
        record,
        header_revision: 0,
        snapshot_revision: 17,
        source_revision: 19,
        provenance: None,
        latest_note: None,
    };
    let before = bundle.record.clone();
    assert!(RestoredState::for_conversation_bundle(&bundle).is_err());
    let restored = RestoredState::for_human_recovery_bundle(&bundle).unwrap();
    assert_eq!(&restored.messages[..messages.len()], messages);
    let outputs: Vec<_> = restored.messages[messages.len()..]
        .iter()
        .flat_map(|m| &m.content)
        .map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                ..
            } => (tool_call_id.as_str(), *is_error),
            _ => panic!("only abort tool results may be appended"),
        })
        .collect();
    assert_eq!(outputs, [("wait-1", true), ("wait-2", true)]);
    assert!(restored.recovery_waits.is_empty());
    assert_eq!(restored.snapshot_revision.get(), Some(17));
    assert_eq!(bundle.record.messages_json, before.messages_json);
    let descriptor: RunRestoreDescriptor =
        serde_json::from_str(&bundle.record.config_json).unwrap();
    assert_eq!(descriptor.recovery_waits, waits);
}

#[test]
fn tools_waiting_loader_retains_exact_batch_and_completed_results() {
    let (record, waits, messages) = fixture();
    let before = record.clone();
    validate_recovery_waits(&record, &waits).unwrap();
    assert!(RestoredState::from_record(&record).is_err());
    let bundle = storage::thread_index::SnapshotBundle {
        record,
        header_revision: 0,
        snapshot_revision: 17,
        source_revision: 19,
        provenance: None,
        latest_note: None,
    };
    let restored = RestoredState::from_recovery_bundle(&bundle, &waits).unwrap();
    assert_eq!(restored.messages, messages);
    assert_eq!(restored.recovery_waits, waits);
    assert_eq!(restored.snapshot_revision.get(), Some(17));
    assert_eq!(restored.host_inputs, vec!["prompt-1"]);
    assert_eq!(bundle.record, before);
    assert!(restored.recovery_waits[1].continuation.legacy_result);
}

#[test]
fn tools_waiting_proof_rejects_mismatched_contract_dimensions() {
    let (record, waits, messages) = fixture();
    type Mutation = fn(&mut Vec<DurableWait>);
    let mutations: &[Mutation] = &[
        |w| w[0].requester = crate::RunId::new(99),
        |w| w[0].targets.reverse(),
        |w| w[0].mode = DurableWaitMode::Any,
        |w| w[0].tool_call_id = "foreign".into(),
        |w| w[0].continuation.tool_name = "delegate".into(),
        |w| w[0].continuation.consume_mailbox = false,
        |w| w[0].continuation.legacy_result = true,
        |w| w[0].continuation.payload.as_mut().unwrap().position = 0,
        |w| w[0].continuation.payload.as_mut().unwrap().input = json!({}),
        |w| w[0].continuation.payload = None,
        |w| w[0].completions[0].id = "run-9".into(),
        |w| {
            let duplicate = w[0].questions[0].clone();
            w[0].questions.push(duplicate);
        },
        |w| {
            w.pop();
        },
        |w| w.reverse(),
    ];
    for mutate in mutations {
        let mut changed = waits.clone();
        mutate(&mut changed);
        assert!(validate_wait_messages(crate::RunId::new(1), &messages, &changed).is_err());
    }
    assert!(validate_recovery_waits(&record, &[]).is_err());
    let mut record = record;
    let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    descriptor.recovery_boundary = Some(CheckpointBoundary::ToolsApplied);
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    assert!(validate_recovery_waits(&record, &waits).is_err());
}

#[test]
fn unexecuted_external_tail_and_duplicate_or_reordered_results_are_not_safe() {
    let (_, waits, mut messages) = fixture();
    messages[2].content.push(ContentBlock::ToolUse {
        id: "shell-tail".into(),
        name: "shell".into(),
        input: json!({"command":"touch file"}),
    });
    assert!(validate_wait_messages(crate::RunId::new(1), &messages, &waits).is_err());
    messages[2].content.pop();
    messages.push(messages[3].clone());
    assert!(validate_wait_messages(crate::RunId::new(1), &messages, &waits).is_err());
    messages.pop();
    if let ContentBlock::ToolResult { tool_call_id, .. } = &mut messages[3].content[0] {
        *tool_call_id = "wait-1".into();
    }
    assert!(validate_wait_messages(crate::RunId::new(1), &messages, &waits).is_err());
}

#[test]
fn reply_deadline_and_answer_set_round_trip_without_rebasing() {
    let (_, mut waits, mut messages) = fixture();
    waits.truncate(1);
    messages[2].content.truncate(2);
    let input = json!({"message_id":"msg-4","timeout_ms":1000});
    messages[2].content[1] = ContentBlock::ToolUse {
        id: "wait-1".into(),
        name: "wait_reply".into(),
        input: input.clone(),
    };
    let wait = &mut waits[0];
    wait.targets = vec![crate::RunId::new(2)];
    wait.mode = DurableWaitMode::Any;
    wait.continuation.tool_name = "wait_reply".into();
    wait.continuation.payload = Some(WaitPayload {
        position: 1,
        input,
        kind: WaitKind::Reply {
            message_id: "msg-4".into(),
            deadline_unix_ms: 12345,
            delivered_answer_ids: vec!["a".into()],
        },
    });
    validate_wait_messages(crate::RunId::new(1), &messages, &waits).unwrap();
    let decoded: Vec<DurableWait> =
        serde_json::from_str(&serde_json::to_string(&waits).unwrap()).unwrap();
    assert_eq!(decoded, waits);
    if let WaitKind::Reply { message_id, .. } =
        &mut waits[0].continuation.payload.as_mut().unwrap().kind
    {
        *message_id = "wrong".into();
    }
    assert!(validate_wait_messages(crate::RunId::new(1), &messages, &waits).is_err());
}

// Given: a saved wait whose raw call input carries the nulls Codex answers with
// When: the unfinished batch is validated, and again after only the payload's copy is changed
// Then: the raw input is accepted and read as the omitted call, while a payload that differs
// from the saved tool call (a null rewritten as omitted, or the reverse) is a tampering
#[test]
fn null_arguments_are_read_as_omitted_but_the_saved_input_must_match_exactly() {
    let (_, waits, messages) = fixture();
    let run = crate::RunId::new(1);
    let raw = json!({"run_id": "run-2", "run_ids": ["run-3"], "mode": null, "timeout_ms": null});
    let mut with_nulls = messages.clone();
    let mut waits_with_nulls = waits.clone();
    let normalized = json!({"run_ids": ["run-2", "run-3"]});
    assert_eq!(
        wait_targets(&raw).unwrap(),
        wait_targets(&normalized).unwrap()
    );
    if let ContentBlock::ToolUse { input, .. } = &mut with_nulls[2].content[1] {
        *input = raw.clone();
    }
    let payload = waits_with_nulls[0].continuation.payload.as_mut().unwrap();
    payload.input = raw.clone();
    waits_with_nulls[0].mode = DurableWaitMode::Any;
    validate_wait_messages(run, &with_nulls, &waits_with_nulls).unwrap();

    let mut rewritten = waits_with_nulls.clone();
    rewritten[0].continuation.payload.as_mut().unwrap().input = normalized.clone();
    assert!(validate_wait_messages(run, &with_nulls, &rewritten).is_err());
    let mut reverse = waits.clone();
    reverse[0].continuation.payload.as_mut().unwrap().input = raw;
    assert!(validate_wait_messages(run, &messages, &reverse).is_err());
}

// Given: an awaited delegate whose saved input has `background: null`
// When: the delegate wave is validated
// Then: it is a foreground wait like an input without the key; `true`, a string and a number
// are not foreground and stay rejected
#[test]
fn a_null_background_is_foreground_and_other_values_are_not() {
    let run = crate::RunId::new(1);
    let child = crate::RunId::new(2);
    let make = |background: serde_json::Value| {
        let mut input = json!({"target": {"role": "worker", "category": null}, "prompt": "p", "review_of": null});
        input["background"] = background;
        let wave = vec![crate::quiesce::DelegateWaitCall {
            tool_call_id: "delegate-1".into(),
            child,
        }];
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "delegate-1".into(),
                name: "delegate".into(),
                input: input.clone(),
            }],
        }];
        let waits = vec![DurableWait {
            requester: run,
            targets: vec![child],
            mode: DurableWaitMode::All,
            tool_call_id: "delegate-1".into(),
            completions: Vec::new(),
            questions: Vec::new(),
            answers: Vec::new(),
            continuation: WaitContinuation {
                tool_name: "delegate".into(),
                legacy_result: false,
                consume_mailbox: false,
                payload: Some(WaitPayload {
                    position: 0,
                    input,
                    kind: WaitKind::Delegates { calls: wave },
                }),
            },
        }];
        validate_wait_messages(run, &messages, &waits)
    };
    make(json!(null)).unwrap();
    make(json!(false)).unwrap();
    for other in [json!(true), json!("false"), json!(0)] {
        assert!(make(other.clone()).is_err(), "{other}");
    }
}
