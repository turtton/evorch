//! Event multiplexing, ordering around the snapshot boundary and slow subscribers.

mod support;

use support::*;
use workbench_client::{ClientError, SubscriptionEnd, TransportError};
use workbench_protocol::envelope::*;
use workbench_protocol::events::*;
use workbench_protocol::handshake::WireLimits;
use workbench_protocol::ids::*;
use workbench_protocol::namespaces::{ProjectionEvent, QuestionsEvent, WorkspaceEvent};

fn title(envelope: &EventEnvelope) -> &str {
    match &envelope.event {
        UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => &thread.title,
        other => panic!("not a thread event: {other:?}"),
    }
}

#[tokio::test]
async fn events_at_or_before_the_snapshot_boundary_and_repeats_are_dropped() {
    let (client, mut server) = connected().await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 40)).await;
    assert_eq!(sub.started().high_water, cursor(7, 40));

    for (sequence, label) in [
        (39, "old"),
        (40, "boundary"),
        (41, "first"),
        (41, "repeat"),
        (43, "second"),
    ] {
        server.event(thread_changed("sub-1", cursor(7, sequence), label));
    }
    server.close();

    let mut seen = Vec::new();
    while let Some(envelope) = sub.next().await {
        seen.push(title(&envelope).to_owned());
    }
    assert_eq!(seen, ["first", "second"]);
    assert_eq!(sub.end(), Some(SubscriptionEnd::Disconnected));
}

#[tokio::test]
async fn an_event_from_another_epoch_stops_the_stream_with_resync_required() {
    let (client, mut server) = connected().await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    server.event(thread_changed("sub-1", cursor(7, 1), "before"));
    server.event(thread_changed("sub-1", cursor(8, 1), "restarted core"));
    server.event(thread_changed("sub-1", cursor(7, 2), "ignored"));

    assert_eq!(title(&sub.next().await.unwrap()), "before");
    let last = sub.next().await.unwrap();
    assert_eq!(
        last.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::EpochChanged
        })
    );
    assert_eq!(
        last.cursor,
        cursor(7, 1),
        "positioned at the last event delivered"
    );
    assert_eq!(sub.next().await, None);
    assert_eq!(sub.end(), Some(SubscriptionEnd::EpochChanged));

    // The client tells the core to stop sending.
    let request = server.recv_request().await.unwrap();
    assert_eq!(
        request.body,
        RequestBody::Control(Control::Unsubscribe {
            subscription_id: sub.id().clone()
        })
    );
}

#[tokio::test]
async fn a_slow_subscriber_gets_resync_required_and_is_stopped() {
    let mut hello = server_hello(WireLimits::default());
    hello.limits.subscription_queue_events = 2;
    let (client, mut server) = connected_with(hello).await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;

    // Nobody is reading `sub`: the third event does not fit.
    for sequence in 1..=4 {
        server.event(thread_changed(
            "sub-1",
            cursor(7, sequence),
            &format!("e{sequence}"),
        ));
    }
    // The pong arrives after the events, so all four have been routed.
    ping_and_expect_unsubscribe(&client, &mut server, sub.id()).await;

    assert_eq!(title(&sub.next().await.unwrap()), "e1");
    assert_eq!(title(&sub.next().await.unwrap()), "e2");
    let last = sub.next().await.unwrap();
    assert_eq!(
        last.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::SlowSubscriber
        })
    );
    assert_eq!(sub.next().await, None);
    assert_eq!(sub.end(), Some(SubscriptionEnd::SlowSubscriber));
    // Stopping one subscriber does not disturb the connection.
    barrier(&client, &mut server).await;
}

#[tokio::test]
async fn a_subscriber_over_its_byte_budget_is_slow_too() {
    let (client, mut server) = connected_with(server_hello(small_limits())).await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    for sequence in 1..=5 {
        server.event(big_event("sub-1", cursor(7, sequence), 3000));
    }
    ping_and_expect_unsubscribe(&client, &mut server, sub.id()).await;

    let mut delivered = 0;
    let mut last = None;
    while let Some(envelope) = sub.next().await {
        if !envelope.event.ends_subscription() {
            delivered += 1;
        }
        last = Some(envelope);
    }
    assert_eq!(delivered, 2, "8192 bytes hold two 3000-byte events");
    assert_eq!(
        last.unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::SlowSubscriber
        })
    );
}

