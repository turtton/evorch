//! A delivery wake of a root stopped at a saved `ToolsWaiting` wait: only a human Resume of
//! the chat continues it, so the wake is classified once instead of failing three times.
//! Every drive is an explicit barrier; nothing here waits for time to pass.
use super::*;
use crate::lane_instructions::{LaneInstructionAction, LaneInstructionRequest};
use crate::quiesce::{DurableWait, WaitContinuation, WaitKind, WaitPayload};
use integration::MANUAL_SOURCES;
use std::io::Write;
use storage::lane_delivery::{CHAT_RESUME_REQUIRED, LaneRecoveryEpisode, LaneRecoveryState};

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);
impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}
impl Logs {
    /// Log lines of the lane delivery wake failure, one per synchronous restore attempt.
    fn wake_failures(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains("lane delivery wake failed"))
            .map(str::to_owned)
            .collect()
    }
}
/// The value of the `reason_kind` field of one wake-failure log line, quotes removed.
fn reason_kind(line: &str) -> &str {
    let (_, rest) = line
        .split_once("reason_kind=")
        .expect("a wake-failure line has a reason_kind field");
    rest.split_whitespace()
        .next()
        .expect("the field has a value")
        .trim_matches('"')
}

fn capture_logs() -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

/// Hosts resolve thread → target; `restore_root` is the default under test.
struct ChatHost {
    targets: Mutex<HashMap<String, LaneDeliveryTarget>>,
}
impl LaneDeliveryHost for ChatHost {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        self.targets
            .lock()
            .unwrap()
            .get(thread)
            .cloned()
            .ok_or(LaneDeliveryNack::UnknownThread)
    }
    fn now_ns(&self) -> i64 {
        crate::run_store::review_time_ns()
    }
}

/// Rewrite `run`'s saved snapshot into a validated `ToolsWaiting` boundary holding one
/// own-event `wait` call. Returns the record as saved.
fn save_wait(f: &Fixture, run: RunId) -> storage::RunContextRecord {
    let store = f.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    let mut messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    while messages
        .last()
        .is_some_and(|m| m.role != providers::Role::User)
    {
        messages.pop();
    }
    let position = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
        .count();
    let input = serde_json::json!({});
    messages.push(Message {
        role: providers::Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "saved-wait".into(),
            name: "wait".into(),
            input: input.clone(),
        }],
    });
    let (targets, mode, legacy_result) = crate::meta::wait_contract(&input).unwrap();
    descriptor.recovery_waits = vec![DurableWait {
        requester: run,
        targets,
        mode,
        tool_call_id: "saved-wait".into(),
        completions: vec![],
        questions: vec![],
        answers: vec![],
        continuation: WaitContinuation {
            tool_name: "wait".into(),
            legacy_result,
            consume_mailbox: true,
            payload: Some(WaitPayload {
                position,
                input,
                kind: WaitKind::Events,
            }),
        },
    }];
    descriptor.recovery_boundary = Some(crate::checkpoint::CheckpointBoundary::ToolsWaiting);
    descriptor.restorable = true;
    descriptor.non_restorable_reason = None;
    record.restorable = true;
    record.terminal_phase = "Checkpoint".into();
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    f.storage.handle().upsert_run_context(&record).unwrap();
    store.restore_record(run).unwrap().unwrap()
}

