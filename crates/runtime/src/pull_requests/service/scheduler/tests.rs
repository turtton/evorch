//! Fetch requests must survive until the right flight can serve them.

use super::super::flight::FlightOutcome;
use super::super::tests::{Process, REPOSITORY, World, enabled, key, open_passing, titled};
use super::super::{DerivedThreadKind, ReviewRefresh, StageGate};
use super::*;
use crate::pull_requests::checkout::Checkout;
use crate::pull_requests::{CheckoutResolution, FetchError, FetchGate, FetchedPullRequest};
use storage::pull_requests::PullRequestLink;
use tokio::sync::oneshot;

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

// Only these fixtures reset cancellation. The scheduler and observer are joined before any
// manual round, so an unexpected fetch can only come from a round driven by the test.
async fn manual_process(world: &World) -> Process {
    let process = world.process(config::PullRequestsConfig {
        review_max_age_seconds: 0,
        ..enabled()
    });
    process.service.shutdown_and_drain().await.unwrap();
    process.service.inner().shutdown.send_replace(false);
    let path = world.dir.path().to_path_buf();
    process.environment.set_directories(vec![path.clone()]);
    process
        .environment
        .set_resolution(CheckoutResolution::Found(Checkout {
            path,
            head_sha: "a".repeat(40),
            remote: "origin".into(),
        }));
    process
}

fn pause_at(inner: &Inner, stage: Stage) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (arrived, arrival) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    assert!(
        inner
            .stage_gates
            .lock()
            .unwrap()
            .insert(stage, StageGate { arrived, release })
            .is_none()
    );
    (arrival, resume)
}

fn merged() -> FetchedPullRequest {
    let mut answer = open_passing(1);
    answer.facts.state = PullRequestState::Merged;
    answer
}

fn current_flight(inner: &Inner) -> Option<Arc<Flight>> {
    inner.lock().flights.get(&key(1)).cloned()
}

async fn seal_fetch(inner: &Inner, answer: FetchGate) -> oneshot::Sender<()> {
    let (sealed, finish) = pause_at(inner, Stage::InterestsSealed);
    answer.arrived().await;
    answer.release_ok(merged());
    sealed.await.unwrap();
    finish
}

async fn wait_for_merged(flight: &Flight) {
    assert!(matches!(
        flight.wait().await,
        FlightOutcome::Committed {
            stored: true,
            terminal: true,
            ..
        }
    ));
}

async fn finish_fetch(flight: &Flight, answer: FetchGate) {
    answer.arrived().await;
    answer.release_ok(merged());
    wait_for_merged(flight).await;
}

async fn unlink(process: &Process, link: &PullRequestLink) {
    let thread = &link.thread_id;
    let receipt = process
        .service
        .unlink(thread, process.state(thread).lifecycle_revision)
        .await
        .unwrap();
    assert_eq!(
        receipt.ended.as_ref().map(|ended| ended.link_id),
        Some(link.link_id)
    );
}

fn assert_delivered(process: &Process, link: &PullRequestLink) {
    let head = process
        .state(&link.thread_id)
        .local_head
        .expect("the fetch must record local HEAD");
    assert_eq!(head.link_revision, link.link_revision);
    assert_eq!(head.head_sha, "a".repeat(40));
}

fn review(process: &Process, thread: &str) -> tokio::task::JoinHandle<ReviewRefresh> {
    process.environment.bind("review", thread);
    let service = process.service.clone();
    tokio::spawn(async move { service.refresh_for_review("review").await.unwrap().refresh })
}

