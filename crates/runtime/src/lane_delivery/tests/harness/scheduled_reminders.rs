use super::super::integration::MANUAL_SOURCES;
use super::super::sdk_finished::session_gone;
use super::*;
use storage::reminders::*;

const THREAD: &str = "delivery-lead";
struct ReminderHost {
    thread: String,
    target: LaneDeliveryTarget,
    writer: storage::StorageHandle,
    project: &'static str,
    now: i64,
    archived: AtomicBool,
    read_unavailable: AtomicBool,
    restores: AtomicUsize,
    archive_during_wake: AtomicBool,
}
impl LaneDeliveryHost for ReminderHost {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        (thread == self.thread)
            .then(|| self.target.clone())
            .ok_or(LaneDeliveryNack::UnknownThread)
    }
    fn reminder_thread(&self, thread: &str, _: bool) -> Result<ReminderThread, LaneDeliveryNack> {
        if thread != self.thread || self.read_unavailable.load(Ordering::SeqCst) {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(ReminderThread {
            project_id: self.project.into(),
            archived: self.archived.load(Ordering::SeqCst),
            owner: self.target.owner(),
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        if self.archive_during_wake.swap(false, Ordering::SeqCst) {
            self.archived.store(true, Ordering::SeqCst);
        }
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|e| wake_failure_nack(&e))
    }
    fn now_ns(&self) -> i64 {
        self.now
    }
}
fn due(
    f: &Fixture,
    target: LaneDeliveryTarget,
    project: &'static str,
    operation: &str,
) -> (Arc<ReminderHost>, Reminder) {
    due_by(f, target, project, operation, ReminderCreator::Human)
}
fn due_by(
    f: &Fixture,
    target: LaneDeliveryTarget,
    project: &'static str,
    operation: &str,
    creator: ReminderCreator,
) -> (Arc<ReminderHost>, Reminder) {
    f.sql("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('delivery-lead',0,1,1,'runtime')");
    let writer = f.storage.handle();
    let deadline = 100 + REMINDER_MIN_DELAY_NS;
    let r = writer
        .create_reminder(
            NewReminder {
                project_id: "project".into(),
                thread_id: THREAD.into(),
                creator,
                creation_key: operation.into(),
                time: ReminderTime::Absolute(deadline),
                body: "inspect the saved result".into(),
            },
            100,
            writer.observe_reminder_archive().unwrap(),
        )
        .unwrap();
    let now = deadline + 10;
    assert_eq!(writer.promote_due_reminders_page(now, false).unwrap(), 1);
    let host = Arc::new(ReminderHost {
        thread: THREAD.into(),
        target,
        writer,
        project,
        now,
        archived: AtomicBool::new(false),
        read_unavailable: AtomicBool::new(false),
        restores: AtomicUsize::new(0),
        archive_during_wake: AtomicBool::new(false),
    });
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    (host, r)
}
fn read(host: &ReminderHost, r: &Reminder) -> Reminder {
    host.writer
        .reminder(THREAD.into(), r.id.clone())
        .unwrap()
        .unwrap()
}
fn requests(f: &Fixture) -> usize {
    f.model.requests.lock().unwrap().len()
}

#[tokio::test(start_paused = true)]
async fn scheduled_reminder_waits_for_both_stop_and_archive_release() {
    for done in [false, true] {
        let mut f = Fixture::new();
        let (run, host) = f.lead().await;
        if done {
            f.finish(run).await;
        }
        let (host, r) = due(&f, host.target.clone(), "project", "both-holds");
        let before = requests(&f);
        let dest = host
            .writer
            .lane_delivery_destination(THREAD.into())
            .unwrap();
        let epoch = host
            .writer
            .bind_lane_delivery_destination(
                THREAD.into(),
                dest.map_or(0, |d| d.epoch),
                host.target.owner(),
                LaneDestinationAction::Stop,
            )
            .unwrap();
        host.archived.store(true, Ordering::SeqCst);
        assert_eq!(
            f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
            LaneDeliveryOutcome::Stopped
        );
        assert_eq!(read(&host, &r).state, ReminderState::Pending);
        host.archived.store(false, Ordering::SeqCst);
        assert_eq!(
            f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
            LaneDeliveryOutcome::Stopped
        );
        assert_eq!(requests(&f), before);
        host.archived.store(true, Ordering::SeqCst);
        host.writer
            .bind_lane_delivery_destination(
                THREAD.into(),
                epoch,
                host.target.owner(),
                LaneDestinationAction::ExplicitUserResume,
            )
            .unwrap();
        assert_eq!(
            f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
        );
        assert_eq!(read(&host, &r).delay_reason, Some(ReminderDelay::Archived));
        assert_eq!(requests(&f), before);
        assert_eq!(host.restores.load(Ordering::SeqCst), 0);
        host.archived.store(false, Ordering::SeqCst);
        delivered(&f).await;
        if done {
            f.runtime.wait(run).await.unwrap();
        } else {
            f.phase(run, AgentRunPhase::Waiting).await;
        }
        let r = read(&host, &r);
        assert_eq!(r.state, ReminderState::Delivered);
        assert_eq!(r.delivered_at_ns.unwrap() - r.due_at_ns, 10);
        internal(&f, run);
        assert_eq!(host.restores.load(Ordering::SeqCst), usize::from(done));
    }
}

#[tokio::test(start_paused = true)]
async fn scheduled_reminder_rechecks_archive_after_selection_and_at_wake() {
    for done in [false, true] {
        let mut f = Fixture::new();
        let (run, host) = f.lead().await;
        if done {
            f.finish(run).await;
        }
        let (host, r) = due(&f, host.target.clone(), "project", "archive-race");
        let before = requests(&f);
        if done {
            host.archive_during_wake.store(true, Ordering::SeqCst);
            assert_eq!(
                f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
            );
        } else {
            let gate = Arc::new(tokio::sync::Barrier::new(2));
            let runtime = f.runtime.clone();
            let task = tokio::spawn(BEFORE_QUEUE.scope(gate.clone(), async move {
                runtime.drive_lane_deliveries(THREAD).await.unwrap()
            }));
            gate.wait().await;
            host.archived.store(true, Ordering::SeqCst);
            gate.wait().await;
            assert_eq!(
                task.await.unwrap(),
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
            );
        }
        assert_eq!(requests(&f), before);
        assert_eq!(read(&host, &r).state, ReminderState::Pending);
        assert!(
            host.writer
                .host_input_receipts(&[format!("harness-notice:reminder:{}", r.id)])
                .unwrap()
                .is_empty()
        );
        host.archived.store(false, Ordering::SeqCst);
        delivered(&f).await;
    }
}

#[tokio::test]
async fn scheduled_reminder_resumes_accepted_input_after_ack_only_when_unarchived() {
    let mut f = Fixture::new();
    let (run, old) = f.lead().await;
    f.finish(run).await;
    let (host, r) = due(&f, old.target.clone(), "project", "crash");
    let before = requests(&f);
    let (release, wait) = oneshot::channel();
    *f.model.fail_after.lock().unwrap() = Some(wait);
    f.model.fail_next.store(true, Ordering::SeqCst);
    delivered(&f).await;
    assert_eq!(read(&host, &r).state, ReminderState::Delivered);
    release.send(()).unwrap();
    f.runtime.wait(run).await.unwrap();
    assert_eq!(requests(&f), before);
    let bus = Arc::new(EventBus::new(1024));
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, host.writer.clone()).unwrap());
    *restarted.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    host.archived.store(true, Ordering::SeqCst);
    restarted.drive_pending_lane_deliveries().await.unwrap();
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(requests(&f), before);
    host.archived.store(false, Ordering::SeqCst);
    restarted.drive_pending_lane_deliveries().await.unwrap();
    restarted.wait_admission(run).await.unwrap();
    restarted.wait(run).await.unwrap();
    assert_eq!(host.restores.load(Ordering::SeqCst), 2);
    assert!(requests(&f) > before);
    let record = restarted
        .delivery_store()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    assert_eq!(messages.iter().flat_map(|m|&m.content).filter(|block| matches!(block, ContentBlock::Text { text } if text.starts_with("[Scheduled reminder:"))).count(),1);
}

