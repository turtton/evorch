//! A delivery wake of a lane root whose current execution an `Activated` recovery claim
//! names: only a human's explicit continuation of the lane chat may run it, so the wake is
//! refused once and reported with the run, the reason and the operation, instead of failing
//! three times. Every drive is an explicit barrier; nothing here waits for time to pass.
use super::*;
use crate::quiesce::{DurableInput, ResumeIntent, ResumeWait};
use event_bus::event::diagnostic_codes::LANE_ACTIVATED_CLAIM_NEEDS_RESUME as WARNING;
use storage::lane_control::{LaneAttentionFilter, LaneAttentionKind};

/// Report `reason_code` and failure class of the refusal under test (issue #1572).
const ACTIVATED_CLAIM: &str = "activated_claim_requires_chat_resume";

#[derive(Default)]
struct Observed {
    warnings: Vec<event_bus::DiagnosticEvent>,
    tool_starts: usize,
}

impl Scenario {
    /// The lane root's resumable intent, and an `Activated` claim naming its incarnation as
    /// the claim's new one: the state a cold restart's activation leaves behind.
    fn activate_claim(&self) {
        self.activate_claim_with(false);
    }
    /// [`Self::activate_claim`]; `unknown_tool` leaves a tool call whose outcome is not known in
    /// the intent, which no automatic wake may replay.
    fn activate_claim_with(&self, unknown_tool: bool) {
        let run = self.lane.root_run_id.to_string();
        let db = storage::Database::open(&self.f.config).unwrap();
        let row = db.resume_intent(&run).unwrap().unwrap();
        let incarnation = row.incarnation.clone();
        let mut intent = ResumeIntent::decode(row).unwrap();
        intent.active = true;
        intent.stop_reason = None;
        intent.tool_intent = if unknown_tool {
            vec![crate::restore::InterruptedToolCall {
                call_id: "lost-call".into(),
                tool_name: "shell".into(),
                result_observed: false,
                may_have_side_effects: true,
            }]
        } else {
            Vec::new()
        };
        intent.wait = ResumeWait::AdmissionQueued;
        intent.initial_input = Some(DurableInput {
            id: "initial".into(),
            text: "continue".into(),
            trusted_user: true,
            model_preference_update: crate::ModelPreferenceUpdate::Keep,
        });
        rusqlite::Connection::open(&self.f.config.db_path)
            .unwrap()
            .execute(
                "UPDATE resume_intents SET payload=?2 WHERE run_id=?1",
                rusqlite::params![run, serde_json::to_string(&intent).unwrap()],
            )
            .unwrap();
        let revision = db.resume_intent_revision(&run).unwrap().unwrap();
        self.f.sql(&format!(
            "INSERT INTO recovery_manifests VALUES('activated-manifest',2,1,0,1,0,'[]'); INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('activated-claim','activated-manifest','activated'); INSERT INTO recovery_claim_members VALUES('activated-claim','{run}','earlier-old',{revision},'{incarnation}');"
        ));
    }
    /// A process that restarted: no in-memory run of the root, and a saved root that finished
    /// its turn (so a silent lane is a stall the lane's nudge is for), under a working lane.
    fn as_after_a_restart(&self) {
        self.as_after_an_interrupted_restart();
        self.f.sql(&format!(
            "UPDATE run_contexts SET terminal_phase='Done' WHERE run_id='{}'",
            self.lane.root_run_id
        ));
    }
    /// The lane root after a restart that cut its run short: no in-memory run and a saved
    /// record left at a checkpoint (not `Done`, and not the operator's `Stopped`), the state
    /// the nudge's own precheck judges.
    fn as_after_an_interrupted_restart(&self) {
        self.f.report(&self.lane, None, LaneStatus::Working);
        self.f.sql(&format!(
            "UPDATE run_contexts SET terminal_phase='Checkpoint' WHERE run_id='{}'",
            self.lane.root_run_id
        ));
        crate::runtime::lock_runs(&self.f.runtime.shared.runs).remove(&self.lane.root_run_id);
    }
    fn terminal_phase(&self) -> Option<String> {
        self.f
            .runtime
            .delivery_store()
            .unwrap()
            .restore_record(self.lane.root_run_id)
            .unwrap()
            .map(|record| record.terminal_phase)
    }
    fn activated_reports(&self) -> Vec<event_bus::LaneReport> {
        self.reports()
            .into_iter()
            .filter(|r| r.reason_code.as_deref() == Some(ACTIVATED_CLAIM))
            .collect()
    }
    /// Harness failures of any reason: the notices a human or the lead is told about.
    fn failure_reports(&self) -> usize {
        self.reports()
            .iter()
            .filter(|r| {
                r.producer == event_bus::LaneReportProducer::Harness
                    && r.status == LaneStatus::Failed
            })
            .count()
    }
    fn lead_notices(&self) -> i64 {
        self.query(
            "SELECT count(*) FROM lane_notifications WHERE destination_thread_id='delivery-lead'",
            [],
        )
    }
    /// Warnings of the refusal and tool dispatches since the last call.
    fn observed(&mut self) -> Observed {
        let mut seen = Observed::default();
        for event in self.f.events.drain_pending_snapshot() {
            match event.kind {
                event_bus::EventKind::Diagnostic(d) if d.code == WARNING => seen.warnings.push(d),
                event_bus::EventKind::Tool(event_bus::event::ToolEvent::ToolStarted { .. }) => {
                    seen.tool_starts += 1;
                }
                _ => {}
            }
        }
        seen
    }
    fn refusal_warnings(&mut self) -> Vec<event_bus::DiagnosticEvent> {
        self.observed().warnings
    }
    /// Provider admissions the model has been asked for; the model must be told to require
    /// them first.
    fn admissions(&self) -> usize {
        self.f
            .model
            .admits
            .load(std::sync::atomic::Ordering::SeqCst)
    }
    fn marks(&self) -> i64 {
        self.query(
            "SELECT COALESCE(SUM(notice_consumed),0) FROM lane_recovery_episodes",
            [],
        )
    }
    fn list_report(&self) -> Option<event_bus::LaneReport> {
        let page = self
            .f
            .storage
            .handle()
            .lane_list(storage::lanes::LaneListRequest {
                lead_thread_id: "delivery-lead".into(),
                policy: None,
                cursor: None,
                limit: 10,
                include_closed: true,
            })
            .unwrap();
        page.items
            .into_iter()
            .find(|item| item.lane_id == self.lane.lane_id)
            .expect("the lane is listed")
            .latest_report
    }
    fn attention(&self) -> Vec<LaneAttentionKind> {
        storage::Database::open(&self.f.config)
            .unwrap()
            .lane_attention(
                LaneAttentionFilter {
                    lead_thread_id: "delivery-lead".into(),
                    project_id: None,
                },
                None,
                50,
            )
            .unwrap()
            .items
            .into_iter()
            .filter(|item| item.lane_id == self.lane.lane_id)
            .map(|item| item.kind)
            .collect()
    }
    /// The monitor's own write for a silent lane: a stall episode and its queued nudge. The
    /// monitor itself does not scan a root that is not running, so the same storage calls
    /// it makes are made here.
    fn nudge(&self) {
        let h = self.f.storage.handle();
        let lane = h.lane(&self.lane.lane_id).unwrap().unwrap();
        let owner = storage::lane_delivery::LaneDeliveryOwner {
            root_run_id: self.lane.root_run_id.to_string(),
            generation: 1,
        };
        let destination = h
            .lane_delivery_destination(self.lane.thread_id.clone())
            .unwrap();
        if destination.as_ref().and_then(|d| d.owner.as_ref()) != Some(&owner) {
            h.bind_lane_delivery_destination(
                self.lane.thread_id.clone(),
                destination.map_or(0, |d| d.epoch),
                owner.clone(),
                storage::lane_delivery::LaneDestinationAction::Bind,
            )
            .unwrap();
        }
        let observation = storage::lane_control::ObserveLaneStall {
            lane_id: lane.lane_id.clone(),
            management_revision: lane.management_revision,
            owner,
            progress_anchor: h.lane_progress_anchor(lane.lane_id.clone()).unwrap(),
            classification: event_bus::lane::LaneStallClassification::NoReport,
            at_ns: crate::run_store::review_time_ns(),
        };
        let episode = h.observe_lane_stall(observation.clone()).unwrap();
        let episode = h
            .reclassify_lane_stall(observation.clone(), episode.episode_id, episode.revision)
            .unwrap();
        h.request_lane_nudge(observation, episode.episode_id, episode.revision)
            .unwrap();
    }
    async fn drive_refused(&self, nudge_first: bool) {
        let outcome = self.drive().await;
        assert_eq!(
            outcome,
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume),
            "nudge_first={nudge_first}: wake failures {:?}, Harness Failed reports {}",
            self.logs.wake_failures().len(),
            self.failure_reports()
        );
    }
    fn nudges(&self) -> i64 {
        self.query(
            "SELECT count(*) FROM lane_notifications WHERE event_kind='nudge' AND state='pending'",
            [],
        )
    }
}

