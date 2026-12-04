#![cfg(target_os = "linux")]
//! Core restarts of a run on the `agent-sdk` backend (ADR 0048 §3, PR 1B-b1): the repository's
//! planned-handoff evidence (quiesce, capture, tool snapshot, adoption, the one-use tools-only
//! boundary, recovery activation) driven over the real routing factory, the pinned bundle in
//! the product sandbox and an input-derived loopback mock.
//!
//! The old process is a runtime that is dropped after its capture; its SDK children end with it
//! (`suspend_all` stands in for the process exit). The new process is a second runtime over the
//! same storage, which restores the chat from what was captured and resumes the SDK session
//! from the run's own copy. Assertions on the wire are made on the bytes the mock received, not
//! on usage numbers.
mod claude_agent_sdk_support;
mod support;

use std::collections::BTreeMap;

use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;
use providers::provider::claude_agent_sdk as sdk;
use runtime::quiesce::{HostRestartGate, HostRestartPhase, RecoveryRecipe, ResumePolicy};
use runtime::{CurrentRecoveryAuthority, RunConfig, RunId};
use serde_json::Value;
use storage::recovery::restart::RestartMutation;

const TOLERANCE_TOKENS: usize = 32;
const NEW_BUILD: &str = "different-fixture-build";
const THREAD: &str = "sdk-restart-thread";

fn reuses_previous_input(previous: &Recorded, next: &Recorded) -> bool {
    next.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= previous.prompt_bytes
}

fn binding_of(dir: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("binding.json")).unwrap()).unwrap()
}

/// The tool definitions the CLI sent, by name in order, each with its schema.
fn wire_tools(request: &Recorded) -> Vec<(String, Value)> {
    request.body["tools"]
        .as_array()
        .expect("the request carries tools")
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap().to_owned(),
                tool["input_schema"].clone(),
            )
        })
        .collect()
}

/// The call IDs and results the request carries: the call/result pairing the model sees.
fn pairing(request: &Recorded) -> Vec<(String, String)> {
    let mut calls = Vec::new();
    for message in request.body["messages"].as_array().unwrap() {
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_use" {
                calls.push(block["id"].as_str().unwrap().to_owned());
            }
        }
    }
    let results: Vec<(String, String)> = request
        .tool_results
        .iter()
        .map(|result| (result.id.clone(), result.text.clone()))
        .collect();
    assert_eq!(
        calls,
        results.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        "every call has its result, in order"
    );
    results
}

