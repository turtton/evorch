//! The `lane_report` of a lane root before and after `artifact_refs` became typed references,
//! and before and after its description counted sizes in UTF-8 bytes, shared by the restart
//! tests of every backend. The definition before the typed references is recorded
//! (`recovery_activation_cache/predecessor-lane-report-tool.json`); the successor's and the
//! previous description are written out here, not read back from the build under test, so that
//! a change of the product's wording fails those tests instead of being followed.
#![allow(dead_code)]
use providers::ToolSpec;
use serde_json::{Value, json};

/// What `lane_report` says now: the four reference kinds, that a reference is a claim, and that
/// the sizes count UTF-8 bytes.
pub const NEW_DESCRIPTION: &str = "Append this lane root's bounded structured report. Sizes are UTF-8 bytes, not characters (non-ASCII text such as Japanese takes 2-4 bytes per character): summary <=3072 bytes, whole report <=4096 bytes serialized as JSON; an oversized report is rejected, not stored: shorten it and call lane_report again. At most 8 artifact refs, each an object of kind artifact {id}, pull_request {repo, number}, path {path} or url {url}; a ref is a claim, not permission, and is never opened or fetched. ready is an unverified claim, not completion/close. Important reports enter the durable delivery outbox; delivery requires a bound host. artifact_revision, when given, is an immutable commit SHA or SHA-256. For a ready report, pinning one (full commit SHA, a pull_request ref, or the SHA-256 of the single path ref in artifact_refs) is recommended, never required: the lead closes on its own judgement and keeps what you reported; if you cannot pin an artifact, say what and why in the summary. Failed episodes are assigned by runtime, not caller. Detached lanes do not report to a lead.";

/// What it said before the sizes were counted in bytes (`origin/main` cb4e8609).
pub const PREVIOUS_DESCRIPTION: &str = "Append this lane root's bounded structured report (summary <=1 KiB, whole report <=4 KiB, at most 8 artifact refs, each an object of kind artifact {id}, pull_request {repo, number}, path {path} or url {url}; a ref is a claim, not permission, and is never opened or fetched). ready is an unverified claim, not completion/close. Important reports enter the durable delivery outbox; delivery requires a bound host. artifact_revision, when given, is an immutable commit SHA or SHA-256. For a ready report, pinning one (full commit SHA, a pull_request ref, or the SHA-256 of the single path ref in artifact_refs) is recommended, never required: the lead closes on its own judgement and keeps what you reported; if you cannot pin an artifact, say what and why in the summary. Failed episodes are assigned by runtime, not caller. Detached lanes do not report to a lead.";

pub fn new_schema() -> Value {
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

/// `lane_report` as this change defines it, before any wire-specific mark is derived.
pub fn successor_unmarked() -> ToolSpec {
    ToolSpec {
        name: "lane_report".into(),
        description: NEW_DESCRIPTION.into(),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: new_schema(),
    }
}

/// `lane_report` with the typed references and the description before the byte counts, before
/// any wire-specific mark is derived.
pub fn previous_unmarked() -> ToolSpec {
    ToolSpec {
        description: PREVIOUS_DESCRIPTION.into(),
        ..successor_unmarked()
    }
}

/// The definition the previous build sent, as recorded from `origin/main` 885ef616.
pub fn predecessor_tool() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-report-tool.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The catalog of the build before the byte counts: the successor's, with only the description of
/// `lane_report` set back.
pub fn old_description_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    successor
        .iter()
        .map(|tool| {
            let mut tool = tool.clone();
            if tool.name == "lane_report" {
                tool.description = PREVIOUS_DESCRIPTION.into();
            }
            tool
        })
        .collect()
}

/// The catalog of the previous build: the successor's, with the recorded `lane_report`.
pub fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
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
