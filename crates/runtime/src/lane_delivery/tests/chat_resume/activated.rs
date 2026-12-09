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
        self.f.report(&self.lane, None, LaneStatus::Working);
        self.f.sql(&format!(
            "UPDATE run_contexts SET terminal_phase='Done' WHERE run_id='{}'",
            self.lane.root_run_id
        ));
        crate::runtime::lock_runs(&self.f.runtime.shared.runs).remove(&self.lane.root_run_id);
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
    /// Warnings of the refusal since the last call.
    fn refusal_warnings(&mut self) -> Vec<event_bus::DiagnosticEvent> {
        self.f
            .events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                event_bus::EventKind::Diagnostic(d) if d.code == WARNING => Some(d),
                _ => None,
            })
            .collect()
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
        assert_eq!(
            self.drive().await,
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume),
            "nudge_first={nudge_first}"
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
        let run = self.lane.root_run_id.to_string();
        let incarnation: String = self.query_text(
            "SELECT incarnation FROM resume_intents WHERE run_id=?1",
            &run,
        );
        let (old, new) = if state == "activated" {
            ("earlier", incarnation.as_str())
        } else {
            (incarnation.as_str(), "next")
        };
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
            let s = Scenario::new().await;
            s.activate_claim_with(true);
            let before = s.recovery_state();
            assert!(before.1.contains("lost-call"));
            let requests = s.provider_requests();
            let receipts = s.lane_receipts();
            let all_receipts = s.query("SELECT count(*) FROM host_input_receipts", []);
            for _ in 0..3 {
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ActivatedClaimRequiresChatResume)
                );
            }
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
            let table: [(&[&str], bool, bool); 8] = [
                (&["activated"], true, true),
                (&["activated", "released"], true, true),
                (&["released", "activated"], true, true),
                (&["released"], false, true),
                (&["prepared"], false, false),
                (&["activated", "prepared"], false, true),
                (&["released", "prepared"], false, true),
                (&["activated", "activated"], false, true),
            ];
            for (claims, guided, explicit_passes) in table {
                let case = format!("{claims:?}");
                let mut s = Scenario::new().await;
                s.activate_claim();
                // The fixture's own activated claim is replaced by this case's claims.
                s.f.sql("DELETE FROM recovery_claims WHERE claim_id='activated-claim'");
                for (n, state) in claims.iter().enumerate() {
                    s.add_claim(&format!("c{n}"), state);
                }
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
                    assert_eq!(s.refusal_warnings().len(), 0, "{case}");
                }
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
