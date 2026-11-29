use secret_guard::SecretRedactor;
use serde_json::Value;

const MAX_PASSES: usize = 8;
const OMITTED: &str = "[Tool output omitted]";
pub const REDACTION_NOTICE: &str = "This tool result may have contained information you should not read, so some of it was redacted. The redaction markers are not the original values; do not use them as valid values. Consider whether to change your exploration strategy.";

pub struct AgentText {
    pub text: String,
    pub replacements: usize,
    pub omitted: bool,
}

/// Only for newly produced text. Redacting one span can expose a neighboring
/// span, so require a fixed point before returning the working copy.
pub fn redact_agent_text(redactor: &SecretRedactor, text: &str) -> AgentText {
    let mut current = std::borrow::Cow::Borrowed(text);
    let mut replacements = 0;
    for pass in 0..=MAX_PASSES {
        if redactor.redaction_counts(&current).is_empty() {
            return AgentText {
                text: current.into_owned(),
                replacements,
                omitted: false,
            };
        }
        if pass == MAX_PASSES {
            break;
        }
        let safe = redactor.redact(&current);
        replacements += safe.count;
        if current == safe.text {
            break;
        }
        current = std::borrow::Cow::Owned(safe.text);
    }
    AgentText {
        text: if redactor.redaction_counts(OMITTED).is_empty() {
            OMITTED.into()
        } else {
            String::new()
        },
        replacements,
        omitted: true,
    }
}

/// Redact decoded keys and strings, not their escapes. Omit the entire value
/// if a fixed point cannot be reached or the serialized representation still
/// matches a rule (for example a known value spanning JSON syntax).
pub fn redact_agent_json(redactor: &SecretRedactor, value: &mut Value) -> (usize, bool) {
    let mut replacements = 0;
    for pass in 0..=MAX_PASSES {
        let mut next = value.clone();
        let count = redactor.redact_json(&mut next);
        if count == 0 {
            if redactor.redaction_counts(&value.to_string()).is_empty() {
                return (replacements, false);
            }
            break;
        }
        if pass == MAX_PASSES || next == *value {
            break;
        }
        *value = next;
        replacements += count;
    }
    *value = Value::Null;
    (replacements, true)
}

pub(super) fn escape_structured_body(value: &mut Value) -> bool {
    use crate::sanitize::escape_control_markers;
    match value {
        Value::String(text) => {
            let safe = escape_control_markers(text);
            let changed = safe != *text;
            *text = safe;
            changed
        }
        Value::Array(values) => values.iter_mut().fold(false, |changed, value| {
            escape_structured_body(value) | changed
        }),
        Value::Object(fields) => {
            let mut changed = false;
            for (key, mut child) in std::mem::take(fields) {
                let mut safe = escape_control_markers(&key);
                changed |= safe != key;
                changed |= escape_structured_body(&mut child);
                while fields.contains_key(&safe) {
                    safe.push('_');
                }
                fields.insert(safe, child);
            }
            changed
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_shapes_known_value_and_multiline_key_reach_a_fixed_point() {
        let known = ["fixture", "-known"].concat();
        let redactor = SecretRedactor::with_known_values([known.clone()]);
        let first = ["AK", "IA", &"A".repeat(16)].concat();
        let second = ["gh", "o_", &"b".repeat(36)].concat();
        let label = ["PRIVATE", " KEY"].concat();
        let text = format!(
            "{first}{second} {known}\n-----BEGIN {label}-----\nline\n-----END {label}-----"
        );
        assert!(
            !redactor
                .redaction_counts(&redactor.redact(&text).text)
                .is_empty()
        );
        let safe = redact_agent_text(&redactor, &text);
        assert!(!safe.omitted);
        assert_eq!(safe.replacements, 4);
        assert!(redactor.redaction_counts(&safe.text).is_empty());
        let again = redact_agent_text(&redactor, &safe.text);
        assert_eq!(again.text, safe.text);
        assert_eq!(again.replacements, 0);
    }

    #[test]
    fn non_converging_marker_is_not_returned() {
        let known = ["REDACT", "ED"].concat();
        let redactor = SecretRedactor::with_known_values([known.clone()]);
        let safe = redact_agent_text(&redactor, &known);
        assert!(safe.omitted);
        assert!(redactor.redaction_counts(&safe.text).is_empty());
    }
}
