//! The plan reminder is a user message appended at the end of a request the root sends anyway.
//! Each test checks the wire itself (what was sent, in which order, with which tools) and the
//! input-derived mock cache, never the runtime's own bookkeeping.
use super::plan_cache::{add, store, update};
use super::*;

/// The text of the stalled-plan reminder as the runtime defines it.
const STALLED: &str = "[Plan reminder]";

/// `count` reads of the harness's `read` tool from index `start`: each call differs, so the
/// identical-call guard never applies.
fn reads(start: usize, count: usize) -> Vec<ScriptedResponse> {
    (start..start + count).map(read_response).collect()
}

fn reminders(request: &Value) -> Vec<String> {
    user_contents(request)
        .into_iter()
        .filter(|text| text.starts_with(STALLED))
        .collect()
}

/// Every request only appends to the previous one with the same system message and tools,
/// and the mock cache, which is derived from the input it received, reuses all of it.
fn assert_prefix_preserved(h: &Harness, run: RunId, events: &[Event], requests: &[Value]) {
    for request in requests {
        assert_eq!(request["tools"], requests[0]["tools"], "tools and order");
        assert_eq!(request["messages"][0], requests[0]["messages"][0], "system");
        assert_eq!(request["model"], requests[0]["model"]);
    }
    super::plan_cache::verify_root_prefix(h, run, events, requests);
}

