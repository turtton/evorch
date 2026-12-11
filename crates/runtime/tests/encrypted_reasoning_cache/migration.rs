//! Migration scenarios (E1-E4) for a Codex run that was started before Sign in with ChatGPT:
//! its history survives byte for byte, its completed tool batches never run again, its cache key
//! never changes, and a compaction blob is replayed only where it was produced.

use event_bus::{AgentRunPhase, CompactionEvent, Event, EventKind, ToolEvent};
use mock_openai::codex_auth::FAR_FUTURE_EXP;
use mock_openai::{ReasoningItem, ScriptedResponse};
use std::sync::Arc;

use runtime::{RunConfig, RunId};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use serde_json::Value;
use tools::{Permissions, Tool, ToolError, ToolResult};

use super::super::{
    Route, assert_cache_chain, assert_sealed, exchanges, input, is_call, read_after, reasoning,
    text_after,
};
use super::{Live, MODEL_A, Options, compaction_blob, ordinary, sign_in};
use crate::CODEX_ACCOUNT;
use crate::through_phase;

const BLOB: &str = "blob-with-an-origin";

fn compacted(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::Compaction(CompactionEvent::Compacted { .. })
            )
        })
        .count()
}

fn tool_starts(events: &[Event], call: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(&event.kind, EventKind::Tool(ToolEvent::ToolStarted { call_id, .. }) if call_id == call)
        })
        .count()
}

fn cache_keys(bodies: &[Value]) -> Vec<String> {
    bodies
        .iter()
        .map(|body| {
            body["prompt_cache_key"]
                .as_str()
                .expect("a cache key")
                .to_owned()
        })
        .collect()
}

/// A worker that completed one tool round and an answer (reasoning R1/R2), then compacted
/// officially into [`BLOB`]; its follow-up script is R3 (tool call) and R4 (answer) after the boundary, then R5 (answer) for the next turn.
async fn compacted_worker(persist: bool) -> (Live, RunId, Vec<Event>, Vec<ReasoningItem>) {
    let items: Vec<_> = (1..=5).map(|n| reasoning(&format!("rs_{n}"))).collect();
    let mut live = Live::with(
        vec![
            read_after(MODEL_A, 0, &items[0]),
            text_after(MODEL_A, "first answer", &items[1]),
            ScriptedResponse::compaction("compaction", MODEL_A, BLOB),
            read_after(MODEL_A, 3, &items[2]),
            text_after(MODEL_A, "second answer", &items[3]),
            text_after(MODEL_A, "third answer", &items[4]),
        ],
        FAR_FUTURE_EXP,
        persist,
        Options::default(),
    );
    let run = live.worker("Read with reasoning");
    let mut events = Vec::new();
    live.turn(run, &mut events, None).await;
    live.runtime.compact(run).unwrap();
    live.turn(run, &mut events, Some("Continue after this boundary"))
        .await;
    assert_eq!(compacted(&events), 1);
    (live, run, events, items)
}

/// A copy of the live store as a crash would leave it, with `edit` applied to the messages and
/// checkpoints of the run (the history a release before this migration saved).
fn crash_copy(live: &Live, run: RunId, edit: impl Fn(&mut Value)) -> storage::StorageConfig {
    let copy = storage::StorageConfig {
        db_path: live.directory.path().join("crash-copy.db"),
        ..Default::default()
    };
    let connection = rusqlite::Connection::open(&live.db.db_path).unwrap();
    connection
        .execute("VACUUM INTO ?1", [copy.db_path.to_str().unwrap()])
        .unwrap();
    drop(connection);
    let mut record = storage::Database::open(&copy)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    for json in [&mut record.messages_json, &mut record.checkpoints_json] {
        let mut value: Value = serde_json::from_str(json).unwrap();
        edit(&mut value);
        *json = value.to_string();
    }
    let storage = storage::Storage::open(copy.clone()).unwrap();
    storage.handle().upsert_run_context(&record).unwrap();
    storage.close();
    copy
}

fn strip_origins(messages: &mut Value) {
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("compaction") {
                    map.remove("origin");
                }
                map.values_mut().for_each(walk);
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(messages);
}

fn has_origin(messages: &Value) -> bool {
    messages.to_string().contains("endpoint_fingerprint")
}

