//! The stop evidence of a completed tool batch (ADR 0048, case (2)) is used up by the durable
//! write that admits the run, whoever woke it and whichever way it was restored, so that nothing
//! runs while the stored intent still names it ([`crate::sdk_entry`]).
use super::{fixture::Fixture, recovery_06b_tests::new_process, *};
use crate::checkpoint::CheckpointBoundary;
use crate::{AgentRuntime, RunConfig};
use std::{collections::BTreeMap, sync::atomic::Ordering};

fn chat() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

/// The user's way of bringing a restored run up.
#[derive(Debug, Clone, Copy)]
enum Trigger {
    /// The host's Continue with an empty composer.
    Continue,
    Message,
    /// A resume with no confirmation mark: not the user's wake.
    Unmarked,
}

impl Trigger {
    fn apply(self, runtime: &AgentRuntime, run: RunId) -> Result<RunId, crate::RuntimeError> {
        match self {
            Self::Continue => {
                let observation = runtime.observe_chat_resume(run).confirming_stop();
                runtime.resume_chat_observed(run, chat(), observation)
            }
            Self::Message => runtime.continue_goal(run, "go on".into(), chat()),
            Self::Unmarked => runtime.resume_chat(run, chat()),
        }
    }
}

/// A run stopped cleanly right after its one tool batch. With `claimed` its recovery was
/// captured, claimed and released, so that a Continue replaces its intent through the recovery
/// fence instead of an ordinary admission.
async fn stopped_after_batch(claimed: bool) -> (Fixture, RunId) {
    let mut f = Fixture::new(1);
    let run = f.start();
    f.model.entered.notified().await;
    f.runtime.request_quiesce();
    f.model.release.add_permits(1);
    assert_eq!(f.entered.recv().await, Some(0));
    f.release[0].add_permits(1);
    f.runtime.wait_quiesced().await.unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    if claimed {
        claim_and_release(&f, run).await;
    }
    (f, run)
}

async fn claim_and_release(f: &Fixture, run: RunId) {
    let recipe = RecoveryRecipe {
        settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
        policy: ResumePolicy::CoreOwned,
        goal_id: None,
        lane: None,
        descriptor: None,
    };
    let records = f
        .runtime
        .capture_recovery_records(
            &f.runtime.fence_dispatch_restart().await.unwrap(),
            &BTreeMap::from([(run, recipe)]),
        )
        .unwrap();
    f.runtime
        .save_recovery_graph("stop-evidence", &records)
        .unwrap();
    let preparing = new_process(f);
    let paused = super::recovery_06b_tests::prepare(f, &preparing);
    f._storage
        .handle()
        .release_prepared_claim_if_unexecuted(
            paused.claim().claim_id.clone(),
            "external resolution".into(),
        )
        .unwrap();
}

fn stored(f: &Fixture, run: RunId) -> ResumeIntent {
    ResumeIntent::decode(
        storage::Database::open(&f.config)
            .unwrap()
            .resume_intent(&run.to_string())
            .unwrap()
            .unwrap(),
    )
    .unwrap()
}

fn boundary(f: &Fixture, run: RunId) -> Option<CheckpointBoundary> {
    stored(f, run)
        .checkpoint
        .map(|checkpoint| checkpoint.boundary)
}

/// Whether a Continue of `run` goes through the recovery fence.
fn claimed(f: &Fixture, run: RunId) -> bool {
    storage::Database::open(&f.config)
        .unwrap()
        .recovery_continue_evidence(&run.to_string())
        .unwrap()
        .is_some_and(|evidence| !evidence.matches.is_empty())
}

