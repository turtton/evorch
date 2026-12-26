//! One model ID across turns: tool loops with parallel calls, configuration reloads, restarts and
//! continuation of an ended chat.
use super::*;

fn saved_reasoning(messages: &[providers::Message]) -> Vec<(String, Option<(String, String)>)> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            providers::ContentBlock::Reasoning { text, replay } => Some((
                text.clone(),
                replay
                    .as_ref()
                    .map(|marker| (marker.model.clone(), marker.decision.as_str().to_owned())),
            )),
            _ => None,
        })
        .collect()
}

fn marked(text: &str, model: &str, decision: &str) -> (String, Option<(String, String)>) {
    (text.into(), Some((model.into(), decision.into())))
}

// E7. Given: a DeepSeek run whose turn makes parallel tool calls, then a second tool round
// When: it answers and the user sends another message
// Then: every request carries the reasoning of every earlier assistant message, tool calls and
// their results keep their ids and order, each request only appends to the previous one and
// reuses it from the cache, and the saved record marks each block with DeepSeek and `preserve`.
#[tokio::test]
async fn a_deepseek_tool_loop_replays_the_reasoning_of_every_assistant_message() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            calls(DS, "r1", "R1", &[("call-a", 3), ("call-b", 4)]),
            calls(DS, "r2", "R2", &[("call-c", 5)]),
            answer(DS, "r3", "R3", "first answer"),
            answer(DS, "r4", "R4", "second answer"),
        ],
        vec![DS.into()],
    );
    let config = Rig::config(&[Prov::new("ds", DS, None, &mock)], &["ds"]);
    let mut rig = Rig::new(&config);
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), interactive());
    let mut events = rig.until_waiting(run).await;
    rig.runtime.send_message(run, "next".into()).unwrap();
    events.extend(rig.until_waiting(run).await);
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();

    let requests = chat_requests_of(&mock);
    assert_eq!(requests.len(), 4);
    assert_eq!(thoughts(&requests[0]), vec![]);
    assert_eq!(thoughts(&requests[1]), some(&["R1"]));
    assert_eq!(thoughts(&requests[2]), some(&["R1", "R2"]));
    assert_eq!(thoughts(&requests[3]), some(&["R1", "R2", "R3"]));
    let messages = requests[3]["messages"].as_array().unwrap();
    let first_calls = messages
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    let call_ids: Vec<_> = first_calls["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["id"].as_str().unwrap())
        .collect();
    assert_eq!(call_ids, ["call-a", "call-b"]);
    let results: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(results, ["call-a", "call-b", "call-c"]);
    assert_chain(&requests, &completed(&events));
    support::assert_no_unexpected_input(&events);
    assert_eq!(
        saved_reasoning(&rig.saved_messages(run)),
        [
            marked("R1", DS, "preserve"),
            marked("R2", DS, "preserve"),
            marked("R3", DS, "preserve"),
            marked("R4", DS, "preserve"),
        ]
    );
}

async fn restart_and_resume(rig: &mut Rig, config: &Config, run: RunId) -> Vec<Event> {
    rig.restart(config);
    rig.runtime.resume_chat(run, interactive()).unwrap();
    rig.until_waiting(run).await
}

async fn turn(rig: &mut Rig, run: RunId, text: &str) -> Vec<Event> {
    rig.runtime.send_message(run, text.into()).unwrap();
    rig.until_waiting(run).await
}

