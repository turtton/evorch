//! A model summary with `agents.roles.compactor` set, through the real routing factory and the
//! HTTP mock: the run's own model answers nothing usable, the compactor's model summarizes, and
//! the one replacement of history is still the only break in the run's wire prefix.
use super::*;

const SUMMARY_MARKER: &str = "Summarize the compacted conversation for continuation";
const COMPACTOR_SUMMARY: &str = "Compactor checkpoint: goal kept.";

fn is_summary_request(body: &Value) -> bool {
    body.to_string().contains(SUMMARY_MARKER)
}

fn route_to(profile: &str) -> Vec<config::RouteCandidateConfig> {
    vec![config::RouteCandidateConfig {
        profile: profile.into(),
        model: None,
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    }]
}

// Given: a run on its own model, and a compactor chain on a second mock; the run's model answers
// the summary request with an empty summary
// When: the run is compacted and continues
// Then: the run's model was asked first and the compactor second; the agent requests keep one
// wire prefix except for the single history replacement, with the settings, tools and affinity
// key unchanged, and the requests after the boundary reuse the new prefix
#[tokio::test]
async fn a_compactor_summary_after_the_run_model_keeps_the_wire_prefix_but_for_one_replacement() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        let review_storage = support::ReviewStorage::new();
        let compactor_mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![text_response(COMPACTOR_SUMMARY)],
            vec![MODEL.into()],
        );
        let compactor_url = compactor_mock.base_url();
        let old_reply = "old analysis that can be summarized ".repeat(100);
        let mut harness = harness_with_wire(
            wire,
            vec![
                read_response(0),
                text_response(&old_reply),
                // The run's own model answers the summary request with nothing.
                ScriptedResponse::text_stream("empty", MODEL, std::iter::empty::<&str>()),
                read_response(1),
                read_response(2),
                text_response("done"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.5,
            move |config| {
                let mut profile = config.providers["local"].clone();
                profile.base_url = compactor_url;
                config.providers.insert("compactor".into(), profile);
                config
                    .routing
                    .routes
                    .insert("compactor-route".into(), route_to("compactor"));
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
        let run = harness.runtime.delegate_background(
            Role::Worker,
            "Preserve this original goal".into(),
            RunConfig {
                interactive: true,
                ..Default::default()
            },
        );
        let mut events = through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
        harness.runtime.compact(run).unwrap();
        review_storage.attach(&harness.runtime);
        harness
            .runtime
            .send_message(run, "Continue after this boundary".into())
            .unwrap();
        events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await);
        assert_eq!(
            harness.runtime.wait(run).await.unwrap(),
            AgentRunPhase::Done
        );

        // Both models were asked, once each, and nothing was left unanswered.
        assert_eq!(harness.mock.remaining_scripts(), 0);
        assert_eq!(compactor_mock.remaining_scripts(), 0);
        let on_wire = |mock: &StreamingMockOpenAi| {
            mock.recorded_requests()
                .into_iter()
                .filter(|request| request.path == wire.path())
                .map(|request| request.body)
                .collect::<Vec<_>>()
        };
        let (summaries, agent): (Vec<_>, Vec<_>) = on_wire(&harness.mock)
            .into_iter()
            .partition(is_summary_request);
        assert_eq!(summaries.len(), 1, "the run's own model is asked first");
        let compactor_requests = on_wire(&compactor_mock);
        assert_eq!(compactor_requests.len(), 1);
        assert!(is_summary_request(&compactor_requests[0]));
        assert!(
            compactor_requests[0].to_string().contains("old analysis"),
            "the compactor summarizes the compacted history"
        );

        // The agent requests: two before the boundary, three after it.
        assert_eq!(agent.len(), 5);
        let checkpoint = events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::Compaction(CompactionEvent::Compacted {
                    checkpoint_id,
                    reason: CompactionReason::Manual,
                    summary,
                    ..
                }) => {
                    assert!(summary.contains(COMPACTOR_SUMMARY), "{summary}");
                    Some(checkpoint_id.clone())
                }
                _ => None,
            })
            .expect("one manual compaction with the compactor's summary");
        let protocol = wire.protocol();
        assert_append_only(protocol, &agent[0], &agent[1]).unwrap();
        assert_compaction_transition(protocol, &agent[1], &agent[2], &checkpoint).unwrap();
        assert_append_only(protocol, &agent[2], &agent[3]).unwrap();
        assert_append_only(protocol, &agent[3], &agent[4]).unwrap();
        for key in [
            "model",
            "tools",
            "temperature",
            "top_p",
            "max_output_tokens",
            "reasoning",
            "prompt_cache_key",
        ] {
            for request in &agent[1..] {
                assert_eq!(agent[0].get(key), request.get(key), "{} {key}", wire.path());
            }
        }
        if matches!(wire, Wire::Responses) {
            for request in &agent {
                assert_eq!(request["prompt_cache_key"], run.to_string());
            }
        }

        // Cache accounting of the requests the mock derived from their inputs: the ones after
        // the boundary ride on the new prefix.
        let completed: Vec<(u64, u64)> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    input_tokens,
                    cache_read_tokens,
                    run_id: Some(id),
                    purpose,
                    ..
                }) if id == &run.to_string() && *purpose != Some(RequestPurpose::Compaction) => {
                    Some((*input_tokens, *cache_read_tokens))
                }
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 5, "{completed:?}");
        assert!(completed[1].1 >= completed[0].0, "{completed:?}");
        assert!(completed[3].1 >= completed[2].0, "{completed:?}");
        assert!(completed[4].1 >= completed[3].0, "{completed:?}");
        support::assert_no_unexpected_input(&events);
    }
}