/// Issue #1572: the first refused wake is the only one, and it names the run and the
/// operation that continues it. Before the fix the same wake failed three times as an
/// ordinary `restore_failed`, with no operation named.
#[tokio::test]
async fn an_activated_claim_wake_is_refused_and_reported_once() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.activate_claim();
            let requests = s.provider_requests();
            let receipts = s.lane_receipts();
            let failures0 = s.failure_reports();
            let lead_notices = s.lead_notices();
            let _ = s.refusal_warnings();
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume)
            );
            let warnings = s.refusal_warnings();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let run = s.lane.root_run_id.to_string();
            assert_eq!(warnings[0].run_id.as_deref(), Some(run.as_str()));
            assert!(warnings[0].thread_id.is_none());
            assert!(
                warnings[0].detail.contains(&run)
                    && warnings[0].detail.contains("Resume")
                    && !warnings[0].detail.contains(".db"),
                "{}",
                warnings[0].detail
            );
            for _ in 0..3 {
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume)
                );
            }
            let episode = s.episode().expect("one episode");
            assert_eq!(episode.attempts, 1, "the refusal is not retried");
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            assert_eq!(episode.last_failure_class.as_deref(), Some(ACTIVATED_CLAIM));
            let failures = s.logs.wake_failures();
            assert_eq!(failures.len(), 1, "{failures:?}");
            assert_eq!(reason_kind(&failures[0]), ACTIVATED_CLAIM);
            assert!(failures[0].contains(&run), "{failures:?}");
            assert_eq!(s.failure_reports(), failures0 + 1);
            let reports = s.activated_reports();
            assert_eq!(reports.len(), 1);
            assert!(reports[0].needs_human);
            assert_eq!(reports[0].producer, event_bus::LaneReportProducer::Harness);
            assert!(
                reports[0].summary.contains(&run)
                    && reports[0].summary.contains("lane's chat")
                    && reports[0].summary.contains("Resume"),
                "{}",
                reports[0].summary
            );
            assert_eq!(s.lead_notices(), lead_notices + 1);
            assert!(s.refusal_warnings().is_empty(), "no second warning");
            assert!(
                s.attention()
                    .iter()
                    .any(|k| matches!(k, LaneAttentionKind::Failed { .. })),
                "{:?}",
                s.attention()
            );
            assert_eq!(s.provider_requests(), requests);
            assert_eq!(s.lane_receipts(), receipts);
            assert_eq!(s.pending(&s.lane.thread_id), 1, "the command stays queued");
            assert_eq!(s.record(), s.saved);
        })
        .await;
}

/// Whichever of the stall nudge and the lead's `lane_send` is drained first, the refusal
/// is one wake, one failed attempt, one report and one notice.
#[tokio::test]
async fn a_nudge_and_a_send_share_one_refusal_in_either_order() {
    MANUAL_SOURCES
        .scope((), async {
            for nudge_first in [false, true] {
                let mut s = if nudge_first {
                    Scenario::without_send().await
                } else {
                    Scenario::new().await
                };
                s.activate_claim();
                s.as_after_a_restart();
                let lead_notices = s.lead_notices();
                let _ = s.refusal_warnings();
                let failures0 = s.failure_reports();
                if nudge_first {
                    s.nudge();
                    assert_eq!(s.nudges(), 1);
                } else {
                    s.drive_refused(nudge_first).await;
                    s.nudge();
                    assert_eq!(s.nudges(), 1);
                }
                for _ in 0..2 {
                    s.drive_refused(nudge_first).await;
                }
                if nudge_first {
                    s.lane_send("late");
                    for _ in 0..2 {
                        s.drive_refused(nudge_first).await;
                    }
                }
                let case = format!("nudge_first={nudge_first}");
                assert_eq!(s.episode().unwrap().attempts, 1, "{case}");
                assert_eq!(s.logs.wake_failures().len(), 1, "{case}");
                assert_eq!(
                    s.failure_reports(),
                    failures0 + 1,
                    "{case}: {:?}",
                    s.reports()
                );
                assert_eq!(s.activated_reports().len(), 1, "{case}");
                assert_eq!(s.lead_notices(), lead_notices + 1, "{case}");
                assert_eq!(s.refusal_warnings().len(), 1, "{case}");
                assert_eq!(
                    s.nudges(),
                    1,
                    "{case}: the nudge is still queued, not failed"
                );
            }
        })
        .await;
}

/// Issue #1646: on a root whose saved record is not `Done` (an interrupted run), the nudge's
/// own precheck used to fail first with an unguided `restore_failed` report, so the lead
/// was told twice and the first notice named no operation. The refusal is one wake, one
/// attempt, one report and one notice in either order, and the nudge stays queued.
#[tokio::test]
async fn a_nudge_on_an_interrupted_root_shares_the_one_guided_refusal() {
    MANUAL_SOURCES
        .scope((), async {
            for nudge_first in [false, true] {
                let mut s = if nudge_first {
                    Scenario::without_send().await
                } else {
                    Scenario::new().await
                };
                s.activate_claim();
                s.as_after_an_interrupted_restart();
                assert_ne!(
                    s.terminal_phase().as_deref(),
                    Some("Done"),
                    "the precheck's own failure branch is the entrance under test"
                );
                let requests = s.provider_requests();
                let receipts = s.lane_receipts();
                let lead_notices = s.lead_notices();
                let _ = s.refusal_warnings();
                let failures0 = s.failure_reports();
                if nudge_first {
                    s.nudge();
                    s.drive_refused(nudge_first).await;
                    s.lane_send("late");
                } else {
                    s.drive_refused(nudge_first).await;
                    s.nudge();
                }
                for _ in 0..2 {
                    s.drive_refused(nudge_first).await;
                }
                let case = format!("nudge_first={nudge_first}: {:?}", s.reports());
                assert_eq!(s.episode().unwrap().attempts, 1, "{case}");
                assert_eq!(s.logs.wake_failures().len(), 1, "{case}");
                assert_eq!(s.failure_reports(), failures0 + 1, "{case}");
                assert_eq!(s.activated_reports().len(), 1, "{case}");
                assert_eq!(s.lead_notices(), lead_notices + 1, "{case}");
                assert_eq!(s.refusal_warnings().len(), 1, "{case}");
                assert_eq!(
                    s.nudges(),
                    1,
                    "{case}: the nudge is still queued, not failed"
                );
                assert_eq!(s.provider_requests(), requests, "{case}");
                assert_eq!(s.lane_receipts(), receipts, "{case}");
            }
        })
        .await;
}

/// Resuming only the notification delivery neither runs the root nor uses the notice up:
/// the refusal stays, is not reported a second time and the queued command stays queued.
#[tokio::test]
async fn a_delivery_only_resume_does_not_continue_the_chat_or_repeat_the_report() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let _ = s.refusal_warnings();
            let reports = s.reports().len();
            let record = s.record();
            s.f.runtime
                .resume_lane_deliveries(&s.lane.thread_id, s.lane.root_run_id)
                .unwrap();
            assert_eq!(s.marks(), 0);
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume)
            );
            assert_eq!(s.episode().unwrap().attempts, 1);
            assert_eq!(s.reports().len(), reports);
            assert!(s.refusal_warnings().is_empty());
            assert_eq!(s.logs.wake_failures().len(), 1);
            assert_eq!(s.record(), record);
            assert_eq!(
                s.list_report().unwrap().reason_code.as_deref(),
                Some(ACTIVATED_CLAIM)
            );
        })
        .await;
}

