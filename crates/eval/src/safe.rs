//! Protection for text and values the evaluator shows to an agent.
//!
//! A credential is only recognised in the form it was written in. Once the
//! host has cut, quoted or serialized the text, an escape or a cut can hide it,
//! so every producer of a result protects the decoded value first. The records
//! and files the text is read from are never changed.

use secret_guard::{SecretRedactor, json_redacted, quote_redacted, redact_text_to_fixed_point};
use serde_json::Value;
use tools::ToolResult;

/// `text` with every credential masked; a text that cannot be made safe is
/// replaced by a notice.
pub(crate) fn text(text: &str) -> String {
    redact_text_to_fixed_point(&SecretRedactor::from_env(), text).text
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

/// The start of a file that was cut after its end: a credential begun before
/// the cut is masked too.
pub(crate) fn head(text: &str, cut_at_end: bool) -> String {
    let redactor = SecretRedactor::from_env();
    let safe = redact_text_to_fixed_point(&redactor, text).text;
    if cut_at_end {
        redactor.redact_streaming(&safe).text
    } else {
        safe
    }
}

/// The end of a file whose start was cut off. A credential may have begun
/// before the cut, so the first `max_credential_len` bytes only serve as
/// context and are never shown.
pub(crate) fn tail(text: &str, cut_at_start: bool) -> String {
    let redactor = SecretRedactor::from_env();
    let shown = if cut_at_start {
        redactor
            .redact_streaming_after(text, redactor.max_credential_len())
            .text
    } else {
        text.to_owned()
    };
    redact_text_to_fixed_point(&redactor, &shown).text
}
