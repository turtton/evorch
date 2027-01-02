//! What the two non-human entries of a finished SDK run's continuation (ADR 0048) make of its
//! saved state: a lead input to a finished lane root, which needs a proven end, and a parent's
//! send to its finished child, which the reads that show whether the child can continue judge as
//! the send does.

use super::sdk_finished::{
    fixture_with, intent_file, leave_unanswered, pin, save_pins, saved, sdk_answered,
    set_mark_field, write_mark,
};
use super::*;
use crate::restore::{RestoredState, SdkUnsentFirst};
use crate::runtime::child_renewal::ChildEntry;
use crate::sdk_entry::{UnattendedEntry, unattended_refusal};
use crate::sdk_finished::{self as finished, Basis};
use crate::sdk_test_support::{host_services, record_session};
use providers::provider::claude_agent_sdk::{
    AcceptedInput, hold_run_end_for_tests, pending_of, run_copy_dir,
};
use providers::{ContentBlock, Message, Role as MessageRole, ToolResultContent};

fn store_of(fixture: &Fixture) -> &crate::RunStore {
    fixture.runtime.shared.run_store.get().unwrap()
}

fn upsert(fixture: &Fixture, record: &storage::RunContextRecord) {
    fixture.storage.handle().upsert_run_context(record).unwrap();
}

/// Rewrites the saved record of `run` by `change`.
fn rewrite(
    fixture: &Fixture,
    run: RunId,
    change: impl FnOnce(&mut storage::RunContextRecord, &mut RunRestoreDescriptor),
) {
    let (mut record, mut descriptor) = saved(fixture, run);
    change(&mut record, &mut descriptor);
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    upsert(fixture, &record);
}

async fn parent_and_child(fixture: &Fixture) -> (RunId, RunId) {
    let parent = fixture.terminal().await;
    let child = fixture
        .runtime
        .spawn_reserved(
            fixture.runtime.reserve_run_id(),
            Some(parent),
            Role::Worker,
            "child",
            RunConfig::default(),
        )
        .unwrap();
    fixture.runtime.wait(child).await.unwrap();
    (parent, child)
}

fn reason_of(error: RuntimeError) -> String {
    match error {
        RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::UnsupportedConfig(reason),
            ..
        } => reason,
        other => panic!("unexpected refusal: {other:?}"),
    }
}

/// What a restore of the finished child for `entry` goes on as: the basis of its host summary,
/// if it needs one, or why it is refused.
fn restored_for(
    fixture: &Fixture,
    child: RunId,
    entry: ChildEntry,
) -> Result<Option<Basis>, String> {
    let bundle = store_of(fixture).restore_bundle(child).unwrap().unwrap();
    let descriptor = serde_json::from_str(&bundle.record.config_json).unwrap();
    fixture
        .runtime
        .renew_child(&bundle, &descriptor, entry)
        .map(|(_, basis, _)| basis)
        .map_err(reason_of)
}

/// What both reads show the parent of whether it can continue the child.
fn shown(fixture: &Fixture, parent: RunId, child: RunId) -> Result<(), String> {
    let observed = fixture.runtime.continuation_availability(parent, child);
    assert_eq!(
        fixture
            .runtime
            .saved_child_continuation_availability(parent, child),
        observed,
        "both reads judge alike"
    );
    observed
}

/// The send and the reads alike, for a child no entry needs a summary for.
fn assert_every_entry(
    fixture: &Fixture,
    (parent, child): (RunId, RunId),
    expected: &Result<(), String>,
    what: &str,
) {
    for entry in [ChildEntry::ParentSend, ChildEntry::Other] {
        assert_eq!(
            restored_for(fixture, child, entry),
            expected.clone().map(|()| None),
            "{what}"
        );
    }
    assert_eq!(&shown(fixture, parent, child), expected, "{what}");
}

fn forget_session(run: RunId) {
    let binding = run_copy_dir(&run.to_string()).unwrap().join("binding.json");
    std::fs::remove_file(binding).unwrap();
}

fn plant_checkpoint(record: &mut storage::RunContextRecord) {
    record.checkpoints_json = serde_json::to_string(&[crate::CompactionCheckpoint {
        id: "ckpt-planted".into(),
        summary: Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "summary".into(),
            }],
        },
        range: (0, 1),
        protects_history: false,
        sdk_projection: None,
    }])
    .unwrap();
}

/// A model that sends a continuation to the SDK backend when the run's pins name it.
fn routed_by_pins() -> Fixture {
    fixture_with(|_, pins| pins.iter().any(|pin| pin.model == "agent-sdk")).0
}

