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
        process.service.refresh("t1", None).await.unwrap();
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
        .unlink(
            thread,
            process.state(thread).lifecycle_revision,
            Some(link.link_revision),
        )
        .await
        .unwrap();
    assert_eq!(
        receipt.ended.as_ref().map(|ended| ended.link_id),
        Some(link.link_id)
    );
}

fn assert_delivered(process: &Process, link: &PullRequestLink) {
    let head = process
        .storage_handle
        .pull_request_local_head(&link.thread_id, link.link_revision)
        .unwrap()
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
        process.local_head("a").is_none(),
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
    assert!(process.local_head("b").is_none(), "F1 did not accept B");

    let review = review(&process, "a");
    let finish = seal_fetch(inner, review_answer).await;
    let second = current_flight(inner).unwrap();
    inner.round().await;
    finish.send(()).unwrap();
    wait_for_merged(&second).await;
    assert_eq!(review.await.unwrap(), ReviewRefresh::Refreshed);
    assert!(process.local_head("b").is_none(), "F2 did not accept B");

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
        assert!(process.local_head("b").is_none(), "F1 did not accept B");
        assert!(process.local_head("a").is_some());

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
            assert!(process.local_head("b").is_none());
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
            process.service.refresh("a", None).await.unwrap();
            process.state("a").primary().cloned().unwrap()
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
        assert!(process.local_head("a").is_none(), "F1 did not accept A");
        assert!(process.local_head("b").is_some());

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
            assert!(process.local_head("a").is_none());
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
    let late = process.state("b").primary().cloned().unwrap();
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
    process.service.refresh("a", None).await.unwrap();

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
    process.service.refresh("a", None).await.unwrap();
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
        process.local_head("a").unwrap().head_sha,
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
    process.service.refresh("a", None).await.unwrap();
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
    assert!(process.state("c").primary().cloned().is_some());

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

fn flight_of(inner: &Inner, number: u64) -> Option<Arc<Flight>> {
    inner.lock().flights.get(&key(number)).cloned()
}

// Given: one thread with two links, both being fetched
// When: a person asks to update the second link, and then unlinks it, while its fetch runs
// Then: the answer is not asked for again (no follow-up fetch of the second pull request), and the
// first link, whose update was asked for too, is fetched again: ending one link does not make
// the other's requests late
#[tokio::test(start_paused = true)]
async fn a_refresh_kept_during_a_fetch_follows_its_own_link_when_a_sibling_ends() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("t", 1);
    process.link_directly("t", 2);
    let (a_revision, b_revision) = {
        let state = process.state("t");
        (
            state.link_at(1).unwrap().link_revision,
            state.link_at(2).unwrap().link_revision,
        )
    };
    let answer_a = process.source.push_gate(&key(1));
    let answer_b = process.source.push_gate(&key(2));
    let follow_up_a = process.source.push_gate(&key(1));
    inner.round().await;
    let (flight_a, flight_b) = (flight_of(inner, 1).unwrap(), flight_of(inner, 2).unwrap());
    answer_a.arrived().await;
    answer_b.arrived().await;

    process
        .service
        .refresh("t", Some(a_revision))
        .await
        .unwrap();
    process
        .service
        .refresh("t", Some(b_revision))
        .await
        .unwrap();
    let revision = process.state("t").lifecycle_revision;
    process
        .service
        .unlink("t", revision, Some(b_revision))
        .await
        .unwrap();
    answer_a.release_ok(open_passing(1));
    answer_b.release_ok(open_passing(2));
    flight_a.wait().await;
    flight_b.wait().await;

    inner.round().await;
    let next_a = flight_of(inner, 1).expect("the update asked for the first link is made");
    assert!(!Arc::ptr_eq(&flight_a, &next_a));
    assert!(
        flight_of(inner, 2).is_none(),
        "the ended link is not fetched again"
    );
    follow_up_a.arrived().await;
    follow_up_a.release_ok(open_passing(1));
    next_a.wait().await;
    inner.round().await;
    assert!(inner.lock().flights.is_empty());
    assert_eq!(process.source.calls().len(), 3);
}