#[tokio::test]
async fn a_conversation_worker_root_receives_an_agent_reminder_waiting_or_done() {
    for done in [false, true] {
        let mut f = Fixture::new();
        let authority = RunConfig {
            conversation: true,
            interactive: !done,
            keep_alive: !done,
            category: Some(config::agent_categories::CategoryId::Conversation.to_string()),
            ..Default::default()
        };
        let root = f
            .runtime
            .delegate_chat(THREAD, Role::Worker, "hello".into(), authority.clone())
            .unwrap();
        f.phase(
            root,
            if done {
                AgentRunPhase::Done
            } else {
                AgentRunPhase::Waiting
            },
        )
        .await;
        let (host, r) = due_by(
            &f,
            LaneDeliveryTarget {
                root_run_id: root,
                generation: 0,
                authority,
            },
            "project",
            "worker-root",
            ReminderCreator::Agent {
                run_id: root.to_string(),
                role: "Worker".into(),
            },
        );
        let before = requests(&f);
        delivered(&f).await;
        assert_eq!(read(&host, &r).state, ReminderState::Delivered);
        if done {
            // The wake resumes the finished root, which then waits for its next input.
            f.phase(root, AgentRunPhase::Waiting).await;
            assert!(requests(&f) > before);
        }
        let record = f
            .runtime
            .delivery_store()
            .unwrap()
            .restore_record(root)
            .unwrap()
            .unwrap();
        let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
        let received = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|block| matches!(block, ContentBlock::Text { text } if text.starts_with("[Scheduled agent reminder:")))
            .count();
        assert_eq!(received, 1, "done={done}");
        let tools = f.model.tool_names.lock().unwrap().clone();
        let (_, last) = tools
            .iter()
            .rfind(|(run, _)| *run == root.to_string())
            .unwrap();
        for tool in ["schedule_reminder", "list_reminders", "cancel_reminder"] {
            assert!(last.iter().any(|name| name == tool), "done={done} {tool}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn scheduled_reminder_only_fails_on_an_authoritative_project_or_role_mismatch() {
    for (role, project, expected) in [
        (
            Role::Orchestrator,
            "different",
            ReminderFailure::ProjectChanged,
        ),
        (Role::Worker, "project", ReminderFailure::IneligibleRootRole),
    ] {
        let mut f = Fixture::new();
        let authority = RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        };
        let root = f
            .runtime
            .delegate_chat(THREAD, role, "hello".into(), authority.clone())
            .unwrap();
        f.phase(root, AgentRunPhase::Waiting).await;
        let (host, r) = due(
            &f,
            LaneDeliveryTarget {
                root_run_id: root,
                generation: 0,
                authority,
            },
            project,
            "failure",
        );
        host.read_unavailable.store(true, Ordering::SeqCst);
        assert_eq!(
            f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::UnknownThread)
        );
        assert_eq!(read(&host, &r).state, ReminderState::Pending);
        host.read_unavailable.store(false, Ordering::SeqCst);
        assert_eq!(
            f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
        );
        let failed = read(&host, &r);
        assert_eq!(failed.state, ReminderState::Failed);
        assert_eq!(failed.failure_code, Some(expected));
        assert!(
            host.writer
                .host_input_receipts(&[format!("harness-notice:reminder:{}", r.id)])
                .unwrap()
                .is_empty()
        );
        assert!(!host.writer.has_pending_reminder(THREAD.into()).unwrap());
        assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn scheduled_reminder_progresses_after_payload_unavailable_without_pr_adoption() {
    let mut f = Fixture::new();
    let (run, old) = f.lead().await;
    let pr = notice(&f, 1, 42, PrNoticeMode::Auto);
    f.sql("UPDATE pr_notices SET payload=NULL WHERE phase='ready'");
    let (host, r) = due(&f, old.target.clone(), "project", "other-source");
    let credits = f.credits(run);
    let outcome = f.runtime.drive_lane_deliveries(THREAD).await.unwrap();
    assert_eq!(
        outcome,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::PayloadUnavailable)
    );
    assert_eq!(phase(&f, &pr), PrNoticePhase::Ready);
    assert_eq!(read(&host, &r).state, ReminderState::Delivered);
    assert_eq!(host.writer.pr_auto_fix_state(key(42)).unwrap().used, 0);
    assert_eq!(f.credits(run), credits);
    internal(&f, run);
}

#[tokio::test(start_paused = true)]
async fn scheduled_reminder_for_lane_requires_its_current_generation_and_does_not_reach_parent() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "reminder-destination").await;
    let writer = f.storage.handle();
    let thread = lane.thread_id.clone();
    let deadline = 100 + REMINDER_MIN_DELAY_NS;
    let r = writer
        .create_reminder(
            NewReminder {
                project_id: "project".into(),
                thread_id: thread.clone(),
                creator: ReminderCreator::Human,
                creation_key: "lane-reminder".into(),
                time: ReminderTime::Absolute(deadline),
                body: "lane-local work".into(),
            },
            100,
            writer.observe_reminder_archive().unwrap(),
        )
        .unwrap();
    writer.promote_due_reminders_page(deadline, false).unwrap();
    let setup = |generation| {
        Arc::new(ReminderHost {
            thread: thread.clone(),
            target: LaneDeliveryTarget {
                root_run_id: lane.root_run_id,
                generation,
                authority: RunConfig::default(),
            },
            writer: writer.clone(),
            project: "project",
            now: deadline,
            archived: AtomicBool::new(false),
            read_unavailable: AtomicBool::new(false),
            restores: AtomicUsize::new(0),
            archive_during_wake: AtomicBool::new(false),
        })
    };
    let before = requests(&f);
    let generation = writer.lane(&lane.lane_id).unwrap().unwrap().generation;
    let old_generation = generation - 1;
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(setup(old_generation));
    assert!(matches!(
        f.runtime.drive_lane_deliveries(&thread).await.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
    ));
    assert_eq!(requests(&f), before);
    assert_eq!(
        writer
            .reminder(thread.clone(), r.id.clone())
            .unwrap()
            .unwrap()
            .state,
        ReminderState::Pending
    );
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(setup(generation));
    assert_eq!(
        f.runtime.drive_lane_deliveries(&thread).await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    let r = writer.reminder(thread, r.id).unwrap().unwrap();
    assert_eq!(
        r.receiver_run_id.as_deref(),
        Some(lane.root_run_id.to_string().as_str())
    );
    assert_ne!(
        r.receiver_run_id.as_deref(),
        Some(lead.to_string().as_str())
    );
}