impl Scenario {
    /// The destination of the lane's own thread, bound to its root.
    fn bind_lane_destination(&self) -> (storage::lane_delivery::LaneDeliveryOwner, u64) {
        let h = self.f.storage.handle();
        let owner = storage::lane_delivery::LaneDeliveryOwner {
            root_run_id: self.lane.root_run_id.to_string(),
            generation: 1,
        };
        let destination = h
            .lane_delivery_destination(self.lane.thread_id.clone())
            .unwrap();
        if destination.as_ref().and_then(|d| d.owner.as_ref()) == Some(&owner) {
            return (owner, destination.unwrap().epoch);
        }
        let epoch = h
            .bind_lane_delivery_destination(
                self.lane.thread_id.clone(),
                destination.map_or(0, |d| d.epoch),
                owner.clone(),
                storage::lane_delivery::LaneDestinationAction::Bind,
            )
            .unwrap();
        (owner, epoch)
    }
    /// One actual failed wake of the lane's root of `kind`, written as the delivery does.
    fn fail_wake(&self, kind: storage::lane_delivery::LaneRecoveryFailureKind, token: &str) {
        let h = self.f.storage.handle();
        let (owner, epoch) = self.bind_lane_destination();
        let mut attempt = h
            .prepare_lane_destination_recovery(
                self.lane.thread_id.clone(),
                epoch,
                owner,
                token.into(),
            )
            .unwrap();
        let lane = h.lane(&self.lane.lane_id).unwrap().unwrap();
        attempt.report_target = Some(storage::lane_delivery::LaneRecoveryReportTarget {
            lane_id: lane.lane_id,
            management_revision: lane.management_revision,
            generation: lane.generation,
            report_seq: lane.latest_report_seq,
        });
        h.record_lane_destination_recovery_failure_of(attempt, 50, kind)
            .unwrap();
    }
    /// The state a human's continuation leaves: the notice is gone from every present-state
    /// reader, and nothing of the history is.
    fn assert_notice_used_up(&self, history: usize) {
        assert_eq!(self.marks(), 1);
        assert!(self.list_report().is_none(), "{:?}", self.list_report());
        assert!(
            !self.attention().iter().any(|k| matches!(
                k,
                LaneAttentionKind::Failed { .. } | LaneAttentionKind::RestoreFailed { .. }
            )),
            "{:?}",
            self.attention()
        );
        assert_eq!(
            self.reports().len(),
            history,
            "no report is added or removed"
        );
        assert_eq!(
            self.activated_reports().len(),
            1,
            "the history still has the notice"
        );
    }
}

/// The Resume of the lane's chat (and the human's own message in it, on a cold root and on
/// a live one) is the operation the notice asks for: it uses the notice up, whatever the
/// resumed run does next, and it writes no report of its own.
#[tokio::test]
async fn a_cold_resume_uses_up_the_notice_and_the_queued_command_is_received_once() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            assert_eq!(
                s.list_report().unwrap().reason_code.as_deref(),
                Some(ACTIVATED_CLAIM)
            );
            let history = s.reports().len();
            let receipts = s.lane_receipts();
            let _ = s.refusal_warnings();
            let _ = s.f.events.drain_pending_snapshot();
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
            s.assert_notice_used_up(history);
            assert!(s.refusal_warnings().is_empty());
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            assert_eq!(s.lane_receipts(), receipts + 1);
            assert_eq!(s.logs.wake_failures().len(), 1);
        })
        .await;
}

#[tokio::test]
async fn a_human_message_in_the_lane_chat_uses_the_notice_up_on_a_cold_root_and_a_live_one() {
    MANUAL_SOURCES
        .scope((), async {
            // Cold: the claim's wait is aborted by the human's message.
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let history = s.reports().len();
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .continue_goal(s.lane.root_run_id, "carry on".into(), s.authority.clone())
                .unwrap();
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
            s.assert_notice_used_up(history);

            // Live: the root runs (it was resumed once) when the notice is written, and the
            // human's message to the running chat is the continuation.
            let mut s = Scenario::new().await;
            s.activate_claim();
            let _ = s.f.events.drain_pending_snapshot();
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
            assert_eq!(s.marks(), 0);
            s.fail_wake(
                storage::lane_delivery::LaneRecoveryFailureKind::ActivatedClaimRequiresChatResume,
                "live-notice",
            );
            assert_eq!(
                s.list_report().unwrap().reason_code.as_deref(),
                Some(ACTIVATED_CLAIM)
            );
            let history = s.reports().len();
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .continue_goal(s.lane.root_run_id, "carry on".into(), s.authority.clone())
                .unwrap();
            s.assert_notice_used_up(history);
        })
        .await;
}

/// Only the notice of this refusal is used up: a report of another cause, a newer report
/// and a lane agent's own Failed stay what the lane says.
#[tokio::test]
async fn a_human_continuation_leaves_every_other_report_standing() {
    MANUAL_SOURCES
        .scope((), async {
            // The saved wait's own notice (`chat_resume_required`) and a generic failure.
            for kind in [
                storage::lane_delivery::LaneRecoveryFailureKind::ChatResumeRequired,
                storage::lane_delivery::LaneRecoveryFailureKind::RestoreFailed,
            ] {
                let mut s = Scenario::new().await;
                let _ = s.f.events.drain_pending_snapshot();
                let _ = s.f.events.drain_pending_snapshot();
                s.f.runtime
                    .resume_chat(s.lane.root_run_id, s.authority.clone())
                    .unwrap();
                s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
                s.fail_wake(kind, "other-cause");
                let before = s.list_report().unwrap();
                let _ = s.f.events.drain_pending_snapshot();
                s.f.runtime
                    .continue_goal(s.lane.root_run_id, "carry on".into(), s.authority.clone())
                    .unwrap();
                assert_eq!(s.marks(), 0, "{kind:?}");
                assert_eq!(s.list_report().unwrap(), before, "{kind:?}");
            }
            // A newer Ready report is the lane's present state.
            let mut s = Scenario::new().await;
            s.activate_claim();
            let _ = s.f.events.drain_pending_snapshot();
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
            s.fail_wake(
                storage::lane_delivery::LaneRecoveryFailureKind::ActivatedClaimRequiresChatResume,
                "ready-after",
            );
            s.f.report(&s.lane, Some(1), LaneStatus::Ready);
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .continue_goal(s.lane.root_run_id, "carry on".into(), s.authority.clone())
                .unwrap();
            assert_eq!(s.marks(), 0);
            assert_eq!(s.list_report().unwrap().status, LaneStatus::Ready);
        })
        .await;
}

/// After the notice is used up, a later failure is as visible as any: a new report
/// is written over the used-up notice and every reader shows it.
#[tokio::test]
async fn a_failure_after_the_continuation_is_not_hidden_by_the_used_up_notice() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let history = s.reports().len();
            let _ = s.f.events.drain_pending_snapshot();
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
            s.assert_notice_used_up(history);
            // The resumed root's snapshot is a new source: a failed wake of it is a new
            // episode with its own report.
            s.fail_wake(
                storage::lane_delivery::LaneRecoveryFailureKind::RestoreFailed,
                "after-continuation",
            );
            assert_eq!(s.reports().len(), history + 1);
            let shown = s.list_report().expect("the new failure is shown");
            assert_eq!(shown.status, LaneStatus::Failed);
            assert_eq!(shown.reason_code.as_deref(), Some("restore_failed"));
            assert!(
                s.attention()
                    .iter()
                    .any(|k| matches!(k, LaneAttentionKind::Failed { .. })),
                "{:?}",
                s.attention()
            );
            assert_eq!(s.marks(), 1, "the new episode's notice is not used up");
        })
        .await;
}