#[tokio::test]
async fn reading_events_frees_budget_so_a_keeping_up_subscriber_is_never_slow() {
    let mut hello = server_hello(WireLimits::default());
    hello.limits.subscription_queue_events = 2;
    let (client, mut server) = connected_with(hello).await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    for sequence in 1..=50 {
        server.event(thread_changed(
            "sub-1",
            cursor(7, sequence),
            &format!("e{sequence}"),
        ));
        assert_eq!(title(&sub.next().await.unwrap()), format!("e{sequence}"));
    }
    assert_eq!(sub.end(), None);
}

#[tokio::test]
async fn a_resync_from_the_core_is_delivered_and_ends_the_subscription() {
    let (client, mut server) = connected().await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    server.event(event(
        "sub-1",
        cursor(7, 1),
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld,
        }),
    ));
    server.event(thread_changed("sub-1", cursor(7, 2), "after the end"));

    let last = sub.next().await.unwrap();
    assert_eq!(
        last.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld
        })
    );
    assert_eq!(sub.next().await, None);
    assert_eq!(sub.end(), Some(SubscriptionEnd::EndedByCore));
    barrier(&client, &mut server).await; // later events for it are ignored, not violations
}

#[tokio::test]
async fn two_subscriptions_receive_only_their_own_events() {
    let (client, mut server) = connected().await;
    let mut one = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    let mut two = subscribe(&client, &mut server, "sub-2", cursor(7, 10)).await;

    server.event(thread_changed("sub-2", cursor(7, 11), "for two"));
    server.event(thread_changed("sub-1", cursor(7, 1), "for one"));
    server.event(thread_changed(
        "no-such-subscription",
        cursor(7, 2),
        "for nobody",
    ));
    server.event(thread_changed("sub-1", cursor(7, 2), "for one again"));

    assert_eq!(title(&two.next().await.unwrap()), "for two");
    assert_eq!(title(&one.next().await.unwrap()), "for one");
    assert_eq!(title(&one.next().await.unwrap()), "for one again");
    barrier(&client, &mut server).await;
}

#[tokio::test]
async fn unsubscribe_is_confirmed_by_the_core_and_later_events_are_ignored() {
    let (client, mut server) = connected().await;
    let sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    let call = tokio::spawn(async move { sub.unsubscribe().await });
    let request = server.recv_request().await.unwrap();
    assert_eq!(
        request.body,
        RequestBody::Control(Control::Unsubscribe {
            subscription_id: SubscriptionId::new("sub-1").unwrap()
        })
    );
    server.event(thread_changed("sub-1", cursor(7, 1), "in flight"));
    server.reply(
        &request.request_id,
        ok(ReplyPayload::Unsubscribed {
            subscription_id: SubscriptionId::new("sub-1").unwrap(),
        }),
    );
    call.await.unwrap().unwrap();
    barrier(&client, &mut server).await;
}

#[tokio::test]
async fn dropping_a_subscription_tells_the_core() {
    let (client, mut server) = connected().await;
    let sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    drop(sub);
    let request = server.recv_request().await.unwrap();
    assert_eq!(
        request.body,
        RequestBody::Control(Control::Unsubscribe {
            subscription_id: SubscriptionId::new("sub-1").unwrap()
        })
    );
    // Its reply has no waiter and must not be mistaken for an unknown request.
    server.reply(&request.request_id, ok(ReplyPayload::Ack));
    barrier(&client, &mut server).await;
}

#[tokio::test]
async fn losing_the_connection_ends_every_subscription() {
    let (client, mut server) = connected().await;
    let mut one = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    let mut two = subscribe(&client, &mut server, "sub-2", cursor(7, 0)).await;
    server.close();
    assert_eq!(one.next().await, None);
    assert_eq!(two.next().await, None);
    assert_eq!(one.end(), Some(SubscriptionEnd::Disconnected));
    assert_eq!(two.end(), Some(SubscriptionEnd::Disconnected));
    assert_eq!(
        client.subscribe(subscribe_all()).await.err(),
        Some(ClientError::Transport(TransportError::Disconnected))
    );
}

