//! What decides a wake of a finished SDK lane root by its lead's input: which notices qualify,
//! whether they are still current, when the root waits for another explicit input, what its
//! lead is told, and the check of a received reminder that rides on such a wake.
use super::super::finished_wake::{LeadInput, explicit_wait_holds, lead_input_current};
use super::setup_required::{authority, queue_delivery};
use super::*;
use crate::escalation_review::support::SingleStorageQuestion as _;
use crate::lane_instructions::{LaneInstructionAction, LaneInstructionRequest};
use crate::lane_management::*;
use crate::sdk_finished::{LANE_CLOSED, LANE_STALE};
use event_bus::AnswerOrigin;
use providers::provider::claude_agent_sdk::AcceptedInput;
use storage::lane_delivery::{
    LaneGroupAction, LaneGroupMutation, LaneNotification, LaneQuestionForwarding,
};

fn host_origin() -> AnswerOrigin {
    AnswerOrigin::Host {
        channel: Default::default(),
    }
}

pub(super) fn lead_origin(lead: RunId) -> AnswerOrigin {
    AnswerOrigin::LaneLead {
        run_id: lead.to_string(),
        thread_id: "delivery-lead".into(),
    }
}

/// A question of `owner` in `lane`, bound to the lane's lead as `binding` says.
pub(super) fn ask(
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

pub(super) fn decide(
    f: &Fixture,
    lane: &crate::lanes::LaneOpened,
    nonce: &str,
    action: LaneGroupAction,
) {
    f.storage
        .handle()
        .mutate_lane_question_group(LaneGroupMutation {
            lane_id: lane.lane_id.clone(),
            group_id: event_bus::UserQuestion::group_id_for(nonce),
            lead_thread_id: "delivery-lead".into(),
            expected_management_revision: record(f, lane).management_revision,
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

fn record(f: &Fixture, lane: &crate::lanes::LaneOpened) -> storage::lanes::LaneRecord {
    f.storage.handle().lane(&lane.lane_id).unwrap().unwrap()
}

/// A person changes the lane's policy, which raises its management revision.
pub(super) fn change_policy(f: &Fixture, lane: &crate::lanes::LaneOpened) {
    let revision = record(f, lane).management_revision;
    f.runtime
        .set_lane_policy(
            LaneManagementContext::User(LaneHumanContext),
            LaneManagementRequest {
                operation_id: format!("policy-{}-{revision}", lane.lane_id),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: revision,
                action: LaneManagementAction::SetPolicy {
                    policy: ManagedLanePolicy::Summary,
                },
            },
        )
        .unwrap();
}

/// The lane's revision moves on while what is queued stays queued, as an earlier build left it.
fn leave_behind(f: &Fixture, lane: &crate::lanes::LaneOpened) {
    f.writer_sql(&format!(
        "UPDATE lanes SET management_revision=management_revision+1 WHERE lane_id='{}'",
        lane.lane_id
    ));
}

/// [`leave_behind`], with `notice` restamped to the lane's new revision as that build did.
fn leave_restamped(f: &Fixture, lane: &crate::lanes::LaneOpened, notice: &LaneNotification) {
    leave_behind(f, lane);
    let revision = record(f, lane).management_revision;
    f.writer_sql(&format!(
        "UPDATE lane_notifications SET management_revision={revision},payload=json_set(payload,'$.management_revision',{revision}) WHERE notification_id='{}'",
        notice.notification_id
    ));
}

fn detach(f: &Fixture, lane: &crate::lanes::LaneOpened) {
    f.runtime
        .detach_lane(
            LaneManagementContext::User(LaneHumanContext),
            LaneManagementRequest {
                operation_id: format!("detach-{}", lane.lane_id),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: record(f, lane).management_revision,
                action: LaneManagementAction::Detach,
            },
        )
        .unwrap();
}

fn close(f: &Fixture, lane: &crate::lanes::LaneOpened) {
    let listed = f
        .storage
        .handle()
        .lane_list(storage::lanes::LaneListRequest {
            lead_thread_id: "delivery-lead".into(),
            policy: None,
            cursor: None,
            limit: 20,
            include_closed: true,
        })
        .unwrap()
        .items
        .into_iter()
        .find(|item| item.lane_id == lane.lane_id)
        .unwrap();
    f.runtime
        .close_lane_from_host(
            LaneHumanContext,
            crate::lane_close::HumanLaneCloseRequest {
                lane_id: lane.lane_id.clone(),
                ready_seq: None,
                expected_management_revision: listed.management_revision,
                expected_request_revision: listed.request_revision,
                discard: true,
                note: "done with it".into(),
                surface: "test".into(),
                client_id: None,
            },
        )
        .unwrap();
}

/// `notice` as the lane's thread holds it now (a management change restamps it).
fn reread(
    f: &Fixture,
    lane: &crate::lanes::LaneOpened,
    notice: &LaneNotification,
) -> LaneNotification {
    notices(f, lane)
        .into_iter()
        .find(|current| current.notification_id == notice.notification_id)
        .unwrap()
}

fn verdict(
    f: &Fixture,
    lane: &crate::lanes::LaneOpened,
    claim: &[&LaneNotification],
) -> LaneWakeTarget {
    f.runtime.lane_wake_verdict(lane.root_run_id, claim)
}

fn eligible(notice: &LaneNotification) -> LaneWakeTarget {
    LaneWakeTarget::Eligible(notice.notification_id.clone())
}

const STALE: LaneWakeTarget = LaneWakeTarget::Ineligible(LANE_STALE);

/// The lead's instruction to the lane: its pending notice.
fn supplement(
    f: &Fixture,
    lead: RunId,
    lane: &crate::lanes::LaneOpened,
    key: &str,
) -> LaneNotification {
    added(f, lane, || {
        queue_delivery(f, lead, lane, &format!("{}-{key}", lane.lane_id));
    })
}

/// A question of the lane root that its lead answered: the answer's notice and question ID.
fn answered_by_lead(
    f: &Fixture,
    lead: RunId,
    lane: &crate::lanes::LaneOpened,
    nonce: &str,
) -> (LaneNotification, String) {
    let mut id = String::new();
    let notice = added(f, lane, || {
        let owner = lane.root_run_id.to_string();
        id = ask(f, lane, nonce, &owner, LaneDeliveryBinding::Bound);
        decide(
            f,
            lane,
            nonce,
            LaneGroupAction::Answer {
                answers: vec![(id.clone(), "scope A".into())],
                origin: lead_origin(lead),
            },
        );
    });
    (notice, id)
}

/// A question of the lane root that its lead hands to the user.
fn hand_over(f: &Fixture, lane: &crate::lanes::LaneOpened, nonce: &str) -> String {
    let owner = lane.root_run_id.to_string();
    let id = ask(f, lane, nonce, &owner, LaneDeliveryBinding::Bound);
    decide(f, lane, nonce, LaneGroupAction::RouteToUser { note: None });
    id
}

fn user_answers(f: &Fixture, lane: &crate::lanes::LaneOpened, id: &str) -> LaneNotification {
    added(f, lane, || {
        f.storage
            .handle()
            .answer_user_question(id, "scope B", &host_origin())
            .unwrap();
    })
}

// Given: a lane record, managed or detached, and the records of each kind of lead input
// When: the lead, the management revision or the forwarding operation differ
// Then: only an input of the current lead under the current revision is current
#[tokio::test]
async fn a_lead_input_is_current_only_for_the_lanes_lead_and_revision() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "current").await;
    let mut managed = record(&f, &lane);
    managed.lead_thread_id = Some("lead".into());
    managed.management_revision = 3;
    let mut detached = managed.clone();
    detached.policy = event_bus::LanePolicy::Detached;
    let mut unled = managed.clone();
    unled.lead_thread_id = None;

    let instruction = |thread: &str, revision| LeadInput::Instruction {
        lead_thread_id: thread.into(),
        management_revision: revision,
    };
    let answer = |thread: &str, revision| LeadInput::LeadAnswer {
        thread_id: thread.into(),
        management_revision: revision,
    };
    let forwarded = |thread: &str, revision, before| LeadInput::Forwarded {
        forwarding: Some(LaneQuestionForwarding {
            lead_thread_id: thread.into(),
            management_revision: revision,
            routing_revision_before: before,
        }),
        routing_revision: 3,
    };
    for current in [
        instruction("lead", 3),
        answer("lead", Some(3)),
        forwarded("lead", 3, 1),
    ] {
        assert!(lead_input_current(&current, &managed), "{current:?}");
        assert!(!lead_input_current(&current, &detached), "{current:?}");
        assert!(!lead_input_current(&current, &unled), "{current:?}");
    }
    for stale in [
        instruction("old", 3),
        instruction("lead", 2),
        answer("old", Some(3)),
        answer("lead", Some(2)),
        answer("lead", None),
        forwarded("old", 3, 1),
        forwarded("lead", 2, 1),
        forwarded("lead", 3, 2),
        forwarded("lead", 3, u64::MAX),
        LeadInput::Forwarded {
            forwarding: None,
            routing_revision: 3,
        },
    ] {
        assert!(!lead_input_current(&stale, &managed), "{stale:?}");
    }
}

// Given: lead inputs given before a management change, and others given after it
// When: each is judged as a wake of the finished root
// Then: a restamped notice does not make an earlier input current; a later one wakes
#[tokio::test]
async fn a_management_change_makes_the_earlier_lead_inputs_stale() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;

    let instructed = f.lane(lead, "instructed").await;
    let before = supplement(&f, lead, &instructed, "before");
    assert_eq!(verdict(&f, &instructed, &[&before]), eligible(&before));
    leave_restamped(&f, &instructed, &before);
    let restamped = reread(&f, &instructed, &before);
    assert_eq!(
        restamped.management_revision,
        record(&f, &instructed).management_revision
    );
    assert_eq!(verdict(&f, &instructed, &[&restamped]), STALE);

    let answered = f.lane(lead, "answered").await;
    let (old_answer, _) = answered_by_lead(&f, lead, &answered, "oldanswer");
    let early = hand_over(&f, &answered, "early");
    assert_eq!(
        verdict(&f, &answered, &[&old_answer]),
        eligible(&old_answer)
    );
    change_policy(&f, &answered);
    let old_answer = reread(&f, &answered, &old_answer);
    assert_eq!(verdict(&f, &answered, &[&old_answer]), STALE);
    // Handed over before the change and answered by the user after it.
    let early = user_answers(&f, &answered, &early);
    assert_eq!(verdict(&f, &answered, &[&early]), STALE);

    let (new_answer, _) = answered_by_lead(&f, lead, &answered, "newanswer");
    assert_eq!(
        verdict(&f, &answered, &[&new_answer]),
        eligible(&new_answer)
    );
    let late = hand_over(&f, &answered, "late");
    let late = user_answers(&f, &answered, &late);
    assert_eq!(verdict(&f, &answered, &[&late]), eligible(&late));
    // One earlier input refuses the whole batch.
    assert_eq!(verdict(&f, &answered, &[&new_answer, &old_answer]), STALE);
    let after = supplement(&f, lead, &answered, "after");
    assert_eq!(verdict(&f, &answered, &[&old_answer, &after]), STALE);
    assert_eq!(verdict(&f, &answered, &[&after, &late]), eligible(&after));
}

// Given: a current answer in the claim and an instruction of an earlier revision still queued
// When: the claim is judged
// Then: it is refused until that instruction is no longer queued, which a policy change sees to
#[tokio::test]
async fn a_stale_queued_instruction_outside_the_claim_refuses_a_current_input() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "queued").await;
    let old = supplement(&f, lead, &lane, "old");
    leave_behind(&f, &lane);
    let (answer, _) = answered_by_lead(&f, lead, &lane, "current");
    assert_eq!(verdict(&f, &lane, &[&answer]), STALE);

    // Withdrawn: it does not stand in the way any more.
    f.writer_sql(&format!(
        "UPDATE lane_notifications SET state='obsolete' WHERE notification_id='{}'",
        old.notification_id
    ));
    assert_eq!(verdict(&f, &lane, &[&answer]), eligible(&answer));

    let changed = f.lane(lead, "changed").await;
    let leftover = supplement(&f, lead, &changed, "old");
    leave_behind(&f, &changed);
    change_policy(&f, &changed);
    assert!(
        !notices(&f, &changed)
            .iter()
            .any(|notice| notice.notification_id == leftover.notification_id)
    );
    let (answer, _) = answered_by_lead(&f, lead, &changed, "afterchange");
    assert_eq!(verdict(&f, &changed, &[&answer]), eligible(&answer));
}