impl Scenario {
    /// One more claim naming the root's current incarnation: `new` for an activated one,
    /// `old` for a prepared or released one. Claim IDs sort in the order they are added.
    fn add_claim(&self, id: &str, state: &str) {
        let incarnation: String = self.query_text(
            "SELECT incarnation FROM resume_intents WHERE run_id=?1",
            &self.lane.root_run_id.to_string(),
        );
        let (old, new) = if state == "activated" {
            ("earlier", incarnation.as_str())
        } else {
            (incarnation.as_str(), "next")
        };
        self.add_claim_with(id, state, old, new);
    }
    /// A claim member with these incarnations, whatever the root's current one is.
    fn add_claim_with(&self, id: &str, state: &str, old: &str, new: &str) {
        let run = self.lane.root_run_id.to_string();
        self.f.sql(&format!(
            "INSERT INTO recovery_manifests VALUES('m-{id}',2,1,0,1,0,'[]'); INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('{id}','m-{id}','{state}'); INSERT INTO recovery_claim_members VALUES('{id}','{run}','{old}',0,'{new}');"
        ));
    }
    fn query_text(&self, sql: &str, param: &str) -> String {
        rusqlite::Connection::open(&self.f.config.db_path)
            .unwrap()
            .query_row(sql, [param], |r| r.get(0))
            .unwrap()
    }
    /// Everything an automatic wake must leave exactly as it found it.
    fn recovery_state(&self) -> (Vec<(String, String)>, String, i64) {
        let conn = rusqlite::Connection::open(&self.f.config.db_path).unwrap();
        let claims = conn
            .prepare("SELECT claim_id,state FROM recovery_claims ORDER BY claim_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let (payload, revision) = conn
            .query_row(
                "SELECT payload,revision FROM resume_intents WHERE run_id=?1",
                [self.lane.root_run_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        (claims, payload, revision)
    }
}

/// An automatic wake reads the claim, the intent and the history and writes none of them:
/// no provider request, no receipt, no tool call, not even for a tool whose outcome is unknown.
#[tokio::test]
async fn the_refusal_runs_nothing_and_leaves_the_claim_the_intent_and_the_history_as_found() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.f.model
                .admission_required
                .store(true, std::sync::atomic::Ordering::SeqCst);
            s.activate_claim_with(true);
            let before = s.recovery_state();
            assert!(before.1.contains("lost-call"));
            let requests = s.provider_requests();
            let receipts = s.lane_receipts();
            let all_receipts = s.query("SELECT count(*) FROM host_input_receipts", []);
            let admissions = s.admissions();
            let _ = s.observed();
            for _ in 0..3 {
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume)
                );
            }
            let seen = s.observed();
            assert_eq!(
                seen.tool_starts, 0,
                "no tool is dispatched, replayed or not"
            );
            assert_eq!(
                s.admissions(),
                admissions,
                "no provider admission is asked for"
            );
            assert_eq!(s.recovery_state(), before);
            assert_eq!(s.record(), s.saved);
            assert_eq!(s.provider_requests(), requests);
            assert_eq!(s.lane_receipts(), receipts);
            assert_eq!(
                s.query("SELECT count(*) FROM host_input_receipts", []),
                all_receipts
            );
            assert!(!s.f.runtime.shared.quiesce.active(s.lane.root_run_id));
        })
        .await;
}

/// The claim table. For an automatic wake only a single `Activated` match without a
/// `Prepared` one is the guided refusal (a `Released` one beside it does not matter); every
/// other match is the ordinary failure with its three tries. For an explicit Continue the
/// first match in claim order decides, and only a prepared one refuses.
#[tokio::test]
async fn the_claim_table_decides_the_guided_refusal_and_the_explicit_continue() {
    MANUAL_SOURCES
        .scope((), async {
            // (claims in claim order, the automatic wake is the guided refusal,
            //  the explicit Continue passes the claim gate)
            let table: [(&[&str], bool, bool); 11] = [
                (&["activated"], true, true),
                (&["activated", "released"], true, true),
                (&["released", "activated"], true, true),
                (&["released"], false, true),
                (&["released", "released"], false, true),
                (&["prepared"], false, false),
                (&["prepared", "activated"], false, false),
                (&["prepared", "released"], false, false),
                (&["activated", "prepared"], false, true),
                (&["released", "prepared"], false, true),
                (&["activated", "activated"], false, true),
            ];
            for (claims, guided, explicit_passes) in table {
                let case = format!("{claims:?}");
                let mut s = Scenario::new().await;
                s.f.model
                    .admission_required
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                s.activate_claim();
                // The fixture's own activated claim is replaced by this case's claims.
                s.f.sql("DELETE FROM recovery_claims WHERE claim_id='activated-claim'");
                for (n, state) in claims.iter().enumerate() {
                    s.add_claim(&format!("c{n}"), state);
                }
                let admissions = s.admissions();
                let _ = s.observed();
                let nack = s.drive().await;
                if guided {
                    assert_eq!(
                        nack,
                        LaneDeliveryOutcome::Nacked(
                            LaneDeliveryNack::ActivatedClaimRequiresChatResume
                        ),
                        "{case}"
                    );
                    assert_eq!(s.activated_reports().len(), 1, "{case}");
                } else {
                    assert_eq!(
                        nack,
                        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed),
                        "{case}"
                    );
                    s.drive().await;
                    s.drive().await;
                    assert_eq!(
                        s.episode().unwrap().attempts,
                        3,
                        "{case}: retried as ordinary"
                    );
                    assert!(s.activated_reports().is_empty(), "{case}");
                }
                let seen = s.observed();
                assert_eq!(seen.warnings.len(), usize::from(guided), "{case}");
                assert_eq!(seen.tool_starts, 0, "{case}: no tool is dispatched");
                assert_eq!(s.admissions(), admissions, "{case}: no admission");
                assert_eq!(s.record(), s.saved, "{case}: nothing was written");
                let _ = s.f.events.drain_pending_snapshot();
                let resumed =
                    s.f.runtime
                        .resume_chat(s.lane.root_run_id, s.authority.clone());
                assert_eq!(resumed.is_ok(), explicit_passes, "{case}: {resumed:?}");
                if resumed.is_ok() {
                    s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
                }
            }
        })
        .await;
}

/// Everything short of every condition of the explicit Resume keeps the ordinary failure,
/// with its tries, and the user is told nothing new.
#[tokio::test]
async fn a_failed_condition_keeps_the_ordinary_failure_and_another_runs_claim_does_not_matter() {
    MANUAL_SOURCES
        .scope((), async {
            // The history cannot be converted for the Resume: a category its role does not own.
            let mut s = Scenario::new().await;
            s.activate_claim();
            let mut record = s.record();
            let mut descriptor: crate::restore::RunRestoreDescriptor =
                serde_json::from_str(&record.config_json).unwrap();
            descriptor.category = Some("no-such-category".into());
            record.config_json = serde_json::to_string(&descriptor).unwrap();
            s.f.storage.handle().upsert_run_context(&record).unwrap();
            let _ = s.refusal_warnings();
            for _ in 0..3 {
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                );
            }
            assert_eq!(s.episode().unwrap().attempts, 3);
            assert!(s.activated_reports().is_empty());
            assert!(s.refusal_warnings().is_empty());
            let failures = s.logs.wake_failures();
            assert_eq!(failures.len(), 3);
            assert!(
                failures
                    .iter()
                    .all(|line| line.contains(&s.lane.root_run_id.to_string())),
                "the failures name the run: {failures:?}"
            );

            // A stopped lane root is not woken, so there is nothing to ask a human for.
            let s = Scenario::new().await;
            s.activate_claim();
            s.f.runtime
                .stop(s.lane.root_run_id, crate::StopScope::SelfOnly)
                .unwrap();
            let outcome = s.drive().await;
            assert_ne!(
                outcome,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume)
            );
            assert!(s.activated_reports().is_empty());

            // A wake that is not a lane delivery's own is never the guided refusal.
            let s = Scenario::new().await;
            s.activate_claim();
            let error = s
                .f
                .runtime
                .wake_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap_err();
            assert!(
                !matches!(
                    error,
                    crate::RuntimeError::RunRestoreFailed {
                        reason: crate::RunRestoreFailure::ActivatedClaimRequiresChatResume,
                        ..
                    }
                ),
                "{error:?}"
            );

            // Another run's unreadable claim row does not reach this lane; its own does,
            // with the run named.
            let s = Scenario::new().await;
            s.activate_claim();
            s.f.sql("INSERT INTO recovery_manifests VALUES('m-bad',2,1,0,1,0,'[]'); INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('c-bad','m-bad','activated'); INSERT INTO recovery_claim_members VALUES('c-bad','some-other-run',X'0102',0,X'0304');");
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume)
            );
            let s = Scenario::new().await;
            s.activate_claim();
            s.f.sql(&format!(
                "INSERT INTO recovery_manifests VALUES('m-own',2,1,0,1,0,'[]'); INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('c-own','m-own','released'); INSERT INTO recovery_claim_members VALUES('c-own','{}',X'0102',0,X'0304');",
                s.lane.root_run_id
            ));
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
            );
            let failures = s.logs.wake_failures();
            assert_eq!(reason_kind(&failures[0]), "corrupt_resume_intent_inspect");
            assert!(failures[0].contains(&s.lane.root_run_id.to_string()));
            assert!(s.activated_reports().is_empty());
        })
        .await;
}

