//! Samples of the `diagnostics` area (PR 13, read side).
use super::AreaSamples;
use serde_json::{Value, json};
use workbench_protocol::{
    commands::Command,
    events::UiEvent,
    queries::{Query, QueryReply},
};

/// A checkpoint reference: a SHA-256 digest in lowercase hex.
const SNAPSHOT_REF: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn de<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("sample")
}

fn view(state: Value) -> Value {
    json!({"operation_id": "op-1", "state": state, "revision": "2"})
}

fn totals() -> Value {
    json!({"requests": 3, "failed": 1, "input_tokens": 1000, "output_tokens": 200,
           "cache_read_tokens": 800, "cache_write_tokens": 100, "reasoning_tokens": 50,
           "recorded_cost_micro_usd": 12500, "unpriced_tokens": 0, "unreported_requests": 0})
}

/// A usage summary's totals: first-token sums and the cost at current prices.
fn priced_totals() -> Value {
    let mut value = totals();
    value["ttft_sum_ms"] = json!(2400);
    value["ttft_count"] = json!(2);
    value["duration_sum_ms"] = json!(9000);
    value["current"] = json!({"cost_micro_usd": 14000, "approx_cost_micro_usd": 3000,
        "approx_requests": 1, "unpriced_tokens": 0, "partial_requests": 0,
        "priced_requests": 3});
    value
}

fn query(operation: &str, payload: Value) -> Query {
    de(json!({"type": "diagnostics", "payload": {"type": operation, "payload": payload}}))
}

fn reply(kind: &str, payload: Value) -> QueryReply {
    de(json!({"type": "diagnostics", "payload": {"type": kind, "payload": payload}}))
}

