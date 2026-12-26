//! The `delegate` of an Orchestrator before the Worker branch offered `module-fix`: the effective
//! definition the previous build sent, recorded per model family (`module_fix_delegate_fixture`).
//! Three outcomes of a restart onto this build are told apart:
//!
//! - a different build whose `delegate` differs: one tools-only boundary, then the new prefix is
//!   reused (planned handoff and non-handoff restart);
//! - an unchanged catalog: no boundary, the prefix is reused from the first request after the
//!   restart;
//! - the same build claiming a difference: refused before any request or agent.
//!
//! In all three the call the previous build made (`old-inbox`) was dispatched once there and is
//! not dispatched again, and its ToolResult stays in the history.
use super::*;
use crate::module_fix_delegate_fixture::{
    self as fixture, Effective, assert_delegate_transition, dispatch_count, expected_system,
    old_effective, production_prompts,
};
use providers::ToolSpec;

const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];

pub(super) fn model_id(e: Effective) -> &'static str {
    if e == Effective::Gpt {
        "gpt-5.1"
    } else {
        MODEL
    }
}

/// The tool and call id of the call the previous build made, whose dispatch is audited.
pub(super) type Audited = (&'static str, &'static str);

pub(super) const AUDITED: Audited = ("inbox", "old-inbox");

pub(super) fn legacy_call() -> ScriptedResponse {
    call(AUDITED.1, AUDITED.0, json!({}))
}

fn history_key(wire: Wire) -> &'static str {
    if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    }
}

fn dispatches(audited: Audited, audit: &mut EventReceiver, run: RunId) -> usize {
    let (events, lag) = audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "the dispatch audit must not drop events");
    dispatch_count(&events, &run.to_string(), audited.0, audited.1)
}

/// The old build dispatched the call once; this one never did. Used before a refused restart
/// returns, where no request exists to hold a ToolResult.
pub(super) fn assert_dispatched_once_before_for(
    audited: Audited,
    run: RunId,
    old: &mut EventReceiver,
    new: &mut EventReceiver,
) {
    assert_eq!(
        dispatches(audited, old, run),
        1,
        "the old build dispatched once"
    );
    assert_eq!(
        dispatches(audited, new, run),
        0,
        "the successor dispatched nothing"
    );
}

/// What the call left in the history of each request: nothing in the first, one ToolResult in
/// every later one.
fn assert_old_result_once(audited: Audited, wire: Wire, requests: &[Value]) {
    for (index, request) in requests.iter().enumerate() {
        let results = request[history_key(wire)]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| match wire {
                Wire::ChatCompletions => {
                    message["role"] == "tool" && message["tool_call_id"] == audited.1
                }
                _ => message["type"] == "function_call_output" && message["call_id"] == audited.1,
            })
            .count();
        assert_eq!(results, usize::from(index != 0), "wire request {index}");
    }
}

pub(super) fn assert_reexecution_absent(
    wire: Wire,
    requests: &[Value],
    run: RunId,
    old: &mut EventReceiver,
    new: &mut EventReceiver,
    remaining_scripts: usize,
) {
    assert_reexecution_absent_for(AUDITED, wire, requests, run, old, new, remaining_scripts);
}

pub(super) fn assert_reexecution_absent_for(
    audited: Audited,
    wire: Wire,
    requests: &[Value],
    run: RunId,
    old: &mut EventReceiver,
    new: &mut EventReceiver,
    remaining_scripts: usize,
) {
    assert_dispatched_once_before_for(audited, run, old, new);
    assert_old_result_once(audited, wire, requests);
    assert_eq!(remaining_scripts, 0, "the script ran to its end");
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
    e: Effective,
) {
    assert_eq!(old, old_effective(new, e), "the old build's catalog");
    assert_delegate_transition(old, new, e);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request["model"], model_id(e), "wire request {index}");
    }
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, old, new);
}

/// No boundary: every request carries the same tools, and the `delegate` among them is the
/// successor's, as sent before the restart already.
pub(super) fn assert_unchanged(wire: Wire, requests: &[Value], after_index: usize) {
    let expected = wait_schema::wire_tools(
        wire,
        std::slice::from_ref(&fixture::expected_successor(Effective::Generic)),
    );
    let delegate_of = |request: &Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool.get("function").unwrap_or(tool)["name"] == "delegate")
            .unwrap()
            .clone()
    };
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request["tools"], requests[0]["tools"], "request {index}");
        assert_eq!(delegate_of(request), expected[0], "request {index}");
    }
    for pair in requests.windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    assert!(after_index > 0 && after_index < requests.len());
}

#[tokio::test]
async fn planned_module_fix_delegate_boundary_reuses_the_new_prefix() {
    for wire in WIRES {
        for case in [
            SchemaCase::ModuleFix,
            SchemaCase::ModuleFixGpt,
            SchemaCase::ModuleFixLaneRoot,
        ] {
            recover_case(false, true, true, false, wire, case).await;
        }
    }
}