fn conversation(h: &Harness, role: Role, thread: &str) -> RunId {
    h.runtime
        .delegate_chat(
            thread,
            role,
            "Inspect and verify changes".into(),
            RunConfig {
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap()
}

/// One manual task (response 1), then reads: the 25th response is the 24th since the change, so
/// request 26 is the one that carries the reminder, once, and nothing repeats it later.
async fn left_for_twenty_four_responses(role: Role, reads_after_make: usize) {
    let mut script = vec![update(
        "make",
        0,
        json!([add("Manual task", "in_progress")]),
    )];
    script.extend(reads(0, reads_after_make));
    script.push(text_response("done"));
    let total = script.len();
    let mut h = harness(script, 1_000_000);
    let (_config, _db) = store(&mut h);
    let run = conversation(&h, role, "plan-reminder");
    let events = through_phase(&mut h.receiver, run, AgentRunPhase::Done).await;
    let requests = chat_requests(&h);
    assert_eq!(
        requests.len(),
        total,
        "no request of its own for the reminder"
    );
    // Responses 2..=25 are the 24 reads after the response that made the plan; the 25th
    // has been received when request 26 (index 25) is prepared.
    for (index, request) in requests.iter().enumerate() {
        let found = reminders(request);
        if index < 25 {
            assert!(found.is_empty(), "request {index} is too early");
        } else {
            assert_eq!(found.len(), 1, "request {index} holds it once: {found:?}");
            assert!(found[0].contains("plan_update with clear as its only operation"));
        }
    }
    let first = &requests[25];
    let last = first["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(last["content"].as_str().unwrap().starts_with(STALLED));
    let before_last =
        &first["messages"].as_array().unwrap()[first["messages"].as_array().unwrap().len() - 2];
    assert_eq!(before_last["role"], "tool", "after the complete tool round");
    assert_prefix_preserved(&h, run, &events, &requests);
    assert_eq!(h.mock.remaining_scripts(), 0);
}

#[tokio::test]
async fn a_worker_conversation_left_for_twenty_four_responses_is_reminded_once() {
    left_for_twenty_four_responses(Role::Worker, 52).await;
}

#[tokio::test]
async fn a_lead_left_for_twenty_four_responses_is_reminded_once() {
    left_for_twenty_four_responses(Role::Orchestrator, 28).await;
}

/// A read, a refused update and a stale one leave the plan as it is; an update that changes it
/// starts the count again from the response that made the change.
#[tokio::test]
async fn only_a_change_of_the_plan_restarts_the_count() {
    let task = format!(
        "{}:1",
        storage::conversation_plan::plan_id_for_thread("plan-reminder-restart")
    );
    let mut script = vec![update(
        "make",
        0,
        json!([add("Manual task", "in_progress")]),
    )];
    script.extend(reads(0, 6));
    // Refused (stale revision) and no-op updates are not changes.
    script.push(update("stale", 0, json!([add("Never", "pending")])));
    script.push(update(
        "noop",
        1,
        json!([{"op":"update","task":{"id":task},"status":"in_progress"}]),
    ));
    script.extend(reads(6, 3));
    // The 12th response is a real change.
    script.push(update(
        "change",
        1,
        json!([{"op":"update","task":{"id":task},"title":"Renamed task"}]),
    ));
    script.extend(reads(9, 26));
    script.push(text_response("done"));
    let mut h = harness(script, 1_000_000);
    let (_config, _db) = store(&mut h);
    let run = conversation(&h, Role::Worker, "plan-reminder-restart");
    let events = through_phase(&mut h.receiver, run, AgentRunPhase::Done).await;
    let requests = chat_requests(&h);
    let first = requests
        .iter()
        .position(|request| !reminders(request).is_empty())
        .expect("a reminder");
    // make (1) + 6 reads + stale + noop + 3 reads = 12 responses, the change is the 13th, and
    // the 24th response after it is the 37th: request 38 (index 37) is the first with it.
    // Counting from the make it would have been request 26.
    assert_eq!(first, 37);
    assert!(requests[first..].iter().all(|r| reminders(r).len() == 1));
    assert_prefix_preserved(&h, run, &events, &requests);
}

/// The turn ends at response 25 and nothing is sent for the reminder; it joins the next request
/// the user's message causes. The task is `pending`: an `in_progress` one is interrupted when
/// the turn ends, which is itself a change of the plan and starts the count again.
#[tokio::test]
async fn a_root_that_waits_past_the_threshold_asks_for_nothing_and_gets_it_with_the_next_input() {
    let mut script = vec![update("make", 0, json!([add("Manual task", "pending")]))];
    script.extend(reads(0, 23));
    script.push(text_response("turn one ends"));
    script.extend([read_response(100), text_response("turn two ends")]);
    let mut h = harness(script, 1_000_000);
    let (_config, _db) = store(&mut h);
    let run = h
        .runtime
        .delegate_chat(
            "plan-reminder-wait",
            Role::Worker,
            "Inspect and verify changes".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert_eq!(chat_requests(&h).len(), 25);
    assert!(chat_requests(&h).iter().all(|r| reminders(r).is_empty()));
    h.runtime
        .send_message(run, "Continue the task".into())
        .unwrap();
    events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await);
    let requests = chat_requests(&h);
    assert_eq!(requests.len(), 27);
    assert_eq!(reminders(&requests[25]).len(), 1);
    let last = requests[25]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert!(last["content"].as_str().unwrap().starts_with(STALLED));
    let before = &requests[25]["messages"].as_array().unwrap()
        [requests[25]["messages"].as_array().unwrap().len() - 2];
    assert_eq!(
        before["content"], "Continue the task",
        "after the user's own message"
    );
    assert_eq!(
        reminders(&requests[26]).len(),
        1,
        "the next request reuses it"
    );
    assert_prefix_preserved(&h, run, &events, &requests);
    h.runtime.cancel(run).unwrap();
    h.runtime.wait(run).await.unwrap();
}

/// The counters are in the run's snapshot: a stopped and restored root continues the count, and
/// its first request after the restore (which may retry a saved input or change the tools)
/// carries nothing; the reminder follows with the next one.
#[tokio::test]
async fn the_count_survives_a_restore_and_the_first_request_after_it_is_left_alone() {
    let mut script = vec![update("make", 0, json!([add("Manual task", "pending")]))];
    script.extend(reads(0, 23));
    script.push(text_response("turn one ends"));
    script.extend([read_response(100), text_response("turn two ends")]);
    let mut h = harness(script, 1_000_000);
    let (config, db) = store(&mut h);
    let cfg = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = h
        .runtime
        .delegate_chat(
            "plan-reminder-restore",
            Role::Worker,
            "Inspect and verify changes".into(),
            cfg.clone(),
        )
        .unwrap();
    let mut events = through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    h.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Stopped).await);
    recompose_runtime(&mut h, &config, Some(&db));
    h.runtime.resume_chat(run, cfg).unwrap();
    events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await);
    h.runtime
        .send_message(run, "Continue the task".into())
        .unwrap();
    events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await);
    let requests = chat_requests(&h);
    assert_eq!(requests.len(), 27);
    assert!(
        reminders(&requests[25]).is_empty(),
        "first request after the restore"
    );
    assert_eq!(reminders(&requests[26]).len(), 1, "the count was kept");
    assert_prefix_preserved(&h, run, &events, &requests);
    h.runtime.cancel(run).unwrap();
    h.runtime.wait(run).await.unwrap();
}

