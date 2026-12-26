//! What decides a wake of a finished SDK lane root by its lead's input: which notices qualify,
//! when the root waits for another explicit input, what its lead is told, and the check of a
//! received reminder that rides on such a wake.
use super::super::finished_wake::explicit_wait_holds;
use super::setup_required::{authority, queue_delivery};
use super::*;
use crate::escalation_review::support::SingleStorageQuestion as _;
use crate::lane_instructions::{LaneInstructionAction, LaneInstructionRequest};
use event_bus::AnswerOrigin;
use providers::provider::claude_agent_sdk::AcceptedInput;
use storage::lane_delivery::{LaneGroupAction, LaneGroupMutation, LaneNotification};

fn host_origin() -> AnswerOrigin {
    AnswerOrigin::Host {
        channel: Default::default(),
    }
}

fn lead_origin(lead: RunId) -> AnswerOrigin {
    AnswerOrigin::LaneLead {
        run_id: lead.to_string(),
        thread_id: "delivery-lead".into(),
    }
}

/// A question of `owner` in `lane`, bound to the lane's lead as `binding` says.
fn ask(
    f: &Fixture,
    lane: &crate::lanes::LaneOpened,
    nonce: &str,
    owner: &str,
    binding: LaneDeliveryBinding,
) -> String {
    let question = event_bus::UserQuestion::new_single(
        nonce,
        owner,
        &lane.root_run_id.to_string(),
        "lane",
        "which scope?",
        vec![],
        true,
    );
    let id = question.id.clone();
    f.storage
        .handle()
        .create_lane_question(
            lane.lane_id.clone(),
            question,
            event_bus::lane::QuestionRequester {
                run_id: owner.into(),
                root_run_id: lane.root_run_id.to_string(),
                thread_id: lane.thread_id.clone(),
            },
            binding,
            100,
        )
        .unwrap();
    id
}

fn decide(f: &Fixture, lane: &crate::lanes::LaneOpened, nonce: &str, action: LaneGroupAction) {
    f.storage
        .handle()
        .mutate_lane_question_group(LaneGroupMutation {
            lane_id: lane.lane_id.clone(),
            group_id: event_bus::UserQuestion::group_id_for(nonce),
            lead_thread_id: "delivery-lead".into(),
            expected_management_revision: 1,
            expected_routing_revision: 1,
            operation_id: format!("decide-{nonce}"),
            action,
            at_ns: 100,
        })
        .unwrap();
}

/// The notices of the lane's thread.
fn notices(f: &Fixture, lane: &crate::lanes::LaneOpened) -> Vec<LaneNotification> {
    f.storage
        .handle()
        .lane_inbox(lane.thread_id.clone(), String::new())
        .unwrap()
}

/// The one notice `change` adds to the lane's thread.
fn added(f: &Fixture, lane: &crate::lanes::LaneOpened, change: impl FnOnce()) -> LaneNotification {
    let before: Vec<String> = notices(f, lane)
        .into_iter()
        .map(|notice| notice.notification_id)
        .collect();
    change();
    let mut new: Vec<LaneNotification> = notices(f, lane)
        .into_iter()
        .filter(|notice| !before.contains(&notice.notification_id))
        .collect();
    assert_eq!(new.len(), 1, "one notice");
    new.remove(0)
}

