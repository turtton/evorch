#![cfg(target_os = "linux")]
//! Cache contract of a notice from a cluster core delivered to a lead that runs on the resident
//! Claude Agent SDK backend (ADR 0050, gate K-2; ADR 0048; AGENTS.md cache gate), through the
//! real routing factory, runtime and agent loop, the pinned bundle in the product sandbox and a
//! loopback mock whose cache is derived from the bytes it receives.
//!
//! The lead first makes a real tool call (the host runs it, and its result goes back to the
//! model). The notices then enter the way the link's production path takes them: a page of the
//! cluster's journal is accepted by `federation_accept_page`, which commits the notices and their
//! outbox reservations together, and the shared lane outbox presents them. Three scenes, each with
//! its own identifier:
//!   (a) a notice is accepted and presented;
//!   (b) a page that was read and never committed is read again and accepted (a page already
//!       committed is no second notice), and presented;
//!   (c) the host restarts: the SDK sessions end, the storage is opened again, and a new runtime
//!       and a new delivery host over it present a notice accepted while the lead had no live
//!       session, which restores the lead and resumes the same SDK session.
//! After every notice, five records that do not read from one another are held against each other:
//!   - the host's own input of the run (what its loop built, before the provider turns it into a
//!     wire request): the logical affinity, every setting and the earlier history as a prefix,
//!     with only the previous reply and the notice appended;
//!   - the ordered MCP catalog the bridge's server listed, against the host's own tool list and
//!     the digest in the run's binding;
//!   - the call and its result, paired under one ID, the host having run the call once;
//!   - the session the requests name as their owner (the logical affinity on the wire), the one the
//!     run's copy is bound to;
//!   - the bytes the mock received: the whole input of the request before is read from the cache,
//!     within the counting tolerance, on every request after a notice and on the normal turn.
//!
//! What the SDK owns (its preamble, billing header, wire encoding) is not compared byte for byte.
//! A notice is never a boundary: nothing is summarized, replaced or re-seeded.
mod claude_agent_sdk_support;

use std::sync::Arc;

use claude_agent_sdk_support::continuity::host_continuity_broken;
use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::no_boundary::{assert_one_session, binding_of};
use claude_agent_sdk_support::*;
use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};
use providers::provider::claude_agent_sdk as sdk;
use runtime::lane_delivery::{LaneDeliveryHost, LaneDeliveryTarget, ReminderThread};
use runtime::{AgentRuntime, ModelPreference, Role, RunConfig, RunId};
use serde_json::{Value, json};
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
const IDS: [&str; 3] = ["FEDSDK-AAAA", "FEDSDK-BBBB", "FEDSDK-CCCC"];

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
        let body = json!({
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

fn reuses_previous_input(previous: &Recorded, next: &Recorded) -> bool {
    next.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= previous.prompt_bytes
}

fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

/// What the notice markers count to in each request the mock received, which is where the SDK's
/// own encoding of the host's messages shows: one row per request, `[A, B, C]`, the notice
/// being in the conversation once from the request that carries it on.
const WIRE_COUNTS: [(&str, [usize; 3]); 6] = [
    ("the opening call", [0, 0, 0]),
    ("the step after the tool result", [0, 0, 0]),
    ("notice A", [1, 0, 0]),
    ("notice B, read again after the dropped page", [1, 1, 0]),
    ("notice C, after the host restart", [1, 1, 1]),
    ("the normal turn", [1, 1, 1]),
];

/// Why the notice markers on the wire are not [`WIRE_COUNTS`], if they are not.
fn wire_counts_broken(requests: &[Recorded]) -> Option<String> {
    if requests.len() != WIRE_COUNTS.len() {
        return Some(format!("{} requests reached the mock", requests.len()));
    }
    for (at, (request, (scene, expected))) in requests.iter().zip(WIRE_COUNTS).enumerate() {
        let text = request.body["messages"].to_string();
        let seen = IDS.map(|id| count(&text, id));
        if seen != expected {
            return Some(format!(
                "request {at} ({scene}): the markers {IDS:?} are on the wire {seen:?} times, not {expected:?}"
            ));
        }
    }
    None
}

/// `request` with every `from` in its messages written as `to`.
fn rewritten(request: &Recorded, from: &str, to: &str) -> Recorded {
    let mut changed = request.clone();
    changed.body = serde_json::from_str(&request.body.to_string().replace(from, to)).unwrap();
    changed
}

/// The host's own input of the run's last request, as the runtime holds it for a restart: what
/// the model loop built before the provider turns it into a wire request.
fn host_input(runtime: &AgentRuntime, run: RunId) -> runtime::quiesce::ProviderInput {
    runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .and_then(|intent| intent.provider_input)
        .expect("the run's last provider input is held")
}

fn messages_of(input: &runtime::quiesce::ProviderInput) -> Vec<Value> {
    serde_json::to_value(&input.request.messages)
        .unwrap()
        .as_array()
        .cloned()
        .unwrap()
}

/// The catalog as the bridge's MCP server lists it, from the host's tool list.
fn mcp_tools(tools: &[providers::ToolSpec]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                })
            })
            .collect(),
    )
}