// Given: a finished child with no first SDK answer in its pins, in each state the first-request
//        gate tells apart
// When: it is restored for its parent's send and for any other delivery, and its parent asks
//       whether it can be continued
// Then: an answered history without a checkpoint, a child the SDK does not serve, one that holds
//       a session record and one of which nothing was provably sent are restored as before;
//       otherwise it is refused, as being released while its end is under way, else as a first
//       request that cannot be proven; every entry and both reads answer alike
#[tokio::test]
async fn the_first_request_gate_of_a_finished_child() {
    host_services();
    let fixture = routed_by_pins();
    let runtime_parent_child = parent_and_child(&fixture).await;
    let (_, child) = runtime_parent_child;
    let (answered, _) = saved(&fixture, child);
    let reset = || upsert(&fixture, &answered);
    let unproven = Err(finished::first_request_unproven(false));
    let releasing = Err(finished::RELEASING.to_owned());

    save_pins(&fixture, child, vec![pin("@backend", 0, "native")]);
    assert_every_entry(&fixture, runtime_parent_child, &Ok(()), "a native child");

    reset();
    save_pins(&fixture, child, vec![pin("@backend", 0, "agent-sdk")]);
    assert_every_entry(
        &fixture,
        runtime_parent_child,
        &Ok(()),
        "answered, no checkpoint",
    );

    reset();
    leave_unanswered(&fixture, child);
    save_pins(&fixture, child, vec![pin("@backend", 0, "native")]);
    assert_every_entry(
        &fixture,
        runtime_parent_child,
        &Ok(()),
        "unanswered, not served by the SDK",
    );

    for unanswered in [true, false] {
        reset();
        if unanswered {
            leave_unanswered(&fixture, child);
        } else {
            save_pins(&fixture, child, vec![pin("@backend", 0, "agent-sdk")]);
            rewrite(&fixture, child, |record, _| plant_checkpoint(record));
        }
        let what = format!("unanswered {unanswered}, else a checkpoint without proof");
        assert_every_entry(&fixture, runtime_parent_child, &unproven, &what);

        record_session(child);
        assert_every_entry(&fixture, runtime_parent_child, &Ok(()), &what);
        {
            let id = child.to_string();
            let _end = hold_run_end_for_tests(&id);
            assert_every_entry(&fixture, runtime_parent_child, &releasing, &what);
        }
        assert_every_entry(&fixture, runtime_parent_child, &Ok(()), &what);
        forget_session(child);
        let id = child.to_string();
        let _end = hold_run_end_for_tests(&id);
        assert_every_entry(&fixture, runtime_parent_child, &releasing, &what);
    }

    reset();
    leave_unanswered(&fixture, child);
    rewrite(&fixture, child, |record, descriptor| {
        record.terminal_phase = "Error".into();
        let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
        descriptor.sdk_unsent_first = SdkUnsentFirst::of(&record.run_id, &messages);
    });
    assert_every_entry(&fixture, runtime_parent_child, &Ok(()), "provably unsent");
    {
        let id = child.to_string();
        let _end = hold_run_end_for_tests(&id);
        assert_every_entry(&fixture, runtime_parent_child, &Ok(()), "unsent, releasing");
    }

    // The run's directory is a file, so whether it holds a record cannot be looked at.
    reset();
    leave_unanswered(&fixture, child);
    let dir = run_copy_dir(&child.to_string()).unwrap();
    std::fs::remove_dir_all(&dir).ok();
    std::fs::write(&dir, "").unwrap();
    let refused = restored_for(&fixture, child, ChildEntry::ParentSend).unwrap_err();
    assert!(refused.contains("could not be looked at"), "{refused}");
    assert_every_entry(
        &fixture,
        runtime_parent_child,
        &Err(refused),
        "the record cannot be looked at",
    );
    std::fs::remove_file(dir).unwrap();
}

/// A model that cannot say where a continuation goes.
struct UnroutableModel;

