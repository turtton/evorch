//! The slot taken when a new run's first member is chosen is the run's alone, and it is given
//! back before anything else the run does can need a request of its own. With a limit of 1 a
//! run that kept it while compacting, preparing a model switch or binding a replay scope would
//! wait for itself.
use super::*;
use crate::{ProviderCapacity, ProviderReservation};
use event_bus::CompactionReason;

async fn reserved() -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
    ProviderCapacity,
) {
    let (dir, storage, runtime, mut state) =
        super::continuity_tests::stored_fixture_in("reservation.db", false).await;
    let capacity = ProviderCapacity::new();
    capacity.set_limit_for_test("a", 1);
    state.initial_provider_reservation = Some(ProviderReservation::new(
        capacity.try_acquire("a").expect("the only slot is free"),
    ));
    assert!(
        capacity.try_acquire("a").is_none(),
        "the run's reservation holds the only slot"
    );
    (dir, storage, runtime, state, capacity)
}

#[tokio::test]
async fn a_compaction_starts_with_the_slot_free_for_its_own_request() {
    let (_dir, _storage, _runtime, mut state, capacity) = reserved().await;
    crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap();
    assert!(state.initial_provider_reservation.is_none());
    let slot = capacity
        .try_acquire("a")
        .expect("the compaction left the slot to the requests it makes");
    drop(slot);
}

#[tokio::test]
async fn preparing_a_model_switch_or_a_replay_scope_starts_with_the_slot_free() {
    let (_dir, _storage, _runtime, mut state, capacity) = reserved().await;
    let _ = crate::compaction::prepare_model_switch(&mut state, "a/mock-model", false, None).await;
    assert!(state.initial_provider_reservation.is_none());
    assert!(capacity.try_acquire("a").is_some());

    let (_dir, _storage, _runtime, mut state, capacity) = reserved().await;
    let _ = crate::compaction::prepare_responses_scope(&mut state, "a/mock-model", None).await;
    assert!(state.initial_provider_reservation.is_none());
    assert!(capacity.try_acquire("a").is_some());
}
