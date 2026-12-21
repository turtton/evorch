//! A started lane whose provider is not set up: its wake is refused by the run's admission, which
//! only the user can mend. One refusal suppresses the episode and tells the lead once; the
//! delivery worker never wakes the lane again, not after time passes and not after a restart,
//! while another lane's delivery goes on; a human's continuation of the lane chat after the
//! set-up resumes it.
use super::*;
use crate::lane_instructions::{LaneInstructionAction, LaneInstructionRequest};
use integration::MANUAL_SOURCES;
use storage::lane_delivery::{LaneRecoveryState, SETUP_REQUIRED};

/// Resolves each lane's thread to its root and counts the wakes of every thread.
pub(super) struct LaneHost {
    pub(super) targets: Mutex<HashMap<String, LaneDeliveryTarget>>,
    pub(super) restores: Mutex<HashMap<String, usize>>,
}
impl LaneDeliveryHost for LaneHost {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        self.targets
            .lock()
            .unwrap()
            .get(thread)
            .cloned()
            .ok_or(LaneDeliveryNack::UnknownThread)
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        let thread = self
            .targets
            .lock()
            .unwrap()
            .iter()
            .find(|(_, candidate)| candidate.root_run_id == target.root_run_id)
            .map(|(thread, _)| thread.clone())
            .unwrap();
        *self.restores.lock().unwrap().entry(thread).or_default() += 1;
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|_| LaneDeliveryNack::RestoreFailed)
    }
}
impl LaneHost {
    pub(super) fn wakes(&self, lane: &crate::lanes::LaneOpened) -> usize {
        self.restores
            .lock()
            .unwrap()
            .get(&lane.thread_id)
            .copied()
            .unwrap_or_default()
    }
}

pub(super) fn authority() -> RunConfig {
    RunConfig {
        conversation: true,
        ..Default::default()
    }
}

/// The lead's instruction to the lane, which leaves one pending notification for the lane's
/// thread to deliver.
pub(super) fn queue_delivery(f: &Fixture, lead: RunId, lane: &crate::lanes::LaneOpened, key: &str) {
    let revision = f
        .storage
        .handle()
        .lane(&lane.lane_id)
        .unwrap()
        .unwrap()
        .management_revision;
    f.runtime
        .send_lane_instruction(
            lead,
            LaneInstructionRequest {
                operation_id: format!("lane-send-{key}"),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: revision,
                expected_brief_revision: 1,
                action: LaneInstructionAction::Supplement {
                    message: format!("continue {key}"),
                },
            },
        )
        .unwrap();
}

pub(super) fn pending(f: &Fixture, thread: &str) -> i64 {
    rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM lane_notifications WHERE destination_thread_id=?1 AND state='pending'",
            [thread],
            |r| r.get(0),
        )
        .unwrap()
}

/// One scan of the real delivery worker, released and awaited to its end.
async fn scan(steps: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerStep>) {
    let step = steps.recv().await.expect("the worker is running");
    step.release.send(()).unwrap();
    step.completed.await.unwrap();
}

