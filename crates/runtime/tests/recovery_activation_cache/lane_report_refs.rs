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

pub(super) const AUDITED: module_fix_category::Audited = ("lane_report", "old-lane-report");

const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];

/// What `lane_report` says now: the four reference kinds, and that a reference is a claim.
const NEW_DESCRIPTION: &str = "Append this lane root's bounded structured report (summary <=1 KiB, whole report <=4 KiB, at most 8 artifact refs, each an object of kind artifact {id}, pull_request {repo, number}, path {path} or url {url}; a ref is a claim, not permission, and is never opened or fetched). ready is an unverified claim, not completion/close. Important reports enter the durable delivery outbox; delivery requires a bound host. artifact_revision, when given, is an immutable commit SHA or SHA-256. For a ready report, pinning one (full commit SHA, a pull_request ref, or the SHA-256 of the single path ref in artifact_refs) is recommended, never required: the lead closes on its own judgement and keeps what you reported; if you cannot pin an artifact, say what and why in the summary. Failed episodes are assigned by runtime, not caller. Detached lanes do not report to a lead.";

fn new_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {"enum": ["working", "waiting", "blocked", "ready", "failed"]},
            "summary": {"type": "string"},
            "artifact_refs": {"type": "array", "items": {"oneOf": [
                {"type": "object", "properties": {"kind": {"const": "artifact"}, "id": {"type": "string"}}, "required": ["kind", "id"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"const": "pull_request"}, "repo": {"type": "string"}, "number": {"type": "integer", "minimum": 1}}, "required": ["kind", "repo", "number"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"const": "path"}, "path": {"type": "string"}}, "required": ["kind", "path"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"const": "url"}, "url": {"type": "string"}}, "required": ["kind", "url"], "additionalProperties": false}
            ]}},
            "artifact_revision": {"type": "object", "properties": {"kind": {"enum": ["commit_sha", "sha256"]}, "value": {"type": "string"}}, "required": ["kind", "value"], "additionalProperties": false},
            "needs_human": {"type": "boolean"},
            "question_refs": {"type": "array", "items": {"type": "string"}},
            "reason_code": {"type": "string"}
        },
        "required": ["status", "summary"],
        "additionalProperties": false
    })
}

/// `lane_report` as this change defines it, marked as the independent Codex oracle says it is.
fn expected_successor() -> ToolSpec {
    super::nullable_oracle::expected(ToolSpec {
        name: "lane_report".into(),
        description: NEW_DESCRIPTION.into(),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: new_schema(),
    })
}

fn predecessor_tool() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-report-tool.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The catalog of the previous build: the successor's, with the recorded `lane_report`.
pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    successor
        .iter()
        .map(|tool| {
            if tool.name == "lane_report" {
                predecessor_tool()
            } else {
                tool.clone()
            }
        })
        .collect()
}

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
        non_handoff_case(wire).await;
    }
}

async fn non_handoff_case(wire: Wire) {
    let mut h = harness_with_catalog(
        wire,
        MODEL,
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
        db_path: h._directory.path().join("lane-report-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        lane_report_refs: true,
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
        lane_scope: Some(event_bus::LaneScope::Lane),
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
    module_fix_category::assert_reexecution_absent_for(
        AUDITED,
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
