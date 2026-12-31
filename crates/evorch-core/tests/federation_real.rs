//! ADR 0050, local side against a real cluster core: the product `evorch-core` runs as the
//! cluster (C) with a mock provider behind its worker, the lead's core (L) reaches it through
//! the production link, a `kubectl` script and the real relay `evorch-core connect-stdio`. What C
//! journals comes from its worker's real `lane_report`, its real close and its real inputs.
//!
//! Three records that do not read from one another must agree: what C wrote (its database, read
//! only, and the tool results its worker was given), what L accepted, and what the lead's
//! conversation received. C's progress is normally observed at the provider mock
//! (the worker's next request arrives when its tool call has finished), L's by driving rounds of
//! the link to their end.
use std::collections::BTreeSet;
use std::sync::Arc;

use event_bus::AgentRunPhase;
use evorch_core::federation::bridge::{Bridge, Flow, LinkState};
use mock_openai::{ResponseGate, ScriptedResponse, StreamingMockOpenAi};
use runtime::RunId;

#[path = "support/federation_cluster.rs"]
mod cluster;
#[path = "support/federation_lead.rs"]
mod lead;
use cluster::*;
use lead::*;

/// The mock provider the cluster's workers use, a gate that holds the answer after a scripted
/// tool call (so the call is known to have finished when the next request arrives), and the
/// arrival of requests at that gate.
struct Provider {
    mock: StreamingMockOpenAi,
}

impl Provider {
    fn new() -> Self {
        Self {
            mock: StreamingMockOpenAi::spawn_with_prompt_cache_models(
                vec![],
                vec!["mock-model".into()],
            ),
        }
    }

    /// One more turn of text, held at a gate like the one after `script_calls`.
    fn gated_text(&self) -> (ResponseGate, std::sync::mpsc::Receiver<()>) {
        let (gate, arrived) = ResponseGate::new();
        self.mock.enqueue([
            ScriptedResponse::text_stream("again", "mock-model", ["noted"]).with_gate(gate.clone()),
        ]);
        (gate, arrived)
    }

    /// The worker makes `calls` in order, one per request, then answers with text at a gate.
    /// Returns the gate and the receiver that reports the request waiting at it.
    fn script_calls(
        &self,
        calls: &[(&str, &str, serde_json::Value)],
    ) -> (ResponseGate, std::sync::mpsc::Receiver<()>) {
        let (gate, arrived) = ResponseGate::new();
        let mut script = Vec::new();
        for (index, (call_id, name, arguments)) in calls.iter().enumerate() {
            let mut response = ScriptedResponse::tool_call(
                &format!("call-{index}"),
                "mock-model",
                0,
                call_id,
                name,
                [arguments.to_string()],
            );
            if index > 0 {
                response = response.with_usage(1, 1);
            }
            script.push(response);
        }
        script.push(
            ScriptedResponse::text_stream("final", "mock-model", ["waiting"])
                .with_gate(gate.clone()),
        );
        self.mock.enqueue(script);
        (gate, arrived)
    }
}

async fn arrived(receiver: std::sync::mpsc::Receiver<()>) -> std::sync::mpsc::Receiver<()> {
    tokio::task::spawn_blocking(move || {
        receiver.recv().expect("the gate was dropped");
        receiver
    })
    .await
    .unwrap()
}

/// The lead's core with `homelab` registered as a `kubectl` cluster whose workload is `core`.
async fn lead_for(cluster: &RealCluster) -> Core {
    let remote = cluster.root.clone();
    Core::open_with(move |root| {
        format!(
            "[[federation.clusters]]\nname = \"homelab\"\nkind = \"kubectl\"\nkube_context = \"ctx\"\nnamespace = \"ns\"\ntarget = \"statefulset/evorch-core\"\ncontainer = \"core\"\nremote_config_dir = {:?}\nprojects = [{{ local = {:?}, remote = \"{REMOTE_PROJECT}\", default = true }}]\n",
            remote.to_string_lossy(),
            root.to_string_lossy()
        )
    })
    .await
}

struct World {
    provider: Provider,
    cluster: RealCluster,
    core: Core,
    lead: RunId,
    bridge: Bridge,
    link: LinkState,
    binding: String,
    lane: String,
    argv_log: std::path::PathBuf,
    tap: Tap,
}

impl World {
    /// A lead that has opened one lane through its real `lane_open`, on a real cluster core.
    async fn open() -> Self {
        Self::open_with(cluster_config).await
    }

    /// [`World::open`] on a cluster core started with the config `config` makes of the mock's URL.
    async fn open_with(config: impl FnOnce(&str) -> String) -> Self {
        let provider = Provider::new();
        let cluster = RealCluster::start(&config(&provider.mock.base_url())).await;
        let mut core = lead_for(&cluster).await;
        let (bin, argv_log) = fake_kubectl(&core.root, &cluster);
        let tap = Tap::default();
        let lead = core.start_lead();
        core.phase(lead, AgentRunPhase::Waiting).await;
        core.call(
            lead,
            "open-1",
            "lane_open",
            serde_json::json!({"brief": brief()}),
        )
        .await;
        let storage = core.boot.runtime.federation_storage().unwrap();
        let lanes = storage.federated_live_lanes(LEAD.into()).unwrap();
        assert_eq!(
            lanes.len(),
            1,
            "the project default put the lane on the cluster"
        );
        let (lane, binding) = (lanes[0].lane_id.clone(), lanes[0].binding_id.clone());
        let bridge = Bridge::new(
            storage,
            core.boot.runtime.federation_clusters().to_vec(),
            Arc::new(TapConnector::new(bin.join("kubectl"), tap.clone())),
            core.boot.runtime.federation_wake_handle(),
            Arc::new(|| {}),
        );
        Self {
            provider,
            cluster,
            core,
            lead,
            bridge,
            link: LinkState::default(),
            binding,
            lane,
            argv_log,
            tap,
        }
    }

    /// Rounds of the link until it has nothing left to read or send.
    async fn settle(&mut self) {
        for _ in 0..12 {
            if self.bridge.round(&self.binding, &mut self.link).await == Flow::Idle {
                return;
            }
        }
        panic!("the link did not settle");
    }