#[tokio::test]
async fn a_reused_subscription_id_is_a_protocol_violation() {
    let (client, mut server) = connected().await;
    let _live = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.subscribe(subscribe_all()).await }
    });
    let request = server.recv_request().await.unwrap();
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(started(
            "sub-1",
            cursor(7, 0),
        ))),
    );
    assert!(matches!(
        call.await.unwrap().err(),
        Some(ClientError::Transport(TransportError::ProtocolViolation(_)))
    ));
}

#[tokio::test]
async fn the_subscribe_reply_carries_the_snapshot() {
    let (client, mut server) = connected().await;
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.subscribe(subscribe_all()).await }
    });
    let request = server.recv_request().await.unwrap();
    let mut started = started("sub-1", cursor(7, 3));
    started.snapshot_id = Some(SnapshotId::new("snap-1").unwrap());
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(started.clone())),
    );
    let sub = call.await.unwrap().unwrap();
    assert_eq!(sub.started(), &started);
}

// --- ownership of a subscription the caller never received -------------------------

async fn expect_unsubscribe(server: &mut workbench_client::fake::FakeServer, id: &str) {
    let request = server.recv_request().await.unwrap();
    assert_eq!(
        request.body,
        RequestBody::Control(Control::Unsubscribe {
            subscription_id: SubscriptionId::new(id).unwrap()
        })
    );
    server.reply(&request.request_id, ok(ReplyPayload::Ack));
}

#[tokio::test]
async fn a_subscribe_future_dropped_before_the_reply_does_not_leave_a_subscription() {
    let (client, mut server) = connected().await;
    let mut abandoned = Box::pin(client.subscribe(subscribe_all()));
    poll_once(&mut abandoned).await;
    let request = server.recv_request().await.unwrap();
    drop(abandoned);

    // The reply arrives for a caller that is gone: the core is told to stop.
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(started(
            "sub-1",
            cursor(7, 0),
        ))),
    );
    expect_unsubscribe(&mut server, "sub-1").await;

    // Registration is gone too: the same id can be used again.
    let mut again = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    server.event(thread_changed("sub-1", cursor(7, 1), "live"));
    assert_eq!(title(&again.next().await.unwrap()), "live");
}

#[tokio::test]
async fn a_reply_the_caller_never_collected_does_not_leave_a_subscription() {
    let (client, mut server) = connected().await;
    let mut pending = Box::pin(client.subscribe(subscribe_all()));
    poll_once(&mut pending).await;
    let request = server.recv_request().await.unwrap();
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(started(
            "sub-1",
            cursor(7, 0),
        ))),
    );
    // The pong follows the reply, so the reply has been handled and the
    // subscription registered, but the dropped future never collects it.
    barrier(&client, &mut server).await;
    drop(pending);

    expect_unsubscribe(&mut server, "sub-1").await;
    let mut again = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    server.event(thread_changed("sub-1", cursor(7, 1), "live"));
    assert_eq!(title(&again.next().await.unwrap()), "live");
}

#[tokio::test]
async fn an_unsubscribe_after_a_close_sends_nothing_and_does_not_panic() {
    let (client, mut server) = connected().await;
    let sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    server.close();
    client.closed().await;
    drop(sub);
}

// --- resuming with a cursor ----------------------------------------------------------

fn resume_from(sequence: u64) -> Subscribe {
    Subscribe {
        scope: SubscriptionScope::All,
        after: Some(cursor(7, sequence)),
    }
}

#[tokio::test]
async fn resuming_replays_events_after_the_cursor_without_a_snapshot() {
    let (client, mut server) = connected().await;
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.subscribe(resume_from(41)).await }
    });
    let request = server.recv_request().await.unwrap();
    assert_eq!(
        request.body,
        RequestBody::Control(Control::Subscribe(resume_from(41)))
    );
    // Replay: no snapshot, and the stream continues from the requested cursor.
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(started(
            "sub-1",
            cursor(7, 41),
        ))),
    );
    let mut sub = call.await.unwrap().unwrap();
    assert_eq!(sub.started().snapshot_id, None);

    for (sequence, label) in [(41, "already seen"), (42, "replayed"), (43, "live")] {
        server.event(thread_changed("sub-1", cursor(7, sequence), label));
    }
    assert_eq!(title(&sub.next().await.unwrap()), "replayed");
    assert_eq!(title(&sub.next().await.unwrap()), "live");
}