impl Scenario {
    async fn try_drive(&self) -> Option<LaneDeliveryOutcome> {
        self.f
            .runtime
            .drive_lane_deliveries(&self.lane.thread_id)
            .await
            .ok()
    }
    /// Rewrite the root's saved snapshot (record and its restore descriptor) as saved.
    fn mutate_record(
        &self,
        change: impl FnOnce(&mut storage::RunContextRecord, &mut crate::restore::RunRestoreDescriptor),
    ) {
        let mut record = self.record();
        let mut descriptor: crate::restore::RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).unwrap();
        change(&mut record, &mut descriptor);
        record.config_json = serde_json::to_string(&descriptor).unwrap();
        self.f.storage.handle().upsert_run_context(&record).unwrap();
    }
    fn root_incarnation(&self) -> String {
        self.query_text(
            "SELECT incarnation FROM resume_intents WHERE run_id=?1",
            &self.lane.root_run_id.to_string(),
        )
    }
    /// The lane's report as a freshly opened database shows it.
    fn reopened_report(&self) -> Option<event_bus::LaneReport> {
        storage::Database::open(&self.f.config)
            .unwrap()
            .lane_current_report(&self.lane.lane_id)
            .unwrap()
    }
}

fn without_the_wait_call(
    record: &mut storage::RunContextRecord,
    _: &mut crate::restore::RunRestoreDescriptor,
) {
    let mut messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    messages.pop();
    record.messages_json = serde_json::to_string(&messages).unwrap();
}
fn without_waits(
    record: &mut storage::RunContextRecord,
    descriptor: &mut crate::restore::RunRestoreDescriptor,
) {
    without_the_wait_call(record, descriptor);
    descriptor.recovery_waits.clear();
    descriptor.recovery_boundary = None;
}
const NOT_MESSAGES: &str = r#"[{"role":"nobody"}]"#;

/// An automatic wake is the guided refusal only when the explicit Resume's own conversion of
/// the history succeeds; whatever it cannot convert stays the ordinary failure, with its
/// three tries, no notice and no new warning. The explicit Resume agrees in every case.
#[tokio::test]
async fn a_history_the_explicit_resume_cannot_convert_is_never_the_guided_refusal() {
    MANUAL_SOURCES
        .scope((), async {
            type Break =
                fn(&mut storage::RunContextRecord, &mut crate::restore::RunRestoreDescriptor);
            let cases: [(&str, bool, Break); 6] = [
                (
                    "control: a conversation without a wait",
                    true,
                    without_waits,
                ),
                (
                    "a wait whose call is gone from the history",
                    false,
                    without_the_wait_call,
                ),
                (
                    "a wait boundary beside an interrupted call",
                    false,
                    |_, d| {
                        d.interrupted_tool_calls = vec![crate::restore::InterruptedToolCall {
                            call_id: "lost".into(),
                            tool_name: "shell".into(),
                            result_observed: false,
                            may_have_side_effects: true,
                        }];
                    },
                ),
                (
                    "messages that are not messages, under a wait",
                    false,
                    |r, _| {
                        r.messages_json = NOT_MESSAGES.into();
                    },
                ),
                (
                    "messages that are not messages, without a wait",
                    false,
                    |r, d| {
                        without_waits(r, d);
                        r.messages_json = NOT_MESSAGES.into();
                    },
                ),
                ("a category its role does not own", false, |_, d| {
                    d.category = Some("no-such-category".into());
                }),
            ];
            for (case, guided, change) in cases {
                let mut s = Scenario::new().await;
                s.mutate_record(change);
                s.activate_claim();
                let _ = s.observed();
                for round in 0..3 {
                    assert_eq!(
                        s.drive().await,
                        LaneDeliveryOutcome::Nacked(if guided {
                            LaneDeliveryNack::ActivatedClaimRequiresChatResume
                        } else {
                            LaneDeliveryNack::RestoreFailed
                        }),
                        "{case}: round {round}"
                    );
                }
                let seen = s.observed();
                assert_eq!(seen.warnings.len(), usize::from(guided), "{case}");
                assert_eq!(s.activated_reports().len(), usize::from(guided), "{case}");
                let failures = s.logs.wake_failures();
                if guided {
                    assert_eq!(s.episode().unwrap().attempts, 1, "{case}");
                    assert_eq!(failures.len(), 1, "{case}: {failures:?}");
                } else if let Some(episode) = s.episode() {
                    assert_eq!(episode.attempts, 3, "{case}");
                    assert_eq!(failures.len(), 3, "{case}: {failures:?}");
                }
                assert!(
                    failures
                        .iter()
                        .all(|line| line.contains(&s.lane.root_run_id.to_string())),
                    "{case}: the failures name the run"
                );
                let resumed =
                    s.f.runtime
                        .resume_chat(s.lane.root_run_id, s.authority.clone());
                assert_eq!(resumed.is_ok(), guided, "{case}: {resumed:?}");
            }
        })
        .await;
}

/// Every gate of the explicit Resume that is not open keeps the automatic wake from being the
/// guided refusal, and the control with every gate open is.
#[tokio::test]
async fn a_gate_that_is_not_open_is_never_the_guided_refusal() {
    use crate::lane_management::*;
    MANUAL_SOURCES
        .scope((), async {
            let cases = [
                "control",
                "restart quiesce closes manual resume",
                "paused recovery component",
                "another generation",
                "the lane's root is another run",
                "detached lane",
                "stopped lane",
            ];
            for case in cases {
                let mut s = Scenario::new().await;
                s.activate_claim();
                let root = s.lane.root_run_id;
                let mut keep: Vec<Box<dyn std::any::Any>> = Vec::new();
                match case {
                    "restart quiesce closes manual resume" => {
                        keep.push(Box::new(s.f.runtime.begin_restart_quiesce().unwrap()));
                    }
                    "paused recovery component" => {
                        let ownership = s.f._dir.path().join("ownership");
                        let leases = storage::shared_with_wait(
                            &s.f.config.db_path,
                            &ownership,
                            std::time::Duration::ZERO,
                        )
                        .unwrap();
                        let startup = Arc::new(
                            leases
                                .recovery_startup_complete(&s.f.config.db_path, &ownership)
                                .unwrap(),
                        );
                        let incarnation = s.root_incarnation();
                        s.f.runtime.pause_recovery_for_test(
                            root,
                            "activated-claim",
                            &incarnation,
                            startup,
                            ownership,
                        );
                        keep.push(Box::new(leases));
                    }
                    "another generation" => {
                        let host = Arc::new(ChatHost {
                            targets: Mutex::new(HashMap::from([
                                (
                                    "delivery-lead".into(),
                                    LaneDeliveryTarget {
                                        root_run_id: s.lead,
                                        generation: 1,
                                        authority: s.authority.clone(),
                                    },
                                ),
                                (
                                    s.lane.thread_id.clone(),
                                    LaneDeliveryTarget {
                                        root_run_id: root,
                                        generation: 2,
                                        authority: s.authority.clone(),
                                    },
                                ),
                            ])),
                        });
                        *s.f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host);
                    }
                    "the lane's root is another run" => {
                        s.f.sql(&format!(
                            "UPDATE lanes SET root_run_id='{}' WHERE lane_id='{}'",
                            s.lead, s.lane.lane_id
                        ));
                    }
                    "detached lane" => {
                        let revision =
                            s.f.storage
                                .handle()
                                .lane(&s.lane.lane_id)
                                .unwrap()
                                .unwrap()
                                .management_revision;
                        s.f.runtime
                            .detach_lane(
                                LaneManagementContext::User(LaneHumanContext),
                                LaneManagementRequest {
                                    operation_id: "detach-gate".into(),
                                    lane_id: s.lane.lane_id.clone(),
                                    expected_management_revision: revision,
                                    action: LaneManagementAction::Detach,
                                },
                            )
                            .unwrap();
                    }
                    "stopped lane" => {
                        s.f.runtime.stop(root, crate::StopScope::SelfOnly).unwrap();
                    }
                    _ => {}
                }
                let _ = s.observed();
                let outcome = s.try_drive().await;
                let seen = s.observed();
                let guided = outcome
                    == Some(LaneDeliveryOutcome::Nacked(
                        LaneDeliveryNack::ActivatedClaimRequiresChatResume,
                    ));
                assert_eq!(guided, case == "control", "{case}: {outcome:?}");
                assert_eq!(seen.warnings.len(), usize::from(guided), "{case}");
                assert_eq!(s.activated_reports().len(), usize::from(guided), "{case}");
                drop(keep);
            }
        })
        .await;
}