/// A child never gets one, however long it works: it has no plan tools.
#[tokio::test]
async fn a_delegated_child_is_never_reminded() {
    let mut script = vec![
        update("make", 0, json!([add("Manual task", "in_progress")])),
        ScriptedResponse::tool_call(
            "delegate",
            MODEL,
            0,
            "delegate",
            "delegate",
            [json!({"target":{"role":"worker"},"prompt":"Long job"}).to_string()],
        ),
    ];
    // The child's turns: 30 reads, then its answer.
    script.extend((0..30).map(read_response));
    script.push(text_response("child done"));
    script.push(text_response("lead done"));
    let mut h = harness(script, 1_000_000);
    let (_config, _db) = store(&mut h);
    let run = conversation(&h, Role::Orchestrator, "plan-reminder-child");
    let events = through_phase(&mut h.receiver, run, AgentRunPhase::Done).await;
    let requests = chat_requests(&h);
    assert_eq!(requests.len(), 2 + 31 + 1);
    assert!(requests.iter().all(|request| reminders(request).is_empty()));
    let _ = events;
}

/// A reminder that was added stays in the saved history through a stop and a restore, and is
/// not added again after either that or a compaction: what was said is kept with the run, not
/// recomputed from the history.
#[tokio::test]
async fn a_given_reminder_is_neither_lost_nor_repeated_by_a_restore_or_a_compaction() {
    let review = support::ReviewStorage::new();
    let mut script = vec![update("make", 0, json!([add("Manual task", "pending")]))];
    script.extend(reads(0, 23));
    script.push(text_response("turn one ends"));
    script.extend([read_response(100), text_response("turn two ends")]);
    script.extend([read_response(101), text_response("turn three ends")]);
    script.extend([read_response(102), text_response("turn four ends")]);
    let mut h = harness(script, 1_000_000);
    let (config, db) = store(&mut h);
    let cfg = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = h
        .runtime
        .delegate_chat(
            "plan-reminder-kept",
            Role::Worker,
            "Inspect and verify changes".into(),
            cfg.clone(),
        )
        .unwrap();
    let mut events = through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    for turn in ["Second turn", "Third turn"] {
        if turn == "Third turn" {
            h.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
            events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Stopped).await);
            recompose_runtime(&mut h, &config, Some(&db));
            h.runtime.resume_chat(run, cfg.clone()).unwrap();
            events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await);
        }
        h.runtime.send_message(run, turn.into()).unwrap();
        events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await);
    }
    let before_compaction = chat_requests(&h);
    assert_eq!(before_compaction.len(), 29);
    assert!(reminders(&before_compaction[24]).is_empty());
    for (index, request) in before_compaction.iter().enumerate().skip(25) {
        assert_eq!(reminders(request).len(), 1, "request {index}");
    }
    review.attach(&h.runtime);
    h.runtime.compact(run).unwrap();
    h.runtime.send_message(run, "Fourth turn".into()).unwrap();
    events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await);
    let requests = chat_requests(&h);
    assert_eq!(requests.len(), 31, "no request of its own for anything");
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Compaction(CompactionEvent::Compacted { .. })
    )));
    for request in &requests[29..] {
        assert!(reminders(request).len() <= 1, "never a second reminder");
    }
    let tail = requests[29]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert!(
        !tail["content"]
            .as_str()
            .is_some_and(|text| text.starts_with(STALLED)),
        "nothing was added after the compaction: {tail}"
    );
    h.runtime.cancel(run).unwrap();
    h.runtime.wait(run).await.unwrap();
}

/// The empty-plan reminder as the runtime defines it.
const EMPTY: &str = "[Plan reminder] Two assignments started while the plan was empty.";

fn delegation(id: &str, prompt: &str, leaf: Option<&str>) -> ScriptedResponse {
    let mut input = json!({"target":{"role":"worker"},"prompt":prompt});
    if let Some(leaf) = leaf {
        input["plan_task_id"] = json!(leaf);
    }
    ScriptedResponse::tool_call(id, MODEL, 0, id, "delegate", [input.to_string()])
}

