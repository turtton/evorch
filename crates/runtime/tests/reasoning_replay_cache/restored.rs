use super::*;

/// An assistant turn that thinks and calls `read`, and the user turn that answers the call.
fn reasoning_turn(
    call: &str,
    thought: &str,
    replay: Option<(&str, &str)>,
) -> [providers::Message; 2] {
    let mut reasoning = json!({"type": "reasoning", "text": thought});
    if let Some((model, decision)) = replay {
        reasoning["replay"] = json!({"model": model, "decision": decision});
    }
    [
        serde_json::from_value(json!({"role": "assistant", "content": [
            reasoning,
            {"type": "tool_use", "id": call, "name": "read", "input": {"index": 0}},
        ]}))
        .unwrap(),
        serde_json::from_value(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_call_id": call,
             "content": [{"type": "text", "text": "earlier result"}], "is_error": false},
        ]}))
        .unwrap(),
    ]
}

// E9. Given: a saved history that holds four reasoning turns, saved by this model with
// `preserve` (R_KEEP), by this model with `omit` (R_OMIT), by another model (R_OTHER) and before
// markers existed (R_LEGACY), and an entry for this model that is now `omit`
// When: a new process restores it from the store and continues the run
// Then: the first request carries only R_KEEP (the decision recorded when it was generated is
// kept, the setting concerns only what is generated from now on, and the other two follow the
// legacy rule for this model, which sends nothing), every call stays paired with its result, and
// the continuation's requests append to each other and reuse the cache.
#[tokio::test]
async fn a_restored_history_sends_each_recorded_reasoning_under_its_own_decision() {
    assert!(
        !providers::reasoning_replay::legacy(OTHER),
        "the mock model must not be a legacy-rule model for this test to prove anything"
    );
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::text_stream("s", OTHER, ["seeded"]),
            calls(OTHER, "c1", "T1", &[("call-1", 3)]),
            calls(OTHER, "c2", "T2", &[("call-2", 4)]),
            answer(OTHER, "c3", "T3", "done"),
        ],
        vec![OTHER.into()],
    );
    let config = Rig::config(&[Prov::new("p", OTHER, Some("omit"), &mock)], &["p"]);
    let mut rig = Rig::new(&config);
    let name = RunConfig {
        name: Some("chat:Worker:seeded".into()),
        ..Default::default()
    };
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), name);
    through_phase(&mut rig.events, run, AgentRunPhase::Done).await;
    rig.runtime.wait(run).await.unwrap();

    let mut record = storage::Database::open(&rig.storage_config)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .expect("the run was saved");
    let mut saved: Vec<providers::Message> = serde_json::from_str(&record.messages_json).unwrap();
    for turn in [
        reasoning_turn("t-keep", "R_KEEP", Some((OTHER, "preserve"))),
        reasoning_turn("t-omit", "R_OMIT", Some((OTHER, "omit"))),
        reasoning_turn("t-other", "R_OTHER", Some(("different-model", "preserve"))),
        reasoning_turn("t-legacy", "R_LEGACY", None),
    ] {
        saved.extend(turn);
    }
    record.messages_json = serde_json::to_string(&saved).unwrap();
    rig.storage.handle().upsert_run_context(&record).unwrap();
    rig.restart(&config);

    let continued = rig
        .runtime
        .delegate_chat(
            "seeded",
            Role::Worker,
            "followup".into(),
            RunConfig::default(),
        )
        .unwrap();
    let events = through_phase(&mut rig.events, continued, AgentRunPhase::Done).await;
    rig.runtime.wait(continued).await.unwrap();

    let requests = chat_requests_of(&mock);
    assert_eq!(requests.len(), 4);
    let continuation = &requests[1..];
    let usage = completed(&events);
    assert_chain(continuation, &usage);
    for index in 1..usage.len() {
        let (input, cached) = usage[index];
        assert_eq!(cached, usage[index - 1].0, "request {index}: {usage:?}");
        assert!(input > cached && cached > 0, "request {index}: {usage:?}");
    }
    for event in &events {
        if let EventKind::Diagnostic(diagnostic) = &event.kind {
            assert_ne!(diagnostic.code, "CacheRegression", "{diagnostic:?}");
        }
    }
    support::assert_no_unexpected_input(&events);

    let messages = continuation[0]["messages"].as_array().unwrap();
    let start = messages
        .iter()
        .position(|message| message["tool_calls"][0]["id"] == "t-keep")
        .expect("the saved turns are sent");
    let tail = &messages[start..start + 8];
    for (index, call) in ["t-keep", "t-omit", "t-other", "t-legacy"]
        .into_iter()
        .enumerate()
    {
        let (assistant, result) = (&tail[2 * index], &tail[2 * index + 1]);
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["tool_calls"][0]["id"], call);
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], call);
    }
    let thoughts: Vec<Option<&str>> = tail
        .iter()
        .step_by(2)
        .map(|message| message["reasoning_content"].as_str())
        .collect();
    assert_eq!(thoughts, [Some("R_KEEP"), None, None, None]);
}