/// The nudge goes on to the wake only to share the guided refusal. When a gate of the
/// explicit Resume is closed the wake's refusal is the ordinary one, so the nudge's failure is
/// the single ordinary `restore_failed` report it always was: never a guided notice or Warning.
#[tokio::test]
async fn a_nudge_whose_resume_gate_is_closed_stays_an_ordinary_restore_failure() {
    MANUAL_SOURCES
        .scope((), async {
            for with_send in [false, true] {
                let mut s = if with_send {
                    Scenario::new().await
                } else {
                    Scenario::without_send().await
                };
                s.activate_claim();
                s.as_after_an_interrupted_restart();
                let _quiesce = s.f.runtime.begin_restart_quiesce().unwrap();
                s.nudge();
                let failures0 = s.failure_reports();
                let _ = s.observed();
                let mut outcomes = Vec::new();
                for _ in 0..4 {
                    outcomes.push(s.try_drive().await);
                }
                let case = format!(
                    "with_send={with_send}: {outcomes:?} {:?} {:?}",
                    s.reports(),
                    s.logs.wake_failures().len()
                );
                assert!(
                    !outcomes.contains(&Some(LaneDeliveryOutcome::Nacked(
                        LaneDeliveryNack::ActivatedClaimRequiresChatResume
                    ))),
                    "{case}"
                );
                assert_eq!(s.observed().warnings.len(), 0, "{case}");
                assert!(s.activated_reports().is_empty(), "{case}");
                assert_eq!(s.failure_reports(), failures0 + 1, "{case}");
            }
        })
        .await;
}

/// Without a claim naming the run's current execution there is no refusal to guide: the
/// wake is the saved-wait classification it always was, and the explicit Resume is open.
#[tokio::test]
async fn no_claim_or_a_claim_of_another_incarnation_leaves_the_saved_wait_classification() {
    MANUAL_SOURCES
        .scope((), async {
            for other in [false, true] {
                let mut s = Scenario::new().await;
                if other {
                    s.add_claim_with("c-other", "activated", "earlier", "another-incarnation");
                    s.add_claim_with("c-released", "released", "another-incarnation", "next");
                }
                let _ = s.observed();
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired),
                    "other={other}"
                );
                assert_eq!(s.observed().warnings.len(), 0);
                assert!(s.activated_reports().is_empty());
                assert_eq!(s.chat_resume_reports().len(), 1);
                assert_eq!(s.episode().unwrap().attempts, 1);
                s.f.runtime
                    .resume_chat(s.lane.root_run_id, s.authority.clone())
                    .unwrap();
            }
        })
        .await;
}

/// The notice is used up by the commit of the chat's explicit continuation, which is neither
/// reached by a continuation that fails before its bind (or rolls it back), nor undone or
/// held back by a provider admission that has not finished. A fresh database shows the same.
#[tokio::test]
async fn the_notice_is_used_up_at_the_bind_commit_not_before_it_and_not_after_admission() {
    use crate::runtime::HookPoint;
    MANUAL_SOURCES
        .scope((), async {
            // Registered and admitted, but not bound: the hook reads it from a second
            // connection, on the resuming thread, between the registration and the bind.
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let notice = s.list_report().expect("the notice");
            let old = s.f.runtime.execution_snapshot(s.lane.root_run_id).unwrap();
            let (config, lane_id) = (s.f.config.clone(), s.lane.lane_id.clone());
            let seen_before_bind = Arc::new(AtomicBool::new(false));
            let flag = seen_before_bind.clone();
            let expected = notice.report_seq;
            s.f.runtime
                .on_execution(HookPoint::ResumeRegistered, &old, move || {
                    let db = storage::Database::open(&config).unwrap();
                    let shown = db.lane_current_report(&lane_id).unwrap().expect("still shown");
                    assert_eq!(shown.report_seq, expected);
                    let marks: i64 = rusqlite::Connection::open(&config.db_path)
                        .unwrap()
                        .query_row(
                            "SELECT COALESCE(SUM(notice_consumed),0) FROM lane_recovery_episodes",
                            [],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert_eq!(marks, 0, "nothing is bound before the registration returns");
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                });
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            assert!(seen_before_bind.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(s.marks(), 1);
            assert!(s.reopened_report().is_none());
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;

            // A bind that fails and rolls back uses nothing up, and the same notice can still
            // be used up by the next continuation.
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let notice = s.list_report().expect("the notice");
            let epoch = s
                .f
                .storage
                .handle()
                .lane_delivery_destination(s.lane.thread_id.clone())
                .unwrap()
                .unwrap()
                .epoch;
            s.f.sql("CREATE TRIGGER inject_consume_failure BEFORE UPDATE OF notice_consumed ON lane_recovery_episodes BEGIN SELECT RAISE(ABORT,'injected consume failure'); END;");
            let _ = s.f.events.drain_pending_snapshot();
            assert!(
                s.f.runtime
                    .resume_chat(s.lane.root_run_id, s.authority.clone())
                    .is_err()
            );
            assert_eq!(s.marks(), 0);
            assert_eq!(s.reopened_report().unwrap().report_seq, notice.report_seq);
            assert_eq!(
                s.f.storage
                    .handle()
                    .lane_delivery_destination(s.lane.thread_id.clone())
                    .unwrap()
                    .unwrap()
                    .epoch,
                epoch,
                "the failed bind changed nothing of the destination"
            );
            s.f.sql("DROP TRIGGER inject_consume_failure;");
            s.f.runtime
                .continue_goal(s.lane.root_run_id, "carry on".into(), s.authority.clone())
                .unwrap();
            assert_eq!(s.marks(), 1);
            assert!(s.reopened_report().is_none());

            // Committed with the provider admission still unresolved: used up now; the
            // admission's own outcome later (here a refusal) neither brings the notice back
            // nor is hidden by it.
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let history = s.reports().len();
            let (release, held) = tokio::sync::oneshot::channel();
            s.f.model
                .admission_required
                .store(true, std::sync::atomic::Ordering::SeqCst);
            s.f.model
                .fail_admission_next
                .store(true, std::sync::atomic::Ordering::SeqCst);
            *s.f.model.hold_admission.lock().unwrap() = Some(held);
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            assert!(
                s.f.runtime
                    .admission_snapshot(s.lane.root_run_id)
                    .is_some_and(|admission| admission.result.is_none()),
                "the admission has not finished"
            );
            assert_eq!(s.marks(), 1);
            assert!(s.reopened_report().is_none());
            release.send(()).unwrap();
            assert!(
                s.f.runtime.wait(s.lane.root_run_id).await.is_err(),
                "the admission's own refusal ends the run"
            );
            assert_eq!(s.marks(), 1, "the refusal does not bring the notice back");
            assert!(s.reopened_report().is_none());
            assert_eq!(s.reports().len(), history, "the refusal is the run's error, not a report");
            assert_eq!(s.activated_reports().len(), 1, "and the notice is history");
        })
        .await;
}

impl Scenario {
    /// A new runtime over the same database, as after a restart: none of the first one's
    /// memory is kept, and only the lane's own thread is resolvable.
    fn reopened_runtime(&self) -> (crate::AgentRuntime, event_bus::EventReceiver) {
        let bus = Arc::new(EventBus::new(16384));
        let events = bus.subscribe();
        let runtime = crate::AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            self.f.model.clone(),
        )
        .with_run_store(crate::RunStore::open(&self.f.config, self.f.storage.handle()).unwrap());
        let host = Arc::new(ChatHost {
            targets: Mutex::new(HashMap::from([(
                self.lane.thread_id.clone(),
                LaneDeliveryTarget {
                    root_run_id: self.lane.root_run_id,
                    generation: 1,
                    authority: self.authority.clone(),
                },
            )])),
        });
        *runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host);
        (runtime, events)
    }
}