/// The lane's thread claims what it may be delivered and gives it back; the claimed IDs.
fn claim_and_release(f: &Fixture, lane: &crate::lanes::LaneOpened) -> Vec<String> {
    let store = f.storage.handle();
    let owner = LaneDeliveryTarget {
        root_run_id: lane.root_run_id,
        generation: 1,
        authority: authority(),
    }
    .owner();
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
            owner,
            token: format!("claim-{}", lane.lane_id),
            now_ns: 100,
            lease_until_ns: i64::MAX,
            allow_non_waking: false,
        })
        .unwrap()
    else {
        panic!("the queued instruction is claimed");
    };
    let claimed = claim
        .notifications
        .iter()
        .map(|notice| notice.notification_id.clone())
        .collect();
    store
        .nack_lane_delivery(claim, LaneDeliveryNack::BindingConflict, 101)
        .unwrap();
    claimed
}

// Given: lanes whose oldest instruction was accepted before a policy change, one of them then
//        unreadable, with a current instruction behind it
// When: the lane's thread claims and releases, and the later instruction is judged as a wake
// Then: the unreadable one is withdrawn and no longer refuses it; the restamped one still does
#[tokio::test]
async fn a_withdrawn_oldest_instruction_no_longer_refuses_the_next_input() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;

    let damaged = f.lane(lead, "withdrawn-oldest").await;
    let first = supplement(&f, lead, &damaged, "first");
    leave_behind(&f, &damaged);
    let second = supplement(&f, lead, &damaged, "second");
    f.writer_sql(&format!(
        "UPDATE lane_notifications SET payload='not json' WHERE notification_id='{}'",
        first.notification_id
    ));
    assert_eq!(verdict(&f, &damaged, &[&second]), STALE);
    assert_eq!(
        claim_and_release(&f, &damaged),
        [second.notification_id.as_str()]
    );
    assert_eq!(verdict(&f, &damaged, &[&second]), eligible(&second));

    let restamped = f.lane(lead, "restamped-oldest").await;
    let first = supplement(&f, lead, &restamped, "first");
    leave_restamped(&f, &restamped, &first);
    let second = supplement(&f, lead, &restamped, "second");
    assert_eq!(
        claim_and_release(&f, &restamped),
        [first.notification_id.as_str()]
    );
    assert_eq!(verdict(&f, &restamped, &[&second]), STALE);
}