struct Scenario {
    f: Fixture,
    lead: RunId,
    authority: RunConfig,
    lane: crate::lanes::LaneOpened,
    saved: storage::RunContextRecord,
    logs: Logs,
    _guard: tracing::subscriber::DefaultGuard,
}
impl Scenario {
    /// A lane whose idle root is not live and whose saved snapshot waits in `wait`,
    /// with the lead holding one `lane_send` for it.
    async fn new() -> Self {
        let scenario = Self::without_send().await;
        scenario.lane_send("first");
        scenario
    }
    /// [`Self::new`] before the lead's first `lane_send`: nothing is queued for the lane.
    async fn without_send() -> Self {
        let (logs, guard) = capture_logs();
        let mut f = Fixture::new();
        let (lead, lead_host) = f.lead().await;
        let lane = f.lane(lead, "saved-wait-lane").await;
        f.runtime.cancel(lane.root_run_id).unwrap();
        f.runtime.wait(lane.root_run_id).await.unwrap();
        let saved = save_wait(&f, lane.root_run_id);
        let authority = lead_host.target.authority.clone();
        let host = Arc::new(ChatHost {
            targets: Mutex::new(HashMap::from([
                ("delivery-lead".into(), lead_host.target.clone()),
                (
                    lane.thread_id.clone(),
                    LaneDeliveryTarget {
                        root_run_id: lane.root_run_id,
                        generation: 1,
                        authority: authority.clone(),
                    },
                ),
            ])),
        });
        *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host);
        Self {
            f,
            lead,
            authority,
            lane,
            saved,
            logs,
            _guard: guard,
        }
    }
    fn lane_send(&self, key: &str) {
        let revision = self
            .f
            .storage
            .handle()
            .lane(&self.lane.lane_id)
            .unwrap()
            .unwrap()
            .management_revision;
        self.f
            .runtime
            .send_lane_instruction(
                self.lead,
                LaneInstructionRequest {
                    operation_id: format!("lane-send-{key}"),
                    lane_id: self.lane.lane_id.clone(),
                    expected_management_revision: revision,
                    expected_brief_revision: 1,
                    action: LaneInstructionAction::Supplement {
                        message: format!("continue {key}"),
                    },
                },
            )
            .unwrap();
    }
    async fn drive(&self) -> LaneDeliveryOutcome {
        self.f
            .runtime
            .drive_lane_deliveries(&self.lane.thread_id)
            .await
            .unwrap()
    }
    fn episode(&self) -> Option<LaneRecoveryEpisode> {
        self.f
            .storage
            .handle()
            .active_lane_recovery(self.lane.thread_id.clone())
            .unwrap()
    }
    fn query(&self, sql: &str, params: impl rusqlite::Params) -> i64 {
        rusqlite::Connection::open(&self.f.config.db_path)
            .unwrap()
            .query_row(sql, params, |r| r.get(0))
            .unwrap()
    }
    fn pending(&self, destination: &str) -> i64 {
        self.query(
            "SELECT count(*) FROM lane_notifications WHERE destination_thread_id=?1 AND state='pending'",
            [destination],
        )
    }
    fn reports(&self) -> Vec<event_bus::LaneReport> {
        self.f
            .storage
            .handle()
            .lane_reports(&self.lane.lane_id, 0, 50)
            .unwrap()
            .reports
    }
    fn record(&self) -> storage::RunContextRecord {
        self.f
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(self.lane.root_run_id)
            .unwrap()
            .unwrap()
    }
    /// The cancelled lane root's intent as a captured, still-resumable member has it.
    fn reactivate_intent(&self) {
        self.f.sql(&format!(
            "UPDATE resume_intents SET payload=json_set(payload,'$.active',json('true'),'$.stop_reason',json('null'),'$.tool_intent',json('[]'),'$.initial_input',json('{{\"id\":\"initial\"}}'),'$.wait',json('{{\"kind\":\"admission_queued\"}}')) WHERE run_id='{}'",
            self.lane.root_run_id
        ));
    }
    fn lane_receipts(&self) -> i64 {
        self.query(
            "SELECT count(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='lane_notification'",
            [],
        )
    }
    fn provider_requests(&self) -> usize {
        self.f.model.requests.lock().unwrap().len()
    }
    /// Delivery diagnostics emitted since the last call.
    fn lane_delivery_diagnostics(&mut self) -> Vec<String> {
        self.f
            .events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                event_bus::EventKind::Diagnostic(d) if d.source == "lane_delivery" => Some(d.code),
                _ => None,
            })
            .collect()
    }
    fn chat_resume_reports(&self) -> Vec<event_bus::LaneReport> {
        self.reports()
            .into_iter()
            .filter(|r| r.reason_code.as_deref() == Some(CHAT_RESUME_REQUIRED))
            .collect()
    }
}

