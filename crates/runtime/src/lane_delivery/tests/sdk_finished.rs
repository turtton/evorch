//! A lane root that finished on the Claude Agent SDK backend and has no session left cannot be
//! woken. The wake is refused before any admission or model request, and the Failed report of the
//! lane says why. Everything else that fails a wake keeps its generic report.
use super::monitor::{MINUTE, episodes, owned};
use super::setup_required::{LaneHost, authority, pending, queue_delivery};
use super::*;
use crate::escalation_review::support::SingleStorageQuestion as _;
use event_bus::lane::{LaneNudgeState, LaneStallClassification as Class};
use integration::{MANUAL_SOURCES, attention};
use storage::lane_delivery::{LaneRecoveryState, RESTORE_FAILED_SUMMARY};

const NOTHING_SENT: &str = "Nothing was sent to its model";
const GENERIC_NUDGE_SUMMARY: &str = "Runtime recovery failed; inspect the run diagnostic.";

fn pin(chain: &str, position: usize, model: &str) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: chain.into(),
        position,
        profile: "claude".into(),
        model: model.into(),
        attributes: config::ModelAttributes::default(),
    }
}

/// Rewrites the saved route pins of `run` as a run the SDK backend answered in would have
/// saved them. Whether its continuation is then served by the SDK stays the model's answer.
fn answered_on_sdk(f: &Fixture, run: RunId) {
    let store = f.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    descriptor.route_pins = vec![
        pin("@backend", 0, "agent-sdk"),
        pin("@first-sdk-end", 2, ""),
    ];
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    f.storage.handle().upsert_run_context(&record).unwrap();
}

/// `run` is served by the SDK backend, and its session is gone.
pub(super) fn session_gone(f: &Fixture, run: RunId) {
    answered_on_sdk(f, run);
    f.model.sdk_runs.lock().unwrap().insert(run.to_string());
}

/// What `run` has asked of the model so far: its admissions and its requests.
fn asked_of_model(f: &Fixture, run: RunId) -> (usize, usize) {
    let id = run.to_string();
    let admitted = f
        .model
        .admitted
        .lock()
        .unwrap()
        .iter()
        .filter(|admitted| **admitted == id)
        .count();
    let requests = f
        .model
        .tool_names
        .lock()
        .unwrap()
        .iter()
        .filter(|(owner, _)| *owner == id)
        .count();
    (admitted, requests)
}

fn target(root: RunId) -> LaneDeliveryTarget {
    LaneDeliveryTarget {
        root_run_id: root,
        generation: 1,
        authority: authority(),
    }
}

fn restore_failed_reports(
    f: &Fixture,
    lane: &crate::lanes::LaneOpened,
) -> Vec<event_bus::LaneReport> {
    f.storage
        .handle()
        .lane_reports(&lane.lane_id, 0, 50)
        .unwrap()
        .reports
        .into_iter()
        .filter(|report| report.reason_code.as_deref() == Some("restore_failed"))
        .collect()
}

/// The requests the model got for `run`, in order.
fn requests_of(f: &Fixture, run: RunId) -> Vec<Vec<Message>> {
    let id = run.to_string();
    let names = f.model.tool_names.lock().unwrap();
    let requests = f.model.requests.lock().unwrap();
    names
        .iter()
        .zip(requests.iter())
        .filter(|((owner, _), _)| *owner == id)
        .map(|(_, messages)| messages.clone())
        .collect()
}

