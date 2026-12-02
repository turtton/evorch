//! A lane notice an older build left undecodable must not strand the lead's `wait` after
//! a cold restart: the decodable notices of the same destination still wake it.
use super::*;

const LEGACY_REVISION: u32 = 11;
const CURRENT_REVISION: u32 = 12;

fn is_wait_tool_idle(event: &Event, lead: RunId) -> bool {
    matches!(
        &event.kind,
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Waiting,
            waiting: Some(event_bus::WaitingCause::WaitTool { .. }),
            ..
        }) if run_id == &lead.to_string()
    )
}

fn receipts_of(config: &storage::StorageConfig, notification_id: &str) -> i64 {
    rusqlite::Connection::open(&config.db_path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.notification_id')=?1",
            [notification_id],
            |r| r.get(0),
        )
        .unwrap()
}

fn state_of(config: &storage::StorageConfig, lane_id: &str) -> (String, String) {
    rusqlite::Connection::open(&config.db_path)
        .unwrap()
        .query_row(
            "SELECT notification_id,state FROM lane_notifications WHERE lane_id=?1 AND event_kind='ready'",
            [lane_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

#[tokio::test]
async fn a_waiting_lead_after_a_cold_restart_wakes_on_the_decodable_notice_and_skips_the_legacy_one()
 {
    let mut f = Fixture::new_with_wire(Wire::Responses).await;
    f.followup("work before the restart").await;
    let before = f.requests().last().unwrap().clone();
    assert!(!before["prompt_cache_key"].as_str().unwrap().is_empty());
    f.h.runtime
        .stop(f.lead, runtime::StopScope::SelfOnly)
        .unwrap();
    f.events
        .extend(through_phase(&mut f.h.receiver, f.lead, AgentRunPhase::Stopped).await);
    f.h.runtime.wait(f.lead).await.unwrap();
    for run in f.h.runtime.list_agents() {
        if run.run_id != f.lead {
            f.h.runtime.cancel(run.run_id).unwrap();
            f.h.runtime.wait(run.run_id).await.unwrap();
        }
    }
    restart_runtime(&mut f.h, &f.config, &f.store);

    // Two Ready reports land while no host is bound. The first one is stored the way the
    // build before `request_revision` stored it.
    f.report(0, event_bus::LaneStatus::Ready, LEGACY_REVISION);
    f.report(1, event_bus::LaneStatus::Ready, CURRENT_REVISION);
    f.sql(&format!(
        "UPDATE lane_notifications SET payload=json_remove(payload,'$.kind.request_revision') WHERE lane_id='{}' AND event_kind='ready'",
        f.lanes[0]
    ));
    let (legacy_id, _) = state_of(&f.config, &f.lanes[0]);
    let (current_id, _) = state_of(&f.config, &f.lanes[1]);

    // The lead is restored explicitly and parks in `wait {}`.
    f.h.runtime.resume_chat(f.lead, chat_authority()).unwrap();
    f.events
        .extend(through_phase(&mut f.h.receiver, f.lead, AgentRunPhase::Waiting).await);
    f.h.mock.enqueue(vec![
        call("lead-wait", "wait", json!({})),
        text_response("woken by the lane notice"),
    ]);
    f.h.runtime
        .send_message(f.lead, "wait for the lanes".into())
        .unwrap();
    loop {
        let event = f.h.receiver.recv().await.unwrap();
        let parked = is_wait_tool_idle(&event, f.lead);
        f.events.push(event);
        if parked {
            break;
        }
    }
    let waiting_requests = f.requests().len();
    assert_eq!(f.host.restores.load(Ordering::SeqCst), 0);

    // The cancelled lane roots also left their Failed notices; they are decodable.
    let decodable: Vec<String> = {
        let conn = rusqlite::Connection::open(&f.config.db_path).unwrap();
        let mut statement = conn
            .prepare("SELECT notification_id FROM lane_notifications WHERE state='pending' AND notification_id<>?1 ORDER BY notification_id")
            .unwrap();
        statement
            .query_map([&legacy_id], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(decodable.contains(&current_id));
    f.sql(
        "CREATE TABLE test_notice_acks(notification_id TEXT NOT NULL);
         CREATE TRIGGER test_notice_ack AFTER UPDATE OF state ON lane_notifications
         WHEN NEW.state='acked'
         BEGIN INSERT INTO test_notice_acks VALUES(NEW.notification_id); END;",
    );

    // Only now does the outbox driver run, once.
    if let Some(task) = f.h.runtime.bind_lane_delivery_host(f.host.clone()) {
        task.abort();
    }
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries(&f.host.thread)
            .await
            .unwrap(),
        LaneDeliveryOutcome::Delivered {
            notifications: decodable.len()
        }
    );
    f.delivered_request().await;
    assert_eq!(
        f.host.restores.load(Ordering::SeqCst),
        0,
        "the lead is live"
    );

    let requests = f.requests();
    assert_eq!(requests.len(), waiting_requests + 1);
    let woken = requests.last().unwrap();
    let wait_result = super::foreground::result_body(woken, "lead-wait");
    assert!(
        wait_result["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "lane"),
        "{wait_result}"
    );
    let text = woken.to_string();
    assert!(text.contains(&format!("immutable artifact revision {CURRENT_REVISION}")));
    assert!(!text.contains(&format!("immutable artifact revision {LEGACY_REVISION}")));

    // One receipt and one ACK for every decodable notice, none for the legacy one.
    for id in &decodable {
        assert_eq!(receipts_of(&f.config, id), 1);
        let state: String = rusqlite::Connection::open(&f.config.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM lane_notifications WHERE notification_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "acked", "{id}");
    }
    assert_eq!(receipts_of(&f.config, &legacy_id), 0);
    assert_eq!(
        state_of(&f.config, &f.lanes[1]),
        (current_id.clone(), "acked".to_owned())
    );
    assert_eq!(
        state_of(&f.config, &f.lanes[0]),
        (legacy_id, "obsolete".to_owned())
    );
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries(&f.host.thread)
            .await
            .unwrap(),
        LaneDeliveryOutcome::Empty
    );
    for id in &decodable {
        assert_eq!(receipts_of(&f.config, id), 1);
        let acks: i64 = rusqlite::Connection::open(&f.config.db_path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM test_notice_acks WHERE notification_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(acks, 1, "{id}");
    }

    // The sent history, tools and affinity are unchanged; the next turn reuses the prefix.
    f.followup("ordinary turn after the wake").await;
    let requests = f.requests();
    for request in &requests[requests.len() - 3..] {
        assert_append_only(Wire::Responses.protocol(), &before, request).unwrap();
        for key in ["instructions", "tools", "model", "prompt_cache_key"] {
            assert_eq!(request[key], before[key], "{key}");
        }
    }
    for pair in requests[requests.len() - 3..].windows(2) {
        assert_append_only(Wire::Responses.protocol(), &pair[0], &pair[1]).unwrap();
    }
    let last = requests.last().unwrap().to_string();
    assert_eq!(
        last.matches(&format!("immutable artifact revision {CURRENT_REVISION}"))
            .count(),
        1
    );
    assert_eq!(f.h.mock.remaining_scripts(), 0);
    f.verify(0);
    f.h.runtime.cancel(f.lead).unwrap();
    f.h.runtime.wait(f.lead).await.unwrap();
}
