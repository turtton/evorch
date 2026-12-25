//! The record that lets a run whose reasoning effort was refused before anything of the run
//! was ever sent to its Claude Agent SDK session continue in place (ADR 0048).
//!
//! It is written into the snapshot of the Error end the refusal made, by the run's own loop,
//! only when the run's SDK session was never written to and the history holds nothing but the
//! user's inputs. The continuation gate (`runtime::child_renewal`) trusts it only after reading
//! the saved history again, and the admission of the continuation removes it from the saved
//! descriptor before anything else can use it (`runtime::chat_restore`).

use providers::{ContentBlock, Message, Role};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

const VERSION: u32 = 1;

/// What the Error snapshot of a run refused before its first SDK send says about the history it
/// was written with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SdkUnsentFirst {
    pub v: u32,
    pub run_id: String,
    /// Messages of the saved history, System excluded.
    pub messages: usize,
    /// Digest of those messages as the snapshot serializes them.
    pub digest: String,
}

/// The history the record is about: every message but the System ones.
fn user_history(messages: &[Message]) -> Vec<&Message> {
    messages
        .iter()
        .filter(|message| message.role != Role::System)
        .collect()
}

fn digest_of(history: &[&Message]) -> Option<String> {
    let bytes = serde_json::to_vec(history).ok()?;
    Some(format!("{:x}", Sha256::digest(bytes)))
}

/// A history in which nothing was ever answered: no assistant message and no tool result.
pub(crate) fn holds_no_answer(messages: &[Message]) -> bool {
    !messages.iter().any(|message| {
        message.role == Role::Assistant
            || message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    })
}

impl SdkUnsentFirst {
    /// The record of `run_id`'s saved history `messages`.
    pub(crate) fn of(run_id: &str, messages: &[Message]) -> Option<Self> {
        let history = user_history(messages);
        Some(Self {
            v: VERSION,
            run_id: run_id.to_owned(),
            messages: history.len(),
            digest: digest_of(&history)?,
        })
    }

    /// Whether this record is the one of `run_id`'s saved history `messages`.
    pub(crate) fn matches(&self, run_id: &str, messages: &[Message]) -> bool {
        let history = user_history(messages);
        self.v == VERSION
            && self.run_id == run_id
            && self.messages == history.len()
            && digest_of(&history).is_some_and(|digest| digest == self.digest)
    }
}

/// Lenient `serde` decoding for the descriptor field: a record this build cannot read restores
/// as none (the run is then refused as any run whose first SDK request is unproven), and the
/// restore of the conversation it sits beside is never stopped by it.
pub(crate) fn deserialize_lenient<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<SdkUnsentFirst>, D::Error> {
    let value = serde_json::Value::deserialize(input)?;
    if value.is_null() {
        return Ok(None);
    }
    match serde_json::from_value(value) {
        Ok(record) => Ok(Some(record)),
        Err(error) => {
            tracing::warn!(%error, "the saved record of a refused first SDK request is unreadable and is ignored");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    // Given: a history of a system message and a user input
    // When: a record is made of it
    // Then: it matches that history and no other run, count or content, and ignores System
    #[test]
    fn a_record_matches_only_the_history_it_was_made_of() {
        let history = vec![message(Role::System, "s"), message(Role::User, "hello")];
        let record = SdkUnsentFirst::of("run-1", &history).unwrap();
        assert_eq!(record.messages, 1);
        assert!(record.matches("run-1", &history));
        assert!(record.matches("run-1", &[message(Role::User, "hello")]));
        assert!(!record.matches("run-2", &history));
        assert!(!record.matches("run-1", &[message(Role::User, "hello!")]));
        let mut longer = history.clone();
        longer.push(message(Role::User, "more"));
        assert!(!record.matches("run-1", &longer));
        let mut other = record.clone();
        other.v = 2;
        assert!(!other.matches("run-1", &history));
    }

    // Given: histories with and without an answer
    // When: they are looked at
    // Then: only an assistant message or a tool result is an answer
    #[test]
    fn only_an_assistant_message_or_a_tool_result_is_an_answer() {
        assert!(holds_no_answer(&[message(Role::User, "a")]));
        assert!(!holds_no_answer(&[
            message(Role::User, "a"),
            message(Role::Assistant, "b")
        ]));
    }

    // Given: damaged or unknown-shaped values of the field
    // When: they are decoded
    // Then: they read as none, never as an error
    #[test]
    fn a_damaged_record_reads_as_none() {
        #[derive(Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "deserialize_lenient")]
            record: Option<SdkUnsentFirst>,
        }
        for text in [
            r#"{"record": 1}"#,
            r#"{"record": {"v": 1}}"#,
            r#"{"record": {"v":1,"run_id":"r","messages":1,"digest":"d","x":1}}"#,
            r#"{"record": null}"#,
            "{}",
        ] {
            let holder: Holder = serde_json::from_str(text).unwrap();
            assert!(holder.record.is_none(), "{text}");
        }
        let holder: Holder =
            serde_json::from_str(r#"{"record": {"v":1,"run_id":"r","messages":1,"digest":"d"}}"#)
                .unwrap();
        assert!(holder.record.is_some());
    }
}