    /// Rounds of the link until it has accepted every row the cluster has journaled (read from
    /// the cluster's own database), which a round that only sent an operation has not.
    async fn catch_up(&mut self) {
        let head = self.cluster.journal().len() as u64;
        for _ in 0..12 {
            let binding = self
                .core
                .boot
                .runtime
                .federation_storage()
                .unwrap()
                .federation_binding(self.binding.clone())
                .unwrap()
                .unwrap();
            if binding.cursor >= head {
                return;
            }
            self.bridge.round(&self.binding, &mut self.link).await;
        }
        panic!("the link did not catch up with the cluster");
    }
}

/// The provider requests the cluster's workers made, without the catalogue reads.
fn completions(provider: &Provider) -> Vec<mock_openai::RecordedRequest> {
    provider
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .collect()
}

/// What the worker was told by its tools, in the order of the whole conversation of `request`.
fn tool_results(request: &mock_openai::RecordedRequest) -> Vec<serde_json::Value> {
    request.body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            let text = match &m["content"] {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))
        })
        .collect()
}

impl World {
    /// The notices L accepted for the lane's binding, `(notice id, kind, state)` in journal order.
    fn accepted(&self) -> Vec<(String, String, String)> {
        let storage = self.core.boot.runtime.federation_storage().unwrap();
        let mut notices = storage.federation_notices(self.binding.clone()).unwrap();
        notices.retain(|n| n.stream != "local");
        notices.sort_by_key(|n| n.seq);
        notices
            .into_iter()
            .map(|n| (n.notice_id, n.kind, n.state))
            .collect()
    }

    /// The lane as L holds it.
    fn lane_state(&self) -> storage::federation_link::FedLane {
        self.core
            .boot
            .runtime
            .federation_storage()
            .unwrap()
            .federated_lane(self.lane.clone())
            .unwrap()
            .unwrap()
    }
}

