//! Delivery of Discord work candidates to a lead (ADR 0049 §7; DC-1, DC-15 to DC-18), against the
//! runtime's own lane-delivery fixture: a real runtime, a scripted model and a stand-in for the
//! host. Discord is a stand-in too: it answers when the test lets it, and nothing here sleeps.
use super::*;
use crate::discord_candidates::{
    CandidateDeliveryOutcome, CandidateHold, CandidateRecheck, candidate_source,
};
use crate::discord_tools::{DiscordCaller, DiscordToolAnswer, DiscordToolSink};
use storage::discord_candidate::*;
use tokio::sync::Notify;

const LEAD_THREAD: &str = "delivery-lead";
const INTAKE_THREAD: &str = "discord-intake";
const INTAKE_RUN: &str = "run-4242";

/// What Discord says about a candidate, and when.
struct Discord {
    verdict: Mutex<CandidateRecheck>,
    asked: Mutex<Vec<String>>,
    entered: Notify,
    gate: Mutex<Option<Arc<Notify>>>,
}

impl Discord {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            verdict: Mutex::new(CandidateRecheck::Eligible),
            asked: Mutex::default(),
            entered: Notify::new(),
            gate: Mutex::default(),
        })
    }
    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl DiscordToolSink for Discord {
    async fn read(&self, _: &DiscordCaller, _: Option<String>, _: Option<u8>) -> DiscordToolAnswer {
        DiscordToolAnswer::Unavailable
    }
    async fn reply(&self, _: &DiscordCaller, _: String, _: String) -> DiscordToolAnswer {
        DiscordToolAnswer::Unavailable
    }
    async fn recheck_candidate(&self, candidate_id: &str) -> CandidateRecheck {
        self.asked.lock().unwrap().push(candidate_id.to_owned());
        self.entered.notify_one();
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        *self.verdict.lock().unwrap()
    }
}

struct Lab {
    f: Fixture,
    lead: RunId,
    host: Arc<Host>,
    archived: Arc<AtomicBool>,
    archive_on_restore: Arc<AtomicBool>,
    discord: Arc<Discord>,
    project: String,
    calls: AtomicUsize,
}

impl Lab {
    async fn new() -> Self {
        let mut f = Fixture::new();
        let project = f._dir.path().to_string_lossy().into_owned();
        let authority = RunConfig {
            interactive: true,
            keep_alive: true,
            conversation: true,
            project_root: Some(f._dir.path().to_path_buf()),
            ..Default::default()
        };
        let lead = f
            .runtime
            .delegate_chat(
                LEAD_THREAD,
                Role::Orchestrator,
                "coordinate".into(),
                authority.clone(),
            )
            .unwrap();
        f.phase(lead, AgentRunPhase::Waiting).await;
        let host = Arc::new(Host {
            target: LaneDeliveryTarget {
                root_run_id: lead,
                generation: 1,
                authority,
            },
            now: AtomicI64::new(100),
            restores: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            deny: Mutex::new(None),
        });
        let archived = Arc::new(AtomicBool::new(false));
        let archive_on_restore = Arc::new(AtomicBool::new(false));
        *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(Arc::new(ReminderLabHost {
            inner: host.clone(),
            writer: f.storage.handle(),
            archived: archived.clone(),
            archive_on_restore: archive_on_restore.clone(),
        }));
        let discord = Discord::new();
        f.runtime.declare_discord_tools(discord.clone());
        let lab = Self {
            f,
            lead,
            host,
            archived,
            archive_on_restore,
            discord,
            project,
            calls: AtomicUsize::new(0),
        };
        lab.choose(Some(LEAD_THREAD));
        lab
    }

    fn handle(&self) -> storage::StorageHandle {
        self.f.storage.handle()
    }

    fn intake(&self) -> DiscordCandidateIntake {
        DiscordCandidateIntake {
            project_key: self.project.clone(),
            intake_thread: INTAKE_THREAD.into(),
        }
    }

    fn choose(&self, lead: Option<&str>) {
        self.handle()
            .set_discord_candidate_route(self.intake(), lead.map(String::from))
            .unwrap();
    }

    fn propose(&self, n: u128, message: &str) -> String {
        self.propose_on(n, message, "200")
    }

    fn propose_on(&self, n: u128, message: &str, channel: &str) -> String {
        let proposal = DiscordCandidateProposal {
            intake: self.intake(),
            candidate_id: format!("dcand-{n:032x}"),
            intake_run_id: INTAKE_RUN.into(),
            post: DiscordCandidatePost {
                guild_id: "100".into(),
                channel_id: channel.into(),
                thread_id: None,
                message_id: message.into(),
                author_id: "5".into(),
                generation: 1,
                policy: 1,
                subscription: 0,
            },
            source: DiscordCandidateSource {
                call_id: format!("call-{message}"),
                result_ordinal: 3,
                result_block: 1,
                element: 2,
                match_ref: format!("ref-opaque-{n}"),
            },
        };
        match self
            .handle()
            .enqueue_discord_candidate(proposal, 1)
            .unwrap()
        {
            DiscordCandidateEnqueue::Queued { candidate_id } => candidate_id,
            other => panic!("expected a queued candidate, got {other:?}"),
        }
    }

    fn state(&self, id: &str) -> DiscordCandidateState {
        self.handle()
            .discord_candidate(id.into())
            .unwrap()
            .unwrap()
            .state
    }

    async fn drive(&self) -> CandidateDeliveryOutcome {
        self.f
            .runtime
            .drive_discord_candidates(LEAD_THREAD)
            .await
            .unwrap()
    }

    fn presented(&self) -> u64 {
        self.handle()
            .discord_candidate_budget(self.project.clone())
            .unwrap()
            .presented
    }