#[tokio::test]
async fn a_cursor_the_core_cannot_replay_falls_back_to_a_snapshot_in_the_new_epoch() {
    let (client, mut server) = connected().await;
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.subscribe(resume_from(41)).await }
    });
    let request = server.recv_request().await.unwrap();
    let mut fallback = started("sub-1", cursor(8, 5));
    fallback.snapshot_id = Some(SnapshotId::new("snap-1").unwrap());
    fallback.initial_page = Some(workbench_protocol::views::Page {
        items: vec![SnapshotItem::CoreStatus(status())],
        next_cursor: None,
        snapshot_revision: workbench_protocol::wire::Revision(3),
    });
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(fallback)),
    );
    let mut sub = call.await.unwrap().unwrap();
    assert!(sub.started().snapshot_id.is_some());
    assert_eq!(sub.started().initial_page.as_ref().unwrap().items.len(), 1);

    // The boundary is in epoch 8: its old events are covered by the snapshot,
    // later ones are delivered, and an event of the previous epoch is not.
    server.event(thread_changed("sub-1", cursor(8, 5), "covered by snapshot"));
    server.event(thread_changed("sub-1", cursor(8, 6), "after snapshot"));
    server.event(thread_changed("sub-1", cursor(7, 50), "stale epoch"));
    assert_eq!(title(&sub.next().await.unwrap()), "after snapshot");
    assert_eq!(
        sub.next().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::EpochChanged
        })
    );
    assert_eq!(sub.next().await, None);
}

// --- received events are validated -------------------------------------------------------

#[tokio::test]
async fn an_event_breaking_its_bounds_closes_the_connection() {
    let (client, mut server) = connected().await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    server.event(thread_changed("sub-1", cursor(7, 1), &"t".repeat(2000)));
    assert!(matches!(
        client.closed().await,
        TransportError::ProtocolViolation(_)
    ));
    assert_eq!(sub.next().await, None);
    assert_eq!(sub.end(), Some(SubscriptionEnd::Disconnected));
}

#[tokio::test]
async fn a_snapshot_page_over_the_page_limit_fails_the_subscribe() {
    let (client, mut server) = connected().await;
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.subscribe(subscribe_all()).await }
    });
    let request = server.recv_request().await.unwrap();
    let mut oversized = started("sub-1", cursor(7, 0));
    oversized.initial_page = Some(workbench_protocol::views::Page {
        items: vec![SnapshotItem::CoreStatus(status()); 201],
        next_cursor: None,
        snapshot_revision: workbench_protocol::wire::Revision(1),
    });
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(oversized)),
    );
    assert!(matches!(
        call.await.unwrap().err(),
        Some(ClientError::Transport(TransportError::ProtocolViolation(_)))
    ));
}

// --- answers on the snapshot and event paths --------------------------------------------------