#[tokio::test(start_paused = true)]
async fn scheduled_reminder_does_not_bypass_busy_or_stopped_pr_delivery() {
    let mut f = Fixture::new();
    let (_, old) = f.lead().await;
    notice(&f, 1, 42, PrNoticeMode::Manual);
    let (host, r) = due(&f, old.target.clone(), "project", "pr-holds");
    let before = requests(&f);
    let claim = host
        .writer
        .claim_pr_delivery(LaneClaimRequest {
            destination_thread_id: THREAD.into(),
            expected_destination_epoch: 0,
            owner: host.target.owner(),
            token: "existing-lease".into(),
            now_ns: host.now,
            lease_until_ns: host.now + 100,
            allow_non_waking: true,
        })
        .unwrap();
    assert!(matches!(claim, LaneClaimResult::Claimed(_)));
    assert_eq!(
        f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
        LaneDeliveryOutcome::Busy
    );
    assert_eq!(read(&host, &r).state, ReminderState::Pending);
    host.writer
        .bind_lane_delivery_destination(
            THREAD.into(),
            0,
            host.target.owner(),
            LaneDestinationAction::Stop,
        )
        .unwrap();
    assert_eq!(
        f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
        LaneDeliveryOutcome::Stopped
    );
    assert_eq!(read(&host, &r).state, ReminderState::Pending);
    assert_eq!(requests(&f), before);
}

