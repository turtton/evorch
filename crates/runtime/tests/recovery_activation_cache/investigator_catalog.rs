//! Dropping the common tools from Explorer and WebResearcher is a tools-only, one-request
//! cache boundary for a conversation that was sent with them, and a fresh run starts without.
//!
//! The predecessor catalog is the successor's real catalog plus the nine common
//! definitions, copied unchanged from a real Orchestrator request of the same build.
//! Only catalog selection is emulated: request encoding, HTTP, the input-derived cache,
//! checkpoints and recovery stay production paths.
use super::*;
use providers::ToolSpec;
use std::sync::Mutex;

/// The common tools Explorer and WebResearcher no longer receive (`ask_user` stays).
pub(super) const COMMON: [&str; 8] = [
    "working_note_write",
    "working_note_read",
    "history_read",
    "thread_search",
    "thread_grep",
    "thread_read",
    "user_answers",
    "wait",
];

/// Only an Orchestrator request carries `wait`: it is the donor of the full catalog, in the
/// compiled order. Any other request is an investigator's, which the predecessor sent with the
/// common tools added at their catalog places, plus `finish` when `unnamed` asks for one
/// removal no role grant explains.
pub(super) fn old_tools(
    successor: &[ToolSpec],
    donor: &Mutex<Vec<ToolSpec>>,
    unnamed: bool,
) -> Vec<ToolSpec> {
    let mut donor = donor.lock().unwrap();
    if successor.iter().any(|tool| tool.name == "wait") {
        *donor = successor.to_vec();
        return successor.to_vec();
    }
    assert!(!donor.is_empty(), "the donor request comes first");
    let old: Vec<ToolSpec> = donor
        .iter()
        .filter(|tool| {
            COMMON.contains(&tool.name.as_str())
                || (unnamed && tool.name == "finish")
                || successor.iter().any(|kept| kept.name == tool.name)
        })
        .map(|tool| {
            successor
                .iter()
                .find(|kept| kept.name == tool.name)
                .unwrap_or(tool)
                .clone()
        })
        .collect();
    assert_eq!(
        old.len(),
        successor.len() + COMMON.len() + usize::from(unnamed),
        "every investigator tool and the added ones are in the donor catalog"
    );
    old
}

pub(super) fn donor_common(donor: &Mutex<Vec<ToolSpec>>) -> Vec<ToolSpec> {
    donor
        .lock()
        .unwrap()
        .iter()
        .filter(|tool| COMMON.contains(&tool.name.as_str()))
        .cloned()
        .collect()
}

pub(super) fn names(tools: &Value, lite: bool) -> Vec<String> {
    tools_of(tools, lite)
        .iter()
        .map(|tool| definition_name(tool).to_owned())
        .collect()
}

pub(super) fn definition_name(tool: &Value) -> &str {
    tool["name"]
        .as_str()
        .or_else(|| tool["function"]["name"].as_str())
        .unwrap()
}

pub(super) fn tools_of(request: &Value, lite: bool) -> &Vec<Value> {
    wait_liveness::sent_tools(request, lite).as_array().unwrap()
}

#[tokio::test]
async fn non_handoff_restart_drops_the_common_tools_of_explorer_and_web_researcher_once() {
    for role in [Role::Explorer, Role::WebResearcher] {
        for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
            non_handoff(role, wire, false).await;
        }
    }
}

// Given: a Responses Lite profile whose tool definitions lead `input` as additional_tools
// When: the process restarts onto the build whose Explorer lacks the common tools
// Then: only those entries leave additional_tools, once; sent history, ToolResults and
// affinity are unchanged, and the next requests reuse the new prefix
#[tokio::test]
async fn non_handoff_restart_drops_the_common_tools_on_responses_lite() {
    non_handoff(Role::Explorer, Wire::Codex, true).await;
}

