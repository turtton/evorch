//! A planned handoff, and a restart without one, keep the reasoning a Chat Completions model
//! generated, with the decision recorded when it was generated, in the history the successor
//! sends: the sent messages stay byte-identical, and the cache affinity and the following prefix
//! are reused.
use super::*;

pub(super) const THOUGHT: &str = "HANDOFF_R1";

/// Every profile of the fixture serves `model` with the decision `preserve` for its own reasoning.
pub(super) fn record_decisions(current: &mut Config, model: &str) {
    for profile in current.providers.values_mut() {
        match profile.models.iter_mut().find(|entry| entry.id == model) {
            Some(entry) => entry.reasoning_replay = Some(config::ReasoningReplay::Preserve),
            None => {
                let mut entry = config::types::provider::ModelEntryConfig::enabled(model);
                entry.reasoning_replay = Some(config::ReasoningReplay::Preserve);
                profile.models.push(entry);
            }
        }
    }
}

fn thoughts(request: &Value) -> Vec<Option<&str>> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .map(|message| message["reasoning_content"].as_str())
        .collect()
}

/// The intent holds the reasoning with its marker, and the last request before the handoff sent it.
pub(super) fn assert_recorded(intent: &[providers::Message], sent: &Value, model: &str) {
    assert_block(intent, model);
    assert_eq!(thoughts(sent), [Some(THOUGHT)]);
}

/// The history holds exactly one reasoning, with its `{model, preserve}` marker.
pub(super) fn assert_block(history: &[providers::Message], model: &str) {
    let blocks: Vec<Value> = history
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, providers::ContentBlock::Reasoning { .. }))
        .map(|block| serde_json::to_value(block).unwrap())
        .collect();
    assert_eq!(
        blocks,
        [json!({
            "type": "reasoning",
            "text": THOUGHT,
            "replay": {"model": model, "decision": "preserve"},
        })]
    );
}

/// The last request before a restart without a handoff and the first one after it send the
/// reasoning of the first response, and nothing for the later ones.
pub(super) fn assert_sent_across_restart(before: &Value, after: &Value) {
    assert_eq!(thoughts(before), [Some(THOUGHT), None]);
    assert_eq!(thoughts(after), [Some(THOUGHT), None, None]);
}

/// Chat Completions sends no `prompt_cache_key`; the affinity is the one the run's intent records.
pub(super) fn assert_affinity(runtime: &AgentRuntime, run: RunId) {
    let intent = runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap();
    assert_eq!(intent.provider_input.unwrap().affinity_key, run.to_string());
}

/// The first request after the handoff sends the same reasoning, and nothing else is sent for it.
pub(super) fn assert_sent_unchanged(before: &Value, after: &Value) {
    assert_eq!(thoughts(after), [Some(THOUGHT), None]);
    assert_eq!(before["prompt_cache_key"], after["prompt_cache_key"]);
}

// H1. Given: a Chat Completions run whose first response carries a reasoning, with the setting
// `preserve` for its model, stopped at a verified planned handoff
// When: the successor continues it, with the same tools and with a changed tool schema
// Then: the saved intent holds the reasoning with its `{model, preserve}` marker, the request
// before the handoff and the first one after it send it as `reasoning_content`, the sent
// messages and the affinity are unchanged (the changed schema is the only permitted
// difference), and the following requests reuse the new prefix.
#[tokio::test]
async fn a_planned_handoff_keeps_the_recorded_reasoning_in_the_sent_prefix() {
    for (different_build, changed_tool) in [(false, false), (true, true)] {
        recover_case(
            false,
            true,
            different_build,
            changed_tool,
            Wire::ChatCompletions,
            SchemaCase::ReasoningReplay,
        )
        .await;
    }
}

// Given: a Chat Completions run whose first response carries a reasoning, with the setting
// `preserve` for its model, stopped without a planned handoff
// When: a build with another `wait` catalog continues it
// Then: the history it loads holds the reasoning with its `{model, preserve}` marker, the
// request before the stop and the first one after it send it as `reasoning_content`, the tool
// catalog is the only difference, the affinity stays the run ID, and the following request
// reuses the new prefix.
#[tokio::test]
async fn non_handoff_wait_schema_restart_keeps_the_recorded_reasoning_in_the_sent_prefix() {
    wait_liveness::non_handoff_catalog_with(wait_liveness::Predecessor::WaitSchema, false, true)
        .await;
}

use super::super::reasoning_replay_cache as cache;
use std::path::{Path, PathBuf};

fn fixture(dir: &str, file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/recovery_activation_cache/predecessor-chat-reasoning-run")
        .join(dir)
        .join(file)
}

fn sql_value(path: &Path, sql: &str) -> String {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

/// Sends `body` to the mock as an ordinary request, which enters its input-derived cache, and
/// returns the input tokens it reports.
async fn prime(base_url: &str, body: &Value) -> u64 {
    let response = reqwest::Client::new()
        .post(format!("{base_url}/chat/completions"))
        .header("authorization", "Bearer offline-test-key")
        .json(body)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    response
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok())
        .find_map(|frame| frame["usage"]["prompt_tokens"].as_u64())
        .expect("the mock reports the input tokens of the request")
}

