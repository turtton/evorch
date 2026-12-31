//! What `ask_user` stores about the messages that woke a root reaches no model: the catalog,
//! the sent history and the results stay as they were.
use super::*;
use storage::question_refs::{QuestionRefOrigin, QuestionRefTarget};

fn question() -> Value {
    json!({"title":"choose","questions":[{"heading":"scope","body":"which one?","blocking":false}]})
}

/// The wake refs and the summary's counts of the group the call `id` created.
fn woke(f: &Fixture, id: &str) -> (Vec<QuestionRefTarget>, u32, bool) {
    let group = result(&f.h, id)["group_id"].as_str().unwrap().to_owned();
    let db = storage::Database::open(&f.config).unwrap();
    let refs = db.question_group_refs(&group).unwrap();
    assert!(
        refs.refs
            .iter()
            .all(|entry| entry.origin == QuestionRefOrigin::Wake)
    );
    let summary = db.question_wake_summary(&group).unwrap().value.unwrap();
    let targets = refs.refs.into_iter().map(|entry| entry.target).collect();
    (targets, summary.total, summary.incomplete)
}

#[tokio::test]
async fn asking_after_lane_wakes_and_a_child_message_preserves_wire_prefix() {
    let read = Arc::new(GatedRead {
        started: Notify::new(),
        release: Notify::new(),
        child_started: Notify::new(),
    });
    let mut f = Fixture::new_with_read(Wire::ChatCompletions, read.clone()).await;
    f.finish().await;
    f.report(0, event_bus::LaneStatus::Ready, 1);
    f.report(1, event_bus::LaneStatus::Failed, 2);
    f.h.mock
        .enqueue(vec![call("wake-reports", "ask_user", question())]);
    f.h.mock.enqueue(vec![text_response("asked")]);
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries("cache-delivery-lead")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 2 }
    );
    f.delivered_request().await;
    let (reports, total, _) = woke(&f, "wake-reports");
    assert_eq!(total, 2);
    for (index, seq) in [(0, 1), (1, 1)] {
        assert!(reports.contains(&QuestionRefTarget::LaneReport {
            lane_id: f.lanes[index].clone(),
            seq,
        }));
    }

    // The child's send wakes the lead. Hold the child in that same tool batch until
    // the lead has claimed inbox from the shared FIFO, then hold inbox until the
    // child has consumed its final response. Neither can take the other's script.
    struct ReleaseOnDrop(mock_openai::ResponseGate);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let (gate, arrived) = mock_openai::ResponseGate::new();
    let inbox = ReleaseOnDrop(gate.clone());
    let lead = f.lead.to_string();
    f.h.mock.enqueue(vec![
        call(
            "wake-delegate",
            "delegate",
            json!({"target":{"role":"worker"},"prompt":"send a note"}),
        ),
        call(
            "wake-note",
            "send",
            json!({"run_id":lead,"message":"a note from the child"}),
        )
        .with_extra_tool_call(1, "hold-child", "read", r#"{"index":0}"#),
        call("wake-inbox", "inbox", json!({})).with_gate(gate),
        text_response("note sent"),
        call("wake-message", "ask_user", question()),
        text_response("asked again"),
    ]);
    f.h.runtime
        .send_message(f.lead, "ask a worker".into())
        .unwrap();
    tokio::task::spawn_blocking(move || arrived.recv().unwrap())
        .await
        .unwrap();
    let child = result(&f.h, "wake-delegate")["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    read.release.notify_one();
    assert_eq!(
        f.h.runtime.wait(child.parse().unwrap()).await.unwrap(),
        AgentRunPhase::Done
    );
    drop(inbox);
    // The lead also waits while its worker runs, so the end of the turn this input starts is
    // waited for, not the next idle phase. The previous turn's end may still be unread.
    let mut started = false;
    loop {
        let event = f.h.receiver.recv().await.unwrap();
        started |= matches!(&event.kind, EventKind::Provider(ProviderEvent::RequestStarted { run_id: Some(run_id), .. }) if run_id == &lead);
        let ended = matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. }) if run_id == &lead);
        f.events.push(event);
        if started && ended {
            break;
        }
    }

    let (sources, total, incomplete) = woke(&f, "wake-message");
    assert_eq!(sources, [QuestionRefTarget::Run { run_id: child }]);
    assert_eq!((total, incomplete), (1, false));

    f.followup("ordinary turn after the questions").await;
    let requests = f.requests();
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
    }
    f.verify(0);
    f.h.runtime.cancel(f.lead).unwrap();
    f.h.runtime.wait(f.lead).await.unwrap();
}
