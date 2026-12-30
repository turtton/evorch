//! `ask_user` as the typed refs change defines it, with the title and body limits raised since to
//! 4,096 bytes, written out here and never read from the build under test, and the recorded
//! definition of the build before it. The native and the Claude Agent SDK harnesses share it.
use providers::ToolSpec;
use serde_json::{Value, json};

pub const NEW_DESCRIPTION: &str = "Ask every related scope question you have in ONE call: send related questions together, never one call per question. title states the purpose and background of the whole group. Write each question so it can be understood by reading that question alone: heading is its short label, body the complete question. The answers to a group arrive together, once every question has one. Each result identifies its responder: the user, your Orchestrator parent, or your bound lane lead. Answers clarify the task, not execution permissions. Continue independent work; answers arrive automatically. Finish requires observing every blocking answer. If capacity is blocked, none are created; do not retry automatically. Write natural language as the Unicode characters themselves; do not put JSON escapes such as \\uXXXX inside string values. refs name up to 8 things of this conversation or of a lane it manages (a pull request only through this conversation's own link); a ref is not a permission. Resolved refs are shown to the person with the questions and are not added to question or delivery tool results. supersedes replaces an unanswered group of this conversation, which closes without an answer (cancelled:true), and the new group starts empty. Only a conversation or lane root may use refs, and a lane root may not use supersedes (lane-routed groups are never replaced).";

pub fn new_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "minLength": 1, "maxLength": 4096, "description": "Nonblank; up to 4096 UTF-8 bytes. What the whole group is for."},
            "questions": {"type": "array", "minItems": 1, "maxItems": 5, "items": {
                "type": "object",
                "properties": {
                    "heading": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Nonblank; up to 128 UTF-8 bytes."},
                    "body": {"type": "string", "minLength": 1, "maxLength": 4096, "description": "Nonblank; up to 4096 UTF-8 bytes. Complete on its own."},
                    "options": {"type": "array", "maxItems": 3, "items": {"type": "string", "minLength": 1, "maxLength": 256, "description": "Nonblank; up to 256 UTF-8 bytes."}},
                    "blocking": {"type": "boolean", "default": true}
                },
                "required": ["heading", "body"],
                "additionalProperties": false
            }},
            "refs": {"type": "array", "maxItems": 8, "items": {"oneOf": [
                {"type": "object", "properties": {"kind": {"const": "lane_report"}, "lane_id": {"type": "string"}, "seq": {"type": "integer", "minimum": 1}}, "required": ["kind", "lane_id", "seq"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"const": "artifact"}, "id": {"type": "string"}}, "required": ["kind", "id"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"const": "pull_request"}, "repo": {"type": "string"}, "number": {"type": "integer", "minimum": 1}}, "required": ["kind", "repo", "number"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"const": "plan_task"}, "task_id": {"type": "string"}}, "required": ["kind", "task_id"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"const": "run"}, "run_id": {"type": "string"}}, "required": ["kind", "run_id"], "additionalProperties": false}
            ]}},
            "supersedes": {"type": "string", "minLength": 1, "maxLength": 72}
        },
        "required": ["title", "questions"],
        "additionalProperties": false
    })
}

/// `ask_user` as this change defines it, before any wire-specific mark is derived.
pub fn successor_unmarked() -> ToolSpec {
    ToolSpec {
        name: "ask_user".into(),
        description: NEW_DESCRIPTION.into(),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: new_schema(),
    }
}

/// The definition the previous build sent, as recorded from `origin/main` fea70cc0.
pub fn predecessor_tool() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-ask-user-refs-tool.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The previous build's catalog: the successor's, with only `ask_user` set back.
pub fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    successor
        .iter()
        .map(|tool| {
            if tool.name == "ask_user" {
                predecessor_tool()
            } else {
                tool.clone()
            }
        })
        .collect()
}
