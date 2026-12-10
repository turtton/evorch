//! Samples of the `improvement` area (PR 13 reads, PR 14 updates).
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

fn view(state: Value) -> Value {
    json!({"operation_id": "op-1", "state": state, "revision": "2"})
}

fn summary() -> Value {
    json!({
        "state": {"id": "cand-1", "status": "new", "revision": "4", "actions": [
            {"action": "mark_reviewed", "state": {"type": "allowed"}},
            {"action": "dismiss", "state": {"type": "allowed"}},
            {"action": "triage", "state": {"type": "denied", "reason": "read_only"}}]},
        "source": "diagnostic", "severity": "warning", "code": "storage.busy",
        "title": "Reduce writer contention", "occurrences": 3, "last_seen_ms": 1700000000000u64
    })
}

fn file_summary() -> Value {
    json!({"proposal": "fp-0123", "kind": "file_edit", "state": "pending", "scope": "project",
        "file_kind": "agents_md", "target": "AGENTS.md", "headline": "Two paragraphs state the same rule.",
        "digest": "d".repeat(64), "created_ms": 1700000000000u64})
}

fn command(operation: &str, payload: Value) -> Command {
    de(json!({"type": "improvement", "payload": {"type": operation, "payload": payload}}))
}

fn update_view(state: Value, extra: Value) -> Value {
    let mut view = json!({"operation": {"operation_id": "op-3", "state": state, "revision": "5"},
        "project": "project-1", "candidate": "cand-1", "action": "triage"});
    for (key, value) in extra.as_object().unwrap() {
        view[key] = value.clone();
    }
    view
}

fn query(operation: &str, payload: Value) -> Query {
    de(json!({"type": "improvement", "payload": {"type": operation, "payload": payload}}))
}

fn reply(kind: &str, payload: Value) -> QueryReply {
    de(json!({"type": "improvement", "payload": {"type": kind, "payload": payload}}))
}

