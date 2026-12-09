//! The successor clarifies that brief constraints belong in `lane_revise_brief`, not
//! `lane_send`. Older recorded catalogs retain the old descriptions until the tools-only
//! boundary, whose expected catalog is updated here independently of production metadata.
use providers::ToolSpec;
use serde_json::Value;

const SEND_OLD: &str =
    "Never use it to change objectives or acceptance criteria: use lane_revise_brief.";
const SEND_NEW: &str = "Never use it to change objectives, acceptance criteria, or constraints (including relaxing or removing stop conditions): use lane_revise_brief. lane_send text does not change the lane's purpose or audit basis.";
const REVISE_OLD: &str =
    "Replace the whole brief of a lane you currently lead (not a patch: send every field).";
const REVISE_NEW: &str = "Replace the whole brief of a lane you currently lead (not a patch: send every field). Use this for any brief change, including relaxing or removing constraints such as stop conditions; lane_send cannot change the brief.";

fn rewrite_description(name: &str, description: &str) -> Option<String> {
    let (old, new) = match name {
        "lane_send" => (SEND_OLD, SEND_NEW),
        "lane_revise_brief" => (REVISE_OLD, REVISE_NEW),
        _ => return None,
    };
    assert!(
        description.contains(old),
        "recorded {name} description does not match its predecessor"
    );
    Some(description.replacen(old, new, 1))
}

pub(super) fn take_rewritten(expected: &mut [ToolSpec]) {
    for tool in expected {
        if let Some(description) = rewrite_description(&tool.name, &tool.description) {
            tool.description = description;
        }
    }
}

fn rewrite_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            for (old, new) in [(SEND_OLD, SEND_NEW), (REVISE_OLD, REVISE_NEW)] {
                if text.contains(old) {
                    *text = text.replacen(old, new, 1);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(rewrite_value),
        Value::Object(fields) => fields.values_mut().for_each(rewrite_value),
        _ => {}
    }
}

pub(super) fn take_rewritten_wire(expected: &mut Value) {
    rewrite_value(expected);
}

pub(super) fn expected_description(name: &str, description: &Value) -> Option<Value> {
    rewrite_description(name, description.as_str()?).map(Value::String)
}
