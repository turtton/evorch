//! The `lane_report` of a lane root before `artifact_refs` became typed references: the whole spec
//! as `origin/main` 885ef616 declared it (`predecessor-lane-report-tool.json`, with the way it was
//! taken in the `.md` beside it). Only that tool differs in this build, so a restart onto it has
//! the tools-only outcomes of the other catalog changes:
//!
//! - a different build whose `lane_report` differs: one tools-only boundary, then the new prefix
//!   is reused (planned handoff and non-handoff restart);
//! - an unchanged catalog: no boundary, the prefix is reused from the first request after the
//!   restart;
//! - the same build claiming a difference: refused before any request or agent.
//!
//! The call the previous build made (`old-lane-report`, with a string reference) was dispatched
//! once there and is not dispatched again, and its ToolResult stays in the history.
//!
//! The successor's definition is written down here, not read back from the build under test.
use super::*;
use providers::ToolSpec;

#[path = "../lane_report_refs_fixture/mod.rs"]
pub(super) mod fixture;

pub(super) const AUDITED: module_fix_category::Audited = ("lane_report", "old-lane-report");

const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];

/// `lane_report` as this change defines it, marked as the independent Codex oracle says it is.
fn expected_successor() -> ToolSpec {
    super::nullable_oracle::expected(fixture::successor_unmarked())
}

pub(super) use fixture::old_tools;
use fixture::predecessor_tool;

/// A call the previous build taught: a plain string as a reference.
pub(super) fn legacy_call() -> ScriptedResponse {
    call(
        AUDITED.1,
        AUDITED.0,
        json!({"status": "working", "summary": "s", "artifact_refs": ["legacy.txt"]}),
    )
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    assert_eq!(old, old_tools(new), "the old build's catalog");
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "names and their order");
    let find = |tools: &[ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == "lane_report")
            .cloned()
            .expect("a lane root's catalog carries lane_report")
    };
    let (before, after) = (find(old), find(new));
    assert!(
        before.codex_nullable_closed_v1,
        "the previous build's lane_report carries the Codex mark"
    );
    assert_eq!(before, predecessor_tool(), "the recorded definition");
    assert_eq!(after, expected_successor(), "the successor's definition");
    assert_ne!(before, after);
    for (before, after) in old.iter().zip(new) {
        if before.name != "lane_report" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, old, new);
}

#[tokio::test]
async fn planned_lane_report_refs_boundary_reuses_the_new_prefix() {
    for wire in WIRES {
        recover_case(false, true, true, false, wire, SchemaCase::LaneReportRefs).await;
    }
}

#[tokio::test]
async fn lane_report_refs_unchanged_catalog_has_no_boundary_and_reuses_the_prefix() {
    for wire in WIRES {
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::LaneReportRefsUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn the_same_build_claiming_a_lane_report_difference_is_refused_without_a_request() {
    for wire in WIRES {
        recover_case(false, true, false, false, wire, SchemaCase::LaneReportRefs).await;
    }
}

#[tokio::test]
async fn non_handoff_lane_report_refs_restart_keeps_history_and_reuses_prefix() {
    for wire in WIRES {
        non_handoff_case(
            wire,
            (legacy_call(), AUDITED),
            wait_schema::PredecessorCatalog {
                lane_report_refs: true,
                ..Default::default()
            },
            old_tools,
            assert_transition,
        )
        .await;
    }
}

/// The root that is restarted.
#[derive(Clone, Copy)]
pub(super) enum Root {
    Lane,
    /// A conversation root; the check reads what the run stored and the first request after the
    /// restart.
    Conversation(fn(&storage::StorageConfig, RunId, &Value)),
}

/// A lane root restarted without a handoff onto this build's changed tool: `legacy` is the call
/// the previous build made and its audit key, `predecessor` is that build's catalog, `old_tools`
/// states it and `assert_transition` checks the boundary.
pub(super) async fn non_handoff_case(
    wire: Wire,
    legacy: (ScriptedResponse, module_fix_category::Audited),
    predecessor: wait_schema::PredecessorCatalog,
    old_tools: fn(&[ToolSpec]) -> Vec<ToolSpec>,
    assert_transition: fn(Wire, &[Value], usize, &[ToolSpec], &[ToolSpec]),
) {
    non_handoff_case_on(
        Root::Lane,
        wire,
        legacy,
        predecessor,
        old_tools,
        assert_transition,
    )
    .await;
}

/// [`non_handoff_case`] for either kind of root.
pub(super) async fn non_handoff_case_on(
    root: Root,
    wire: Wire,
    (legacy, audited): (ScriptedResponse, module_fix_category::Audited),
    predecessor: wait_schema::PredecessorCatalog,
    old_tools: fn(&[ToolSpec]) -> Vec<ToolSpec>,
    assert_transition: fn(Wire, &[Value], usize, &[ToolSpec], &[ToolSpec]),
) {
    let mut h = harness_with_catalog(
        wire,
        MODEL,
        None,
        vec![
            legacy,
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
        db_path: h._directory.path().join("lane-report-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(predecessor);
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
        conversation: matches!(root, Root::Conversation(_)),
        interactive: true,
        keep_alive: true,
        lane_scope: matches!(root, Root::Lane).then_some(event_bus::LaneScope::Lane),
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
    let old_catalog = old_tools(&new_catalog);

    let (new, _new_model, mut receiver) =
        process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
    let mut new_audit = new.event_bus().subscribe();
    if matches!(root, Root::Conversation(_)) {
        // The core renews the trusted thread binding before it resumes a conversation.
        new.bind_thread_root("wire-recovery-thread", run).unwrap();
    }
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
    assert_transition(wire, &requests, 3, &old_catalog, &new_catalog);
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert!(usage[3].1 < usage[2].0, "changed tools really are cold");
    for (a, b) in [(0, 1), (1, 2), (3, 4)] {
        assert!(usage[b].1 >= usage[a].0, "requests {a} and {b}");
    }
    if let Root::Conversation(check) = root {
        check(&config, run, &requests[3]);
    }
    module_fix_category::assert_reexecution_absent_for(
        audited,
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