// Given: a refresh without a named link
// Then: every active link of the thread is asked for
#[tokio::test(start_paused = true)]
async fn a_refresh_without_a_link_updates_every_link_of_the_thread() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("t", 1);
    process.link_directly("t", 2);
    let first = [
        process.source.push_gate(&key(1)),
        process.source.push_gate(&key(2)),
    ];
    inner.round().await;
    for answer in first {
        answer.arrived().await;
        answer.release_ok(open_passing(1));
    }
    let flights = [flight_of(inner, 1).unwrap(), flight_of(inner, 2).unwrap()];
    for flight in &flights {
        flight.wait().await;
    }
    let again = [
        process.source.push_gate(&key(1)),
        process.source.push_gate(&key(2)),
    ];
    process.service.refresh("t", None).await.unwrap();
    inner.round().await;
    assert!(flight_of(inner, 1).is_some() && flight_of(inner, 2).is_some());
    for answer in again {
        answer.arrived().await;
        answer.release_ok(open_passing(1));
    }
    assert_eq!(process.source.calls().len(), 4);
}

// Given: a plan read before a second link was made
// When: the link command registers its first fetch while the round is paused after planning
// Then: the plan's application does not drop the request (it was made after the boundary), and the
// link is fetched by the next round
#[tokio::test(start_paused = true)]
async fn a_link_made_while_a_plan_is_applied_keeps_its_first_fetch_request() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("t", 1);
    let answer_a = process.source.push_gate(&key(1));
    let answer_c = process.source.push_gate(&key(3));
    let (planned, apply) = pause_at(inner, Stage::Planned);
    let round = tokio::spawn({
        let inner = Arc::clone(inner);
        async move { inner.round().await }
    });
    planned.await.unwrap();
    let late = process.link("t", 3).await.link;
    apply.send(()).unwrap();
    round.await.unwrap();
    assert!(
        inner
            .lock()
            .requests
            .keys()
            .any(|(target, _)| target.link_id == late.link_id),
        "the request made after the plan was read stays"
    );
    answer_a.arrived().await;
    answer_a.release_ok(open_passing(1));
    flight_of(inner, 1).unwrap().wait().await;
    inner.round().await;
    let flight = flight_of(inner, 3).expect("the new link is fetched");
    answer_c.arrived().await;
    answer_c.release_ok(open_passing(3));
    flight.wait().await;
    assert_delivered(&process, &late);
}

// Given: links made and unlinked again and again
// Then: two rounds leave neither an ended mark nor a request behind
#[tokio::test(start_paused = true)]
async fn ended_links_and_requests_are_forgotten_within_two_rounds() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    for _ in 0..3 {
        for number in [1, 2] {
            let link = process.link("t", number).await.link;
            unlink(&process, &link).await;
        }
    }
    assert!(!inner.lock().ended.is_empty());
    inner.round().await;
    inner.round().await;
    let state = inner.lock();
    assert!(state.ended.is_empty(), "{:?}", state.ended);
    assert!(state.requests.is_empty(), "{:?}", state.requests);
}

// Given: a merged pull request whose key is done, and a push that finished in the thread
// Then: the round does not fetch it again (only a pull request still open is hurried)
#[tokio::test(start_paused = true)]
async fn a_finished_push_does_not_wake_a_pull_request_that_is_done() {
    let world = World::new();
    let process = manual_process(&world).await;
    let inner = process.service.inner();
    process.link_directly("t", 1);
    let answer = process.source.push_gate(&key(1));
    inner.round().await;
    let first = flight_of(inner, 1).unwrap();
    answer.arrived().await;
    answer.release_ok(merged());
    wait_for_merged(&first).await;
    inner.force("t");
    inner.round().await;
    assert!(flight_of(inner, 1).is_none());
    assert_eq!(process.source.calls().len(), 1);
}