/// The reason, as the report says it: the whole of it is within the first 256 bytes, which is
/// what an attention item and a list preview show.
fn assert_reason_reported(summary: &str, root: RunId) {
    assert!(
        summary.starts_with(
            "This lane's root could not be woken: this run was served by the Claude Agent SDK backend and has finished;"
        ),
        "{summary}"
    );
    assert!(summary.contains(NOTHING_SENT), "{summary}");
    assert!(summary.contains(&format!("(run {root})")), "{summary}");
    assert!(summary.ends_with("open a new lane."), "{summary}");
    assert!(
        summary[..256].contains("its SDK session ended with it")
            && summary[..256]
                .contains("Send a message to the root conversation or press Continue there"),
        "why it cannot be woken and the way on are within the preview: {summary}"
    );
    assert!(
        summary.contains("Send a message to the root conversation or press Continue there"),
        "the way on is in the report: {summary}"
    );
    assert!(!summary.contains("explicitly Resume"), "{summary}");
    assert!(!summary.contains("close the lane"), "{summary}");
    assert!(summary.len() <= 1024);
}

/// Queues for the lane root an answer the user gave to a question of its own that its lead
/// never handed over: a delivery that wakes, but carries no input of the lead.
fn queue_unrouted_answer(f: &Fixture, lane: &crate::lanes::LaneOpened) {
    let root = lane.root_run_id.to_string();
    let question = event_bus::UserQuestion::new_single(
        "unrouted",
        &root,
        &root,
        "lane",
        "which scope?",
        vec![],
        true,
    );
    let id = question.id.clone();
    let store = f.storage.handle();
    store
        .create_lane_question(
            lane.lane_id.clone(),
            question,
            event_bus::lane::QuestionRequester {
                run_id: root.clone(),
                root_run_id: root,
                thread_id: lane.thread_id.clone(),
            },
            LaneDeliveryBinding::Unbound,
            100,
        )
        .unwrap();
    store
        .answer_user_question(
            &id,
            "continue",
            &event_bus::AnswerOrigin::Host {
                channel: Default::default(),
            },
        )
        .unwrap();
}

// Given: a lane root that finished on the SDK backend whose session is gone, with a lead's
//        input, alone or beside a delivery that would not wake it on its own
// When: its delivery is driven
// Then: the gate does not refuse it as a wake without an input of the lead
#[tokio::test]
async fn a_lead_input_passes_the_session_gate_of_a_finished_lane_root() {
    MANUAL_SOURCES
        .scope((), async {
            for mixed in [false, true] {
                let mut f = Fixture::new();
                let (lead, _) = f.lead().await;
                let lane = f.lane(lead, "sdk-lead-input").await;
                let root = lane.root_run_id;
                f.finish(root).await;
                f.model.finish.store(false, Ordering::SeqCst);
                session_gone(&f, root);
                queue_delivery(&f, lead, &lane, "again");
                if mixed {
                    queue_unrouted_answer(&f, &lane);
                }
                let host = Arc::new(LaneHost {
                    targets: Mutex::new(HashMap::from([(lane.thread_id.clone(), target(root))])),
                    restores: Mutex::default(),
                });
                *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());

                // This fixture has no SDK run directory, so the restore stops after the
                // gate, at the record of the continuation.
                assert_eq!(
                    f.runtime
                        .drive_lane_deliveries(&lane.thread_id)
                        .await
                        .unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed),
                    "mixed={mixed}"
                );

                for report in restore_failed_reports(&f, &lane) {
                    assert!(
                        !report
                            .summary
                            .contains("This lane's root could not be woken"),
                        "mixed={mixed}: {}",
                        report.summary
                    );
                }
            }
        })
        .await;
}

