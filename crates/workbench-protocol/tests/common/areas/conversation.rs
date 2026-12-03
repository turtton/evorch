//! Samples of the operations the `conversation` area adds beyond those in the parent module.
use super::AreaSamples;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use workbench_protocol::{
    commands::Command,
    events::UiEvent,
    queries::{Query, QueryReply},
};

fn de<T: DeserializeOwned>(wire: Value) -> T {
    serde_json::from_value(wire).unwrap()
}

pub fn samples() -> AreaSamples {
    let revision = "a".repeat(64);
    let review = json!({"thread": "setup-1", "prepare_id": "proposal-1", "provider": "local", "revision": revision});
    AreaSamples {
        name: "conversation",
        commands: vec![de::<Command>(json!({"type": "conversation", "payload": {
            "type": "start_setup", "payload": { "thread": "setup-1", "submission_id": "sub-setup",
                "expected_revision": revision, "provider": "local", "model": "local-chat", "summary_ref": "diagnosis-1" }}}))],
        queries: vec![
            de::<Query>(
                json!({"type": "conversation", "payload": { "type": "get_setup_availability", "payload": {} }}),
            ),
            de::<Query>(
                json!({"type": "conversation", "payload": { "type": "get_setup_review", "payload": { "thread": "setup-1" } }}),
            ),
            de::<Query>(json!({"type": "conversation", "payload": {
                "type": "get_input_draft", "payload": {
                    "thread": "thread-1", "submission_id": "sub-a"}}})),
        ],
        ui_events: vec![de::<UiEvent>(json!({"type": "conversation", "payload": {
            "type": "setup_review_ready", "payload": {"review": review}
        }}))],
        query_replies: vec![
            de::<QueryReply>(json!({"type": "conversation", "payload": {
                "type": "setup_availability", "payload": {"started_without_providers": true}
            }})),
            de::<QueryReply>(json!({"type": "conversation", "payload": {
                "type": "setup_review", "payload": {"review": review}
            }})),
            de::<QueryReply>(json!({"type": "conversation", "payload": {
                "type": "input_draft", "payload": {
                    "thread": "thread-1", "submission_id": "sub-a", "run": "run-1",
                    "state": "dropped", "text": "look at these", "image_count": 2,
                    "attachment_count": 3}}})),
        ],
    }
}
