//! The `ask_user` title and body limits grew from 2,048 to 4,096 bytes. A request recorded by
//! an older build keeps the old numbers; after the update the catalog differs in exactly these
//! words, a one-request tools-only boundary. The expectation is written here independently of
//! production metadata.
use serde_json::{Value, json};

const REWRITTEN: [(&str, &str); 2] = [
    (
        "Nonblank; up to 2048 UTF-8 bytes. What the whole group is for.",
        "Nonblank; up to 4096 UTF-8 bytes. What the whole group is for.",
    ),
    (
        "Nonblank; up to 2048 UTF-8 bytes. Complete on its own.",
        "Nonblank; up to 4096 UTF-8 bytes. Complete on its own.",
    ),
];

/// Rewrites the recorded title and body of `ask_user` in `tools`, in any wire's form, and
/// returns how many it found.
pub(super) fn take_rewritten_wire(tools: &mut Value) -> usize {
    match tools {
        Value::Array(items) => items.iter_mut().map(take_rewritten_wire).sum(),
        Value::Object(fields) => {
            let new = fields
                .get("description")
                .and_then(Value::as_str)
                .and_then(|text| REWRITTEN.iter().find(|(old, _)| *old == text))
                .map(|(_, new)| *new);
            if let Some(new) = new {
                fields.insert("description".into(), json!(new));
                if let Some(limit) = fields.get_mut("maxLength") {
                    assert_eq!(*limit, 2048, "recorded limit before the change");
                    *limit = json!(4096);
                }
                return 1;
            }
            fields.values_mut().map(take_rewritten_wire).sum()
        }
        _ => 0,
    }
}