    fn count(&self, sql: &str) -> i64 {
        rusqlite::Connection::open(&self.f.config.db_path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn candidate_receipts(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='discord_candidate' AND text='' AND evidence_id IS NULL")
    }

    fn user_receipts(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='user'")
    }

    /// The text of every user message the lead's model saw last.
    fn last_request(&self) -> String {
        let requests = self.f.model.requests.lock().unwrap();
        serde_json::to_string(requests.last().expect("a request")).unwrap()
    }
}

use CandidateDeliveryOutcome::{Delivered, Empty, Held};

// Given: a lead waiting for input and a waiting candidate that Discord still shows
// When: the candidate is delivered
// Then: the lead takes it once at its safe boundary without a wake, as a bodiless notice that is
//       neither the owner's input nor a lane notice, and its receipt, state and snapshot agree
#[tokio::test]
async fn a_waiting_lead_takes_the_candidate_once_as_outside_activity() {
    let lab = Lab::new().await;
    let owner_inputs = lab.user_receipts();
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.state(&id), DiscordCandidateState::Delivered);
    assert_eq!(
        lab.host.restores.load(Ordering::SeqCst),
        0,
        "no wake of a live lead"
    );
    assert_eq!(lab.candidate_receipts(), 1);
    assert_eq!(
        lab.user_receipts(),
        owner_inputs,
        "the owner's own receipts did not move"
    );
    assert_eq!(lab.f.receipts(), 0, "not a lane notification");
    assert_eq!(lab.presented(), 1);
    let seen = lab.last_request();
    assert!(
        seen.contains("Discord candidate: outside activity")
            && seen.contains("not the owner's request"),
        "{seen}"
    );
    assert!(
        seen.contains(&id)
            && seen.contains(&format!("{INTAKE_RUN}#3.1"))
            && seen.contains("ref-opaque-1")
    );
    assert!(
        !seen.contains("901"),
        "no Discord ID of the message is in the notice: {seen}"
    );
    // The receipt of the lead is what lets it record later.
    assert!(
        lab.handle()
            .discord_candidate_received_by(lab.lead.to_string())
            .unwrap()
    );
    // Nothing is offered twice.
    assert_eq!(lab.drive().await, Empty);
    assert_eq!(lab.candidate_receipts(), 1);
}

// Given: a delivered candidate in the lead's saved history
// When: the saved provenance is read, and then lost
// Then: the message is outside activity (never native text, never the owner's), shown to a reader
//       as such; a history that took a candidate and lost its provenance is not shown, while one
//       that never took one stays readable
#[tokio::test]
async fn the_candidate_keeps_its_identity_and_a_lost_provenance_closes_only_that_history() {
    let mut lab = Lab::new().await;
    let lane = lab.f.lane(lab.lead, "plain-history").await;
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Delivered);
    let store = lab.f.runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(lab.lead).unwrap().unwrap();
    let origins: Vec<_> = bundle
        .provenance
        .as_ref()
        .unwrap()
        .map
        .messages
        .iter()
        .flat_map(|m| m.blocks.iter().map(|b| (m.raw_index, b.origin.clone())))
        .collect();
    let positions: Vec<usize> = origins
        .iter()
        .filter(|(_, o)| {
            matches!(o, storage::thread_index::BlockOrigin::DiscordCandidate { candidate_id } if *candidate_id == id)
        })
        .map(|(index, _)| *index)
        .collect();
    assert_eq!(positions.len(), 1, "{origins:?}");
    let shown = store
        .notice_messages(&lab.lead.to_string(), &bundle.record.messages_json, None)
        .unwrap();
    assert_eq!(shown.into_keys().collect::<Vec<_>>(), positions);

    let plain = store.restore_bundle(lane.root_run_id).unwrap().unwrap();
    lab.f
        .sql("PRAGMA foreign_keys=OFF; DELETE FROM run_context_provenance;");
    assert!(
        store
            .notice_messages(&lab.lead.to_string(), &bundle.record.messages_json, None)
            .is_err(),
        "the lead's history is not shown without the identity of its messages"
    );
    assert!(
        store
            .notice_messages(
                &lane.root_run_id.to_string(),
                &plain.record.messages_json,
                None
            )
            .unwrap()
            .is_empty(),
        "a history that never took a candidate stays readable as it was"
    );
}

// Given: a lead that finished in this core after the owner used it
// When: a candidate is delivered
// Then: it is woken once on the automatic path and takes the candidate; the wake is no input of the
//       owner's
#[tokio::test]
async fn a_finished_lead_the_owner_used_in_this_core_is_woken_once() {
    let lab = Lab::new().await;
    // Its first Send, the start of the chat, is the owner using it: nothing else is called.
    assert_eq!(
        lab.f
            .runtime
            .shared
            .lanes
            .delivery
            .candidates
            .touched_root(LEAD_THREAD),
        Some(lab.lead)
    );
    lab.f.finish(lab.lead).await;
    let owner_inputs = lab.user_receipts();
    lab.f.model.finish.store(false, Ordering::SeqCst);
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(lab.state(&id), DiscordCandidateState::Delivered);
    assert_eq!(lab.candidate_receipts(), 1);
    assert_eq!(lab.user_receipts(), owner_inputs);
    assert!(lab.last_request().contains(&id));
    assert_eq!(lab.drive().await, Empty);
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 1);
}