/// A `delegate` that names no leaf adds nothing to the plan, so two such starts leave it empty and
/// raise the empty-plan reminder: once, as the last user message of the first request of the
/// root after the second start, never in a request of a child, on a wire that only appends.
#[tokio::test]
async fn two_delegations_without_a_leaf_leave_the_plan_empty_and_raise_the_empty_plan_reminder() {
    let script = vec![
        delegation("first", "First change", None),
        text_response("First done"),
        delegation("second", "Second change", None),
        text_response("Second done"),
        text_response("All done"),
    ];
    let mut h = harness(script, 1_000_000);
    let (_config, _db) = store(&mut h);
    let run = conversation(&h, Role::Orchestrator, "plan-reminder-delegates");
    let events = through_phase(&mut h.receiver, run, AgentRunPhase::Done).await;
    let requests = chat_requests(&h);
    assert_eq!(requests.len(), 5);
    assert_eq!(h.mock.remaining_scripts(), 0);
    let plan = h
        .runtime
        .conversation_plan_summary("plan-reminder-delegates")
        .unwrap();
    assert_eq!((plan.progress.node_count, plan.revision), (0, 0));
    let issuer = |index: usize| {
        events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    run_id: Some(id), ..
                }) => Some(id.clone()),
                _ => None,
            })
            .nth(index)
            .unwrap()
    };
    let root: Vec<usize> = (0..5).filter(|n| issuer(*n) == run.to_string()).collect();
    assert_eq!(root, [0, 2, 4], "a child answers each of the others");
    let seen: Vec<usize> = (0..5)
        .filter(|n| {
            user_contents(&requests[*n])
                .iter()
                .any(|t| t.starts_with(EMPTY))
        })
        .collect();
    assert_eq!(
        seen,
        [4],
        "once, in the root's request after the second start"
    );
    let last = user_contents(&requests[4]);
    assert!(
        last.last().unwrap().starts_with(EMPTY),
        "the last user message"
    );
    assert_eq!(
        last.iter()
            .filter(|t| t.starts_with("[Plan reminder]"))
            .count(),
        1
    );
    for (before, next) in [(0, 2), (2, 4)] {
        assert_eq!(
            requests[next]["tools"], requests[0]["tools"],
            "tools and order"
        );
        assert_append_only(h.wire.protocol(), &requests[before], &requests[next]).unwrap();
    }
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), 3);
    assert!(
        usage[1].1 >= usage[0].0 && usage[2].1 >= usage[1].0,
        "{usage:?}"
    );
    assert!(events.iter().all(|e| !matches!(&e.kind,
        EventKind::Diagnostic(d) if d.code == "CacheRegression")));
}

/// Naming a leaf with `plan_task_id` follows it, so the plan is not empty and no reminder arises.
#[tokio::test]
async fn two_delegations_that_name_a_leaf_leave_a_plan_that_is_not_empty_and_no_reminder() {
    let leaf = |n: u32| {
        format!(
            "{}:{n}",
            storage::conversation_plan::plan_id_for_thread("plan-reminder-named")
        )
    };
    let script = vec![
        update(
            "seed",
            0,
            json!([add("First leaf", "pending"), add("Second leaf", "pending")]),
        ),
        delegation("first", "First change", Some(&leaf(1))),
        text_response("First done"),
        delegation("second", "Second change", Some(&leaf(2))),
        text_response("Second done"),
        text_response("All done"),
    ];
    let mut h = harness(script, 1_000_000);
    let (_config, _db) = store(&mut h);
    let run = conversation(&h, Role::Orchestrator, "plan-reminder-named");
    let _ = through_phase(&mut h.receiver, run, AgentRunPhase::Done).await;
    let requests = chat_requests(&h);
    assert_eq!(requests.len(), 6);
    assert!(requests.iter().all(|request| {
        !request.to_string().contains(STALLED)
            && !request.to_string().contains("Two assignments started")
    }));
    let plan = h
        .runtime
        .conversation_plan_summary("plan-reminder-named")
        .unwrap();
    assert_eq!(plan.progress.node_count, 2);
}