// E2 (a)(b). Given: a model whose setting changes between turns (DeepSeek preserve → omit, an
// unlisted model omit → preserve) and a process restart right after the reload
// When: it generates before the change, after it, and once more
// Then: the setting applies only to what is generated after it, what was generated before keeps
// its recorded decision across the reload and the restart, and every request only appends to the
// previous one and reuses it from the cache.
#[tokio::test]
async fn a_changed_setting_applies_only_to_reasoning_generated_afterwards() {
    for (model, before, after, expected) in [
        // The expected thoughts of requests 1..=4 (the first holds no assistant message).
        (
            DS,
            None,
            Some("omit"),
            [
                vec![],
                some(&["T1"]),
                some(&["T1", "T2"]),
                vec![Some("T1".to_owned()), Some("T2".to_owned()), None],
            ],
        ),
        (
            OTHER,
            None,
            Some("preserve"),
            [
                vec![],
                vec![None],
                vec![None, None],
                vec![None, None, Some("T3".to_owned())],
            ],
        ),
    ] {
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![
                calls(model, "a1", "T1", &[("call-1", 3)]),
                answer(model, "a2", "T2", "done one"),
                answer(model, "a3", "T3", "done two"),
                answer(model, "a4", "T4", "done three"),
            ],
            vec![model.into()],
        );
        let before_config = Rig::config(&[Prov::new("p", model, before, &mock)], &["p"]);
        let after_config = Rig::config(&[Prov::new("p", model, after, &mock)], &["p"]);
        let mut rig = Rig::new(&before_config);
        let run = rig
            .runtime
            .delegate_background(Role::Worker, "goal".into(), interactive());
        let mut events = rig.until_waiting(run).await;

        rig.replace(&after_config);
        events.extend(restart_and_resume(&mut rig, &after_config, run).await);
        events.extend(turn(&mut rig, run, "second").await);
        events.extend(turn(&mut rig, run, "third").await);
        rig.runtime.cancel(run).unwrap();
        rig.runtime.wait(run).await.unwrap();

        let requests = chat_requests_of(&mock);
        assert_eq!(requests.len(), 4, "{model}");
        for (request, expected) in requests.iter().zip(expected) {
            assert_eq!(thoughts(request), expected, "{model}");
        }
        assert_chain(&requests, &completed(&events));
        support::assert_no_unexpected_input(&events);
        let (decision_before, decision_after) = if model == DS {
            ("preserve", "omit")
        } else {
            ("omit", "preserve")
        };
        assert_eq!(
            saved_reasoning(&rig.saved_messages(run)),
            [
                marked("T1", model, decision_before),
                marked("T2", model, decision_before),
                marked("T3", model, decision_after),
                marked("T4", model, decision_after),
            ],
            "{model}"
        );
    }
}

// E2 (c). Given: a DeepSeek request in flight when the configuration is reloaded to `omit`
// When: its response arrives, and the run later continues after a restart
// Then: the response was processed by the client generation that sent the request, so its
// reasoning is recorded with that generation's decision (`preserve`) and is replayed; what the
// reloaded client generates is recorded `omit` and is not.
#[tokio::test]
async fn a_response_in_flight_during_a_reload_keeps_the_decision_of_the_sending_generation() {
    let (gate, arrival) = mock_openai::ResponseGate::new();
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            calls(DS, "c1", "T1", &[("call-1", 3)]).with_gate(gate.clone()),
            answer(DS, "c2", "T2", "done one"),
            answer(DS, "c3", "T3", "done two"),
        ],
        vec![DS.into()],
    );
    let before = Rig::config(&[Prov::new("p", DS, None, &mock)], &["p"]);
    let omit = Rig::config(&[Prov::new("p", DS, Some("omit"), &mock)], &["p"]);
    let mut rig = Rig::new(&before);
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), interactive());
    tokio::task::spawn_blocking(move || arrival.recv())
        .await
        .unwrap()
        .unwrap();
    rig.replace(&omit);
    gate.release();
    let mut events = rig.until_waiting(run).await;
    events.extend(restart_and_resume(&mut rig, &omit, run).await);
    events.extend(turn(&mut rig, run, "second").await);
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();

    let requests = chat_requests_of(&mock);
    assert_eq!(requests.len(), 3);
    assert_eq!(thoughts(&requests[1]), some(&["T1"]));
    assert_eq!(thoughts(&requests[2]), vec![Some("T1".to_owned()), None]);
    assert_chain(&requests, &completed(&events));
    assert_eq!(
        saved_reasoning(&rig.saved_messages(run)),
        [
            marked("T1", DS, "preserve"),
            marked("T2", DS, "omit"),
            marked("T3", DS, "omit"),
        ]
    );
}