#[tokio::test(start_paused = true)]
async fn a_reminder_whose_root_descriptor_cannot_be_decoded_counts_after_its_claim() {
    let mut f = Fixture::new();
    let (run, host) = f.lead().await;
    let (_host, r) = due(&f, host.target.clone(), "project", "undecodable-root");
    let body = r#"{"unexpected":true}"#;
    f.sql(&format!(
        "UPDATE run_contexts SET config_json = '{body}', config_len = {} WHERE run_id = '{run}'",
        body.len()
    ));
    let store = f.runtime.shared.run_store.get().unwrap();
    let record = store.restore_record(run).unwrap().unwrap();
    assert!(
        serde_json::from_str::<crate::restore::RunRestoreDescriptor>(&record.config_json).is_err()
    );
    // Only the reminder is pending here, so no earlier target check could stand in for the
    // descriptor read that follows its claim.
    for _ in 0..3 {
        assert_eq!(
            f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::UnknownThread)
        );
    }
    assert!(f.runtime.lane_delivery_scan_stalled(THREAD));
    let seen = super::super::stalled::reported(&mut f, THREAD).await;
    let codes: Vec<_> = seen.iter().map(|(code, _)| code.as_str()).collect();
    assert_eq!(
        codes,
        [
            "LaneDeliveryAttemptFailed",
            "LaneDeliveryAttemptFailed",
            "LaneDeliveryAttemptFailed",
            "LaneDeliveryStalled"
        ]
    );
    assert!(
        seen[..3]
            .iter()
            .all(|(_, detail)| detail.contains("cause=descriptor_decode"))
    );
    assert_eq!(
        f.storage
            .handle()
            .reminder(THREAD.into(), r.id.clone())
            .unwrap()
            .unwrap()
            .state,
        ReminderState::Pending
    );
}