// Given: a lane root with instructions of its lead and answered questions of every kind
// When: each notice is judged as a wake of the finished root
// Then: a supplement, a brief revision, its own question answered by its lead and its own
//       question the lead handed to the user qualify; nothing else does
#[tokio::test]
async fn only_an_input_of_the_lead_wakes_a_finished_lane_root() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "wakes").await;
    let other = f.lane(lead, "another").await;
    let root = lane.root_run_id;
    let owner = root.to_string();
    let qualifies = |notice: &LaneNotification| f.runtime.lane_wake_input_qualifies(notice, root);

    let supplement = added(&f, &lane, || queue_delivery(&f, lead, &lane, "more"));
    assert!(qualifies(&supplement));

    let revision = added(&f, &lane, || {
        let record = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
        f.runtime
            .send_lane_instruction(
                lead,
                LaneInstructionRequest {
                    operation_id: "revise".into(),
                    lane_id: lane.lane_id.clone(),
                    expected_management_revision: record.management_revision,
                    expected_brief_revision: record.brief_revision,
                    action: LaneInstructionAction::ReviseBrief {
                        brief: event_bus::LaneBrief {
                            verification_requirements: Default::default(),
                            objective: "revised".into(),
                            inputs: vec![],
                            deliverables: vec!["artifact".into()],
                            acceptance_criteria: vec!["review".into()],
                            constraints: vec![],
                            workspace: Default::default(),
                            report_policy: event_bus::LanePolicy::Attached,
                        },
                    },
                },
            )
            .unwrap();
    });
    assert!(qualifies(&revision));

    let by_lead = added(&f, &lane, || {
        let id = ask(&f, &lane, "bylead", &owner, LaneDeliveryBinding::Bound);
        decide(
            &f,
            &lane,
            "bylead",
            LaneGroupAction::Answer {
                answers: vec![(id, "scope A".into())],
                origin: lead_origin(lead),
            },
        );
    });
    assert!(qualifies(&by_lead));

    let handed_over = added(&f, &lane, || {
        let id = ask(&f, &lane, "handed", &owner, LaneDeliveryBinding::Bound);
        decide(
            &f,
            &lane,
            "handed",
            LaneGroupAction::RouteToUser { note: None },
        );
        f.storage
            .handle()
            .answer_user_question(&id, "scope B", &host_origin())
            .unwrap();
    });
    assert!(qualifies(&handed_over));

    // Answered by the user without the lead having handed it over.
    let mut unbound = String::new();
    let unrouted = added(&f, &lane, || {
        unbound = ask(&f, &lane, "unbound", &owner, LaneDeliveryBinding::Unbound);
        f.storage
            .handle()
            .answer_user_question(&unbound, "scope C", &host_origin())
            .unwrap();
    });
    let saved = f.runtime.user_question(&unbound).unwrap().unwrap();
    assert!(saved.answer.is_some());
    assert!(matches!(
        saved.answer_origin,
        Some(AnswerOrigin::Host { .. })
    ));
    assert!(
        !f.storage
            .handle()
            .lane_question_routing(unbound)
            .unwrap()
            .unwrap()
            .routed_by_lead
    );
    assert!(!qualifies(&unrouted));

    let child = "run-01k6z3x2q4w8e9r0t1y2u3i4o5";
    let childs = added(&f, &lane, || {
        let id = ask(&f, &lane, "childs", child, LaneDeliveryBinding::Bound);
        decide(
            &f,
            &lane,
            "childs",
            LaneGroupAction::Answer {
                answers: vec![(id, "for the child".into())],
                origin: lead_origin(lead),
            },
        );
    });
    assert!(!qualifies(&childs));

    let waiting = ask(&f, &lane, "open", &owner, LaneDeliveryBinding::Bound);
    let mut unanswered = by_lead.clone();
    let LaneNotificationKind::Answer {
        ref mut question_id,
        ..
    } = unanswered.kind
    else {
        panic!("an answer notice: {unanswered:?}");
    };
    *question_id = waiting;
    assert!(!qualifies(&unanswered));

    let mut nudge = supplement.clone();
    nudge.kind = LaneNotificationKind::Nudge {
        episode_id: "episode".into(),
    };
    assert!(!qualifies(&nudge));
    let mut unrecorded = supplement.clone();
    unrecorded.notification_id = "ln-not-the-instructions".into();
    assert!(!qualifies(&unrecorded));
    let mut elsewhere = supplement.clone();
    elsewhere.lane_id = other.lane_id.clone();
    assert!(!qualifies(&elsewhere));
    assert!(
        !f.runtime
            .lane_wake_input_qualifies(&supplement, other.root_run_id)
    );
}