#[tokio::test]
async fn a_saved_wait_is_nacked_once_with_the_chat_resume_guidance_and_the_original_error_logged() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            let requests = s.provider_requests();
            let receipts = s.lane_receipts();
            let lead_notices_before = s.query(
                "SELECT count(*) FROM lane_notifications WHERE destination_thread_id='delivery-lead'",
                [],
            );
            assert_eq!(s.pending(&s.lane.thread_id), 1);
            let events = s.lane_delivery_diagnostics();
            assert!(events.is_empty(), "{events:?}");
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
            );
            let episode = s.episode().expect("one suppressed episode");
            assert_eq!(episode.attempts, 1);
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            assert_eq!(
                episode.last_failure_class.as_deref(),
                Some(CHAT_RESUME_REQUIRED)
            );
            // One synchronous restore, whose own loader error names the cause.
            let failures = s.logs.wake_failures();
            assert_eq!(failures.len(), 1, "{failures:?}");
            assert!(failures[0].contains("ChatResumeRequired"), "{failures:?}");
            assert_eq!(reason_kind(&failures[0]), "corrupt_context_range");
            assert!(
                failures[0].contains(s.lane.root_run_id.to_string().as_str())
                    && failures[0].contains(super::super::WAKE_FAILURE_LOG_TARGET)
                    && !failures[0].contains("context range"),
                "{failures:?}"
            );
            // Nothing was aborted, replayed or sent: the saved wait is exactly as saved.
            assert_eq!(s.record(), s.saved);
            assert_eq!(s.provider_requests(), requests);
            assert_eq!(s.pending(&s.lane.thread_id), 1, "the command stays queued");
            assert_eq!(s.lane_receipts(), receipts);
            // The one report is the lead's guidance: Resume the lane's chat.
            let reports = s.chat_resume_reports();
            assert_eq!(reports.len(), 1);
            assert!(reports[0].needs_human);
            assert_eq!(reports[0].status, LaneStatus::Failed);
            assert_eq!(reports[0].producer, event_bus::LaneReportProducer::Harness);
            assert!(
                reports[0].summary.contains("lane's chat")
                    && reports[0].summary.contains("Resume")
                    && reports[0].summary.contains("delivery alone"),
                "{}",
                reports[0].summary
            );
            assert_eq!(episode.failure_report_ref.as_deref(), Some(format!("{}:{}", s.lane.lane_id, reports[0].report_seq).as_str()));
            assert_eq!(
                s.query(
                    "SELECT count(*) FROM lane_notifications WHERE destination_thread_id='delivery-lead'",
                    []
                ),
                lead_notices_before + 1,
                "the lead is told through the ordinary report outbox"
            );
            let emitted = s.lane_delivery_diagnostics();
            assert!(
                !emitted.iter().any(|c| c
                    == event_bus::event::diagnostic_codes::LANE_RESTORE_RETRY_SUPPRESSED),
                "{emitted:?}"
            );
            // A second command for the same wait neither restores nor reports again.
            s.lane_send("second");
            let settled = s.lane_delivery_diagnostics();
            let reports_before = s.reports().len();
            let notices = s.query("SELECT count(*) FROM lane_notifications", []);
            for _ in 0..3 {
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
                );
            }
            let again = s.episode().unwrap();
            assert_eq!(again.episode_id, episode.episode_id);
            assert_eq!(again.attempts, 1);
            assert_eq!(s.logs.wake_failures().len(), 1);
            assert_eq!(s.reports().len(), reports_before);
            assert_eq!(s.query("SELECT count(*) FROM lane_notifications", []), notices);
            assert_eq!(s.record(), s.saved);
            assert_eq!(s.provider_requests(), requests);
            assert_eq!(s.pending(&s.lane.thread_id), 2);
            let rescans = s.lane_delivery_diagnostics();
            assert!(rescans.is_empty(), "{settled:?} then {rescans:?}");
        })
        .await;
}

#[tokio::test]
async fn graph_ownership_and_local_state_keep_the_ordinary_restore_failure() {
    MANUAL_SOURCES
        .scope((), async {
            for case in ["retry_pending", "tx_less_manifest", "claim", "local_intent"] {
                let s = Scenario::new().await;
                let run = s.lane.root_run_id.to_string();
                s.reactivate_intent();
                let db = storage::Database::open(&s.f.config).unwrap();
                let (incarnation, revision) = (
                    db.resume_intent(&run)
                        .unwrap()
                        .expect("the lane root's own intent")
                        .incarnation,
                    db.resume_intent_revision(&run).unwrap().unwrap(),
                );
                let member = || storage::recovery::RecoveryMemberRecord {
                    run_id: run.clone(),
                    incarnation: incarnation.clone(),
                    intent_revision: revision,
                    snapshot: None,
                    resume: true,
                    record_json: "{}".into(),
                };
                let manifest = |id: &str| storage::recovery::RecoveryManifestRecord {
                    manifest_id: id.into(),
                    schema_version: 2,
                    committed: false,
                    superseded: false,
                    edges: vec![],
                    members: vec![member()],
                };
                match case {
                    "retry_pending" => {
                        let tx = restart_tx(&s, vec![expected_member(&run, &incarnation, revision, &s.lane)], manifest("component/lane"));
                        assert_eq!(tx.components.len(), 1);
                    }
                    "tx_less_manifest" => {
                        s.f.sql(&format!(
                            "INSERT INTO recovery_manifests VALUES('standalone',2,1,0,1,0,'[]'); INSERT INTO recovery_members VALUES('standalone','{run}','{incarnation}',{revision},NULL,1,'{{}}');"
                        ));
                    }
                    "claim" => {
                        s.f.sql(&format!(
                            "INSERT INTO recovery_manifests VALUES('claimed',2,1,0,1,0,'[]'); INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('claim','claimed','prepared'); INSERT INTO recovery_claim_members VALUES('claim','{run}','{incarnation}',{revision},'next');"
                        ));
                    }
                    _ => {
                        s.f.sql(&format!(
                            "UPDATE resume_intents SET payload=json_set(payload,'$.initial_input',json('null'),'$.wait',json('{{\"kind\":\"activity\",\"activity\":\"User\"}}')) WHERE run_id='{run}'"
                        ));
                        let row = db.resume_intent(&run).unwrap().unwrap();
                        s.f.runtime
                            .shared
                            .quiesce
                            .adopt(vec![crate::quiesce::ResumeIntent::decode(row).unwrap()], true);
                        assert!(s.f.runtime.shared.quiesce.active(s.lane.root_run_id));
                    }
                }
                if matches!(case, "retry_pending" | "tx_less_manifest" | "claim") {
                    assert!(
                        db.recovery_graph_owns_run(&run).unwrap(),
                        "{case}: the evidence exists before the drive"
                    );
                }
                let outcome = s.drive().await;
                assert_eq!(
                    outcome,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed),
                    "{case}"
                );
                assert_eq!(s.episode().unwrap().attempts, 1, "{case}");
                assert_eq!(s.episode().unwrap().state, LaneRecoveryState::Retryable);
                assert!(s.chat_resume_reports().is_empty(), "{case}");
                assert_eq!(s.record(), s.saved, "{case}");
            }
        })
        .await;
}

