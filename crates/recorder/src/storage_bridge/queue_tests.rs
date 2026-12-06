use super::*;
use event_bus::ToolEvent;

fn reasoning_delta(run: Option<&str>, text: &str) -> Event {
    Event::new(MessageEvent::ReasoningDelta {
        run_id: run.map(str::to_owned),
        delta: text.into(),
    })
}

fn reasoning_completed(run: &str, text: &str) -> Event {
    Event::new(MessageEvent::ReasoningCompleted {
        run_id: run.into(),
        text: text.into(),
    })
}

fn message_delta(run: &str, text: &str) -> Event {
    Event::new(MessageEvent::MessageDelta {
        run_id: Some(run.into()),
        delta: text.into(),
    })
}

fn tool_started(run: &str, call: usize) -> Event {
    Event::new(ToolEvent::ToolStarted {
        tool_name: "shell".into(),
        call_id: format!("{run}:{call}"),
        input: None,
        run_id: Some(run.into()),
        parent_call_id: None,
    })
}

fn queue_with_limit(
    max_event_bytes: u64,
) -> (
    EventQueue,
    mpsc::Receiver<WriteRequest>,
    StorageBridgeMonitor,
) {
    let (tx, rx) = mpsc::channel(WRITE_QUEUE_CAPACITY);
    let monitor = StorageBridgeMonitor::default();
    (
        EventQueue::new(
            tx,
            monitor.clone(),
            PersistencePolicy::default(),
            max_event_bytes,
        ),
        rx,
        monitor,
    )
}

fn queue() -> (
    EventQueue,
    mpsc::Receiver<WriteRequest>,
    StorageBridgeMonitor,
) {
    queue_with_limit(u64::MAX)
}

fn collect(rx: &mut mpsc::Receiver<WriteRequest>) -> Vec<Event> {
    let mut result = Vec::new();
    while let Ok(request) = rx.try_recv() {
        if let WriteRequest::Event(event) = request {
            result.push(*event.event);
        }
    }
    result
}

// Given: streamed reasoning and answer fragments between stored events
// Then: the fragments never reach the writer, are counted, and the stored events keep their order
#[tokio::test]
async fn streamed_fragments_are_dropped_and_the_stored_events_keep_their_order() {
    let (mut queue, mut rx, monitor) = queue();
    let stored = [
        tool_started("run", 1),
        reasoning_completed("run", "thought"),
        tool_started("run", 2),
    ];
    queue.push(stored[0].clone()).await.unwrap();
    for _ in 0..2 {
        queue
            .push(reasoning_delta(Some("run"), "think "))
            .await
            .unwrap();
    }
    queue.push(reasoning_delta(None, "orphan")).await.unwrap();
    queue.push(message_delta("run", "answer")).await.unwrap();
    queue.push(stored[1].clone()).await.unwrap();
    queue
        .push(reasoning_delta(Some("run"), "more"))
        .await
        .unwrap();
    queue.push(stored[2].clone()).await.unwrap();
    assert_eq!(collect(&mut rx), stored);
    let snapshot = monitor.snapshot();
    assert_eq!(snapshot.skipped_reasoning_deltas, 4);
    assert_eq!(snapshot.skipped_message_deltas, 1);
}

#[tokio::test]
async fn a_stream_retry_marker_is_not_stored() {
    let (mut queue, mut rx, _) = queue();
    queue
        .push(Event::new(MessageEvent::StreamRetried {
            run_id: Some("run".into()),
        }))
        .await
        .unwrap();
    assert!(collect(&mut rx).is_empty());
}

#[test]
fn separately_split_responses_have_distinct_identities_even_when_opposite_ends_are_lost() {
    let guard = secret_guard::SecretRedactor::with_known_values([]);
    let response = |text: &str| {
        Event::new(MessageEvent::MessageCompleted {
            run_id: "run".into(),
            text: text.repeat(1000),
        })
    };
    let a = split_oversize(&response("A"), 512, &guard).unwrap();
    let b = split_oversize(&response("B"), 512, &guard).unwrap();
    let identity = |event: &Event| {
        let EventKind::Message(MessageEvent::MessagePart { response_id, .. }) = &event.kind else {
            panic!("expected a part")
        };
        response_id.clone()
    };
    assert_ne!(identity(&a[0]), identity(&b[0]));
    let mut assembler = event_bus::MessagePartAssembler::new();
    assert!(assembler.accept(&a[0]).is_none());
    for part in &b[1..] {
        assert!(assembler.accept(part).is_none());
    }
    let c = response("C");
    let mut recovered = Vec::new();
    for part in split_oversize(&c, 512, &guard).unwrap() {
        if let Some(event) = assembler.accept(&part) {
            recovered.push(event.into_owned());
        }
    }
    assert_eq!(recovered, [c]);
}

#[test]
fn impossible_row_limits_remain_rejectable_and_do_not_loop() {
    let guard = secret_guard::SecretRedactor::with_known_values([]);
    for limit in [0, 1, 80] {
        assert!(split_oversize(&reasoning_completed("run", "🦀"), limit, &guard).is_none());
    }
}