// Given: the saved facts of a root that waits for an explicit input
// When: any one of them is missing or names another run, thread or state
// Then: the root does not count as waiting
#[test]
fn the_explicit_wait_needs_every_one_of_its_conditions() {
    let held = AcceptedInput {
        prompt_id: "lane-notification:n1".into(),
        position: 1,
        // A reservation: its digest is not asked about.
        text_digest: String::new(),
    };
    let receipt = storage::HostInputReceipt {
        provenance: storage::HostInputProvenance::LaneNotification {
            notification_id: "n1".into(),
            destination_thread_id: "lane".into(),
        },
        prompt_id: held.prompt_id.clone(),
        run_id: "run".into(),
        root_run_id: "run".into(),
        text: String::new(),
        status: storage::HostInputStatus::Delivered,
        reason: None,
        accepted_at_ns: 1,
        status_at_ns: 1,
        evidence_id: None,
    };
    let holds = |phase: &str, presented: bool, held: Option<&AcceptedInput>, receipt| {
        explicit_wait_holds(phase, presented, held, &[receipt], "run", "lane")
    };
    for phase in ["Done", "Error"] {
        assert!(holds(phase, true, Some(&held), receipt.clone()), "{phase}");
    }
    for phase in ["Checkpoint", "Stopped"] {
        assert!(!holds(phase, true, Some(&held), receipt.clone()), "{phase}");
    }
    assert!(!holds("Done", false, Some(&held), receipt.clone()));
    assert!(!holds("Done", true, None, receipt.clone()));
    let users = AcceptedInput {
        prompt_id: "prompt".into(),
        ..held.clone()
    };
    assert!(!holds("Done", true, Some(&users), receipt.clone()));
    assert!(!explicit_wait_holds(
        "Done",
        true,
        Some(&held),
        &[],
        "run",
        "lane"
    ));
    let other_run = storage::HostInputReceipt {
        run_id: "other".into(),
        ..receipt.clone()
    };
    assert!(!holds("Done", true, Some(&held), other_run));
    let undelivered = storage::HostInputReceipt {
        status: storage::HostInputStatus::Accepted,
        ..receipt.clone()
    };
    assert!(!holds("Done", true, Some(&held), undelivered));
    for provenance in [
        storage::HostInputProvenance::User,
        storage::HostInputProvenance::LaneNotification {
            notification_id: "n1".into(),
            destination_thread_id: "another".into(),
        },
        storage::HostInputProvenance::LaneNotification {
            notification_id: "n2".into(),
            destination_thread_id: "lane".into(),
        },
    ] {
        let receipt = storage::HostInputReceipt {
            provenance,
            ..receipt.clone()
        };
        assert!(!holds("Done", true, Some(&held), receipt));
    }
}

// Given: a lane root
// When: its failure is recorded with a fixed reason
// Then: the report's summary is that reason and the run, as the store keeps it
#[tokio::test]
async fn a_fixed_reason_is_stored_with_the_run_it_is_about() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "fixed-reason").await;
    let root = lane.root_run_id;

    f.runtime
        .record_lane_harness_failure(
            root,
            "once",
            "runtime_failed",
            false,
            Some("Why, and next."),
            None,
        )
        .unwrap();

    let report = f
        .storage
        .handle()
        .lane_reports(&lane.lane_id, 0, 50)
        .unwrap()
        .reports
        .pop()
        .unwrap();
    assert_eq!(report.summary, format!("Why, and next. (run {root})"));
    assert_eq!(report.status, LaneStatus::Failed);
}

struct ProjectHost {
    target: LaneDeliveryTarget,
    archived: AtomicBool,
    writer: storage::StorageHandle,
}

