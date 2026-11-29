//! Explicit refresh requests must outlive a fetch that was already in progress.

use super::super::flight::FlightOutcome;
use super::super::tests::{World, enabled, key, open_passing, titled};
use super::*;
use crate::pull_requests::FetchError;

// Drive rounds explicitly: the old flight must finish only after the scheduler has processed
// the refresh. Completion comes from the source gates and flights, not from time or yielding.
async fn refresh_during_a_fetch(failed: bool) {
    let world = World::new();
    let process = world.process(enabled());
    // Stop and join autonomous producers before manually driving rounds. Only
    // this fixture resets cancellation; a stopped production service stays stopped.
    process.service.shutdown_and_drain().await.unwrap();
    process.service.inner().shutdown.send_replace(false);
    process.link_directly("t1", 1);
    let inner = process.service.inner();
    let old_answer = process.source.push_gate(&key(1));
    let new_answer = process.source.push_gate(&key(1));

    inner.round().await;
    let first = inner.lock().flights[&key(1)].clone();
    old_answer.arrived().await;
    // Repeated button presses during one fetch coalesce into one follow-up, not concurrent I/O.
    for _ in 0..2 {
        process.service.refresh("t1").await.unwrap();
    }
    inner.round().await;
    assert_eq!(
        process.source.calls().len(),
        1,
        "the old fetch is still in flight"
    );

    if failed {
        old_answer.release_err(FetchError::not_found("old lookup failed"));
    } else {
        old_answer.release_ok(open_passing(1));
    }
    first.wait().await;
    inner.round().await;
    let second =
        inner.lock().flights.get(&key(1)).cloned().expect(
            "the explicit refresh must start a follow-up without waiting for polling/backoff",
        );
    assert!(!Arc::ptr_eq(&first, &second));
    new_answer.arrived().await;
    let mut updated = titled(open_passing(1), "new title");
    updated.facts.head_sha = "b".repeat(40);
    new_answer.release_ok(updated);
    assert!(matches!(
        second.wait().await,
        FlightOutcome::Committed { stored: true, .. }
    ));

    let snapshot = process
        .storage_handle
        .pull_request_snapshot(&key(1))
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.facts.unwrap().head_sha, "b".repeat(40));
    assert_eq!(snapshot.display.title.unwrap().as_str(), "new title");
    inner.round().await;
    assert_eq!(
        process.source.calls().len(),
        2,
        "one follow-up serves both refresh requests"
    );
    assert!(inner.lock().flights.is_empty());
}

#[tokio::test(start_paused = true)]
async fn explicit_refresh_survives_an_in_flight_success() {
    refresh_during_a_fetch(false).await;
}

#[tokio::test(start_paused = true)]
async fn explicit_refresh_survives_an_in_flight_failure() {
    refresh_during_a_fetch(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_link_already_covered_by_an_in_flight_poll_does_not_force_another() {
    let world = World::new();
    let process = world.process(enabled());
    process.service.shutdown_and_drain().await.unwrap();
    let inner = process.service.inner();
    inner.shutdown.send_replace(false);
    // Recreate the ordering where the scheduler has observed the persisted link
    // and started its poll before the link command registers the fetch.
    process.link_directly("t1", 1);
    let answer = process.source.push_gate(&key(1));
    inner.round().await;
    let flight = inner.lock().flights[&key(1)].clone();
    answer.arrived().await;
    assert!(!process.link("t1", 1).await.changed);

    answer.release_ok(open_passing(1));
    assert!(matches!(
        flight.wait().await,
        FlightOutcome::Committed { stored: true, .. }
    ));
    inner.round().await;
    assert!(
        inner.lock().flights.is_empty(),
        "completion before the next round must not turn the same link into a second fetch"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_link_revision_after_the_delivery_set_is_sealed_gets_a_follow_up() {
    let world = World::new();
    let process = world.process(enabled());
    process.service.shutdown_and_drain().await.unwrap();
    let inner = process.service.inner();
    inner.shutdown.send_replace(false);
    let original = process.link("t1", 1).await;
    let old_answer = process.source.push_gate(&key(1));
    let new_answer = process.source.push_gate(&key(1));

    inner.round().await;
    let first = inner.lock().flights[&key(1)].clone();
    old_answer.arrived().await;
    let (delivering_tx, delivering_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    // Checkout lookup runs during delivery, after the target set is sealed. The
    // synchronous fake blocks only this worker until the test drives the next round.
    process.environment.on_directories(move || {
        delivering_tx.send(()).unwrap();
        let _ = release_rx.recv();
    });
    let mut merged = open_passing(1);
    merged.facts.state = PullRequestState::Merged;
    old_answer.release_ok(merged);
    delivering_rx.await.unwrap();

    process
        .service
        .unlink("t1", original.lifecycle_revision)
        .await
        .unwrap();
    let replacement = process.link("t1", 1).await;
    assert!(replacement.changed);
    assert_ne!(original.link.link_revision, replacement.link.link_revision);
    inner.round().await;
    assert_eq!(process.source.calls().len(), 1);

    release_tx.send(()).unwrap();
    assert!(matches!(
        first.wait().await,
        FlightOutcome::Committed { terminal: true, .. }
    ));
    inner.round().await;
    let second = inner
        .lock()
        .flights
        .get(&key(1))
        .cloned()
        .expect("the new link must get a fetch even when the old flight stopped polling");
    assert!(!Arc::ptr_eq(&first, &second));
    new_answer.arrived().await;
    let mut updated = open_passing(1);
    updated.facts.state = PullRequestState::Merged;
    updated.facts.head_sha = "b".repeat(40);
    new_answer.release_ok(updated);
    assert!(matches!(
        second.wait().await,
        FlightOutcome::Committed { stored: true, .. }
    ));
    assert_eq!(
        process
            .storage_handle
            .pull_request_snapshot(&key(1))
            .unwrap()
            .unwrap()
            .facts
            .unwrap()
            .head_sha,
        "b".repeat(40)
    );
    inner.round().await;
    assert_eq!(process.source.calls().len(), 2);
    assert!(inner.lock().flights.is_empty());
}

#[tokio::test(start_paused = true)]
async fn repeated_producer_notifications_resume_one_pending_fetch_without_self_retriggering() {
    let world = World::new();
    let process = world.process(enabled());
    let producers = process.service.producer_gate();
    let mut pause = producers.pause();
    process.link_directly("t1", 1);
    let answer = process.source.push_gate(&key(1));
    // Coalesced pause/resume notifications may arrive before the scheduler first polls.
    for _ in 0..8 {
        assert!(producers.resume(pause));
        pause = producers.pause();
    }
    assert!(process.source.calls().is_empty());
    assert!(producers.resume(pause));
    process.service.inner().wake.notify_one();
    answer.arrived().await;
    assert_eq!(process.source.calls().len(), 1);
    let flight = process.service.inner().lock().flights[&key(1)].clone();
    answer.release_ok(open_passing(1));
    flight.wait().await;
    process.service.inner().round().await;
    assert_eq!(process.source.calls().len(), 1);
    process.service.shutdown_and_drain().await.unwrap();
}
