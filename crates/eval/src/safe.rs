//! Protection for text and values the evaluator shows to an agent.
//!
//! A credential is only recognised in the form it was written in. Once the
//! host has cut, quoted or serialized the text, an escape or a cut can hide it,
//! so every producer of a result protects the decoded value first. The records
//! and files the text is read from are never changed.

use secret_guard::{
    SecretRedactor, json_redacted, project_window_with_origin, quote_redacted,
    redact_text_to_fixed_point,
};
use serde_json::Value;
use tools::ToolResult;

/// `text` with every credential masked; a text that cannot be made safe is
/// replaced by a notice.
pub(crate) fn text(text: &str) -> String {
    redact_text_to_fixed_point(&SecretRedactor::from_env(), text).text
}

/// `text` protected, or `None` when nothing of it can be shown safely.
pub(crate) fn text_checked(text: &str) -> Option<String> {
    let protected = redact_text_to_fixed_point(&SecretRedactor::from_env(), text);
    (!protected.omitted).then_some(protected.text)
}

/// Protect the old trimmed tail without changing how the caller decoded it.
pub(crate) fn trimmed_tail_with_origin(text: &str, chars: usize, starts_at_origin: bool) -> String {
    fn tail_start(text: &str, chars: usize) -> usize {
        text.char_indices()
            .rev()
            .nth(chars)
            .map_or(0, |(index, ch)| index + ch.len_utf8())
    }
    let leading_trimmed = text.trim_start();
    let trimmed = leading_trimmed.trim_end();
    if trimmed.is_empty() {
        return String::new();
    }
    let trim_start = text.len() - leading_trimmed.len();
    let end = trim_start + trimmed.len();
    let start = trim_start + tail_start(trimmed, chars);
    let safe = project_window_with_origin(
        &SecretRedactor::from_env(),
        &text[..start],
        &text[start..end],
        &text[end..],
        starts_at_origin,
    )
    .text;
    match tail_start(&safe, chars) {
        0 => safe,
        start => safe[start..].to_owned(),
    }
}

/// `text` protected, then quoted as a Rust debug string.
pub(crate) fn quoted(text: &str) -> String {
    quote_redacted(&SecretRedactor::from_env(), text).text
}

/// The compact JSON of `value`, protected by its decoded keys and strings.
pub(crate) fn json(value: &Value) -> String {
    json_redacted(&SecretRedactor::from_env(), value).text
}

/// A success whose body is the protected JSON of `value`.
pub(crate) fn success(value: &Value) -> ToolResult {
    let safe = json_redacted(&SecretRedactor::from_env(), value);
    let mut result = ToolResult::success(safe.text);
    result.note_agent_redactions(safe.replacements > 0 || safe.omitted);
    result
}

/// A serializable value as JSON with its decoded keys and strings protected.
pub(crate) fn value(item: &impl serde::Serialize) -> Value {
    let mut value = serde_json::to_value(item).unwrap_or_default();
    secret_guard::redact_json_to_fixed_point(&SecretRedactor::from_env(), &mut value);
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_structured_result_keeps_a_label_after_an_escape_for_a_letter() {
        let suffix = ["gh", "p_", &"E".repeat(36)].concat();
        let input = serde_json::json!({"label": format!(r"\u0042{suffix}")});
        let result = success(&input);
        let expected = format!(r#"{{"label":"\\u0042{suffix}"}}"#);
        assert!(result.content == expected);
        assert!(!result.has_agent_redactions() && !result.agent_body_omitted());
    }
}