// Given: a lane root that finished on the SDK backend whose session is gone, with a deliverable
//        notice that is no input of its lead queued for it, and the lead's thread bound
// When: its delivery is driven six times, then the lead's delivery of the report is driven
// Then: every attempt is refused before any admission or request of the root; the third
//       suppresses the episode; exactly one Failed report names the reason and says where to
//       go; it shows on the attention item; and the lead's next request only appends the report
//       to what the lead was sent
#[tokio::test(start_paused = true)]
async fn a_finished_sdk_lane_root_is_not_woken_without_a_lead_input_and_the_report_says_why() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, lead_host) = f.lead().await;
            let lane = f.lane(lead, "sdk-gone").await;
            let root = lane.root_run_id;
            f.finish(root).await;
            f.model.finish.store(false, Ordering::SeqCst);
            session_gone(&f, root);
            queue_unrouted_answer(&f, &lane);
            let host = Arc::new(LaneHost {
                targets: Mutex::new(HashMap::from([
                    (lane.thread_id.clone(), target(root)),
                    ("delivery-lead".into(), lead_host.target.clone()),
                ])),
                restores: Mutex::default(),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
            f.model.admission_required.store(true, Ordering::SeqCst);
            let before = asked_of_model(&f, root);

            for attempt in 1..=6 {
                let outcome = f
                    .runtime
                    .drive_lane_deliveries(&lane.thread_id)
                    .await
                    .unwrap();
                if attempt <= 3 {
                    assert_eq!(
                        outcome,
                        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                    );
                    assert_eq!(host.wakes(&lane), attempt);
                }
                assert_eq!(asked_of_model(&f, root), before, "attempt {attempt}");
            }
            assert_eq!(host.wakes(&lane), 3, "a suppressed episode is not woken");
            assert!(pending(&f, &lane.thread_id) > 0, "the input is kept");
            let episode = f
                .storage
                .handle()
                .active_lane_recovery(lane.thread_id.clone())
                .unwrap()
                .unwrap();
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            assert_eq!(episode.attempts, 3);
            assert_eq!(episode.last_failure_class.as_deref(), Some("restore_failed"));

            let reports = restore_failed_reports(&f, &lane);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].status, LaneStatus::Failed);
            assert!(!reports[0].needs_human);
            assert_reason_reported(&reports[0].summary, root);
            let shown = attention(&f);
            assert!(
                shown
                    .iter()
                    .any(|item| item.summary.contains("This lane's root could not be woken")),
                "{shown:?}"
            );

            // The report reaches the lead as one more input after what the lead was sent.
            let sent = requests_of(&f, lead);
            let last = sent.last().expect("the lead's first turn").clone();
            let delivered = f
                .runtime
                .drive_lane_deliveries("delivery-lead")
                .await
                .unwrap();
            assert!(
                matches!(delivered, LaneDeliveryOutcome::Delivered { notifications } if notifications >= 1),
                "{delivered:?}"
            );
            f.phase(lead, AgentRunPhase::Waiting).await;
            let now = requests_of(&f, lead);
            assert_eq!(now.len(), sent.len() + 1);
            let next = now.last().unwrap();
            assert_eq!(next[..last.len()], last[..]);
            assert_eq!(next.len(), last.len() + 2, "the reply and the new input");
            assert_eq!(next.last().unwrap().role, providers::Role::User);
            assert_eq!(asked_of_model(&f, root), before);
        })
        .await;
}

// Given: a lane root that failed after accepting the lead's input, before presenting it, and
//        whose saved history the SDK backend answered in
// When: its recovery is driven three times
// Then: each is refused before any admission or request of the root, and the report says why
#[tokio::test]
async fn the_recovery_of_a_received_input_names_the_refusal_too() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "sdk-received").await;
            let root = lane.root_run_id;
            let host = Arc::new(LaneHost {
                targets: Mutex::new(HashMap::from([(lane.thread_id.clone(), target(root))])),
                restores: Mutex::default(),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
            queue_delivery(&f, lead, &lane, "received");
            let (release, pending_failure) = tokio::sync::oneshot::channel();
            *f.model.fail_after.lock().unwrap() = Some(pending_failure);
            f.model.fail_next.store(true, Ordering::SeqCst);
            assert_eq!(
                f.runtime
                    .drive_lane_deliveries(&lane.thread_id)
                    .await
                    .unwrap(),
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            release.send(()).unwrap();
            assert_eq!(f.runtime.wait(root).await.unwrap(), AgentRunPhase::Error);
            assert_eq!(
                pending(&f, &lane.thread_id),
                0,
                "the input was acknowledged"
            );
            session_gone(&f, root);
            f.model.admission_required.store(true, Ordering::SeqCst);
            let before = asked_of_model(&f, root);
            for attempt in 1..=3 {
                assert_eq!(
                    f.runtime
                        .drive_lane_deliveries(&lane.thread_id)
                        .await
                        .unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                );
                assert_eq!(host.wakes(&lane), attempt);
                assert_eq!(asked_of_model(&f, root), before);
            }
            let reports = restore_failed_reports(&f, &lane);
            assert_eq!(reports.len(), 1);
            assert_reason_reported(&reports[0].summary, root);
        })
        .await;
}