/// A refusal that was suppressed stays one wake, one attempt, one report, one lead notice and
/// one warning in a runtime opened over the same database, and an input the lane root already
/// received is acknowledged without waking the root at all. Both for a saved wait and for an
/// activated claim.
#[tokio::test]
async fn a_reopened_runtime_and_an_already_received_input_add_nothing_for_either_cause() {
    MANUAL_SOURCES
        .scope((), async {
            for activated in [false, true] {
                let cause = if activated { "activated claim" } else { "saved wait" };
                let expected = if activated {
                    LaneDeliveryNack::ActivatedClaimRequiresChatResume
                } else {
                    LaneDeliveryNack::ChatResumeRequired
                };
                let mut s = Scenario::new().await;
                if activated {
                    s.activate_claim();
                }
                let _ = s.observed();
                assert_eq!(s.drive().await, LaneDeliveryOutcome::Nacked(expected), "{cause}");
                assert_eq!(s.observed().warnings.len(), usize::from(activated), "{cause}");
                let counts = |s: &Scenario| {
                    (
                        s.reports().len(),
                        s.lead_notices(),
                        s.logs.wake_failures().len(),
                        s.episode().map(|e| e.attempts),
                        s.provider_requests(),
                        s.lane_receipts(),
                    )
                };
                let once = counts(&s);
                assert_eq!((once.2, once.3), (1, Some(1)), "{cause}");

                // A runtime opened over the same database: still suppressed, nothing added.
                let (runtime, mut events) = s.reopened_runtime();
                for round in 0..3 {
                    assert_eq!(
                        runtime
                            .drive_lane_deliveries(&s.lane.thread_id)
                            .await
                            .unwrap(),
                        LaneDeliveryOutcome::Nacked(expected),
                        "{cause}: round {round}"
                    );
                }
                assert_eq!(counts(&s), once, "{cause}: reopened");
                assert!(
                    events.drain_pending_snapshot().into_iter().all(|event| !matches!(
                        event.kind,
                        event_bus::EventKind::Diagnostic(d)
                            if d.code == WARNING
                                || d.code == event_bus::event::diagnostic_codes::LANE_RESTORE_RETRY_SUPPRESSED
                    )),
                    "{cause}: no warning again"
                );

                // The human's Resume lets the queued command through; once it is received, an
                // acknowledgement that is lost and retried is not a new wake, even though
                // the root is cold again and would be refused.
                s.f.runtime
                    .resume_chat(s.lane.root_run_id, s.authority.clone())
                    .unwrap();
                s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Delivered { notifications: 1 },
                    "{cause}"
                );
                s.f.runtime.cancel(s.lane.root_run_id).unwrap();
                s.f.runtime.wait(s.lane.root_run_id).await.unwrap();
                save_wait(&s.f, s.lane.root_run_id);
                if activated {
                    s.f.sql("DELETE FROM recovery_claim_members; DELETE FROM recovery_claims; DELETE FROM recovery_manifests;");
                    s.activate_claim();
                }
                s.f.sql(&format!(
                    "UPDATE lane_notifications SET state='pending' WHERE destination_thread_id='{}'",
                    s.lane.thread_id
                ));
                let received = counts(&s);
                let _ = s.observed();
                assert_eq!(s.pending(&s.lane.thread_id), 1, "{cause}: the input is queued again");
                assert!(
                    matches!(
                        s.drive().await,
                        LaneDeliveryOutcome::Empty | LaneDeliveryOutcome::Delivered { notifications: 0 }
                    ),
                    "{cause}"
                );
                assert_eq!(counts(&s), received, "{cause}: an input already received");
                assert!(s.observed().warnings.is_empty(), "{cause}");
                assert_eq!(s.pending(&s.lane.thread_id), 0, "{cause}: it is acknowledged");
            }
        })
        .await;
}

/// The readers a human's continuation reaches beyond the lane listing: the lead's uncollected
/// accounting (and the `lane_open` suppression it feeds), the inspection of the lead run, and
/// the history of reports and the lead's outbox, which keep the notice as it was written.
#[tokio::test]
async fn the_collection_accounting_and_the_inspection_follow_the_used_up_notice() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let lane = s.lane.lane_id.clone();
            let accounting = |s: &Scenario| {
                let (managed, terminal) = s.f.runtime.lane_collection_state(s.lead).unwrap();
                (managed.contains(&lane), terminal.contains(&lane))
            };
            let inspected = |s: &Scenario| {
                let value = storage::Database::open(&s.f.config)
                    .unwrap()
                    .inspect_lane_diagnostics(&s.lead.to_string(), std::slice::from_ref(&lane))
                    .unwrap();
                let entry = value["uncollected_current"]["lanes"][0].clone();
                (
                    entry["latest_report_status"].as_str().map(str::to_owned),
                    entry["terminal_for_current_management"].as_bool().unwrap(),
                )
            };
            let outbox = |s: &Scenario| {
                s.query_text(
                    "SELECT group_concat(payload,'|') FROM lane_notifications WHERE destination_thread_id='delivery-lead' AND ?1=?1",
                    "x",
                )
            };
            assert_eq!(accounting(&s), (true, true), "the notice is a terminal Failed report");
            assert_eq!(inspected(&s), (Some("failed".into()), true));
            let written = outbox(&s);
            let history = s.reports();
            assert!(written.contains(&s.lane.root_run_id.to_string()));
            let _ = s.f.events.drain_pending_snapshot();
            let _ = s.f.events.drain_pending_snapshot();

            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
            assert_eq!(
                accounting(&s),
                (true, false),
                "still managed; the used-up notice alone no longer makes it uncollected-terminal"
            );
            assert_eq!(inspected(&s), (None, false));
            assert_eq!(outbox(&s), written, "the lead's outbox keeps the notice as written");
            assert_eq!(s.reports(), history, "and so does the history");
        })
        .await;
}

/// A delivery that finds the root's provider admission still pending waits for it and, when
/// the admission is refused, ends in the ordinary refusal: no episode, no notice, no warning,
/// and the command stays queued. The delivery future is observed pending before the admission
/// is released, so the refusal comes from the wait and not from a drive that started late.
#[tokio::test]
async fn a_delivery_waits_for_a_pending_admission_and_a_refused_one_is_not_the_guided_refusal() {
    use std::future::Future;
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.activate_claim();
            let root = s.lane.root_run_id;
            let execution = s.f.runtime.reserve_admission(root, None);
            assert!(
                s.f.runtime
                    .admission_snapshot(root)
                    .is_some_and(|admission| admission.result.is_none()),
                "the admission is pending"
            );
            let _ = s.observed();
            let (runtime, thread) = (s.f.runtime.clone(), s.lane.thread_id.clone());
            let mut drive =
                Box::pin(async move { runtime.drive_lane_deliveries(&thread).await.unwrap() });
            let first =
                std::future::poll_fn(|cx| std::task::Poll::Ready(drive.as_mut().poll(cx))).await;
            assert!(first.is_pending(), "the delivery waits for the admission");
            assert!(s.episode().is_none(), "and has attempted nothing yet");
            assert!(s.logs.wake_failures().is_empty());
            s.f.runtime.fail_reserved_admission(
                root,
                &execution,
                "injected admission refusal".into(),
            );
            assert_eq!(
                drive.await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed),
                "the same delivery ends in the ordinary refusal"
            );
            assert!(s.episode().is_none(), "before any restore was attempted");
            assert!(s.activated_reports().is_empty());
            assert!(s.observed().warnings.is_empty());
            assert_eq!(s.pending(&s.lane.thread_id), 1, "the command stays queued");
            assert_eq!(s.record(), s.saved);
        })
        .await;
}

