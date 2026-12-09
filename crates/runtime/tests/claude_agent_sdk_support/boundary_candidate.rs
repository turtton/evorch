//! A Discord work candidate delivered to a lead that runs on the resident Claude Agent SDK
//! backend (ADR 0049 §7, ADR 0048; AGENTS.md cache gate): the P5b inbound path and the P5c result record,
//! through the pinned bundle and the offline mock. The catalog switch (P6) is not here.
//!
//! What the host owns is asserted, not what the SDK does with it: the host's input, the ordered
//! MCP catalog the bridge listed, the pairing of the call and its result, the candidate as one
//! append at the tail, and the reuse of the whole earlier input on the next normal turn.
use super::claude_agent_sdk_support::no_boundary::{Anchor, assert_one_session};
use super::claude_agent_sdk_support::{MODEL, PROFILE, Rig, mcp_lists, mock, until_phase};
use event_bus::AgentRunPhase;
use runtime::discord_candidates::{
    CandidateDeliveryOutcome, CandidateRecheck, DISCORD_CANDIDATE_SENTENCE,
};
use runtime::discord_tools::{DiscordCaller, DiscordToolAnswer, DiscordToolSink};
use runtime::lane_delivery::{LaneDeliveryHost, LaneDeliveryTarget, ReminderThread};
use runtime::{AgentRuntime, ModelPreference, Role, RunConfig};
use serde_json::Value;
use std::sync::Arc;
use storage::discord_candidate::{
    DiscordCandidateEnqueue, DiscordCandidateIntake, DiscordCandidatePost,
    DiscordCandidateProposal, DiscordCandidateSource,
};
use storage::lane_delivery::LaneDeliveryNack;

const THREAD: &str = "sdk-candidate-lead";
const INTAKE: &str = "discord-intake";
const INTAKE_RUN: &str = "run-4242";
const MESSAGE_ID: &str = "7771234567890123";
const AUTHOR_ID: &str = "8881234567890123";

struct Discord;

#[async_trait::async_trait]
impl DiscordToolSink for Discord {
    async fn read(&self, _: &DiscordCaller, _: Option<String>, _: Option<u8>) -> DiscordToolAnswer {
        DiscordToolAnswer::Unavailable
    }
    async fn reply(&self, _: &DiscordCaller, _: String, _: String) -> DiscordToolAnswer {
        DiscordToolAnswer::Unavailable
    }
    async fn recheck_candidate(&self, _: &str) -> CandidateRecheck {
        CandidateRecheck::Eligible
    }
}

struct Host {
    target: LaneDeliveryTarget,
    writer: storage::StorageHandle,
}

impl LaneDeliveryHost for Host {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(self.target.clone())
    }
    fn reminder_thread(&self, thread: &str, _: bool) -> Result<ReminderThread, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(ReminderThread {
            project_id: "project".into(),
            archived: false,
            owner: storage::lane_delivery::LaneDeliveryOwner {
                root_run_id: self.target.root_run_id.to_string(),
                generation: self.target.generation,
            },
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|_| LaneDeliveryNack::RestoreFailed)
    }
}