// Given: a run stopped right after its batch, restored by an ordinary admission or through the
//        recovery fence
// When: its user continues it, sends it a message, or something resumes it without the mark, and
//       its first request is still held by the provider
// Then: the stored intent names no safe point any more, in the database and in memory
#[tokio::test]
async fn the_admitting_write_uses_up_the_evidence_before_the_first_request_ends() {
    for claim in [false, true] {
        for trigger in [Trigger::Continue, Trigger::Message, Trigger::Unmarked] {
            let case = format!("claimed: {claim}, {trigger:?}");
            let (f, run) = stopped_after_batch(claim).await;
            assert_eq!(claimed(&f, run), claim, "{case}");
            assert_eq!(
                boundary(&f, run),
                Some(CheckpointBoundary::ToolsApplied),
                "{case}"
            );
            let runtime = new_process(&f);

            trigger.apply(&runtime, run).unwrap();
            f.model.entered.notified().await;

            assert_eq!(boundary(&f, run), None, "{case}");
            let held = runtime
                .shared
                .quiesce
                .stop_evidence(run, runtime.shared.run_store.get().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(held.checkpoint, None, "{case}");
            runtime.cancel(run).unwrap();
            runtime.wait(run).await.unwrap();
        }
    }
}

// Given: a run whose recovery fence replaces an intent that names a safe point before a model
//        request, which proves nothing about a batch
// When: its user continues it
// Then: the successor intent names no safe point either
#[tokio::test]
async fn a_recovery_continue_drops_a_checkpoint_that_proves_nothing() {
    let f = Fixture::new(0);
    let run = f.start();
    f.runtime.request_quiesce();
    f.runtime.wait_quiesced().await.unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    claim_and_release(&f, run).await;
    assert_eq!(
        boundary(&f, run),
        Some(CheckpointBoundary::BeforeModelRequest)
    );
    let runtime = new_process(&f);

    Trigger::Continue.apply(&runtime, run).unwrap();
    f.model.entered.notified().await;

    assert_eq!(boundary(&f, run), None);
    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();
}

fn name_reference(f: &Fixture, run: RunId, reference: Option<&str>) {
    let mut record = storage::Database::open(&f.config)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    let mut descriptor: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
    descriptor["pending_reference_id"] = serde_json::json!(reference);
    record.config_json = descriptor.to_string();
    f._storage.handle().upsert_run_context(&record).unwrap();
}

// Given: a restore refused after its evidence was read and before anything was written (the saved
//        record names a reference that does not exist)
// When: the reference is gone from the record and the user continues the run again
// Then: the refusal left the intent as it was and sent nothing, and the later restore uses up the
//       evidence
#[tokio::test]
async fn a_restore_refused_before_its_write_keeps_the_evidence() {
    for claim in [false, true] {
        let (f, run) = stopped_after_batch(claim).await;
        let before = stored(&f, run);
        let calls = f.model.calls.load(Ordering::SeqCst);
        name_reference(&f, run, Some("missing"));
        let runtime = new_process(&f);

        let refused = Trigger::Continue.apply(&runtime, run);

        assert!(refused.is_err(), "claimed: {claim}");
        assert_eq!(stored(&f, run), before, "claimed: {claim}");
        assert_eq!(f.model.calls.load(Ordering::SeqCst), calls);

        name_reference(&f, run, None);
        Trigger::Continue.apply(&runtime, run).unwrap();
        f.model.entered.notified().await;
        assert_eq!(boundary(&f, run), None, "claimed: {claim}");
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
}

// Given: an ordinary restore whose snapshot is committed and whose intent cannot be saved
// When: its user continues the run
// Then: nothing ran or was sent, and the stored intent still names its safe point
#[tokio::test]
async fn an_admission_that_saves_no_intent_keeps_the_evidence() {
    let (f, run) = stopped_after_batch(false).await;
    let before = stored(&f, run);
    let calls = f.model.calls.load(Ordering::SeqCst);
    let runtime = new_process(&f);
    *runtime.shared.quiesce.fault.lock().unwrap() = Some(StorageStep::Save);

    let _ = Trigger::Continue.apply(&runtime, run);
    let _ = runtime.wait(run).await;

    assert_eq!(stored(&f, run), before);
    assert_eq!(f.model.calls.load(Ordering::SeqCst), calls);
}

// Given: a restore whose intent is saved and whose provider admission has not answered yet
// When: the run is cancelled there
// Then: the evidence is already used up and no request was sent
#[tokio::test]
async fn an_admission_given_up_after_its_intent_was_saved_has_used_the_evidence() {
    let mut f = Fixture::with_admission(1, true);
    f.model.admission_release.add_permits(1);
    let run = f.start();
    f.model.entered.notified().await;
    f.model.admission_entered.notified().await;
    f.runtime.request_quiesce();
    f.model.release.add_permits(1);
    assert_eq!(f.entered.recv().await, Some(0));
    f.release[0].add_permits(1);
    f.runtime.wait_quiesced().await.unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    assert_eq!(boundary(&f, run), Some(CheckpointBoundary::ToolsApplied));
    let calls = f.model.calls.load(Ordering::SeqCst);
    let runtime = new_process(&f);

    Trigger::Continue.apply(&runtime, run).unwrap();
    f.model.admission_entered.notified().await;
    assert_eq!(boundary(&f, run), None);
    runtime.cancel(run).unwrap();
    assert!(matches!(
        runtime.wait(run).await,
        Err(crate::RuntimeError::RunTerminated { .. })
    ));

    assert_eq!(boundary(&f, run), None);
    assert_eq!(f.model.calls.load(Ordering::SeqCst), calls);
}