fn run_config() -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        model_preference: Some(runtime::ModelPreference {
            profile: PROFILE.into(),
            model: Some(MODEL.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    }
}

async fn turn(process: &Process, events: &mut event_bus::EventReceiver, run: RunId, text: &str) {
    process.runtime.send_message(run, text.into()).unwrap();
    until_phase(events, run, AgentRunPhase::Waiting).await;
}

struct Restarted {
    rig: Rig,
    process: Process,
    events: event_bus::EventReceiver,
    run: RunId,
    /// What the SDK received before the restart: the last request of the old process.
    original: Recorded,
    session_before: Value,
    boundary_applied: bool,
}

/// A chat with a tool call and result in its history, planned-restarted into a build whose
/// `read` has `changed_read`'s schema. Returns once the run is active again in the new process.
async fn planned_handoff(changed_read: bool) -> Restarted {
    let rig = Rig::start().await.with_storage();
    let storage = rig.db.as_ref().unwrap();
    let config = storage::StorageConfig {
        db_path: rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    };
    let mut events = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            THREAD,
            runtime::Role::Worker,
            format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#),
            run_config(),
        )
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run, "second question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let original = rig.mock.requests().last().unwrap().clone();
    assert_eq!(rig.mock.requests().len(), 3);
    assert_eq!(
        rig.executed.count(),
        1,
        "the call ran once, before the restart"
    );
    let copy = rig.copy_of(run).expect("the run has a copy");
    let session_before = binding_of(&copy)["session_id"].clone();

    // The repository's planned-handoff capture of the old process.
    let recipes = BTreeMap::from([(
        run,
        RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    )]);
    rig.runtime.begin_planned_restart_quiesce(&recipes).unwrap();
    rig.runtime.wait_quiesced().await.unwrap();
    let fence = rig.runtime.fence_dispatch_restart().await.unwrap();
    let gate = HostRestartGate::default();
    assert!(gate.transition(1, HostRestartPhase::Sealing));
    let sealed = gate.sealed(&rig.runtime, 1, fence).await.unwrap();
    let old_input = rig
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
        .provider_input
        .unwrap();
    let mut metadata = support::fixture_restart_metadata("sdk-restart");
    metadata.old_builtin_tool_names = old_input
        .request
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    metadata.planned_target_mut().unwrap().successor_build = NEW_BUILD.into();
    let tx = storage
        .handle()
        .mutate_restart(
            "sdk-restart".into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut session = sealed.begin_capture(&rig.runtime, &tx, recipes).unwrap();
    rig.runtime
        .persist_restart_capture_expected(&mut session)
        .unwrap();
    rig.runtime
        .persist_restart_tool_snapshot(
            &mut session,
            run,
            &old_input.request.tools,
            "fixture-permissions",
        )
        .unwrap();
    let committed = rig.runtime.commit_restart_capture(&mut session).unwrap();
    storage
        .handle()
        .mutate_restart(
            "sdk-restart".into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();
    assert!(
        rig.copy_of(run).is_some(),
        "parking a run for a restart is not its end: the copy stays"
    );

    // The old process is gone: its SDK children end with it, the copy and binding stay.
    sdk::suspend_all().await;
    rig.settle().await;
    assert!(rig.children().is_empty(), "{:?}", rig.children());
    assert_eq!(binding_of(&copy)["holder"], 0);

    // The new process adopts the handoff and checks the tools-only evidence.
    let process = rig.next_process(changed_read);
    let restarted = &process.runtime;
    let mut restarted_events = process.bus.subscribe();
    let fixture_db = storage::Database::open(&config).unwrap();
    let proof = support::inherited_fixture_proof(&fixture_db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    let tx = fixture_db
        .restart_transaction("sdk-restart")
        .unwrap()
        .unwrap();
    let incarnation = tx
        .expected
        .iter()
        .find(|member| member.run_id == run.to_string())
        .unwrap()
        .incarnation
        .clone();
    let mut candidate = old_input.clone();
    if changed_read {
        candidate
            .request
            .tools
            .iter_mut()
            .find(|tool| tool.name == READ)
            .unwrap()
            .input_schema = changed_read_schema();
    }
    let new_catalog = restarted.restart_builtin_tool_catalog(&candidate.request.tools);
    let evidence = restarted
        .prepare_restart_tool_evidence(
            run,
            &incarnation,
            &candidate,
            &new_catalog,
            "fixture-permissions",
        )
        .unwrap();
    assert_eq!(evidence.boundary, changed_read);
    if changed_read {
        assert!(
            restarted
                .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
                .is_err(),
            "the boundary is consumed only once the successor is Ready"
        );
    }
    let tx = fixture_db
        .restart_transaction("sdk-restart")
        .unwrap()
        .unwrap();
    storage
        .handle()
        .mutate_restart(
            "sdk-restart".into(),
            Some(tx.revision),
            RestartMutation::Ready { at_ms: 123 },
        )
        .unwrap();
    let boundary = restarted
        .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
        .unwrap();
    let boundary_applied = boundary.is_some();
    if let Some(boundary) = boundary {
        assert_eq!(boundary.apply(&old_input).unwrap(), candidate);
        assert!(
            restarted
                .consume_restart_tool_boundary(evidence, candidate)
                .unwrap()
                .is_none(),
            "the evidence is consumed once"
        );
    }

    // Recovery activation of the run, as the core does after Ready.
    let ownership = rig.dir.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let plan = restarted.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let mut paused = restarted
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    restarted
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    restarted.bind_thread_root(THREAD, run).unwrap();
    let authority = CurrentRecoveryAuthority {
        members: BTreeMap::from([(run, run_config())]),
    };
    let reservation = restarted
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = restarted
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(activated, [run]);
    publication.release();
    until_phase(&mut restarted_events, run, AgentRunPhase::Waiting).await;
    drop(leases);
    Restarted {
        rig,
        process,
        events: restarted_events,
        run,
        original,
        session_before,
        boundary_applied,
    }
}

async fn finish(restarted: Restarted) {
    let Restarted {
        rig, process, run, ..
    } = restarted;
    process.runtime.cancel(run).unwrap();
    process.runtime.wait(run).await.unwrap();
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

// Given: a chat with a tool call and result that a planned handoff moves to a build whose `read`
// has another schema, with the runtime's tools-only evidence consumed once
// When: the run receives its next turn
// Then: the run ends before anything is sent, with the reason and a way out: the resumed Claude
// Code would keep the catalog saved in its own transcript, so the model would not see the new
// schema the host runs. No request reached the model, no process was started, the call that
// ran before the restart was not run again.
#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_onto_another_catalog_refuses_the_resume_before_anything_is_sent() {
    let restarted = planned_handoff(true).await;
    assert!(restarted.boundary_applied);
    let (run, process) = (restarted.run, &restarted.process);
    let sent_before = restarted.rig.mock.requests().len();
    assert_eq!(sent_before, 3);
    let mut reasons = process.bus.subscribe();
    let mut events = process.bus.subscribe();
    process
        .runtime
        .send_message(run, "after the boundary".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    let reason = error_reason(&reasons.drain_pending_snapshot());
    for needle in [
        "Recovery:",
        "cannot be resumed",
        "tool catalog",
        "refused before anything is sent",
    ] {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
    restarted.rig.settle().await;
    assert_eq!(restarted.rig.mock.requests().len(), sent_before);
    assert_eq!(
        restarted.rig.executed.count(),
        1,
        "the call was not run again"
    );
    assert!(restarted.rig.children().is_empty());
    assert!(restarted.rig.session_dirs().is_empty());
}

// Given: the same planned handoff onto a build whose catalog is unchanged
// When: the run takes the same two turns
// Then: no boundary applies, the request after the restart reuses the whole input
// of the last one before it, and the catalog is byte-identical.
#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_with_an_unchanged_catalog_is_a_plain_resume() {
    let mut restarted = planned_handoff(false).await;
    assert!(!restarted.boundary_applied);
    let (run, process) = (restarted.run, &restarted.process);
    turn(process, &mut restarted.events, run, "after the restart").await;
    turn(process, &mut restarted.events, run, "the next normal turn").await;
    let all = restarted.rig.mock.requests();
    assert_eq!(all.len(), 5);
    let (original, after, next) = (&restarted.original, &all[3], &all[4]);
    assert_eq!(wire_tools(original), wire_tools(after));
    assert_eq!(wire_tools(after), wire_tools(next));
    assert!(reuses_previous_input(original, after));
    assert!(reuses_previous_input(after, next));
    assert_eq!(pairing(after), pairing(original));
    let binding = binding_of(&restarted.rig.copy_of(run).unwrap());
    assert_eq!(binding["session_id"], restarted.session_before);
    assert_eq!(restarted.rig.executed.count(), 1);
    finish(restarted).await;
}

fn error_reason(events: &[event_bus::Event]) -> String {
    events
        .iter()
        .find_map(|event| match &event.kind {
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error,
                reason,
                ..
            }) => reason.clone(),
            _ => None,
        })
        .expect("the run ended in the error phase")
}
