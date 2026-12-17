//! A tool batch the Claude Code CLI itself rejected, as the run's history records it (ADR 0048,
//! "Calls outside the catalog").
//!
//! The Claude Agent SDK backend answers a batch of calls outside the host catalog once: the
//! response (recorded under [`providers::SDK_UNAVAILABLE_TOOL`]) and the CLI's own rejection of
//! each call are committed to the history as a pair, and only then is the one request that lets
//! the CLI continue sent. Whether a run's history ends in such a pair that has not been
//! continued is read from the history alone ([`pending`]): a run in that state is never sent
//! anywhere, summarised, switched to another member or restored for new input, because the
//! model-visible history would be replaced or answered by something that never saw the batch.

use providers::provider::claude_agent_sdk::HeldView;
use providers::{ContentBlock, Message, Role, SDK_UNAVAILABLE_TOOL, ToolResultContent};

/// The reason a run whose history ends in an SDK rejection that was not continued is refused.
pub(crate) const CONTINUATION_REFUSED: &str =
    "stopped while an SDK rejection was being continued; it cannot be continued";
/// The reason when the pair could not be confirmed saved: the CLI is not let go.
pub(crate) const NOT_SAVED: &str = "The SDK rejection is not confirmed saved; it is not released";
/// The reason when the answer to a release is not confirmed saved: only the terminal save can
/// commit it.
pub(crate) const RELEASE_NOT_SAVED: &str =
    "The answer after an SDK rejection is not confirmed saved; the run ends";
/// The reason when the provider does not hold the batch the runtime was told of.
pub(crate) const NOT_HELD: &str = "The run holds an SDK rejection that has not been released";
/// The reason when the response to a release repeats a tool-call ID.
pub(crate) const SDK_RELEASE_DUPLICATE_TOOL_ID: &str =
    "The response after an SDK rejection repeats a tool call ID; it is not run";

/// The reason when a response the SDK answered repeats a tool call ID the run already used:
/// the calls of such a response are not run and the response is not recorded.
pub(crate) const SDK_REUSED_TOOL_ID: &str =
    "The SDK response repeats a tool call ID the run already used; it is not run";

/// The start of the CLI's rejection text as the history stores it. The set only grows: a record
/// written under an older entry keeps being recognised.
pub(crate) const STORED_REJECTION_PREFIXES: &[&str] = &["<tool_use_error>"];

/// How much of a history is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extent {
    /// What a terminal or checkpoint save keeps: up to the last point with no open tool batch.
    Safe,
    /// The whole history (a saved record).
    Whole,
}

/// Whether `messages` end in a pair of the reserved name and the CLI's rejection of every call:
/// the last assistant message of the history has tool calls, all of the reserved name with
/// distinct IDs, and each ID's first result after it is an error that starts like the CLI's text.
pub(crate) fn pending(messages: &[Message], extent: Extent) -> bool {
    let end = match extent {
        Extent::Safe => crate::restore::safe_context_end(messages),
        Extent::Whole => messages.len(),
    };
    let messages = &messages[..end];
    let Some(at) = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant)
    else {
        return false;
    };
    let mut ids: Vec<&str> = Vec::new();
    for block in &messages[at].content {
        if let ContentBlock::ToolUse { id, name, .. } = block {
            if name != SDK_UNAVAILABLE_TOOL || ids.contains(&id.as_str()) {
                return false;
            }
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return false;
    }
    ids.iter().all(|id| {
        messages[at + 1..]
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } if tool_call_id == id => Some((content, *is_error)),
                _ => None,
            })
            .is_some_and(|(content, is_error)| {
                is_error
                    && content
                        .iter()
                        .find_map(|part| match part {
                            ToolResultContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .is_some_and(|text| {
                            STORED_REJECTION_PREFIXES
                                .iter()
                                .any(|prefix| text.starts_with(prefix))
                        })
            })
    })
}

/// Every tool call ID a history has used, as a call or as a result (the raw history, compacted
/// messages included).
pub(crate) fn used_ids(history: &[Message]) -> std::collections::HashSet<&str> {
    history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. }
            | ContentBlock::ToolResult {
                tool_call_id: id, ..
            } => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

/// What the response that the provider holds a rejection for must be: every tool call of the
/// reserved name, the held IDs in the held order, nothing else, object inputs, and IDs the
/// history has not used.
pub(crate) fn resolve(
    response: &Message,
    view: &HeldView,
    history: &[Message],
) -> Result<(), String> {
    let uses: Vec<(&str, &str, &serde_json::Value)> = response
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } => Some((id.as_str(), name.as_str(), input)),
            _ => None,
        })
        .collect();
    if uses.len() != view.calls.len()
        || uses
            .iter()
            .zip(&view.calls)
            .any(|((id, name, input), held)| {
                *id != held.call_id || *name != SDK_UNAVAILABLE_TOOL || !input.is_object()
            })
    {
        return Err(NOT_HELD.to_owned());
    }
    let used = used_ids(history);
    if view
        .calls
        .iter()
        .any(|held| used.contains(held.call_id.as_str()))
    {
        return Err(NOT_HELD.to_owned());
    }
    Ok(())
}

