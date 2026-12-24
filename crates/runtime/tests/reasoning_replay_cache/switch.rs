//! A run that moves to another model, or to another profile of the same model: what each
//! destination is sent, that the host record is untouched, and that the new prefix is reused.
use super::*;

async fn waiting_after(rig: &mut Rig, run: RunId, text: &str) -> Vec<Event> {
    rig.runtime.send_message(run, text.into()).unwrap();
    rig.until_waiting(run).await
}

async fn switch_to(
    rig: &mut Rig,
    run: RunId,
    text: &str,
    profile: &str,
    model: &str,
) -> Vec<Event> {
    rig.runtime
        .continue_goal_with_model_update(run, text.into(), interactive(), select(profile, model))
        .unwrap();
    rig.until_waiting(run).await
}

// Two answered requests, then the failing attempts the runtime retries before it falls over: they
// are all the same request.
fn assert_failed_attempts(requests: &[Value]) {
    assert!(requests.len() >= 3, "{}", requests.len());
    for attempt in &requests[3..] {
        assert_eq!(attempt, &requests[2]);
    }
}

fn messages_after_system(request: &Value) -> Vec<Value> {
    request["messages"].as_array().unwrap()[1..].to_vec()
}

fn without_thoughts(messages: Vec<Value>) -> Vec<Value> {
    messages
        .into_iter()
        .map(|mut message| {
            message.as_object_mut().unwrap().remove("reasoning_content");
            message
        })
        .collect()
}

// E3 (i). Given: a DeepSeek run whose head member fails on its third request, with another model
// as the fallback member
// When: the next turn falls over to the other model and the run goes on
// Then: the other model is sent none of DeepSeek's reasoning but the same conversation, the
// failed head request is the only failure, no completed tool call runs again, the saved history
// keeps every block and marker, the cache affinity is unchanged, and the new member's second
// request only appends to its first and reuses it.
#[tokio::test]
async fn a_fallback_to_another_model_drops_deepseek_reasoning_from_its_requests_only() {
    let head = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            calls(DS, "d1", "R1", &[("call-1", 3)]),
            answer(DS, "d2", "R2", "first answer"),
        ],
        vec![DS.into()],
    );
    let fallback = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            answer(OTHER, "o1", "O1", "second answer"),
            answer(OTHER, "o2", "O2", "third answer"),
        ],
        vec![OTHER.into()],
    );
    let config = Rig::config(
        &[
            Prov::new("ds", DS, None, &head),
            Prov::new("o", OTHER, None, &fallback),
        ],
        &["ds", "o"],
    );
    let mut rig = Rig::new(&config);
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), interactive());
    let mut events = rig.until_waiting(run).await;
    let before = rig.saved_messages(run);
    events.extend(waiting_after(&mut rig, run, "second").await);
    events.extend(waiting_after(&mut rig, run, "third").await);
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();

    let head_requests = chat_requests_of(&head);
    assert_failed_attempts(&head_requests);
    assert_eq!(thoughts(&head_requests[2]), some(&["R1", "R2"]));
    let other = chat_requests_of(&fallback);
    assert_eq!(other.len(), 2);
    assert_eq!(other[0]["model"], OTHER);
    assert_eq!(thoughts(&other[0]), vec![None, None]);
    assert_eq!(
        messages_after_system(&other[0]),
        without_thoughts(messages_after_system(&head_requests[2]))
    );
    assert_eq!(
        head_requests[2].get("prompt_cache_key"),
        other[0].get("prompt_cache_key")
    );
    assert_eq!(thoughts(&other[1]), vec![None, None, None]);
    assert_append_only(CacheProtocol::OpenAi, &other[0], &other[1]).unwrap();
    let done = completed(&events);
    assert_eq!(done.len(), 4, "{done:?}");
    assert!(done[3].1 >= done[2].0, "{done:?}");
    support::assert_no_tool_call_redispatched(&events);
    support::assert_no_unexpected_input(&events);
    let after = rig.saved_messages(run);
    assert_eq!(
        serde_json::to_value(&after[..before.len()]).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    support::assert_host_record_keeps_calls(&before, &after, &["call-1"]);
}

// E3 (ii). Given: a DeepSeek run and a Kimi entry set to `omit`
// When: the user selects Kimi for the next message and Kimi answers twice
// Then: Kimi is sent DeepSeek's reasoning (foreign reasoning follows the legacy rule whatever the
// destination's setting), never its own, and the new prefix is reused.
#[tokio::test]
async fn kimi_set_to_omit_still_receives_deepseek_reasoning_but_never_its_own() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            calls(DS, "d1", "R1", &[("call-1", 3)]),
            answer(DS, "d2", "R2", "first answer"),
            answer(KIMI, "k1", "K1", "second answer"),
            answer(KIMI, "k2", "K2", "third answer"),
        ],
        vec![DS.into(), KIMI.into()],
    );
    let config = Rig::config(
        &[
            Prov::new("ds", DS, None, &mock),
            Prov::new("k", KIMI, Some("omit"), &mock),
        ],
        &["ds"],
    );
    let mut rig = Rig::new(&config);
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), interactive());
    let mut events = rig.until_waiting(run).await;
    let before = rig.saved_messages(run);
    events.extend(switch_to(&mut rig, run, "second", "k", KIMI).await);
    events.extend(waiting_after(&mut rig, run, "third").await);
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();

    let requests = chat_requests_of(&mock);
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2]["model"], KIMI);
    assert_eq!(thoughts(&requests[2]), some(&["R1", "R2"]));
    assert_eq!(
        thoughts(&requests[3]),
        vec![Some("R1".to_owned()), Some("R2".to_owned()), None]
    );
    assert_append_only(CacheProtocol::OpenAi, &requests[2], &requests[3]).unwrap();
    let done = completed(&events);
    assert!(done[3].1 >= done[2].0, "{done:?}");
    support::assert_no_tool_call_redispatched(&events);
    support::assert_no_unexpected_input(&events);
    let after = rig.saved_messages(run);
    assert_eq!(
        serde_json::to_value(&after[..before.len()]).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
}

