//! Fail-closed boundaries for model-authored tool inputs. No payload is modified.
use providers::{ContentBlock, Message};
use secret_guard::SecretRedactor;
use serde_json::Value;

use crate::RuntimeError;

#[derive(Clone, Copy)]
pub(super) enum Boundary {
    Request,
    Compaction,
}

pub(super) fn check_response(message: &Message) -> Result<(), RuntimeError> {
    check_blocks(&SecretRedactor::from_env(), message, |block| {
        (
            format!("Response block {block}"),
            "Stopped without executing this batch or sending its arguments to the provider.",
        )
    })
}

pub(super) fn check_messages<'a>(
    messages: impl IntoIterator<Item = (usize, &'a Message)>,
    boundary: Boundary,
) -> Result<(), RuntimeError> {
    let redactor = SecretRedactor::from_env();
    for (index, message) in messages {
        check_blocks(&redactor, message, |block| {
            let location = format!("messages[{index}].content[{block}]");
            match boundary {
                Boundary::Request => (
                    format!("Request {location}"),
                    "Stopped without sending this request.",
                ),
                Boundary::Compaction => (
                    format!("Compaction {location}"),
                    "Stopped without sending or replacing this compaction input.",
                ),
            }
        })?;
    }
    Ok(())
}

fn tool_input(block: &ContentBlock) -> Option<(Option<&str>, &Value)> {
    match block {
        ContentBlock::ToolUse { name, input, .. } => Some((Some(name), input)),
        ContentBlock::Anthropic { block, .. }
            if block.get("type").and_then(Value::as_str) == Some("tool_use") =>
        {
            Some((
                block.get("name").and_then(Value::as_str),
                block.get("input")?,
            ))
        }
        _ => None,
    }
}

fn check_blocks(
    redactor: &SecretRedactor,
    message: &Message,
    describe: impl Fn(usize) -> (String, &'static str),
) -> Result<(), RuntimeError> {
    for (index, block) in message.content.iter().enumerate() {
        let Some((name, input)) = tool_input(block) else {
            continue;
        };
        let Some(finding) = storage::scan_tool_input(input, redactor).into_iter().next() else {
            continue;
        };
        let (location, stop) = describe(index);
        // Tool names are optional diagnostics; block numbers suffice if a name
        // cannot be displayed safely. Call IDs are never needed here.
        let name = name
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= 64
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
                    && redactor.detect(name).is_none()
            })
            .map_or_else(String::new, |name| format!(" ({name})"));
        let mut displayed = String::new();
        for c in finding.path.chars() {
            // Keep the JSON path delimiters; escape additional invisible
            // characters (e.g. bidirectional controls) without cutting an escape.
            let previous_len = displayed.len();
            if matches!(c, '\\' | '"' | '\'') {
                displayed.push(c);
            } else {
                displayed.extend(c.escape_debug());
            }
            if displayed.len() > 160 {
                displayed.truncate(previous_len);
                displayed.push('…');
                break;
            }
        }
        return Err(RuntimeError::ToolInputSecretDetected {
            reason: format!(
                "{location}{name}: detected {} at {displayed}. {stop} For PEM-shaped fixtures, generate them at test runtime or reference an existing fixture.",
                finding.rule,
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_pem() -> String {
    let label = ["PRIVATE", "KEY"].join(" ");
    format!(
        "-----{} {label}-----\n{}\n-----{} {label}-----",
        "BEGIN", "dummy-test-body", "END"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use secret_guard::SecretRule;
    use serde_json::json;

    #[test]
    fn tool_input_secret_scan_reports_paths_without_payload() {
        let known = ["test", "configured", "value"].join("-");
        let pem = test_pem();
        let redactor = SecretRedactor::with_known_values([known.clone()]);
        let input = json!({
            (known.clone()): false,
            "fixture": [{"signature": &pem}],
        });
        let findings = storage::scan_tool_input(&input, &redactor);
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().any(|finding| {
            finding.rule == SecretRule::KnownCredentialValue
                && finding.path.ends_with(" (key)")
                && !finding.path.contains(&known)
                && finding.count == 1
        }));
        assert!(findings.iter().any(|finding| {
            finding.rule == SecretRule::ApiKeyShape("private-key-block")
                && finding.path == r#"input["fixture"][0]["signature"]"#
                && finding.count == 1
        }));
        for root in [json!(&pem), json!([&pem])] {
            assert_eq!(storage::scan_tool_input(&root, &redactor).len(), 1);
        }
        assert!(storage::scan_tool_input(&json!(17), &redactor).is_empty());
    }

    #[test]
    fn tool_input_secret_diagnostics_bound_untrusted_identifiers_and_keep_remediation() {
        let pem = test_pem();
        let message = Message {
            role: providers::Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: pem.clone(),
                name: pem.clone(),
                input: json!({("\u{202e}".to_owned() + &"long".repeat(600)): &pem}),
            }],
        };
        let reason = check_response(&message).unwrap_err().to_string();
        assert!(reason.contains("Response block 0: detected private-key-block at input["));
        assert!(reason.contains(r"\u{202e}"));
        assert!(reason.contains("generate them at test runtime or reference an existing fixture"));
        assert!(!reason.contains(&pem) && !reason.contains("dummy-test-body"));
        assert!(reason.len() < 512);
    }
}
