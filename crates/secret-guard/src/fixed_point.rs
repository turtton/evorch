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

#[cfg(test)]
mod projection_tests;

/// Protect an already selected display window using contiguous, already read
/// text on either side. Each side supplies up to the maximum credential
/// length plus one adjacent character for boundary detection. If the left cut
/// splits a backslash run, preserve its parity only if its start is visible
/// within the supplied context. Use [`project_window_with_origin`] if the
/// first byte of the left context is known to be the start of the input.
///
/// The result keeps only the interval shared by the fixed points of the
/// window, the window with right context, and the window with both contexts.
/// It never copies context into the display. Without contextual removal the
/// count is the window's own replacement count; if context removes any of the
/// window's fixed point, the count is at least one (even if no marker survives).
/// A fixed-point omission takes precedence over projection.
pub fn project_window(
    redactor: &SecretRedactor,
    left: &str,
    display: &str,
    right: &str,
) -> FixedPointText {
    match bounded_context(left, right, redactor.max_credential_len()) {
        Some((left, right)) => project_bounded_window(left, display, right, redactor),
        None => omit_window(redactor),
    }
}

/// As [`project_window`], but a physical left cut may have lost the start of
/// an initial backslash run. Such a window is always omitted rather than
/// inferring whether the missing origin would change its safe display.
/// Set `starts_at_origin` only when no input precedes `left`.
pub fn project_window_with_origin(
    redactor: &SecretRedactor,
    left: &str,
    display: &str,
    right: &str,
    starts_at_origin: bool,
) -> FixedPointText {
    let original_left = left;
    let max = redactor.max_credential_len();
    let (left, right) = match bounded_context(left, right, max) {
        Some(context) => context,
        None if starts_at_origin => {
            // The run reaches the first retained byte, which is its known start.
            let (_, end) = context_edges(left, right, max);
            (left, &right[..end])
        }
        None => return omit_window(redactor),
    };
    let unknown_initial_run = !starts_at_origin
        && original_left[..original_left.len() - left.len()]
            .bytes()
            .all(|byte| byte == b'\\')
        && (left.starts_with('\\') || (left.is_empty() && display.starts_with('\\')));
    if unknown_initial_run {
        return omit_window(redactor);
    }
    project_bounded_window(left, display, right, redactor)
}

fn omit_window(redactor: &SecretRedactor) -> FixedPointText {
    FixedPointText {
        text: omission_text(redactor),
        replacements: 0,
        omitted: true,
    }
}

fn project_bounded_window(
    left: &str,
    display: &str,
    right: &str,
    redactor: &SecretRedactor,
) -> FixedPointText {
    if left.is_empty() && right.is_empty() {
        return redact_text_to_fixed_point(redactor, display);
    }

    let mut input = String::with_capacity(left.len() + display.len() + right.len());
    input.push_str(left);
    input.push_str(display);
    input.push_str(right);
    let full = redact_text_to_fixed_point(redactor, &input);
    if full.omitted {
        return full;
    }
    if full.replacements == 0 {
        return FixedPointText {
            text: display.to_owned(),
            ..full
        };
    }

    let mut window = redact_text_to_fixed_point(redactor, display);
    if window.omitted {
        return window;
    }
    let right_only;
    let middle = if right.is_empty() {
        &window
    } else if left.is_empty() {
        &full
    } else {
        right_only = redact_text_to_fixed_point(redactor, &input[left.len()..]);
        if right_only.omitted {
            return right_only;
        }
        &right_only
    };
    let range = projected_interval(&window.text, &middle.text, &full.text);
    if range.len() < window.text.len() {
        window.replacements = window.replacements.max(1);
        window.text.truncate(range.end);
        window.text.drain(..range.start);
    }
    window
}

fn context_edges(left: &str, right: &str, max: usize) -> (usize, usize) {
    let left_edge = left.ceil_char_boundary(left.len().saturating_sub(max));
    let adjacent = left[..left_edge]
        .chars()
        .next_back()
        .map_or(0, char::len_utf8);
    let right_edge = right.floor_char_boundary(max);
    let next = right[right_edge..].chars().next().map_or(0, char::len_utf8);
    (left_edge - adjacent, right_edge + next)
}

/// Returns `None` when the left cut splits a run extending to the start of `left`.
fn bounded_context<'a>(left: &'a str, right: &'a str, max: usize) -> Option<(&'a str, &'a str)> {
    let (mut start, end) = context_edges(left, right, max);
    let bytes = left.as_bytes();
    if start > 0 && bytes[start - 1] == b'\\' && bytes[start] == b'\\' {
        start = bytes[..start].iter().rposition(|&byte| byte != b'\\')? + 1;
    }
    Some((&left[start..], &right[..end]))
}

fn projected_interval(window: &str, middle: &str, full: &str) -> std::ops::Range<usize> {
    let prefix = window
        .bytes()
        .zip(middle.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = middle
        .bytes()
        .rev()
        .zip(full.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let start = middle.ceil_char_boundary(middle.len() - suffix);
    let end = middle.floor_char_boundary(prefix);
    if start < end { start..end } else { 0..0 }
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