fn without_thoughts(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .cloned()
        .map(|mut message| {
            message.as_object_mut().unwrap().remove("reasoning_content");
            message
        })
        .collect()
}

// E5. Given: a DeepSeek chat that ended after a tool loop and a final answer
// When: it is continued with a new message, (i) explicitly on another model, (ii) on DeepSeek
// Then: (ii) the first request is the last sent request, plus the final answer with its
// reasoning, plus the new message; (i) the other model is sent none of DeepSeek's reasoning.
// Either way the saved history is untouched, the run's next request only appends to the
// continuation's first one and reuses it from the cache.
#[tokio::test]
async fn continuing_an_ended_chat_replays_reasoning_only_to_the_model_that_generated_it() {
    for other in [false, true] {
        let next = if other { OTHER } else { DS };
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![
                calls(DS, "t1", "R1", &[("call-1", 3)]),
                answer(DS, "t2", "R2", "first answer"),
                calls(next, "t3", "R3", &[("call-2", 4)]),
                answer(next, "t4", "R4", "second answer"),
            ],
            vec![DS.into(), OTHER.into()],
        );
        let config = Rig::config(
            &[
                Prov::new("ds", DS, None, &mock),
                Prov::new("o", OTHER, None, &mock),
            ],
            &["ds"],
        );
        let mut rig = Rig::new(&config);
        let run = rig
            .runtime
            .delegate_background(Role::Worker, "goal".into(), interactive());
        let mut events = rig.until_waiting(run).await;
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        events.extend(through_phase(&mut rig.events, run, AgentRunPhase::Stopped).await);
        rig.runtime.wait(run).await.unwrap();
        let before = rig.saved_messages(run);

        let update = if other {
            select("o", OTHER)
        } else {
            runtime::ModelPreferenceUpdate::Keep
        };
        rig.runtime
            .continue_goal_with_model_update(run, "continue".into(), interactive(), update)
            .unwrap();
        events.extend(rig.until_waiting(run).await);
        rig.runtime.cancel(run).unwrap();
        rig.runtime.wait(run).await.unwrap();

        let requests = chat_requests_of(&mock);
        assert_eq!(requests.len(), 4, "other={other}");
        let mut expected: Vec<Value> = requests[1]["messages"].as_array().unwrap().clone();
        expected.push(
            json!({"role": "assistant", "content": "first answer", "reasoning_content": "R2"}),
        );
        expected.push(json!({"role": "user", "content": "continue"}));
        let first = requests[2]["messages"].as_array().unwrap();
        if other {
            assert_eq!(requests[2]["model"], OTHER);
            assert_eq!(
                thoughts(&requests[2]),
                vec![None, None],
                "none is sent to another model"
            );
            // Only the System message may be rebuilt for the new member.
            assert_eq!(first[1..], without_thoughts(&expected[1..])[..]);
            assert_append_only(CacheProtocol::OpenAi, &requests[2], &requests[3]).unwrap();
            let completed = completed(&events);
            assert!(completed[3].1 >= completed[2].0, "{completed:?}");
        } else {
            assert_eq!(*first, expected);
            assert_eq!(thoughts(&requests[2]), some(&["R1", "R2"]));
            assert_chain(&requests, &completed(&events));
        }
        assert_eq!(thoughts(&requests[3]).len(), 3);
        support::assert_no_unexpected_input(&events);
        let after = rig.saved_messages(run);
        assert_eq!(
            serde_json::to_value(&after[..before.len()]).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "the saved history is not rewritten"
        );
    }
}