async fn non_handoff(role: Role, wire: Wire, lite: bool) {
    let mut h = harness_with_catalog(
        wire,
        MODEL,
        lite.then(lite_capabilities),
        vec![
            text_response("donor"),
            read_response(0),
            text_response("saved"),
            text_response("resumed"),
            text_response("reuse"),
            text_response("fresh"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    for key in ["explorer", "web_researcher"] {
        let route = current.routing.routes["worker"].clone();
        current.routing.routes.insert(key.into(), route);
    }
    let current = current;
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("investigator-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        investigator_common_tools: true,
        ..Default::default()
    });
    let (old, _model, mut receiver) = process_with_catalog(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Some(predecessor.clone()),
    );
    let chat = || RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let donor = old
        .delegate_chat(
            "investigator-donor",
            Role::Orchestrator,
            "Donor".into(),
            chat(),
        )
        .unwrap();
    through_phase(&mut receiver, donor, AgentRunPhase::Waiting).await;
    old.cancel(donor).unwrap();
    old.wait(donor).await.unwrap();

    let run = old
        .delegate_chat("investigator-restart", role, "Original task".into(), chat())
        .unwrap();
    let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    let new_catalog = predecessor.successor_tools.lock().unwrap().clone();

    let (new, _model, mut receiver) =
        process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
    new.resume_chat(run, chat()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Resume with current build".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Verify prefix reuse".into()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let fresh = new
        .delegate_chat("investigator-fresh", role, "Fresh task".into(), chat())
        .unwrap();
    through_phase(&mut receiver, fresh, AgentRunPhase::Waiting).await;
    new.cancel(fresh).unwrap();
    new.wait(fresh).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| request.body)
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 6);
    // The donor Orchestrator really carried the common tools; they are what the old build sent.
    let donor_names = names(&requests[0], lite);
    assert!(
        COMMON
            .iter()
            .all(|name| donor_names.contains(&(*name).into()))
    );

    // The restored conversation: [read call, saved] sent with the common tools, then the
    // resumed turn without them.
    let conversation = &requests[1..5];
    let boundary = 2;
    let old_names = names(&conversation[boundary - 1], lite);
    let new_names = names(&conversation[boundary], lite);
    assert!(
        COMMON
            .iter()
            .all(|name| old_names.contains(&(*name).into()))
    );
    assert!(
        COMMON
            .iter()
            .all(|name| !new_names.contains(&(*name).into()))
    );
    let expected: Vec<_> = old_names
        .iter()
        .filter(|name| !COMMON.contains(&name.as_str()))
        .cloned()
        .collect();
    assert_eq!(new_names, expected, "nothing else changes, order included");
    let without_removed: Vec<Value> = tools_of(&conversation[boundary - 1], lite)
        .iter()
        .filter(|tool| !COMMON.contains(&definition_name(tool)))
        .cloned()
        .collect();
    assert_eq!(
        *tools_of(&conversation[boundary], lite),
        without_removed,
        "the sent definitions lose the removed entries and nothing else, on Lite too"
    );
    let old_catalog: Vec<ToolSpec> = new_catalog
        .iter()
        .cloned()
        .chain(donor_common(&predecessor.donor))
        .collect();
    assert_eq!(old_catalog.len(), new_catalog.len() + COMMON.len());
    if !lite {
        assert_eq!(
            conversation[boundary - 1]["tools"],
            wait_schema::wire_tools(wire, &old_catalog)
        );
        assert_eq!(
            conversation[boundary]["tools"],
            wait_schema::wire_tools(wire, &new_catalog)
        );
    }
    wait_liveness::assert_tools_only_boundary(wire, lite, conversation, boundary);
    assert!(
        conversation[boundary][if matches!(wire, Wire::ChatCompletions) {
            "messages"
        } else {
            "input"
        }]
        .to_string()
        .contains("result-0: 日本語とASCII")
    );

    // A run created by this build never sees them and keeps one catalog afterwards.
    let fresh_names = names(&requests[5], lite);
    assert_eq!(fresh_names, new_names);
    assert_eq!(
        wait_liveness::sent_tools(&requests[5], lite),
        wait_liveness::sent_tools(&conversation[boundary], lite)
    );

    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), conversation.len());
    assert!(
        usage[boundary].1 < usage[boundary - 1].0,
        "the removed tools are a one-request cold boundary"
    );
    assert_eq!(usage[1].1, usage[0].0);
    assert_eq!(usage[3].1, usage[2].0);
    assert_eq!(h.mock.remaining_scripts(), 0);
    assert!(
        storage::Database::open(&config)
            .unwrap()
            .restart_transaction("routed-wire")
            .unwrap()
            .is_none(),
        "a non-handoff restart records no planned restart"
    );
    h.runtime = new;
}