// Given: a lane root whose saved history the SDK backend answered in, where
//        (a) the router sends its continuation elsewhere, (b) the router cannot be asked, and
//        (c) the host fails the wake itself
// When: its delivery is driven
// Then: (a) the wake goes on and the root is admitted and asked, which shows that the counts of
//       the other cases measure something; (b) and (c) fail the generic way, with no reason
//       from the router's error or the SDK in the report
#[tokio::test(start_paused = true)]
async fn only_a_settled_refusal_of_the_session_is_named() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "controls").await;
            let root = lane.root_run_id;
            f.finish(root).await;
            f.model.finish.store(false, Ordering::SeqCst);
            answered_on_sdk(&f, root);
            queue_delivery(&f, lead, &lane, "again");
            let host = Arc::new(LaneHost {
                targets: Mutex::new(HashMap::from([(lane.thread_id.clone(), target(root))])),
                restores: Mutex::default(),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
            f.model.admission_required.store(true, Ordering::SeqCst);

            // (a) The router does not send it to the SDK.
            let before = asked_of_model(&f, root);
            assert_eq!(
                f.runtime
                    .drive_lane_deliveries(&lane.thread_id)
                    .await
                    .unwrap(),
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            let after = asked_of_model(&f, root);
            assert!(
                after.0 > before.0 && after.1 > before.1,
                "{before:?} {after:?}"
            );
            assert!(restore_failed_reports(&f, &lane).is_empty());

            // (b) The continuation cannot be routed at all.
            f.phase(root, AgentRunPhase::Waiting).await;
            f.finish(root).await;
            f.model.finish.store(false, Ordering::SeqCst);
            answered_on_sdk(&f, root);
            f.model
                .route_errors
                .lock()
                .unwrap()
                .insert(root.to_string());
            f.model.sdk_runs.lock().unwrap().insert(root.to_string());
            queue_delivery(&f, lead, &lane, "routed");
            let before = asked_of_model(&f, root);
            for _ in 0..3 {
                assert_eq!(
                    f.runtime
                        .drive_lane_deliveries(&lane.thread_id)
                        .await
                        .unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                );
            }
            assert_eq!(asked_of_model(&f, root), before);
            let reports = restore_failed_reports(&f, &lane);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].summary, RESTORE_FAILED_SUMMARY);
            assert!(!reports[0].summary.contains("injected routing failure"));
        })
        .await;

    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "host-failure").await;
            let root = lane.root_run_id;
            f.finish(root).await;
            f.model.finish.store(false, Ordering::SeqCst);
            session_gone(&f, root);
            queue_delivery(&f, lead, &lane, "again");
            let host = owned(&f, &lane);
            host.fail.store(true, Ordering::SeqCst);
            for _ in 0..3 {
                assert_eq!(
                    f.runtime
                        .drive_lane_deliveries(&lane.thread_id)
                        .await
                        .unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                );
            }
            let reports = restore_failed_reports(&f, &lane);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].summary, RESTORE_FAILED_SUMMARY);
        })
        .await;
}