impl Lab {
    /// A finished lead, with `prepare` run on it, and a waiting candidate: delivering it must wake
    /// nothing, ask Discord nothing, take no room and leave the candidate waiting.
    async fn held_case(reason: CandidateHold, prepare: impl FnOnce(&Self)) {
        let lab = Self::new().await;
        lab.f.finish(lab.lead).await;
        lab.f.model.finish.store(false, Ordering::SeqCst);
        lab.f
            .runtime
            .shared
            .lanes
            .delivery
            .candidates
            .forget_touched();
        prepare(&lab);
        let id = lab.propose(1, "901");
        assert_eq!(lab.drive().await, Held(reason));
        assert_eq!(lab.discord.asked(), 0);
        assert_eq!(lab.host.restores.load(Ordering::SeqCst), 0);
        assert_eq!(lab.presented(), 0);
        assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
        assert_eq!(lab.candidate_receipts(), 0);
        assert_eq!(
            lab.f.runtime.inspect_agent(lab.lead).unwrap().phase,
            AgentRunPhase::Done
        );
    }
}

// Given: a finished lead nobody used in this core, as after a restart
// When: a candidate is delivered
// Then: the lead is not woken until the owner types into it or resumes it
#[tokio::test]
async fn a_finished_lead_nobody_used_in_this_core_keeps_the_candidate() {
    Lab::held_case(CandidateHold::WaitsForOwner, |_| {}).await;
}

// Given: a finished lead whose saved history has no provenance that tells the runtime's messages
//        from outside text, though the owner used it
// When: a candidate is delivered
// Then: it is not an eligible destination: nothing is woken or asked, and the history stays readable
#[tokio::test]
async fn a_lead_whose_history_cannot_be_verified_is_not_woken() {
    Lab::held_case(CandidateHold::Unverified, |lab| {
        lab.f.runtime.candidate_owner_acted(LEAD_THREAD, lab.lead);
        lab.f
            .sql("PRAGMA foreign_keys=OFF; DELETE FROM run_context_provenance;");
    })
    .await;
}

// Given: a finished lead the owner used and then stopped
// When: a candidate is delivered
// Then: the Stop is not lifted and nothing is woken
#[tokio::test]
async fn a_stopped_lead_is_not_woken_for_a_candidate() {
    let lab = Lab::new().await;
    lab.f.finish(lab.lead).await;
    lab.f.model.finish.store(false, Ordering::SeqCst);
    lab.f
        .runtime
        .stop(lab.lead, crate::StopScope::SelfOnly)
        .unwrap();
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Held(CandidateHold::WaitsForOwner));
    assert!(lab.f.runtime.operator_stopped(lab.lead));
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(lab.discord.asked(), 0);
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
}

// Given: a lane whose thread the route names as the lead, and a candidate of an intake of another
//        project for a real lead
// When: each is delivered
// Then: neither is a conversation root of the intake's project: nothing is asked, woken or taken
#[tokio::test]
async fn a_lane_or_another_projects_root_is_not_a_lead() {
    let mut lab = Lab::new().await;
    let lane = lab.f.lane(lab.lead, "candidate-lane").await;
    lab.choose(Some(&lane.thread_id));
    lab.propose(1, "901");
    let outcome = lab
        .f
        .runtime
        .drive_discord_candidates(&lane.thread_id)
        .await
        .unwrap();
    assert_eq!(outcome, Held(CandidateHold::WaitsForOwner));
    lab.choose(None);

    let elsewhere = DiscordCandidateIntake {
        project_key: "/another/project".into(),
        intake_thread: "other-intake".into(),
    };
    lab.handle()
        .set_discord_candidate_route(elsewhere.clone(), Some(LEAD_THREAD.into()))
        .unwrap();
    let proposal = DiscordCandidateProposal {
        intake: elsewhere,
        candidate_id: format!("dcand-{:032x}", 9),
        intake_run_id: "run-other".into(),
        post: DiscordCandidatePost {
            guild_id: "100".into(),
            channel_id: "200".into(),
            thread_id: None,
            message_id: "950".into(),
            author_id: "5".into(),
            generation: 1,
            policy: 1,
            subscription: 0,
        },
        source: DiscordCandidateSource {
            call_id: "call".into(),
            result_ordinal: 1,
            result_block: 0,
            element: 0,
            match_ref: "r".into(),
        },
    };
    lab.handle().enqueue_discord_candidate(proposal, 1).unwrap();
    assert_eq!(lab.drive().await, Held(CandidateHold::WaitsForOwner));
    assert_eq!(lab.discord.asked(), 0);
    assert_eq!(lab.presented(), 0);
    assert_eq!(lab.candidate_receipts(), 0);
}

// Given: Discord that says the message must not be shown, and Discord that cannot say
// When: the candidate is delivered
// Then: the first retires it and takes no room; the second leaves it waiting; neither wakes the lead
#[tokio::test]
async fn a_gone_message_is_retired_and_an_undecided_one_waits_without_a_room() {
    let lab = Lab::new().await;
    let id = lab.propose(1, "901");
    *lab.discord.verdict.lock().unwrap() = CandidateRecheck::Undecided;
    assert_eq!(lab.drive().await, Held(CandidateHold::Undecided));
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
    *lab.discord.verdict.lock().unwrap() = CandidateRecheck::Gone;
    // The host retires what it calls gone; the stand-in does it as the host does.
    assert_eq!(lab.drive().await, Held(CandidateHold::Retired));
    lab.handle().retire_discord_candidate(id.clone()).unwrap();
    assert_eq!(lab.drive().await, Empty);
    assert_eq!(lab.presented(), 0);
    assert_eq!(lab.candidate_receipts(), 0);
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 0);
}