#[async_trait::async_trait]
impl AgentModel for UnroutableModel {
    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        CompletingModel
            .complete(context, role, messages, tools)
            .await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn continuation_uses_sdk(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[crate::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        Err(RuntimeError::Sandbox {
            detail: "the route cannot be resolved".into(),
        })
    }
}

// Given: an unanswered finished child whose route, history or checkpoints cannot be read
//        (the history and checkpoints in what a restore reads)
// When: it is restored and asked about
// Then: it is refused with what could not be read
#[tokio::test]
async fn a_child_whose_first_request_cannot_be_judged_is_refused() {
    host_services();
    let fixture = Fixture::with_model(Arc::new(UnroutableModel));
    let runs = parent_and_child(&fixture).await;
    let (_, child) = runs;
    leave_unanswered(&fixture, child);
    let refused = restored_for(&fixture, child, ChildEntry::ParentSend).unwrap_err();
    assert!(
        refused.contains("the route cannot be resolved"),
        "{refused}"
    );
    assert_every_entry(&fixture, runs, &Err(refused), "an unresolved route");

    // The store refuses to save such a record, so only the bundle a restore reads is changed.
    let bundle = store_of(&fixture).restore_bundle(child).unwrap().unwrap();
    let descriptor = serde_json::from_str(&bundle.record.config_json).unwrap();
    for (history, checkpoints, what) in [
        (Some("not json"), None, "its saved history cannot be read"),
        (
            None,
            Some("not json"),
            "its saved checkpoints cannot be read",
        ),
    ] {
        let mut unreadable = bundle.clone();
        if let Some(history) = history {
            unreadable.record.messages_json = history.into();
        }
        if let Some(checkpoints) = checkpoints {
            unreadable.record.checkpoints_json = checkpoints.into();
        }
        let refused = fixture
            .runtime
            .renew_child(&unreadable, &descriptor, ChildEntry::ParentSend)
            .map(|(_, basis, _)| basis)
            .map_err(reason_of);
        assert_eq!(refused, Err(finished::inconsistent(what)));
    }
}

// Given: a finished child the SDK answered
// When: its session is gone or still recorded, its end is under way, or its non-human allowance
//       is used, and each entry and read asks
// Then: only the parent's send plans a host summary, refused while the end is under way and
//       then on the used allowance, as both reads say; a child that keeps its session is
//       restored by every entry whatever the allowance
#[tokio::test]
async fn only_a_summary_of_a_finished_child_is_judged_by_the_allowance() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let (parent, child) = parent_and_child(&fixture).await;
    save_pins(&fixture, child, sdk_answered());
    let blocked = Err(finished::BLOCKED.to_owned());
    let asked = |entry| restored_for(&fixture, child, entry);

    assert_eq!(asked(ChildEntry::ParentSend), Ok(Some(Basis::Input)));
    assert_eq!(asked(ChildEntry::Other), blocked);
    assert_eq!(shown(&fixture, parent, child), Ok(()));
    {
        let id = child.to_string();
        let _end = hold_run_end_for_tests(&id);
        let releasing = finished::RELEASING.to_owned();
        assert_eq!(asked(ChildEntry::ParentSend), Err(releasing.clone()));
        assert_eq!(shown(&fixture, parent, child), Err(releasing));
    }

    rewrite(&fixture, child, |_, descriptor| {
        descriptor.sdk_unattended_boundary = true;
    });
    let spent = unattended_refusal(&child.to_string(), UnattendedEntry::ParentSend);
    assert_eq!(asked(ChildEntry::ParentSend), Err(spent.clone()));
    assert_eq!(asked(ChildEntry::Other), blocked);
    assert_eq!(shown(&fixture, parent, child), Err(spent));

    record_session(child);
    assert_every_entry(&fixture, (parent, child), &Ok(()), "its session is kept");
    assert_eq!(pending_of(&child.to_string()).ok(), None);
}

/// A saved history, the completed turn the host recorded for it, and where its end is proved.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Proof {
    None,
    Text,
    Finish,
}

fn text(role: MessageRole, body: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: body.into() }],
    }
}

fn history(proof: Proof) -> Vec<Message> {
    let mut history = vec![text(MessageRole::User, "goal")];
    if proof == Proof::Finish {
        history.push(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "f".into(),
                name: "finish".into(),
                input: serde_json::json!({"result": "all done"}),
            }],
        });
        history.push(Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "f".into(),
                content: vec![ToolResultContent::Text {
                    text: "all done".into(),
                }],
                is_error: false,
            }],
        });
    }
    history.push(text(MessageRole::Assistant, "all done"));
    history
}

fn planned(
    fixture: &Fixture,
    run: RunId,
    basis: Basis,
) -> Result<crate::sdk_finished::FinishedPlan, String> {
    let (record, descriptor) = saved(fixture, run);
    let bundle = store_of(fixture).restore_bundle(run).unwrap().unwrap();
    let restored = RestoredState::for_conversation_bundle(&bundle).unwrap();
    let accepted = match basis {
        Basis::Input => Some(("prompt-again", "again")),
        Basis::Continue => Some(("continue-input:issued", finished::CONTINUE_INPUT)),
        _ => None,
    }
    .map(|(prompt_id, text)| super::super::finished::Accepted { prompt_id, text });
    fixture
        .runtime
        .finished_plan(basis, false, &record, &descriptor, &restored, accepted)
        .map_err(reason_of)
}