// E3 (iii). Given: a DeepSeek run, and another model whose entry is set to `preserve`
// When: it moves to the other model, answers twice, then returns to DeepSeek
// Then: the other model is never sent DeepSeek's reasoning but is sent its own from its second
// request on, and DeepSeek on return is sent its own again and none of the other model's.
#[tokio::test]
async fn a_round_trip_through_another_model_replays_each_models_own_reasoning_only() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            calls(DS, "d1", "R1", &[("call-1", 3)]),
            answer(DS, "d2", "R2", "first answer"),
            answer(OTHER, "o1", "O1", "second answer"),
            answer(OTHER, "o2", "O2", "third answer"),
            answer(DS, "d3", "D3", "fourth answer"),
            answer(DS, "d4", "D4", "fifth answer"),
        ],
        vec![DS.into(), OTHER.into()],
    );
    let config = Rig::config(
        &[
            Prov::new("ds", DS, None, &mock),
            Prov::new("o", OTHER, Some("preserve"), &mock),
        ],
        &["ds"],
    );
    let mut rig = Rig::new(&config);
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), interactive());
    let mut events = rig.until_waiting(run).await;
    events.extend(switch_to(&mut rig, run, "second", "o", OTHER).await);
    events.extend(waiting_after(&mut rig, run, "third").await);
    events.extend(switch_to(&mut rig, run, "fourth", "ds", DS).await);
    events.extend(waiting_after(&mut rig, run, "fifth").await);
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();

    let requests = chat_requests_of(&mock);
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[2]["model"], OTHER);
    assert_eq!(thoughts(&requests[2]), vec![None, None]);
    assert_eq!(
        thoughts(&requests[3]),
        vec![None, None, Some("O1".to_owned())]
    );
    assert_eq!(requests[4]["model"], DS);
    assert_eq!(
        thoughts(&requests[4]),
        vec![Some("R1".to_owned()), Some("R2".to_owned()), None, None]
    );
    assert_eq!(
        thoughts(&requests[5]),
        vec![
            Some("R1".to_owned()),
            Some("R2".to_owned()),
            None,
            None,
            Some("D3".to_owned())
        ]
    );
    let done = completed(&events);
    assert_eq!(done.len(), 6, "{done:?}");
    for (next, previous) in [(3, 2), (5, 4)] {
        assert_append_only(CacheProtocol::OpenAi, &requests[previous], &requests[next]).unwrap();
        assert!(done[next].1 >= done[previous].0, "{done:?}");
    }
    assert_chain(&requests[..2], &done[..2]);
    support::assert_no_tool_call_redispatched(&events);
    support::assert_no_unexpected_input(&events);
}

// E4. Given: the same DeepSeek model ID on two profiles, the second set to `omit`, as a chain
// When: the first profile fails on its third request and the second takes over, then answers twice
// Then: the second profile's first request keeps the first profile's last successful request as
// its prefix (the strict rule for the same provider and model: reasoning included), what the
// first profile generated is still sent to it, and what it generates itself is not.
#[tokio::test]
async fn a_fallback_to_the_same_model_on_another_profile_keeps_the_strict_prefix() {
    let first = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            calls(DS, "a1", "R1", &[("call-1", 3)]),
            answer(DS, "a2", "R2", "first answer"),
        ],
        vec![DS.into()],
    );
    let second = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            answer(DS, "b1", "B1", "second answer"),
            answer(DS, "b2", "B2", "third answer"),
        ],
        vec![DS.into()],
    );
    let config = Rig::config(
        &[
            Prov::new("a", DS, None, &first),
            Prov::new("b", DS, Some("omit"), &second),
        ],
        &["a", "b"],
    );
    let mut rig = Rig::new(&config);
    let run = rig
        .runtime
        .delegate_background(Role::Worker, "goal".into(), interactive());
    let mut events = rig.until_waiting(run).await;
    events.extend(waiting_after(&mut rig, run, "second").await);
    events.extend(waiting_after(&mut rig, run, "third").await);
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();

    let head = chat_requests_of(&first);
    assert_failed_attempts(&head);
    let next = chat_requests_of(&second);
    assert_eq!(next.len(), 2);
    assert_append_only(CacheProtocol::OpenAi, &head[1], &next[0]).unwrap();
    assert_eq!(next[0]["tools"], head[1]["tools"]);
    assert_eq!(next[0]["messages"][0], head[1]["messages"][0]);
    assert_eq!(thoughts(&next[0]), some(&["R1", "R2"]));
    assert_eq!(
        thoughts(&next[1]),
        vec![Some("R1".to_owned()), Some("R2".to_owned()), None]
    );
    assert_append_only(CacheProtocol::OpenAi, &next[0], &next[1]).unwrap();
    let done = completed(&events);
    assert_eq!(done.len(), 4, "{done:?}");
    assert!(done[3].1 >= done[2].0, "{done:?}");
    support::assert_no_tool_call_redispatched(&events);
    support::assert_no_unexpected_input(&events);
}