// Given: two started lanes whose roots are idle, a deliverable input queued for each, and the
//        provider of one of them not set up
// When: the real delivery worker scans, then three more times with a minute of (virtual) time
//       between scans; then the core restarts and its worker scans; then the provider is set up
//       and a human continues the lane's chat
// Then: the refused lane's wake is tried once and its one failure suppresses the episode, with one
//       report that needs a human; no later scan or restart wakes it; the other lane's delivery
//       completes at the first scan; after the continuation its input is delivered once
#[tokio::test(start_paused = true)]
async fn a_lane_whose_provider_is_not_set_up_is_refused_once_and_woken_again_only_by_a_human() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let refused = f.lane(lead, "setup-refused").await;
            let healthy = f.lane(lead, "setup-healthy").await;
            f.finish(refused.root_run_id).await;
            f.finish(healthy.root_run_id).await;
            queue_delivery(&f, lead, &refused, "refused");
            queue_delivery(&f, lead, &healthy, "healthy");
            f.model.admission_required.store(true, Ordering::SeqCst);
            f.model
                .refuse_setup
                .lock()
                .unwrap()
                .insert(refused.root_run_id.to_string());
            let host = Arc::new(LaneHost {
                targets: Mutex::new(
                    [&refused, &healthy]
                        .into_iter()
                        .map(|lane| {
                            (
                                lane.thread_id.clone(),
                                LaneDeliveryTarget {
                                    root_run_id: lane.root_run_id,
                                    generation: 1,
                                    authority: authority(),
                                },
                            )
                        })
                        .collect(),
                ),
                restores: Mutex::default(),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = None;
            let (tx, mut steps) = tokio::sync::mpsc::unbounded_channel();
            *f.runtime.shared.lanes.delivery.worker_steps.lock().unwrap() = Some(tx);
            let worker = f.runtime.bind_lane_delivery_host(host.clone()).unwrap();
            let thread = refused.thread_id.clone();
            let episode = |f: &Fixture| {
                f.storage
                    .handle()
                    .active_lane_recovery(thread.clone())
                    .unwrap()
            };
            let setup_reports = |f: &Fixture| {
                f.storage
                    .handle()
                    .lane_reports(&refused.lane_id, 0, 50)
                    .unwrap()
                    .into_iter()
                    .filter(|report| report.reason_code.as_deref() == Some(SETUP_REQUIRED))
                    .collect::<Vec<_>>()
            };

            scan(&mut steps).await;
            let first = episode(&f).expect("the refusal is an episode");
            assert_eq!(first.state, LaneRecoveryState::Suppressed);
            assert_eq!(first.attempts, 1);
            assert_eq!(first.last_failure_class.as_deref(), Some(SETUP_REQUIRED));
            assert!(first.requires_chat_resume());
            let reports = setup_reports(&f);
            assert_eq!(reports.len(), 1);
            assert!(reports[0].needs_human);
            assert_eq!(
                reports[0].summary,
                event_bus::setup_required::LANE_SETUP_REQUIRED_SUMMARY
            );
            #[cfg(windows)]
            {
                assert!(reports[0].summary.contains("Windows Core cannot run"));
                assert!(!reports[0].summary.contains("Sign in"));
            }
            assert_eq!(reports[0].status, event_bus::LaneStatus::Failed);
            assert_eq!(host.wakes(&refused), 1);
            assert_eq!(f.model.setup_refusals.load(Ordering::SeqCst), 1);
            assert_eq!(
                pending(&f, &healthy.thread_id),
                0,
                "the healthy lane was delivered"
            );
            let held = pending(&f, &refused.thread_id);
            assert!(held > 0, "the refused lane keeps its input");

            for _ in 0..3 {
                tokio::time::advance(Duration::from_secs(60)).await;
                scan(&mut steps).await;
                assert_eq!(episode(&f).unwrap().attempts, 1);
                assert_eq!(setup_reports(&f).len(), 1);
                assert_eq!(host.wakes(&refused), 1);
                assert_eq!(pending(&f, &refused.thread_id), held);
            }
            assert_eq!(f.model.setup_refusals.load(Ordering::SeqCst), 1);

            // A restart of the core: a new runtime over the same ledger, with its own worker.
            let bus = Arc::new(EventBus::new(1024));
            let restarted = AgentRuntime::new(
                bus.clone(),
                Arc::new(tools::ToolExecutor::new(bus)),
                f.model.clone(),
            )
            .with_run_store(crate::RunStore::open(&f.config, f.storage.handle()).unwrap());
            let (tx, mut restarted_steps) = tokio::sync::mpsc::unbounded_channel();
            *restarted.shared.lanes.delivery.worker_steps.lock().unwrap() = Some(tx);
            let restarted_worker = restarted.bind_lane_delivery_host(host.clone()).unwrap();
            scan(&mut restarted_steps).await;
            assert_eq!(host.wakes(&refused), 1);
            assert_eq!(f.model.setup_refusals.load(Ordering::SeqCst), 1);
            assert_eq!(setup_reports(&f).len(), 1);
            restarted_worker.abort();

            // The user sets the provider up and continues the lane's chat.
            f.model.refuse_setup.lock().unwrap().clear();
            f.runtime
                .resume_chat(refused.root_run_id, authority())
                .unwrap();
            f.phase(refused.root_run_id, AgentRunPhase::Waiting).await;
            scan(&mut steps).await;
            assert_eq!(pending(&f, &refused.thread_id), 0);
            assert_eq!(f.model.setup_refusals.load(Ordering::SeqCst), 1);
            worker.abort();
        })
        .await;
}

