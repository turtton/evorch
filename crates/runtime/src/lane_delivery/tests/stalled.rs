//! A destination whose delivery attempts keep failing is reported as stalled, and the report
//! ends with its recovery. Every attempt is driven explicitly and what it reported is read
//! up to a marker the test emits afterwards, so nothing here waits for time to pass.
use super::*;
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, event::diagnostic_codes as codes};

const MARKER: &str = "stall-test-marker";
const ATTEMPT_FAILED: &str = codes::LANE_DELIVERY_ATTEMPT_FAILED;
const STALLED: &str = codes::LANE_DELIVERY_STALLED;
const CLEARED: &str = codes::LANE_DELIVERY_STALL_CLEARED;

/// The stall diagnostics emitted since the last call (code, detail), in order. Each names its
/// destination thread.
pub(super) async fn reported(f: &mut Fixture, thread: &str) -> Vec<(String, String)> {
    f.runtime.shared.bus.emit(Event::new(DiagnosticEvent {
        source: "test".into(),
        severity: DiagnosticSeverity::Info,
        code: MARKER.into(),
        detail: String::new(),
        run_id: None,
        thread_id: None,
        call_id: None,
    }));
    let mut seen = Vec::new();
    loop {
        let EventKind::Diagnostic(diagnostic) = f.events.recv().await.unwrap().kind else {
            continue;
        };
        if diagnostic.code == MARKER {
            return seen;
        }
        if [ATTEMPT_FAILED, STALLED, CLEARED].contains(&diagnostic.code.as_str()) {
            assert_eq!(diagnostic.thread_id.as_deref(), Some(thread));
            assert_eq!(diagnostic.run_id, None);
            seen.push((diagnostic.code, diagnostic.detail));
        }
    }
}

fn names(seen: &[(String, String)]) -> Vec<&str> {
    seen.iter().map(|(code, _)| code.as_str()).collect()
}

fn deny(host: &Host, reason: Option<LaneDeliveryNack>) {
    *host.deny.lock().unwrap() = reason;
}

async fn attempt(f: &Fixture, host: &Host, reason: LaneDeliveryNack) -> LaneDeliveryOutcome {
    deny(host, Some(reason));
    f.drive().await
}

/// Resolves `delivery-lead` through the fixture's host and one more thread to its own root.
struct TwoDestinations {
    first: Arc<Host>,
    second_thread: &'static str,
    second: LaneDeliveryTarget,
}
impl LaneDeliveryHost for TwoDestinations {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if thread == self.second_thread {
            Ok(self.second.clone())
        } else {
            self.first.resolve(thread)
        }
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        self.first.restore_root(runtime, target)
    }
    fn now_ns(&self) -> i64 {
        self.first.now_ns()
    }
}