// Given: a lead that opened a lane on a real cluster core whose worker reports progress, Ready and
//        a failure, and a user of the cluster who types into the lane
// When: the link reads what the cluster journaled and the lead closes the lane, after which the
//       cluster's user types again
// Then: the cluster's database, the notices this core accepted and the lead's receipts agree on
//       every notice, each once, the Ready carrying the report_seq the worker was told and the
//       Closed the close_id the cluster answered; the close was applied once and ended the
//       relationship, so the later input journals nothing and wakes nobody; the relay was started
//       with the production argv and nothing of the lead's conversation reached the cluster
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn the_cluster_the_link_and_the_conversation_keep_the_same_ledger_with_a_real_cluster() {
    let mut w = World::open().await;
    let artifact = serde_json::json!({"kind": "sha256", "value": "a".repeat(64)});
    let (first, arrivals) = w.provider.script_calls(&[
        ("report-1", "lane_report", serde_json::json!({"status": "working", "summary": "half way"})),
        ("report-2", "lane_report", serde_json::json!({"status": "failed", "summary": "the check failed", "reason_code": "check"})),
        ("report-3", "lane_report", serde_json::json!({"status": "ready", "summary": "done", "artifact_revision": artifact, "artifact_refs": typed_refs()})),
    ]);
    w.settle().await;
    let arrivals = arrived(arrivals).await;
    first.release();
    // The user of the cluster types into the lane; the worker takes it in a turn of its own.
    let human = w.cluster.human().await;
    let (second, arrivals_two) = w.provider.gated_text();
    w.cluster
        .human_input(&human, "typed-1", "please look again")
        .await;
    let _arrivals_two = arrived(arrivals_two).await;
    drop(arrivals);
    w.catch_up().await;
    w.core.present_all(w.lead).await;

    // What the worker was told by its tools: the sequences the reports must carry.
    let requests = completions(&w.provider);
    let told: Vec<serde_json::Value> = tool_results(requests.last().unwrap());
    let seqs: Vec<(String, u64)> = told
        .iter()
        .filter_map(|r| Some((r["status"].as_str()?.to_owned(), r["report_seq"].as_u64()?)))
        .collect();
    assert_eq!(
        seqs,
        [
            ("working".to_owned(), 1),
            ("failed".to_owned(), 2),
            ("ready".to_owned(), 3)
        ]
    );

    // C's record, read from its database.
    let journal = w.cluster.journal();
    let kinds: Vec<&str> = journal.iter().map(|r| r.2.as_str()).collect();
    assert_eq!(
        kinds,
        ["milestone", "failed", "ready", "intervention"],
        "{journal:?}"
    );
    let ids: Vec<String> = journal.iter().map(|r| r.1.clone()).collect();
    // L's record: the same notices, each accepted once, in order.
    let accepted = w.accepted();
    assert_eq!(
        accepted.iter().map(|n| n.0.clone()).collect::<Vec<_>>(),
        ids
    );
    assert!(accepted.iter().all(|n| n.2 == "accepted"));
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    let notices = storage.federation_notices(w.binding.clone()).unwrap();
    let body_of = |id: &str| -> serde_json::Value {
        let n = notices.iter().find(|n| n.notice_id == id).unwrap();
        serde_json::from_str(&n.body_json).unwrap()
    };
    let ready = body_of(&ids[2]);
    assert_eq!(ready["report"]["report_seq"], 3);
    assert_eq!(ready["report"]["artifact_refs"], typed_refs());
    // The lead's record: each presented once, with its receipt (a milestone at most once).
    let received = w.core.received(&w.binding);
    for id in &ids {
        assert_eq!(received.get(id), Some(&1), "{id}: {received:?}");
    }

    // The lead closes on the lane's current values: the user's input after the Ready moved its
    // request revision, which the Ready notice could not know.
    w.settle().await;
    let current = w
        .lane_state()
        .current
        .expect("the cluster's current values were read");
    assert_eq!(current["latest_report"]["report_seq"], 3);
    assert_eq!(current["latest_report"]["artifact_refs"], typed_refs());
    let lead_view = w.lead;
    w.core
        .call(lead_view, "list-1", "lane_list", serde_json::json!({}))
        .await;
    let seen = w.core.conversation(lead_view);
    assert!(
        seen.contains("pull_request") && seen.contains("turtton/evorch"),
        "the lead's lane_list shows the typed references: {seen}"
    );
    let lead = w.lead;
    w.core
        .call(
            lead,
            "close-1",
            "lane_close",
            serde_json::json!({
                "lane_id": w.lane.clone(), "ready_seq": 3,
                "expected_management_revision": current["management_revision"],
                "expected_request_revision": current["request_revision"], "note": "accepted"
            }),
        )
        .await;
    assert!(w.core.conversation(lead).contains("queued"));
    assert_eq!(
        w.lane_state().state,
        storage::federation_link::FedLaneState::Open,
        "a queued close does not close the lane here"
    );
    w.settle().await;
    w.catch_up().await;
    w.core.present_all(lead).await;
    second.release();

    assert_eq!(
        w.lane_state().state,
        storage::federation_link::FedLaneState::Closed,
        "{}",
        w.dump()
    );
    let journal = w.cluster.journal();
    let kinds: Vec<(&str, bool)> = journal.iter().map(|r| (r.2.as_str(), r.3)).collect();
    assert_eq!(
        kinds,
        [
            ("milestone", false),
            ("failed", false),
            ("ready", false),
            ("intervention", false),
            ("closed", true)
        ],
        "the close wrote the one terminal row, and nothing follows it"
    );
    let ids: Vec<String> = journal.iter().map(|r| r.1.clone()).collect();
    assert_eq!(
        w.accepted().into_iter().map(|n| n.0).collect::<Vec<_>>(),
        ids,
        "L accepted what C journaled, each once, in order"
    );
    let received = w.core.received(&w.binding);
    for id in &ids {
        assert_eq!(received.get(id), Some(&1), "{id}: {received:?}");
    }
    assert_eq!(w.cluster.closes(), 1, "the cluster applied the close once");
    // The close id the cluster answered is the one its Closed notice carries.
    let answered = storage
        .federation_outbound(
            w.binding.clone(),
            format!(
                "close:{}:3:{}:{}",
                w.lane, current["management_revision"], current["request_revision"]
            ),
        )
        .unwrap()
        .unwrap();
    let answered: serde_json::Value = serde_json::from_str(&answered.result_json.unwrap()).unwrap();
    let closed = storage
        .federation_notices(w.binding.clone())
        .unwrap()
        .into_iter()
        .find(|n| n.kind == "closed")
        .unwrap();
    assert!(
        closed
            .body_json
            .contains(answered["body"]["close_id"].as_str().unwrap()),
        "{} / {answered}",
        closed.body_json
    );

    // After the close the cluster's user types again: the lane works, nothing more is journaled
    // and the lead is not woken.
    let asked = w.core.model.texts.lock().unwrap()[&lead.to_string()].len();
    let (third, arrivals_three) = w.provider.gated_text();
    w.cluster
        .human_input(&human, "typed-2", "one more thing")
        .await;
    let _arrivals_three = arrived(arrivals_three).await;
    third.release();
    w.settle().await;
    assert_eq!(w.cluster.journal().len(), 5);
    assert_eq!(
        w.core.model.texts.lock().unwrap()[&lead.to_string()].len(),
        asked
    );

    // Closing ended the relationship: another instruction is refused by L, never sent.
    w.core
        .call(
            lead,
            "send-1",
            "lane_send",
            serde_json::json!({"operation_id": "op-late", "message": "more", "targets": [{"lane_id": w.lane, "expected_management_revision": 1, "expected_brief_revision": 1}]}),
        )
        .await;
    assert!(w.core.conversation(lead).contains("federation_ended"));

    // The relay was always started as `kubectl exec` would start it, nothing else.
    let expected = format!(
        "--context ctx --namespace ns exec -i statefulset/evorch-core -c core -- evorch-core connect-stdio --config-dir {}",
        w.cluster.root.display()
    );
    let argv = std::fs::read_to_string(&w.argv_log).unwrap();
    assert!(argv.lines().count() >= 1);
    assert!(argv.lines().all(|line| line == expected), "{argv}");
    // What the link put on the wire to the cluster is the requests of the protocol and their
    // values only: the brief, the instruction, the answer, the close note and identifiers. It is
    // taken where the link sends, before the relay, so a field the cluster ignored would show.
    let fields = |kind: &str| -> Vec<BTreeSet<String>> {
        w.tap
            .requests(kind)
            .iter()
            .map(|request| {
                let payload = request.get("payload").unwrap_or(request);
                payload.as_object().unwrap().keys().cloned().collect()
            })
            .collect()
    };
    let set = |keys: &[&str]| {
        keys.iter()
            .map(|k| (*k).to_owned())
            .collect::<BTreeSet<_>>()
    };
    let common = ["peer_id", "expected_instance", "op_id"];
    let with = |more: &[&str]| set(&[&common[..], more].concat());
    for (kind, expected) in [
        (
            "open_lane",
            with(&["local_lane_id", "remote_project_id", "brief_json"]),
        ),
        (
            "close_lane",
            with(&[
                "remote_lane_id",
                "ready_seq",
                "expected_management_revision",
                "expected_request_revision",
                "note",
            ]),
        ),
    ] {
        let seen = fields(kind);
        assert!(!seen.is_empty(), "the link sent a {kind}");
        assert!(
            seen.iter().all(|keys| keys == &expected),
            "{kind}: {seen:?}"
        );
    }
    let open = &w.tap.requests("open_lane")[0];
    let open = open.get("payload").unwrap_or(open);
    assert_eq!(open["remote_project_id"], REMOTE_PROJECT);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(open["brief_json"].as_str().unwrap()).unwrap(),
        brief(),
        "the brief the lead wrote, and nothing around it"
    );
    let on_the_wire = w
        .tap
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|(_, request)| request.to_string())
        .collect::<String>();
    assert!(
        !on_the_wire.contains("coordinate") && !on_the_wire.contains("\"lead\""),
        "no conversation, history or thread of the lead is sent: {on_the_wire}"
    );
    // And what the cluster's worker was given is the brief, never the lead's conversation.
    let leaked: BTreeSet<bool> = w
        .provider
        .mock
        .recorded_requests()
        .iter()
        .map(|r| {
            let text = r.body.to_string();
            text.contains("coordinate") || text.contains("\"lead\"")
        })
        .collect();
    assert_eq!(leaked, BTreeSet::from([false]));
    assert!(
        completions(&w.provider)[0]
            .body
            .to_string()
            .contains("an independent deliverable"),
        "the brief reached the worker"
    );
}