fn expected_member(
    run: &str,
    incarnation: &str,
    revision: u64,
    lane: &crate::lanes::LaneOpened,
) -> storage::recovery::restart::RestartExpectedMember {
    storage::recovery::restart::RestartExpectedMember {
        run_id: run.into(),
        incarnation: incarnation.into(),
        root_run_id: run.into(),
        thread_id: Some(lane.thread_id.clone()),
        intent_revision: revision,
        snapshot: None,
        clean_snapshot_header_revision: None,
        pending_follow_up_ids: Vec::new(),
        lane_id: Some(lane.lane_id.clone()),
    }
}
fn restart_tx(
    s: &Scenario,
    members: Vec<storage::recovery::restart::RestartExpectedMember>,
    component: storage::recovery::RecoveryManifestRecord,
) -> storage::recovery::restart::RestartTransaction {
    use storage::recovery::restart::*;
    let handle = s.f.storage.handle();
    let metadata = RestartMetadata {
        restart_id: "cold".into(),
        capture_id: "capture".into(),
        config_identity: "config".into(),
        old_epoch: 1,
        old_build: "old".into(),
        purpose: RestartPurpose::PlannedExec(PlannedTarget {
            successor_epoch: 2,
            successor_build: "new".into(),
            target_identity: "target".into(),
        }),
        handoff_version: core_instance::HANDOFF_FORMAT_VERSION,
        snapshot_version: 1,
        storage_version: 62,
        old_builtin_tool_names: Default::default(),
        old_compiled_catalog_fingerprint: None,
        new_compiled_catalog_fingerprint: None,
        old_effective_tools_fingerprint: None,
        new_effective_tools_fingerprint: None,
    };
    let tx = handle
        .mutate_restart(
            "cold".into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let tx = handle
        .mutate_restart(
            "cold".into(),
            Some(tx.revision),
            RestartMutation::BeginCapture(members),
        )
        .unwrap();
    handle
        .mutate_restart(
            "cold".into(),
            Some(tx.revision),
            RestartMutation::SaveComponent(component),
        )
        .unwrap()
}

#[tokio::test]
async fn a_quarantined_cold_restart_member_still_gets_the_chat_resume_guidance() {
    MANUAL_SOURCES
        .scope((), async {
            let s = Scenario::new().await;
            let run = s.lane.root_run_id.to_string();
            s.reactivate_intent();
            let db = storage::Database::open(&s.f.config).unwrap();
            let incarnation = db.resume_intent(&run).unwrap().unwrap().incarnation;
            let revision = db.resume_intent_revision(&run).unwrap().unwrap();
            let tx = restart_tx(
                &s,
                vec![expected_member(&run, &incarnation, revision, &s.lane)],
                storage::recovery::RecoveryManifestRecord {
                    manifest_id: "component/lane".into(),
                    schema_version: 2,
                    committed: false,
                    superseded: false,
                    edges: vec![],
                    members: vec![storage::recovery::RecoveryMemberRecord {
                        run_id: run.clone(),
                        incarnation,
                        intent_revision: revision,
                        snapshot: None,
                        resume: true,
                        record_json: "{}".into(),
                    }],
                },
            );
            s.f.storage
                .handle()
                .quarantine_cold_restart("cold".into(), tx.revision, None)
                .unwrap();
            assert!(!db.recovery_graph_owns_run(&run).unwrap());
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
            );
            assert_eq!(s.episode().unwrap().attempts, 1);
        })
        .await;
}