// An explicit lane close pauses the lane's own pull request without ending the link. The close
// can be cleared by any lane input, with no signal to the scheduler, so a round that sees a link
// held by one plans its next look at the pending pace. These tests drive rounds explicitly or
// advance paused time; nothing waits on a wall clock.
mod closed_lane {
    use super::*;
    use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
    use storage::lanes::{LaneBrief, LanePolicy, NewLane};

    const LEAD_ROOT: &str = "lead-root";

    /// A lane whose thread is `thread`, attached to a lead and not closed yet.
    fn open_lane(process: &Process, thread: &str) -> String {
        let lane_id = format!("lane-{thread}");
        process
            .storage_handle
            .create_lane(NewLane {
                lane_id: lane_id.clone(),
                thread_id: thread.into(),
                origin_thread_id: "lead".into(),
                origin_run_id: LEAD_ROOT.into(),
                creation_key: lane_id.clone(),
                brief: LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "implement".into(),
                    inputs: vec![],
                    deliverables: vec!["patch".into()],
                    acceptance_criteria: vec!["tests".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
                start_seed: "seed".into(),
                project_id: None,
                project_root: None,
                title: None,
                at_ns: 1,
            })
            .unwrap();
        lane_id
    }

    /// A human close, which is an explicit one.
    fn close(process: &Process, lane_id: &str) {
        let context = process
            .storage_handle
            .lane_close_context(lane_id.into())
            .unwrap();
        process
            .storage_handle
            .close_lane(CloseLane {
                closer: LaneCloser::Human {
                    surface: "web".into(),
                    client_id: None,
                },
                kind: LaneCloseKind::Discarded,
                lane_id: lane_id.into(),
                ready_seq: None,
                expected_management_revision: context.management_revision,
                expected_request_revision: context.request_revision,
                note: "ending this lane".into(),
                verification_id: None,
                at_ns: 30,
            })
            .unwrap();
    }

    fn closed_lane(process: &Process, thread: &str) -> String {
        let lane = open_lane(process, thread);
        close(process, &lane);
        lane
    }

    /// The close is cleared by new input to the lane's brief (a real revision).
    fn revise_brief(process: &Process, lane_id: &str) {
        let lane = process.storage_handle.lane(lane_id).unwrap().unwrap();
        let mut brief = lane.brief.clone();
        brief.objective = "revised".into();
        process
            .storage_handle
            .revise_lane_brief(lane_id, lane.management_revision, brief, 40)
            .unwrap();
    }

    /// The close is cleared by a user input accepted for the lane's started root.
    fn user_input(process: &Process, lane_id: &str) {
        process
            .storage_handle
            .accept_lane_user_input(
                lane_id.into(),
                storage::HostInputReceipt {
                    prompt_id: "input-1".into(),
                    run_id: "lane-run".into(),
                    root_run_id: "lane-run".into(),
                    text: "continue".into(),
                    status: storage::HostInputStatus::Accepted,
                    reason: None,
                    accepted_at_ns: 41,
                    status_at_ns: 41,
                    evidence_id: None,
                    provenance: storage::HostInputProvenance::User,
                },
            )
            .unwrap();
    }

    /// The close is cleared by a report of the lane's agent.
    fn report(process: &Process, lane_id: &str) {
        let lane = process.storage_handle.lane(lane_id).unwrap().unwrap();
        process
            .storage_handle
            .append_lane_report(
                lane_id,
                lane.management_revision,
                storage::lanes::LaneReportInput {
                    status: storage::lanes::LaneStatus::Working,
                    summary: "back at work".into(),
                    artifact_refs: vec![],
                    needs_human: false,
                    question_refs: vec![],
                    reason_code: None,
                    producer: storage::lanes::LaneReportProducer::LaneAgent,
                    artifact_revision: None,
                    failure_episode: None,
                },
                42,
            )
            .unwrap();
    }

    /// The close is cleared by a management change of the lane.
    fn management(process: &Process, lane_id: &str) {
        use storage::lane_management::*;
        let lane = process.storage_handle.lane(lane_id).unwrap().unwrap();
        process
            .storage_handle
            .apply_lane_management_transition(
                LaneManagementRequest {
                    operation_id: "manage-1".into(),
                    lane_id: lane_id.into(),
                    expected_management_revision: lane.management_revision,
                    action: LaneManagementAction::SetPolicy {
                        policy: ManagedLanePolicy::Summary,
                    },
                },
                LaneManagementActor::User,
                None,
                43,
            )
            .unwrap();
    }

    fn start(process: &Process, lane_id: &str) {
        process
            .storage_handle
            .start_lane_run(lane_id, 0, "lane-run", 2)
            .unwrap();
    }

    fn pending(inner: &Inner) -> Duration {
        Duration::from_secs(inner.config().pending_poll_seconds)
    }

    // Given: the only link belongs to a closed lane
    // When: a round runs
    // Then: it starts no fetch and returns a finite next look at most the pending pace away
    #[tokio::test(start_paused = true)]
    async fn a_round_that_sees_a_held_link_plans_a_look_at_the_pending_pace() {
        let world = World::new();
        let process = manual_process(&world).await;
        let inner = process.service.inner();
        process.link_directly("t1", 1);
        closed_lane(&process, "t1");

        let due = inner.round().await.expect("a held link is looked at again");

        assert!(due <= Instant::now() + pending(inner), "{due:?}");
        assert!(process.source.calls().is_empty());
        assert!(inner.lock().flights.is_empty());
    }

    // Given: a round that planned while the link was held
    // When: the close is cleared by a real brief revision before the round applies its plan
    // Then: that round still returns a finite next look, and the next round starts the fetch
    #[tokio::test(start_paused = true)]
    async fn a_close_cleared_during_a_round_still_gets_its_recheck() {
        let world = World::new();
        let process = manual_process(&world).await;
        let inner = process.service.inner();
        process.link_directly("t1", 1);
        let lane = closed_lane(&process, "t1");
        let answer = process.source.push_gate(&key(1));

        let (planned, apply) = pause_at(inner, Stage::Planned);
        let old_round = tokio::spawn({
            let inner = Arc::clone(inner);
            async move { inner.round().await }
        });
        planned.await.unwrap();
        revise_brief(&process, &lane);
        apply.send(()).unwrap();
        let due = old_round
            .await
            .unwrap()
            .expect("the stale plan saw a held link");
        assert!(due <= Instant::now() + pending(inner), "{due:?}");
        assert!(process.source.calls().is_empty());

        inner.round().await;
        let flight = current_flight(inner).expect("the cleared link is monitored again");
        finish_fetch(&flight, answer).await;
        assert_eq!(process.source.calls().len(), 1);
    }

    // Given: the scheduler loop itself ran a round that saw the held link
    // When: the close is cleared (by each real input path) and paused time passes by the
    //       pending pace
    // Then: the loop plans again with no event or notification and fetches the pull request
    async fn the_loop_brings_a_released_link_back(clear: impl Fn(&Process, &str)) {
        let world = World::new();
        let process = world.process(config::PullRequestsConfig {
            review_max_age_seconds: 0,
            ..enabled()
        });
        let path = world.dir.path().to_path_buf();
        process.environment.set_directories(vec![path.clone()]);
        process
            .environment
            .set_resolution(CheckoutResolution::Found(Checkout {
                path,
                head_sha: "a".repeat(40),
                remote: "origin".into(),
            }));
        let inner = process.service.inner();
        process.link_directly("t1", 1);
        let lane = open_lane(&process, "t1");
        start(&process, &lane);
        close(&process, &lane);
        let answer = process.source.push_gate(&key(1));

        let (decided, hook) = oneshot::channel();
        inner.stage_hooks.lock().unwrap().insert(
            Stage::RoundDecided,
            Box::new(move || {
                let _ = decided.send(());
            }),
        );
        inner.wake.notify_one();
        hook.await.unwrap();
        assert!(
            process.source.calls().is_empty(),
            "the held link is not fetched"
        );

        clear(&process, &lane);
        tokio::time::advance(pending(inner)).await;
        answer.arrived().await;
        answer.release_ok(open_passing(1));
        assert_eq!(process.source.calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_recovers_a_link_after_a_brief_revision() {
        the_loop_brings_a_released_link_back(revise_brief).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_recovers_a_link_after_a_user_input() {
        the_loop_brings_a_released_link_back(user_input).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_recovers_a_link_after_a_lane_report() {
        the_loop_brings_a_released_link_back(report).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_recovers_a_link_after_a_management_change() {
        the_loop_brings_a_released_link_back(management).await;
    }

    // Given: nothing is held, or a held link next to others
    // When: rounds run
    // Then: with nothing at all there is no next look; a held link next to a done one still gets
    //       one; an earlier look of another pull request is kept
    #[tokio::test(start_paused = true)]
    async fn the_recheck_adds_nothing_when_nothing_is_held_and_never_delays_an_earlier_look() {
        let world = World::new();
        let process = world.process(config::PullRequestsConfig {
            review_max_age_seconds: 0,
            pending_poll_seconds: 60,
            stable_poll_seconds: 60,
            ..enabled()
        });
        process.service.shutdown_and_drain().await.unwrap();
        let inner = process.service.inner();
        inner.shutdown.send_replace(false);
        let path = world.dir.path().to_path_buf();
        process.environment.set_directories(vec![path.clone()]);
        process
            .environment
            .set_resolution(CheckoutResolution::Found(Checkout {
                path,
                head_sha: "a".repeat(40),
                remote: "origin".into(),
            }));
        assert_eq!(inner.round().await, None, "no link, no held link: no look");

        // A merged pull request is done and wants no look; the held link alone sets one.
        process.link_directly("done", 2);
        let answer = process.source.push_gate(&key(2));
        inner.round().await;
        let flight = flight_of(inner, 2).unwrap();
        answer.arrived().await;
        let mut done = open_passing(2);
        done.facts.state = PullRequestState::Merged;
        answer.release_ok(done);
        assert!(matches!(
            flight.wait().await,
            FlightOutcome::Committed { terminal: true, .. }
        ));
        assert_eq!(inner.round().await, None);
        closed_lane(&process, "held");
        process.link_directly("held", 3);
        let held_only = inner.round().await.expect("a held link is looked at again");
        assert!(held_only <= Instant::now() + pending(inner));

        // An open pull request fetched earlier than the held link's look keeps its own, earlier, look.
        process.link_directly("open", 4);
        let answer = process.source.push_gate(&key(4));
        inner.round().await;
        let flight = flight_of(inner, 4).unwrap();
        answer.arrived().await;
        answer.release_ok(open_passing(4));
        flight.wait().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        let due = inner.round().await.expect("an open link is polled");
        assert!(
            due <= Instant::now() + Duration::from_secs(50),
            "the held link's later look does not replace the earlier one: {due:?}"
        );
    }

    // Given: more held links than one page, then the links that are still monitored
    // When: the scheduler plans
    // Then: the plan reaches the monitored links behind the held page and sees the held ones too
    #[tokio::test(start_paused = true)]
    async fn a_page_made_only_of_held_links_does_not_hide_the_links_behind_it() {
        let world = World::new();
        let process = manual_process(&world).await;
        let inner = process.service.inner();
        for n in 0..PAGE {
            let thread = format!("held-{n}");
            process.link_directly(&thread, 1000 + n as u64);
            closed_lane(&process, &thread);
        }
        process.link_directly("watched", 1);

        let plan = plan_blocking(inner).unwrap();

        assert!(plan.held_by_close);
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].thread_id, "watched");
    }
}
