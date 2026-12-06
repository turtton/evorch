//! 1B-b2 S2-A: the SDK host summary is opened by one reason only. A manual compaction whose
//! destination is the resident SDK backend prepares the session that takes the run over
//! before the host commits the checkpoint; every other reason, and a manual compaction toward
//! any other destination, keeps its earlier behaviour and prepares nothing.

use super::continuity_tests::stored_fixture_in;
use super::*;
use crate::{PreparedSdkBoundary, SdkBoundaryRefusal, SdkBoundaryRequest};
use event_bus::CompactionReason;
use providers::sdk_boundary::BoundaryFact;
use providers::{Message, Role as MessageRole};
use std::sync::Mutex;

// Given: an invalid boundary (the typed error of the 3a-I constructor)
// When: it is converted into a compaction error
// Then: the message is the one a failed preparation always had, and the typed error stays the
//       source of the failure instead of being flattened into a string
#[test]
fn an_invalid_boundary_keeps_its_message_and_stays_the_source_of_the_failure() {
    use std::error::Error;
    let error =
        crate::compaction::CompactionError::from(providers::sdk_boundary::BoundaryError::EmptyId);
    assert_eq!(
        error.to_string(),
        "cannot prepare durable context boundary: a boundary needs an identity"
    );
    let source = error.source().expect("the boundary error is the source");
    assert_eq!(
        source.downcast_ref::<providers::sdk_boundary::BoundaryError>(),
        Some(&providers::sdk_boundary::BoundaryError::EmptyId)
    );
}

#[derive(Default)]
struct Seen {
    boundary_id: String,
    facts: Vec<BoundaryFact>,
    before: Vec<Message>,
    after: Vec<Message>,
}

/// A model that says whether the run's next request goes to the SDK backend and records what a
/// boundary is prepared for. It never starts anything: it refuses, as a backend that cannot
/// confirm the old session would.
struct Destination {
    sdk: bool,
    prepared: Mutex<Vec<Seen>>,
}