pub fn samples() -> AreaSamples {
    let scope = json!({"project": "project-1", "thread": "thr-1", "run": "run-1"});
    AreaSamples {
        name: "diagnostics",
        commands: Vec::<Command>::new(),
        queries: vec![
            query("list_setup_failures", scope.clone()),
            query(
                "get_setup_summary",
                json!({"selection": {"scope": scope, "list_ref": "list-1", "failure_ref": "failure-1"}}),
            ),
            query(
                "get_usage_summary",
                json!({"operation_id": "op-1", "range": "last7_days", "filter": {
                    "project": "project-1", "thread": "thr-1", "provider": "openai", "model": "gpt",
                    "role": "worker", "purpose": "agent"}}),
            ),
            query(
                "get_run_context",
                json!({"operation_id": "op-2", "run": "run-1"}),
            ),
            query(
                "get_context_message",
                json!({"operation_id": "op-8", "run": "run-1", "snapshot_ref": SNAPSHOT_REF, "index": 1}),
            ),
            query(
                "get_context_preview",
                json!({"operation_id": "op-9", "spec": {
                    "role": "worker", "category": "deep", "load_skills": ["review"],
                    "conversation": false, "child": true,
                    "project": "project-1", "thread": "thr-1"}}),
            ),
            query(
                "get_context_section",
                json!({"operation_id": "op-10", "spec": {"role": "planner", "child": true},
                       "snapshot_ref": SNAPSHOT_REF, "index": 2}),
            ),
            query("get_diagnostics_operation", json!({"operation_id": "op-1"})),
            query(
                "get_thread_usage",
                json!({"operation_id": "op-3", "thread": "thr-1"}),
            ),
            query(
                "get_run_usage",
                json!({"operation_id": "op-4", "run": "run-1"}),
            ),
            query(
                "get_live_usage",
                json!({"operation_id": "op-5", "range": "last30_days", "filter": {"provider": "openai", "model": "gpt"}}),
            ),
            query(
                "list_usage_requests",
                json!({"operation_id": "op-6", "range": "last7_days", "filter": {
                    "project": "project-1", "provider": "openai", "model": "gpt"},
                    "run": "run-1", "status": "failed", "page": {"cursor": "cursor-1", "limit": 100}}),
            ),
            query(
                "get_usage_analysis",
                json!({"operation_id": "op-7", "range": "last90_days", "filter": {
                    "project": "project-1", "role": "worker"}}),
            ),
            query("get_provider_quotas", json!({})),
        ],
        ui_events: vec![
            de::<UiEvent>(
                json!({"type": "diagnostics", "payload": {"type": "provider_quotas_changed", "payload": {}}}),
            ),
            de::<UiEvent>(json!({"type": "diagnostics", "payload": {
            "type": "diagnostics_operation_changed", "payload": {"view": view(json!({"type": "ready"}))}}})),
            de::<UiEvent>(json!({"type": "diagnostics", "payload": {
                "type": "usage_changed", "payload": {"change": {"runs": ["run-1", "run-2"], "all_runs": false}}}})),
            de::<UiEvent>(json!({"type": "diagnostics", "payload": {
                "type": "system_stats_changed", "payload": {"stats": {
                    "cpu_basis_points": 3750,
                    "memory": {"used_bytes": "9007199254740993", "total_bytes": "17179869184"},
                    "disk": {"used_bytes": "0", "total_bytes": "512110190592"}}}}})),
        ],
        query_replies: vec![
            reply(
                "setup_failures",
                json!({"list_ref":"list-1", "candidates":[{"failure_ref":"failure-1", "class":"timeout", "at_utc":"2026-01-01T12:45:01Z"}]}),
            ),
            reply(
                "setup_summary",
                json!({"summary_ref": "summary-1", "text":"Host rendered summary", "issue_reporting": {"mode": "auto", "repository": "github.com/owner/repo", "settings_digest": "d".repeat(64)}}),
            ),
            reply(
                "provider_quotas",
                json!({"profiles": [{"profile": "work", "provider": "codex", "state": "stale", "fetched_at_ms": 1700000000000u64, "windows": [{"id": "primary", "label": "5h", "remaining_basis_points": 7500, "resets_at_ms": 1700010000000u64, "duration_seconds": 18000, "usage_label": null}], "issue": {"code": "http", "http_status": 503}}]}),
            ),
            reply(
                "usage",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "range": "last7_days", "from_day": "2026-01-01", "to_day": "2026-01-07",
                    "totals": priced_totals(),
                    "days": [{"day": "2026-01-07", "totals": priced_totals()}], "days_omitted": 0,
                    "models": [{"provider": "openai", "model": "gpt", "totals": priced_totals()}],
                    "models_omitted": 0,
                    "facets": {"models": [{"provider": "openai", "model": "gpt"}], "roles": ["worker"],
                               "purposes": ["agent"], "projects": ["project-1"]},
                    "rolled_up_requests_excluded": 7, "older_requests_excluded": 3}}),
            ),
            reply(
                "context",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "overview": {"run": "run-1", "role": "worker", "phase": "checkpoint",
                                 "selected_model": "openai/gpt", "updated_at_ms": 1700000000000u64,
                                 "tools": ["read"], "tools_omitted": 0, "message_count": 2,
                                 "compaction_checkpoints": 0,
                                 "segments": [{"label": "user", "tokens": 20}],
                                 "window": {"tokens": 200000, "source": "catalog"},
                                 "compaction": {"enabled": true, "threshold_percent": 75},
                                 "snapshot_ref": SNAPSHOT_REF},
                    "messages": {"items": [
                        {"index": 0, "role": "user", "summary": "hello", "tokens": 20, "listed": true}],
                        "snapshot_revision": "3"}}}),
            ),
            reply(
                "context_message",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "snapshot_ref": SNAPSHOT_REF, "index": 1, "role": "tool_result",
                    "text": {"text": "[image image/png]", "total_bytes": 17, "truncated": false}}}),
            ),
            reply(
                "context_preview",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "role": "worker", "category": "deep", "selected_model": "openai/gpt",
                    "window": {"tokens": 200000, "source": "catalog"}, "reasoning_effort": "high",
                    "sections": [
                        {"index": 0, "kind": "Role baseline", "source": "Bundled preset worker",
                         "tokens": 900, "in_system_message": true, "digest": "0123456789abcdef"},
                        {"index": 1, "kind": "Memory lessons", "source": "Generated",
                         "tokens": 40, "in_system_message": false, "digest": "fedcba9876543210"}],
                    "sections_omitted": 0,
                    "tools": [{"name": "read", "tokens": 120, "digest": "00112233445566ff"}],
                    "tools_omitted": 0,
                    "excluded_tools": [{"item": "delegate", "reason": "Not allowed for this role"}],
                    "exclusions": [{"item": "Task prompt", "reason": "Sent as the first user message"}],
                    "snapshot_ref": SNAPSHOT_REF}}),
            ),
            reply(
                "context_section",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "snapshot_ref": SNAPSHOT_REF, "index": 2,
                    "text": {"text": "You plan the work.", "total_bytes": 18, "truncated": false}}}),
            ),
            reply("operation", view(json!({"type": "pending"}))),
            reply(
                "thread_usage",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "thread": "thr-1",
                    "total": {"totals": totals(), "incomplete": false},
                    "conversation": {"totals": totals(), "incomplete": true},
                    "current_root_latest": {"run": "run-1", "latest": {
                        "tokens_per_second_x10": 333, "ttft_ms": 840,
                        "generation_tokens_per_second_x10": 450, "generation_ttft_ms": 500,
                        "input_tokens": 1_000, "cache_read_tokens": 800}},
                    "conversation_average": {"tokens_per_second_x10": 500, "ttft_ms": 1_200,
                        "generation_tokens_per_second_x10": 750, "generation_ttft_ms": 600},
                    "lanes": {"lanes": 2, "total": {"totals": totals(), "incomplete": true}},
                    "wall_ms": 754_000, "running": true}}),
            ),
            reply(
                "run_usage",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "run": "run-1", "total": {"totals": totals(), "incomplete": false},
                    "latest": {"tokens_per_second_x10": 333, "ttft_ms": null},
                    "average": {"tokens_per_second_x10": 500, "ttft_ms": 1_200,
                        "generation_tokens_per_second_x10": 750},
                    "measured": {"tokens": 96_000, "source": "provider_context",
                        "local_time": "2026-01-07 12:34:56"},
                    "wall_ms": 12_345, "running": false}}),
            ),
            reply(
                "usage_requests",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "items": [{
                        "request_id": "req-1", "at_ms": 1700000000000u64,
                        "local_time": "2026-01-07 12:34:56", "thread": "thr-1", "run": "run-1",
                        "provider": "openai", "profile": "work", "model": "gpt",
                        "role": "worker", "purpose": "agent", "failed": false,
                        "finish_reason": "stop", "service_tier": "priority", "usage_reported": true,
                        "reasoning_tokens": 50, "ttft_ms": 800, "duration_ms": 4_000,
                        "tokens_per_second_x10": 500,
                        "context": {"tokens": 12_000, "source": "provider_context"},
                        "usage": priced_totals()}],
                    "next_cursor": "cursor-2"}}),
            ),
            reply(
                "usage_analysis",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "range": "last90_days", "from_day": "2026-01-01", "to_day": "2026-01-07",
                    "totals": priced_totals(),
                    "days": [{"day": "2026-01-07", "totals": priced_totals()}], "days_omitted": 0,
                    "providers": {"groups": [{"key": {"value": "openai"}, "totals": priced_totals()}],
                        "ttft": [{"samples": 2, "p50_ms": 800, "p95_ms": 1600}],
                        "omitted": 0, "omitted_totals": totals()},
                    "models": {"models": [{"provider": "openai", "model": "gpt", "totals": priced_totals()}],
                        "ttft": [null],
                        "omitted": 1, "omitted_totals": totals()},
                    "projects": {"groups": [{"key": "unknown", "totals": totals()}],
                        "omitted": 0, "omitted_totals": totals()},
                    "threads": {"groups": [{"key": "rolled_up", "totals": totals()},
                        {"key": {"value": "thr-1"}, "totals": totals()}],
                        "omitted": 0, "omitted_totals": totals()},
                    "roles": {"groups": [], "omitted": 0, "omitted_totals": totals()},
                    "purposes": {"groups": [], "omitted": 0, "omitted_totals": totals()},
                    "model_days_from": "2026-01-05", "model_days": [{"model": {"provider": "openai", "model": "gpt"},
                        "days": [{"day": "2026-01-07", "totals": priced_totals()}]}],
                    "latency": {"period": {"samples": 2, "p50_ms": 800, "p95_ms": 1600},
                        "days": [{"day": "2026-01-07", "ttft": {"samples": 2, "p50_ms": 800, "p95_ms": 1600}}],
                        "weeks": [1600],
                        "months": [1600],
                        "scatter_population": 2, "scatter": [[800, 4000], [1600, 9000]]},
                    "matrix": {"projects": [{"value": "project-1"}, "unknown"],
                        "models": [{"provider": "openai", "model": "gpt"}],
                        "cells": [priced_totals(), totals(), totals(), totals()],
                        "other_projects": [totals(), totals()],
                        "projects_omitted": 2, "models_omitted": 1},
                    "older_requests_excluded": 4}}),
            ),
            reply(
                "live_usage",
                json!({"operation": view(json!({"type": "ready"})), "data": {
                    "as_of_ms": 1700000000000u64,
                    // Two buckets keep the golden file short; `tests/usage.rs` checks
                    // that a valid reply holds exactly 180.
                    "minutes": [totals(), {"requests": 0, "failed": 0, "input_tokens": 0,
                        "output_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0,
                        "reasoning_tokens": 0, "recorded_cost_micro_usd": 0,
                        "unpriced_tokens": 0, "unreported_requests": 0}],
                    "local_day": "2026-01-07",
                    "day_start_ms": 1699999000000u64, "day_end_ms": 1700085400000u64,
                    "today": totals(), "month": totals(),
                    "quota_windows": [{"profile": "codex", "window": "5h", "totals": totals(), "incomplete": true}]}}),
            ),
        ],
    }
}