/// Points the notice at a deleted thread, so the tombstone fence forbids updating its row.
fn fence(f: &Fixture, notice: &LaneNotification, thread: &str) {
    f.writer_sql(&format!(
        "UPDATE lane_notifications SET destination_thread_id='{thread}' WHERE notification_id='{}';
         INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('{thread}','{thread}',50);",
        notice.notification_id
    ));
}

// Given: lanes whose oldest instruction the tombstone fence keeps, once of an earlier revision
//        and once of the current one, with a current instruction behind it
// When: the later instruction is judged as a wake of the finished root
// Then: the fenced one still counts: only the current one lets the wake through
#[tokio::test]
async fn a_fenced_oldest_instruction_still_refuses_the_wake_unless_it_is_current() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;

    let stale = f.lane(lead, "fenced-stale").await;
    let first = supplement(&f, lead, &stale, "first");
    fence(&f, &first, "thread-x");
    change_policy(&f, &stale);
    let second = supplement(&f, lead, &stale, "second");
    assert_eq!(verdict(&f, &stale, &[&second]), STALE);

    let current = f.lane(lead, "fenced-current").await;
    let first = supplement(&f, lead, &current, "first");
    let second = supplement(&f, lead, &current, "second");
    fence(&f, &first, "thread-y");
    assert_eq!(verdict(&f, &current, &[&second]), eligible(&second));
}