#[tokio::test(start_paused = true)]
async fn stale_plan_does_not_consume_a_new_link_revision() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    let old = process.link("a", 1).await.link;
    let first_answer = process.source.push_gate(&key(1));
    let next_answer = process.source.push_gate(&key(1));
    inner.round().await;
    let first = current_flight(inner).unwrap();
    let finish = seal_fetch(inner, first_answer).await;

    let (planned, apply) = pause_at(inner, Stage::Planned);
    let old_round = tokio::spawn({
        let inner = Arc::clone(inner);
        async move { inner.round().await }
    });
    planned.await.unwrap();
    unlink(&process, &old).await;
    let new = process.link("a", 1).await.link;
    assert_ne!(old.link_id, new.link_id);
    assert!(old.link_revision < new.link_revision);
    apply.send(()).unwrap();
    old_round.await.unwrap();
    assert!(Arc::ptr_eq(&first, &current_flight(inner).unwrap()));

    finish.send(()).unwrap();
    wait_for_merged(&first).await;
    assert!(
        process.state("a").local_head.is_none(),
        "F1 cannot deliver to the new revision"
    );
    inner.round().await;
    let next =
        current_flight(inner).expect("the old plan must leave the new revision's F2 pending");
    finish_fetch(&next, next_answer).await;
    assert_delivered(&process, &new);
    inner.round().await;
    assert!(current_flight(inner).is_none());
    assert_eq!(process.source.calls().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn late_link_survives_an_intervening_review_flight() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("a", 1);
    let first_answer = process.source.push_gate(&key(1));
    let review_answer = process.source.push_gate(&key(1));
    let next_answer = process.source.push_gate(&key(1));
    inner.round().await;
    let first = current_flight(inner).unwrap();
    let finish = seal_fetch(inner, first_answer).await;
    let late = process.link("b", 1).await.link;
    inner.round().await;
    finish.send(()).unwrap();
    wait_for_merged(&first).await;
    assert!(
        process.state("b").local_head.is_none(),
        "F1 did not accept B"
    );

    let review = review(&process, "a");
    let finish = seal_fetch(inner, review_answer).await;
    let second = current_flight(inner).unwrap();
    inner.round().await;
    finish.send(()).unwrap();
    wait_for_merged(&second).await;
    assert_eq!(review.await.unwrap(), ReviewRefresh::Refreshed);
    assert!(
        process.state("b").local_head.is_none(),
        "F2 did not accept B"
    );

    inner.round().await;
    let third = current_flight(inner).expect("the review flight must leave B's F3 pending");
    finish_fetch(&third, next_answer).await;
    assert_delivered(&process, &late);
    inner.round().await;
    assert!(
        current_flight(inner).is_none(),
        "B was served; no F4 is needed"
    );
    assert_eq!(process.source.calls().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn late_link_only_needs_a_follow_up_if_still_linked() {
    for remove in [true, false] {
        let world = World::new();
        let process = manual_process(&world).await;
        let inner = process.service.inner();
        process.link_directly("a", 1);
        let first_answer = process.source.push_gate(&key(1));
        let next_answer = process.source.push_gate(&key(1));
        inner.round().await;
        let first = current_flight(inner).unwrap();
        let finish = seal_fetch(inner, first_answer).await;
        let late = process.link("b", 1).await.link;
        inner.round().await;
        if remove {
            unlink(&process, &late).await;
        }
        finish.send(()).unwrap();
        wait_for_merged(&first).await;
        assert!(
            process.state("b").local_head.is_none(),
            "F1 did not accept B"
        );
        assert!(process.state("a").local_head.is_some());

        inner.round().await;
        let next = current_flight(inner);
        if !remove {
            assert!(next.is_some(), "still-linked B needs F2");
        }
        if let Some(next) = next {
            finish_fetch(&next, next_answer).await;
        }
        assert_eq!(
            process.source.calls().len(),
            if remove { 1 } else { 2 },
            "an unlinked B must not cause another fetch for A"
        );
        if remove {
            assert!(process.state("b").local_head.is_none());
        } else {
            assert_delivered(&process, &late);
        }
        inner.round().await;
        assert!(current_flight(inner).is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn review_fetch_satisfies_a_registered_refresh_but_not_an_uncovered_link() {
    for refresh in [true, false] {
        let world = World::new();
        let process = manual_process(&world).await;
        let inner = process.service.inner();
        process.link_directly("b", 1);
        let requested = if refresh {
            process.link_directly("a", 1);
            process.service.refresh("a").await.unwrap();
            process.state("a").active_link.unwrap()
        } else {
            process.link("a", 1).await.link
        };
        assert!(current_flight(inner).is_none());
        let review_answer = process.source.push_gate(&key(1));
        let next_answer = process.source.push_gate(&key(1));
        let review = review(&process, "b");
        let finish = seal_fetch(inner, review_answer).await;
        let first = current_flight(inner).unwrap();
        inner.round().await;
        finish.send(()).unwrap();
        wait_for_merged(&first).await;
        assert_eq!(review.await.unwrap(), ReviewRefresh::Refreshed);
        assert!(
            process.state("a").local_head.is_none(),
            "F1 did not accept A"
        );
        assert!(process.state("b").local_head.is_some());

        inner.round().await;
        let next = current_flight(inner);
        if !refresh {
            assert!(next.is_some(), "the uncovered initial link needs F2");
        }
        if let Some(next) = next {
            finish_fetch(&next, next_answer).await;
        }
        assert_eq!(
            process.source.calls().len(),
            if refresh { 1 } else { 2 },
            "a refresh registered before F1 does not need a second fetch"
        );
        if refresh {
            assert!(process.state("a").local_head.is_none());
        } else {
            assert_delivered(&process, &requested);
        }
        inner.round().await;
        assert!(current_flight(inner).is_none());
    }
}

// The command that stored a link resumes only after the link was unlinked: the ended link is not
// asked for again, so the plan that still lists it starts nothing.
#[tokio::test(start_paused = true)]
async fn a_late_registration_does_not_revive_a_link_that_has_ended() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("a", 1);
    let first_answer = process.source.push_gate(&key(1));
    inner.round().await;
    let first = current_flight(inner).unwrap();
    let finish = seal_fetch(inner, first_answer).await;

    let (stored, resume) = pause_at(inner, Stage::LinkStored);
    let (registered, _) = pause_at(inner, Stage::LinkRegistered);
    let revision = process.state("b").lifecycle_revision;
    let linking = tokio::spawn({
        let service = process.service.clone();
        async move {
            service
                .link("b", &format!("{REPOSITORY}#1"), revision)
                .await
                .unwrap()
        }
    });
    stored.await.unwrap();
    let late = process.state("b").active_link.unwrap();
    let (planned, apply) = pause_at(inner, Stage::Planned);
    let old_round = tokio::spawn({
        let inner = Arc::clone(inner);
        async move { inner.round().await }
    });
    planned.await.unwrap();
    unlink(&process, &late).await;
    resume.send(()).unwrap();
    registered.await.unwrap();
    linking.await.unwrap();

    finish.send(()).unwrap();
    wait_for_merged(&first).await;
    apply.send(()).unwrap();
    old_round.await.unwrap();
    assert!(
        current_flight(inner).is_none(),
        "the ended link must not be fetched for"
    );
    assert_eq!(process.source.calls().len(), 1);
}

// The refresh was met by another thread's fetch between the round's decision and its start: that
// fetch is the one the person asked for, and nothing more is started for it.
#[tokio::test(start_paused = true)]
async fn a_round_does_not_start_a_fetch_that_was_served_since_it_decided() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("a", 1);
    process.link_directly("b", 1);
    let first_answer = process.source.push_gate(&key(1));
    inner.round().await;
    let first = current_flight(inner).unwrap();
    finish_fetch(&first, first_answer).await;
    process.service.refresh("a").await.unwrap();

    let (decided, start) = pause_at(inner, Stage::StartPlanned);
    let round = tokio::spawn({
        let inner = Arc::clone(inner);
        async move { inner.round().await }
    });
    decided.await.unwrap();
    let review_answer = process.source.push_gate(&key(1));
    let review = review(&process, "b");
    review_answer.arrived().await;
    review_answer.release_ok(merged());
    assert_eq!(review.await.unwrap(), ReviewRefresh::Refreshed);
    start.send(()).unwrap();
    round.await.unwrap();
    assert!(
        current_flight(inner).is_none(),
        "the review's fetch served the refresh"
    );
    assert_eq!(process.source.calls().len(), 2);
}

// The fetch that met the refresh is still taking its delivery targets: the round, which decided
// before it, joins it instead of dropping its own threads.
#[tokio::test(start_paused = true)]
async fn a_round_joins_the_flight_that_met_its_request_while_it_can_still_take_targets() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("a", 1);
    process.link_directly("b", 1);
    let first_answer = process.source.push_gate(&key(1));
    inner.round().await;
    let first = current_flight(inner).unwrap();
    finish_fetch(&first, first_answer).await;
    process.service.refresh("a").await.unwrap();
    let path = world.dir.path().to_path_buf();
    process
        .environment
        .set_resolution(CheckoutResolution::Found(Checkout {
            path,
            head_sha: "b".repeat(40),
            remote: "origin".into(),
        }));

    let (decided, start) = pause_at(inner, Stage::StartPlanned);
    let round = tokio::spawn({
        let inner = Arc::clone(inner);
        async move { inner.round().await }
    });
    decided.await.unwrap();
    let review_answer = process.source.push_gate(&key(1));
    let review = review(&process, "b");
    review_answer.arrived().await;
    let second = current_flight(inner).unwrap();
    start.send(()).unwrap();
    round.await.unwrap();
    assert!(Arc::ptr_eq(&second, &current_flight(inner).unwrap()));
    review_answer.release_ok(merged());
    wait_for_merged(&second).await;
    assert_eq!(review.await.unwrap(), ReviewRefresh::Refreshed);
    assert_eq!(
        process.state("a").local_head.unwrap().head_sha,
        "b".repeat(40),
        "the round's own thread was served by the review's fetch"
    );
    inner.round().await;
    assert!(current_flight(inner).is_none());
    assert_eq!(process.source.calls().len(), 2);
}

// A child waiting for the pull request needs a fetch even when the threads' reason is gone.
#[tokio::test(start_paused = true)]
async fn a_waiting_child_is_started_even_when_the_threads_reason_is_gone() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("a", 1);
    let first_answer = process.source.push_gate(&key(1));
    inner.round().await;
    let first = current_flight(inner).unwrap();
    finish_fetch(&first, first_answer).await;
    process.service.refresh("a").await.unwrap();
    let child_answer = process.source.push_gate(&key(1));
    process
        .service
        .inherit("a", "c", DerivedThreadKind::Escalation)
        .await
        .unwrap();

    let (decided, start) = pause_at(inner, Stage::StartPlanned);
    let round = tokio::spawn({
        let inner = Arc::clone(inner);
        async move { inner.round().await }
    });
    decided.await.unwrap();
    inner.lock().requests.clear();
    start.send(()).unwrap();
    round.await.unwrap();
    let flight = current_flight(inner).expect("the child's wait is its own reason to fetch");
    finish_fetch(&flight, child_answer).await;
}

// The inherited link was stored, and a flight that delivers to it started before the command
// asked for its first fetch: that flight serves it.
#[tokio::test(start_paused = true)]
async fn an_inherited_link_served_by_a_running_flight_is_not_requested_again() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("p", 1);
    let resolve_answer = process.source.push_gate(&key(1));
    let review_answer = process.source.push_gate(&key(1));
    process
        .service
        .inherit("p", "c", DerivedThreadKind::Escalation)
        .await
        .unwrap();
    let (stored, resume) = pause_at(inner, Stage::LinkStored);
    let (registered, _) = pause_at(inner, Stage::LinkRegistered);
    inner.round().await;
    resolve_answer.arrived().await;
    resolve_answer.release_ok(open_passing(1));
    stored.await.unwrap();
    assert!(process.state("c").active_link.is_some());

    let review = review(&process, "c");
    let finish = seal_fetch(inner, review_answer).await;
    let second = current_flight(inner).unwrap();
    resume.send(()).unwrap();
    registered.await.unwrap();
    finish.send(()).unwrap();
    wait_for_merged(&second).await;
    assert_eq!(review.await.unwrap(), ReviewRefresh::Refreshed);
    inner.round().await;
    assert!(
        current_flight(inner).is_none(),
        "the review's flight already delivered to the inherited link"
    );
    assert_eq!(process.source.calls().len(), 2);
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