// Given: a finished lead whose SDK session is gone, and a lane's Ready report for it
// When: the lead's delivery is driven three times
// Then: each is refused before any admission or request of the lead and the episode is
//       suppressed; the lane gets no report: only the lane's own root does
#[tokio::test(start_paused = true)]
async fn a_lead_without_its_sdk_session_is_refused_and_no_lane_report_is_made() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "to-lead").await;
            f.finish(lead).await;
            f.model.finish.store(false, Ordering::SeqCst);
            session_gone(&f, lead);
            f.report(&lane, Some(1), LaneStatus::Ready);
            f.model.admission_required.store(true, Ordering::SeqCst);
            let before = asked_of_model(&f, lead);
            for _ in 0..3 {
                assert_eq!(
                    f.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                );
                assert_eq!(asked_of_model(&f, lead), before);
            }
            let episode = f
                .storage
                .handle()
                .active_lane_recovery("delivery-lead".into())
                .unwrap()
                .unwrap();
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            assert!(restore_failed_reports(&f, &lane).is_empty());
        })
        .await;
}

// Given: a lane root that finished silently on the SDK backend, whose nudge is the only thing
//        queued for it, and one whose wake the host fails itself
// When: the nudge is delivered
// Then: the stall episode fails the way it always did and the one Failed report says why for
//       the SDK refusal (and stays generic for the host's failure), with no admission or request
//       of the root; a restart does not wake it again
#[tokio::test(start_paused = true)]
async fn a_nudge_refused_for_a_gone_sdk_session_fails_with_its_reason() {
    for sdk in [true, false] {
        let mut f = Fixture::new();
        let (lead, _) = f.lead().await;
        let lane = f.lane(lead, "nudged").await;
        let root = lane.root_run_id;
        let host = owned(&f, &lane);
        f.finish(root).await;
        f.model.finish.store(false, Ordering::SeqCst);
        f.runtime.monitor_lanes().unwrap();
        host.now.fetch_add(5 * MINUTE, Ordering::SeqCst);
        f.runtime.monitor_lanes().unwrap();
        if sdk {
            session_gone(&f, root);
            f.model.admission_required.store(true, Ordering::SeqCst);
        } else {
            host.fail.store(true, Ordering::SeqCst);
        }
        let before = asked_of_model(&f, root);
        assert_eq!(
            f.runtime
                .drive_lane_deliveries(&lane.thread_id)
                .await
                .unwrap(),
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
        );
        let failed = episodes(&f)[0].clone();
        assert_eq!(failed.nudge_state, LaneNudgeState::Failed);
        assert_eq!(failed.classification, Class::RestoreUnavailable);
        let reports = restore_failed_reports(&f, &lane);
        assert_eq!(reports.len(), 1, "sdk={sdk}");
        if sdk {
            assert_reason_reported(&reports[0].summary, root);
        } else {
            assert_eq!(reports[0].summary, GENERIC_NUDGE_SUMMARY);
        }
        assert_eq!(asked_of_model(&f, root), before);
        assert_eq!(f.receipts(), 0);
    }
}

fn scope_of(run: &str) -> LaneWakeScope {
    LaneWakeScope {
        thread: "t".into(),
        owner: LaneDeliveryOwner {
            root_run_id: run.into(),
            generation: 1,
        },
        reminder: false,
        received_reminder_project: None,
        refusal: None,
    }
}

fn noted() -> Option<&'static str> {
    LANE_WAKE.with(|scope| scope.borrow().as_ref().and_then(|scope| scope.refusal))
}