// Given: Discord that does not answer
// When: a candidate is delivered, and meanwhile a lane notice for the same lead is
// Then: nothing of the destination is held while Discord is asked (no flight, no pending slot, no
//       stop gate, no writer transaction): the lane is delivered, the ledger answers and writes,
//       and the candidate is delivered after Discord answers (C-3)
#[tokio::test]
async fn a_silent_discord_holds_nothing_the_lanes_of_the_same_lead_need() {
    let mut lab = Lab::new().await;
    let lane = lab.f.lane(lab.lead, "silent-discord").await;
    let id = lab.propose(1, "901");
    let gate = Arc::new(Notify::new());
    *lab.discord.gate.lock().unwrap() = Some(gate.clone());
    let runtime = lab.f.runtime.clone();
    let delivery = tokio::spawn(async move { runtime.drive_discord_candidates(LEAD_THREAD).await });
    lab.discord.entered.notified().await;

    let delivery_state = &lab.f.runtime.shared.lanes.delivery;
    assert!(!delivery_state.flying.lock().unwrap().contains(LEAD_THREAD));
    assert!(delivery_state.candidates.pending().is_empty());
    assert!(lab.f.runtime.stop_restore_gate(lab.lead).try_lock().is_ok());
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
    assert_eq!(
        lab.presented(),
        0,
        "no room is taken before Discord answers"
    );
    // The writer takes a transaction meanwhile.
    lab.handle()
        .set_discord_candidate_route(
            DiscordCandidateIntake {
                project_key: lab.project.clone(),
                intake_thread: "unrelated-intake".into(),
            },
            Some("unrelated-lead".into()),
        )
        .unwrap();
    // A lane notice for the same lead is delivered while Discord is silent.
    lab.f.report(&lane, Some(1), LaneStatus::Ready);
    assert!(
        matches!(lab.f.drive().await, LaneDeliveryOutcome::Delivered { .. }),
        "the lane must not wait for Discord"
    );
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);

    gate.notify_one();
    assert_eq!(delivery.await.unwrap().unwrap(), Delivered);
    assert_eq!(lab.state(&id), DiscordCandidateState::Delivered);
    assert_eq!(lab.f.receipts(), 1, "the lane notice has its own receipt");
    assert_eq!(lab.candidate_receipts(), 1);
}

// Given: five candidates shown to the lead without the owner acting
// When: a sixth waits, and then the owner acts on the lead
// Then: the sixth is held without asking Discord or waking anything until the owner's input or an
//       explicit resume of the lead; no other source's budget or receipt moved
#[tokio::test]
async fn five_unattended_presentations_then_only_the_owner_lifts_the_room() {
    let lab = Lab::new().await;
    for n in 1..=5 {
        lab.propose(n, &format!("90{n}"));
        assert_eq!(lab.drive().await, Delivered, "{n}");
    }
    assert_eq!(lab.presented(), 5);
    let sixth = lab.propose(6, "906");
    let asked = lab.discord.asked();
    assert_eq!(lab.drive().await, Held(CandidateHold::UnattendedLimit));
    assert_eq!(lab.discord.asked(), asked);
    assert_eq!(lab.state(&sixth), DiscordCandidateState::Queued);
    // Neither the notices' budget nor a lane's moved for any of it.
    assert_eq!(
        lab.count("SELECT COUNT(*) FROM discord_intake_attention"),
        0
    );
    assert_eq!(lab.f.receipts(), 0);
    lab.f.runtime.candidate_owner_acted(LEAD_THREAD, lab.lead);
    assert_eq!(lab.presented(), 0);
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.state(&sixth), DiscordCandidateState::Delivered);
}

// Given: a reservation another core left behind, and one that is this core's
// When: the orphans are settled and the periodic look runs
// Then: the dead core's room comes back and its candidate waits for the owner; this core's stays
#[tokio::test]
async fn a_reservation_left_by_another_core_waits_for_the_owner() {
    let lab = Lab::new().await;
    let id = lab.propose(1, "901");
    let claim = DiscordCandidateClaim {
        project_key: lab.project.clone(),
        lead_thread: LEAD_THREAD.into(),
        core_epoch: "dead-core".into(),
    };
    assert!(matches!(
        lab.handle()
            .reserve_discord_candidate(claim)
            .unwrap()
            .result,
        DiscordCandidateReserve::Reserved(_)
    ));
    assert_eq!(lab.presented(), 1);
    lab.f.runtime.settle_orphaned_discord_candidates();
    assert_eq!(lab.presented(), 0);
    assert_eq!(lab.drive().await, Empty, "held until the owner acts");
    lab.f.runtime.candidate_owner_acted(LEAD_THREAD, lab.lead);
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.state(&id), DiscordCandidateState::Delivered);
}

// Given: a user input recorded for the lead and an explicit resume
// When: each is recorded
// Then: both mark the root as used in this core and start the lead's room again; an unrelated
//       thread's input does not touch the lead
#[tokio::test]
async fn only_input_and_explicit_resume_count_as_the_owner_using_the_lead() {
    let lab = Lab::new().await;
    lab.propose(1, "901");
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.presented(), 1);
    lab.f
        .runtime
        .record_lane_user_intervention(lab.lead, "prompt-1")
        .unwrap();
    assert_eq!(lab.presented(), 0);
    assert_eq!(
        lab.f
            .runtime
            .shared
            .lanes
            .delivery
            .candidates
            .touched_root(LEAD_THREAD),
        Some(lab.lead)
    );
    lab.propose(2, "902");
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.presented(), 1);
    // The button that resumes the lane notices of the lead is not the owner using the lead.
    lab.f
        .runtime
        .resume_lane_deliveries(LEAD_THREAD, lab.lead)
        .unwrap();
    assert_eq!(lab.presented(), 1, "a lane resume does not lift the room");
    // The explicit resume of the lead's chat is.
    lab.f
        .runtime
        .explicitly_resume_lane_delivery(lab.lead)
        .unwrap();
    assert_eq!(lab.presented(), 0);
}