// Given: a claim with and without a lead input, of a lane that is closed or detached
// When: it is judged
// Then: only a lead input is refused; the others are no candidate as before
#[tokio::test]
async fn a_closed_or_detached_lane_refuses_a_lead_input_and_only_a_lead_input() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let closed = f.lane(lead, "closed").await;
    let instruction = supplement(&f, lead, &closed, "one");
    let child = "run-01k6z3x2q4w8e9r0t1y2u3i4o5";
    let childs = added(&f, &closed, || {
        let id = ask(&f, &closed, "childs", child, LaneDeliveryBinding::Bound);
        decide(
            &f,
            &closed,
            "childs",
            LaneGroupAction::Answer {
                answers: vec![(id, "for the child".into())],
                origin: lead_origin(lead),
            },
        );
    });
    let unrouted = added(&f, &closed, || {
        let owner = closed.root_run_id.to_string();
        let id = ask(
            &f,
            &closed,
            "unrouted",
            &owner,
            LaneDeliveryBinding::Unbound,
        );
        f.storage
            .handle()
            .answer_user_question(&id, "scope C", &host_origin())
            .unwrap();
    });
    let mut nudge = instruction.clone();
    nudge.kind = LaneNotificationKind::Nudge {
        episode_id: "episode".into(),
    };
    close(&f, &closed);
    assert_eq!(
        verdict(&f, &closed, &[&instruction]),
        LaneWakeTarget::Ineligible(LANE_CLOSED)
    );
    assert_eq!(
        verdict(&f, &closed, &[&nudge, &childs, &unrouted]),
        LaneWakeTarget::NoCandidate
    );

    let detached = f.lane(lead, "detached").await;
    let instruction = supplement(&f, lead, &detached, "one");
    detach(&f, &detached);
    // Still queued and restamped, as a detach of an earlier build left it.
    let revision = record(&f, &detached).management_revision;
    f.writer_sql(&format!(
        "UPDATE lane_notifications SET state='pending',management_revision={revision},payload=json_set(payload,'$.management_revision',{revision}) WHERE notification_id='{}'",
        instruction.notification_id
    ));
    let instruction = reread(&f, &detached, &instruction);
    assert_eq!(verdict(&f, &detached, &[&instruction]), STALE);
}