/// The call IDs and results the request carries: the call/result pairing the model sees.
fn pairing(request: &Recorded) -> Vec<(String, String)> {
    let mut calls = Vec::new();
    for message in request.body["messages"].as_array().unwrap() {
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_use" {
                calls.push(block["id"].as_str().unwrap().to_owned());
            }
        }
    }
    let results: Vec<(String, String)> = request
        .tool_results
        .iter()
        .map(|result| (result.id.clone(), result.text.clone()))
        .collect();
    assert_eq!(
        calls,
        results.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        "every call has its result, in order"
    );
    results
}

/// One step of the conversation: the request the mock received and the host's own input of it.
struct Step {
    request: Recorded,
    input: runtime::quiesce::ProviderInput,
}

/// What must hold of `next` against `previous`, each record on its own. `notice` is the identifier
/// the step carries, or none for a normal turn.
fn assert_step(first: &Step, previous: &Step, next: &Step, notice: Option<&str>, run: RunId) {
    let label = notice.unwrap_or("the normal turn");
    // The host's input: the logical affinity, every setting, the earlier history as a prefix with
    // the previous reply and the new message appended and nothing else.
    assert_eq!(
        next.input.affinity_key,
        run.to_string(),
        "{label}: affinity"
    );
    let settings = |input: &runtime::quiesce::ProviderInput| {
        let mut kept = input.clone();
        kept.request.messages.clear();
        kept.request.tools.clear();
        kept
    };
    assert_eq!(
        settings(&next.input),
        settings(&previous.input),
        "{label}: profile, protocol, model and every request setting are unchanged"
    );
    let (old, new) = (messages_of(&previous.input), messages_of(&next.input));
    assert_eq!(
        new[..old.len()],
        old[..],
        "{label}: the history is a prefix"
    );
    let added = &new[old.len()..];
    assert_eq!(
        added
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["assistant", "user"],
        "{label}: the previous reply and the new message, nothing else: {added:#?}"
    );
    let appended = added[1].to_string();
    let history = serde_json::to_string(&new).unwrap();
    let introduced = notice.map_or(IDS.len(), |id| {
        IDS.iter().position(|i| *i == id).unwrap() + 1
    });
    for (at, id) in IDS.iter().enumerate() {
        assert_eq!(
            count(&appended, id),
            usize::from(notice == Some(*id)),
            "{label}: {id} in the appended message"
        );
        assert_eq!(
            count(&history, id),
            usize::from(at < introduced),
            "{label}: {id} is in the host's history once, from the step that carries it"
        );
    }
    // The tool list the host built, in order, is the same.
    assert_eq!(
        next.input.request.tools, first.input.request.tools,
        "{label}: host tools"
    );

    // The wire: the instructions, the ordered catalog and every earlier message are the prefix.
    assert_eq!(
        host_continuity_broken(&previous.request, &next.request),
        None,
        "{label}"
    );
    assert_eq!(previous.request.body["tools"], next.request.body["tools"]);
    assert_eq!(
        next.request.body["model"], first.request.body["model"],
        "{label}: model"
    );
    assert_eq!(
        next.request.body["metadata"], first.request.body["metadata"],
        "{label}: the logical affinity on the wire"
    );
    // The call and its result: one pair, under one ID, with the one result the host gave.
    assert_eq!(
        pairing(&next.request),
        pairing(&first.request),
        "{label}: call/result"
    );
    // The cache: the whole input of the request before is read.
    assert!(
        reuses_previous_input(&previous.request, &next.request),
        "{label}: reused {} of {} input bytes",
        next.request.cached_bytes,
        previous.request.prompt_bytes
    );
}