fn read_result(call: &str, body: &str) -> Vec<Message> {
    vec![
        Message {
            role: providers::Role::System,
            content: vec![ContentBlock::Text { text: "sys".into() }],
        },
        Message {
            role: providers::Role::User,
            content: vec![ContentBlock::Text {
                text: "start".into(),
            }],
        },
        Message {
            role: providers::Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: call.into(),
                name: "discord_read".into(),
                input: serde_json::json!({}),
            }],
        },
        Message {
            role: providers::Role::User,
            content: vec![
                ContentBlock::Text { text: "x".into() },
                ContentBlock::ToolResult {
                    tool_call_id: call.into(),
                    content: vec![providers::ToolResultContent::Text { text: body.into() }],
                    is_error: false,
                },
            ],
        },
    ]
}

// Given: histories in which a reference appears in different places
// When: the source of a proposal is looked for
// Then: only an element of `messages` of a successful discord_read result counts; the position
//       skips the System message; a reference inside a message's text, in an error, in another
//       tool's result, or in a result nothing asked for is none
#[test]
fn a_candidate_source_is_an_element_of_a_read_the_intake_made() {
    let body = serde_json::json!({"content_type":"data_not_instructions","messages":[
        {"text":"hi","message_ref":"ref-a"},{"text":"ref-b is here","message_ref":"ref-c"}],"next_cursor":null})
    .to_string();
    let history = read_result("call-1", &body);
    let found = candidate_source(&history, "ref-c").unwrap();
    assert_eq!(
        (
            found.call_id.as_str(),
            found.result_ordinal,
            found.result_block,
            found.element
        ),
        ("call-1", 2, 1, 1)
    );
    assert_eq!(candidate_source(&history, "ref-a").unwrap().element, 0);
    assert!(
        candidate_source(&history, "ref-b").is_none(),
        "only in a text"
    );
    assert!(candidate_source(&history, "").is_none());
    assert!(candidate_source(&history, "ref-zzz").is_none());

    let mut failed = history.clone();
    if let ContentBlock::ToolResult { is_error, .. } = &mut failed[3].content[1] {
        *is_error = true;
    }
    assert!(candidate_source(&failed, "ref-a").is_none());

    let mut other_tool = history.clone();
    if let ContentBlock::ToolUse { name, .. } = &mut other_tool[2].content[0] {
        *name = "shell".into();
    }
    assert!(candidate_source(&other_tool, "ref-a").is_none());

    let mut unasked = history;
    unasked.remove(2);
    assert!(candidate_source(&unasked, "ref-a").is_none());

    let overview = read_result(
        "call-2",
        &serde_json::json!({"messages":[],"note":"ref-a","next_cursor":"ref-a"}).to_string(),
    );
    assert!(candidate_source(&overview, "ref-a").is_none());
}

/// A host that also answers for the reminders of the lead (as the reminder tests' host does).
pub(super) struct ReminderLabHost {
    pub(super) inner: Arc<Host>,
    pub(super) writer: storage::StorageHandle,
    pub(super) archived: Arc<AtomicBool>,
    pub(super) archive_on_restore: Arc<AtomicBool>,
}
impl LaneDeliveryHost for ReminderLabHost {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        self.inner.resolve(thread)
    }
    fn reminder_thread(&self, thread: &str, _: bool) -> Result<ReminderThread, LaneDeliveryNack> {
        if thread != LEAD_THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(ReminderThread {
            project_id: "project".into(),
            archived: self.archived.load(Ordering::SeqCst),
            owner: self.inner.target.owner(),
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        if self.archive_on_restore.swap(false, Ordering::SeqCst) {
            self.archived.store(true, Ordering::SeqCst);
        }
        self.inner.restore_root(runtime, target)
    }
    fn now_ns(&self) -> i64 {
        self.inner.now_ns()
    }
}

// Given: Discord that does not answer for a candidate of a lead
// When: a reminder of the same lead is due meanwhile
// Then: the reminder is delivered at once, and the candidate after Discord answers; neither used
//       the other's receipt or budget (C-3)
#[tokio::test]
async fn a_silent_discord_does_not_hold_a_reminder_of_the_same_lead() {
    use storage::reminders::*;
    let lab = Lab::new().await;
    let id = lab.propose(1, "901");
    let gate = Arc::new(Notify::new());
    *lab.discord.gate.lock().unwrap() = Some(gate.clone());
    let runtime = lab.f.runtime.clone();
    let delivery = tokio::spawn(async move { runtime.drive_discord_candidates(LEAD_THREAD).await });
    lab.discord.entered.notified().await;

    lab.f.sql("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('delivery-lead',0,1,1,'runtime')");
    let writer = lab.handle();
    let deadline = 100 + REMINDER_MIN_DELAY_NS;
    writer
        .create_reminder(
            NewReminder {
                project_id: "project".into(),
                thread_id: LEAD_THREAD.into(),
                creator: ReminderCreator::Human,
                creation_key: "silent".into(),
                time: ReminderTime::Absolute(deadline),
                body: "inspect the saved result".into(),
            },
            100,
            writer.observe_reminder_archive().unwrap(),
        )
        .unwrap();
    lab.host.now.store(deadline + 10, Ordering::SeqCst);
    assert_eq!(
        writer
            .promote_due_reminders_page(deadline + 10, false)
            .unwrap(),
        1
    );
    assert_eq!(
        lab.f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 },
        "the reminder must not wait for Discord"
    );
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
    assert_eq!(lab.presented(), 0);

    gate.notify_one();
    assert_eq!(delivery.await.unwrap().unwrap(), Delivered);
    assert_eq!(lab.state(&id), DiscordCandidateState::Delivered);
    assert_eq!(lab.candidate_receipts(), 1);
}

impl Lab {
    /// A restart of the core, as far as the owner's use of the lead is concerned.
    fn restart_core(&self) {
        self.f
            .runtime
            .shared
            .lanes
            .delivery
            .candidates
            .forget_touched();
    }
}

