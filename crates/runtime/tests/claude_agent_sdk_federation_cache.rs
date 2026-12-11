#![cfg(target_os = "linux")]
//! Cache contract of a notice from a cluster core delivered to a lead that runs on the resident
//! Claude Agent SDK backend (ADR 0050, gate K-2; ADR 0048; AGENTS.md cache gate), through the
//! real routing factory, runtime and agent loop, the pinned bundle in the product sandbox and a
//! loopback mock whose cache is derived from the bytes it receives.
//!
//! The notices enter the way the link's production path takes them: a page of the cluster's
//! journal is accepted by `federation_accept_page`, which commits the notices and their outbox
//! reservations together, and the shared lane outbox presents them. Three scenes, each with its
//! own identifier:
//!   (a) a notice is accepted and presented;
//!   (b) a page that was read and never committed is read again and accepted (twice: a page
//!       already committed is no second notice), and presented;
//!   (c) the core restarts, a notice is accepted while the lead has no live session, and the lead
//!       resumes the same SDK session when it is presented.
//! What the SDK owns (its preamble, billing header, wire encoding) is not compared byte for byte.
//! What the host owns is: its instructions, the ordered tool catalog, the conversation, which
//! only grows, and each notice once. A normal turn after the notices must read the whole
//! previous input from the cache, within the counting tolerance. A notice is never a boundary:
//! nothing is summarized, replaced or re-seeded.
mod claude_agent_sdk_support;

use std::sync::Arc;

use claude_agent_sdk_support::continuity::host_continuity_broken;
use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};
use providers::provider::claude_agent_sdk as sdk;
use runtime::lane_delivery::{LaneDeliveryHost, LaneDeliveryTarget, ReminderThread};
use runtime::{AgentRuntime, ModelPreference, Role, RunConfig};
use sha2::{Digest, Sha256};
use storage::federation_link::{
    AcceptOutcome, Anchor, IncomingPage, IncomingRow, NewFedLane, Registration,
};
use storage::lane_delivery::LaneDeliveryNack;

const THREAD: &str = "sdk-federation-lead";
const INSTANCE: &str = "cluster-instance-1";
const LANE: &str = "fed-lane-sdk";
const REMOTE: &str = "remote-lane-sdk";
const TOLERANCE_TOKENS: usize = 32;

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

fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// The cluster's journal, which this test scripts: its rows are fixed here, not read back from
/// anything the core stored.
#[derive(Default)]
struct Journal {
    rows: Vec<IncomingRow>,
}

impl Journal {
    fn append(&mut self, notice_id: &str, summary: &str) {
        let body = serde_json::json!({
            "kind": "ready", "lane_id": REMOTE, "local_lane_id": LANE, "summary": summary,
        })
        .to_string();
        self.rows.push(IncomingRow {
            seq: self.rows.len() as u64 + 1,
            notice_id: notice_id.into(),
            remote_lane_id: REMOTE.into(),
            local_lane_id: LANE.into(),
            kind: "ready".into(),
            terminal: false,
            body_sha256: sha(&body),
            body_json: body,
        });
    }

    /// What the cluster answers to a read from `cursor`.
    fn page(&self, cursor: u64) -> IncomingPage {
        let after = usize::try_from(cursor).unwrap();
        IncomingPage {
            head_seq: self.rows.len() as u64,
            anchor: after.checked_sub(1).map(|i| Anchor {
                notice_id: self.rows[i].notice_id.clone(),
                body_sha256: self.rows[i].body_sha256.clone(),
            }),
            rows: self.rows[after..].to_vec(),
        }
    }
}

fn reuses_previous_input(previous: &Recorded, next: &Recorded) -> bool {
    next.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= previous.prompt_bytes
}

fn count(request: &Recorded, needle: &str) -> usize {
    request.body["messages"].to_string().matches(needle).count()
}