pub fn samples() -> AreaSamples {
    AreaSamples {
        name: "improvement",
        commands: vec![
            command(
                "report_improvement",
                json!({"operation_id": "report-1", "project": "project-1", "candidate": "cand-1", "expected_revision": "4", "expected_settings": "a".repeat(64)}),
            ),
            command(
                "confirm_issue_submission",
                json!({"operation_id": "confirm-1", "project": "project-1", "draft_ref": "report-1", "expected_digest": "b".repeat(64), "expected_account": "alice"}),
            ),
            command(
                "resolve_issue_submission",
                json!({"operation_id": "resolve-1", "project": "project-1", "draft_ref": "report-1", "expected_attempt_id": "attempt-1", "decision": {"type": "created", "issue_url": "https://github.com/owner/repo/issues/123"}}),
            ),
            command(
                "prepare_setup_issue",
                json!({"operation_id": "prepare-1", "summary_ref": "summary-1", "expected_settings": "c".repeat(64)}),
            ),
            command(
                "prepare_manual_issue",
                json!({"operation_id": "manual-1", "title": "Quota card is blank", "body": "It stays empty after a restart.", "include_environment": true, "setup_summary": "summary-1", "expected_settings": "c".repeat(64)}),
            ),
            command(
                "mark_improvement_reviewed",
                json!({"operation_id": "op-3", "project": "project-1",
                       "candidate": "cand-1", "expected_revision": "4"}),
            ),
            command(
                "dismiss_improvement",
                json!({"operation_id": "op-3", "project": "project-1",
                       "candidate": "cand-1", "expected_revision": "4"}),
            ),
            command(
                "start_instruction_review",
                json!({"operation_id": "review-1", "project": "project-1", "memory": true, "project_instructions": true, "project_skills": true, "user_files": [{"key": "skill:release"}]}),
            ),
            command(
                "confirm_file_proposal",
                json!({"operation_id": "apply-1", "project": "project-1", "proposal": "fp-0123", "expected_digest": "d".repeat(64), "preview_digest": "e".repeat(64)}),
            ),
            command(
                "dismiss_file_proposal",
                json!({"operation_id": "close-1", "project": "project-1", "proposal": "fp-0123", "expected_digest": "d".repeat(64)}),
            ),
            command(
                "triage_improvement",
                json!({"operation_id": "op-3", "project": "project-1",
                       "subject": {"candidate": "cand-1", "expected_revision": "4"}}),
            ),
        ],
        queries: vec![
            query(
                "list_improvement",
                json!({"operation_id": "op-1", "project": "project-1", "status": "new"}),
            ),
            query(
                "get_improvement",
                json!({"operation_id": "op-2", "project": "project-1", "candidate": "cand-1"}),
            ),
            query("list_file_proposals", json!({"project": "project-1"})),
            query(
                "get_file_proposal",
                json!({"project": "project-1", "proposal": "fp-0123"}),
            ),
            query(
                "get_review_job",
                json!({"project": "project-1", "job": "manual-review:op-9"}),
            ),
            query("list_review_targets", json!({"project": "project-1"})),
            query("get_improvement_operation", json!({"operation_id": "op-1"})),
            query("get_improvement_update", json!({"operation_id": "op-3"})),
            query(
                "get_issue_submission",
                json!({"project": "project-1", "draft_ref": "report-1"}),
            ),
            query("get_issue_reporting", json!({"check_gh": true})),
        ],
        ui_events: vec![
            de::<UiEvent>(
                json!({"type": "improvement", "payload": {"type": "issue_submission_changed", "payload": {"draft_ref": "report-1"}}}),
            ),
            de::<UiEvent>(
                json!({"type": "improvement", "payload": {"type": "issue_reporting_changed", "payload": {}}}),
            ),
            de::<UiEvent>(
                json!({"type": "improvement", "payload": {"type": "file_proposals_changed", "payload": {}}}),
            ),
            de::<UiEvent>(json!({"type": "improvement", "payload": {
                "type": "improvement_operation_changed", "payload": {"view": view(json!({"type": "ready"}))}}})),
            de::<UiEvent>(json!({"type": "improvement", "payload": {
                "type": "improvement_update_completed", "payload": {"update": update_view(
                    json!({"type": "ready"}),
                    json!({"revision": "5", "changed": true, "draft_file": "cand-1.issue.md"}))}}})),
        ],
        query_replies: vec![
            reply(
                "submission",
                json!({"draft_ref": "report-1", "state": {"status": "awaiting_confirmation", "preview": {"repository": "github.com/owner/repo", "title": "[evorch] A report", "body": "Unverified observation\n", "digest": "b".repeat(64)}}}),
            ),
            reply(
                "list",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "enabled": true,
                    "candidates": {"items": [summary()], "snapshot_revision": "9"}}}),
            ),
            reply(
                "detail",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "summary": summary(),
                    "issue_reporting": {"mode": "confirm", "repository": "github.com/owner/repo", "settings_digest": "a".repeat(64)},
                    "evidence": {"text": "{\"busy\":true}", "total_bytes": 13, "truncated": false},
                    "draft_file": "cand-1.md", "run": "run-1", "recent_runs": ["run-1", "run-2"],
                    "created_ms": 1699999000000u64, "reopened_count": 0}}),
            ),
            reply(
                "issue_reporting",
                json!({"reporting": {"mode": "confirm", "repository": "github.com/owner/repo", "settings_digest": "a".repeat(64)}, "gh": {"state": "signed_in", "account": "alice"}}),
            ),
            reply("file_proposals", json!({"proposals": [file_summary()]})),
            reply(
                "file_proposal",
                json!({"summary": file_summary(), "reason": "Two paragraphs state the same rule.", "review_rationale": "Both say run fmt before commit.", "location": "AGENTS.md", "preview_digest": "e".repeat(64),
                       "hunks": [{"start_line": 9, "heading": "# Release", "lines": [{"kind": "context", "text": "Install hooks."}, {"kind": "removed", "text": "Run fmt."}, {"kind": "added", "text": "Run fmt before committing."}, {"kind": "context", "text": "Tag it."}]}]}),
            ),
            reply("review_job", json!({"state": "finished", "proposals": 0})),
            reply(
                "review_targets",
                json!({"enabled": true, "targets": [{"scope": "user", "kind": "skill", "key": "skill:release", "label": "skill release", "location": "~/.agents/skills/release/SKILL.md"}]}),
            ),
            reply(
                "operation",
                view(json!({"type": "failed", "code": "storage_unavailable"})),
            ),
            reply(
                "update",
                update_view(
                    json!({"type": "failed", "code": "stale_revision"}),
                    json!({"message": "the candidate changed since it was read; read it again and decide again"}),
                ),
            ),
        ],
    }
}

pub fn resolution_golden() -> Value {
    let wire = reply(
        "submission",
        json!({"draft_ref": "report-2", "state": {"status": "needs_attention", "message": "Confirm the outcome on GitHub"}, "resolution": {"attempt_id": "attempt-1", "repository": "github.com/owner/repo"}}),
    );
    let bytes = serde_json::to_value(&wire).expect("resolved target sample");
    assert_eq!(de::<QueryReply>(bytes.clone()), wire);
    bytes
}
