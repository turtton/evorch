//! Compaction and the compactor: a summary request is an independent request, so it is sent the
//! history under the ordinary send rule for the model that answers it.
use super::*;

const SUMMARY: &str = "Checkpoint: the goal is kept.";

fn is_summary(request: &Value) -> bool {
    request
        .to_string()
        .contains("Summarize the compacted conversation for continuation")
}

/// Compacts `run` on the next message `text` (the compaction runs when the run next wakes);
/// returns the events and the compaction's checkpoint id.
async fn compact_then(rig: &mut Rig, run: RunId, text: &str) -> (Vec<Event>, String) {
    rig.runtime.compact(run).unwrap();
    rig.runtime.send_message(run, text.into()).unwrap();
    let events = rig.until_waiting(run).await;
    let checkpoint = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::Compaction(CompactionEvent::Compacted {
                run_id,
                checkpoint_id,
                ..
            }) if run_id == &run.to_string() => Some(checkpoint_id.clone()),
            _ => None,
        })
        .expect("one compaction");
    (events, checkpoint)
}

// E6 (i)(ii). Given: a DeepSeek run, and a compactor chain whose member is (i) another model,
// (ii) DeepSeek itself with its own entry set to `omit`
// When: the run is compacted by the compactor
// Then: (i) the summary request carries none of DeepSeek's reasoning; (ii) it carries what the
// run generated, because the compactor is the same model ID and the decision was recorded
// `preserve` when it was generated (the compactor's own setting concerns only what it
// generates). The run's saved record is not changed by the summary.
#[tokio::test]
async fn a_compactor_is_sent_the_history_under_the_ordinary_send_rule() {
    for (model, replay, sent) in [(OTHER, None, false), (DS, Some("omit"), true)] {
        let run_mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![
                calls(DS, "r1", "R1", &[("call-1", 3)]),
                answer(DS, "r2", "R2", &"old analysis ".repeat(50)),
                // The run's own model is asked for the summary first and answers nothing usable.
                ScriptedResponse::text_stream("empty", DS, std::iter::empty::<&str>()),
                answer(DS, "r3", "R3", "after the boundary"),
            ],
            vec![DS.into()],
        );
        let compactor_mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![ScriptedResponse::text_stream("sum", model, [SUMMARY])],
            vec![model.into()],
        );
        let config = Rig::config_with_compactor(
            &[
                Prov::new("p", DS, None, &run_mock),
                Prov::new("c", model, replay, &compactor_mock),
            ],
            &["p"],
            &["c"],
            "model",
        );
        let mut rig = Rig::new(&config);
        let run = rig
            .runtime
            .delegate_background(Role::Worker, "goal".into(), interactive());
        let mut events = rig.until_waiting(run).await;
        let before = rig.saved_messages(run);
        let (after_events, _) = compact_then(&mut rig, run, "continue").await;
        events.extend(after_events);
        rig.runtime.cancel(run).unwrap();
        rig.runtime.wait(run).await.unwrap();

        let summaries = chat_requests_of(&compactor_mock);
        assert_eq!(summaries.len(), 1, "{model}");
        assert!(is_summary(&summaries[0]));
        let sent = if sent {
            thoughts(&summaries[0]).into_iter().flatten().collect()
        } else {
            assert!(
                !summaries[0].to_string().contains("reasoning_content"),
                "{model}: no reasoning reaches another model"
            );
            Vec::new()
        };
        let expected: Vec<String> = if sent.is_empty() {
            Vec::new()
        } else {
            vec!["R1".into(), "R2".into()]
        };
        assert_eq!(sent, expected, "{model}");
        // The run's own model is asked first, and it is sent what it generated.
        let own: Vec<_> = chat_requests_of(&run_mock)
            .into_iter()
            .filter(is_summary)
            .collect();
        assert_eq!(own.len(), 1, "{model}");
        assert_eq!(thoughts(&own[0]), some(&["R1", "R2"]), "{model}");
        let saved = rig.saved_messages(run);
        assert_eq!(
            serde_json::to_value(&saved[..before.len()]).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "{model}: compaction keeps the record"
        );
    }
}

// E6 (iv). Given: a DeepSeek run compacted by its own model
// When: it continues after the boundary
// Then: the summary request carries the run's reasoning, the boundary is the single permitted
// history replacement with the settings and System unchanged, and the requests after it append
// to the new prefix and reuse it from the cache.
#[tokio::test]
async fn compacting_a_deepseek_run_replaces_history_once_and_reuses_the_new_prefix() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            calls(DS, "r1", "R1", &[("call-1", 3)]),
            answer(DS, "r2", "R2", &"old analysis ".repeat(50)),
            ScriptedResponse::text_stream("sum", DS, [SUMMARY]),
            calls(DS, "r3", "R3", &[("call-2", 4)]),
            answer(DS, "r4", "R4", "done"),
        ],
        vec![DS.into()],
    );
    let config =
        Rig::config_with_compactor(&[Prov::new("p", DS, None, &mock)], &["p"], &[], "model");
    let mut rig = Rig::new(&config);
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), interactive());
    let mut events = rig.until_waiting(run).await;
    let (after, checkpoint) = compact_then(&mut rig, run, "continue").await;
    events.extend(after);
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();

    let all = chat_requests_of(&mock);
    let (summaries, agent): (Vec<_>, Vec<_>) = all.into_iter().partition(is_summary);
    assert_eq!(summaries.len(), 1);
    assert!(
        thoughts(&summaries[0]).iter().flatten().count() >= 1,
        "the run's own reasoning reaches its summary"
    );
    assert_eq!(agent.len(), 4);
    assert_append_only(CacheProtocol::OpenAi, &agent[0], &agent[1]).unwrap();
    assert_compaction_transition(CacheProtocol::OpenAi, &agent[1], &agent[2], &checkpoint).unwrap();
    assert_append_only(CacheProtocol::OpenAi, &agent[2], &agent[3]).unwrap();
    // The request after the boundary continues the new prefix, whose assistant messages that
    // were kept carry the reasoning that was recorded for them.
    assert_eq!(thoughts(&agent[3]).last().unwrap().as_deref(), Some("R3"));
    let done: Vec<_> = completed(&events);
    let after_boundary: Vec<_> = done.iter().rev().take(2).rev().cloned().collect();
    assert!(after_boundary[1].1 >= after_boundary[0].0, "{done:?}");
    support::assert_no_unexpected_input(&events);
}