/// Nothing the history would have to rewrite or leave out goes in: the assistant message and
/// every result message are saved byte for byte (no credential redaction would change them), and
/// no call ID looks like a credential. A reason names a block index, never a text.
pub(crate) fn check_secrets(response: &Message, view: &HeldView) -> Result<(), String> {
    let redactor = secret_guard::SecretRedactor::from_env();
    for held in &view.calls {
        if redactor.detect(&held.call_id).is_some() {
            return Err(
                "The SDK rejection has a call ID that looks like a credential; it is not released"
                    .to_owned(),
            );
        }
    }
    let mut messages = vec![response.clone()];
    messages.extend(view.result_messages());
    for (index, message) in messages.iter().enumerate() {
        let mut normalized = message.clone();
        for block in &mut normalized.content {
            block.normalize_tool_input_for_replay();
        }
        let value = serde_json::to_value(&normalized)
            .map_err(|_| format!("The SDK rejection cannot be checked (message {index})"))?;
        match storage::run_context_redactions(&value) {
            Ok(0) => {}
            Ok(_) | Err(_) => {
                return Err(format!(
                    "The SDK rejection holds a credential in message {index}; it is not released"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod loop_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use providers::provider::claude_agent_sdk::{HeldCall, HeldTarget};
    use serde_json::json;

    const CLI_TEXT: &str =
        "<tool_use_error>Error: No such tool available: GetTask</tool_use_error>";

    fn text(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn calls(ids: &[&str], name: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: ids
                .iter()
                .map(|id| ContentBlock::ToolUse {
                    id: (*id).into(),
                    name: name.into(),
                    input: json!({}),
                })
                .collect(),
        }
    }

    fn result(id: &str, body: &str, is_error: bool) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: id.into(),
                content: vec![ToolResultContent::Text { text: body.into() }],
                is_error,
            }],
        }
    }

    fn pair(ids: &[&str]) -> Vec<Message> {
        let mut messages = vec![text(Role::User, "go"), calls(ids, SDK_UNAVAILABLE_TOOL)];
        messages.extend(ids.iter().map(|id| result(id, CLI_TEXT, true)));
        messages
    }

    fn view(ids: &[&str]) -> HeldView {
        HeldView {
            target: HeldTarget {
                profile: "claude".into(),
                model: "m".into(),
            },
            calls: ids
                .iter()
                .map(|id| HeldCall {
                    call_id: (*id).into(),
                    content: CLI_TEXT.into(),
                    is_error: true,
                })
                .collect(),
        }
    }

    #[test]
    fn a_history_that_ends_in_the_pair_is_pending() {
        for extent in [Extent::Safe, Extent::Whole] {
            assert!(pending(&pair(&["a"]), extent));
            assert!(pending(&pair(&["a", "b"]), extent));
        }
        // What a restore adds after the pair (an outcome notice) does not end it.
        let mut with_notice = pair(&["a"]);
        with_notice.push(text(Role::User, "[outcome notice]"));
        assert!(pending(&with_notice, Extent::Whole));
    }

    #[test]
    fn nothing_else_is_pending() {
        // A response after the pair, or a native unknown-tool result, a result of a real tool,
        // a name that is not the reserved one, a repeated ID, and an unanswered call.
        let mut continued = pair(&["a"]);
        continued.push(text(Role::Assistant, "done"));
        assert!(!pending(&continued, Extent::Whole));

        let mut native = pair(&["a"]);
        native[2] = result("a", "未知のツールが指定されました: x", true);
        assert!(!pending(&native, Extent::Whole));

        let mut not_error = pair(&["a"]);
        not_error[2] = result("a", CLI_TEXT, false);
        assert!(!pending(&not_error, Extent::Whole));

        let mut other_name = pair(&["a"]);
        other_name[1] = calls(&["a"], "read_file");
        assert!(!pending(&other_name, Extent::Whole));

        let mut repeated = pair(&["a", "a"]);
        repeated.truncate(3);
        assert!(!pending(&repeated, Extent::Whole));

        let unanswered = vec![text(Role::User, "go"), calls(&["a"], SDK_UNAVAILABLE_TOOL)];
        assert!(!pending(&unanswered, Extent::Whole));
        assert!(!pending(&[], Extent::Whole));
    }

    #[test]
    fn an_open_batch_at_the_tail_is_pending_only_when_it_is_read_whole() {
        // The assistant that follows the pair called a tool nobody answered: the safe prefix
        // leaves that batch out, so the pair is the end of it; the whole history ends in the
        // unanswered batch.
        let mut open = pair(&["a"]);
        open.push(calls(&["b"], "read_file"));
        assert!(pending(&open, Extent::Safe));
        assert!(!pending(&open, Extent::Whole));
    }

    #[test]
    fn a_result_only_counts_after_the_last_assistant() {
        // An earlier pair whose ID a later native call reuses is not the end of the history.
        let mut messages = pair(&["a"]);
        messages.push(text(Role::Assistant, "ok"));
        messages.push(calls(&["a"], SDK_UNAVAILABLE_TOOL));
        messages.push(result("a", "未知のツールが指定されました: x", true));
        assert!(!pending(&messages, Extent::Whole));
    }

    #[test]
    fn the_response_that_continues_a_held_batch_is_checked_against_it() {
        let response = |ids: &[&str]| calls(ids, SDK_UNAVAILABLE_TOOL);
        assert_eq!(
            resolve(&response(&["a", "b"]), &view(&["a", "b"]), &[]),
            Ok(())
        );
        // Wrong order, a call more or less, another name, an ID the history already used.
        assert!(resolve(&response(&["b", "a"]), &view(&["a", "b"]), &[]).is_err());
        assert!(resolve(&response(&["a"]), &view(&["a", "b"]), &[]).is_err());
        assert!(resolve(&response(&["a", "b", "c"]), &view(&["a", "b"]), &[]).is_err());
        assert!(
            resolve(&calls(&["a"], "read_file"), &view(&["a"]), &[]).is_err(),
            "a call that is not of the reserved name"
        );
        assert!(resolve(&response(&["a"]), &view(&["a"]), &pair(&["a"])).is_err());
        let mut scalar = response(&["a"]);
        scalar.content = vec![ContentBlock::ToolUse {
            id: "a".into(),
            name: SDK_UNAVAILABLE_TOOL.into(),
            input: json!("x"),
        }];
        assert!(resolve(&scalar, &view(&["a"]), &[]).is_err());
    }

    // Given: a history of calls, results and a text
    // When: its used IDs are collected
    // Then: the IDs of both the calls and the results are in, nothing else is, and a held batch
    //       whose ID the history used is refused as before
    #[test]
    fn the_ids_a_history_used_are_those_of_its_calls_and_results() {
        let mut history = vec![text(Role::User, "go"), calls(&["a"], "read_file")];
        history.push(result("a", "r", false));
        history.push(result("orphan", "r", false));
        assert_eq!(
            used_ids(&history),
            ["a", "orphan"]
                .into_iter()
                .collect::<std::collections::HashSet<_>>()
        );
        assert!(used_ids(&[text(Role::User, "a")]).is_empty());
        assert!(
            resolve(
                &calls(&["orphan"], SDK_UNAVAILABLE_TOOL),
                &view(&["orphan"]),
                &history
            )
            .is_err()
        );
        assert!(
            resolve(
                &calls(&["new"], SDK_UNAVAILABLE_TOOL),
                &view(&["new"]),
                &history
            )
            .is_ok()
        );
    }

    #[test]
    fn a_credential_in_the_response_or_the_results_is_never_released() {
        let key = format!("sk-{}", "Ab3dE5gH7jK9mN1pQ3sT5vX7zB9dF1hJ");
        let clean = calls(&["a"], SDK_UNAVAILABLE_TOOL);
        assert_eq!(check_secrets(&clean, &view(&["a"])), Ok(()));

        let mut in_input = clean.clone();
        in_input.content = vec![ContentBlock::ToolUse {
            id: "a".into(),
            name: SDK_UNAVAILABLE_TOOL.into(),
            input: json!({"id": key}),
        }];
        let in_text = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: format!("the key is {key}"),
                },
                ContentBlock::ToolUse {
                    id: "a".into(),
                    name: SDK_UNAVAILABLE_TOOL.into(),
                    input: json!({}),
                },
            ],
        };
        let mut in_result = view(&["a"]);
        in_result.calls[0].content = format!("<tool_use_error>{key}</tool_use_error>");
        let mut in_id = view(&[&key]);
        in_id.calls[0].content = CLI_TEXT.into();
        for (response, held) in [
            (in_input, view(&["a"])),
            (in_text, view(&["a"])),
            (clean.clone(), in_result),
            (calls(&[&key], SDK_UNAVAILABLE_TOOL), in_id),
        ] {
            let reason = check_secrets(&response, &held).unwrap_err();
            assert!(!reason.contains(&key), "{reason}");
        }
    }
}
