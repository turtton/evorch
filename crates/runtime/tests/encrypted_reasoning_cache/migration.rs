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
    Exchange, Route, assert_cache_chain, assert_sealed, exchanges, input, is_call, read_after,
    reasoning, reasoning_ids, text_after,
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
/// officially into [`BLOB`]; its follow-up script is R3 (tool call) and R4 (answer) after the boundary, then R5 (answer) for the next turn,
/// then `extra` more answers for turns after that boundary.
async fn compacted_worker(
    persist: bool,
    extra: usize,
) -> (Live, RunId, Vec<Event>, Vec<ReasoningItem>) {
    let items: Vec<_> = (1..=5 + extra)
        .map(|n| reasoning(&format!("rs_{n}")))
        .collect();
    let mut script = vec![
        read_after(MODEL_A, 0, &items[0]),
        text_after(MODEL_A, "first answer", &items[1]),
        ScriptedResponse::compaction("compaction", MODEL_A, BLOB),
        read_after(MODEL_A, 3, &items[2]),
        text_after(MODEL_A, "second answer", &items[3]),
        text_after(MODEL_A, "third answer", &items[4]),
    ];
    for (n, item) in items.iter().enumerate().skip(5) {
        script.push(text_after(MODEL_A, &format!("answer {n}"), item));
    }
    let mut live = Live::with(script, FAR_FUTURE_EXP, persist, Options::default());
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

/// The request after the boundary at ordinary position `boundary` reports, from the mock's
/// input-derived cache, at least the boundary request's whole input as cached: the new prefix
/// is reused (the wire side of this is `assert_cache_chain`).
fn assert_reused_after(exchanges: &[Exchange], boundary: usize) {
    let ordinary: Vec<_> = exchanges
        .iter()
        .filter(|exchange| !exchange.compaction)
        .collect();
    let (replaced_input, _) = ordinary[boundary].usage.expect("the boundary completed");
    let (_, cached) = ordinary[boundary + 1]
        .usage
        .expect("the next turn completed");
    assert!(
        cached >= replaced_input,
        "the next turn cached {cached} of the boundary's {replaced_input} input tokens"
    );
}

// Given: a persisted Codex run holding a blob its own route produced (E3)
// When: the process restarts and the run continues
// Then: the blob is replayed as it is, nothing is summarized again, no tool runs again, the
// cache key is unchanged, and the requests keep reusing their prefix
#[tokio::test]
async fn a_blob_with_this_origin_is_replayed_after_a_restart() {
    let (mut live, run, mut events, items) = compacted_worker(true, 0).await;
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
    let (mut live, run, events, items) = compacted_worker(true, 1).await;
    let copy = crash_copy(&live, run, strip_origins);
    let crashed = live.restart(copy, Route::codex("work", MODEL_A));
    let mut after = Vec::new();
    live.runtime.resume_chat(run, RunConfig::default()).unwrap();
    after.extend(through_phase(&mut live.receiver, run, AgentRunPhase::Waiting).await);
    live.turn(run, &mut after, Some("Continue after the restart"))
        .await;
    live.turn(run, &mut after, Some("One more turn after the boundary"))
        .await;
    live.finish(&[run]).await;
    crashed.cancel(run).unwrap();
    crashed.wait(run).await.unwrap();

    let bodies = live.requests();
    for body in &bodies {
        assert_sealed(body, &items.iter().collect::<Vec<_>>());
    }
    // The boundary request is the 6th of the run (index 5): everything sent from it on is
    // free of the old blob, not only the last request.
    for body in &bodies[5..] {
        assert!(
            !body.to_string().contains(BLOB),
            "the old blob is never sent"
        );
        assert_eq!(compaction_blob(body), None);
    }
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
    assert_eq!(requests.len(), 6);
    // After the single replacement the next request extends the prefix of the one before it,
    // by the wire and by what the input-derived mock reports as cached.
    assert_cache_chain(&exchanges, &[4]);
    assert!(!input(requests[4]).iter().any(is_call("call-0")));
    assert!(!input(requests[5]).iter().any(is_call("call-0")));
    assert_reused_after(&exchanges, 4);
}

// Given: a Codex run whose blob was produced for one ChatGPT account (E4)
// When: another account signs in under the same credential reference and the run continues
// Then: the blob is not sent to the other account and the history is summarized again once
#[tokio::test]
async fn a_blob_of_another_account_is_summarized_again_once() {
    let (mut live, run, events, items) = compacted_worker(false, 1).await;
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
    live.turn(run, &mut after, Some("One more turn as that account"))
        .await;
    live.finish(&[run]).await;

    let bodies = live.requests();
    for body in &bodies {
        assert_sealed(body, &items.iter().collect::<Vec<_>>());
    }
    // From the boundary request (index 5) on, no request carries the blob.
    for body in &bodies[5..] {
        assert!(
            !body.to_string().contains(BLOB),
            "the blob never reaches another account"
        );
        assert_eq!(compaction_blob(body), None);
    }
    assert_eq!(compacted(&after), 1, "the history is replaced once");
    let keys = cache_keys(&bodies);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");

    let mut all = events;
    all.extend(after);
    let exchanges = exchanges(bodies, run, &all);
    assert_eq!(ordinary(&exchanges).len(), 6);
    assert_cache_chain(&exchanges, &[4]);
    assert_reused_after(&exchanges, 4);
}

/// What may differ between a request the old release sent and the first request of this release
/// for the same run: the tools' container (the same tool definitions in the same order, now in
/// one `functions` namespace), and `input` (checked by the caller). Every other root field,
/// the cache key included, is the same.
fn assert_only_the_tool_container_differs(old: &Value, new: &Value) {
    let tools = new["tools"].as_array().expect("tools");
    // The ask_user limits were raised since that release: that wording is the only difference
    // inside the definitions.
    let mut old_tools = old["tools"].clone();
    assert_eq!(
        crate::recovery_activation_cache::take_raised_question_limits(&mut old_tools),
        2
    );
    assert_eq!(tools.len(), 1, "one namespace: {new}");
    assert_eq!(tools[0]["type"], "namespace");
    assert_eq!(
        tools[0]["tools"], old_tools,
        "the same tool definitions in the same order"
    );
    let rest = |body: &Value| {
        let mut body = body.clone();
        let root = body.as_object_mut().unwrap();
        root.remove("tools");
        root.remove("input");
        body
    };
    assert_eq!(
        rest(old),
        rest(new),
        "{}",
        super::super::root_diff(old, new)
    );
}

/// Whether `value` holds the string `text` anywhere.
fn holds_string(value: &Value, text: &str) -> bool {
    match value {
        Value::String(found) => found == text,
        Value::Array(items) => items.iter().any(|item| holds_string(item, text)),
        Value::Object(map) => map.values().any(|item| holds_string(item, text)),
        _ => false,
    }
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

/// The endpoint fingerprint the saved run holds, as the release before this migration wrote it.
const OLD_ENDPOINT_FINGERPRINT: &str =
    "806ce40f6b6308764f344090fd1e898ca619df1c49f8062636401573f9be8a81";

fn predecessor(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/encrypted_reasoning_cache/predecessor-codex-run")
        .join(name)
}

// Given: the database and the two requests a release before this migration produced (see
// `predecessor-codex-run/README.md`): a Codex run that sent a tool call and its result to the
// old endpoint (flat tools, account headers), then a final answer
// When: this release opens that database after the update, the person has continued with
// ChatGPT, and the run gets two more messages
// Then: nothing of the saved history changes (the saved messages, the tool result text, the cache
// key); the first request differs from the old one only in the tools' container, the dropped
// reasoning items and the new messages; the old endpoint and headers are gone; the batch does
// not run again; and the next turn reuses the first request's whole prefix
#[tokio::test]
async fn a_run_the_previous_release_saved_continues_unchanged_after_the_update() {
    let sent: Vec<Value> =
        serde_json::from_slice(&std::fs::read(predecessor("requests.json")).unwrap()).unwrap();
    assert_eq!(sent.len(), 2, "a tool call and the final answer");
    // What the fixture says the old release did.
    assert_eq!(sent[1]["path"], "/backend-api/codex/responses");
    assert_eq!(sent[1]["chatgpt_account_id_present"], true);
    assert_eq!(sent[1]["session_id_present"], true);
    let old = &sent[1]["body"];
    assert_ne!(
        old["tools"][0]["type"], "namespace",
        "the old tools are flat"
    );
    let old_result = input(old)
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("the old request carried the tool result")["output"]
        .as_str()
        .unwrap()
        .to_owned();

    let (r3, r4) = (reasoning("rs_3"), reasoning("rs_4"));
    let mut live = Live::with(
        vec![
            text_after(MODEL_A, "after the update", &r3),
            text_after(MODEL_A, "next turn", &r4),
        ],
        FAR_FUTURE_EXP,
        false,
        Options::default(),
    );
    let db = storage::StorageConfig {
        db_path: live.directory.path().join("previous-release.db"),
        ..Default::default()
    };
    std::fs::copy(predecessor("activation.sqlite"), &db.db_path).unwrap();
    let run: RunId = "run-1".parse().unwrap();
    let saved = storage::Database::open(&db)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .expect("the run the previous release saved");
    assert!(
        holds_string(
            &serde_json::from_str(&saved.messages_json).unwrap(),
            &old_result
        ),
        "the completed tool result is saved with its text"
    );
    // The saved reasoning items carry the old release's replay scope: its endpoint (the hash of
    // the old mock endpoint) and its account identity, a bare ChatGPT account id.
    assert!(
        saved.messages_json.contains(OLD_ENDPOINT_FINGERPRINT),
        "the saved scope names the old endpoint"
    );
    assert!(saved.messages_json.contains(r#""identity":"acc""#));

    // The update: this release on the saved database, the person signed in with ChatGPT.
    let previous = live.restart(db, Route::codex("work", MODEL_A));
    let mut events = Vec::new();
    live.runtime.resume_chat(run, RunConfig::default()).unwrap();
    events.extend(through_phase(&mut live.receiver, run, AgentRunPhase::Waiting).await);
    live.turn(run, &mut events, Some("Next message")).await;
    live.turn(run, &mut events, Some("One more message")).await;
    live.finish(&[run]).await;
    let _ = previous.cancel(run);

    let bodies = live.requests();
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        assert_sealed(body, &[&r3, &r4]);
    }
    let new = &bodies[0];
    assert_only_the_tool_container_differs(old, new);
    // The old request's history, without the reasoning items before the boundary, is the same
    // bytes; only the final answer and the new message follow.
    let kept: Vec<&Value> = input(old)
        .iter()
        .filter(|item| item["type"] != "reasoning")
        .collect();
    let resumed = input(new);
    assert_eq!(
        serde_json::to_string(&kept).unwrap(),
        serde_json::to_string(&resumed[..kept.len()].iter().collect::<Vec<_>>()).unwrap(),
        "the saved history is sent byte for byte"
    );
    assert!(
        reasoning_ids(new).is_empty(),
        "no reasoning item from before the boundary returns"
    );
    let added = &resumed[kept.len()..];
    assert_eq!(
        added.len(),
        2,
        "the final answer and the new message: {added:?}"
    );
    assert!(added[0].to_string().contains("first answer"));
    assert_eq!(added[1]["role"], "user");
    assert!(added[1].to_string().contains("Next message"));
    assert!(
        resumed
            .iter()
            .any(|item| item["type"] == "function_call_output"
                && item["output"] == old_result.as_str()),
        "the completed tool result is sent as it was saved"
    );
    assert_eq!(old["prompt_cache_key"], new["prompt_cache_key"]);
    assert_eq!(
        tool_starts(&events, "call-0"),
        0,
        "a completed batch never runs again"
    );
    for request in live.mock.recorded_requests() {
        if request.method == "POST" {
            assert_ne!(request.path, "/backend-api/codex/responses");
            assert!(
                request.legacy_codex_headers.is_empty(),
                "{:?}",
                request.legacy_codex_headers
            );
            assert_eq!(request.originator.as_deref(), Some("evorch"));
        }
    }
    let keys = cache_keys(&bodies);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
    // The next turn reuses the first request's whole prefix: by the wire, and by what the
    // input-derived mock reports as cached.
    let exchanges = exchanges(bodies, run, &events);
    assert_cache_chain(&exchanges, &[]);
    let first_input = exchanges[0].usage.expect("the first request completed").0;
    let cached = exchanges[1].usage.expect("the next turn completed").1;
    assert!(
        cached >= first_input,
        "the next turn cached {cached} of the first request's {first_input} input tokens"
    );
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
    let saved = storage::Database::open(&copy)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    assert!(
        holds_string(
            &serde_json::from_str(&saved.messages_json).unwrap(),
            "result-0\n"
        ),
        "the completed tool result is saved with its text"
    );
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
    // The history before the new items is the same bytes, and the tools are unchanged.
    let old = &bodies[0];
    assert_eq!(old["tools"], bodies[1]["tools"], "the same tools");
    let (first, resumed) = (input(old), input(&bodies[1]));
    assert_eq!(
        serde_json::to_string(first).unwrap(),
        serde_json::to_string(&resumed[..first.len()]).unwrap(),
        "the history is sent byte for byte"
    );
    assert!(
        reasoning_ids(&bodies[1]).is_empty(),
        "no reasoning item from before the boundary returns"
    );
    let calls: Vec<_> = resumed[first.len()..].iter().collect();
    assert_eq!(calls.len(), 2, "the call and its result: {calls:?}");
    assert!(is_call("call-0")(calls[0]));
    assert_eq!(calls[1]["type"], "function_call_output");
    assert_eq!(calls[1]["call_id"], "call-0");
    assert_eq!(
        calls[1]["output"], "result-0\n",
        "the completed tool result is sent as it was saved"
    );
    for request in live.mock.recorded_requests() {
        if request.method == "POST" {
            assert!(
                request.legacy_codex_headers.is_empty(),
                "{:?}",
                request.legacy_codex_headers
            );
            assert_eq!(request.originator.as_deref(), Some("evorch"));
        }
    }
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