// Given: a finished root the SDK answered, saved in each finished phase with no proof of its end,
//        with a recorded completed turn, or ended by its own `finish`
// When: the continuation is planned for a lead input, a message of the user and a Continue
// Then: a lead input is refused over anything but a proven Done end, with nothing reserved; the
//       user's entries are planned whatever the end, and mark a possible duplicate only where no
//       completion is proven
#[tokio::test]
async fn a_lead_input_needs_a_proven_done_end_and_the_users_entries_do_not() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    save_pins(&fixture, run, sdk_answered());

    for phase in ["Done", "Error", "Stopped"] {
        for proof in [Proof::None, Proof::Text, Proof::Finish] {
            let what = format!("{phase} {proof:?}");
            rewrite(&fixture, run, |record, descriptor| {
                let history = history(proof);
                record.terminal_phase = phase.into();
                record.messages_json = serde_json::to_string(&history).unwrap();
                record.host_inputs_json = "[]".into();
                descriptor.completed_turn_end = (proof == Proof::Text).then_some(history.len());
            });
            let proven = match proof {
                Proof::None => false,
                Proof::Text => true,
                Proof::Finish => phase == "Done",
            };
            let forget = || {
                std::fs::remove_file(intent_file(run)).ok();
            };
            forget();

            let lane = planned(&fixture, run, Basis::Lane).unwrap_err();
            if phase == "Done" && proven {
                // Past the settlement: outside a delivery's own wake there is no input.
                assert!(lane.contains("no lane input to accept"), "{what}: {lane}");
            } else {
                assert_eq!(lane, finished::LANE_UNSETTLED, "{what}");
            }
            assert!(!intent_file(run).exists(), "{what}: nothing is reserved");

            for basis in [Basis::Input, Basis::Continue] {
                let plan = planned(&fixture, run, basis).unwrap();
                assert_eq!(plan.completed.is_some(), proven, "{what} {basis:?}");
                assert_eq!(plan.unknown, !proven, "{what} {basis:?}");
                forget();
            }
        }
    }
}

// Given: a finished root the SDK answered whose end is proven, without and with a saved mark of
//        a batch restored without proof
// When: the continuation is planned for a message of the user and a Continue
// Then: only the marked one is planned as a possible duplicate
#[tokio::test]
async fn a_saved_batch_mark_makes_the_users_continuation_unknown() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    save_pins(&fixture, run, sdk_answered());

    for mark in [None, Some(vec!["call-1".to_owned()])] {
        rewrite(&fixture, run, |record, descriptor| {
            let history = history(Proof::Text);
            record.terminal_phase = "Done".into();
            record.messages_json = serde_json::to_string(&history).unwrap();
            record.host_inputs_json = "[]".into();
            descriptor.completed_turn_end = Some(history.len());
            descriptor.sdk_batch_return_unknown.clone_from(&mark);
        });

        for basis in [Basis::Input, Basis::Continue] {
            std::fs::remove_file(intent_file(run)).ok();
            let plan = planned(&fixture, run, basis).unwrap();
            assert!(plan.completed.is_some(), "{mark:?} {basis:?}");
            assert_eq!(plan.unknown, mark.is_some(), "{mark:?} {basis:?}");
        }
    }
}

// Given: a finished lane root that holds the pending mark of a continuation not yet started
// When: a lead input takes it up
// Then: the mark's own completion point decides, not the saved record: with none it is refused
//       and the mark stands, and with one it is planned on an Error record
#[tokio::test]
async fn a_lead_input_that_takes_up_a_pending_mark_is_judged_by_that_mark() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let run = fixture.terminal().await;
    save_pins(&fixture, run, sdk_answered());
    rewrite(&fixture, run, |record, descriptor| {
        record.messages_json = serde_json::to_string(&history(Proof::Finish)).unwrap();
        record.host_inputs_json = "[]".into();
        descriptor.completed_turn_end = None;
    });
    write_mark(
        run,
        false,
        AcceptedInput {
            prompt_id: "prompt-planted".into(),
            position: 4,
            text_digest: AcceptedInput::digest_of("carry on"),
        },
    );
    let mark = std::fs::read(intent_file(run)).unwrap();

    assert_eq!(
        planned(&fixture, run, Basis::Lane).unwrap_err(),
        finished::LANE_UNSETTLED
    );
    assert_eq!(std::fs::read(intent_file(run)).unwrap(), mark);

    set_mark_field(run, "completed", serde_json::json!(4));
    rewrite(&fixture, run, |record, _| {
        record.terminal_phase = "Error".into();
    });
    let plan = planned(&fixture, run, Basis::Lane).unwrap();
    assert_eq!(plan.completed, Some(4));
    assert_eq!(plan.lane, crate::sdk_finished::LaneAccept::OnReceipt);
}