impl Destination {
    fn new(sdk: bool) -> Arc<Self> {
        Arc::new(Self {
            sdk,
            prepared: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl AgentModel for Destination {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "sdk/model".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        unreachable!("a compaction asks no model")
    }

    async fn sdk_summary_destination(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[ToolSpec],
    ) -> Result<bool, crate::RuntimeError> {
        Ok(self.sdk)
    }

    async fn prepare_sdk_boundary(
        &self,
        request: SdkBoundaryRequest<'_>,
    ) -> Result<Option<PreparedSdkBoundary>, SdkBoundaryRefusal> {
        self.prepared.lock().unwrap().push(Seen {
            boundary_id: request.boundary.id().to_owned(),
            facts: request.boundary.facts().to_vec(),
            before: request.before.to_vec(),
            after: request.after.to_vec(),
        });
        Err(SdkBoundaryRefusal("the session cannot be stopped".into()))
    }
}

fn assistant(text: &str) -> Message {
    Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

async fn fixture(
    model: &Arc<Destination>,
    tail: &[&str],
) -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
) {
    let (dir, storage, runtime, mut state) = stored_fixture_in("sdk-summary-gate.db", false).await;
    state.shared.model = model.clone();
    state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Structural;
    state.shared.compaction.max_summary_bytes = 16_384;
    state.shared.compaction.threshold = 0.0;
    state.context.messages.clear();
    state.context.push_system("system");
    state.context.push_user("the goal");
    state.context.push_assistant(assistant("Decision: keep it"));
    state.context.push_user("the latest instruction");
    for text in tail {
        state.context.push_assistant(assistant(text));
    }
    (dir, storage, runtime, state)
}

// Given: a manual compaction whose destination is the resident SDK backend, and a backend that
//        refuses to prepare the session
// When: the run compacts
// Then: the boundary was prepared once, before anything committed, for the compaction's own
//       checkpoint; it saw the whole history before the cut and a conversation of user input
//       only after it; and the refusal changes nothing (no checkpoint, the same raw history,
//       the projection switched off again)
#[tokio::test]
async fn a_manual_compaction_toward_the_sdk_prepares_before_the_commit_and_a_refusal_changes_nothing()
 {
    let model = Destination::new(true);
    let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
    let raw = state.context.messages.clone();

    let error = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("the session cannot be stopped"),
        "{error}"
    );
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    assert!(!state.compaction.sdk_projection);

    let prepared = model.prepared.lock().unwrap();
    let [seen] = prepared.as_slice() else {
        panic!("one preparation expected, got {}", prepared.len());
    };
    assert_eq!(seen.before, state.context.visible_messages());
    let [BoundaryFact::Compaction { checkpoint }] = seen.facts.as_slice() else {
        panic!("one compaction fact expected: {:?}", seen.facts);
    };
    assert_eq!(*checkpoint, format!("ckpt-{}-0", state.caller_run_id()));
    // The checkpoint stands in for the purpose's successors; the latest instruction stays.
    let after: Vec<_> = seen
        .after
        .iter()
        .filter(|message| message.role != MessageRole::System)
        .collect();
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(
        after
            .iter()
            .all(|message| message.role == MessageRole::User)
    );
    let text = |message: &Message| match &message.content[0] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(text(after[0]), "the goal");
    assert!(text(after[1]).starts_with(&format!("[COMPACTION CHECKPOINT {checkpoint}]")));
    assert_eq!(text(after[2]), "the latest instruction");
    // The identity the later request is declared under is the one prepared for.
    assert_eq!(state.sdk_boundary.reserve_id(), seen.boundary_id);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a destination that is the SDK backend and a history whose cut would leave an assistant
//        message raw after the checkpoint
// When: the run compacts manually
// Then: nothing is prepared (a new session cannot be given an assistant turn) and nothing
//       commits
#[tokio::test]
async fn a_cut_that_leaves_an_assistant_message_is_refused_before_anything_is_prepared() {
    let model = Destination::new(true);
    let (_dir, _storage, runtime, mut state) = fixture(&model, &["a later answer"]).await;
    let raw = state.context.messages.clone();

    let error = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("more than user input"),
        "{error}"
    );
    assert!(model.prepared.lock().unwrap().is_empty());
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a model that routes to the SDK backend, and every other reason a compaction has
// When: each compacts
// Then: none prepares a session and none uses the SDK projection: those summary reasons stay
//       unconnected
#[tokio::test]
async fn no_other_reason_opens_the_sdk_summary() {
    for reason in [CompactionReason::Automatic, CompactionReason::Agent] {
        let model = Destination::new(true);
        let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
        crate::compaction::compact_now(&mut state, reason)
            .await
            .unwrap();
        assert!(model.prepared.lock().unwrap().is_empty(), "{reason:?}");
        let checkpoint = state.context.latest_checkpoint().unwrap();
        assert!(checkpoint.sdk_projection.is_none(), "{reason:?}");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a manual compaction whose destination is not the SDK backend
// When: the run compacts
// Then: it is the ordinary compaction: nothing is prepared and no SDK projection is made
#[tokio::test]
async fn a_manual_compaction_toward_another_destination_is_the_ordinary_one() {
    let model = Destination::new(false);
    let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
    crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap();
    assert!(model.prepared.lock().unwrap().is_empty());
    assert!(
        state
            .context
            .latest_checkpoint()
            .unwrap()
            .sdk_projection
            .is_none()
    );
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a manual compaction whose destination is the SDK backend, and a history that holds
//        nothing a cut could replace (the purpose alone, or the purpose and its answer)
// When: the run compacts
// Then: the compaction ends as `NothingToCompact` and that is a boundary of none: nothing is
//       prepared, no checkpoint exists, the raw history and the projection switch are as they
//       were, and the boundary identity the run would use next was not taken
#[tokio::test]
async fn a_manual_compaction_with_nothing_to_cut_makes_no_boundary() {
    for kept in [2, 3] {
        let model = Destination::new(true);
        let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
        state.context.messages.truncate(kept);
        let raw = state.context.messages.clone();
        let next_id = state.sdk_boundary.reserve_id();

        let error = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            crate::compaction::CompactionError::NothingToCompact,
            "{kept} messages"
        );
        assert!(model.prepared.lock().unwrap().is_empty(), "{kept}");
        assert!(state.context.checkpoints().is_empty(), "{kept}");
        assert_eq!(state.context.messages, raw, "{kept}");
        assert!(!state.compaction.sdk_projection, "{kept}");
        assert_eq!(state.sdk_boundary.reserve_id(), next_id, "{kept}");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}
