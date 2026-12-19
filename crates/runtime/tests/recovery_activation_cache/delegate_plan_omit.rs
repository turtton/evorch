//! The `delegate` of an Orchestrator before a call without `plan_task_id` stopped creating a plan
//! leaf: the effective definition the previous build sent, recorded per model family
//! (`fixtures/delegate-plan-omit`, taken before the change). Only two strings of `delegate` differ
//! in this build, so a restart onto it has the tools-only outcomes of the other `delegate` changes:
//!
//! - a different build whose `delegate` differs: one tools-only boundary, then the new prefix is
//!   reused (planned handoff and non-handoff restart);
//! - an unchanged catalog: no boundary, the prefix is reused from the first request after the
//!   restart;
//! - the same build claiming a difference: refused before any request or agent.
//!
//! The call the previous build made (`old-inbox`) was dispatched once there and is not dispatched
//! again, and its ToolResult stays in the history.
use super::module_fix_category::{assert_reexecution_absent, legacy_call, model_id};
use super::*;
use crate::module_fix_delegate_fixture::{
    self as fixture, Effective,
    plan_omit::{self, old_effective},
};
use providers::ToolSpec;

const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
    e: Effective,
) {
    assert_eq!(old, old_effective(new, e), "the old build's catalog");
    plan_omit::assert_transition(old, new, e);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request["model"], model_id(e), "wire request {index}");
    }
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, old, new);
}

/// The recorded definition is what the build before this change sent: the `module-fix` build's
/// `delegate`, which the earlier fixture derives from its own record.
#[test]
fn the_recorded_delegate_is_the_one_the_module_fix_build_sent() {
    for e in [Effective::Generic, Effective::Claude, Effective::Gpt] {
        assert_eq!(
            plan_omit::recorded(e),
            fixture::module_fix_successor(e),
            "{e:?}"
        );
        let old = [plan_omit::recorded(e)];
        let new = [fixture::expected_successor(e)];
        plan_omit::assert_transition(&old, &new, e);
    }
}

#[tokio::test]
async fn planned_delegate_plan_omit_boundary_reuses_the_new_prefix() {
    for wire in WIRES {
        for case in [
            SchemaCase::PlanOmit,
            SchemaCase::PlanOmitGpt,
            SchemaCase::PlanOmitLaneRoot,
        ] {
            recover_case(false, true, true, false, wire, case).await;
        }
    }
}

#[tokio::test]
async fn delegate_plan_omit_unchanged_catalog_has_no_boundary_and_reuses_the_prefix() {
    for wire in WIRES {
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::PlanOmitUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn the_same_build_claiming_a_delegate_plan_difference_is_refused_without_a_request() {
    for wire in WIRES {
        for case in [SchemaCase::PlanOmit, SchemaCase::PlanOmitGpt] {
            recover_case(false, true, false, false, wire, case).await;
        }
    }
}

#[tokio::test]
async fn non_handoff_delegate_plan_omit_restart_keeps_history_and_reuses_prefix() {
    for wire in WIRES {
        for family in [Effective::Generic, Effective::Gpt] {
            non_handoff_case(wire, family).await;
        }
    }
}

async fn non_handoff_case(wire: Wire, e: Effective) {
    let model_name = model_id(e);
    let mut h = harness_with_catalog(
        wire,
        model_name,
        None,
        vec![
            legacy_call(),
            read_response(0),
            text_response("saved"),
            read_response(2),
            text_response("resumed"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("plan-omit-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        plan_omit: Some(e),
        ..Default::default()
    });
    let (old, _old_model, mut receiver) = process_with_catalog(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Some(predecessor.clone()),
    );
    let mut old_audit = old.event_bus().subscribe();
    let chat = || RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = old
        .delegate_chat(
            "wire-recovery-thread",
            Role::Orchestrator,
            "Original task".into(),
            chat(),
        )
        .unwrap();
    let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    let new_catalog = predecessor.successor_tools.lock().unwrap().clone();
    let old_catalog = old_effective(&new_catalog, e);

    let (new, _new_model, mut receiver) =
        process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
    let mut new_audit = new.event_bus().subscribe();
    new.resume_chat(run, chat()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Resume with current build".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == wire.path())
        .map(|r| super::flat_tools_body(r.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 5);
    assert_transition(wire, &requests, 3, &old_catalog, &new_catalog, e);
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert!(usage[3].1 < usage[2].0, "changed tools really are cold");
    for (a, b) in [(0, 1), (1, 2), (3, 4)] {
        assert!(usage[b].1 >= usage[a].0, "requests {a} and {b}");
    }
    assert_reexecution_absent(
        wire,
        &requests,
        run,
        &mut old_audit,
        &mut new_audit,
        h.mock.remaining_scripts(),
    );
    assert!(
        storage::Database::open(&config)
            .unwrap()
            .restart_transaction("routed-wire")
            .unwrap()
            .is_none()
    );
    h.runtime = new;
}