/// A resume that fails after its registration but before its bind (a Cancel wins in
/// between) uses nothing up: the continuation is refused, no resume is announced, and a fresh
/// database still has the notice's own episode unconsumed and the notice as the lane's report.
#[tokio::test]
async fn a_resume_that_fails_before_its_bind_uses_nothing_up() {
    use crate::runtime::HookPoint;
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            s.activate_claim();
            assert!(matches!(s.drive().await, LaneDeliveryOutcome::Nacked(_)));
            let notice = s.list_report().expect("the notice");
            let episode = s.episode().expect("the notice's episode");
            let root = s.lane.root_run_id;
            let old = s.f.runtime.execution_snapshot(root).unwrap();
            let release = Arc::new(std::sync::Barrier::new(2));
            let (arrived, registered) = tokio::sync::oneshot::channel();
            let gate = release.clone();
            s.f.runtime
                .on_execution(HookPoint::ResumeRegistered, &old, move || {
                    arrived.send(()).unwrap();
                    gate.wait();
                });
            let _ = s.f.events.drain_pending_snapshot();
            let (resuming, authority) = (s.f.runtime.clone(), s.authority.clone());
            let dispatch =
                tokio::task::spawn_blocking(move || resuming.resume_chat(root, authority));
            registered.await.unwrap();
            let new = s.f.runtime.execution_snapshot(root).unwrap();
            assert!(!Arc::ptr_eq(&old, &new), "the resume is registered");
            s.f.runtime.cancel(root).unwrap();
            release.wait();
            let result = dispatch.await.unwrap();
            let _ = s.f.runtime.wait(root).await;
            assert!(result.is_err(), "Cancel won before the bind: {result:?}");
            let events = s.f.events.drain_pending_snapshot();
            let announced = |code: &str| {
                events.iter().any(|event| {
                    matches!(&event.kind, event_bus::EventKind::Diagnostic(d) if d.code == code)
                })
            };
            assert!(announced("chat_resume_failed"));
            assert!(!announced("lane_delivery_resumed"));
            assert_eq!(
                s.query(
                    "SELECT notice_consumed FROM lane_recovery_episodes WHERE episode_id=?1",
                    [episode.episode_id.clone()]
                ),
                0,
                "the notice's own episode is there, unconsumed"
            );
            assert_eq!(s.marks(), 0);
            let history = s.reports();
            assert!(
                history.iter().any(|r| r.report_seq == notice.report_seq),
                "the notice is still in the history"
            );
            assert!(
                history.last().unwrap().report_seq > notice.report_seq,
                "the Cancel's own failure is the latest report"
            );
            assert_eq!(
                s.reopened_report().as_ref(),
                history.last(),
                "a fresh database shows the physically latest report; the notice is hidden by nothing"
            );
        })
        .await;
}

impl Scenario {
    /// A cold lane root whose saved snapshot owes the presentation of a command it already
    /// received (the credit a delivery records before the provider turn; written into the
    /// saved descriptor here, because a real cut-off turn changes the history too), plus one
    /// more command that has not been received. The destination's owner is another root, so
    /// the first delivery cannot take the receipt-recovery entrance.
    async fn with_an_unpresented_input(activated: bool, owed: bool) -> Self {
        let s = Self::new().await;
        let lane = s.lane.lane_id.clone();
        s.mutate_record(|_, descriptor| {
            if !owed {
                return;
            }
            descriptor.spawn_credits.lane_presentations =
                vec![crate::budget_tracker::LanePresentation {
                    nudge_episode_ids: Vec::new(),
                    fingerprint: "received-not-presented".into(),
                    lanes: vec![lane],
                }];
        });
        if activated {
            s.activate_claim();
        }
        let h = s.f.storage.handle();
        let epoch = h
            .lane_delivery_destination(s.lane.thread_id.clone())
            .unwrap()
            .map_or(0, |d| d.epoch);
        h.bind_lane_delivery_destination(
            s.lane.thread_id.clone(),
            epoch,
            storage::lane_delivery::LaneDeliveryOwner {
                root_run_id: s.lead.to_string(),
                generation: 1,
            },
            storage::lane_delivery::LaneDestinationAction::Bind,
        )
        .unwrap();
        s
    }
    /// Provider requests of the lane root; the lead's own turns (its notices of the root's
    /// failures) are not counted.
    fn lane_root_requests(&self) -> usize {
        self.f
            .model
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|messages| {
                !matches!(messages.first().and_then(|m| m.content.first()),
                    Some(ContentBlock::Text { text }) if text == "coordinate")
            })
            .count()
    }
    /// Lane notifications received by the lane root itself.
    fn lane_root_receipts(&self) -> i64 {
        self.query(
            "SELECT count(*) FROM host_input_receipts WHERE root_run_id=?1 AND json_extract(provenance_json,'$.kind')='lane_notification'",
            [self.lane.root_run_id.to_string()],
        )
    }
    /// The destination's claim epoch: every delivery that takes a claim moves it.
    fn destination_claim_epoch(&self) -> i64 {
        self.query(
            "SELECT claim_epoch FROM lane_delivery_destinations WHERE thread_id=?1",
            [&self.lane.thread_id],
        )
    }
}

/// The receipt-recovery entrance (a command already received but not presented, whose root is
/// cold again) shares the refusal's suppression with the ordinary claim: it answers from the
/// suppressed episode, so nothing is woken, attempted, reported or notified again. What
/// identifies the entrance is a delivery with nothing left to claim: the queued command is
/// acknowledged after the first, ordinary delivery, so only the owed presentation can still
/// reach the root, and without that debt (the control) the same delivery finds nothing to do.
/// For a saved wait and for an activated claim.
#[tokio::test]
async fn a_received_but_unpresented_input_shares_the_suppression_of_the_ordinary_claim() {
    MANUAL_SOURCES
        .scope((), async {
            for activated in [false, true] {
                let cause = if activated { "activated claim" } else { "saved wait" };
                let expected = if activated {
                    LaneDeliveryNack::ActivatedClaimRequiresChatResume
                } else {
                    LaneDeliveryNack::ChatResumeRequired
                };
                let acknowledge = |s: &Scenario| {
                    s.f.sql(&format!(
                        "UPDATE lane_notifications SET state='acked' WHERE destination_thread_id='{}' AND state='pending'",
                        s.lane.thread_id
                    ));
                    assert_eq!(s.pending(&s.lane.thread_id), 0);
                };

                // Control: the same state without the owed presentation. After the ordinary
                // delivery's refusal and the acknowledgement, a delivery has nothing to do.
                let control = Scenario::with_an_unpresented_input(activated, false).await;
                assert_eq!(control.drive().await, LaneDeliveryOutcome::Nacked(expected), "{cause}");
                acknowledge(&control);
                assert_eq!(
                    control.drive().await,
                    LaneDeliveryOutcome::Empty,
                    "{cause}: no entrance remains without the debt"
                );

                let mut s = Scenario::with_an_unpresented_input(activated, true).await;
                let unclaimed = s.destination_claim_epoch();
                let _ = s.observed();
                // The ordinary claim: the destination's owner is not this root, so the
                // receipt-recovery entrance is closed.
                assert_eq!(s.drive().await, LaneDeliveryOutcome::Nacked(expected), "{cause}");
                assert!(
                    s.destination_claim_epoch() > unclaimed,
                    "{cause}: the ordinary entrance took a claim"
                );
                let episode = s.episode().expect("the suppressed episode");
                assert_eq!(
                    (episode.state, episode.attempts),
                    (LaneRecoveryState::Suppressed, 1),
                    "{cause}"
                );
                assert_eq!(
                    s.observed().warnings.len(),
                    usize::from(activated),
                    "{cause}: one warning for the activated claim, none for the saved wait"
                );
                acknowledge(&s);
                let counts = |s: &Scenario| {
                    (
                        s.reports().len(),
                        s.lead_notices(),
                        s.logs.wake_failures().len(),
                        s.lane_root_requests(),
                        s.lane_root_receipts(),
                    )
                };
                let once = counts(&s);
                assert_eq!(once.2, 1, "{cause}");

                // Nothing is queued, the destination belongs to this root, and the received
                // input is owed its presentation: only the receipt-recovery entrance is
                // left, and it answers from the same suppressed episode.
                assert_eq!(s.drive().await, LaneDeliveryOutcome::Nacked(expected), "{cause}");
                let again = s.episode().expect("the same episode");
                assert_eq!(again.episode_id, episode.episode_id, "{cause}");
                assert_eq!(
                    (again.state, again.attempts),
                    (LaneRecoveryState::Suppressed, 1),
                    "{cause}"
                );
                assert_eq!(counts(&s), once, "{cause}: nothing is added");
                assert!(s.observed().warnings.is_empty(), "{cause}: no second warning");
                assert_eq!(s.activated_reports().len(), usize::from(activated), "{cause}");
            }
        })
        .await;
}
