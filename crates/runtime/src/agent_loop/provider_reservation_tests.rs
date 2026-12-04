//! The slot taken when a new run's first member is chosen is the run's alone, and it is given
//! back before anything else the run does can need a request of its own. With a limit of 1 a
//! run that kept it while compacting, preparing a model switch or binding a replay scope would
//! wait for itself.
use super::*;
use crate::{ProviderCapacity, ProviderReservation};
use event_bus::CompactionReason;
use providers::{Message, Role as MessageRole};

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

/// A summarizer that takes a slot of the run's own registry and profile while it answers, and
/// records what it found before doing so.
struct SlotTakingSummarizer {
    capacity: ProviderCapacity,
    found: std::sync::Mutex<Vec<(u32, bool)>>,
}

#[async_trait::async_trait]
impl AgentModel for SlotTakingSummarizer {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "summarizer".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        let in_use = self.capacity.in_use("a");
        let slot = self.capacity.try_acquire("a");
        self.found.lock().unwrap().push((in_use, slot.is_some()));
        let response = providers::ChatResponse {
            usage_reported: true,
            message: Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::Text {
                    text: SLOT_SUMMARY.into(),
                }],
            },
            usage: Default::default(),
            finish_reason: FinishReason::Stop,
        };
        drop(slot);
        Ok(response)
    }
}

const SLOT_SUMMARY: &str = "SLOT-TAKING-SUMMARY";

#[tokio::test]
async fn an_automatic_compaction_summary_request_takes_the_slot_of_the_run_that_reserved_it() {
    let (_dir, _storage, _runtime, mut state, capacity) = reserved().await;
    let summarizer = Arc::new(SlotTakingSummarizer {
        capacity: capacity.clone(),
        found: Default::default(),
    });
    state.shared.model = summarizer.clone();
    state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Model;
    state.shared.compaction.threshold = 0.0;
    state.shared.compaction.cooldown_turns = 0;
    state.shared.compaction.max_summary_bytes = 4096;
    state.compaction.turn_counter += 2;
    state.compaction.compacted_this_boundary = false;
    state.compaction.auto_suspended = false;

    crate::compaction::compact_now(&mut state, CompactionReason::Automatic)
        .await
        .unwrap();

    let found = summarizer.found.lock().unwrap().clone();
    assert!(
        !found.is_empty(),
        "the summary was requested from the model"
    );
    assert!(
        found.iter().all(|found| *found == (0, true)),
        "each summary request found no slot in use and got one: {found:?}"
    );
    let summary =
        serde_json::to_string(&state.context.latest_checkpoint().unwrap().summary).unwrap();
    assert!(summary.contains(SLOT_SUMMARY), "{summary}");
    assert_eq!(capacity.in_use("a"), 0);
}

#[tokio::test]
async fn a_manual_structural_compaction_leaves_the_slot_free_afterwards() {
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
async fn preparing_a_model_switch_or_a_replay_scope_leaves_the_slot_free_afterwards() {
    let (_dir, _storage, _runtime, mut state, capacity) = reserved().await;
    let _ = crate::compaction::prepare_model_switch(&mut state, "a/mock-model", false, None).await;
    assert!(state.initial_provider_reservation.is_none());
    assert!(capacity.try_acquire("a").is_some());

    let (_dir, _storage, _runtime, mut state, capacity) = reserved().await;
    let _ = crate::compaction::prepare_responses_scope(&mut state, "a/mock-model", None).await;
    assert!(state.initial_provider_reservation.is_none());
    assert!(capacity.try_acquire("a").is_some());
}