fn messages(request: &mock::Recorded) -> Vec<Value> {
    request.body["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn mentions(message: &Value, needle: &str) -> bool {
    message.to_string().contains(needle)
}

/// One delivery of the candidate. The run may still be closing its last turn (the producer gate is
/// shared with it), which the runtime answers `Busy` and a later look settles: retried within a bound.
async fn deliver(rig: &Rig) -> CandidateDeliveryOutcome {
    for _ in 0..400 {
        let outcome = rig.runtime.drive_discord_candidates(THREAD).await.unwrap();
        if !matches!(
            outcome,
            CandidateDeliveryOutcome::Held(runtime::discord_candidates::CandidateHold::Busy)
        ) {
            return outcome;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the candidate was held for ten seconds");
}

struct Held {
    rig: Rig,
    phases: event_bus::EventReceiver,
    lead: runtime::RunId,
    anchor: Anchor,
    id: String,
}

/// A lead waiting on the SDK backend, and a candidate queued for it (nothing delivered yet).
async fn held(outcomes: bool) -> Held {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut phases = rig.bus.subscribe();
    let project = rig.dir.path().to_path_buf();
    let authority = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        project_root: Some(project.clone()),
        model_preference: Some(ModelPreference {
            profile: PROFILE.into(),
            model: Some(MODEL.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    };
    let lead = rig
        .runtime
        .delegate_chat(
            THREAD,
            Role::Orchestrator,
            r#"HOST opening [call-tool:read:{"path":"a.txt"}]"#.into(),
            authority.clone(),
        )
        .expect("the lead starts");
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    let anchor = Anchor::take(&rig, lead);

    let store = rig.db.as_ref().expect("a run store").handle();
    rig.runtime.declare_discord_tools(Arc::new(Discord));
    if outcomes {
        rig.runtime.declare_discord_candidate_outcomes();
    }
    // Only an explicit driver delivers: the worker must not race the test.
    if let Some(task) = rig.runtime.bind_lane_delivery_host(Arc::new(Host {
        target: LaneDeliveryTarget {
            root_run_id: lead,
            generation: 1,
            authority,
        },
        writer: store.clone(),
    })) {
        task.abort();
    }
    let intake = DiscordCandidateIntake {
        project_key: project.to_string_lossy().into_owned(),
        intake_thread: INTAKE.into(),
    };
    store
        .set_discord_candidate_route(intake.clone(), Some(THREAD.into()))
        .unwrap();
    let id = match store
        .enqueue_discord_candidate(
            DiscordCandidateProposal {
                intake,
                candidate_id: format!("dcand-{:032x}", 1),
                intake_run_id: INTAKE_RUN.into(),
                post: DiscordCandidatePost {
                    guild_id: "100".into(),
                    channel_id: "200".into(),
                    thread_id: None,
                    message_id: MESSAGE_ID.into(),
                    author_id: AUTHOR_ID.into(),
                    generation: 1,
                    policy: 1,
                    subscription: 0,
                },
                source: DiscordCandidateSource {
                    call_id: "call-1".into(),
                    result_ordinal: 3,
                    result_block: 1,
                    element: 0,
                    match_ref: "opaque-ref-1".into(),
                },
            },
            1,
        )
        .unwrap()
    {
        DiscordCandidateEnqueue::Queued { candidate_id } => candidate_id,
        other => panic!("expected a queued candidate, got {other:?}"),
    };
    Held {
        rig,
        phases,
        lead,
        anchor,
        id,
    }
}

pub async fn candidate_for_a_waiting_lead() {
    let Held {
        rig,
        mut phases,
        lead,
        anchor,
        id,
    } = held(false).await;
    let before = rig.mock.requests().len();
    assert_eq!(before, 2, "the call, and the step after its result");

    assert_eq!(deliver(&rig).await, CandidateDeliveryOutcome::Delivered);
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    let wire = rig.mock.requests();
    assert_eq!(
        wire.len(),
        before + 1,
        "the candidate is one more inference"
    );

    // The host's input: the candidate is one append at the tail, after what was sent before.
    let (opening, answer, candidate) = (&wire[0], &wire[before - 1], &wire[before]);
    let appended: Vec<Value> = messages(candidate)
        .into_iter()
        .filter(|m| mentions(m, &id))
        .collect();
    assert_eq!(appended.len(), 1, "the candidate is in the input once");
    assert!(mentions(&appended[0], DISCORD_CANDIDATE_SENTENCE));
    assert!(
        mentions(messages(candidate).last().unwrap(), &id),
        "and it is the last message"
    );
    assert!(messages(answer).iter().all(|m| !mentions(m, &id)));
    for request in &wire {
        let text = request.body.to_string();
        assert!(!text.contains(MESSAGE_ID), "a message ID reached the model");
        assert!(!text.contains(AUTHOR_ID), "an author ID reached the model");
    }
    super::assert_normal_prefix(answer, candidate);

    // The call and its result are paired as they were: the result answers the call of the step
    // before it, and the candidate comes after both.
    let paired = messages(answer);
    let call = &paired[paired.len() - 2];
    let result = paired.last().unwrap();
    let uses: Vec<&str> = call["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| b["id"].as_str().unwrap())
        .collect();
    let results: Vec<&str> = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_result")
        .map(|b| b["tool_use_id"].as_str().unwrap())
        .collect();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses, results, "the call and its result keep their pairing");
    assert!(
        candidate.body["messages"]
            .to_string()
            .find("tool_result")
            .unwrap()
            < candidate.body["messages"].to_string().find(&id).unwrap()
    );

    // The next normal turn reuses the whole input, the candidate included.
    rig.runtime
        .send_message(lead, "second question".into())
        .unwrap();
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    let wire = rig.mock.requests();
    assert_eq!(wire.len(), before + 2);
    let next = &wire[before + 1];
    super::assert_normal_prefix(candidate, next);
    assert_eq!(
        messages(next).iter().filter(|m| mentions(m, &id)).count(),
        1,
        "the candidate is carried, not repeated"
    );

    // The host's catalog never moved, on the wire or in what the bridge's MCP server listed.
    for request in &wire {
        assert_eq!(request.body["tools"], opening.body["tools"]);
        assert_eq!(request.tools, opening.tools);
    }
    let listed = mcp_lists(&rig.copy_of(lead).expect("the lead holds a session"));
    assert!(!listed.is_empty());
    assert!(
        listed.iter().all(|list| list == &listed[0]),
        "the MCP catalog is listed the same each time: {listed:?}"
    );
    assert_one_session(&wire, anchor.session());
    assert!(
        rig.db
            .as_ref()
            .unwrap()
            .handle()
            .discord_candidate_received_by(lead.to_string())
            .unwrap()
    );

    rig.runtime
        .stop(lead, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut phases, lead, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// The lead of the SDK backend takes a candidate, answers it with the existing `send`
/// (`kind="reply"`, `reply_to` the candidate, one of three words), is told `recorded`, and takes
/// the next normal turn. The host's input, the ordered MCP catalog, the pairing of the call and its
/// result (which the SDK result correspondence checks as a candidate answer, not as a message) and
/// the reuse of the whole earlier input are asserted; what the SDK does with them is not.
pub async fn lead_answers_a_candidate_with_send() {
    let Held {
        rig,
        mut phases,
        lead,
        anchor,
        id,
    } = held(true).await;
    assert_eq!(deliver(&rig).await, CandidateDeliveryOutcome::Delivered);
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    let before = rig.mock.requests().len();

    let args = serde_json::json!({
        "run_id": INTAKE_RUN,
        "kind": "reply",
        "reply_to": id,
        "message": "completed",
    });
    rig.runtime
        .send_message(lead, format!("answer it [call-tool:send:{args}]"))
        .unwrap();
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    let wire = rig.mock.requests();
    assert_eq!(
        wire.len(),
        before + 2,
        "the call, and the step after its result"
    );
    let (call_step, result_step) = (&wire[before], &wire[before + 1]);
    super::assert_normal_prefix(&wire[before - 1], call_step);
    super::assert_normal_prefix(call_step, result_step);

    // The call and its result are paired, and the result is `recorded`, never a message ID.
    let paired = messages(result_step);
    let call = &paired[paired.len() - 2];
    let result = paired.last().unwrap();
    let uses: Vec<(&str, &Value)> = call["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| (b["id"].as_str().unwrap(), &b["input"]))
        .collect();
    let results: Vec<&Value> = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_result")
        .collect();
    assert_eq!(uses.len(), 1);
    assert_eq!(results.len(), 1);
    assert_eq!(uses[0].0, results[0]["tool_use_id"].as_str().unwrap());
    assert_eq!(uses[0].1["reply_to"], id.as_str());
    assert_eq!(uses[0].1["message"], "completed");
    let text = results[0].to_string();
    assert!(text.contains("recorded"), "{text}");
    assert!(!text.contains("msg-"), "no message was sent: {text}");
    assert!(!text.contains("is_error\":true"), "{text}");

    // The word is on the candidate, for the intake; nothing was written to a mailbox.
    let store = rig.db.as_ref().expect("a run store").handle();
    let waiting = store
        .pending_discord_candidate_outcomes(INTAKE.into(), 10)
        .unwrap();
    assert_eq!(waiting.outcomes.len(), 1);
    assert_eq!(waiting.outcomes[0].candidate_id, id);
    assert_eq!(
        waiting.outcomes[0].outcome,
        storage::discord_candidate::DiscordCandidateOutcome::Completed
    );

    // The next normal turn reuses the whole input, the call and its result included.
    rig.runtime
        .send_message(lead, "second question".into())
        .unwrap();
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    let wire = rig.mock.requests();
    assert_eq!(wire.len(), before + 3);
    let next = &wire[before + 2];
    super::assert_normal_prefix(result_step, next);
    assert_eq!(
        messages(next)
            .iter()
            .filter(|m| mentions(m, DISCORD_CANDIDATE_SENTENCE))
            .count(),
        1,
        "the candidate is carried, not repeated"
    );

    // The catalog never moved, on the wire or in what the bridge's MCP server listed.
    for request in &wire {
        assert_eq!(request.body["tools"], wire[0].body["tools"]);
        assert_eq!(request.tools, wire[0].tools);
        let text = request.body.to_string();
        assert!(!text.contains(MESSAGE_ID), "a message ID reached the model");
        assert!(!text.contains(AUTHOR_ID), "an author ID reached the model");
    }
    let listed = mcp_lists(&rig.copy_of(lead).expect("the lead holds a session"));
    assert!(!listed.is_empty());
    assert!(
        listed.iter().all(|list| list == &listed[0]),
        "the MCP catalog is listed the same each time: {listed:?}"
    );
    assert_one_session(&wire, anchor.session());

    rig.runtime
        .stop(lead, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut phases, lead, AgentRunPhase::Stopped).await;
    rig.settle().await;
}