impl LaneDeliveryHost for ProjectHost {
    fn resolve(&self, _: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        Ok(self.target.clone())
    }
    fn restore_root(
        &self,
        _: &AgentRuntime,
        _: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        unreachable!("the checks restore nothing")
    }
    fn reminder_thread(&self, _: &str, _: bool) -> Result<ReminderThread, LaneDeliveryNack> {
        Ok(ReminderThread {
            project_id: "project".into(),
            archived: self.archived.load(Ordering::SeqCst),
            owner: self.target.owner(),
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
}

// Given: a lane claim of a finished root whose wake also carries a received reminder
// When: the wake is validated, with the reminder's project proved, moved or archived
// Then: the claim alone is not enough: the reminder has to pass the same checks a recovery
//       of it asks for
#[tokio::test]
async fn a_lane_claim_carrying_a_received_reminder_checks_both() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "reminded").await;
    let root = lane.root_run_id;
    queue_delivery(&f, lead, &lane, "with-reminder");
    f.finish(root).await;
    f.model.finish.store(false, Ordering::SeqCst);
    let store = f.storage.handle();
    let host = Arc::new(ProjectHost {
        target: LaneDeliveryTarget {
            root_run_id: root,
            generation: 1,
            authority: authority(),
        },
        archived: AtomicBool::new(false),
        writer: store.clone(),
    });
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    let owner = host.target.owner();
    let epoch = store
        .bind_lane_delivery_destination(
            lane.thread_id.clone(),
            store
                .lane_delivery_destination(lane.thread_id.clone())
                .unwrap()
                .map_or(0, |destination| destination.epoch),
            owner.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let LaneClaimResult::Claimed(claim) = store
        .claim_lane_deliveries(LaneClaimRequest {
            destination_thread_id: lane.thread_id.clone(),
            expected_destination_epoch: epoch,
            owner: owner.clone(),
            token: "claim".into(),
            now_ns: host.now_ns(),
            lease_until_ns: i64::MAX,
            allow_non_waking: false,
        })
        .unwrap()
    else {
        panic!("the queued input is claimed");
    };
    let (result, _keep) = oneshot::channel();
    f.runtime
        .shared
        .lanes
        .delivery
        .pending
        .lock()
        .unwrap()
        .insert(
            root,
            PendingDelivery {
                claim: DeliveryClaim::Lane(claim),
                result,
            },
        );
    let validate = |project: Option<&str>| {
        let _scope = enter_lane_wake(LaneWakeScope {
            thread: lane.thread_id.clone(),
            owner: owner.clone(),
            reminder: false,
            received_reminder_project: project.map(str::to_owned),
            refusal: None,
        });
        f.runtime
            .validate_pending_lane_wake(root)
            .map(|authority| authority.map(|authority| authority.project_id))
    };

    assert_eq!(validate(None), Ok(None));
    assert_eq!(validate(Some("project")), Ok(Some("project".into())));
    assert_eq!(
        validate(Some("moved")),
        Err(LaneDeliveryNack::BindingConflict)
    );

    let mut reminder = store
        .create_reminder(
            storage::reminders::NewReminder {
                project_id: "project".into(),
                thread_id: lane.thread_id.clone(),
                creator: storage::reminders::ReminderCreator::Human,
                creation_key: "note".into(),
                time: storage::reminders::ReminderTime::Absolute(3_600_000_000_000),
                body: "note".into(),
            },
            1,
            store.observe_reminder_archive().unwrap(),
        )
        .unwrap();
    reminder.receiver_run_id = Some(root.to_string());
    let checked = |reminder: &storage::reminders::Reminder| {
        f.runtime
            .check_received_reminder(
                host.as_ref(),
                &lane.thread_id,
                &host.target,
                Some(reminder.clone()),
            )
            .map(|reminder| reminder.map(|reminder| reminder.project_id))
    };
    assert_eq!(checked(&reminder), Ok(Some("project".into())));
    let mut others = reminder.clone();
    others.receiver_run_id = Some("another".into());
    assert_eq!(checked(&others), Ok(None));
    let mut moved = reminder.clone();
    moved.project_id = "elsewhere".into();
    assert_eq!(checked(&moved), Err(LaneDeliveryNack::BindingConflict));

    host.archived.store(true, Ordering::SeqCst);
    assert_eq!(checked(&reminder), Err(LaneDeliveryNack::Stopped));
    assert_eq!(validate(Some("project")), Err(LaneDeliveryNack::Stopped));
}

// Given: the diagnostic of a refused claim that is not counted
// When: it is read
// Then: it fits the 256 bytes a preview shows
#[test]
fn the_explicit_wait_diagnostic_fits_a_preview() {
    assert!(super::super::finished_wake::LANE_AWAITS_INPUT.len() <= 256);
}
