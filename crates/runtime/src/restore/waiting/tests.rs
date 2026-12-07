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
            let duplicate = w[0].completions[0].clone();
            w[0].completions.push(duplicate);
        },
        |w| {
            let duplicate = w[0].answers[0].clone();
            w[0].answers.push(duplicate);
        },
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

// Given: a reply wait of a record an older build wrote (the tool is retired, and this build does
//        not seal one)
// When: one dimension of its contract is changed at a time
// Then: each is refused, so a reply wait is never read as a wait whose end is summarized
#[test]
fn a_reply_wait_with_a_broken_contract_is_refused() {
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
    type Mutation = fn(&mut DurableWait);
    let mutations: &[Mutation] = &[
        |w| w.targets.push(crate::RunId::new(3)),
        |w| w.mode = DurableWaitMode::All,
        |w| w.continuation.legacy_result = true,
        |w| w.continuation.consume_mailbox = false,
        |w| w.continuation.tool_name = "wait".into(),
        |w| w.answers.clear(),
        |w| {
            let answer = w.answers[0].clone();
            w.answers.push(answer);
        },
        |w| {
            if let WaitKind::Reply {
                deadline_unix_ms, ..
            } = &mut w.continuation.payload.as_mut().unwrap().kind
            {
                *deadline_unix_ms = 0;
            }
        },
        |w| w.continuation.payload.as_mut().unwrap().input = json!({"message_id":"msg-4"}),
    ];
    for mutate in mutations {
        let mut changed = waits.clone();
        mutate(&mut changed[0]);
        assert!(validate_wait_messages(crate::RunId::new(1), &messages, &changed).is_err());
    }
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

/// A batch of one finished `read` and two `delegate` calls with the same name and the same
/// arguments (told apart by their IDs only), sealed on the wave of the two children.
fn delegate_wave_fixture() -> (Vec<DurableWait>, Vec<Message>) {
    let run = crate::RunId::new(1);
    let input = json!({"target":{"role":"worker"},"prompt":"same"});
    let wave = vec![
        crate::quiesce::DelegateWaitCall {
            tool_call_id: "delegate-1".into(),
            child: crate::RunId::new(2),
        },
        crate::quiesce::DelegateWaitCall {
            tool_call_id: "delegate-2".into(),
            child: crate::RunId::new(3),
        },
    ];
    let call = |id: &str, name: &str, input: &serde_json::Value| ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: input.clone(),
    };
    let messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                call("read-0", "read", &json!({"path":"a"})),
                call("delegate-1", "delegate", &input),
                call("delegate-2", "delegate", &input),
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
    let waits = wave
        .iter()
        .enumerate()
        .map(|(index, own)| DurableWait {
            requester: run,
            targets: wave.iter().map(|call| call.child).collect(),
            mode: DurableWaitMode::All,
            tool_call_id: own.tool_call_id.clone(),
            completions: Vec::new(),
            questions: Vec::new(),
            answers: Vec::new(),
            continuation: WaitContinuation {
                tool_name: "delegate".into(),
                legacy_result: false,
                consume_mailbox: false,
                payload: Some(WaitPayload {
                    position: index + 1,
                    input: input.clone(),
                    kind: WaitKind::Delegates {
                        calls: wave.clone(),
                    },
                }),
            },
        })
        .collect();
    (waits, messages)
}

fn wave_of(wait: &mut DurableWait) -> &mut Vec<crate::quiesce::DelegateWaitCall> {
    let WaitKind::Delegates { calls } = &mut wait.continuation.payload.as_mut().unwrap().kind
    else {
        panic!("a delegate wave")
    };
    calls
}

// Given: a batch whose `read` finished and whose two same-named, same-argument `delegate` calls
//        wait on their own children
// When: the unfinished calls are validated against the recorded waits
// Then: the wave is the unfinished set of the batch, not the batch's calls (the finished
//       sibling is no part of it), and each call keeps its own child
#[test]
fn a_delegate_wave_is_the_unfinished_calls_of_a_batch_with_a_finished_sibling() {
    let (waits, messages) = delegate_wave_fixture();
    validate_wait_messages(crate::RunId::new(1), &messages, &waits).unwrap();
}