#[tokio::test]
async fn three_failed_attempts_stall_the_destination_once_and_a_recovery_clears_it() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "stalled-notice").await;
    let other = f
        .runtime
        .delegate_chat(
            "other-lead",
            Role::Orchestrator,
            "coordinate".into(),
            host.target.authority.clone(),
        )
        .unwrap();
    f.phase(other, AgentRunPhase::Waiting).await;
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(Arc::new(TwoDestinations {
        first: host.clone(),
        second_thread: "other-lead",
        second: LaneDeliveryTarget {
            root_run_id: other,
            generation: 1,
            authority: host.target.authority.clone(),
        },
    }));
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let stalled = |f: &Fixture| f.runtime.lane_delivery_scan_stalled("delivery-lead");

    // Failures one and two: reported on their own, the destination is not stalled yet.
    assert_eq!(
        attempt(&f, &host, LaneDeliveryNack::StorageFailed).await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
    );
    // Another destination scanning normally, and this one's own attempts that end in a
    // stop, a plain unknown thread or a missing thread, are not attempts that succeeded.
    assert_eq!(
        f.runtime.drive_lane_deliveries("other-lead").await.unwrap(),
        LaneDeliveryOutcome::Empty
    );
    assert_eq!(
        attempt(&f, &host, LaneDeliveryNack::Stopped).await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
    );
    assert_eq!(
        attempt(&f, &host, LaneDeliveryNack::StorageFailed).await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
    );
    let seen = reported(&mut f, "delivery-lead").await;
    assert_eq!(names(&seen), [ATTEMPT_FAILED, ATTEMPT_FAILED]);
    assert!(
        seen.iter()
            .all(|(_, detail)| detail.contains("cause=storage_failed"))
    );
    assert!(!stalled(&f));

    // Neutral results between failures neither count nor reset.
    assert_eq!(
        attempt(&f, &host, LaneDeliveryNack::UnknownThread).await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::UnknownThread)
    );
    deny(&host, None);
    assert_eq!(
        f.runtime
            .drive_lane_deliveries("no-such-thread")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::UnknownThread)
    );
    assert_eq!(
        f.runtime.drive_lane_deliveries("other-lead").await.unwrap(),
        LaneDeliveryOutcome::Empty
    );
    assert!(!stalled(&f));
    assert!(reported(&mut f, "delivery-lead").await.is_empty());

    // The third failure is a counted NACK: its own report and the one that it stalled.
    attempt(&f, &host, LaneDeliveryNack::StorageFailed).await;
    let seen = reported(&mut f, "delivery-lead").await;
    assert_eq!(names(&seen), [ATTEMPT_FAILED, STALLED]);
    assert!(seen[1].1.contains("consecutive_failures=3"));
    assert!(stalled(&f));

    // Saturated: later failures keep their own report, the stall is not announced again.
    attempt(&f, &host, LaneDeliveryNack::StorageFailed).await;
    attempt(&f, &host, LaneDeliveryNack::UnknownThread).await;
    assert_eq!(
        names(&reported(&mut f, "delivery-lead").await),
        [ATTEMPT_FAILED]
    );
    assert!(stalled(&f));

    // The pass lists this destination (its notice is pending): it is not found absent.
    deny(&host, Some(LaneDeliveryNack::StorageFailed));
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    assert!(stalled(&f));
    assert_eq!(
        names(&reported(&mut f, "delivery-lead").await),
        [ATTEMPT_FAILED]
    );

    // A delivery recovers it, once.
    deny(&host, None);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.runtime.wait(lead).await.unwrap();
    assert!(!stalled(&f));
    let seen = reported(&mut f, "delivery-lead").await;
    assert_eq!(names(&seen), [CLEARED]);
    assert!(seen[0].1.contains("reason=recovered"));
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert!(reported(&mut f, "delivery-lead").await.is_empty());

    // It starts again from none: two failures do not stall it, the third does.
    for _ in 0..2 {
        attempt(&f, &host, LaneDeliveryNack::StorageFailed).await;
    }
    assert!(!stalled(&f));
    attempt(&f, &host, LaneDeliveryNack::StorageFailed).await;
    assert!(stalled(&f));
    assert_eq!(
        names(&reported(&mut f, "delivery-lead").await),
        [ATTEMPT_FAILED, ATTEMPT_FAILED, ATTEMPT_FAILED, STALLED]
    );
}