#[tokio::test]
async fn an_invalid_wait_a_stale_binding_and_a_stopped_lane_keep_the_ordinary_failure() {
    MANUAL_SOURCES
        .scope((), async {
            // A wait that does not match its call, and a bound wait the lane no longer owns.
            let s = Scenario::new().await;
            let mut record = s.record();
            let mut descriptor: crate::restore::RunRestoreDescriptor =
                serde_json::from_str(&record.config_json).unwrap();
            descriptor.recovery_waits[0].tool_call_id = "someone-else".into();
            record.config_json = serde_json::to_string(&descriptor).unwrap();
            s.f.storage.handle().upsert_run_context(&record).unwrap();
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
            );
            assert!(s.chat_resume_reports().is_empty());
            assert_eq!(s.logs.wake_failures().len(), 1);

            let s = Scenario::new().await;
            s.f.runtime
                .stop(s.lane.root_run_id, crate::StopScope::SelfOnly)
                .unwrap();
            let outcome = s.drive().await;
            assert!(
                matches!(outcome, LaneDeliveryOutcome::Nacked(n) if n != LaneDeliveryNack::ChatResumeRequired)
                    || outcome == LaneDeliveryOutcome::Stopped,
                "{outcome:?}"
            );
            assert!(s.chat_resume_reports().is_empty());
        })
        .await;
}

#[tokio::test]
async fn the_suppression_survives_lead_input_and_a_lane_delivery_resume_but_not_a_new_wait() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
            );
            let first = s.episode().unwrap();
            let report_count = s.reports().len();
            let lead_notices = s.pending("delivery-lead");
            let baseline = s.logs.wake_failures().len();
            assert_eq!(baseline, 1);
            // Real user input to the lead, through the receipt transaction that resets
            // the lanes it leads.
            s.f.storage
                .handle()
                .append_host_input_accepted(
                    &[],
                    &[],
                    None,
                    &storage::HostInputReceipt {
                        provenance: storage::HostInputProvenance::User,
                        prompt_id: "lead-user-input".into(),
                        run_id: s.lead.to_string(),
                        root_run_id: s.lead.to_string(),
                        text: "carry on".into(),
                        status: storage::HostInputStatus::Accepted,
                        reason: None,
                        accepted_at_ns: 5,
                        status_at_ns: 5,
                        evidence_id: None,
                    },
                )
                .unwrap();
            let after_input = s
                .episode()
                .expect("lead input does not repair the lane's wait");
            assert_eq!(after_input.episode_id, first.episode_id);
            assert_eq!(after_input.state, LaneRecoveryState::Suppressed);
            // The lane's own destination is resumed for delivery only.
            s.f.runtime
                .resume_lane_deliveries(&s.lane.thread_id, s.lane.root_run_id)
                .unwrap();
            let after_resume = s
                .episode()
                .expect("a delivery Resume does not continue the chat");
            assert_eq!(after_resume.episode_id, first.episode_id);
            let before = s.lane_delivery_diagnostics();
            let _ = before;
            for _ in 0..2 {
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
                );
            }
            let kept = s.episode().unwrap();
            assert_eq!(
                (kept.episode_id.as_str(), kept.attempts),
                (first.episode_id.as_str(), 1)
            );
            assert_eq!(kept.state, LaneRecoveryState::Suppressed);
            assert_eq!(s.logs.wake_failures().len(), baseline);
            assert_eq!(s.chat_resume_reports().len(), 1);
            assert_eq!(s.reports().len(), report_count);
            assert_eq!(s.pending("delivery-lead"), lead_notices);
            assert_eq!(s.record(), s.saved);
            let rescans = s.lane_delivery_diagnostics();
            assert!(
                !rescans.iter().any(|c| c == "lane_delivery_nacked"
                    || c == "lane_wake_suppressed"
                    || c == event_bus::event::diagnostic_codes::LANE_RESTORE_RETRY_SUPPRESSED),
                "{rescans:?}"
            );
        })
        .await;
}