// E6 (iii). Given: a Responses run whose reasoning is a plain summary with no replayable state,
// compacted by a Kimi compactor
// When: the run continues after the summary
// Then: (1) the record holds the plain reasoning with no marker, (2) no native Responses item
// for it, (3) the Responses wire never carried it, and (4) the Kimi summary request is sent it
// as `reasoning_content` (unmarked reasoning follows the legacy rule for the destination).
#[tokio::test]
async fn plain_responses_reasoning_reaches_a_kimi_compactor_but_never_the_responses_wire() {
    let compactor_mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![ScriptedResponse::text_stream("sum", KIMI, [SUMMARY])],
        vec![KIMI.into()],
    );
    let compactor_url = compactor_mock.base_url();
    let plain = mock_openai::ReasoningItem::new(0, "rs_plain", "")
        .without_added_encrypted_content()
        .with_summary(["RESP_PLAIN"]);
    let mut harness = harness_with_wire(
        Wire::Responses,
        vec![
            ScriptedResponse::tool_call(
                "p1",
                MODEL,
                1,
                "call-0",
                "read",
                [json!({"index": 3}).to_string()],
            )
            .with_reasoning(plain),
            text_response(&"old analysis ".repeat(50)),
            // The run's own model is asked for the summary first and answers nothing usable.
            ScriptedResponse::text_stream("empty", MODEL, std::iter::empty::<&str>()),
            text_response("after the boundary"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.5,
        move |config| {
            let mut profile = config.providers["local"].clone();
            profile.base_url = compactor_url;
            profile.provider_type = config::ProviderTypeConfig::OpenAiCompatible;
            profile.api_protocol = config::ApiProtocolConfig::OpenAiCompletions;
            profile.models = vec![config::types::provider::ModelEntryConfig::enabled(KIMI)];
            profile.default_model = KIMI.into();
            config.providers.insert("compactor".into(), profile);
            config.routing.routes.insert(
                "compactor-route".into(),
                vec![config::RouteCandidateConfig {
                    profile: "compactor".into(),
                    model: Some(KIMI.into()),
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }],
            );
            config.agents.roles.compactor.models = vec![config::ChainEntryConfig {
                when_unavailable: Default::default(),
                preset: None,
                route: "compactor-route".into(),
                reasoning_effort: None,
            }];
            config.compaction.summarizer = config::SummarizerKind::Model;
            config.compaction.max_summary_bytes = 8_192;
        },
    );
    let storage_config = storage::StorageConfig {
        db_path: harness._directory.path().join("replay.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap());
    let run = harness.runtime.delegate_background(
        Role::Worker,
        "goal".into(),
        RunConfig {
            interactive: true,
            ..Default::default()
        },
    );
    through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
    harness.runtime.compact(run).unwrap();
    harness
        .runtime
        .send_message(run, "Continue after this boundary".into())
        .unwrap();
    through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await;
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );

    let record = storage::Database::open(&storage_config)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap()
        .messages_json;
    let saved: Vec<providers::Message> = serde_json::from_str(&record).unwrap();
    let blocks: Vec<_> = saved.iter().flat_map(|message| &message.content).collect();
    assert!(
        blocks.iter().any(|block| matches!(block, providers::ContentBlock::Reasoning { text, replay: None } if text == "RESP_PLAIN")),
        "{blocks:?}"
    );
    assert!(
        !blocks.iter().any(|block| matches!(block, providers::ContentBlock::ResponsesReasoning { item, .. } if item["id"] == "rs_plain")),
        "{blocks:?}"
    );
    let responses: Vec<Value> = harness
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/responses")
        .map(|request| request.body)
        .filter(|body| !is_summary(body))
        .collect();
    assert!(responses.len() >= 2);
    for request in &responses {
        let text = request["input"].to_string();
        assert!(!text.contains("rs_plain"), "{text}");
        assert!(!text.contains("RESP_PLAIN"), "{text}");
    }
    let summaries = chat_requests_of(&compactor_mock);
    assert_eq!(summaries.len(), 1);
    assert!(is_summary(&summaries[0]));
    // The assistant that called the tool carries it; the later text-only answer has none.
    assert_eq!(
        thoughts(&summaries[0]),
        vec![Some("RESP_PLAIN".to_string()), None]
    );
}
