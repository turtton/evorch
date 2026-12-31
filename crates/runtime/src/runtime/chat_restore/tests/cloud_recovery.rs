//! What one chat restore does with a cloud ledger (ADR 0056 §10), at its insertion points:
//! a local run is left as it was read, an archived wait adopts nothing, and history of
//! unknown provenance can still be told.

use std::collections::BTreeMap;

use super::*;
use crate::cloud_exec::recovery::test_hooks::{JOURNAL_READS, LANE_READS, RECEIPT_READS};
use crate::cloud_exec::{CloudInterruptionLedger, Refusal};
use crate::restore::{InterruptedToolCall, RestoredState};

async fn restored_terminal(
    fixture: &Fixture,
) -> (RunId, storage::RunContextRecord, RunRestoreDescriptor) {
    let run = fixture.terminal().await;
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let record = store.restore_record(run).unwrap().unwrap();
    let descriptor = serde_json::from_str(&record.config_json).unwrap();
    (run, record, descriptor)
}

fn restored(fixture: &Fixture, run: RunId) -> RestoredState {
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(run).unwrap().unwrap();
    RestoredState::for_conversation_bundle(&bundle).unwrap()
}

/// The ledger and the interrupted call of a cloud run.
fn interrupt(descriptor: &mut RunRestoreDescriptor, run_id: &str) {
    descriptor.cloud_interruptions = Some(CloudInterruptionLedger {
        run_id: run_id.into(),
        calls: BTreeMap::from([("c1".to_owned(), "interruption-1".to_owned())]),
    });
    descriptor.interrupted_tool_calls = vec![InterruptedToolCall {
        call_id: "c1".into(),
        tool_name: "shell".into(),
        result_observed: true,
        may_have_side_effects: true,
    }];
}

/// Everything a restore would save or send, as bytes where storage keeps bytes.
fn saved_forms(
    record: &storage::RunContextRecord,
    descriptor: &RunRestoreDescriptor,
    restored: &RestoredState,
) -> (
    String,
    String,
    String,
    crate::restore::provenance::ConversationProvenance,
    bool,
) {
    (
        record.messages_json.clone(),
        serde_json::to_string(descriptor).unwrap(),
        serde_json::to_string(&restored.messages).unwrap(),
        restored.provenance.clone(),
        restored.turn_completed,
    )
}

#[tokio::test]
async fn a_local_run_is_left_as_it_was_read_and_nothing_cloud_is_read() {
    let fixture = Fixture::new();
    let (run, mut record, mut descriptor) = restored_terminal(&fixture).await;
    let mut restored = restored(&fixture, run);
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut events = fixture.runtime.shared.bus.subscribe();
    JOURNAL_READS.set(0);
    RECEIPT_READS.set(0);
    LANE_READS.set(0);
    let read = saved_forms(&record, &descriptor, &restored);

    // A reserved-looking message ID is an ordinary one for a run without a ledger.
    let mut cloud = fixture
        .runtime
        .recover_cloud_calls(
            store,
            run,
            &descriptor,
            Some("thread"),
            Some("cloud-recovery-x"),
            false,
            &mut restored,
        )
        .unwrap();
    assert_eq!(saved_forms(&record, &descriptor, &restored), read);

    let mut host_input = storage::HostInputWrite::default();
    cloud
        .keep_notices(
            &mut record,
            &mut descriptor,
            &restored,
            &mut host_input,
            false,
        )
        .unwrap();
    cloud.fix_report_lane(&fixture.runtime, store, run, Some("thread"));
    cloud.report(&fixture.runtime, run, 1);

    assert_eq!(saved_forms(&record, &descriptor, &restored), read);
    assert_eq!(host_input, storage::HostInputWrite::default());
    assert_eq!(
        (JOURNAL_READS.get(), RECEIPT_READS.get(), LANE_READS.get()),
        (0, 0, 0)
    );
    assert!(events.drain_pending_snapshot().is_empty());

    fixture
        .runtime
        .continue_goal(
            run,
            "again".into(),
            RunConfig {
                initial_prompt_id: Some("cloud-recovery-x".into()),
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test]
async fn an_archived_wait_adopts_nothing_but_is_still_judged() {
    let fixture = Fixture::new();
    let (run, mut record, mut descriptor) = restored_terminal(&fixture).await;
    let mut restored = restored(&fixture, run);
    let store = fixture.runtime.shared.run_store.get().unwrap();
    interrupt(&mut descriptor, &run.to_string());
    let mut events = fixture.runtime.shared.bus.subscribe();
    let read = saved_forms(&record, &descriptor, &restored);
    RECEIPT_READS.set(0);

    let mut cloud = fixture
        .runtime
        .recover_cloud_calls(store, run, &descriptor, None, None, true, &mut restored)
        .unwrap();
    let mut host_input = storage::HostInputWrite::default();
    cloud
        .keep_notices(
            &mut record,
            &mut descriptor,
            &restored,
            &mut host_input,
            false,
        )
        .unwrap();

    assert_eq!(saved_forms(&record, &descriptor, &restored), read);
    assert_eq!(host_input, storage::HostInputWrite::default());
    assert_eq!(RECEIPT_READS.get(), 0);
    let warned = events.drain_pending_snapshot().into_iter().any(|event| {
        matches!(event.kind, event_bus::EventKind::Diagnostic(diagnostic)
            if diagnostic.code == event_bus::event::diagnostic_codes::CLOUD_RECOVERY_ATTENTION)
    });
    assert!(warned);

    interrupt(&mut descriptor, "another-run");
    let refused = fixture.runtime.recover_cloud_calls(
        store,
        run,
        &descriptor,
        None,
        None,
        true,
        &mut restored,
    );
    assert_eq!(refused.err(), Some(Refusal::LedgerOfAnotherRun));
}

#[tokio::test]
async fn a_history_of_unknown_provenance_can_still_be_told() {
    let fixture = Fixture::new();
    let (run, record, mut descriptor) = restored_terminal(&fixture).await;
    let mut restored = RestoredState::from_record(&record).unwrap();
    let store = fixture.runtime.shared.run_store.get().unwrap();
    interrupt(&mut descriptor, &run.to_string());
    let before = restored.messages.len();

    fixture
        .runtime
        .recover_cloud_calls(store, run, &descriptor, None, None, false, &mut restored)
        .unwrap();

    assert_eq!(restored.messages.len(), before + 1);
    assert!(!restored.turn_completed);
    assert_eq!(
        restored
            .provenance
            .is_native_input(&restored.messages, before, 0),
        None
    );
}