// Given: refusals noted inside and outside a delivery's wake scope, for its run and another
// When: scopes are nested and left
// Then: only the run of the innermost scope records, and each slot comes back as it was
#[test]
fn a_refusal_is_noted_only_in_the_wake_scope_of_its_own_run() {
    note_lane_wake_refusal("run-a", "outside any scope");
    assert_eq!(noted(), None);
    let outer = enter_lane_wake(scope_of("run-a"));
    {
        let _inner = enter_lane_wake(scope_of("run-b"));
        note_lane_wake_refusal("run-a", "another run");
        assert_eq!(noted(), None);
        note_lane_wake_refusal("run-b", "inner");
        assert_eq!(noted(), Some("inner"));
    }
    assert_eq!(noted(), None, "the outer slot is back as it was");
    note_lane_wake_refusal("run-a", "outer");
    assert_eq!(noted(), Some("outer"));
    drop(outer);
    assert!(current_lane_wake().is_none());
}

struct NotingHost {
    target: LaneDeliveryTarget,
    nack: LaneDeliveryNack,
}
impl LaneDeliveryHost for NotingHost {
    fn resolve(&self, _: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        Ok(self.target.clone())
    }
    fn restore_root(
        &self,
        _: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        note_lane_wake_refusal(&target.root_run_id.to_string(), "a fixed reason");
        Err(self.nack)
    }
}

// Given: a host that notes a refusal for the wake and then fails it
// When: it fails with RestoreFailed, and with another NACK
// Then: only the RestoreFailed carries the reason, and the slot is empty afterwards
#[tokio::test]
async fn only_a_restore_failed_carries_the_refusal_out_of_the_wake() {
    let mut f = Fixture::new();
    let (_, lead_host) = f.lead().await;
    for (nack, expected) in [
        (LaneDeliveryNack::RestoreFailed, Some("a fixed reason")),
        (LaneDeliveryNack::Stopped, None),
    ] {
        let host = NotingHost {
            target: lead_host.target.clone(),
            nack,
        };
        let explained = f.runtime.restore_for_delivery_explained(
            &host,
            "delivery-lead",
            &host.target,
            false,
            None,
        );
        assert_eq!(explained, Err((nack, expected)));
        assert!(current_lane_wake().is_none());
    }
}

/// `run` is served by the SDK backend, its first request got no adopted answer (its saved history
/// holds its input only) and no session is left.
fn first_request_unanswered(f: &Fixture, run: RunId) {
    let store = f.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    descriptor.route_pins = vec![pin("@backend", 0, "agent-sdk")];
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    let mut messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    messages.retain(|message| {
        message.role != providers::Role::Assistant && !crate::sdk_finished::has_tool_result(message)
    });
    record.messages_json = serde_json::to_string(&messages).unwrap();
    f.storage.handle().upsert_run_context(&record).unwrap();
    f.model.sdk_runs.lock().unwrap().insert(run.to_string());
}

// Given: a lane root whose first SDK request got no adopted answer, with a deliverable input
//        queued for it
// When: its delivery is driven three times
// Then: each is refused before any admission or request of the root, the input is kept, and the
//       one Failed report says that only a message to the root conversation continues it
#[tokio::test(start_paused = true)]
async fn a_lane_root_whose_first_sdk_request_got_no_answer_is_not_woken() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "sdk-unanswered").await;
            let root = lane.root_run_id;
            f.finish(root).await;
            f.model.finish.store(false, Ordering::SeqCst);
            first_request_unanswered(&f, root);
            queue_delivery(&f, lead, &lane, "again");
            let host = Arc::new(LaneHost {
                targets: Mutex::new(HashMap::from([(lane.thread_id.clone(), target(root))])),
                restores: Mutex::default(),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
            f.model.admission_required.store(true, Ordering::SeqCst);
            let before = asked_of_model(&f, root);

            for _ in 0..3 {
                assert_eq!(
                    f.runtime
                        .drive_lane_deliveries(&lane.thread_id)
                        .await
                        .unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                );
                assert_eq!(asked_of_model(&f, root), before);
            }

            assert!(pending(&f, &lane.thread_id) > 0, "the input is kept");
            let reports = restore_failed_reports(&f, &lane);
            assert_eq!(reports.len(), 1);
            assert_reason_reported(&reports[0].summary, root);
        })
        .await;
}