const HOUR: i64 = 3_600_000_000_000;

/// A five-occurrence hourly series registered at 100ns, promoted at `now`.
fn series_due(f: &Fixture, target: LaneDeliveryTarget, now: i64) -> (Arc<ReminderHost>, Reminder) {
    f.sql("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('delivery-lead',0,1,1,'runtime')");
    let writer = f.storage.handle();
    let r = writer
        .create_reminder_series(
            NewReminderSeries {
                project_id: "project".into(),
                thread_id: THREAD.into(),
                creator: ReminderCreator::Human,
                creation_key: "series".into(),
                body: "check the build".into(),
                pattern: ReminderPattern::parse("every 1h").unwrap(),
                timezone: None,
                host_zone: None,
                end: ReminderEnd::Count(5),
            },
            100,
            writer.observe_reminder_archive().unwrap(),
        )
        .unwrap();
    assert_eq!(r.due_at_ns, 100 + HOUR);
    assert_eq!(writer.promote_due_reminders_page(now, false).unwrap(), 1);
    let host = Arc::new(ReminderHost {
        thread: THREAD.into(),
        target,
        writer,
        project: "project",
        now,
        archived: AtomicBool::new(false),
        read_unavailable: AtomicBool::new(false),
        restores: AtomicUsize::new(0),
        archive_during_wake: AtomicBool::new(false),
    });
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    (host, r)
}

fn reminder_inputs(f: &Fixture, run: RunId) -> Vec<String> {
    let record = f
        .runtime
        .delivery_store()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } if text.starts_with("[Scheduled reminder:") => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