// Given: records of lead inputs that cannot be decoded, are missing, or name another question
// When: each is judged, alone and beside a current instruction
// Then: all of them refuse the wake; another root's claim is judged as before
#[tokio::test]
async fn evidence_that_cannot_be_read_or_matched_refuses_the_wake() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "evidence").await;
    let other = f.lane(lead, "bystander").await;
    let bystander = supplement(&f, lead, &other, "one");
    let current = supplement(&f, lead, &lane, "one");
    let refused = |notice: &LaneNotification| {
        assert_eq!(verdict(&f, &lane, &[notice]), STALE, "{notice:?}");
        assert_eq!(verdict(&f, &lane, &[&current, notice]), STALE, "{notice:?}");
        assert_eq!(verdict(&f, &other, &[&bystander]), eligible(&bystander));
    };
    let question = |id: &str| f.runtime.user_question(id);

    // A question stored before groups existed does not decode.
    let (legacy, id) = answered_by_lead(&f, lead, &lane, "legacy");
    assert_eq!(verdict(&f, &lane, &[&legacy]), eligible(&legacy));
    f.sql(&format!(
        "UPDATE user_questions SET payload=json_remove(payload,'$.group_id') WHERE id='{id}'"
    ));
    assert!(matches!(question(&id), Ok(None)));
    refused(&legacy);

    // An answer with no recorded origin.
    let (unsourced, id) = answered_by_lead(&f, lead, &lane, "unsourced");
    f.sql(&format!(
        "UPDATE user_questions SET payload=json_remove(payload,'$.answer_origin') WHERE id='{id}'"
    ));
    assert!(question(&id).unwrap().unwrap().answer_origin.is_none());
    refused(&unsourced);

    // The row of one question carries the ID of another whose answer is current.
    let (renamed, id) = answered_by_lead(&f, lead, &lane, "renamed");
    let (_, named) = answered_by_lead(&f, lead, &lane, "named");
    assert_eq!(verdict(&f, &lane, &[&renamed]), eligible(&renamed));
    f.sql(&format!(
        "UPDATE user_questions SET payload=json_set(payload,'$.id','{named}') WHERE id='{id}'"
    ));
    assert_eq!(question(&id).unwrap().unwrap().id, named);
    refused(&renamed);

    let id = hand_over(&f, &lane, "undecodable");
    let undecodable = user_answers(&f, &lane, &id);
    f.sql(&format!(
        "UPDATE lane_question_routes SET payload='not json' WHERE question_id='{id}'"
    ));
    refused(&undecodable);

    // Handed over and answered, then the route is gone: nothing shows it was not handed over.
    let id = hand_over(&f, &lane, "routegone");
    let gone = user_answers(&f, &lane, &id);
    assert_eq!(verdict(&f, &lane, &[&gone]), eligible(&gone));
    f.sql(&format!(
        "DELETE FROM lane_question_routes WHERE question_id='{id}'"
    ));
    assert!(matches!(
        f.storage.handle().lane_question_routing(id.clone()),
        Ok(None)
    ));
    refused(&gone);

    let id = hand_over(&f, &lane, "misnamed");
    let misnamed = user_answers(&f, &lane, &id);
    assert_eq!(verdict(&f, &lane, &[&misnamed]), eligible(&misnamed));
    f.sql(&format!(
        "UPDATE lane_question_routes SET payload=json_set(payload,'$.question_id','another') WHERE question_id='{id}'"
    ));
    refused(&misnamed);

    let mut missing = current.clone();
    missing.kind = LaneNotificationKind::Instruction {
        instruction_seq: 999,
    };
    assert_eq!(verdict(&f, &lane, &[&missing]), STALE);
    assert_eq!(verdict(&f, &lane, &[&current, &missing]), STALE);

    assert_eq!(verdict(&f, &lane, &[&current]), eligible(&current));
}