#[tokio::test]
async fn a_human_resume_continues_the_wait_and_the_queued_command_is_received_once() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            let receipts = s.lane_receipts();
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
            );
            let before: Vec<Message> = serde_json::from_str(&s.saved.messages_json).unwrap();
            let _ = s.f.events.drain_pending_snapshot();
            s.f.runtime
                .resume_chat(s.lane.root_run_id, s.authority.clone())
                .unwrap();
            s.f.phase(s.lane.root_run_id, AgentRunPhase::Waiting).await;
            let after: Vec<Message> = serde_json::from_str(&s.record().messages_json).unwrap();
            assert_eq!(
                &after[..before.len()],
                &before[..],
                "history is append-only"
            );
            let aborted: Vec<_> = after[before.len()..]
                .iter()
                .flat_map(|m| &m.content)
                .filter_map(|b| match b {
                    ContentBlock::ToolResult {
                        tool_call_id,
                        is_error,
                        ..
                    } => Some((tool_call_id.clone(), *is_error)),
                    _ => None,
                })
                .collect();
            assert_eq!(aborted, [("saved-wait".to_owned(), true)]);
            let descriptor: crate::restore::RunRestoreDescriptor =
                serde_json::from_str(&s.record().config_json).unwrap();
            assert!(descriptor.recovery_waits.is_empty());
            // The queued command is delivered once, with its original notification.
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            assert_eq!(s.pending(&s.lane.thread_id), 0);
            assert_eq!(s.lane_receipts(), receipts + 1);
            assert_eq!(s.drive().await, LaneDeliveryOutcome::Empty);
            assert_eq!(s.logs.wake_failures().len(), 1);
        })
        .await;
}

#[tokio::test]
async fn a_pull_request_only_destination_gets_the_same_single_episode_and_report() {
    MANUAL_SOURCES
        .scope((), async {
            let mut s = Scenario::new().await;
            // Drop the lane command: only a PR notice is pending for the lane thread.
            s.f.sql("UPDATE lane_notifications SET state='acked' WHERE destination_thread_id=(SELECT thread_id FROM lanes LIMIT 1)");
            assert_eq!(s.pending(&s.lane.thread_id), 0);
            assert_eq!(s.drive().await, LaneDeliveryOutcome::Empty, "no eligible work");
            assert!(s.episode().is_none());
            assert_eq!(s.logs.wake_failures().len(), 0);
            let notice = pr_notice(&s, 7);
            let budget = s.query("SELECT count(*) FROM pr_notices WHERE phase='ready'", []);
            assert_eq!(budget, 1);
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
            );
            let episode = s.episode().expect("the destination's one episode");
            assert_eq!(episode.attempts, 1);
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            assert_eq!(s.chat_resume_reports().len(), 1);
            assert_eq!(s.logs.wake_failures().len(), 1);
            assert_eq!(
                s.f.storage
                    .handle()
                    .pr_notice(notice.clone())
                    .unwrap()
                    .unwrap()
                    .phase,
                storage::pull_request_auto_fix::PrNoticePhase::Ready,
                "no receipt, no budget"
            );
            // The same wait: neither another PR scan nor a lane command wakes it again.
            s.lane_send("later");
            for _ in 0..2 {
                assert_eq!(
                    s.drive().await,
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
                );
            }
            let kept = s.episode().unwrap();
            assert_eq!((kept.episode_id.as_str(), kept.attempts), (episode.episode_id.as_str(), 1));
            assert_eq!(s.logs.wake_failures().len(), 1);
            assert_eq!(s.chat_resume_reports().len(), 1);
            let _ = s.lane_delivery_diagnostics();
        })
        .await;
}

fn pr_notice(s: &Scenario, number: u64) -> String {
    use storage::pull_request_auto_fix::*;
    use storage::pull_requests::{LinkPullRequest, PullRequestKey};
    let h = s.f.storage.handle();
    let key = PullRequestKey::github("owner/repo", number).unwrap();
    h.link_pull_request(LinkPullRequest {
        thread_id: s.lane.thread_id.clone(),
        key: key.clone(),
        expected_revision: 0,
        at_ns: 1,
    })
    .unwrap();
    let policy = h.pr_auto_fix_state(key.clone()).unwrap();
    let n = h
        .reserve_pr_notice(PrNoticeReservation {
            key,
            head_sha: format!("{number:040x}"),
            mode: PrNoticeMode::Manual,
            destination_thread_id: s.lane.thread_id.clone(),
            link_revision: 1,
            expected_policy_revision: policy.policy_revision,
            success_seq: 1,
            auto_fix_enabled: true,
            now_ns: 100,
        })
        .unwrap();
    let payload =
        prepare_pr_notice_payload(&n, &["unit: failure".into()], "2026-01-01T00:00:00Z", None);
    h.ready_pr_notice(n.notice_id, payload).unwrap().notice_id
}

