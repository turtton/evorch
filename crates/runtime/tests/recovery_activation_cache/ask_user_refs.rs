//! `ask_user` gained `refs` and `supersedes`. The predecessor is the whole spec as `origin/main`
//! fea70cc0 declared it (`predecessor-ask-user-refs-tool.json`); only that tool differs in this
//! build, so a restart onto it has the tools-only outcomes of the other catalog changes:
//!
//! - a different build: one tools-only boundary, then the new prefix is reused (planned handoff
//!   and non-handoff restart), for a conversation root and for a lane root's scope;
//! - an unchanged catalog: no boundary, the prefix is reused from the first request after the
//!   restart;
//! - the same build claiming a difference: refused before any request or agent.
//!
//! The question the previous build asked (`old-ask-user-refs`) was dispatched once there, is not
//! dispatched again, keeps its ToolResult in the history, and for the conversation root is still
//! the one stored group. The successor's definition is written down in the shared fixture, not
//! read back from the build under test.
use super::*;
use providers::ToolSpec;

#[path = "../ask_user_refs_fixture/mod.rs"]
pub(super) mod fixture;

pub(super) use fixture::old_tools;

pub(super) const AUDITED: module_fix_category::Audited = ("ask_user", "old-ask-user-refs");
const TITLE: &str = "Question of the previous build";

const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];

/// A call both builds accept, so the previous build stores a real question.
pub(super) fn legacy_call() -> ScriptedResponse {
    call(
        AUDITED.1,
        AUDITED.0,
        json!({"title": TITLE, "questions": [
            {"heading": "Scope", "body": "Which scope?", "blocking": false}
        ]}),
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
            .find(|tool| tool.name == "ask_user")
            .cloned()
            .expect("every root's catalog carries ask_user")
    };
    let (before, after) = (find(old), find(new));
    assert_eq!(
        before,
        fixture::predecessor_tool(),
        "the recorded definition"
    );
    assert_eq!(
        after,
        super::nullable_oracle::expected(fixture::successor_unmarked()),
        "the successor's definition"
    );
    assert_ne!(before, after);
    for (before, after) in old.iter().zip(new) {
        if before.name != "ask_user" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, old, new);
}

/// For the tests that compare with requests an earlier build recorded: `ask_user` of `tools`, as
/// sent on `wire`, becomes this change's written definition. That is the only difference the
/// change makes to them.
pub(super) fn take_current(wire: Wire, tools: &mut Value) {
    let name = |tool: &Value| {
        tool["name"]
            .as_str()
            .or_else(|| tool["function"]["name"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let current = super::nullable_oracle::expected(fixture::successor_unmarked());
    let in_wire = wait_schema::wire_tools(wire, &[current]);
    let asked: Vec<&mut Value> = tools
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .filter(|tool| name(tool) == "ask_user")
        .collect();
    assert_eq!(asked.len(), 1, "the recorded catalog carries ask_user once");
    for tool in asked {
        *tool = in_wire[0].clone();
    }
}

/// The previous build's question is the only stored group, and its ID is in the ToolResult the
/// history keeps.
pub(super) fn assert_question_kept(config: &storage::StorageConfig, run: RunId, after: &Value) {
    let questions = storage::Database::open(config)
        .unwrap()
        .user_questions_for_run(&run.to_string())
        .unwrap();
    assert_eq!(questions.len(), 1, "{questions:?}");
    assert_eq!(questions[0].group_title, TITLE);
    assert!(questions[0].is_pending());
    assert!(
        after.to_string().contains(&questions[0].group_id),
        "the old ToolResult names the group"
    );
}

#[tokio::test]
async fn planned_ask_user_refs_boundary_reuses_the_new_prefix() {
    for wire in WIRES {
        for case in [SchemaCase::AskUserRefs, SchemaCase::AskUserRefsLane] {
            recover_case(false, true, true, false, wire, case).await;
        }
    }
}

#[tokio::test]
async fn ask_user_refs_unchanged_catalog_has_no_boundary_and_reuses_the_prefix() {
    for wire in WIRES {
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::AskUserRefsUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn the_same_build_claiming_an_ask_user_refs_difference_is_refused_without_a_request() {
    for wire in WIRES {
        recover_case(false, true, false, false, wire, SchemaCase::AskUserRefs).await;
    }
}

/// A lane root's question needs a lane, so only a conversation root stores one.
#[tokio::test]
async fn non_handoff_ask_user_refs_restart_keeps_a_conversation_roots_question_pending() {
    for wire in WIRES {
        lane_report_refs::non_handoff_case_on(
            lane_report_refs::Root::Conversation(assert_question_kept),
            wire,
            (legacy_call(), AUDITED),
            wait_schema::PredecessorCatalog {
                ask_user_refs: true,
                ..Default::default()
            },
            old_tools,
            assert_transition,
        )
        .await;
    }
}

#[tokio::test]
async fn non_handoff_ask_user_refs_restart_keeps_history_and_reuses_prefix() {
    for wire in WIRES {
        lane_report_refs::non_handoff_case(
            wire,
            (legacy_call(), AUDITED),
            wait_schema::PredecessorCatalog {
                ask_user_refs: true,
                ..Default::default()
            },
            old_tools,
            assert_transition,
        )
        .await;
    }
}