// A lane root can fail after accepting the lead's input, but before presenting it to the
// provider. With no outbox input left to claim, recovery must still classify and hold the
// saved Error root on the first setup refusal, even when the lead later cancels it.
#[tokio::test]
async fn setup_refusal_holds_an_error_root_with_acknowledged_unpresented_input() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "setup-after-receipt").await;
            let run = lane.root_run_id;
            let thread = &lane.thread_id;
            let host = Arc::new(LaneHost {
                targets: Mutex::new(HashMap::from([(
                    thread.clone(),
                    LaneDeliveryTarget {
                        root_run_id: run,
                        generation: 1,
                        authority: authority(),
                    },
                )])),
                restores: Mutex::default(),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
            queue_delivery(&f, lead, &lane, "received");
            let (release, pending_failure) = tokio::sync::oneshot::channel();
            *f.model.fail_after.lock().unwrap() = Some(pending_failure);
            f.model.fail_next.store(true, Ordering::SeqCst);
            assert_eq!(
                f.runtime.drive_lane_deliveries(thread).await.unwrap(),
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            assert_eq!(pending(&f, thread), 0, "the instruction was acknowledged");
            release.send(()).unwrap();
            assert_eq!(f.runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
            let handle = f.storage.handle();
            // Exclude the initial execution failure from the recovery-report count.
            let before_recovery = handle
                .lane(&lane.lane_id)
                .unwrap()
                .unwrap()
                .latest_report_seq;
            assert!(
                handle
                    .pending_lane_delivery_destinations(String::new())
                    .unwrap()
                    .contains(thread),
                "the received input still needs presentation"
            );
            assert_eq!(host.wakes(&lane), 0);

            f.model.admission_required.store(true, Ordering::SeqCst);
            f.model.refuse_setup.lock().unwrap().insert(run.to_string());
            for scan in 0..3 {
                if scan == 1 {
                    // This is the same runtime call that makes the lead's cancel tool
                    // return "cancelled". Setup suppression already took effect.
                    f.runtime.cancel(run).unwrap();
                }
                assert_eq!(
                    f.runtime.drive_lane_deliveries(thread).await.unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::SetupRequired)
                );
                let episode = handle
                    .active_lane_recovery(thread.clone())
                    .unwrap()
                    .unwrap();
                assert_eq!(episode.state, LaneRecoveryState::Suppressed);
                assert_eq!(episode.attempts, 1);
                assert_eq!(host.wakes(&lane), 1);
                assert_eq!(f.model.setup_refusals.load(Ordering::SeqCst), 1);
                let reports = handle
                    .lane_reports(&lane.lane_id, before_recovery, 50)
                    .unwrap();
                assert_eq!(reports.len(), 1);
                assert_eq!(reports[0].status, event_bus::LaneStatus::Failed);
                assert_eq!(reports[0].reason_code.as_deref(), Some(SETUP_REQUIRED));
                assert!(reports[0].needs_human);
            }
        })
        .await;
}

/// A pull-request notice ready for delivery to `lane`'s thread, which carries no lane input.
fn pr_notice(f: &Fixture, lane: &crate::lanes::LaneOpened) {
    use storage::pull_request_auto_fix::*;
    use storage::pull_requests::{LinkPullRequest, PullRequestKey};
    let handle = f.storage.handle();
    let key = PullRequestKey::github("owner/repo", 7).unwrap();
    handle
        .link_pull_request(LinkPullRequest {
            thread_id: lane.thread_id.clone(),
            key: key.clone(),
            expected_revision: 0,
            at_ns: 1,
        })
        .unwrap();
    let policy = handle.pr_auto_fix_state(key.clone()).unwrap();
    let notice = handle
        .reserve_pr_notice(PrNoticeReservation {
            key,
            head_sha: format!("{:040x}", 7),
            mode: PrNoticeMode::Manual,
            destination_thread_id: lane.thread_id.clone(),
            link_revision: 1,
            expected_policy_revision: policy.policy_revision,
            success_seq: 1,
            auto_fix_enabled: true,
            now_ns: 100,
        })
        .unwrap();
    let payload = prepare_pr_notice_payload(
        &notice,
        &["unit: failure".into()],
        "2026-01-01T00:00:00Z",
        None,
    );
    handle.ready_pr_notice(notice.notice_id, payload).unwrap();
}

// Given: a started lane whose root is idle and whose provider is not set up, with only a pull
//        request notice pending for it (a source that has no episode of its own)
// When: the notice is delivered, and then driven twice more
// Then: the first wake is refused and its one failure suppresses the destination's episode with
//       one report; neither later drive wakes the lane
#[tokio::test]
async fn a_source_with_no_episode_of_its_own_is_suppressed_by_the_same_refusal() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "setup-pull-request").await;
            f.finish(lane.root_run_id).await;
            pr_notice(&f, &lane);
            f.model.admission_required.store(true, Ordering::SeqCst);
            f.model
                .refuse_setup
                .lock()
                .unwrap()
                .insert(lane.root_run_id.to_string());
            let host = Arc::new(LaneHost {
                targets: Mutex::new(HashMap::from([(
                    lane.thread_id.clone(),
                    LaneDeliveryTarget {
                        root_run_id: lane.root_run_id,
                        generation: 1,
                        authority: authority(),
                    },
                )])),
                restores: Mutex::default(),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
            for _ in 0..3 {
                assert_eq!(
                    f.runtime
                        .drive_lane_deliveries(&lane.thread_id)
                        .await
                        .unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::SetupRequired)
                );
            }
            assert_eq!(host.wakes(&lane), 1);
            assert_eq!(f.model.setup_refusals.load(Ordering::SeqCst), 1);
            let episode = f
                .storage
                .handle()
                .active_lane_recovery(lane.thread_id.clone())
                .unwrap()
                .expect("the destination's episode");
            assert_eq!(episode.attempts, 1);
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            let reports = f
                .storage
                .handle()
                .lane_reports(&lane.lane_id, 0, 50)
                .unwrap();
            assert_eq!(
                reports
                    .iter()
                    .filter(|report| report.reason_code.as_deref() == Some(SETUP_REQUIRED))
                    .count(),
                1
            );
        })
        .await;
}
