//! `CommittedMessage::submission_id`: what a user row says about the submission it came from.
mod common;

use common::*;
use workbench_protocol::ids::SubmissionId;
use workbench_protocol::validation::ValidationError;
use workbench_protocol::views::{CommittedMessage, MessageContent, MessageRole};

fn row(role: MessageRole, submission: Option<&str>) -> CommittedMessage {
    CommittedMessage {
        role,
        submission_id: submission.map(|id| SubmissionId::new(id).unwrap()),
        ..message(MessageContent::Inline {
            text: "hello".into(),
        })
    }
}

#[test]
fn a_submission_row_round_trips() {
    let sent = row(MessageRole::User, Some("submission-1"));
    sent.validate().unwrap();
    let wire = serde_json::to_value(&sent).unwrap();
    assert_eq!(wire["submission_id"], "submission-1");
    assert_eq!(
        serde_json::from_value::<CommittedMessage>(wire).unwrap(),
        sent
    );
}

// The version 70 keys of a plain row are all that is written without a submission, and JSON written
// without the key reads as none. The field is what made the version bump necessary: a peer that
// does not know a key refuses the row, as the last assertion shows for an unknown one.
#[test]
fn a_row_without_a_submission_keeps_the_earlier_encoding() {
    let plain = row(MessageRole::User, None);
    let wire = serde_json::to_value(&plain).unwrap();
    let mut keys: Vec<_> = wire.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["content", "index", "role", "run", "thread"]);
    let back: CommittedMessage = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(back.submission_id, None);
    assert_eq!(back, plain);

    let mut unknown = wire;
    unknown["submitted_as"] = "submission-1".into();
    assert!(serde_json::from_value::<CommittedMessage>(unknown).is_err());
}

#[test]
fn only_a_user_row_is_a_submission() {
    for role in [
        MessageRole::Assistant,
        MessageRole::Reasoning,
        MessageRole::Notice,
        MessageRole::Error,
        MessageRole::TurnBoundary,
    ] {
        assert!(
            matches!(
                row(role, Some("submission-1")).validate(),
                Err(ValidationError::Inconsistent {
                    field: "submission_id",
                    ..
                })
            ),
            "{role:?}"
        );
    }
}
