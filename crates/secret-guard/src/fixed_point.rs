//! Opt-in sanitization for newly produced tool payloads.

use crate::SecretRedactor;
use serde_json::Value;

const MAX_PASSES: usize = 8;
const OMITTED: &str = "[Tool output omitted]";

/// The result of bounded, repeated redaction on a new text payload.
#[must_use]
pub struct FixedPointText {
    pub text: String,
    pub replacements: usize,
    pub omitted: bool,
}

/// Only for newly produced text. Redacting one span can expose a neighboring
/// span, so require a fixed point before returning the working copy.
pub fn redact_text_to_fixed_point(redactor: &SecretRedactor, text: &str) -> FixedPointText {
    let mut current = std::borrow::Cow::Borrowed(text);
    let mut replacements = 0;
    for pass in 0..=MAX_PASSES {
        if redactor.redaction_counts(&current).is_empty() {
            return FixedPointText {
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
    FixedPointText {
        text: omission_text(redactor),
        replacements,
        omitted: true,
    }
}

fn omission_text(redactor: &SecretRedactor) -> String {
    if redactor.redaction_counts(OMITTED).is_empty() {
        OMITTED.into()
    } else {
        String::new()
    }
}

/// Redact decoded keys and strings, not their escapes. Omit the entire value
/// if a fixed point cannot be reached or the serialized representation still
/// matches a rule (for example a known value spanning JSON syntax).
pub fn redact_json_to_fixed_point(redactor: &SecretRedactor, value: &mut Value) -> (usize, bool) {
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

/// Protect a decoded string before formatting it as a Rust Debug string.
/// An omission is a display notice, not a quoted string.
pub fn quote_redacted(redactor: &SecretRedactor, text: &str) -> FixedPointText {
    let mut safe = redact_text_to_fixed_point(redactor, text);
    if !safe.omitted {
        safe.text = format!("{:?}", safe.text);
    }
    safe
}

/// Protect decoded keys and strings before formatting the value as compact JSON.
/// On omission the text is a display notice, **not** a serialized JSON value.
pub fn json_redacted(redactor: &SecretRedactor, value: &Value) -> FixedPointText {
    let mut safe = value.clone();
    let (replacements, omitted) = redact_json_to_fixed_point(redactor, &mut safe);
    FixedPointText {
        text: if omitted {
            omission_text(redactor)
        } else {
            safe.to_string()
        },
        replacements,
        omitted,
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
        let safe = redact_text_to_fixed_point(&redactor, &text);
        assert!(!safe.omitted);
        assert_eq!(safe.replacements, 4);
        assert!(redactor.redaction_counts(&safe.text).is_empty());
        let again = redact_text_to_fixed_point(&redactor, &safe.text);
        assert_eq!(again.text, safe.text);
        assert_eq!(again.replacements, 0);
    }

    #[test]
    fn non_converging_marker_is_not_returned() {
        let known = ["REDACT", "ED"].concat();
        let redactor = SecretRedactor::with_known_values([known.clone()]);
        let safe = redact_text_to_fixed_point(&redactor, &known);
        assert!(safe.omitted);
        assert!(redactor.redaction_counts(&safe.text).is_empty());
    }

    #[test]
    fn json_redacts_adjacent_shapes_and_retains_colliding_key_entries() {
        let second = ["gh", "o_", &"b".repeat(36)].concat();
        let key_a = ["AK", "IA", &"A".repeat(16), &second].concat();
        let key_b = ["AK", "IA", &"B".repeat(16), &second].concat();
        let mut value = serde_json::json!({key_a: 1, key_b: 2});
        let redactor = SecretRedactor::with_known_values([]);
        assert_eq!(
            redact_json_to_fixed_point(&redactor, &mut value),
            (4, false)
        );
        let fields = value.as_object().unwrap();
        let marker = "[REDACTED:aws-access-key-id][REDACTED:github-token]";
        assert_eq!(fields.len(), 2);
        let mut entries = [
            fields[marker].as_u64().unwrap(),
            fields[&format!("{marker}_")].as_u64().unwrap(),
        ];
        entries.sort_unstable();
        assert_eq!(entries, [1, 2]);
        assert_eq!(
            redact_json_to_fixed_point(&redactor, &mut value),
            (0, false)
        );
    }

    #[test]
    fn json_omits_a_known_value_that_spans_serialized_syntax() {
        let known = ["left", r#"",""#, "right"].concat();
        let redactor = SecretRedactor::with_known_values([known]);
        let mut value = serde_json::json!(["left", "right"]);
        assert_eq!(redact_json_to_fixed_point(&redactor, &mut value), (0, true));
        assert_eq!(value, Value::Null);
    }
}