// E1. Given: a chat saved by the previous build, on DeepSeek and on Kimi, after a tool loop with
// two calls and a final answer, each with the reasoning the previous build recorded without a
// replay marker
// When: this build resumes it with its default configuration and runs two more turns
// Then: the first request is the previous build's last request byte for byte (settings, tools,
// every message, with `reasoning_content` only where that build sent it), followed by the final
// answer and the new message; nothing the previous build sent is added to or removed from;
// what DeepSeek generates after the resume is sent from the next request on; the whole chain
// appends and the first request reuses the previous build's request from the cache.
#[tokio::test]
async fn a_chat_saved_before_the_marker_resumes_on_the_same_wire_prefix() {
    for (dir, model) in [("deepseek", cache::DS), ("kimi", cache::KIMI)] {
        let kimi = dir == "kimi";
        let old: Vec<Value> =
            serde_json::from_slice(&std::fs::read(fixture(dir, "requests.json")).unwrap()).unwrap();
        assert_eq!(old.len(), 2);
        assert_eq!(old[1]["model"], model);
        let old_last = &old[1];
        let old_messages = old_last["messages"].as_array().unwrap();
        assert_eq!(
            thoughts(old_last),
            if kimi { vec![Some("R1")] } else { vec![None] },
            "the previous build sent reasoning to Kimi only"
        );

        let h = harness_with_model(
            Wire::ChatCompletions,
            model,
            vec![
                ScriptedResponse::text_stream("prime", model, ["primed"]),
                cache::calls(model, "n1", "R3", &[("call-c", 5)]),
                cache::answer(model, "n2", "R4", "second answer"),
                cache::answer(model, "n3", "R5", "third answer"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.9,
            |_| {},
        );
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("activation.db"),
            ..Default::default()
        };
        std::fs::copy(fixture(dir, "activation.sqlite"), &config.db_path).unwrap();
        let run: RunId = sql_value(&config.db_path, "SELECT run_id FROM run_contexts")
            .parse()
            .unwrap();
        let saved = storage::Database::open(&config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap()
            .messages_json;
        assert!(saved.contains("\"reasoning\""), "{dir}");
        assert!(
            !saved.contains("\"replay\""),
            "{dir}: saved before the marker existed"
        );
        // What that request is with this build's `ask_user`, the one tool changed since.
        let mut expected = old_last.clone();
        super::ask_user_refs::take_current(Wire::ChatCompletions, &mut expected["tools"]);
        let primed = prime(&h.mock.base_url(), &expected).await;

        let storage = storage::Storage::open(config.clone()).unwrap();
        let (runtime, _, mut events) =
            successor_process_with_read(&h, &settings(&h), &storage, &config, Arc::new(BulkRead));
        runtime
            .resume_chat(
                run,
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut all_events = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
        for text in ["continue the saved conversation", "after the boundary"] {
            runtime.send_message(run, text.into()).unwrap();
            all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        }
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();

        let requests: Vec<Value> = cache::chat_requests_of(&h.mock)
            .into_iter()
            .skip(1)
            .collect();
        assert_eq!(requests.len(), 3, "{dir}");
        let first = &requests[0];
        for key in old_last
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| *key != "messages")
        {
            assert_eq!(first[key], expected[key], "{dir}: {key} is unchanged");
        }
        let first_messages = first["messages"].as_array().unwrap();
        assert_eq!(
            serde_json::to_vec(&first_messages[..old_messages.len()]).unwrap(),
            serde_json::to_vec(old_messages).unwrap(),
            "{dir}: every message the previous build sent is sent again as it was"
        );
        let mut answer = json!({"role": "assistant", "content": "first answer"});
        if kimi {
            answer["reasoning_content"] = json!("R2");
        }
        assert_eq!(
            first_messages[old_messages.len()..],
            [
                answer,
                json!({"role": "user", "content": "continue the saved conversation"})
            ],
            "{dir}"
        );
        // The reasoning of this build's own responses is sent from the next request on.
        if kimi {
            assert_eq!(thoughts(&requests[1]), [Some("R1"), Some("R2"), Some("R3")]);
            assert_eq!(
                thoughts(&requests[2]),
                [Some("R1"), Some("R2"), Some("R3"), Some("R4")]
            );
        } else {
            assert_eq!(thoughts(&requests[1]), [None, None, Some("R3")]);
            assert_eq!(thoughts(&requests[2]), [None, None, Some("R3"), Some("R4")]);
        }
        cache::assert_chain(&requests, &cache::completed(&all_events));
        let completed = cache::completed(&all_events);
        assert!(
            completed[0].1 >= primed,
            "{dir}: the first request reuses the previous build's request: {completed:?} vs {primed}"
        );
        support::assert_no_unexpected_input(&all_events);
        super::assert_system_kept(&requests);
        assert_eq!(h.mock.remaining_scripts(), 0);
    }
}
