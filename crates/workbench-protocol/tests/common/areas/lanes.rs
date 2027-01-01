//! Samples of the operations the `lanes` area adds beyond those in the parent
//! module.
use super::AreaSamples;
use serde_json::{Value, json};
use workbench_protocol::{
    commands::Command,
    events::UiEvent,
    queries::{Query, QueryReply},
};

fn de<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("sample")
}

fn summary() -> Value {
    json!({
        "lane_id": "lane-1", "thread_id": "thread-2", "lead_thread_id": "thread-1",
        "policy": "attached", "management_revision": "3", "brief_revision": "2",
        "objective_preview": "build the thing", "root_run": "run-9", "generation": "1",
        "start": "started", "last_activity_at": "1700000000000",
        "latest_report_status": "ready",
        "latest_report_seq": "4", "latest_report_preview": "done",
        "current_close": {"close_id": "close-1", "kind": "human_closed", "ready_seq": "4"},
        "revision": "11"
    })
}

fn unreadable_summary() -> Value {
    json!({
        "lane_id": "lane-5", "thread_id": "thread-6", "lead_thread_id": "thread-1",
        "policy": "attached", "management_revision": "1", "brief_revision": "1",
        "objective_preview": "report that cannot be read", "root_run": "run-10",
        "generation": "1", "start": "started", "last_activity_at": "1700000000003",
        "latest_report_unreadable": true,
        "revision": "12"
    })
}

fn close_preview() -> Value {
    json!({
        "lane_id": "lane-1", "thread_id": "thread-2", "objective": "build the thing",
        "acceptance_criteria": ["it builds"], "brief_revision": "2",
        "management_revision": "3", "request_revision": "5",
        "ready": {"report_seq": "4", "brief_revision": "1", "summary": "done",
            "artifact_revision": {"kind": "commit_sha", "value": "abc123"},
            "artifact_refs": ["https://example.test/pull/1"], "artifact_ref_count": 1},
        "open_question_count": 2, "running": true,
        "current_close": {"close_id": "close-1", "kind": "discarded"}
    })
}

fn record_issues() -> Value {
    json!({
        "items": [
            {"lane_id": "lane-1", "issue": {"type": "notice", "payload": {
                "kind": "instruction", "instruction_seq": "2", "reason": "unreadable",
                "state": "pending", "receipt": "not_received", "holds_back_instructions": true}}},
            {"issue": {"type": "notice", "payload": {
                "reason": "unknown_kind", "state": "acknowledged", "receipt": "received_unproven"}}},
            {"lane_id": "lane-2", "issue": {"type": "instructions_withdrawn", "payload": {
                "withdrawn_instructions": 3, "cause": "management_change", "change_revision": "4",
                "recorded_at": "1700000000004",
                "notice": {"type": "unreachable", "payload": {"reason": "no lead"}}}}},
            {"issue": {"type": "unreadable_withdrawal_record", "payload": {}}}
        ],
        "next_cursor": "cursor-1", "snapshot_revision": "7"
    })
}

fn detail() -> Value {
    json!({
        "summary": summary(),
        "latest_report": {"seq": "4", "status": "ready", "summary": "done", "needs_human": false,
            "artifact_refs": [
                {"claim": {"kind": "artifact", "id": "artifact-0123456789abcdef0123456789abcdef"},
                    "resolution": {"state": "artifact", "metadata": {
                        "reference": {"project": "p1", "thread": "thread-2",
                            "artifact_id": "artifact-0123456789abcdef0123456789abcdef",
                            "digest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"},
                        "title": "report", "media_type": "text/html", "byte_len": 7}}},
                {"claim": {"kind": "pull_request", "repo": "turtton/evorch", "number": "1930"},
                    "resolution": {"state": "pull_request", "card": {
                        "pull_request": {"provider": "github", "host": "github.com",
                            "repository": "turtton/evorch", "number": "1930"},
                        "link_revision": "2", "title": "a change", "head_branch": "feature",
                        "base_branch": "main", "state": "open", "review": "review_required",
                        "checks": "pending", "fetch_failed": true,
                        "diff_totals": {"state": "counts", "changed_files": 12,
                            "additions": 340, "deletions": 56}}}},
                {"claim": {"kind": "path", "path": "out/report.html"}},
                {"claim": {"kind": "url", "url": "https://example.test/pull/1"}},
                {"claim": {"kind": "text", "text": "artifact:one"}}],
            "unreadable_refs": 1,
            "management_revision": "3", "brief_revision": "1", "created_at": "1700000000001"},
        "ready": {"report_seq": "4", "brief_revision": "1", "brief_changed_since": true,
            "readiness": "unreviewed"},
        "delivery": {"held": true, "pending_count": 2},
        "attention_unreadable": ["delivery"],
        "attention": [{"tag": "stop_pending", "summary": "held", "revision": "1",
            "since": "1700000000002", "available_actions": ["resume"]}]
    })
}

pub fn samples() -> AreaSamples {
    AreaSamples {
        name: "lanes",
        commands: vec![de::<Command>(json!({"type": "lanes", "payload": {
            "type": "resume_lane_deliveries", "payload": {
                "lane_id": "lane-1", "expected_management_revision": "3",
                "lead_thread_id": "thread-1", "expected_lead_root_run_id": "run-1"}}}))],
        queries: vec![
            de::<Query>(
                json!({"type": "lanes", "payload": {"type": "list_lanes", "payload": {
                "lead_thread": "thread-1"}}}),
            ),
            de::<Query>(
                json!({"type": "lanes", "payload": {"type": "list_lead_attention", "payload": {
                "lead_thread": "thread-1", "after": "la1.AAAAAAAAAAAAAAAA"}}}),
            ),
            de::<Query>(
                json!({"type": "lanes", "payload": {"type": "get_lane", "payload": {
                "lane_id": "lane-1"}}}),
            ),
            de::<Query>(
                json!({"type": "lanes", "payload": {"type": "get_lane_close_preview", "payload": {
                "lane_id": "lane-1"}}}),
            ),
            de::<Query>(
                json!({"type": "lanes", "payload": {"type": "list_lane_record_issues", "payload": {
                "thread": "thread-1"}}}),
            ),
        ],
        ui_events: vec![de::<UiEvent>(json!({"type": "lanes", "payload": {
            "type": "lane_changed", "payload": {"lane": summary()}}}))],
        query_replies: vec![
            de::<QueryReply>(
                json!({"type": "lanes", "payload": {"type": "lanes", "payload": {
                "items": [summary(), unreadable_summary()], "snapshot_revision": "9",
                "unreadable_lanes": {"lane_ids": ["lane-7"], "omitted": 1}}}}),
            ),
            de::<QueryReply>(
                json!({"type": "lanes", "payload": {"type": "lead_attention", "payload": {
                "groups": [
                    {"lane": "lane-1", "management_revision": "3", "items": [], "unreadable": ["stall"]},
                    {"lane": "lane-2", "items": [], "unreadable": ["lane"]}],
                "unlisted": 1, "next_after": "la1.AAAAAAAAAAAAAAAAbGFuZS0y"}}}),
            ),
            de::<QueryReply>(
                json!({"type": "lanes", "payload": {"type": "lane", "payload": detail()}}),
            ),
            de::<QueryReply>(
                json!({"type": "lanes", "payload": {"type": "lane_close_preview", "payload": close_preview()}}),
            ),
            de::<QueryReply>(
                json!({"type": "lanes", "payload": {"type": "lane_record_issues", "payload": record_issues()}}),
            ),
        ],
    }
}