// Given: an hourly series whose first row was promoted, and a core that was away for 3h40m
// When: the reminder is delivered to a waiting or a finished root
// Then: one input covers the three elapsed occurrences (1st to 3rd) and says so, the series
//       moves to its 4th occurrence on the original grid, and the occurrences are not
//       delivered again
#[tokio::test(start_paused = true)]
async fn a_series_after_a_gap_is_one_input_for_every_elapsed_occurrence() {
    for done in [false, true] {
        let mut f = Fixture::new();
        let (run, lead) = f.lead().await;
        if done {
            f.finish(run).await;
        }
        let now = 100 + 3 * HOUR + 40 * 60_000_000_000;
        let (host, r) = series_due(&f, lead.target.clone(), now);
        delivered(&f).await;
        if done {
            f.runtime.wait(run).await.unwrap();
        } else {
            f.phase(run, AgentRunPhase::Waiting).await;
        }
        let first = read(&host, &r);
        assert_eq!(first.state, ReminderState::Delivered);
        let Some(ReminderSeries::Valid(row)) = &first.series else {
            panic!("a readable series")
        };
        assert_eq!(
            (row.covered_end_index, row.covered_last_due_ns),
            (Some(3), Some(100 + 3 * HOUR))
        );
        let inputs = reminder_inputs(&f, run);
        assert_eq!(inputs.len(), 1);
        let json: serde_json::Value =
            serde_json::from_str(inputs[0].split_once('\n').unwrap().1).unwrap();
        assert_eq!(json["body"], "check the build");
        assert_eq!(json["due_at_ns"], 100 + HOUR);
        assert_eq!(json["recurring"]["first_occurrence"], 1);
        assert_eq!(json["recurring"]["last_occurrence"], 3);
        assert_eq!(json["recurring"]["covered_count"], 3);
        assert_eq!(json["recurring"]["final"], false);
        assert_eq!(json["recurring"]["delivered_at_ns"], now);
        let next = host
            .writer
            .reminder(THREAD.into(), format!("{}-4", r.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            (next.state, next.due_at_ns),
            (ReminderState::Scheduled, 100 + 4 * HOUR)
        );
        assert_eq!(
            host.writer.promote_due_reminders_page(now, false).unwrap(),
            0
        );
        assert_eq!(
            f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
            LaneDeliveryOutcome::Empty
        );
        assert_eq!(reminder_inputs(&f, run).len(), 1);
        assert_eq!(host.restores.load(Ordering::SeqCst), usize::from(done));
    }
}

// Given: a poisoned series row (its rule cannot be read) due before an ordinary reminder
//        of the same thread, both promoted
// When: deliveries are driven
// Then: the poisoned row alone fails with invalid_recurrence before any receipt, creating
//       no input and no next row, and the ordinary reminder is then delivered
#[tokio::test(start_paused = true)]
async fn a_series_row_that_cannot_be_read_fails_before_receipt_and_does_not_block_the_thread() {
    let mut f = Fixture::new();
    let (run, lead) = f.lead().await;
    let (host, good) = due(&f, lead.target.clone(), "project", "ordinary");
    f.sql(&format!(
        "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,series_id,series_index,recurrence)
         VALUES('poisoned','project','{THREAD}',0,{},'poison','human','poisoned','{{}}','poisoned',1,'{{\"pattern\":\"*/3 * * * *\"}}')",
        good.due_at_ns - 1,
    ));
    assert_eq!(
        host.writer
            .promote_due_reminders_page(host.now, false)
            .unwrap(),
        1
    );
    let before = requests(&f);

    assert_eq!(
        f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
    );
    let poisoned = host
        .writer
        .reminder(THREAD.into(), "poisoned".into())
        .unwrap()
        .unwrap();
    assert_eq!(poisoned.state, ReminderState::Failed);
    assert_eq!(
        poisoned.failure_code,
        Some(ReminderFailure::InvalidRecurrence)
    );
    assert!(
        host.writer
            .host_input_receipts(&["harness-notice:reminder:poisoned".into()])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.storage
            .handle()
            .reminder(THREAD.into(), "poisoned-2".into())
            .unwrap(),
        None
    );
    assert_eq!(requests(&f), before);
    assert_eq!(read(&host, &good).state, ReminderState::Pending);

    delivered(&f).await;
    f.phase(run, AgentRunPhase::Waiting).await;
    assert_eq!(read(&host, &good).state, ReminderState::Delivered);
    assert_eq!(reminder_inputs(&f, run).len(), 1);
    assert!(!host.writer.has_pending_reminder(THREAD.into()).unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_stopped_reminder_failure_keeps_the_next_reminder_pending_until_the_user_resumes() {
    let mut f = Fixture::new();
    let (run, old) = f.lead().await;
    f.finish(run).await;
    let (_, first) = due(&f, old.target.clone(), "project", "reminder-fails");
    f.model.fail_next.store(true, Ordering::SeqCst);
    delivered(&f).await;
    assert_eq!(f.runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
    assert!(
        f.runtime.automatic_wake_failure(run).is_some(),
        "a reminder woke the root"
    );
    let (host, second) = due(&f, old.target.clone(), "project", "reminder-waits");
    assert_ne!(first.id, second.id);

    f.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    assert_eq!(f.runtime.automatic_wake_failure(run), None);
    let before = requests(&f);
    assert_eq!(
        f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
    );
    assert_eq!(read(&host, &second).state, ReminderState::Pending);
    assert_eq!(requests(&f), before);
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);

    // Don't let resume schedule a delivery that races the manual drive below.
    integration::MANUAL_SOURCES.sync_scope((), || {
        f.runtime
            .resume_chat(run, host.target.authority.clone())
            .unwrap();
    });
    f.runtime.wait(run).await.unwrap();
    delivered(&f).await;
    assert_eq!(read(&host, &second).state, ReminderState::Delivered);
}

/// [`ReminderHost`] whose wake fails with `nack` and no refusal of the run's own session.
struct FaultyWake(Arc<ReminderHost>, LaneDeliveryNack);
impl LaneDeliveryHost for FaultyWake {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        self.0.resolve(thread)
    }
    fn reminder_thread(
        &self,
        thread: &str,
        lock: bool,
    ) -> Result<ReminderThread, LaneDeliveryNack> {
        self.0.reminder_thread(thread, lock)
    }
    fn restore_root(
        &self,
        _: &AgentRuntime,
        _: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        self.0.restores.fetch_add(1, Ordering::SeqCst);
        Err(self.1)
    }
    fn now_ns(&self) -> i64 {
        self.0.now_ns()
    }
}

/// The restore suppression diagnostics published up to here: a marker bounds the read.
async fn suppressions(f: &Fixture, published: &mut event_bus::EventReceiver) -> usize {
    const MARKER: &str = "ReminderTestMarker";
    f.runtime
        .shared
        .bus
        .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "test".into(),
            severity: event_bus::DiagnosticSeverity::Info,
            code: MARKER.into(),
            detail: String::new(),
            run_id: None,
            thread_id: None,
            call_id: None,
        }));
    let mut seen = 0;
    loop {
        let EventKind::Diagnostic(diagnostic) = published.recv().await.unwrap().kind else {
            continue;
        };
        if diagnostic.code == MARKER {
            return seen;
        }
        if diagnostic.code == event_bus::event::diagnostic_codes::LANE_RESTORE_RETRY_SUPPRESSED {
            seen += 1;
        }
    }
}