#[tokio::test]
async fn a_non_lane_root_keeps_three_attempts_and_the_suppression_event_and_logs_each_cause() {
    MANUAL_SOURCES
        .scope((), async {
            use storage::lane_delivery::LaneRecoveryState;
            let (logs, _guard) = capture_logs();
            let mut f = Fixture::new();
            let (lead, lead_host) = f.lead().await;
            let lane = f.lane(lead, "lead-with-saved-wait").await;
            f.finish(lead).await;
            let saved = save_wait(&f, lead);
            let host = Arc::new(ChatHost {
                    targets: Mutex::new(HashMap::from([(
                    "delivery-lead".into(),
                    lead_host.target.clone(),
                )])),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host);
            f.report(&lane, Some(1), LaneStatus::Ready);
            let _ = f.events.drain_pending_snapshot();
            for _ in 0..5 {
                assert_eq!(
                    f.runtime
                        .drive_lane_deliveries("delivery-lead")
                        .await
                        .unwrap(),
                    LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                );
            }
            let episode = f
                .storage
                .handle()
                .active_lane_recovery("delivery-lead".into())
                .unwrap()
                .unwrap();
            assert_eq!(episode.attempts, 3);
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            assert_eq!(episode.last_failure_class.as_deref(), Some("restore_failed"));
            let suppressed = f
                .events
                .drain_pending_snapshot()
                .into_iter()
                .filter(|event| {
                    matches!(&event.kind, event_bus::EventKind::Diagnostic(d)
                        if d.code == event_bus::event::diagnostic_codes::LANE_RESTORE_RETRY_SUPPRESSED)
                })
                .count();
            assert_eq!(suppressed, 1);
            let failures = logs.wake_failures();
            assert_eq!(failures.len(), 3, "{failures:?}");
            assert!(
                failures.iter().all(|l| l.contains("RestoreFailed")
                    && reason_kind(l) == "corrupt_context_range"
                    && l.contains(super::super::WAKE_FAILURE_LOG_TARGET)
                    && !l.contains("context range")),
                "{failures:?}"
            );
            let restored = f
                .runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .restore_record(lead)
                .unwrap()
                .unwrap();
            assert_eq!(restored, saved);
            let db = storage::Database::open_read_only(&f.config.db_path).unwrap();
            let attention = db
                .lane_attention(
                    event_bus::lane::LaneAttentionFilter {
                        lead_thread_id: "delivery-lead".into(),
                        project_id: None,
                    },
                    None,
                    20,
                )
                .unwrap();
            assert!(attention.items.iter().any(|item| matches!(
                item.kind,
                event_bus::lane::LaneAttentionKind::RestoreFailed {
                    attempts: 3,
                    suppressed: true,
                    ..
                }
            )));
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn the_monitor_still_sees_a_stalled_lane_after_the_chat_resume_report() {
    MANUAL_SOURCES
        .scope((), async {
            let s = Scenario::new().await;
            // A working report first: the lane is not terminal until it says so.
            s.f.report(&s.lane, None, LaneStatus::Working);
            let work_report_seq = s.reports().len() as u64;
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
            );
            assert_eq!(s.chat_resume_reports().len(), 1);
            assert!(s.reports().last().unwrap().report_seq > work_report_seq);
            let anchor =
                s.f.storage
                    .handle()
                    .lane_progress_anchor(s.lane.lane_id.clone())
                    .unwrap();
            let guard =
                s.f.storage
                    .handle()
                    .lane_wake_guard(s.lane.lane_id.clone())
                    .unwrap();
            s.f.runtime.start_lane_monitor();
            s.f.runtime.monitor_lanes().unwrap();
            let episodes: Vec<event_bus::lane::LaneStallEpisode> =
                rusqlite::Connection::open(&s.f.config.db_path)
                    .unwrap()
                    .prepare("SELECT payload FROM lane_stall_episodes ORDER BY episode_id")
                    .unwrap()
                    .query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .map(|r| serde_json::from_str(&r.unwrap()).unwrap())
                    .collect();
            assert!(
                episodes.iter().any(|e| e.classification
                    == event_bus::lane::LaneStallClassification::RestoreUnavailable),
                "{episodes:?}"
            );
            assert_eq!(
                s.f.storage
                    .handle()
                    .lane_progress_anchor(s.lane.lane_id.clone())
                    .unwrap(),
                anchor,
                "the diagnostic is not progress"
            );
            assert_eq!(
                s.f.storage
                    .handle()
                    .lane_wake_guard(s.lane.lane_id.clone())
                    .unwrap(),
                guard
            );
        })
        .await;
}

#[tokio::test]
async fn a_past_activated_claim_of_another_incarnation_does_not_hide_the_saved_wait() {
    MANUAL_SOURCES
        .scope((), async {
            let s = Scenario::new().await;
            let run = s.lane.root_run_id.to_string();
            // An earlier activation left its claim as evidence; the run has since begun
            // another incarnation, which no claim names.
            s.f.sql(&format!(
                "INSERT INTO recovery_manifests VALUES('past',2,1,0,1,0,'[]'); INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('past-claim','past','activated'); INSERT INTO recovery_claim_members VALUES('past-claim','{run}','earlier-old',0,'earlier-new');"
            ));
            let db = storage::Database::open(&s.f.config).unwrap();
            assert!(!db.recovery_graph_owns_run(&run).unwrap());
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::ChatResumeRequired)
            );
            let episode = s.episode().unwrap();
            assert_eq!(episode.attempts, 1);
            assert_eq!(episode.state, LaneRecoveryState::Suppressed);
            assert_eq!(s.chat_resume_reports().len(), 1);
            assert_eq!(s.record(), s.saved);
        })
        .await;
}

/// Two causes with the same NACK are told apart by the fixed kind alone, whether or not the
/// chat's Resume wraps them, and nothing of their detail (a path, a saved text) is logged.
#[test]
fn causes_with_one_nack_have_distinct_kinds_and_the_log_carries_no_detail() {
    use crate::{CorruptContextError as Cause, RunRestoreFailure as Failure, RuntimeError};
    let (logs, _guard) = capture_logs();
    let path = "/home/marker-path/runs.db";
    let body = "MARKER_SAVED_BODY";
    let json = serde_json::from_str::<u8>(&format!("\"{body}\"")).unwrap_err();
    let storage = storage::StorageError::Io(format!("cannot open {path}"));
    assert!(json.to_string().contains(body) && storage.to_string().contains(path));
    let run = crate::RunId::new(7).to_string();
    let fail = |reason| RuntimeError::RunRestoreFailed {
        run_id: run.clone(),
        reason,
    };
    let causes = [
        (
            Failure::from_descriptor_decode(json),
            "descriptor_format_mismatch",
        ),
        (
            Failure::CorruptContext(Cause::snapshot_bundle_read(storage)),
            "corrupt_snapshot_bundle_read",
        ),
    ];
    let mut expected = Vec::new();
    for (cause, kind) in causes {
        let plain = fail(cause.clone());
        assert_eq!(
            super::super::wake_failure_nack(&plain),
            LaneDeliveryNack::RestoreFailed
        );
        let resume = fail(Failure::ChatResumeRequired {
            cause: Box::new(cause),
        });
        assert_eq!(
            super::super::wake_failure_nack(&resume),
            LaneDeliveryNack::ChatResumeRequired
        );
        expected.extend([kind, kind]);
    }
    // Not a restore failure at all, and a fenced wake that logs nothing.
    assert_eq!(
        super::super::wake_failure_nack(&RuntimeError::RestartBusy),
        LaneDeliveryNack::RestoreFailed
    );
    expected.push("runtime_error");
    assert_eq!(
        super::super::wake_failure_nack(&fail(Failure::LaneDeliveryFenced(
            LaneDeliveryNack::Stopped
        ))),
        LaneDeliveryNack::Stopped
    );
    let failures = logs.wake_failures();
    assert_eq!(
        failures.iter().map(|l| reason_kind(l)).collect::<Vec<_>>(),
        expected
    );
    for line in &failures[..4] {
        assert!(line.contains(&run), "{line}");
        assert!(!line.contains(body) && !line.contains(path), "{line}");
    }
}

/// The real restore path: unreadable checkpoints are logged by their own kind, not as the
/// saved wait's, and the saved snapshot stays as it was.
#[tokio::test]
async fn a_saved_snapshot_with_unreadable_checkpoints_is_logged_by_its_kind_only() {
    MANUAL_SOURCES
        .scope((), async {
            let s = Scenario::new().await;
            let marker = "MARKER_SAVED_BODY";
            // Corruption bypasses the writer, which refuses checkpoints that are not valid.
            s.f.sql(&format!(
                "UPDATE run_contexts SET checkpoints_json = '\"{marker}\"', checkpoints_len = {} WHERE run_id = '{}'",
                marker.len() + 2,
                s.lane.root_run_id
            ));
            let record = s.record();
            assert_eq!(
                s.drive().await,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
            );
            let failures = s.logs.wake_failures();
            assert_eq!(failures.len(), 1, "{failures:?}");
            assert_eq!(reason_kind(&failures[0]), "corrupt_checkpoints_json");
            let db_path = s.f.config.db_path.display().to_string();
            assert!(
                failures[0].contains(s.lane.root_run_id.to_string().as_str())
                    && !failures[0].contains(marker)
                    && !failures[0].contains(&db_path),
                "{failures:?}"
            );
            assert_eq!(s.record(), record);
        })
        .await;
}

mod activated;