#[tokio::test]
async fn a_destination_without_any_lane_is_reported_and_cleared_when_nothing_is_pending() {
    let mut f = Fixture::new();
    let (_, host) = f.lead().await;
    deny(&host, Some(LaneDeliveryNack::StorageFailed));
    for _ in 0..3 {
        f.drive().await;
    }
    assert!(f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert_eq!(
        names(&reported(&mut f, "delivery-lead").await),
        [ATTEMPT_FAILED, ATTEMPT_FAILED, ATTEMPT_FAILED, STALLED]
    );
    // A pass that lists no destination for it has nothing left to deliver there.
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    assert!(!f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    let seen = reported(&mut f, "delivery-lead").await;
    assert_eq!(names(&seen), [CLEARED]);
    assert!(seen[0].1.contains("reason=not_pending"));
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    assert!(reported(&mut f, "delivery-lead").await.is_empty());
}

#[tokio::test]
async fn an_incomplete_enumeration_does_not_prove_the_destination_is_gone() {
    let mut f = Fixture::new();
    let (_, host) = f.lead().await;
    deny(&host, Some(LaneDeliveryNack::StorageFailed));
    for _ in 0..3 {
        f.drive().await;
    }
    assert!(f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    reported(&mut f, "delivery-lead").await;
    // The Lane enumeration reads `lanes`; the PR one does not.
    f.sql("ALTER TABLE lanes RENAME TO lanes_unavailable");
    let store = f.storage.handle();
    assert!(
        store
            .pending_lane_delivery_destinations(String::new())
            .is_err()
    );
    assert!(
        store
            .pending_pr_delivery_destinations(String::new())
            .is_ok()
    );
    assert!(f.runtime.drive_pending_lane_deliveries().await.is_err());
    assert!(f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert!(reported(&mut f, "delivery-lead").await.is_empty());
    f.sql("ALTER TABLE lanes_unavailable RENAME TO lanes");
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    assert!(!f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert_eq!(names(&reported(&mut f, "delivery-lead").await), [CLEARED]);
}

#[tokio::test]
async fn a_failed_claim_counts_without_a_nack_report() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "claim-fails").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);

    // The claim itself fails: an error, not a NACK.
    f.sql("CREATE TRIGGER fail_claim BEFORE INSERT ON lane_delivery_destinations WHEN NEW.thread_id='delivery-lead' BEGIN SELECT RAISE(ABORT,'injected'); END;");
    for _ in 0..2 {
        assert!(
            f.runtime
                .drive_lane_deliveries("delivery-lead")
                .await
                .is_err()
        );
    }
    assert!(!f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert!(
        f.runtime
            .drive_lane_deliveries("delivery-lead")
            .await
            .is_err()
    );
    assert!(f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert_eq!(names(&reported(&mut f, "delivery-lead").await), [STALLED]);
    f.sql("DROP TRIGGER fail_claim");
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.runtime.wait(lead).await.unwrap();
    assert!(!f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert_eq!(names(&reported(&mut f, "delivery-lead").await), [CLEARED]);
}

#[tokio::test]
async fn a_failed_ack_after_the_receipt_does_not_count_toward_the_stall() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "ack-fails").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let fail_claim = "CREATE TRIGGER fail_claim BEFORE INSERT ON lane_delivery_destinations WHEN NEW.thread_id='delivery-lead' BEGIN SELECT RAISE(ABORT,'injected'); END;";
    f.sql(fail_claim);
    for _ in 0..2 {
        assert!(
            f.runtime
                .drive_lane_deliveries("delivery-lead")
                .await
                .is_err()
        );
    }
    f.sql("DROP TRIGGER fail_claim");

    // The input is already in when the ACK fails: that attempt is neither a failure to count
    // nor a recovery.
    f.sql("CREATE TRIGGER fail_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected'); END;");
    assert!(
        f.runtime
            .drive_lane_deliveries("delivery-lead")
            .await
            .is_err()
    );
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(f.receipts(), 1);
    f.sql("DROP TRIGGER fail_ack");
    assert!(!f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert!(reported(&mut f, "delivery-lead").await.is_empty());

    // Two failures stood before it, so the next one is the third.
    host.now.fetch_add(LEASE_NS, Ordering::SeqCst);
    f.sql(fail_claim);
    f.report(&lane, Some(2), LaneStatus::Ready);
    assert!(
        f.runtime
            .drive_lane_deliveries("delivery-lead")
            .await
            .is_err()
    );
    assert!(f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    assert_eq!(names(&reported(&mut f, "delivery-lead").await), [STALLED]);
}

fn run_row(f: &Fixture, run: RunId, set: &str) {
    f.sql(&format!(
        "UPDATE run_contexts SET {set} WHERE run_id = '{run}'"
    ));
}

#[tokio::test]
async fn an_unreadable_snapshot_counts_as_a_storage_failure_before_the_claim() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "unreadable-snapshot").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    // A BLOB where the header's name is read as text: the read itself fails.
    run_row(&f, lead, "name = X'ff00'");
    let store = f.runtime.shared.run_store.get().unwrap();
    assert!(store.restore_record(lead).is_err());
    for _ in 0..3 {
        assert_eq!(
            f.drive().await,
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
        );
    }
    assert!(f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    let seen = reported(&mut f, "delivery-lead").await;
    assert_eq!(
        names(&seen),
        [ATTEMPT_FAILED, ATTEMPT_FAILED, ATTEMPT_FAILED, STALLED]
    );
    assert!(
        seen[..3]
            .iter()
            .all(|(_, d)| d.contains("cause=storage_failed"))
    );
}

#[tokio::test]
async fn an_undecodable_descriptor_counts_though_it_is_reported_as_an_unknown_thread() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "undecodable-descriptor").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let body = r#"{"unexpected":true}"#;
    run_row(
        &f,
        lead,
        &format!("config_json = '{body}', config_len = {}", body.len()),
    );
    let store = f.runtime.shared.run_store.get().unwrap();
    let record = store.restore_record(lead).unwrap().unwrap();
    assert!(
        serde_json::from_str::<crate::restore::RunRestoreDescriptor>(&record.config_json).is_err()
    );
    for _ in 0..3 {
        assert_eq!(
            f.drive().await,
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::UnknownThread)
        );
    }
    assert!(f.runtime.lane_delivery_scan_stalled("delivery-lead"));
    let seen = reported(&mut f, "delivery-lead").await;
    assert_eq!(
        names(&seen),
        [ATTEMPT_FAILED, ATTEMPT_FAILED, ATTEMPT_FAILED, STALLED]
    );
    assert!(
        seen[..3]
            .iter()
            .all(|(_, d)| d.contains("cause=descriptor_decode"))
    );
    // The same NACK from the host, with a readable descriptor, is only a plain refusal.
    host.deny.lock().unwrap().take();
    for _ in 0..4 {
        assert_eq!(
            f.runtime
                .drive_lane_deliveries("another-thread")
                .await
                .unwrap(),
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::UnknownThread)
        );
    }
    assert!(!f.runtime.lane_delivery_scan_stalled("another-thread"));
}