// Write directly to stderr so nextest has the last stage even if it kills the test
// before libtest releases its per-test output buffer.
fn progress(stage: impl std::fmt::Display) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "[sdk-federation] {stage}");
}

#[tokio::test(flavor = "multi_thread")]
async fn notices_keep_the_prefix_of_a_resident_sdk_lead_through_a_refetch_and_a_host_restart() {
    progress("starting MCP rig and storage");
    let mut rig = Rig::start_observing_mcp().await.with_storage();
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
    // A real tool call comes first: the host runs it and its result goes back to the model.
    progress("opening lead");
    let lead = rig
        .runtime
        .delegate_chat(
            THREAD,
            Role::Worker,
            r#"HOST opening [call-tool:read:{"path":"a.txt"}]"#.into(),
            authority.clone(),
        )
        .expect("the lead starts");
    progress(format_args!("opening: awaiting Waiting for {lead}"));
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    progress("opening: checking tool round trip");
    let opening = rig.mock.requests();
    assert_eq!(opening.len(), 2, "the call, and the step after its result");
    assert_eq!(rig.executed.count(), 1, "the host ran the call once");
    let [(call, result)] = pairing(&opening[1]).try_into().unwrap();
    assert_eq!(call, "toolu_mock1a");
    assert!(result.starts_with("contents of a.txt"), "{result:?}");
    let session = binding_of(&rig.copy_of(lead).unwrap())["session_id"].clone();
    let first = Step {
        request: opening[1].clone(),
        input: host_input(&rig.runtime, lead),
    };
    let host_tools = first.input.request.tools.clone();
    let host_list = mcp_tools(&host_tools);

    progress("binding delivery host and registering lane");
    let store = rig.db.as_ref().expect("a run store").handle();
    // Only an explicit driver delivers: the worker must not race the test.
    if let Some(task) = rig.runtime.bind_lane_delivery_host(Arc::new(Host {
        target: LaneDeliveryTarget {
            root_run_id: lead,
            generation: 1,
            authority: authority.clone(),
        },
        writer: store.clone(),
    })) {
        task.abort();
    }
    let binding = store
        .federation_ensure_binding("homelab".into(), "ctx".into(), "evorch".into())
        .unwrap();
    store
        .federation_open_intent(NewFedLane {
            lane_id: LANE.into(),
            lead_thread_id: THREAD.into(),
            creation_key: "sdk".into(),
            request_hash: "hash".into(),
            binding_id: binding.clone(),
            remote_project_id: "project".into(),
            policy: "attached".into(),
            objective_preview: "work".into(),
            open_payload_json: json!({"remote_project_id": "project", "brief_json": "{}"})
                .to_string(),
            at_ns: 5,
        })
        .unwrap();
    store
        .federation_register_result(
            binding.clone(),
            Registration {
                instance_id: INSTANCE.into(),
                head_seq: 0,
                anchor: None,
            },
            1,
        )
        .unwrap();

    let mut journal = Journal::default();
    let mut steps = vec![first];

    // (a) A notice is accepted and presented: one more turn, appended at the tail.
    journal.append("notice-a", IDS[0]);
    assert!(matches!(
        accept(&store, &binding, &journal, 0),
        AcceptOutcome::Accepted { rows: 1, .. }
    ));
    progress("A: presenting accepted notice");
    rig.runtime.federation_present().await;
    progress("A: awaiting Waiting");
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    progress("A: checking prefix");
    steps.push(Step {
        request: rig.mock.requests()[2].clone(),
        input: host_input(&rig.runtime, lead),
    });
    assert_eq!(rig.mock.requests().len(), 3);
    assert_step(&steps[0], &steps[0], &steps[1], Some(IDS[0]), lead);

    // (b) A page that was read and never committed sends nothing; read again and accepted, it is
    // one turn, and the same page offered once more is no second notice.
    journal.append("notice-b", IDS[1]);
    progress("B: presenting before page commit");
    rig.runtime.federation_present().await;
    progress("B: checking uncommitted page and accepting refetch");
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "a page that was not committed sends nothing"
    );
    assert!(matches!(
        accept(&store, &binding, &journal, 1),
        AcceptOutcome::Accepted { rows: 1, .. }
    ));
    assert_eq!(
        accept(&store, &binding, &journal, 1),
        AcceptOutcome::Stale,
        "that page is already committed"
    );
    progress("B: presenting refetched notice");
    rig.runtime.federation_present().await;
    progress("B: awaiting Waiting");
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    progress("B: checking prefix");
    steps.push(Step {
        request: rig.mock.requests()[3].clone(),
        input: host_input(&rig.runtime, lead),
    });
    assert_eq!(rig.mock.requests().len(), 4);
    assert_step(&steps[0], &steps[1], &steps[2], Some(IDS[1]), lead);

    // (c) The host restarts. The SDK sessions end; the storage is opened again; a new runtime and
    // a new delivery host over it are all that is left of the old process. A notice is accepted
    // while the lead has no live session, and presenting it restores the lead from the storage
    // and resumes the same SDK session.
    let copy = rig.copy_of(lead).expect("the run has its copy");
    progress("restart: suspending SDK sessions");
    sdk::suspend_all().await;
    progress("restart: settling SDK children");
    rig.settle().await;
    assert_eq!(sdk::live_sessions(), 0);
    let config = storage::StorageConfig {
        db_path: rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    };
    drop(store);
    progress("restart: closing storage");
    rig.db.take().unwrap().close();
    progress("restart: reopening storage");
    rig.db = Some(storage::Storage::open(config).unwrap());
    let store = rig.db.as_ref().unwrap().handle();
    progress("restart: creating runtime and binding delivery host");
    let process = rig.next_process(false);
    let restarted = &process.runtime;
    if let Some(task) = restarted.bind_lane_delivery_host(Arc::new(Host {
        target: LaneDeliveryTarget {
            root_run_id: lead,
            generation: 1,
            authority,
        },
        writer: store.clone(),
    })) {
        task.abort();
    }
    let mut phases = process.bus.subscribe();
    let mut ledger_after = process.bus.subscribe();
    journal.append("notice-c", IDS[2]);
    assert!(matches!(
        accept(&store, &binding, &journal, 2),
        AcceptOutcome::Accepted { rows: 1, .. }
    ));
    assert_eq!(
        rig.mock.requests().len(),
        4,
        "nothing is sent to a restarted host"
    );
    progress("C: presenting accepted notice on restarted host");
    restarted.federation_present().await;
    progress("C: awaiting Waiting");
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    progress("C: checking prefix and session");
    assert_eq!(rig.mock.requests().len(), 5);
    steps.push(Step {
        request: rig.mock.requests()[4].clone(),
        input: host_input(restarted, lead),
    });
    assert_step(&steps[0], &steps[2], &steps[3], Some(IDS[2]), lead);
    assert_eq!(
        binding_of(&copy)["session_id"],
        session,
        "the same SDK session was resumed, not a new one seeded"
    );

    // A normal turn follows, on the restarted host.
    progress("follow-up: sending message");
    restarted
        .send_message(lead, "Continue after the cluster notices".into())
        .unwrap();
    progress("follow-up: awaiting Waiting");
    until_phase(&mut phases, lead, AgentRunPhase::Waiting).await;
    progress("follow-up: checking wire and host history");
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 6);
    steps.push(Step {
        request: requests[5].clone(),
        input: host_input(restarted, lead),
    });
    assert_step(&steps[0], &steps[3], &steps[4], None, lead);

    // What the SDK actually put on the wire: each notice is in the conversation once, from the
    // request that carries it on, in every request after it.
    assert_eq!(wire_counts_broken(&requests), None);
    // That check is not vacuous: a notice replaced by another marker, and a notice that is there
    // twice, are each caught on the real request that carried it.
    for (change, to) in [
        ("a notice that is not B's marker", "FEDSDK-ZZZZ"),
        ("a notice that is there twice", "FEDSDK-BBBB FEDSDK-BBBB"),
    ] {
        let mut broken = requests.clone();
        broken[3] = rewritten(&requests[3], IDS[1], to);
        let why = wire_counts_broken(&broken);
        assert!(
            why.as_deref()
                .is_some_and(|why| why.starts_with("request 3")),
            "{change}: {why:?}"
        );
    }

    // The host ran the call once and never again, and the session is the one the requests name.
    assert_eq!(rig.executed.count(), 1, "nothing was run again");
    let wire: Vec<Recorded> = requests[1..].to_vec();
    assert_one_session(&wire, session.as_str().unwrap());
    assert_eq!(binding_of(&copy)["session_id"], session);

    // The ordered catalog the bridge's server listed: the host's own tool list every time (before
    // and after the restart), and the digest the binding records is that list's.
    let listed = mcp_lists(&copy);
    assert!(
        listed.len() >= 2,
        "listed before and after the restart: {listed:?}"
    );
    assert!(
        listed.iter().all(|list| list == &host_list),
        "the MCP catalog is the host's list, in its order, every time: {listed:#?}"
    );
    assert_eq!(
        binding_of(&copy)["catalog_digest"],
        sdk::effective_catalog_digest(&host_tools)
    );

    // Nothing was summarized, replaced or re-seeded.
    assert!(
        requests
            .iter()
            .all(|r| !r.body["messages"].to_string().contains("summary of")),
        "a notice is never a reason to summarize or reseed"
    );

    // The ledger: the notices the script journaled, those the core accepted, and the receipts the
    // conversation holds, before and after the restart, are the same, once each.
    let journaled: Vec<String> = journal.rows.iter().map(|r| r.notice_id.clone()).collect();
    let mut received = Vec::new();
    for (events, want) in [(&mut ledger, 2), (&mut ledger_after, 1)] {
        progress(format_args!(
            "ledger: awaiting {want} receipts; received so far: {received:?}"
        ));
        let mut seen = 0;
        while seen < want {
            let event = events.recv().await.unwrap();
            if let EventKind::Lifecycle(LifecycleEvent::HarnessNoticeDelivered {
                notification_id,
                ..
            }) = event.kind
                && let Some(notice) = store.federation_notice(notification_id).unwrap()
            {
                received.push(notice.notice_id);
                seen += 1;
                progress(format_args!(
                    "ledger: {seen}/{want} receipts in this batch; received: {received:?}"
                ));
            }
        }
    }
    assert_eq!(received, journaled, "receipts of the conversation");
    let accepted: Vec<String> = store
        .federation_notices(binding)
        .unwrap()
        .into_iter()
        .filter(|n| n.state == "accepted")
        .map(|n| n.notice_id)
        .collect();
    assert_eq!(accepted, journaled, "accepted notices");

    progress("shutdown: cancelling lead");
    restarted.cancel(lead).unwrap();
    progress("shutdown: awaiting lead termination");
    restarted.wait(lead).await.unwrap();
    progress("shutdown: settling SDK children");
    rig.settle().await;
    progress("shutdown: dropping test fixtures");
}