// Given: a lead that is live (waiting) after a core restart, which something else (a reminder, a
//        lane) may have woken, and which the owner has not used in this core
// When: a candidate is delivered, and then the owner types into the lead
// Then: it is held with nothing asked, reserved, woken or told to a `wait`; after the owner's input
//       it is taken once (U-3 (c) holds for a live lead as for a finished one)
#[tokio::test]
async fn a_live_lead_the_owner_has_not_used_in_this_core_keeps_the_candidate() {
    let lab = Lab::new().await;
    lab.restart_core();
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Held(CandidateHold::WaitsForOwner));
    assert_eq!(lab.discord.asked(), 0);
    assert_eq!(lab.presented(), 0);
    assert!(
        lab.f
            .runtime
            .shared
            .lanes
            .delivery
            .candidates
            .pending_ids(lab.lead)
            .is_empty()
    );
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
    assert_eq!(lab.candidate_receipts(), 0);
    lab.f
        .runtime
        .record_lane_user_intervention(lab.lead, "prompt-after-restart")
        .unwrap();
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.state(&id), DiscordCandidateState::Delivered);
}

// Given: a lead the host's own record shows archived (the runtime's memory says nothing of it)
// When: a candidate is delivered to it, live or finished
// Then: it is held as archived before Discord is asked, a room is taken or anything is woken
#[tokio::test]
async fn an_archived_lead_is_neither_reserved_for_nor_woken() {
    let lab = Lab::new().await;
    lab.archived.store(true, Ordering::SeqCst);
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Held(CandidateHold::Archived));
    lab.f.finish(lab.lead).await;
    lab.f.model.finish.store(false, Ordering::SeqCst);
    assert_eq!(lab.drive().await, Held(CandidateHold::Archived));
    assert_eq!(lab.discord.asked(), 0);
    assert_eq!(lab.presented(), 0);
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
    assert_eq!(lab.candidate_receipts(), 0);
    // Unarchived by the owner, it is the same lead again.
    lab.archived.store(false, Ordering::SeqCst);
    assert_eq!(lab.drive().await, Delivered);
}

// Given: a finished lead the owner used, archived by the owner while it is being woken for a candidate
// When: the loop reaches the point of taking the candidate
// Then: it is judged against the host's record once more: the candidate is not taken, nothing is
//       written to the history, and it waits for the owner with its room given back
#[tokio::test]
async fn a_lead_archived_between_the_reservation_and_the_adoption_does_not_take_the_candidate() {
    let lab = Lab::new().await;
    lab.f.finish(lab.lead).await;
    lab.f.model.finish.store(false, Ordering::SeqCst);
    let id = lab.propose(1, "901");
    lab.archive_on_restore.store(true, Ordering::SeqCst);
    assert_eq!(
        lab.drive().await,
        CandidateDeliveryOutcome::Nacked(crate::discord_candidates::CandidateNack::Archived)
    );
    assert_eq!(lab.state(&id), DiscordCandidateState::Queued);
    assert_eq!(lab.candidate_receipts(), 0);
    assert_eq!(lab.presented(), 0);
    assert_eq!(lab.host.restores.load(Ordering::SeqCst), 1);
}

// Given: leads whose stored snapshot no longer agrees with its sidecar (its hash), one finished and
//        one live
// When: a candidate is delivered to each
// Then: neither is reserved for, woken, or named to a `wait`: the candidate is held as unverified
//       with Discord not asked; the history itself is not touched
#[tokio::test]
async fn a_snapshot_that_does_not_match_its_provenance_holds_the_candidate_for_live_and_finished_leads()
 {
    let bad_hash = "UPDATE run_context_provenance SET snapshot_sha256='0000000000000000000000000000000000000000000000000000000000000000';";
    // Live (waiting): the snapshot the run saved is the one checked.
    let live = Lab::new().await;
    live.f.sql(bad_hash);
    let id = live.propose(1, "901");
    assert_eq!(live.drive().await, Held(CandidateHold::Unverified));
    assert_eq!(live.discord.asked(), 0);
    assert_eq!(live.presented(), 0);
    assert!(
        live.f
            .runtime
            .wait_candidate_deliveries(live.lead)
            .is_empty(),
        "a wait is told of nothing that was not admitted"
    );
    assert_eq!(live.state(&id), DiscordCandidateState::Queued);
    // Finished.
    let cold = Lab::new().await;
    cold.f.finish(cold.lead).await;
    cold.f.model.finish.store(false, Ordering::SeqCst);
    cold.f.sql(bad_hash);
    let id = cold.propose(1, "901");
    assert_eq!(cold.drive().await, Held(CandidateHold::Unverified));
    assert_eq!(cold.host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(cold.presented(), 0);
    assert_eq!(cold.state(&id), DiscordCandidateState::Queued);
}

// ---------------------------------------------------------------------------------------------
// P5c: the way back. What the lead records with `send`, and the head of the queue the host has no
// connection for.
// ---------------------------------------------------------------------------------------------

impl Lab {
    /// One model turn of `run` that calls `name`: whether the call failed, and what it answered.
    async fn call_as(
        &mut self,
        run: RunId,
        name: &str,
        input: serde_json::Value,
    ) -> (bool, String) {
        let id = format!("outcome-call-{}", self.calls.fetch_add(1, Ordering::SeqCst));
        self.f.model.next_tools.lock().unwrap().insert(
            run.to_string(),
            ContentBlock::ToolUse {
                id: id.clone(),
                name: name.into(),
                input,
            },
        );
        // Whatever phase changes came before this turn are not its answer.
        while futures_util::FutureExt::now_or_never(self.f.events.recv()).is_some() {}
        self.f.runtime.send_message(run, "go".into()).unwrap();
        self.f.phase(run, AgentRunPhase::Waiting).await;
        let requests = self.f.model.requests.lock().unwrap();
        requests
            .last()
            .unwrap()
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } if *tool_call_id == id => Some((
                    *is_error,
                    content
                        .iter()
                        .filter_map(|c| match c {
                            providers::ToolResultContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                )),
                _ => None,
            })
            .next_back()
            .expect("the call has a result in the next request")
    }

    fn reply_with(&self, id: &str, word: &str) -> serde_json::Value {
        serde_json::json!({"run_id": INTAKE_RUN, "kind": "reply", "reply_to": id, "message": word})
    }

    fn outcome(&self, id: &str) -> Option<DiscordCandidateOutcome> {
        self.handle()
            .discord_candidate(id.into())
            .unwrap()
            .unwrap()
            .outcome
    }

    fn recorded_rows(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM discord_candidate_outcomes")
    }
}

