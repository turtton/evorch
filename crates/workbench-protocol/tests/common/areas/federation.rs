//! Samples of the `federation` area (ADR 0050).
use super::AreaSamples;
use serde_json::{Value, json};
use workbench_protocol::{
    commands::Command,
    queries::{Query, QueryReply},
};

fn de<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("sample")
}

fn command(operation: &str, payload: Value) -> Command {
    de(json!({"type": "federation", "payload": {"type": operation, "payload": payload}}))
}

fn query(operation: &str, payload: Value) -> Query {
    de(json!({"type": "federation", "payload": {"type": operation, "payload": payload}}))
}

fn reply(kind: &str, payload: Value) -> QueryReply {
    de(json!({"type": "federation", "payload": {"type": kind, "payload": payload}}))
}

pub fn samples() -> AreaSamples {
    let fence = json!({"peer_id": "peer-1", "expected_instance": "inst-1"});
    let with = |extra: Value| {
        let mut base = fence.clone();
        for (key, value) in extra.as_object().unwrap() {
            base[key] = value.clone();
        }
        base
    };
    AreaSamples {
        name: "federation",
        commands: vec![
            command("register_peer", json!({"peer_id": "peer-1"})),
            command(
                "open_remote_lane",
                with(json!({"op_id": "op-1", "local_lane_id": "fed-lane-1",
                    "remote_project_id": "project-1", "brief_json": "{}"})),
            ),
            command(
                "send_remote_instruction",
                with(json!({"op_id": "op-2", "remote_lane_id": "lane-1",
                    "expected_management_revision": 1, "expected_brief_revision": 1,
                    "message": "go on"})),
            ),
            command(
                "close_remote_lane",
                with(
                    json!({"op_id": "op-3", "remote_lane_id": "lane-1", "ready_seq": 2,
                    "expected_management_revision": 1, "expected_request_revision": 3,
                    "note": "done"}),
                ),
            ),
            command(
                "answer_remote_group",
                with(
                    json!({"op_id": "op-4", "remote_lane_id": "lane-1", "group_id": "g-1",
                    "management_revision": 1, "routing_revision": 2,
                    "decision": {"type": "answer", "payload": {"answers": [
                        {"question_id": "q-1", "text": "yes"}]}}}),
                ),
            ),
        ],
        queries: vec![
            query(
                "fetch_journal",
                with(json!({"after_seq": 4, "max_rows": 20, "max_bytes": 65536})),
            ),
            query(
                "get_remote_lane_states",
                with(json!({"remote_lane_ids": ["lane-1"], "max_bytes": 65536})),
            ),
            query("list_lead_questions", with(json!({"cursor": "{}"}))),
        ],
        ui_events: vec![],
        query_replies: vec![
            reply(
                "journal",
                json!({"head_seq": 5,
                    "anchor": {"seq": 4, "notice_id": "ln-1", "body_sha256": "ab"},
                    "rows": [{"seq": 5, "notice_id": "ln-2", "remote_lane_id": "lane-1",
                        "local_lane_id": "fed-lane-1", "kind": "closed", "terminal": true,
                        "body_json": "{}", "body_sha256": "cd"}]}),
            ),
            reply(
                "lane_states",
                json!({"head_seq": 5, "lanes": [{"remote_lane_id": "lane-1", "ended": false,
                    "state_json": "{}"}], "unknown": [], "deferred": ["lane-2"]}),
            ),
            reply(
                "lead_questions",
                json!({"page_json": "{}", "next_cursor": "{}"}),
            ),
        ],
    }
}