// Given: a credential that straddles the cut between two rows
// Then: the whole text is scanned first, so a hit stays whole for storage's fail-closed check
#[test]
fn a_known_secret_crossing_a_split_boundary_is_scanned_before_splitting() {
    let credential = ["fixture", "-private", "-credential"].concat();
    let guard = secret_guard::SecretRedactor::with_known_values([credential.clone()]);
    let no_credentials = secret_guard::SecretRedactor::with_known_values([]);
    for completed in [false, true] {
        let event_with = |text: String| {
            if completed {
                Event::new(MessageEvent::MessageCompleted {
                    run_id: "r".into(),
                    text,
                })
            } else {
                reasoning_completed("r", &text)
            }
        };
        let text_of = |event: &Event| match &event.kind {
            EventKind::Message(MessageEvent::MessagePart { text, .. })
            | EventKind::Message(MessageEvent::ReasoningCompleted { text, .. }) => text.clone(),
            _ => unreachable!(),
        };
        let probe = split_oversize(&event_with(" ".repeat(300)), 200, &no_credentials).unwrap();
        let prefix = text_of(&probe[0]).len() - credential.len() / 2;
        let event = event_with(format!(
            "{}{}{}",
            " ".repeat(prefix),
            credential,
            " ".repeat(200)
        ));
        assert!(json_len(&event.kind) > 200);
        let unguarded = split_oversize(&event, 200, &no_credentials).unwrap();
        assert!(
            unguarded
                .iter()
                .all(|row| guard.detect(&text_of(row)).is_none())
        );
        assert!(split_oversize(&event, 200, &guard).is_none());
    }
}

// Given: a queue limited to three events
// Then: the fourth waits for the writer to release capacity, and dropping the queue clears the monitor
#[tokio::test]
async fn event_capacity_blocks_the_producer_and_drop_clears_the_monitor() {
    let (mut queue, mut rx, monitor) = queue();
    queue.event_budget = Arc::new(Semaphore::new(3));
    for call in 0..3 {
        queue.push(tool_started("run", call)).await.unwrap();
    }
    let producer = tokio::spawn(async move {
        queue.push(tool_started("run", 3)).await.unwrap();
        queue
    });
    let first = rx.recv().await.unwrap();
    assert_eq!(monitor.snapshot().pending_events, 3);
    assert!(matches!(
        &first,
        WriteRequest::Event(event)
            if matches!(&event.event.kind, EventKind::Tool(ToolEvent::ToolStarted { call_id, .. }) if call_id == "run:0")
    ));
    drop(first);
    let queue = producer.await.unwrap();
    assert_eq!(monitor.snapshot().pending_events, 3);
    assert_eq!(monitor.snapshot().peak_pending_events, 3);
    drop(queue);
    drop(rx);
    assert_eq!(monitor.snapshot().pending_events, 0);
    assert_eq!(monitor.snapshot().pending_bytes, 0);
}

#[tokio::test]
async fn byte_capacity_does_not_hold_partial_permits_while_waiting() {
    let (mut queue, mut rx, monitor) = queue();
    let event = tool_started("run", 1);
    let bytes = json_len(&event);
    queue.byte_budget = Arc::new(Semaphore::new(bytes * 2));
    queue.push(event.clone()).await.unwrap();
    queue.push(event.clone()).await.unwrap();
    let producer = tokio::spawn(async move {
        queue.push(event).await.unwrap();
        queue
    });
    let first = rx.recv().await.unwrap();
    assert_eq!(monitor.snapshot().pending_bytes, bytes * 2);
    drop(first);
    let queue = producer.await.unwrap();
    assert_eq!(monitor.snapshot().peak_pending_bytes, bytes * 2);
    drop(queue);
    drop(rx);
    assert_eq!(monitor.snapshot().pending_bytes, 0);
}

#[tokio::test]
async fn usage_tick_follows_queued_events_and_a_cancelled_receiver_releases_capacity() {
    let (mut queue, mut rx, monitor) = queue();
    queue.push(tool_started("run", 1)).await.unwrap();
    queue.flush_usage().await.unwrap();
    assert!(matches!(rx.try_recv().unwrap(), WriteRequest::Event(_)));
    assert!(matches!(rx.try_recv().unwrap(), WriteRequest::FlushUsage));
    queue.push(tool_started("run", 2)).await.unwrap();
    drop(rx);
    assert!(queue.flush_usage().await.is_err());
    assert_eq!(monitor.snapshot().pending_events, 0);
    assert_eq!(monitor.snapshot().oldest_pending_age, Duration::ZERO);
}

// Given: an accepted reasoning observation larger than a stored row
// Then: it becomes independent observation rows that lose no text and need no reassembly
#[test]
fn oversized_reasoning_observation_becomes_independent_rows() {
    let guard = secret_guard::SecretRedactor::with_known_values([]);
    let text = "思考".repeat(400);
    let event = reasoning_completed("run", &text);
    let rows = split_oversize(&event, 512, &guard).unwrap();
    assert!(rows.len() > 1);
    let joined: String = rows
        .iter()
        .map(|row| match &row.kind {
            EventKind::Message(MessageEvent::ReasoningCompleted { run_id, text }) => {
                assert_eq!(run_id, "run");
                assert!(json_len(&row.kind) <= 512);
                text.as_str()
            }
            other => panic!("expected a reasoning observation, got {other:?}"),
        })
        .collect();
    assert_eq!(joined, text);
}
