//! The `lane_report` of a lane root before its description counted sizes in UTF-8 bytes and
//! raised the summary limit: only that description differs, the schema and every other tool are
//! as they were. A restart onto this build therefore has the tools-only outcomes of the other
//! catalog changes (planned handoff, non-handoff restart, same build claiming a difference).
//! The unchanged-catalog control is `LaneReportRefsUnchanged`, which already runs a lane root.
use super::lane_report_refs::{AUDITED, fixture, legacy_call, non_handoff_case};
use super::*;
use providers::ToolSpec;

const WIRES: [Wire; 3] = [Wire::ChatCompletions, Wire::Responses, Wire::Codex];

pub(super) use fixture::old_description_tools as old_tools;

/// `tools` as sent on the wire with the description of `lane_report` removed and returned:
/// everything else, schema projection included, is left as sent.
fn without_lane_report_description(tools: &Value) -> (Value, String) {
    let mut tools = tools.clone();
    let mut found = None;
    for tool in tools.as_array_mut().unwrap() {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        if function["name"] == "lane_report" {
            found = function
                .as_object_mut()
                .unwrap()
                .remove("description")
                .and_then(|text| text.as_str().map(str::to_owned));
        }
    }
    (tools, found.expect("lane_report is in the sent tools"))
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
    for (before, after) in old.iter().zip(new) {
        if before.name != "lane_report" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    let find = |tools: &[ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == "lane_report")
            .cloned()
            .expect("a lane root's catalog carries lane_report")
    };
    let (before, after) = (find(old), find(new));
    assert_eq!(
        after,
        super::nullable_oracle::expected(fixture::successor_unmarked()),
        "the successor's definition"
    );
    assert_ne!(before.description, after.description);
    assert_eq!(
        ToolSpec {
            description: before.description.clone(),
            ..after
        },
        before,
        "only the description differs"
    );
    let (sent_before, old_text) = without_lane_report_description(&requests[boundary - 1]["tools"]);
    let (sent_after, new_text) = without_lane_report_description(&requests[boundary]["tools"]);
    assert_eq!(sent_before, sent_after);
    assert_eq!(old_text, fixture::PREVIOUS_DESCRIPTION);
    assert_eq!(new_text, fixture::NEW_DESCRIPTION);
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, old, new);
}

#[tokio::test]
async fn planned_lane_report_bytes_boundary_reuses_the_new_prefix() {
    for wire in WIRES {
        recover_case(false, true, true, false, wire, SchemaCase::LaneReportBytes).await;
    }
}

#[tokio::test]
async fn the_same_build_claiming_a_lane_report_bytes_difference_is_refused_without_a_request() {
    for wire in WIRES {
        recover_case(false, true, false, false, wire, SchemaCase::LaneReportBytes).await;
    }
}

#[tokio::test]
async fn non_handoff_lane_report_bytes_restart_keeps_history_and_reuses_prefix() {
    for wire in WIRES {
        non_handoff_case(
            wire,
            (legacy_call(), AUDITED),
            wait_schema::PredecessorCatalog {
                lane_report_bytes: true,
                ..Default::default()
            },
            old_tools,
            assert_transition,
        )
        .await;
    }
}
