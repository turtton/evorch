//! A saved reasoning block carries an optional replay marker. Only an absent key means a record
//! saved before the marker existed: every other form that is not a well-formed marker fails the
//! one run that holds it, visibly, and never a valid run beside it.
use crate::support;

use event_bus::EventBus;
use providers::FinishReason;
use runtime::{AgentRuntime, Role, RunConfig, RunRestoreFailure, RunStore, RuntimeError};
use serde_json::{Value, json};
use std::sync::Arc;
use storage::{Storage, StorageConfig};
use support::{ScriptedModel, reasoning_response, text_response};
use tools::ToolExecutor;

const MODEL: &str = "deepseek-v4-pro";

fn runtime(model: Arc<ScriptedModel>, config: &StorageConfig, storage: &Storage) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(128));
    AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_run_store(RunStore::open(config, storage.handle()).unwrap())
}

fn marker() -> Value {
    json!({"model": MODEL, "decision": "preserve"})
}

/// `None` removes the key from the saved block; the others replace its value.
fn cases() -> Vec<(&'static str, Option<Value>, bool)> {
    vec![
        ("a well-formed marker", Some(marker()), true),
        ("no key", None, true),
        ("null", Some(Value::Null), false),
        ("a bare string", Some(json!("bogus")), false),
        ("the array form", Some(json!([MODEL, "preserve"])), false),
        (
            "an enum map as the decision",
            Some(json!({"model": MODEL, "decision": {"preserve": null}})),
            false,
        ),
        (
            "an unknown decision",
            Some(json!({"model": MODEL, "decision": "keep"})),
            false,
        ),
        ("no model", Some(json!({"decision": "preserve"})), false),
        ("no decision", Some(json!({"model": MODEL})), false),
        (
            "an extra key",
            Some(json!({"model": MODEL, "decision": "preserve", "extra": 1})),
            false,
        ),
        (
            "a numeric model",
            Some(json!({"model": 7, "decision": "preserve"})),
            false,
        ),
    ]
}

fn set_marker(messages_json: &str, replay: &Option<Value>) -> String {
    let mut messages: Vec<Value> = serde_json::from_str(messages_json).unwrap();
    let block = messages
        .iter_mut()
        .filter(|message| message["role"] == "assistant")
        .flat_map(|message| message["content"].as_array_mut().unwrap())
        .find(|block| block["type"] == "reasoning")
        .expect("the saved run holds a reasoning block");
    match replay {
        Some(value) => block["replay"] = value.clone(),
        None => {
            block.as_object_mut().unwrap().remove("replay");
        }
    }
    serde_json::to_string(&messages).unwrap()
}

// K1. Given: two chats saved in one store, each holding a reasoning block, where the saved
// marker of one of them is rewritten to each form below
// When: both chats are continued
// Then: a well-formed marker and a missing key restore, and the continuation's first request is
// the saved history as it was; every other form fails that chat with `CorruptContext` naming
// its run; the other chat continues a turn regardless.
#[tokio::test]
async fn a_malformed_replay_marker_fails_only_the_run_that_holds_it() {
    for (name, replay, restores) in cases() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("chat.sqlite3"),
            ..StorageConfig::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let database = storage::Database::open(&config).unwrap();
        let answer = reasoning_response("thought", "answer", FinishReason::Stop);
        let model = Arc::new(ScriptedModel::new([
            Ok(answer.clone()),
            Ok(answer.clone()),
            Ok(text_response("next answer", FinishReason::Stop)),
            Ok(text_response("next answer", FinishReason::Stop)),
        ]));
        let runtime = runtime(model.clone(), &config, &storage);
        let mut runs = Vec::new();
        for thread in ["good", "bad"] {
            let run = runtime.delegate_background(
                Role::Worker,
                format!("turn-{thread}"),
                RunConfig {
                    name: Some(format!("chat:Worker:{thread}")),
                    ..RunConfig::default()
                },
            );
            runtime.wait(run).await.unwrap();
            runs.push(run);
        }
        let bad = runs[1];
        let mut record = database.run_context(&bad.to_string()).unwrap().unwrap();
        record.messages_json = set_marker(&record.messages_json, &replay);
        storage.handle().upsert_run_context(&record).unwrap();

        let result =
            runtime.delegate_chat("bad", Role::Worker, "followup".into(), RunConfig::default());
        if restores {
            let continued = result.unwrap_or_else(|error| panic!("{name}: {error:?}"));
            runtime.wait(continued).await.unwrap();
            let observed = model.observed().await;
            let blocks = serde_json::to_value(&observed[2][1].content).unwrap();
            let mut expected = json!({"type": "reasoning", "text": "thought"});
            if let Some(replay) = &replay {
                expected["replay"] = replay.clone();
            }
            assert_eq!(blocks[0], expected, "{name}");
        } else {
            let Err(RuntimeError::RunRestoreFailed {
                run_id,
                reason: RunRestoreFailure::CorruptContext(_),
            }) = result
            else {
                panic!("{name}: {result:?}");
            };
            assert_eq!(run_id, bad.to_string(), "{name}");
        }

        let good = runtime
            .delegate_chat(
                "good",
                Role::Worker,
                "followup".into(),
                RunConfig::default(),
            )
            .unwrap_or_else(|error| panic!("{name}: the other chat must continue: {error:?}"));
        runtime.wait(good).await.unwrap();
    }
}