// Given: a due reminder of a finished SDK root whose session is gone
// When: its delivery keeps being driven, and then the user continues the root, which is
//       either still live at the next drive or has finished again
// Then: the wake is refused as often as a lane's before it stops, with one diagnostic, the
//       reminder still pending and no restore-recovery episode; after the continuation it is
//       delivered exactly once
#[tokio::test]
async fn a_reminder_of_a_finished_sdk_root_stops_being_woken_until_the_user_continues_it() {
    MANUAL_SOURCES
        .scope((), async {
            for finished_again in [false, true] {
                let mut f = Fixture::new();
                let (root, lead) = f.lead().await;
                f.finish(root).await;
                f.model.finish.store(false, Ordering::SeqCst);
                session_gone(&f, root);
                let (host, r) = due(&f, lead.target.clone(), "project", "sdk-gone");
                f.model.admission_required.store(true, Ordering::SeqCst);
                let before = requests(&f);
                let mut published = f.runtime.event_bus().subscribe();

                for _ in 0..6 {
                    assert_eq!(
                        f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
                        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
                    );
                }

                assert_eq!(host.restores.load(Ordering::SeqCst), 3);
                assert_eq!(suppressions(&f, &mut published).await, 1);
                assert_eq!(requests(&f), before);
                assert_eq!(read(&host, &r).state, ReminderState::Pending);
                let writer = f.storage.handle();
                assert!(
                    writer
                        .active_lane_recovery(THREAD.into())
                        .unwrap()
                        .is_none()
                );

                // The user's Continue gives the root a session again (emulated: this fixture
                // cannot start an SDK one).
                f.model.sdk_runs.lock().unwrap().clear();
                f.model.admission_required.store(false, Ordering::SeqCst);
                f.runtime
                    .resume_chat(root, lead.target.authority.clone())
                    .unwrap();
                f.phase(root, AgentRunPhase::Waiting).await;
                if finished_again {
                    f.finish(root).await;
                    f.model.finish.store(false, Ordering::SeqCst);
                }

                delivered(&f).await;
                f.phase(root, AgentRunPhase::Waiting).await;
                assert_eq!(
                    f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
                    LaneDeliveryOutcome::Empty
                );
                assert_eq!(read(&host, &r).state, ReminderState::Delivered);
                assert_eq!(reminder_inputs(&f, root).len(), 1);
                assert_eq!(
                    host.restores.load(Ordering::SeqCst),
                    3 + usize::from(finished_again)
                );
            }
        })
        .await;
}