// Given: two queued candidates, the first of a source the owner took out of the configuration (the
//        ledger of the connection shows it) and the second of a source that is still configured
// When: the lead's candidates are delivered
// Then: the first is set aside before Discord is asked, so the second is delivered in the same
//       look; Discord was asked about the second only
#[tokio::test]
async fn a_candidate_of_a_removed_source_does_not_hold_the_one_behind_it() {
    let lab = Lab::new().await;
    let removed = lab.propose_on(1, "901", "200");
    let kept = lab.propose_on(2, "902", "201");
    for channel in ["200", "201"] {
        lab.count(&format!(
            "INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy) VALUES ('{channel}','{INTAKE_THREAD}',1,1) RETURNING 1"
        ));
    }
    lab.handle()
        .retire_discord_sources(
            vec![storage::discord_notice::DiscordSourceEpoch {
                channel_id: "201".into(),
                generation: 1,
                policy: 1,
            }],
            1,
        )
        .unwrap();
    // With no connection left to answer for the removed source the host could only say "undecided".
    *lab.discord.verdict.lock().unwrap() = CandidateRecheck::Undecided;
    assert_eq!(lab.drive().await, Held(CandidateHold::Undecided));
    assert_eq!(lab.state(&removed), DiscordCandidateState::Retired);
    assert_eq!(
        *lab.discord.asked.lock().unwrap(),
        vec![kept.clone()],
        "the retired one was never put to Discord"
    );
    *lab.discord.verdict.lock().unwrap() = CandidateRecheck::Eligible;
    assert_eq!(lab.drive().await, Delivered);
    assert_eq!(lab.state(&kept), DiscordCandidateState::Delivered);
    assert_eq!(lab.presented(), 1, "the retired one took no room");
}

// Given: a source that is merely not answered for (no removal in the ledger)
// When: its candidate is the head and Discord cannot be asked
// Then: it waits, and what is behind it waits too: only a removal the ledger shows sets one aside
#[tokio::test]
async fn an_unanswered_source_without_a_removal_in_the_ledger_still_holds_the_queue() {
    let lab = Lab::new().await;
    let head = lab.propose_on(1, "901", "200");
    let behind = lab.propose_on(2, "902", "201");
    *lab.discord.verdict.lock().unwrap() = CandidateRecheck::Undecided;
    assert_eq!(lab.drive().await, Held(CandidateHold::Undecided));
    assert_eq!(lab.state(&head), DiscordCandidateState::Queued);
    assert_eq!(lab.state(&behind), DiscordCandidateState::Queued);
    assert_eq!(*lab.discord.asked.lock().unwrap(), vec![head]);
}

// Given: a lead that took a candidate, with the candidate route of `send` not declared
// When: it replies to the candidate
// Then: the call is the ordinary `send` it always was: it fails as a message to nobody and the ledger
//       records nothing
#[tokio::test]
async fn before_the_route_is_declared_a_reply_to_a_candidate_is_an_ordinary_send() {
    let mut lab = Lab::new().await;
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Delivered);
    let (failed, text) = lab
        .call_as(lab.lead, "send", lab.reply_with(&id, "completed"))
        .await;
    assert!(failed, "{text}");
    assert!(!text.contains("recorded"), "{text}");
    assert_eq!(lab.outcome(&id), None);
    assert_eq!(lab.recorded_rows(), 0);
}