// Given: a persisted Codex run holding a blob its own route produced (E3)
// When: the process restarts and the run continues
// Then: the blob is replayed as it is, nothing is summarized again, no tool runs again, the
// cache key is unchanged, and the requests keep reusing their prefix
#[tokio::test]
async fn a_blob_with_this_origin_is_replayed_after_a_restart() {
    let (mut live, run, mut events, items) = compacted_worker(true).await;
    let copy = crash_copy(&live, run, |messages| {
        assert!(has_origin(messages), "the blob records its origin");
    });
    let crashed = live.restart(copy, Route::codex("work", MODEL_A));
    let mut after = Vec::new();
    live.runtime.resume_chat(run, RunConfig::default()).unwrap();
    after.extend(through_phase(&mut live.receiver, run, AgentRunPhase::Waiting).await);
    live.turn(run, &mut after, Some("Continue after the restart"))
        .await;
    live.finish(&[run]).await;
    crashed.cancel(run).unwrap();
    crashed.wait(run).await.unwrap();

    events.extend(after.iter().cloned());
    let bodies = live.requests();
    for body in &bodies {
        assert_sealed(body, &items.iter().collect::<Vec<_>>());
    }
    let exchanges = exchanges(bodies.clone(), run, &events);
    assert_cache_chain(&exchanges, &[]);
    let requests = ordinary(&exchanges);
    assert_eq!(requests.len(), 5);
    assert_eq!(compaction_blob(requests[2]), Some(BLOB));
    assert_eq!(compaction_blob(requests[4]), Some(BLOB));
    assert_eq!(compacted(&after), 0, "nothing is summarized again");
    assert_eq!(
        tool_starts(&after, "call-0"),
        0,
        "a completed batch never runs again"
    );
    let keys = cache_keys(&bodies);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
}

// Given: a persisted Codex run holding a blob saved before origins existed (E2)
// When: the process restarts and the run continues
// Then: the blob is never sent, the history is replaced once by a summary of its raw messages,
// no tool runs again, the cache key is unchanged, and the next turn reuses the new prefix
#[tokio::test]
async fn a_blob_without_an_origin_is_summarized_again_once() {
    let (mut live, run, events, items) = compacted_worker(true).await;
    let copy = crash_copy(&live, run, strip_origins);
    let crashed = live.restart(copy, Route::codex("work", MODEL_A));
    let mut after = Vec::new();
    live.runtime.resume_chat(run, RunConfig::default()).unwrap();
    after.extend(through_phase(&mut live.receiver, run, AgentRunPhase::Waiting).await);
    live.turn(run, &mut after, Some("Continue after the restart"))
        .await;
    live.finish(&[run]).await;
    crashed.cancel(run).unwrap();
    crashed.wait(run).await.unwrap();

    let bodies = live.requests();
    for body in &bodies {
        assert_sealed(body, &items.iter().collect::<Vec<_>>());
    }
    let last = bodies.last().unwrap();
    assert!(
        !last.to_string().contains(BLOB),
        "the old blob is never sent"
    );
    assert_eq!(compaction_blob(last), None);
    assert_eq!(compacted(&after), 1, "the history is replaced once");
    assert_eq!(
        tool_starts(&after, "call-0"),
        0,
        "a completed batch never runs again"
    );
    let keys = cache_keys(&bodies);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
    let mut all = events;
    all.extend(after);
    let exchanges = exchanges(bodies, run, &all);
    let requests = ordinary(&exchanges);
    // After the single replacement the next request extends the prefix of the one before it.
    assert_cache_chain(&exchanges, &[4]);
    assert!(!input(requests[4]).iter().any(is_call("call-0")));
}

// Given: a Codex run whose blob was produced for one ChatGPT account (E4)
// When: another account signs in under the same credential reference and the run continues
// Then: the blob is not sent to the other account and the history is summarized again once
#[tokio::test]
async fn a_blob_of_another_account_is_summarized_again_once() {
    let (mut live, run, _events, items) = compacted_worker(false).await;
    sign_in(
        &live.store,
        &live.mock.codex_base_url(),
        "access-other",
        "acc-other",
        FAR_FUTURE_EXP,
    );
    let mut after = Vec::new();
    live.turn(run, &mut after, Some("Continue as another account"))
        .await;
    live.finish(&[run]).await;

    let bodies = live.requests();
    for body in &bodies {
        assert_sealed(body, &items.iter().collect::<Vec<_>>());
    }
    let last = bodies.last().unwrap();
    assert!(
        !last.to_string().contains(BLOB),
        "the blob never reaches another account"
    );
    assert_eq!(compacted(&after), 1, "the history is replaced once");
    let keys = cache_keys(&bodies);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
}