fn accept(
    store: &storage::StorageHandle,
    binding: &str,
    journal: &Journal,
    cursor: u64,
) -> AcceptOutcome {
    store
        .federation_accept_page(
            binding.into(),
            cursor,
            INSTANCE.into(),
            journal.page(cursor),
            1,
        )
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn notices_keep_the_prefix_of_a_resident_sdk_lead_through_a_refetch_and_a_restart() {
    let rig = Rig::start().await.with_storage();
    let mut phases = rig.bus.subscribe();
    let mut ledger = rig.bus.subscribe();
    let authority = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        project_root: Some(rig.dir.path().to_path_buf()),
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
            Role::Worker,
            "HOST opening. A harmless shared paragraph.".into(),
            authority.clone(),
        )
        .expect("the lead starts");
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;

    let store = rig.db.as_ref().expect("a run store").handle();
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
    let ensured = store
        .federation_ensure_binding("homelab".into(), "ctx".into(), "evorch".into())
        .unwrap();
    store
        .federation_open_intent(NewFedLane {
            lane_id: LANE.into(),
            lead_thread_id: THREAD.into(),
            creation_key: "sdk".into(),
            request_hash: "hash".into(),
            binding_id: ensured.clone(),
            remote_project_id: "project".into(),
            policy: "attached".into(),
            objective_preview: "work".into(),
            open_payload_json:
                serde_json::json!({"remote_project_id": "project", "brief_json": "{}"}).to_string(),
            at_ns: 5,
        })
        .unwrap();
    store
        .federation_register_result(
            ensured.clone(),
            Registration {
                instance_id: INSTANCE.into(),
                head_seq: 0,
                anchor: None,
            },
            1,
        )
        .unwrap();
    assert_eq!(rig.mock.requests().len(), 1, "the opening turn only");
    let session = binding_of_run(&rig, lead);

    let mut journal = Journal::default();

    // (a) A notice is accepted and presented: one more turn, one append at the tail.
    journal.append("notice-a", "FEDSDK-AAAA");
    assert!(matches!(
        accept(&store, &ensured, &journal, 0),
        AcceptOutcome::Accepted { rows: 1, .. }
    ));
    rig.runtime.federation_present().await;
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    assert_eq!(rig.mock.requests().len(), 2);

    // (b) A page that was read and never committed sends nothing; read again and accepted, it
    // is one turn, and the same page offered once more is no second notice.
    journal.append("notice-b", "FEDSDK-BBBB");
    let dropped = journal.page(1);
    assert_eq!(dropped.rows.len(), 1);
    rig.runtime.federation_present().await;
    assert_eq!(
        rig.mock.requests().len(),
        2,
        "a page that was not committed sends nothing"
    );
    for round in 0..2 {
        let outcome = accept(&store, &ensured, &journal, 1);
        match round {
            0 => assert!(matches!(outcome, AcceptOutcome::Accepted { rows: 1, .. })),
            _ => assert_eq!(
                outcome,
                AcceptOutcome::Stale,
                "that page is already committed"
            ),
        }
    }
    rig.runtime.federation_present().await;
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    assert_eq!(rig.mock.requests().len(), 3);

    // (c) The core restarts: no session is alive when the third notice is accepted, and its
    // presentation resumes the same SDK session from the run's own copy.
    sdk::suspend_all().await;
    rig.settle().await;
    assert_eq!(sdk::live_sessions(), 0);
    journal.append("notice-c", "FEDSDK-CCCC");
    assert!(matches!(
        accept(&store, &ensured, &journal, 2),
        AcceptOutcome::Accepted { rows: 1, .. }
    ));
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "nothing is sent to a restarted core"
    );
    rig.runtime.federation_present().await;
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    assert_eq!(rig.mock.requests().len(), 4);
    assert_eq!(
        binding_of_run(&rig, lead),
        session,
        "the same SDK session was resumed, not a new one seeded"
    );

    // A normal turn follows.
    rig.runtime
        .send_message(lead, "Continue after the cluster notices".into())
        .unwrap();
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 5);

    let ids = ["FEDSDK-AAAA", "FEDSDK-BBBB", "FEDSDK-CCCC"];
    let seen: Vec<Vec<usize>> = requests
        .iter()
        .map(|r| ids.iter().map(|id| count(r, id)).collect())
        .collect();
    assert_eq!(
        seen,
        [[0, 0, 0], [1, 0, 0], [1, 1, 0], [1, 1, 1], [1, 1, 1]],
        "each notice is in the conversation once, from the request that carries it on"
    );
    for pair in requests.windows(2) {
        assert_eq!(host_continuity_broken(&pair[0], &pair[1]), None);
        assert_eq!(
            pair[0].body["tools"], pair[1].body["tools"],
            "the catalog is the same bytes in the same order"
        );
        assert!(pair[1].message_count > pair[0].message_count);
    }
    assert!(
        reuses_previous_input(&requests[3], &requests[4]),
        "the normal turn after the notices reused {} of {} input bytes",
        requests[4].cached_bytes,
        requests[3].prompt_bytes
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.body["messages"].to_string().contains("summary of"))
            .count(),
        0,
        "a notice is never a reason to summarize or reseed"
    );

    // The ledger: the notices the script journaled, those the core accepted, and the receipts
    // the conversation holds are the same, once each.
    let mut received = Vec::new();
    while received.len() < 3 {
        let event = ledger.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::HarnessNoticeDelivered {
            notification_id, ..
        }) = event.kind
            && let Some(notice) = store.federation_notice(notification_id).unwrap()
        {
            received.push(notice.notice_id);
        }
    }
    let journaled: Vec<String> = journal.rows.iter().map(|r| r.notice_id.clone()).collect();
    assert_eq!(received, journaled, "receipts of the conversation");
    let accepted: Vec<String> = store
        .federation_notices(ensured)
        .unwrap()
        .into_iter()
        .filter(|n| n.state == "accepted")
        .map(|n| n.notice_id)
        .collect();
    assert_eq!(accepted, journaled, "accepted notices");

    rig.runtime
        .stop(lead, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut phases, lead, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// The SDK session id the run's own copy is bound to.
fn binding_of_run(rig: &Rig, run: runtime::RunId) -> serde_json::Value {
    let dir = rig.copy_of(run).expect("the run has its own copy");
    let binding: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("binding.json")).unwrap()).unwrap();
    binding["session_id"].clone()
}