// Given: a lead that took a candidate, and the route declared
// When: it replies with one of the three words, again, with a word that steps back and a final word
//       that is not the one recorded; and with calls that are not of the closed shape
// Then: `recorded` for the three words in order and for a replay; the closed shape is the only one
//       taken, a step back or another final word is refused; none of it is a message (no `msg-` ID)
#[tokio::test]
async fn the_lead_records_one_of_three_words_with_send_and_gets_recorded() {
    let mut lab = Lab::new().await;
    lab.f.runtime.declare_discord_candidate_outcomes();
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Delivered);
    let lead = lab.lead;

    for (name, input) in [
        (
            "a free sentence",
            lab.reply_with(&id, "I finished it, please tell them"),
        ),
        ("a padded word", lab.reply_with(&id, "completed ")),
        ("an unknown word", lab.reply_with(&id, "merged")),
        (
            "an extra key",
            serde_json::json!({"run_id": INTAKE_RUN, "kind": "reply", "reply_to": id, "message": "completed", "note": "x"}),
        ),
        (
            "kind send",
            serde_json::json!({"run_id": INTAKE_RUN, "kind": "send", "reply_to": id, "message": "completed"}),
        ),
        (
            "no kind",
            serde_json::json!({"run_id": INTAKE_RUN, "reply_to": id, "message": "completed"}),
        ),
        (
            "steering",
            serde_json::json!({"run_id": INTAKE_RUN, "kind": "steering", "reply_to": id, "message": "completed"}),
        ),
    ] {
        let (failed, text) = lab.call_as(lead, "send", input).await;
        assert!(failed && !text.starts_with("msg-"), "{name}: {text}");
        assert!(
            !text.contains("completed") || text.contains("exactly"),
            "{name}: a refusal does not echo what it was given: {text}"
        );
    }
    for (name, input) in [
        (
            "a candidate that was never made",
            lab.reply_with(&format!("dcand-{:032x}", 99), "completed"),
        ),
        (
            "another intake run",
            serde_json::json!({"run_id": "run-9999", "kind": "reply", "reply_to": id, "message": "completed"}),
        ),
    ] {
        let (failed, text) = lab.call_as(lead, "send", input).await;
        assert!(failed, "{name}: {text}");
        assert_eq!(
            text, "this Discord candidate cannot be answered from here",
            "{name}"
        );
    }
    // `send_message` has no `reply_to`: it cannot reach the route, and the ledger is untouched.
    let (_, _) = lab
        .call_as(
            lead,
            "send_message",
            serde_json::json!({"run_id": INTAKE_RUN, "message": "completed"}),
        )
        .await;
    assert_eq!((lab.outcome(&id), lab.recorded_rows()), (None, 0));

    let (failed, text) = lab
        .call_as(lead, "send", lab.reply_with(&id, "accepted"))
        .await;
    assert_eq!((failed, text.as_str()), (false, "recorded"));
    assert_eq!(lab.outcome(&id), Some(DiscordCandidateOutcome::Accepted));
    let (failed, text) = lab
        .call_as(lead, "send", lab.reply_with(&id, "completed"))
        .await;
    assert_eq!((failed, text.as_str()), (false, "recorded"));
    let (failed, text) = lab
        .call_as(lead, "send", lab.reply_with(&id, "completed"))
        .await;
    assert_eq!(
        (failed, text.as_str()),
        (false, "recorded"),
        "a replay is the same answer"
    );
    for word in ["accepted", "declined"] {
        let (failed, text) = lab.call_as(lead, "send", lab.reply_with(&id, word)).await;
        assert!(failed && !text.starts_with("msg-"), "{word}: {text}");
    }
    assert_eq!(lab.outcome(&id), Some(DiscordCandidateOutcome::Completed));
    assert_eq!(lab.recorded_rows(), 2, "accepted and completed, once each");
    assert_eq!(
        lab.count("SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='discord_outcome'"),
        0,
        "nothing reached an intake: it is not loaded, woken or written to"
    );
}

// Given: a candidate the lead took, and a second root of the same project
// When: the second root replies to the candidate
// Then: it cannot record: a root that did not take it is not the lead
#[tokio::test]
async fn only_the_lead_that_took_the_candidate_can_record_for_it() {
    let mut lab = Lab::new().await;
    lab.f.runtime.declare_discord_candidate_outcomes();
    let id = lab.propose(1, "901");
    assert_eq!(lab.drive().await, Delivered);
    let other = lab
        .f
        .runtime
        .delegate_chat(
            "another-root",
            Role::Orchestrator,
            "coordinate".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                project_root: Some(lab.f._dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
    lab.f.phase(other, AgentRunPhase::Waiting).await;
    let (failed, text) = lab
        .call_as(other, "send", lab.reply_with(&id, "completed"))
        .await;
    assert!(failed, "{text}");
    assert_eq!(text, "this Discord candidate cannot be answered from here");
    assert_eq!((lab.outcome(&id), lab.recorded_rows()), (None, 0));
    let lead = lab.lead;
    let (failed, text) = lab
        .call_as(lead, "send", lab.reply_with(&id, "declined"))
        .await;
    assert_eq!((failed, text.as_str()), (false, "recorded"));
}

// Given: a candidate the lead took, and a configuration the host reads through the lead check
// When: the configuration clears the lead, cannot be read, names another lead, and names the lead again
// Then: the first three refuse (nothing is recorded on the route that is stored), and the last records
#[tokio::test]
async fn a_lead_records_only_while_the_configuration_still_names_it() {
    use std::sync::{Arc, Mutex};
    let mut lab = Lab::new().await;
    lab.f.runtime.declare_discord_candidate_outcomes();
    let answer = Arc::new(Mutex::new(crate::discord_candidates::DiscordLead::Unknown));
    let seen = answer.clone();
    lab.f
        .runtime
        .set_discord_lead_check(Arc::new(move |_, _| seen.lock().unwrap().clone()));
    let id = lab.propose(1, "902");
    assert_eq!(lab.drive().await, Delivered);
    let lead = lab.lead;
    for (now, why) in [
        (
            crate::discord_candidates::DiscordLead::Named(None),
            "cleared",
        ),
        (
            crate::discord_candidates::DiscordLead::Unknown,
            "unreadable",
        ),
        (
            crate::discord_candidates::DiscordLead::Named(Some("thread-other".into())),
            "another lead",
        ),
    ] {
        *answer.lock().unwrap() = now;
        let (failed, text) = lab
            .call_as(lead, "send", lab.reply_with(&id, "completed"))
            .await;
        assert!(failed, "{why}: {text}");
        assert_eq!(
            text, "this Discord candidate cannot be answered from here",
            "{why}"
        );
        assert_eq!((lab.outcome(&id), lab.recorded_rows()), (None, 0), "{why}");
    }
    *answer.lock().unwrap() =
        crate::discord_candidates::DiscordLead::Named(Some(LEAD_THREAD.into()));
    let (failed, text) = lab
        .call_as(lead, "send", lab.reply_with(&id, "completed"))
        .await;
    assert_eq!((failed, text.as_str()), (false, "recorded"));
}