// Given: a reminder whose wakes stopped, and a saved run of its root that changed and is
//        still refused
// When: its delivery is driven again
// Then: the changed run is woken again, under a fresh limit
#[tokio::test]
async fn a_changed_root_snapshot_releases_the_reminder_for_a_fresh_limit() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (root, lead) = f.lead().await;
            f.finish(root).await;
            f.model.finish.store(false, Ordering::SeqCst);
            session_gone(&f, root);
            let (host, r) = due(&f, lead.target.clone(), "project", "changed");
            for _ in 0..4 {
                f.runtime.drive_lane_deliveries(THREAD).await.unwrap();
            }
            assert_eq!(host.restores.load(Ordering::SeqCst), 3);

            let store = f.runtime.shared.run_store.get().unwrap();
            let mut record = store.restore_record(root).unwrap().unwrap();
            let mut messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
            messages.push(messages.last().unwrap().clone());
            record.messages_json = serde_json::to_string(&messages).unwrap();
            f.storage.handle().upsert_run_context(&record).unwrap();
            for _ in 0..4 {
                f.runtime.drive_lane_deliveries(THREAD).await.unwrap();
            }

            assert_eq!(host.restores.load(Ordering::SeqCst), 6);
            assert_eq!(read(&host, &r).state, ReminderState::Pending);
        })
        .await;
}

// Given: a due reminder of a finished root whose wake fails without a refusal of its session
// When: its delivery is driven more often than the restore limit, then the fault clears
// Then: every drive wakes again, nothing is suppressed, and the reminder is delivered
#[tokio::test]
async fn a_transient_wake_fault_keeps_the_reminder_pending_and_retried() {
    MANUAL_SOURCES
        .scope((), async {
            for nack in [
                LaneDeliveryNack::RestoreFailed,
                LaneDeliveryNack::StorageFailed,
            ] {
                let mut f = Fixture::new();
                let (root, lead) = f.lead().await;
                f.finish(root).await;
                f.model.finish.store(false, Ordering::SeqCst);
                let (host, r) = due(&f, lead.target.clone(), "project", "fault");
                *f.runtime.shared.lanes.delivery.host.lock().unwrap() =
                    Some(Arc::new(FaultyWake(host.clone(), nack)));
                let mut published = f.runtime.event_bus().subscribe();

                for _ in 0..5 {
                    assert_eq!(
                        f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
                        LaneDeliveryOutcome::Nacked(nack)
                    );
                }

                assert_eq!(host.restores.load(Ordering::SeqCst), 5);
                assert_eq!(suppressions(&f, &mut published).await, 0);
                assert_eq!(read(&host, &r).state, ReminderState::Pending);
                *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
                delivered(&f).await;
                assert_eq!(read(&host, &r).state, ReminderState::Delivered);
            }
        })
        .await;
}

// Given: a lane root that finished on the SDK backend with its session gone, whose
//        reminder's wakes stopped
// When: its lead's input arrives
// Then: the root is woken for that input as it is without the reminder
#[tokio::test]
async fn a_stopped_reminder_does_not_hold_back_a_lead_input_of_the_same_lane_root() {
    MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "reminder-then-input").await;
            let root = lane.root_run_id;
            f.finish(root).await;
            f.model.finish.store(false, Ordering::SeqCst);
            session_gone(&f, root);
            let writer = f.storage.handle();
            let thread = lane.thread_id.clone();
            let deadline = 100 + REMINDER_MIN_DELAY_NS;
            writer
                .create_reminder(
                    NewReminder {
                        project_id: "project".into(),
                        thread_id: thread.clone(),
                        creator: ReminderCreator::Human,
                        creation_key: "lane-reminder".into(),
                        time: ReminderTime::Absolute(deadline),
                        body: "lane-local work".into(),
                    },
                    100,
                    writer.observe_reminder_archive().unwrap(),
                )
                .unwrap();
            writer.promote_due_reminders_page(deadline, false).unwrap();
            let host = Arc::new(ReminderHost {
                thread: thread.clone(),
                target: LaneDeliveryTarget {
                    root_run_id: root,
                    generation: writer.lane(&lane.lane_id).unwrap().unwrap().generation,
                    authority: RunConfig::default(),
                },
                writer: writer.clone(),
                project: "project",
                now: deadline,
                archived: AtomicBool::new(false),
                read_unavailable: AtomicBool::new(false),
                restores: AtomicUsize::new(0),
                archive_during_wake: AtomicBool::new(false),
            });
            *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
            for _ in 0..4 {
                f.runtime.drive_lane_deliveries(&thread).await.unwrap();
            }
            assert_eq!(host.restores.load(Ordering::SeqCst), 3);

            super::super::setup_required::queue_delivery(&f, lead, &lane, "again");
            f.runtime.drive_lane_deliveries(&thread).await.unwrap();

            assert_eq!(host.restores.load(Ordering::SeqCst), 4);
        })
        .await;
}
