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
    f.sql("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('delivery-lead',0,1,1,'runtime')");
    let writer = f.storage.handle();
    let deadline = 100 + REMINDER_MIN_DELAY_NS;
    let r = writer
        .create_reminder(
            NewReminder {
                project_id: "project".into(),
                thread_id: THREAD.into(),
                creator: ReminderCreator::Human,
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
