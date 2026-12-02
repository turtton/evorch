//! A root whose plan reminder is already due when it is restored. The restore may change the
//! tools (a tools-only, one-request cache boundary) or retry a saved input, so its first
//! request carries nothing new: the history, the ToolResults and the affinity stay as sent and
//! only the catalog differs. The reminder joins the first ordinary request after the first
//! successful response, once, and the request after that reuses it as part of the prefix.
//! Only the catalog of the predecessor is emulated, as in the other catalog scenarios; the
//! counters, the snapshot, the encoding, the HTTP and the input-derived cache are production.
use super::plan_description::chat_requests_on;
use super::*;

/// What a request sent before the restart held: a `plan_read`, the plan, 22 more reads, one
/// ordinary read and the final text: 26 accepted responses, 24 of them after the plan was made.
pub(super) const PREDECESSOR_REQUESTS: usize = 26;

const REMINDER: &str = "[Plan reminder]";

/// The responses between the predecessor's first `plan_read` and its ordinary `read`: the plan
/// gets a manual leaf, then the root only reads it. Each read differs, so the identical-call
/// guard never applies.
pub(super) fn predecessor_responses() -> Vec<ScriptedResponse> {
    let mut script = vec![super::super::plan_cache::update(
        "make-plan",
        0,
        json!([super::super::plan_cache::add("Manual task", "pending")]),
    )];
    script.extend((1..=22).map(|limit| {
        ScriptedResponse::tool_call(
            &format!("response-reads-{limit}"),
            MODEL,
            0,
            &format!("plan-reads-{limit}"),
            "plan_read",
            [json!({"view":"tree","limit":limit}).to_string()],
        )
    }));
    script
}

fn history(wire: Wire) -> &'static str {
    if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    }
}

fn reminders(request: &Value, wire: Wire) -> usize {
    request[history(wire)].to_string().matches(REMINDER).count()
}

/// `requests[boundary]` is the successor's first request, with the changed catalog. It holds no
/// reminder, though one was due; the next request holds it once, as its last item; every later
/// request still holds that one and no second.
pub(super) fn assert_due_after_the_boundary(wire: Wire, requests: &[Value], boundary: usize) {
    let key = history(wire);
    for (index, request) in requests.iter().enumerate().take(boundary + 1) {
        assert_eq!(reminders(request, wire), 0, "request {index} is too early");
    }
    let first = requests[boundary + 1][key].as_array().unwrap();
    assert_eq!(reminders(&requests[boundary + 1], wire), 1);
    assert!(
        first.last().unwrap().to_string().contains(REMINDER),
        "the reminder is the last item: {}",
        first.last().unwrap()
    );
    let before = requests[boundary][key].as_array().unwrap();
    assert_eq!(
        &first[..before.len()],
        &before[..],
        "everything sent at the boundary stays as sent"
    );
    assert_eq!(
        requests[boundary + 1]["tools"],
        requests[boundary]["tools"],
        "the reminder is not a second tools change"
    );
    assert_eq!(
        requests[boundary + 1]["prompt_cache_key"],
        requests[0]["prompt_cache_key"]
    );
    for pair in requests[boundary + 1..].windows(2) {
        assert_eq!(reminders(&pair[1], wire), 1, "never a second reminder");
        let sent = pair[0][key].as_array().unwrap();
        assert_eq!(&pair[1][key].as_array().unwrap()[..sent.len()], &sent[..]);
    }
}

#[tokio::test]
async fn non_handoff_restart_with_a_due_reminder_on_chat_completions() {
    non_handoff(Wire::ChatCompletions).await;
}

#[tokio::test]
async fn non_handoff_restart_with_a_due_reminder_on_responses() {
    non_handoff(Wire::Responses).await;
}

#[tokio::test]
async fn non_handoff_restart_with_a_due_reminder_on_codex() {
    non_handoff(Wire::Codex).await;
}

async fn non_handoff(wire: Wire) {
    let mut script = vec![super::plan_description::sent_call()];
    script.extend(predecessor_responses());
    // The planned scenario has an ordinary `read` here; this one has one more plan read.
    script.push(ScriptedResponse::tool_call(
        "response-reads-23",
        MODEL,
        0,
        "plan-reads-23",
        "plan_read",
        [json!({"view":"tree","limit":23}).to_string()],
    ));
    script.extend([
        text_response("saved"),
        text_response("resumed"),
        text_response("reminded"),
        text_response("reuse"),
    ]);
    let h = harness_with_wire(
        wire,
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("plan-reminder-due.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        plan_description: true,
        ..Default::default()
    });
    let (old, _, mut old_receiver) = process_with_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        Some(predecessor.clone()),
    );
    let conversation = || RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = old
        .delegate_chat(
            "plan-reminder-due",
            Role::Worker,
            "Keep the plan result".into(),
            conversation(),
        )
        .unwrap();
    let mut events = through_phase(&mut old_receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut old_receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    assert_eq!(
        chat_requests_on(&h, wire).len(),
        PREDECESSOR_REQUESTS,
        "the predecessor's requests: its final text is the last"
    );

    let (new, _, mut receiver) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    new.resume_chat(run, conversation()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    for message in [
        "Continue after the catalog update",
        "An ordinary request",
        "Verify prefix reuse",
    ] {
        new.send_message(run, message.into()).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    }
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = chat_requests_on(&h, wire);
    let boundary = PREDECESSOR_REQUESTS;
    assert_eq!(requests.len(), boundary + 3);
    let successor = predecessor.successor_tools.lock().unwrap();
    super::plan_description::assert_transition(
        wire,
        &requests,
        boundary,
        &super::nullable_oracle::predecessor(super::plan_description::old_tools(&successor)),
        &successor,
    );
    assert_due_after_the_boundary(wire, &requests, boundary);
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert!(usage[boundary].1 < usage[boundary - 1].0, "a cold boundary");
    assert_eq!(usage[boundary + 1].1, usage[boundary].0);
    assert_eq!(
        usage[boundary + 2].1,
        usage[boundary + 1].0,
        "the prefix with the reminder is reused"
    );
    assert_eq!(h.mock.remaining_scripts(), 0);
}

/// Only a different build may change the catalog; a same-build restart refuses it before any
/// request, so it has no reminder to show.
async fn planned(wire: Wire) {
    recover_case(false, true, true, false, wire, SchemaCase::PlanReminderDue).await;
}

#[tokio::test]
async fn planned_handoff_with_a_due_reminder_on_chat_completions() {
    planned(Wire::ChatCompletions).await;
}

#[tokio::test]
async fn planned_handoff_with_a_due_reminder_on_responses() {
    planned(Wire::Responses).await;
}

#[tokio::test]
async fn planned_handoff_with_a_due_reminder_on_codex() {
    planned(Wire::Codex).await;
}