#[tokio::test]
async fn a_question_answer_over_256_kib_is_refused_in_a_snapshot_and_in_an_event() {
    // The limit itself passes on both paths.
    let (client, mut server) = connected().await;
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.subscribe(subscribe_all()).await }
    });
    let request = server.recv_request().await.unwrap();
    let mut snapshot = started("sub-1", cursor(7, 0));
    snapshot.initial_page = Some(workbench_protocol::views::Page {
        items: vec![SnapshotItem::Question(answered_question(
            "x".repeat(256 * 1024),
        ))],
        next_cursor: None,
        snapshot_revision: workbench_protocol::wire::Revision(1),
    });
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(snapshot)),
    );
    let mut sub = call.await.unwrap().unwrap();
    server.event(event(
        "sub-1",
        cursor(7, 1),
        UiEvent::Questions(QuestionsEvent::QuestionChanged {
            question: answered_question("x".repeat(256 * 1024)),
        }),
    ));
    assert!(matches!(
        sub.next().await.unwrap().event,
        UiEvent::Questions(QuestionsEvent::QuestionChanged { .. })
    ));

    // One byte more is refused: on the snapshot...
    let (client, mut server) = connected().await;
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.subscribe(subscribe_all()).await }
    });
    let request = server.recv_request().await.unwrap();
    let mut snapshot = started("sub-1", cursor(7, 0));
    snapshot.initial_page = Some(workbench_protocol::views::Page {
        items: vec![SnapshotItem::Question(answered_question(
            "x".repeat(256 * 1024 + 1),
        ))],
        next_cursor: None,
        snapshot_revision: workbench_protocol::wire::Revision(1),
    });
    server.reply(
        &request.request_id,
        ok(ReplyPayload::SubscriptionStarted(snapshot)),
    );
    assert!(matches!(
        call.await.unwrap().err(),
        Some(ClientError::Transport(TransportError::ProtocolViolation(_)))
    ));

    // ...and on an event.
    let (client, mut server) = connected().await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    server.event(event(
        "sub-1",
        cursor(7, 1),
        UiEvent::Questions(QuestionsEvent::QuestionChanged {
            question: answered_question("x".repeat(256 * 1024 + 1)),
        }),
    ));
    assert!(matches!(
        client.closed().await,
        TransportError::ProtocolViolation(_)
    ));
    assert_eq!(sub.next().await, None);
}

// --- a finished subscription must not release its successor ---------------------------------------
//
// A conforming core never reuses a subscription id within a connection. These
// tests cover defence against a non-conforming peer that does, so a stale
// handle can never stop a live subscription.

/// Subscribe "sub-1", let the core end it, then have a non-conforming core reuse "sub-1"
/// for a new subscription, and return both.
async fn ended_then_reused(
    client: &workbench_client::WorkbenchClient,
    server: &mut workbench_client::fake::FakeServer,
) -> (
    workbench_client::Subscription,
    workbench_client::Subscription,
) {
    let mut old = subscribe(client, server, "sub-1", cursor(7, 0)).await;
    server.event(event(
        "sub-1",
        cursor(7, 1),
        UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
            reason: CloseReason::ScopeRemoved,
        }),
    ));
    assert!(matches!(
        old.next().await.unwrap().event,
        UiEvent::Projection(ProjectionEvent::SubscriptionClosed { .. })
    ));
    assert_eq!(old.next().await, None);
    assert_eq!(old.end(), Some(SubscriptionEnd::EndedByCore));
    let new = subscribe(client, server, "sub-1", cursor(7, 1)).await;
    (old, new)
}

#[tokio::test]
async fn dropping_a_finished_subscription_leaves_one_that_reused_its_id() {
    let (client, mut server) = connected().await;
    let (old, mut new) = ended_then_reused(&client, &mut server).await;
    drop(old);
    server.event(thread_changed("sub-1", cursor(7, 2), "for the new one"));
    assert_eq!(title(&new.next().await.unwrap()), "for the new one");
    // barrier insists the next request the core sees is its ping, so no
    // Unsubscribe for the reused id was sent.
    barrier(&client, &mut server).await;
    assert_eq!(new.end(), None);
}

#[tokio::test]
async fn unsubscribing_a_finished_subscription_leaves_one_that_reused_its_id() {
    let (client, mut server) = connected().await;
    let (old, mut new) = ended_then_reused(&client, &mut server).await;
    old.unsubscribe()
        .await
        .expect("already over: nothing to ask the core");
    server.event(thread_changed("sub-1", cursor(7, 2), "for the new one"));
    assert_eq!(title(&new.next().await.unwrap()), "for the new one");
    barrier(&client, &mut server).await;
    assert_eq!(new.end(), None);
}