// Given: the same batch, with the record changed in one place at a time
// When: it is validated
// Then: a continuation that is not the original wave is refused: another tool's name, another
//       wait kind in one of the calls, a wave in another order or with another child or a child
//       twice, a call missing from or foreign to the wave, a finished sibling named as part of
//       the wave, targets or mode that are not the wave's, a mailbox consumed or a legacy
//       result, a payload position or input that is not the call's
#[test]
fn a_forged_or_misdirected_delegate_wave_is_refused() {
    let (waits, messages) = delegate_wave_fixture();
    type Mutation = fn(&mut Vec<DurableWait>);
    let mutations: &[(&str, Mutation)] = &[
        ("the wait tool's name", |w| {
            w[0].continuation.tool_name = "wait".into()
        }),
        ("another kind in one call", |w| {
            w[1].continuation.payload.as_mut().unwrap().kind = WaitKind::Runs
        }),
        ("an events wait for a delegate call", |w| {
            w[0].continuation.payload.as_mut().unwrap().kind = WaitKind::Events
        }),
        ("a wave in the other order", |w| {
            w.iter_mut().for_each(|wait| wave_of(wait).reverse())
        }),
        ("one wait with another order", |w| {
            wave_of(&mut w[1]).reverse()
        }),
        ("another child in the wave", |w| {
            w.iter_mut()
                .for_each(|wait| wave_of(wait)[1].child = crate::RunId::new(9))
        }),
        ("another child in one wait's wave", |w| {
            wave_of(&mut w[0])[1].child = crate::RunId::new(9)
        }),
        ("the same child twice", |w| {
            w.iter_mut()
                .for_each(|wait| wave_of(wait)[1].child = crate::RunId::new(2))
        }),
        ("a call missing from the wave", |w| {
            w.iter_mut().for_each(|wait| {
                wave_of(wait).pop();
            })
        }),
        ("a call of the batch that is no wait", |w| {
            w.iter_mut().for_each(|wait| {
                wave_of(wait)[1].tool_call_id = "read-0".into();
            })
        }),
        ("a foreign call", |w| {
            w.iter_mut().for_each(|wait| {
                wave_of(wait)[1].tool_call_id = "delegate-9".into();
            })
        }),
        ("the finished sibling in the wave", |w| {
            w.iter_mut().for_each(|wait| {
                wave_of(wait).insert(
                    0,
                    crate::quiesce::DelegateWaitCall {
                        tool_call_id: "read-0".into(),
                        child: crate::RunId::new(7),
                    },
                );
            })
        }),
        ("targets that are not the wave's", |w| {
            w[0].targets.reverse()
        }),
        ("a mode of any", |w| w[0].mode = DurableWaitMode::Any),
        ("a consumed mailbox", |w| {
            w[0].continuation.consume_mailbox = true
        }),
        ("a legacy result", |w| {
            w[0].continuation.legacy_result = true
        }),
        ("a payload position of the finished sibling", |w| {
            w[0].continuation.payload.as_mut().unwrap().position = 0
        }),
        ("another input", |w| {
            w[1].continuation.payload.as_mut().unwrap().input = json!({"prompt":"other"})
        }),
        ("a call of another run", |w| {
            w[0].requester = crate::RunId::new(5)
        }),
        ("one wait only", |w| {
            w.pop();
        }),
        ("the waits in the other order", |w| w.reverse()),
        ("a completion of a child outside the wave", |w| {
            w[0].completions.push(ObservedGeneration {
                id: "run-9".into(),
                generation: 1,
            })
        }),
    ];
    for (what, mutate) in mutations {
        let mut changed = waits.clone();
        mutate(&mut changed);
        assert!(
            validate_wait_messages(crate::RunId::new(1), &messages, &changed).is_err(),
            "{what} was accepted"
        );
    }
    let mut results_first = messages.clone();
    results_first.swap(0, 1);
    assert!(
        validate_wait_messages(crate::RunId::new(1), &results_first, &waits).is_err(),
        "a result before its call was accepted"
    );
    let mut answered = messages;
    if let ContentBlock::ToolResult { tool_call_id, .. } = &mut answered[1].content[0] {
        *tool_call_id = "delegate-1".into();
    }
    assert!(
        validate_wait_messages(crate::RunId::new(1), &answered, &waits).is_err(),
        "a wave one of whose calls is already answered was accepted"
    );
}

fn wave_record(waits: &[DurableWait], messages: &[Message]) -> storage::RunContextRecord {
    let descriptor: RunRestoreDescriptor = serde_json::from_value(json!({
        "role":"orchestrator","name":null,"parent_run_id":null,"interactive":false,"keep_alive":false,
        "category":null,"load_skills":[],"model_preference":null,"restorable":true,
        "non_restorable_reason":null,"recovery_boundary":"tools_waiting","recovery_waits":waits,
    }))
    .unwrap();
    storage::RunContextRecord {
        run_id: crate::RunId::new(1).to_string(),
        role: "orchestrator".into(),
        name: "orchestrator".into(),
        parent_run_id: None,
        config_json: serde_json::to_string(&descriptor).unwrap(),
        messages_json: serde_json::to_string(messages).unwrap(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Checkpoint".into(),
        restorable: true,
        updated_at_ns: 1,
        host_inputs_json: "[\"prompt-1\"]".into(),
    }
}

// Given: the saved record of a run sealed on a delegate wave, as saved and with one child of the
//        wave replaced by another run
// When: the run's recovery waits are validated against its record
// Then: the saved wave is accepted and the replaced one stops that run with a typed corrupt-
//       context failure naming the wait contract, before anything is restored or started
#[test]
fn a_delegate_wave_record_with_another_child_stops_only_its_run_with_a_typed_failure() {
    let (waits, messages) = delegate_wave_fixture();
    validate_recovery_waits(&wave_record(&waits, &messages), &waits).unwrap();
    let mut forged = waits.clone();
    forged
        .iter_mut()
        .for_each(|wait| wave_of(wait)[1].child = crate::RunId::new(9));
    let record = wave_record(&forged, &messages);
    // The descriptor and the waits handed to validation both name the other child: the wave
    // no longer matches its own targets.
    let error = validate_recovery_waits(&record, &forged).unwrap_err();
    assert!(
        matches!(
            error,
            crate::RuntimeError::RunRestoreFailed {
                reason: crate::RunRestoreFailure::CorruptContext(_),
                ..
            }
        ),
        "{error:?}"
    );
    let mismatched = wave_record(&waits, &messages);
    assert!(validate_recovery_waits(&mismatched, &forged).is_err());
}