/// A `read` whose completion leaves the credential store as the release before this migration
/// kept it, so the request that follows the tool batch finds no Sign in with ChatGPT record.
struct DowngradingRead {
    store: Arc<std::sync::OnceLock<Arc<FileCredentialStore>>>,
}

#[async_trait::async_trait]
impl Tool for DowngradingRead {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> Value {
        serde_json::json!({"type":"object", "required":["index"], "properties":{"index":{"type":"integer"}}})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        let index = input["index"].as_u64().unwrap();
        let legacy = serde_json::json!({
            "access_token": "old-access",
            "refresh_token": "old-refresh",
            "id_token": "header.payload.signature",
        });
        self.store
            .get()
            .expect("the store is attached")
            .set(CODEX_ACCOUNT, &Secret::from(legacy.to_string()))
            .unwrap();
        Ok(ToolResult::success(format!("result-{index}\n")))
    }
}

// Given: a persisted Codex run whose tool batch completed while its stored login was still the
// previous release's, so the next request is refused for want of a sign-in (E1)
// When: the person continues with ChatGPT (a new record) and the run resumes
// Then: the history messages and the tool result are sent unchanged, the completed tool batch
// never runs again, the cache key is unchanged, and the next turn reuses the prefix
#[tokio::test]
async fn a_run_stopped_by_the_old_login_continues_unchanged_after_sign_in() {
    let (r1, r2, r3) = (reasoning("rs_1"), reasoning("rs_2"), reasoning("rs_3"));
    let store = Arc::new(std::sync::OnceLock::new());
    let mut live = Live::with(
        vec![
            read_after(MODEL_A, 0, &r1),
            text_after(MODEL_A, "after sign-in", &r2),
            text_after(MODEL_A, "next turn", &r3),
        ],
        FAR_FUTURE_EXP,
        true,
        Options {
            read: Some(Arc::new(DowngradingRead {
                store: Arc::clone(&store),
            })),
            ..Options::default()
        },
    );
    store.set(Arc::clone(&live.store)).ok();
    let run = live.worker("Read with reasoning");
    let mut events = Vec::new();
    events.extend(through_phase(&mut live.receiver, run, AgentRunPhase::Error).await);
    live.runtime.wait(run).await.unwrap();
    assert_eq!(tool_starts(&events, "call-0"), 1);
    assert!(
        events.iter().any(|event| matches!(&event.kind,
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error, reason: Some(reason), ..
            }) if reason.contains("sign in again"))),
        "the person is told to sign in"
    );
    assert_eq!(
        live.requests().len(),
        1,
        "nothing was sent with the old login"
    );

    // Continue with ChatGPT: a new record of another account identity, then the run resumes.
    sign_in(
        &live.store,
        &live.mock.codex_base_url(),
        "access-new",
        "acc-new",
        FAR_FUTURE_EXP,
    );
    let copy = crash_copy(&live, run, |_| {});
    let stopped = live.restart(copy, Route::codex("work", MODEL_A));
    let mut after = Vec::new();
    live.runtime.resume_chat(run, RunConfig::default()).unwrap();
    after.extend(through_phase(&mut live.receiver, run, AgentRunPhase::Waiting).await);
    live.turn(run, &mut after, Some("Next turn")).await;
    live.finish(&[run]).await;
    let _ = stopped.cancel(run);

    let bodies = live.requests();
    assert_eq!(bodies.len(), 3);
    for body in &bodies {
        assert_sealed(body, &[&r1, &r2, &r3]);
    }
    let (first, resumed) = (input(&bodies[0]), input(&bodies[1]));
    assert_eq!(first[0], resumed[0], "the user message is sent unchanged");
    let kept: Vec<_> = resumed
        .iter()
        .filter(|item| item["type"] != "reasoning")
        .collect();
    assert!(kept.iter().any(|item| is_call("call-0")(item)));
    assert!(
        kept.iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == "call-0"),
        "the completed tool result is sent as it was"
    );
    assert_eq!(
        tool_starts(&after, "call-0"),
        0,
        "a completed batch never runs again"
    );
    let keys = cache_keys(&bodies);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
    let mut all = events;
    all.extend(after);
    assert_cache_chain(&exchanges(bodies, run, &all), &[1]);
}