#[tokio::test]
async fn the_current_subscription_is_still_released_by_drop_and_by_unsubscribe() {
    let (client, mut server) = connected().await;
    let (old, new) = ended_then_reused(&client, &mut server).await;
    drop(old);
    drop(new);
    expect_unsubscribe(&mut server, "sub-1").await;

    let sub = subscribe(&client, &mut server, "sub-1", cursor(7, 5)).await;
    let call = tokio::spawn(async move { sub.unsubscribe().await });
    let request = server.recv_request().await.unwrap();
    assert_eq!(
        request.body,
        RequestBody::Control(Control::Unsubscribe {
            subscription_id: SubscriptionId::new("sub-1").unwrap()
        })
    );
    server.reply(&request.request_id, ok(ReplyPayload::Ack));
    call.await.unwrap().unwrap();
}

fn titles(events: &[EventEnvelope]) -> Vec<&str> {
    events.iter().map(title).collect()
}

fn resync_reason(envelope: &EventEnvelope) -> Option<ResyncReason> {
    match &envelope.event {
        UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => Some(*reason),
        _ => None,
    }
}

// Given: events queued behind the first, and another that arrives after a call returned
// When: they are read with `next_ready` and `next`, mixed
// Then: each call returns what was queued when it started, in order, and never waits for more
#[tokio::test]
async fn next_ready_returns_what_was_queued_in_order_and_mixes_with_next() {
    let (client, mut server) = connected().await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    for sequence in 1..=5 {
        server.event(thread_changed(
            "sub-1",
            cursor(7, sequence),
            &format!("e{sequence}"),
        ));
    }
    barrier(&client, &mut server).await;

    assert_eq!(title(&sub.next().await.unwrap()), "e1");
    let ready = sub.next_ready().await.unwrap();
    assert_eq!(titles(&ready), ["e2", "e3", "e4", "e5"]);

    server.event(thread_changed("sub-1", cursor(7, 6), "e6"));
    barrier(&client, &mut server).await;
    let ready = sub.next_ready().await.unwrap();
    assert_eq!(titles(&ready), ["e6"], "the one that came after is its own");
    assert_eq!(sub.end(), None);
}

// Given: a call that waits on an empty queue and is cancelled
// When: events arrive and are read again
// Then: nothing was lost, and the empty queue was not taken for the end
#[tokio::test]
async fn an_empty_queue_is_not_the_end_and_a_cancelled_wait_loses_nothing() {
    let (client, mut server) = connected().await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;

    let pending = {
        let mut waiting = std::pin::pin!(sub.next_ready());
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx).is_pending()))
            .await
    };
    assert!(
        pending,
        "nothing is queued, so it waits (and is dropped here)"
    );
    assert_eq!(sub.end(), None);

    server.event(thread_changed("sub-1", cursor(7, 1), "e1"));
    server.event(thread_changed("sub-1", cursor(7, 2), "e2"));
    barrier(&client, &mut server).await;
    let ready = sub.next_ready().await.unwrap();
    assert_eq!(titles(&ready), ["e1", "e2"]);
}

// Given: a queue bounded by bytes, filled to the limit
// When: it is read with `next_ready`
// Then: the budget is free again, as after `next`: the same amount fits and nothing is slow
#[tokio::test]
async fn reading_ready_events_frees_the_byte_budget() {
    let (client, mut server) = connected_with(server_hello(small_limits())).await;
    let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
    let mut sequence = 0;
    for _ in 0..3 {
        for _ in 0..2 {
            sequence += 1;
            server.event(big_event("sub-1", cursor(7, sequence), 3000));
        }
        barrier(&client, &mut server).await;
        assert_eq!(sub.next_ready().await.unwrap().len(), 2);
        assert_eq!(
            sub.end(),
            None,
            "8192 bytes hold two events, round after round"
        );
    }
}