#[tokio::test]
async fn module_fix_unchanged_catalog_has_no_boundary_and_reuses_the_prefix() {
    for wire in WIRES {
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::ModuleFixUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn the_same_build_claiming_a_module_fix_difference_is_refused_without_a_request() {
    for wire in WIRES {
        for case in [SchemaCase::ModuleFix, SchemaCase::ModuleFixGpt] {
            recover_case(false, true, false, false, wire, case).await;
        }
    }
}

/// Where each wire carries the System text, read from exactly that place; any other place that
/// carries instructions fails the test instead of being skipped.
pub(super) fn system_of(wire: Wire, request: &Value) -> String {
    let text_of = |content: &Value| match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| part["text"].as_str().expect("a text part"))
            .collect(),
        other => panic!("unexpected content {other}"),
    };
    match wire {
        Wire::ChatCompletions => {
            let messages = request["messages"].as_array().unwrap();
            assert!(
                messages
                    .iter()
                    .all(|message| message["role"] != "developer"),
                "no developer message: the System text has one place"
            );
            let systems: Vec<_> = messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message["role"] == "system")
                .collect();
            let [(position, message)] = systems.as_slice() else {
                panic!("exactly one system message, not {}", systems.len())
            };
            assert_eq!(*position, 0, "the system message leads");
            text_of(&message["content"])
        }
        Wire::Responses => {
            assert!(
                request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["role"] != "developer" && item["role"] != "system"),
                "no instructions inside the input"
            );
            request["instructions"]
                .as_str()
                .expect("top-level instructions")
                .to_owned()
        }
        Wire::Codex => {
            assert!(
                request.get("instructions").is_none_or(Value::is_null),
                "no top-level instructions"
            );
            let input = request["input"].as_array().unwrap();
            assert!(
                input.iter().all(|item| item["role"] != "system"),
                "no system item: Codex carries the System text as the developer item"
            );
            let items: Vec<_> = input
                .iter()
                .filter(|item| item["role"] == "developer")
                .collect();
            let [item] = items.as_slice() else {
                panic!("exactly one developer message, not {}", items.len())
            };
            text_of(&item["content"])
        }
    }
}

/// What the new build's Orchestrator preset adds, which the old one lacks.
const NEW_MARK: &str = "module-fix は試行中のカテゴリで";

#[tokio::test]
async fn non_handoff_module_fix_restart_keeps_presets_history_and_reuses_prefix() {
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
            text_response("fresh"),
            text_response("fresh followup"),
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
        db_path: h._directory.path().join("module-fix-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor_presets = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/module-fix/predecessor-presets");
    let (old_prompts, new_prompts) = (
        production_prompts(Some(&predecessor_presets)),
        production_prompts(None),
    );
    // What the runtime was configured with in this test, not what any request shows.
    let compaction = Some((
        current.compaction.threshold,
        current.compaction.cooldown_turns,
    ));
    let system = |catalog: &SystemPromptCatalog| {
        expected_system(catalog, Role::Orchestrator, model_name, compaction, e)
    };
    let (old_system, new_system) = (system(&old_prompts), system(&new_prompts));
    assert_ne!(old_system, new_system);
    assert_eq!(old_system.matches(NEW_MARK).count(), 0);
    assert_eq!(new_system.matches(NEW_MARK).count(), 1);

    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        module_fix: Some(e),
        ..Default::default()
    });
    let (old, _old_model, mut receiver) = process_with_prompts(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Vec::new(),
        Some(predecessor.clone()),
        old_prompts,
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

    let (new, _new_model, mut receiver) = process_with_prompts(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        new_prompts,
    );
    let mut new_audit = new.event_bus().subscribe();
    new.resume_chat(run, chat()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Resume with current build".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    let fresh = new
        .delegate_chat(
            "module-fix-fresh-thread",
            Role::Orchestrator,
            "Fresh task".into(),
            chat(),
        )
        .unwrap();
    let mut fresh_events = through_phase(&mut receiver, fresh, AgentRunPhase::Waiting).await;
    new.send_message(fresh, "Fresh followup".into()).unwrap();
    fresh_events.extend(through_phase(&mut receiver, fresh, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();
    new.cancel(fresh).unwrap();
    new.wait(fresh).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == wire.path())
        .map(|r| super::flat_tools_body(r.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 7);
    let (resumed, fresh_requests) = requests.split_at(5);
    assert_transition(wire, resumed, 3, &old_catalog, &new_catalog, e);
    // The restored run keeps the preset it was started with; the run the successor starts has its own.
    for request in resumed {
        assert_eq!(system_of(wire, request), old_system);
    }
    for request in fresh_requests {
        assert_eq!(system_of(wire, request), new_system);
        assert_eq!(request["tools"], resumed[3]["tools"]);
        assert_eq!(request["model"], model_name);
    }
    assert_append_only(wire.protocol(), &fresh_requests[0], &fresh_requests[1]).unwrap();
    assert_eq!(
        fresh_requests[0]["prompt_cache_key"],
        fresh_requests[1]["prompt_cache_key"]
    );
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), resumed.len());
    assert!(usage[3].1 < usage[2].0, "changed tools really are cold");
    for (a, b) in [(0, 1), (1, 2), (3, 4)] {
        assert!(usage[b].1 >= usage[a].0, "requests {a} and {b}");
    }
    let fresh_usage = completed_requests(&fresh_events, fresh);
    assert_eq!(fresh_usage.len(), 2);
    assert!(
        fresh_usage[1].1 >= fresh_usage[0].0,
        "the new run reuses its prefix"
    );
    assert_reexecution_absent(
        wire,
        resumed,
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