impl World {
    /// L's outbound operations and C's journal, for a failing assertion's message.
    fn dump(&self) -> String {
        let conn = rusqlite::Connection::open(self.core.root.join("evorch-events.db")).unwrap();
        let mut statement = conn
            .prepare("SELECT op_id,kind,state,attempted,result_json FROM federation_outbound")
            .unwrap();
        let ops: Vec<String> = statement
            .query_map([], |r| {
                Ok(format!(
                    "{:?}",
                    (
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<String>>(4)?
                    )
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        format!("outbound {ops:#?}\njournal {:?}", self.cluster.journal())
    }
}

// Given: a lane whose worker reported the same Ready twice, so the cluster has a newer report and no
//        new notice
// When: the lead closes on the values of the one Ready notice it has
// Then: the cluster refuses the close as stale and the lead is told with the current values; the
//       close on those values is applied, once
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_close_on_a_stale_ready_is_refused_with_the_current_values_and_then_applies() {
    let mut w = World::open().await;
    let artifact = serde_json::json!({"kind": "sha256", "value": "b".repeat(64)});
    let (gate, arrivals) = w.provider.script_calls(&[
        ("report-1", "lane_report", serde_json::json!({"status": "ready", "summary": "first", "artifact_revision": artifact})),
        ("report-2", "lane_report", serde_json::json!({"status": "ready", "summary": "again", "artifact_revision": artifact})),
    ]);
    w.settle().await;
    let _arrivals = arrived(arrivals).await;
    w.catch_up().await;
    w.settle().await;
    w.core.present_all(w.lead).await;
    gate.release();

    let journal = w.cluster.journal();
    assert_eq!(
        journal.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(),
        ["ready"],
        "the same artifact reported again is not a new notice"
    );
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    let notice = storage
        .federation_notices(w.binding.clone())
        .unwrap()
        .into_iter()
        .find(|n| n.kind == "ready")
        .unwrap();
    let ready: serde_json::Value = serde_json::from_str(&notice.body_json).unwrap();
    assert_eq!(ready["report"]["report_seq"], 1);
    let current = w.lane_state().current.unwrap();
    assert_eq!(
        current["latest_report"]["report_seq"], 2,
        "the cluster's value is newer"
    );

    let lead = w.lead;
    let close = |call: &str, seq: u64, state: &serde_json::Value| {
        serde_json::json!({
            "lane_id": call, "ready_seq": seq,
            "expected_management_revision": state["management_revision"],
            "expected_request_revision": state["request_revision"], "note": "accepted"
        })
    };
    let lane = w.lane.clone();
    w.core
        .call(lead, "close-old", "lane_close", close(&lane, 1, &ready))
        .await;
    w.settle().await;
    w.core.present_all(lead).await;
    assert_eq!(w.cluster.closes(), 0, "{}", w.dump());
    let op = storage
        .federation_outbound(
            w.binding.clone(),
            format!(
                "close:{lane}:1:{}:{}",
                ready["management_revision"], ready["request_revision"]
            ),
        )
        .unwrap()
        .unwrap();
    assert_eq!(op.state, "rejected");
    assert!(op.result_json.unwrap().contains("stale_ready"));
    assert!(
        w.core.conversation(lead).contains("op_rejected"),
        "the lead was told the operation was refused"
    );

    let current = w.lane_state().current.unwrap();
    assert_eq!(current["latest_report"]["report_seq"], 2);
    w.core
        .call(lead, "close-new", "lane_close", close(&lane, 2, &current))
        .await;
    w.settle().await;
    w.catch_up().await;
    w.core.present_all(lead).await;
    assert_eq!(w.cluster.closes(), 1);
    assert_eq!(
        w.lane_state().state,
        storage::federation_link::FedLaneState::Closed
    );
    assert_eq!(
        w.cluster
            .journal()
            .iter()
            .map(|r| r.2.as_str())
            .collect::<Vec<_>>(),
        ["ready", "closed"]
    );
}

fn ask_user(title: &str, questions: &[&str]) -> (&'static str, &'static str, serde_json::Value) {
    (
        "ask-1",
        "ask_user",
        serde_json::json!({
            "title": title,
            "questions": questions.iter().map(|q| serde_json::json!({
                "heading": q, "body": format!("{q}?"), "options": ["left", "right"], "blocking": true
            })).collect::<Vec<_>>()
        }),
    )
}

impl World {
    /// The lead reads its questions (`lane_questions`) and returns what the tool answered.
    async fn lead_questions(&mut self, call_id: &str) -> serde_json::Value {
        let lead = self.lead;
        self.core
            .call(lead, call_id, "lane_questions", serde_json::json!({}))
            .await;
        serde_json::from_str(&tool_result_text(&self.core.conversation(lead), call_id)).unwrap()
    }

    /// The lead's `lane_answer` and the text of what the tool answered.
    async fn lead_answers(&mut self, call_id: &str, input: serde_json::Value) -> String {
        let lead = self.lead;
        self.core.call(lead, call_id, "lane_answer", input).await;
        tool_result_text(&self.core.conversation(lead), call_id)
    }
}

// Given: a worker on a real cluster that asks a group of two blocking questions, and a lead that
//        has ended its turn
// When: the lead answers with a group that does not exist, with a stale routing revision, and then
//       with the right group and revisions
// Then: no one else's group is touched and the worker stays blocked until the cluster has resolved
//       the right one, all of it without a person acting for the lead; the worker resumes with
//       exactly the answers given, and the cluster applied the answer once
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_lead_answers_the_group_of_a_real_worker_and_only_that_group() {
    let mut w = World::open().await;
    let (gate, arrivals) = w
        .provider
        .script_calls(&[ask_user("which way", &["first", "second"])]);
    w.settle().await;
    let arrivals = arrived(arrivals).await;
    gate.release();
    drop(arrivals);
    w.catch_up().await;
    w.core.present_all(w.lead).await;

    let listed = w.lead_questions("questions-1").await;
    let questions = listed["questions"].as_array().unwrap();
    assert_eq!(questions.len(), 2);
    let group = questions[0]["group_id"].as_str().unwrap().to_owned();
    let routing = questions[0]["routing_revision"].as_u64().unwrap();
    let management = questions[0]["management_revision"].as_u64().unwrap();
    let answers: Vec<serde_json::Value> = questions
        .iter()
        .enumerate()
        .map(|(n, q)| serde_json::json!({"question_id": q["id"], "text": format!("answer-{n}")}))
        .collect();
    let answer = |group: &str, routing: u64, op: &str| {
        serde_json::json!({
            "group_id": group, "management_revision": management, "routing_revision": routing,
            "operation_id": op, "action": {"kind": "answer", "answers": answers}
        })
    };

    let unknown = w
        .lead_answers(
            "answer-unknown",
            answer("no-such-group", routing, "op-unknown"),
        )
        .await;
    assert!(unknown.contains("unknown_group"), "{unknown}");
    let stale = w
        .lead_answers("answer-stale", answer(&group, routing + 1, "op-stale"))
        .await;
    assert!(stale.contains("queued"), "{stale}");
    w.settle().await;
    w.core.present_all(w.lead).await;
    assert_eq!(
        w.cluster.applied_ops("op-stale"),
        0,
        "refused before any effect"
    );
    assert!(w.core.conversation(w.lead).contains("op_rejected"));
    assert_eq!(
        w.provider
            .mock
            .recorded_requests()
            .iter()
            .filter(|r| r.path.ends_with("/chat/completions"))
            .count(),
        2,
        "the worker is still blocked: it has made no request since its turn ended"
    );

    let (resumed, resumed_at) = w.provider.gated_text();
    let right = w
        .lead_answers("answer-right", answer(&group, routing, "op-right"))
        .await;
    assert!(right.contains("queued"), "{right}");
    w.settle().await;
    let _resumed_at = arrived(resumed_at).await;
    resumed.release();

    let requests = completions(&w.provider);
    let said = requests.last().unwrap().body["messages"].to_string();
    assert!(
        said.contains("answer-0") && said.contains("answer-1"),
        "the resumed worker was given the answers"
    );
    assert!(
        !completions(&w.provider)[1].body["messages"]
            .to_string()
            .contains("answer-0")
    );
    assert_eq!(w.cluster.applied_ops("op-right"), 1);
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    assert!(
        storage
            .federated_question_group(LEAD.into(), group.clone())
            .unwrap()
            .is_none(),
        "the group is closed here once the cluster confirmed it"
    );
    let op = storage
        .federation_outbound(w.binding.clone(), "op-right".into())
        .unwrap()
        .unwrap();
    assert_eq!(op.state, "done");
}

// Given: a worker on a real cluster that asks one blocking question, and a lead that routes it to the
//        user of the cluster
// When: the cluster's user answers it in the cluster's UI, with the worker's requester running
//       (live), and again after the cluster core was killed and started again (recovered)
// Then: the question shows in the UI as routed by the lead, with its note; the answer reaches the
//       same requester, which resumes with it; the cluster's journal says the user answered, and
//       the lead receives that once
async fn route_to_user_then_user_answers(recover: bool) {
    let mut w = World::open().await;
    let (gate, arrivals) = w
        .provider
        .script_calls(&[ask_user("which way", &["first"])]);
    w.settle().await;
    let arrivals = arrived(arrivals).await;
    gate.release();
    drop(arrivals);
    w.catch_up().await;
    w.core.present_all(w.lead).await;
    let listed = w.lead_questions("questions-1").await;
    let question = &listed["questions"][0];
    let route = serde_json::json!({
        "group_id": question["group_id"], "management_revision": question["management_revision"],
        "routing_revision": question["routing_revision"], "operation_id": "op-route",
        "action": {"kind": "route_to_user", "note": "this needs the user's permission"}
    });
    let routed = w.lead_answers("route-1", route).await;
    assert!(routed.contains("queued"), "{routed}");
    w.settle().await;
    assert_eq!(w.cluster.applied_ops("op-route"), 1);

    if recover {
        w.cluster.kill().await;
        w.cluster.restart(None).await;
        w.link = LinkState::default();
    }
    let human = w.cluster.human().await;
    let pending = w.cluster.user_questions(&human).await;
    assert_eq!(
        pending.len(),
        1,
        "the user of the cluster holds the question"
    );
    assert!(pending[0].routed_by_lead);
    assert_eq!(
        pending[0].lead_note.as_deref(),
        Some("this needs the user's permission")
    );
    let (resumed, resumed_at) = w.provider.gated_text();
    let group = pending[0].group.id.to_string();
    w.cluster
        .user_answers(&human, &group, &[(&pending[0], "the user says left")])
        .await;
    let _resumed_at = arrived(resumed_at).await;
    resumed.release();
    assert!(
        completions(&w.provider).last().unwrap().body["messages"]
            .to_string()
            .contains("the user says left"),
        "the same requester resumed with the user's answer"
    );
    w.catch_up().await;
    w.core.present_all(w.lead).await;

    let journal = w.cluster.journal();
    let answered: Vec<&(i64, String, String, bool)> =
        journal.iter().filter(|r| r.2 == "user_answered").collect();
    assert_eq!(answered.len(), 1, "{journal:?}");
    assert_eq!(
        w.accepted()
            .iter()
            .filter(|n| n.1 == "user_answered")
            .map(|n| n.0.clone())
            .collect::<Vec<_>>(),
        [answered[0].1.clone()]
    );
    assert_eq!(w.core.received(&w.binding).get(&answered[0].1), Some(&1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_question_routed_to_the_user_is_answered_in_the_cluster_ui_and_the_live_requester_resumes()
 {
    route_to_user_then_user_answers(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_question_routed_to_the_user_is_answered_after_the_cluster_restarted_and_the_recovered_requester_resumes()
 {
    route_to_user_then_user_answers(true).await;
}

// Given: a cluster core that cannot admit a worker (no provider is configured), and a lead that opens a lane
// When: the cluster core is started again with a provider
// Then: the open is applied and the lane exists but did not start; the lead is told by a start_failed
//       notice the cluster journaled once; after the restart the lane starts, exactly once, and
//       that does not journal another failure
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_lane_that_could_not_start_is_started_once_when_the_cluster_can_admit_it() {
    let mut w = World::open_with(|_| cluster_config_without_provider()).await;
    w.settle().await;
    // Open's reply does not wait for provider admission. With no provider there is
    // no mock request, and the subprocess's pull-only journal offers no change signal.
    // Drive the real link until L accepts a row; the runner owns hang detection.
    let mut poll = tokio::time::interval(std::time::Duration::from_millis(50));
    while w.accepted().is_empty() {
        poll.tick().await;
        let flow = w.bridge.round(&w.binding, &mut w.link).await;
        assert!(matches!(flow, Flow::Idle | Flow::More), "{flow:?}");
    }
    w.core.present_all(w.lead).await;
    let journal = w.cluster.journal();
    assert_eq!(
        journal.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(),
        ["start_failed"],
        "{journal:?}"
    );
    assert_eq!(w.cluster.lanes().len(), 1, "the lane exists on the cluster");
    assert!(completions(&w.provider).is_empty(), "no worker ran");
    let failed = journal[0].1.clone();
    assert_eq!(
        w.accepted().iter().map(|n| n.0.clone()).collect::<Vec<_>>(),
        std::slice::from_ref(&failed)
    );
    assert_eq!(w.core.received(&w.binding).get(&failed), Some(&1));
    let notices = w
        .core
        .boot
        .runtime
        .federation_storage()
        .unwrap()
        .federation_notices(w.binding.clone())
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&notices[0].body_json).unwrap();
    assert_eq!(body["retryable"], true, "{body}");

    let (gate, arrivals) = w.provider.gated_text();
    let config = cluster_config(&w.provider.mock.base_url());
    w.cluster.restart(Some(&config)).await;
    w.link = LinkState::default();
    let _arrivals = arrived(arrivals).await;
    gate.release();
    assert_eq!(
        completions(&w.provider).len(),
        1,
        "one worker, started once"
    );
    assert_eq!(w.cluster.lanes().len(), 1);
    w.settle().await;
    assert_eq!(
        w.cluster.journal().len(),
        1,
        "starting later journals nothing more"
    );
}

// Given: a lane whose worker reported Ready, and a close the lead asks for through its tool
// When: the real cluster core applies the close (and writes the terminal row), the reply is lost
//       on the way back, and the link reconnects, reading the terminal row before it sends again
// Then: the close was applied once however often it was sent; the retry is answered with the
//       result the cluster stored, which names the cluster's one close; the lane ends with that
//       one terminal row
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_close_whose_reply_was_lost_is_answered_from_the_stored_result_after_the_terminal_row() {
    let mut w = World::open().await;
    let artifact = serde_json::json!({"kind": "sha256", "value": "c".repeat(64)});
    let (gate, arrivals) = w.provider.script_calls(&[(
        "report-1",
        "lane_report",
        serde_json::json!({"status": "ready", "summary": "done", "artifact_revision": artifact}),
    )]);
    w.settle().await;
    let _arrivals = arrived(arrivals).await;
    w.catch_up().await;
    w.settle().await;
    w.core.present_all(w.lead).await;
    gate.release();
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    let ready: serde_json::Value = serde_json::from_str(
        &storage
            .federation_notices(w.binding.clone())
            .unwrap()
            .into_iter()
            .find(|n| n.kind == "ready")
            .unwrap()
            .body_json,
    )
    .unwrap();

    let lead = w.lead;
    let lane = w.lane.clone();
    w.core
        .call(
            lead,
            "close-1",
            "lane_close",
            serde_json::json!({
                "lane_id": lane, "ready_seq": 1,
                "expected_management_revision": ready["management_revision"],
                "expected_request_revision": ready["request_revision"], "note": "accepted"
            }),
        )
        .await;
    let op_id = format!(
        "close:{lane}:1:{}:{}",
        ready["management_revision"], ready["request_revision"]
    );
    w.tap
        .lose_close_reply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        w.bridge.round(&w.binding, &mut w.link).await,
        Flow::Failed,
        "the reply of an applied close was lost"
    );
    assert_eq!(w.cluster.closes(), 1, "the cluster applied the close");
    assert_eq!(
        storage
            .federation_outbound(w.binding.clone(), op_id.clone())
            .unwrap()
            .unwrap()
            .state,
        "pending",
        "the lead's link does not know that yet"
    );

    // Reconnected, the link reads what the cluster journaled (the terminal row) and only then sends
    // the close again.
    w.settle().await;
    w.catch_up().await;
    w.core.present_all(lead).await;
    assert_eq!(
        w.cluster.closes(),
        1,
        "applied once however often it was sent"
    );
    assert_eq!(w.cluster.applied_ops(&op_id), 1);
    let sent: Vec<String> = w
        .tap
        .requests("close_lane")
        .iter()
        .map(|r| {
            r.get("payload").unwrap_or(r)["op_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        sent,
        [op_id.clone(), op_id.clone()],
        "the same operation was sent again"
    );
    let op = storage
        .federation_outbound(w.binding.clone(), op_id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(op.state, "done");
    let answered: serde_json::Value =
        serde_json::from_str(op.result_json.as_ref().unwrap()).unwrap();
    let stored: serde_json::Value =
        serde_json::from_str(&w.cluster.stored_result(&op_id).unwrap()).unwrap();
    assert_eq!(answered["applied"], true);
    assert_eq!(
        answered["body"], stored,
        "the answer to the retry is the result the cluster stored"
    );
    let close_id = &w.cluster.close_ids()[0];
    assert_eq!(stored["close_id"], close_id.as_str());
    assert_eq!(
        w.cluster
            .journal()
            .iter()
            .filter(|r| r.3)
            .map(|r| r.2.as_str())
            .collect::<Vec<_>>(),
        ["closed"],
        "one terminal row"
    );
    assert_eq!(
        w.lane_state().state,
        storage::federation_link::FedLaneState::Closed
    );
}

// Given: a cluster core stopped after its open transaction committed (the proxy, the lane with its
//        start seed, the relationship and the open's receipt) and before the lane's root was
//        started; the lead's link has not yet reached it
// When: the cluster core starts, and the lead's link then sends its open
// Then: the startup scan starts the lane's root exactly once; the open is answered from the
//       receipt the transaction wrote (same lane, nothing created again); no start failure is
//       journaled; and the lead's lane is open on that lane
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_lane_whose_open_committed_before_its_start_is_started_once_by_the_startup_scan() {
    let mut w = World::open().await;
    w.cluster.stop().await;

    // The lead's open, as its outbox holds it.
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    let open = storage
        .federation_next_ops(w.binding.clone(), 1)
        .unwrap()
        .remove(0);
    let payload: serde_json::Value = serde_json::from_str(&open.payload_json).unwrap();
    let peer = storage.federation_link_peer_id().unwrap();
    let remote_project = payload["remote_project_id"].as_str().unwrap().to_owned();
    let brief_json = payload["brief_json"].as_str().unwrap().to_owned();

    // The cluster core's own open transaction, run on its stopped database: the state a stop
    // between that commit and the start leaves behind.
    let run_id = runtime::RunId::new(9001);
    let db = storage::Storage::open(storage::StorageConfig {
        db_path: w.cluster.root.join("evorch-events.db"),
        ..Default::default()
    })
    .unwrap();
    let cluster_db = db.handle();
    let instance = cluster_db
        .federation_register_peer(peer.clone(), 1)
        .unwrap()
        .instance_id;
    let hash = {
        use sha2::{Digest, Sha256};
        let parts = ("open_lane", &w.lane, &remote_project, &brief_json);
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_string(&parts).unwrap().as_bytes())
        )
    };
    let opened = cluster_db
        .federation_open_lane(storage::federation::FederatedOpen {
            context: storage::federation::OpContext {
                peer_id: peer.clone(),
                expected_instance: instance.clone(),
                op_id: open.op_id.clone(),
                request_hash: hash,
                at_ns: 10,
            },
            local_lane_id: w.lane.clone(),
            lane: storage::lanes::NewLane {
                lane_id: format!("lane-{run_id}"),
                thread_id: format!("lane-thread-{run_id}"),
                origin_thread_id: storage::federation::proxy_thread_id(&peer),
                origin_run_id: storage::federation::external_run_id(&peer),
                creation_key: open.op_id.clone(),
                brief: serde_json::from_str(&brief_json).unwrap(),
                start_seed:
                    serde_json::json!({"run_id": run_id, "project_root": w.cluster.project})
                        .to_string(),
                project_id: Some(remote_project.clone()),
                project_root: Some(w.cluster.project.to_string_lossy().into_owned()),
                title: Some("an independent deliverable".into()),
                at_ns: 10,
            },
        })
        .unwrap();
    assert!(opened.outcome.applied);
    assert!(
        opened.lane.is_some_and(|lane| !lane.is_started()),
        "the root was not started"
    );
    drop(cluster_db);
    db.close();

    let (gate, arrivals) = w.provider.gated_text();
    w.cluster.restart(None).await;
    let _arrivals = arrived(arrivals).await;
    gate.release();
    assert_eq!(
        completions(&w.provider).len(),
        1,
        "one worker, started once"
    );

    w.settle().await;
    w.catch_up().await;
    assert_eq!(w.cluster.lanes().len(), 1, "no second lane was created");
    assert_eq!(w.cluster.applied_ops(&open.op_id), 1);
    assert!(
        w.cluster.journal().iter().all(|r| r.2 != "start_failed"),
        "{:?}",
        w.cluster.journal()
    );
    let state = w.lane_state();
    assert_eq!(state.state, storage::federation_link::FedLaneState::Open);
    assert_eq!(
        state.remote_lane_id.as_deref(),
        Some(w.cluster.lanes()[0].as_str())
    );
    let answered = storage
        .federation_outbound(w.binding.clone(), open.op_id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(answered.state, "done");
    assert_eq!(w.cluster.applied_ops(&open.op_id), 1);
}

/// The body of the one Closed notice in the lead's conversation, exactly as presented.
fn presented_closed_body(conversation: &str) -> String {
    let messages: Vec<serde_json::Value> = serde_json::from_str(conversation).unwrap();
    let bodies: Vec<&str> = messages
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter_map(|block| block["text"].as_str())
        .filter(|text| text.starts_with("[harness-notice kind=federation_closed "))
        .map(|text| text.splitn(3, '\n').nth(2).unwrap())
        .collect();
    assert_eq!(bodies.len(), 1, "{conversation}");
    bodies[0].to_owned()
}

const SUPPLEMENT: &str = "SUPPLEMENT-ON-CLUSTER keep going";

/// A cluster lane whose worker reported Ready and is still in the request after it, so the lead's
/// instruction, which the cluster accepted, has not reached the lane.
struct Undelivered {
    w: World,
    worker: ResponseGate,
    /// What `lane_send` was called with, to call it again.
    send: serde_json::Value,
}

impl Undelivered {
    async fn open(refs: serde_json::Value) -> Self {
        let mut w = World::open().await;
        let artifact = serde_json::json!({"kind": "sha256", "value": "d".repeat(64)});
        let (worker, arrivals) = w.provider.script_calls(&[(
            "report-1",
            "lane_report",
            serde_json::json!({"status": "ready", "summary": "done", "artifact_revision": artifact, "artifact_refs": refs}),
        )]);
        w.settle().await;
        let _arrivals = arrived(arrivals).await;
        w.catch_up().await;
        w.settle().await;
        w.core.present_all(w.lead).await;
        let current = w
            .lane_state()
            .current
            .expect("the cluster's current values were read");
        let send = serde_json::json!({
            "operation_id": "op-a",
            "message": SUPPLEMENT,
            "targets": [{
                "lane_id": w.lane,
                "expected_management_revision": current["management_revision"],
                "expected_brief_revision": current["brief_revision"],
            }],
        });
        let lead = w.lead;
        w.core.call(lead, "send-a", "lane_send", send.clone()).await;
        let queued: serde_json::Value =
            serde_json::from_str(&tool_result_text(&w.core.conversation(lead), "send-a")).unwrap();
        // A lane on a cluster tells the state of the operation, not of delivery, and the note
        // under it says that a missing `delivery` says nothing about delivery.
        assert_eq!(queued["results"][0]["status"], "queued", "{queued}");
        assert!(queued["results"][0].get("delivery").is_none(), "{queued}");
        assert!(
            queued["note"]
                .as_str()
                .unwrap()
                .contains("Where an entry carries a non-null `delivery`"),
            "{queued}"
        );
        w.settle().await;
        assert_eq!(
            w.cluster.applied_ops(&format!("op-a:{}", w.lane)),
            1,
            "the cluster accepted the instruction: {}",
            w.dump()
        );
        Self { w, worker, send }
    }

    /// The worker's held request ends and the cluster's user writes to the lane: what the worker
    /// is sent from then on never holds the instruction.
    async fn lane_never_receives_it(self) -> World {
        let human = self.w.cluster.human().await;
        let (next, arrivals) = self.w.provider.gated_text();
        self.worker.release();
        self.w
            .cluster
            .human_input(&human, "typed-after-close", "anything left?")
            .await;
        let _arrivals = arrived(arrivals).await;
        let requests = completions(&self.w.provider);
        assert!(requests.len() >= 3, "the lane was asked again");
        for request in &requests {
            assert!(
                !request.body.to_string().contains(SUPPLEMENT),
                "{}",
                request.body
            );
        }
        next.release();
        self.w
    }
}

// Given: a cluster lane with an instruction of its lead that it has not received, and a Ready and
//        a note large enough that the closed record exceeds what a lead's conversation presents
// When: a person on the cluster closes the lane, and the lead then sends again
// Then: the lead's closed notice is not cut off and counts the withdrawn instruction; the lane
//       never receives it; a new send is refused as ended, and the first one replays its result
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_close_by_a_person_on_the_cluster_withdraws_the_instruction_and_tells_the_lead() {
    let refs: Vec<serde_json::Value> = (0..8)
        .map(|i| serde_json::json!({"kind": "path", "path": format!("{i}{}", "p".repeat(240))}))
        .collect();
    let mut lane = Undelivered::open(refs.into()).await;
    let human = lane.w.cluster.human().await;
    lane.w
        .cluster
        .close_by_person(&human, 1, &"\"".repeat(2000))
        .await;
    lane.w.settle().await;
    lane.w.catch_up().await;
    let lead = lane.w.lead;
    lane.w.core.present_all(lead).await;
    assert_eq!(
        lane.w.lane_state().state,
        storage::federation_link::FedLaneState::Closed,
        "{}",
        lane.w.dump()
    );
    let presented = presented_closed_body(&lane.w.core.conversation(lead));
    let body: serde_json::Value = serde_json::from_str(&presented)
        .unwrap_or_else(|error| panic!("the body was cut off ({error}): {presented}"));
    assert_eq!(body["withdrawn_instructions"], 1, "{body}");
    assert_eq!(body["truncated"], true, "the record was large: {body}");

    let send = lane.send.clone();
    let mut w = lane.lane_never_receives_it().await;
    let mut late = send.clone();
    late["operation_id"] = "op-b".into();
    w.core.call(lead, "send-b", "lane_send", late).await;
    let refused = tool_result_text(&w.core.conversation(lead), "send-b");
    assert!(refused.contains("federation_ended"), "{refused}");
    w.core.call(lead, "send-a-again", "lane_send", send).await;
    let replayed: serde_json::Value = serde_json::from_str(&tool_result_text(
        &w.core.conversation(lead),
        "send-a-again",
    ))
    .unwrap();
    assert_eq!(replayed["results"][0]["status"], "accepted", "{replayed}");
    assert_eq!(w.cluster.applied_ops(&format!("op-a:{}", w.lane)), 1);
}

// Given: a cluster lane with an instruction of its lead that it has not received
// When: that lead closes the lane, and asks again once the cluster has answered
// Then: the first answer is queued with no count; the cluster's answer and the closed notice
//       count the withdrawn instruction, and the lane never receives it
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_remote_leads_own_close_learns_the_withdrawn_count_from_the_cluster() {
    let mut lane = Undelivered::open(typed_refs()).await;
    let current = lane
        .w
        .lane_state()
        .current
        .expect("the cluster's current values were read");
    let close = serde_json::json!({
        "lane_id": lane.w.lane, "ready_seq": 1,
        "expected_management_revision": current["management_revision"],
        "expected_request_revision": current["request_revision"], "note": "accepted"
    });
    let lead = lane.w.lead;
    lane.w
        .core
        .call(lead, "close-1", "lane_close", close.clone())
        .await;
    let queued: serde_json::Value = serde_json::from_str(&tool_result_text(
        &lane.w.core.conversation(lead),
        "close-1",
    ))
    .unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    assert!(
        !queued.to_string().contains("withdrawn_instructions"),
        "{queued}"
    );
    lane.w.settle().await;
    lane.w.catch_up().await;
    lane.w.core.present_all(lead).await;
    lane.w.core.call(lead, "close-2", "lane_close", close).await;
    let answered: serde_json::Value = serde_json::from_str(&tool_result_text(
        &lane.w.core.conversation(lead),
        "close-2",
    ))
    .unwrap();
    assert_eq!(answered["status"], "accepted", "{answered}");
    assert_eq!(
        answered["result"]["body"]["withdrawn_instructions"], 1,
        "{answered}"
    );
    let presented = presented_closed_body(&lane.w.core.conversation(lead));
    let body: serde_json::Value = serde_json::from_str(&presented).unwrap();
    assert_eq!(body["withdrawn_instructions"], 1, "{body}");
    assert_eq!(lane.w.cluster.closes(), 1);
    lane.lane_never_receives_it().await;
}

/// The references the worker's Ready carries: they must reach the cluster's journal, this core's
/// stored state and the lead's `lane_list` as the same typed values.
fn typed_refs() -> serde_json::Value {
    serde_json::json!([
        {"kind": "pull_request", "repo": "turtton/evorch", "number": 1930},
        {"kind": "path", "path": "out/report.html"}
    ])
}