// Given: a subscriber that fell behind, so the stream ended after two queued events
// When: it is read with `next_ready` and `next`
// Then: the queued events come first, the synthesized resync once and alone at the last cursor
//       read, and then nothing
#[tokio::test]
async fn the_synthesized_resync_follows_the_queued_events_once() {
    for batched in [true, false] {
        let mut hello = server_hello(WireLimits::default());
        hello.limits.subscription_queue_events = 2;
        let (client, mut server) = connected_with(hello).await;
        let mut sub = subscribe(&client, &mut server, "sub-1", cursor(7, 0)).await;
        for sequence in 1..=4 {
            server.event(thread_changed(
                "sub-1",
                cursor(7, sequence),
                &format!("e{sequence}"),
            ));
        }
        ping_and_expect_unsubscribe(&client, &mut server, sub.id()).await;

        let mut seen = Vec::new();
        if batched {
            seen.extend(sub.next_ready().await.unwrap());
            assert_eq!(seen.len(), 2);
            let ending = sub.next_ready().await.unwrap();
            assert_eq!(ending.len(), 1, "the synthesized event comes alone");
            seen.extend(ending);
            assert!(sub.next_ready().await.is_none());
        } else {
            seen.push(sub.next().await.unwrap());
            seen.extend(sub.next_ready().await.unwrap());
            seen.extend(sub.next_ready().await.unwrap());
            assert!(sub.next().await.is_none());
            assert!(sub.next_ready().await.is_none());
        }
        assert_eq!(
            seen.iter()
                .map(|e| e.cursor.sequence.get())
                .collect::<Vec<_>>(),
            [1, 2, 2],
            "the resync is at the last event that was read"
        );
        assert_eq!(resync_reason(&seen[2]), Some(ResyncReason::SlowSubscriber));
        assert_eq!(sub.end(), Some(SubscriptionEnd::SlowSubscriber));
    }
}

#[cfg(any(unix, windows))]
fn restarting(id: &str, at: EventCursor) -> EventEnvelope {
    let mut status = status();
    status.state = workbench_protocol::handshake::CoreState::Restarting;
    event(
        id,
        at,
        UiEvent::Lifecycle(
            workbench_protocol::namespaces::LifecycleEvent::CoreStatusChanged { status },
        ),
    )
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn failed_write_allows_buffered_restart_to_reach_the_reader_before_close() {
    let (client, mut server) = connected().await;
    let _sub = subscribe(&client, &mut server, "live", cursor(7, 0)).await;
    server.hold_writes();
    let query = tokio::spawn({
        let client = client.clone();
        async move { client.query(status_query()).await }
    });
    server.write_blocked().await;
    server.refuse_writes();
    server.open_writes();
    tokio::task::yield_now().await;
    assert!(!query.is_finished());
    server.event(restarting("live", cursor(7, 1)));
    server.close();
    assert_eq!(
        query.await.unwrap(),
        Err(ClientError::Transport(TransportError::Disconnected))
    );
    // No attempt to consume the subscription, just like a select won by EOF.
    let observed = client.planned_restart_evidence(None).unwrap();
    assert_eq!(observed.predecessor_epoch, cursor(7, 0).core_epoch);
    let mut later = observed.clone();
    later.observed_at += std::time::Duration::from_secs(5);
    later.restart_id = Some(RestartId::new("r1").unwrap());
    let merged = client
        .planned_restart_evidence(Some(later.clone()))
        .unwrap();
    assert_eq!(merged.observed_at, observed.observed_at);
    assert_eq!(merged.restart_id, later.restart_id);
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn a_failed_write_cannot_wait_forever_for_a_goodbye() {
    let (client, mut server) = connected().await;
    let _sub = subscribe(&client, &mut server, "live", cursor(7, 0)).await;
    server.refuse_writes();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.query(status_query()),
    )
    .await;
    assert_eq!(
        result.unwrap(),
        Err(ClientError::Transport(TransportError::Disconnected))
    );
    assert!(client.planned_restart_evidence(None).is_none());
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn stale_unknown_or_retracted_restart_events_do_not_authorize_reconnect() {
    let (client, mut server) = connected().await;
    let _sub = subscribe(&client, &mut server, "live", cursor(7, 10)).await;
    server.event(restarting("gone", cursor(7, 11)));
    server.event(restarting("live", cursor(7, 10)));
    barrier(&client, &mut server).await;
    assert!(client.planned_restart_evidence(None).is_none());
    server.event(restarting("live", cursor(7, 11)));
    barrier(&client, &mut server).await;
    assert!(client.planned_restart_evidence(None).is_some());
    server.event(status_event("live", cursor(7, 12)));
    server.event(restarting("live", cursor(8, 13)));
    server.close();
    client.closed().await;
    assert!(client.planned_restart_evidence(None).is_none());
}
