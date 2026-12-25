#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
//! 1B-b2 S2-F2: a summary boundary whose new session holds the run and was not sent its first
//! request (B), met by a request for another target. The SDK client runs against the pinned
//! (MCP-observing) bundle in the product sandbox and the offline loopback mock; nothing leaves
//! the machine. The run is driven through the client's own public seams (stage, adopt, send),
//! because the product only reaches this state between an adoption and B of one turn, where no
//! test can stand without a clock; the product paths that do reach a refused B are in
//! `claude_agent_sdk_summary`.
//!
//! No test here waits on a clock.
mod claude_agent_sdk_support;

use claude_agent_sdk_support::continuity::{REMINDER_OPEN, host_continuity_broken};
use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Mock, Recorded};
use claude_agent_sdk_support::{mcp_lists, observed_bundle_dir, tree};
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient, Role,
    SummaryBoundaryHost, ToolSpec,
    provider::claude_agent_sdk::{
        ClaudeAgentSdkClient, CloseError, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings,
        acknowledge_first_response, close_unsent_boundary, forget_run, install_host_services,
        live_sessions, release_run, run_copy_dir, unsent_boundary, wait_retired,
    },
    sdk_boundary::{BoundaryFact, SdkBoundary},
};
use sandbox::SpawnLedger;
use serde_json::{Value, json};

const MODEL: &str = "claude-sonnet-5-5";
const OTHER_MODEL: &str = "claude-opus-5-5";
const SYSTEM: &str = claude_agent_sdk_support::continuity::HOST_INSTRUCTIONS;
const RUN: &str = "f2-unsent";
const CHECKPOINT_TEXT: &str = "a summary stands here";
const LATEST: &str = "the latest input of the run";
const TOLERANCE_TOKENS: usize = 32;

struct Rig {
    mock: Mock,
    client: std::sync::Arc<ClaudeAgentSdkClient>,
    ledger: SpawnLedger,
    auth: ProviderAuth,
    _dir: test_socket_dir::SplitDir,
    bus: std::sync::Arc<event_bus::EventBus>,
    ca: std::path::PathBuf,
    no_bundle: std::path::PathBuf,
}

impl Rig {
    async fn new() -> Self {
        let mock = Mock::start().await;
        mock.separate_cli_system_entries();
        mock.user_strings_as_text_blocks();
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let bus = std::sync::Arc::new(event_bus::EventBus::new(1024));
        let no_bundle = dir.sockets().join("no-such-bundle");
        install_host_services(ledger.clone(), &dir.sockets().join("sdk")).unwrap();
        let client = std::sync::Arc::new(ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "claude".into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into(), OTHER_MODEL.into()],
                bundle_dir: observed_bundle_dir(),
                launch: SdkLaunch::Offline {
                    addr: mock.addr,
                    ca: ca.clone(),
                },
            },
            Some(bus.clone()),
        ));
        Self {
            mock,
            client,
            ledger,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            _dir: dir,
            bus,
            ca,
            no_bundle,
        }
    }

    /// A client of the same account and upstream whose bundle directory does not exist: whatever
    /// it judges without opening the bundle it judges all the same, and anything that needs the
    /// bundle is refused.
    fn client_without_a_bundle(&self) -> ClaudeAgentSdkClient {
        ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "claude".into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into(), OTHER_MODEL.into()],
                bundle_dir: self.no_bundle.clone(),
                launch: SdkLaunch::Offline {
                    addr: self.mock.addr,
                    ca: self.ca.clone(),
                },
            },
            Some(self.bus.clone()),
        )
    }

    /// Waits for every ended session to be confirmed stopped, then for the ledger to account for
    /// every child it registered.
    async fn settle(&self) {
        wait_retired().await;
        self.ledger
            .reap_all_children()
            .await
            .expect("every registered child reaped");
        let stats = self.ledger.child_stats();
        assert_eq!(stats.unconfirmed, 0);
        assert_eq!(stats.registered, stats.reaped);
    }

    /// Every live member of every tree the ledger has a leader for.
    fn live_members(&self) -> Vec<u32> {
        self.ledger
            .children()
            .iter()
            .filter_map(|child| child.leader)
            .flat_map(|leader| tree::tree(u32::try_from(leader).unwrap()))
            .map(|proc| proc.pid)
            .collect()
    }
}

fn message(role: Role, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

/// The host's tool specs: the catalog every request carries, in this order.
fn host_tools() -> Vec<ToolSpec> {
    ["read", "grep"]
        .into_iter()
        .map(|name| ToolSpec {
            name: name.into(),
            description: format!("A host tool of the unsent-boundary test: {name}"),
            description_overridden: false,
            codex_nullable_closed_v1: false,
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string", "description": format!("for {name}")}},
                "required": ["path"],
            }),
        })
        .collect()
}

fn request(model: &str, messages: Vec<Message>) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        responses_replay: None,
        model: model.into(),
        messages,
        tools: host_tools(),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        access_program: None,
        output_schema: None,
        tool_choice: None,
        observation: Some(ObservationContext {
            run_id: RUN.into(),
            ..Default::default()
        }),
    }
}

/// What the run's next inference would be right after the checkpoint: the checkpoint and the
/// latest input as user inputs.
fn after_checkpoint(model: &str) -> ChatRequest {
    request(
        model,
        vec![
            message(Role::System, SYSTEM),
            message(Role::User, CHECKPOINT_TEXT),
            message(Role::User, LATEST),
        ],
    )
}

fn boundary() -> SdkBoundary {
    SdkBoundary::new(
        "boundary-1",
        RUN,
        vec![BoundaryFact::Compaction {
            checkpoint: "ckpt-1".into(),
        }],
    )
    .unwrap()
}

fn binding(run_dir: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(run_dir.join("binding.json")).unwrap()).unwrap()
}

/// The tools as the MCP server lists them to the CLI, from the host's own tool specs.
fn expected_listing() -> Vec<Value> {
    host_tools()
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            })
        })
        .collect()
}

/// The host's tools as a request's own catalog carries them (the CLI's built-ins left out).
fn wire_catalog(request: &Recorded) -> Vec<Value> {
    request.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| {
            let name = tool["name"].as_str()?.strip_prefix("mcp__evorch__")?;
            Some(json!({
                "name": name,
                "description": tool["description"],
                "inputSchema": tool["input_schema"],
            }))
        })
        .collect()
}

/// The texts of a request's user input that the host wrote (the CLI's own reminders left out).
fn host_texts(request: &Recorded) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = map.get("text").and_then(Value::as_str)
                    && !text.trim_start().starts_with(REMINDER_OPEN)
                {
                    out.push(text.to_owned());
                }
                map.values().for_each(|inner| walk(inner, out));
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&request.body["messages"], &mut out);
    out
}

// Given: a run whose boundary was adopted (its new session holds the run, was sent nothing and
//        holds no history) and whose next request is for another model
// When: that request (B) is made, and then the next normal turn (N)
// Then: B reached a new session of the other model, once, with the host's input written out
//       from the fixture (the checkpoint and the latest input, in order, once each); nothing
//       reached the reclaimed session and its CLI made no tool call; the tool catalog is the
//       host's own on B's wire and in the new session's MCP listing, and the same one on N; the
//       run's record names the same boundary and checkpoint on a third session and no record
//       of the boundary is left; N reuses B's whole input; and every process is reclaimed
#[tokio::test(flavor = "multi_thread")]
async fn a_request_for_another_model_moves_an_unsent_boundary_and_the_next_turn_reuses_b() {
    let rig = Rig::new().await;
    let first = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let old_session = binding(&run_dir)["session_id"].as_str().unwrap().to_owned();
    let before = [message(Role::User, "hello"), answered.message];

    let staged = rig
        .client
        .stage_summary_boundary(&after_checkpoint(MODEL), &before, &boundary())
        .await
        .unwrap();
    staged.adopt("boundary-1", "ckpt-1").unwrap();
    let adopted = binding(&run_dir)["session_id"].as_str().unwrap().to_owned();
    assert_ne!(adopted, old_session);
    let sent = rig.mock.requests().len();
    assert_eq!(sent, 1, "staging and adopting sent nothing");

    let b_request = after_checkpoint(OTHER_MODEL);
    let b_answer = rig.client.send(&rig.auth, &b_request).await.unwrap();

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), sent + 1, "B reached one session, once");
    let b = &requests[sent];
    assert_eq!((b.model.as_str(), b.message_count), (OTHER_MODEL, 1));
    assert_eq!(
        host_texts(b),
        [format!("{CHECKPOINT_TEXT}\n\n{LATEST}")],
        "the host's user inputs, in order, once each, as one message"
    );
    let record = binding(&run_dir);
    let new_session = record["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, adopted, "another session holds the run");
    assert_ne!(new_session, old_session);
    assert_eq!(record["transition"]["boundary_id"], "boundary-1");
    assert_eq!(record["transition"]["checkpoint"], "ckpt-1");
    assert_eq!(record["model"], OTHER_MODEL);
    assert!(
        !run_dir.join("intent.json").exists(),
        "no record of the boundary is left"
    );

    // The tool catalog, against the host's own specs: B's wire, the new session's MCP listing,
    // and the first request of the old session (the same catalog on both sides of the move).
    let listing = expected_listing();
    let mut expected_wire = listing.clone();
    expected_wire.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
    let mut seen = wire_catalog(b);
    seen.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
    assert_eq!(seen, expected_wire, "B carries the host's catalog");
    let mut first_wire = wire_catalog(&requests[0]);
    first_wire.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
    assert_eq!(first_wire, expected_wire);
    let new_dir = run_dir.join("stage").join(&new_session);
    let lists = mcp_lists(&new_dir);
    assert!(!lists.is_empty(), "the new session's CLI listed the tools");
    for list in &lists {
        assert_eq!(
            list,
            &Value::Array(listing.clone()),
            "same tools, same order"
        );
    }
    let calls = std::fs::read_to_string(new_dir.join("config/evorch-observer/mcp-calls.jsonl"))
        .unwrap_or_default();
    assert!(calls.trim().is_empty(), "no tool was called: {calls}");

    // N: the next normal turn on the same session reuses B's whole input.
    let mut next = after_checkpoint(OTHER_MODEL);
    next.messages.push(b_answer.message);
    next.messages.push(message(Role::User, "and the next turn"));
    rig.client.send(&rig.auth, &next).await.unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), sent + 2);
    let (b, n) = (&requests[sent], &requests[sent + 1]);
    assert_eq!(host_continuity_broken(b, n), None);
    assert!(
        n.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= b.prompt_bytes,
        "N reused {} of {} bytes of B",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert!(n.message_count > b.message_count);
    assert_eq!(wire_catalog(n), wire_catalog(b), "the catalog did not move");
    assert_eq!(binding(&run_dir)["session_id"], new_session);
    assert_eq!(live_sessions(), 1);

    release_run(RUN);
    rig.settle().await;
    assert_eq!(live_sessions(), 0);
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Given: a run whose boundary was adopted (its new session holds the run and was sent nothing)
// When: the run is asked what boundary it holds, and its next request goes to a destination that
//       is not the SDK backend, which closes the boundary
// Then: the run holds the boundary the fixture names, and nothing was sent; closing it reclaims
//       the live session unsent and removes the run's copy and records, once its processes are
//       seen gone; the run then holds no boundary; and no request reached the model
#[tokio::test(flavor = "multi_thread")]
async fn closing_an_adopted_unsent_boundary_reclaims_its_live_session_and_leaves_no_record() {
    let rig = Rig::new().await;
    let first = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let before = [message(Role::User, "hello"), answered.message];
    let staged = rig
        .client
        .stage_summary_boundary(&after_checkpoint(MODEL), &before, &boundary())
        .await
        .unwrap();
    staged.adopt("boundary-1", "ckpt-1").unwrap();
    let adopted = binding(&run_dir)["session_id"].as_str().unwrap().to_owned();
    let sent = rig.mock.requests().len();
    assert_eq!(sent, 1, "staging and adopting sent nothing");
    assert_eq!(live_sessions(), 1);
    let held = unsent_boundary(RUN).unwrap().expect("the run holds it");
    assert_eq!(
        (held.boundary_id.as_str(), held.checkpoint.as_str()),
        ("boundary-1", "ckpt-1")
    );

    let closed = close_unsent_boundary(RUN)
        .await
        .unwrap()
        .expect("a boundary was closed");
    assert_eq!(
        (closed.boundary_id.as_str(), closed.checkpoint.as_str()),
        ("boundary-1", "ckpt-1")
    );
    assert_eq!(closed.reclaimed.as_deref(), Some(adopted.as_str()));
    rig.settle().await;
    assert!(!run_dir.exists(), "the run's copy and records are gone");
    assert_eq!(unsent_boundary(RUN).unwrap(), None);
    assert_eq!(live_sessions(), 0);
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
}

/// A run that holds an adopted boundary: its first turn answered, a boundary staged and adopted,
/// and nothing sent to the new session.
struct Adopted {
    run_dir: std::path::PathBuf,
    old_session: String,
    adopted: String,
}

async fn adopt_boundary(rig: &Rig) -> Adopted {
    let first = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let old_session = binding(&run_dir)["session_id"].as_str().unwrap().to_owned();
    let before = [message(Role::User, "hello"), answered.message];
    let staged = rig
        .client
        .stage_summary_boundary(&after_checkpoint(MODEL), &before, &boundary())
        .await
        .unwrap();
    staged.adopt("boundary-1", "ckpt-1").unwrap();
    let adopted = binding(&run_dir)["session_id"].as_str().unwrap().to_owned();
    assert_ne!(adopted, old_session);
    assert_eq!(rig.mock.requests().len(), 1, "adopting sent nothing");
    Adopted {
        run_dir,
        old_session,
        adopted,
    }
}

/// The wire texts of one request, from the fixture: the checkpoint and the latest input as one
/// user message.
fn expected_b_texts() -> [String; 1] {
    [format!("{CHECKPOINT_TEXT}\n\n{LATEST}")]
}

// Given: a run whose boundary was adopted and whose core then stopped before B (a planned stop:
//        the new session ended, the run's copy and record stayed)
// When: the run's next request (B) is made after the restart
// Then: the record said, before the restart, that the session awaits the boundary's first
//       request and had not started it; B reaches a new session (neither the adopted one nor the
//       old one) exactly once, with the fixture's input; the reclaimed session received nothing;
//       the record names the same boundary and checkpoint, no second checkpoint or summary is
//       made, no record of the boundary or of the wait is left; N reuses B; every process ends
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_before_b_completes_the_same_boundary_on_a_new_session_and_sends_b_once() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    let awaiting = binding(&held.run_dir)["awaiting"].clone();
    assert_eq!(awaiting["sent"], false, "the record says B was not started");
    assert_eq!(awaiting["key"]["checkpoint"], "ckpt-1");

    providers::provider::claude_agent_sdk::suspend_all().await;
    rig.settle().await;
    assert_eq!(live_sessions(), 0, "the core stopped");
    // The core's own look at the old tree is what refuses a start while any of it runs; the
    // test only waits (bounded, on the condition) until the recorded tree is gone, as a restart
    // takes time after a stop.
    wait_tree_gone(&binding(&held.run_dir)["awaiting"]["tree"]).await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
    assert_eq!(
        binding(&held.run_dir)["awaiting"],
        awaiting,
        "the stop kept what the record promised"
    );

    let b_answer = rig
        .client
        .send(&rig.auth, &after_checkpoint(MODEL))
        .await
        .unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2, "B reached one session, once");
    assert_eq!(host_texts(&requests[1]), expected_b_texts());
    let record = binding(&held.run_dir);
    let new_session = record["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, held.adopted);
    assert_ne!(new_session, held.old_session);
    assert_eq!(record["transition"]["boundary_id"], "boundary-1");
    assert_eq!(record["transition"]["checkpoint"], "ckpt-1");
    assert_eq!(
        record["awaiting"]["sent"], true,
        "B awaits host confirmation"
    );
    assert!(!held.run_dir.join("intent.json").exists());
    assert!(
        !held.run_dir.join("stage").join(&held.adopted).exists(),
        "the session that was never sent B was removed"
    );
    let listing = expected_listing();
    let mut expected_wire = listing;
    expected_wire.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
    let mut seen = wire_catalog(&requests[1]);
    seen.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
    assert_eq!(seen, expected_wire, "B carries the host's catalog");

    next_turn_reuses_b(&rig, &held.run_dir, 1, b_answer.message, &new_session).await;

    release_run(RUN);
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Given: a run whose host committed the boundary's checkpoint and whose adoption failed (the
//        new session could not take the run over: its record could not be written), so the
//        run's record is still the old session's
// When: the failure is gone and the run's next request (B) is made
// Then: the boundary's record survived the failure; B reaches a new session once, with the
//       fixture's input, though the old session was a completed one that could have been resumed;
//       the checkpoint is not made again (no request but B reached the model); the record names
//       the boundary and no record of it is left
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_whose_adoption_failed_is_completed_by_the_next_request() {
    let rig = Rig::new().await;
    let first = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let old_session = binding(&run_dir)["session_id"].as_str().unwrap().to_owned();
    let before = [message(Role::User, "hello"), answered.message];
    let staged = rig
        .client
        .stage_summary_boundary(&after_checkpoint(MODEL), &before, &boundary())
        .await
        .unwrap();
    let blocker = run_dir.join("binding.json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    let refused = staged.adopt("boundary-1", "ckpt-1");
    assert!(refused.is_err(), "the new session could not take the run");
    assert!(
        run_dir.join("intent.json").exists(),
        "the committed boundary is still recorded"
    );
    assert_eq!(binding(&run_dir)["session_id"], old_session);
    std::fs::remove_dir(&blocker).unwrap();
    rig.settle().await;

    let b_answer = rig
        .client
        .send(&rig.auth, &after_checkpoint(MODEL))
        .await
        .unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2, "only B reached the model");
    assert_eq!(host_texts(&requests[1]), expected_b_texts());
    let record = binding(&run_dir);
    assert_ne!(record["session_id"], old_session);
    assert_eq!(record["transition"]["boundary_id"], "boundary-1");
    assert_eq!(record["transition"]["checkpoint"], "ckpt-1");
    assert_eq!(record["awaiting"]["sent"], true);
    assert!(!run_dir.join("intent.json").exists());
    let new_session = record["session_id"].as_str().unwrap().to_owned();
    next_turn_reuses_b(&rig, &run_dir, 1, b_answer.message, &new_session).await;

    release_run(RUN);
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Given: a run whose boundary was adopted, whose B was started (the model has the request but
//        its answer is held), and whose core then stopped without an answer (the request is
//        abandoned; the run's record stays), and a neighbour run on the same client
// When: the run's next request is made, with the same conversation
// Then: the record said B had started, before anything could answer it; the run is refused with
//       a typed reason that names the boundary and says nothing is sent again; no request
//       reached the model after B (not a second B, to this session or to a new one); no new
//       session was started; the neighbour run's request is answered
#[tokio::test(flavor = "multi_thread")]
async fn a_core_that_stopped_after_b_started_refuses_the_run_and_sends_nothing_again() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    rig.mock.hold_response(2);
    let client = rig.client.clone();
    let auth = rig.auth.clone();
    let b = after_checkpoint(MODEL);
    let in_flight = tokio::spawn(async move { client.send(&auth, &b).await });
    rig.mock.wait_requests(2).await;
    let record = binding(&held.run_dir);
    assert_eq!(
        record["awaiting"]["sent"], true,
        "the record was durable before B could be answered: {record}"
    );
    assert_eq!(record["session_id"], held.adopted);
    in_flight.abort();
    let _ = in_flight.await;
    wait_retired().await;

    let refusal = rig
        .client
        .send(&rig.auth, &after_checkpoint(MODEL))
        .await
        .expect_err("a run whose B has an unknown outcome is not sent again");
    let text = refusal.to_string();
    assert!(
        text.contains("ckpt-1") && text.contains("not confirmed in host history"),
        "{text}"
    );
    assert_eq!(rig.mock.requests().len(), 2, "B was not sent again");
    assert_eq!(
        binding(&held.run_dir)["awaiting"]["sent"],
        true,
        "the record is left as it is"
    );
    assert_eq!(live_sessions(), 0, "no new session was started for it");

    let mut neighbour = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hi")],
    );
    neighbour.observation = Some(ObservationContext {
        run_id: "f2-neighbour".into(),
        ..Default::default()
    });
    rig.mock.release();
    rig.client.send(&rig.auth, &neighbour).await.unwrap();
    assert_eq!(rig.mock.requests().len(), 3, "the neighbour was answered");

    release_run(RUN);
    release_run("f2-neighbour");
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Given: a run whose boundary was adopted and whose B was answered, but whose record could not
//        be saved afterwards
// When: B is answered, and then the run's next turn (N) is made once the failure is gone
// Then: B's answer was delivered to the host; the record on disk still says B had started (it is
//       never read as "not sent"); N is answered on the same session, reuses B's input, and its
//       save replaces the record, which no longer says the boundary awaits anything
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_b_whose_record_could_not_be_saved_leaves_the_started_mark_until_a_save_succeeds()
 {
    let rig = Rig::new().await;
    let mut audit = rig.bus.subscribe();
    let held = adopt_boundary(&rig).await;
    rig.mock.hold_response(2);
    let client = rig.client.clone();
    let auth = rig.auth.clone();
    let b = after_checkpoint(MODEL);
    let in_flight = tokio::spawn(async move { client.send(&auth, &b).await });
    rig.mock.wait_requests(2).await;
    let blocker = held.run_dir.join("binding.json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    rig.mock.release();
    let b_answer = in_flight.await.unwrap().expect("B's answer is delivered");
    assert_eq!(
        binding(&held.run_dir)["awaiting"]["sent"],
        true,
        "the failed save left the started mark"
    );
    let (seen, lag) = audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was missed");
    let unsaved: Vec<_> = seen
        .iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY
                    && diagnostic.severity == event_bus::DiagnosticSeverity::Warning =>
            {
                Some(diagnostic)
            }
            _ => None,
        })
        .collect();
    let [notice] = unsaved.as_slice() else {
        panic!("one warning for the unsaved record, apart from the notice: {unsaved:?}");
    };
    assert_eq!(notice.severity, event_bus::DiagnosticSeverity::Warning);
    assert_eq!(notice.run_id.as_deref(), Some(RUN));
    for part in [
        "boundary-1",
        "ckpt-1",
        held.adopted.as_str(),
        "not durably complete",
    ] {
        assert!(notice.detail.contains(part), "{part}: {}", notice.detail);
    }
    for request in rig.mock.requests() {
        let wire = serde_json::to_string(&request.body).unwrap();
        for part in ["boundary-1", "not durably complete"] {
            assert!(!wire.contains(part), "{part} reached the model");
        }
    }
    std::fs::remove_dir(&blocker).unwrap();

    next_turn_reuses_b(&rig, &held.run_dir, 1, b_answer.message, &held.adopted).await;
    let record = binding(&held.run_dir);
    assert_eq!(record["session_id"], held.adopted);
    assert!(record.get("awaiting").is_none(), "{record}");

    release_run(RUN);
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Completed arrives only after the SDK binding is saved. Discard the response to
// model Stop winning before the agent loop adopts it; Continue has the same input.
#[tokio::test(flavor = "multi_thread")]
async fn stop_after_the_sdk_saved_b_but_before_host_adoption_never_replays_b() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    let b = after_checkpoint(MODEL);
    let answer = rig.client.send(&rig.auth, &b).await.unwrap();
    let before_stop = rig.mock.requests();
    assert_eq!(before_stop.len(), 2);
    assert_eq!(host_texts(&before_stop[1]), expected_b_texts());
    assert!(binding(&held.run_dir)["sdk"].is_object(), "B was saved");

    drop(answer);
    release_run(RUN);
    rig.settle().await;

    let continued = rig.client.send(&rig.auth, &b).await;
    assert_eq!(rig.mock.requests().len(), 2, "Continue must not replay B");
    let error = continued.expect_err("the host has no outcome for B");
    assert!(error.to_string().contains("not sent again"), "{error}");
    assert_eq!(names_in(&held.run_dir), ["binding.json", "launch.json"]);
    assert_eq!(binding(&held.run_dir)["awaiting"]["sent"], true);
    assert!(matches!(
        close_unsent_boundary(RUN).await,
        Err(CloseError::FirstRequestUnknown { .. })
    ));
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_after_the_host_saved_b_but_before_ack_resumes_the_same_copy() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    let mut next = after_checkpoint(MODEL);
    let answer = rig.client.send(&rig.auth, &next).await.unwrap();
    next.messages.push(answer.message);
    assert_eq!(binding(&held.run_dir)["awaiting"]["sent"], true);
    providers::provider::claude_agent_sdk::suspend_all().await;
    rig.settle().await;
    assert_eq!(live_sessions(), 0);

    next.messages.push(message(Role::User, "and the next turn"));
    rig.client.send(&rig.auth, &next).await.unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 3, "the session resumed for N, not B again");
    let (b, n) = (&requests[1], &requests[2]);
    assert_eq!(host_continuity_broken(b, n), None);
    assert!(n.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= b.prompt_bytes);
    let record = binding(&held.run_dir);
    assert_eq!(record["session_id"], held.adopted);
    assert!(record.get("awaiting").is_none());

    release_run(RUN);
    rig.settle().await;
}

/// Waits until every process of a recorded tree (`{pid, start}` pairs, as the record keeps them)
/// is gone or a zombie: the condition, not a fixed delay, with a bound that fails the test.
///
/// The one place a test polls (test-policy's documented exception): the recorded members are not
/// children of this process (they are re-parented once their parent dies) and nothing announces
/// their exit, so a condition on `/proc` is the only thing to wait on. Success is the condition
/// alone; the bound only fails the test and is never part of what passes it.
async fn wait_tree_gone(tree: &Value) {
    fn procs(tree: &Value) -> Vec<(u64, u64)> {
        let mut found = Vec::new();
        let mut visit = |value: &Value| {
            if let (Some(pid), Some(start)) = (value["pid"].as_u64(), value["start"].as_u64()) {
                found.push((pid, start));
            }
        };
        visit(&tree["root"]);
        visit(&tree["init"]);
        tree["members"]
            .as_array()
            .into_iter()
            .flatten()
            .for_each(visit);
        found
    }
    fn running(pid: u64, start: u64) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            return false;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        fields.first() != Some(&"Z") && fields.get(19).and_then(|s| s.parse().ok()) == Some(start)
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let all = procs(tree);
    assert!(!all.is_empty(), "the record names a tree: {tree}");
    while all.iter().any(|(pid, start)| running(*pid, *start)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the recorded tree is still running: {tree}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

// Given: a run whose boundary was adopted, whose B is open (sent, held unanswered)
// When: the run ends (a terminal phase) while B is open, the abandoned request is dropped, and
//       later the run's thread is deleted
// Then: ending the run left exactly the record, which still says B had started (nothing else of
//       the directory, no process); a request of the same run is refused for it and nothing is
//       sent again; deleting the thread removes the record, and then nothing is left
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ends_while_b_is_open_keeps_only_the_started_mark_until_its_thread_is_deleted() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    rig.mock.hold_response(2);
    let client = rig.client.clone();
    let auth = rig.auth.clone();
    let b = after_checkpoint(MODEL);
    let in_flight = tokio::spawn(async move { client.send(&auth, &b).await });
    rig.mock.wait_requests(2).await;

    release_run(RUN);
    in_flight.abort();
    let _ = in_flight.await;
    wait_retired().await;
    assert_eq!(
        names_in(&held.run_dir),
        ["binding.json", "launch.json"],
        "only the record and the launch record stay"
    );
    assert_eq!(binding(&held.run_dir)["awaiting"]["sent"], true);
    assert_eq!(live_sessions(), 0);

    let refusal = rig
        .client
        .send(&rig.auth, &after_checkpoint(MODEL))
        .await
        .expect_err("the continued run is refused for the record");
    assert!(
        refusal
            .to_string()
            .contains("not confirmed in host history"),
        "{refusal}"
    );
    assert_eq!(rig.mock.requests().len(), 2, "nothing was sent again");

    forget_run(RUN);
    wait_retired().await;
    assert!(!held.run_dir.exists(), "a deleted run keeps nothing");
    rig.mock.release();
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

/// N, the next normal turn after B on the session that took the run over: B's whole input is
/// reused, checked twice and independently of each other: by the mock's input-derived cache
/// (within the counting tolerance) and by the host's own prefix (what the model was shown of
/// the earlier turns is the same on both wires, from the two recorded requests). The tool
/// catalog of both wires and the MCP listing the new session's CLI was given are compared with
/// the host's own tool specs, never with anything the product converted.
async fn next_turn_reuses_b(
    rig: &Rig,
    run_dir: &std::path::Path,
    b_index: usize,
    b_answer: Message,
    session: &str,
) {
    let mut next = after_checkpoint(MODEL);
    acknowledge_first_response(RUN, || next.messages.clone());
    assert_eq!(
        binding(run_dir)["awaiting"]["sent"],
        true,
        "a snapshot without B's answer cannot acknowledge B"
    );
    let mut different_answer = next.messages.clone();
    different_answer.push(message(Role::Assistant, "not the SDK's answer"));
    acknowledge_first_response(RUN, || different_answer);
    assert_eq!(
        binding(run_dir)["awaiting"]["sent"],
        true,
        "an assistant message of the right shape is not sufficient"
    );
    next.messages.push(b_answer);
    acknowledge_first_response(RUN, || next.messages.clone());
    assert!(binding(run_dir).get("awaiting").is_none());
    next.messages.push(message(Role::User, "and the next turn"));
    rig.client.send(&rig.auth, &next).await.unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), b_index + 2, "N is one request");
    let (b, n) = (&requests[b_index], &requests[b_index + 1]);
    assert_eq!(host_continuity_broken(b, n), None, "the host prefix holds");
    assert!(
        n.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= b.prompt_bytes,
        "N reused {} of {} bytes of B",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert!(
        n.message_count > b.message_count,
        "N appends to B's history"
    );
    let listing = expected_listing();
    let mut expected_wire = listing.clone();
    expected_wire.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
    for (name, request) in [("B", b), ("N", n)] {
        let mut seen = wire_catalog(request);
        seen.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
        assert_eq!(seen, expected_wire, "{name} carries the host's catalog");
    }
    assert_eq!(binding(run_dir)["session_id"], session);
    let session_dir = run_dir.join("stage").join(session);
    let lists = mcp_lists(&session_dir);
    assert!(!lists.is_empty(), "the session's CLI listed the tools");
    for list in &lists {
        assert_eq!(
            list,
            &Value::Array(listing.clone()),
            "same tools, same order"
        );
    }
    let calls = std::fs::read_to_string(session_dir.join("config/evorch-observer/mcp-calls.jsonl"))
        .unwrap_or_default();
    assert!(calls.trim().is_empty(), "no tool was called: {calls}");
}

fn names_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A run whose host committed the boundary's checkpoint and whose adoption failed (a directory
/// stands where the record's temporary file goes), with the blocker still in place.
async fn committed_unadopted(rig: &Rig) -> (std::path::PathBuf, String, std::path::PathBuf) {
    let first = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let old_session = binding(&run_dir)["session_id"].as_str().unwrap().to_owned();
    let launch_id = |run_dir: &std::path::Path| -> String {
        let record: Value =
            serde_json::from_slice(&std::fs::read(run_dir.join("launch.json")).unwrap()).unwrap();
        record["launch"].as_str().unwrap().to_owned()
    };
    let old_launch = launch_id(&run_dir);
    let before = [message(Role::User, "hello"), answered.message];
    let staged = rig
        .client
        .stage_summary_boundary(&after_checkpoint(MODEL), &before, &boundary())
        .await
        .unwrap();
    assert_ne!(
        launch_id(&run_dir),
        old_launch,
        "the candidate's launch, not the old session's, is the record"
    );
    let blocker = run_dir.join("binding.json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    assert!(staged.adopt("boundary-1", "ckpt-1").is_err());
    (run_dir, old_session, blocker)
}

// Given: a run whose adopted boundary has not been sent B, the run ending as a terminal run (it
//        can be continued under the same ID), and then its next request (B)
// When: the run ends and B is requested
// Then: ending left `binding.json` (it says B awaits, not started) byte for byte and nothing
//       else (no copy, no scratch directory, no process); B reaches a new session once, as the fixture writes it;
//       no record of the boundary is left afterwards
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ended_before_b_keeps_its_record_and_is_sent_b_once_when_continued() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    let binding_before = std::fs::read(held.run_dir.join("binding.json")).unwrap();
    release_run(RUN);
    wait_retired().await;
    assert_eq!(
        names_in(&held.run_dir),
        ["binding.json", "launch.json"],
        "the record that says B awaits (not started) is the one that stays, with the launch record"
    );
    assert_eq!(
        std::fs::read(held.run_dir.join("binding.json")).unwrap(),
        binding_before
    );
    assert_eq!(binding(&held.run_dir)["awaiting"]["sent"], false);
    assert_eq!(live_sessions(), 0);
    wait_tree_gone(&binding(&held.run_dir)["awaiting"]["tree"]).await;

    let b_answer = rig
        .client
        .send(&rig.auth, &after_checkpoint(MODEL))
        .await
        .unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2, "B reached the model once");
    assert_eq!(host_texts(&requests[1]), expected_b_texts());
    let record = binding(&held.run_dir);
    let new_session = record["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, held.adopted);
    assert_ne!(new_session, held.old_session);
    assert_eq!(record["transition"]["checkpoint"], "ckpt-1");
    assert_eq!(record["awaiting"]["sent"], true);
    assert!(!held.run_dir.join("intent.json").exists());
    next_turn_reuses_b(&rig, &held.run_dir, 1, b_answer.message, &new_session).await;
    release_run(RUN);
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Given: a run whose host committed the boundary's checkpoint and whose adoption failed, the run
//        then ending as a terminal run with the failure still in place
// When: the run ends, and later B is requested, first while the record cannot be written and then
//       once it can
// Then: ending left the two records byte for byte (the old session's record and the boundary's);
//       the request with the unwritable record sent nothing and left both records as they were;
//       the next request reached the model once with B as the fixture writes it, from the same
//       checkpoint (no other request), and no record of the boundary is left
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_boundary_that_was_not_adopted_survives_the_end_of_the_run_and_a_blocked_start_sends_nothing()
 {
    let rig = Rig::new().await;
    let (run_dir, old_session, blocker) = committed_unadopted(&rig).await;
    std::fs::remove_dir(&blocker).unwrap();
    let (binding_before, intent_before) = (
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        std::fs::read(run_dir.join("intent.json")).unwrap(),
    );
    release_run(RUN);
    wait_retired().await;
    assert_eq!(
        names_in(&run_dir),
        ["binding.json", "intent.json", "launch.json"]
    );
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        binding_before
    );
    assert_eq!(
        std::fs::read(run_dir.join("intent.json")).unwrap(),
        intent_before
    );

    std::fs::create_dir(&blocker).unwrap();
    let refused = rig.client.send(&rig.auth, &after_checkpoint(MODEL)).await;
    assert!(
        refused.is_err(),
        "a start whose record cannot be written is refused"
    );
    assert_eq!(rig.mock.requests().len(), 1, "nothing was sent");
    wait_retired().await;
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        binding_before
    );
    assert_eq!(
        std::fs::read(run_dir.join("intent.json")).unwrap(),
        intent_before
    );

    std::fs::remove_dir(&blocker).unwrap();
    rig.client
        .send(&rig.auth, &after_checkpoint(MODEL))
        .await
        .unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2, "only B reached the model");
    assert_eq!(host_texts(&requests[1]), expected_b_texts());
    let record = binding(&run_dir);
    assert_ne!(record["session_id"], old_session);
    assert_eq!(record["transition"]["checkpoint"], "ckpt-1");
    assert!(!run_dir.join("intent.json").exists());
    release_run(RUN);
    rig.settle().await;
}

// Given: a run whose boundary's candidate was started and whose adoption failed (a directory
//        stands where the record's temporary file goes)
// When: the blocker is removed and the run ends as a terminal run
// Then: the launch record stays beside the two records of the boundary (a regular file, nothing
//       else is kept), it is the candidate's (the run's last launch) and not the old session's,
//       and once the candidate's tree is gone it is evidence
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_adoption_keeps_the_launch_record_with_the_boundary_records() {
    let rig = Rig::new().await;
    let (run_dir, old_session, blocker) = committed_unadopted(&rig).await;
    let launch_of = |run_dir: &std::path::Path| -> Value {
        serde_json::from_slice(&std::fs::read(run_dir.join("launch.json")).unwrap()).unwrap()
    };
    let before = launch_of(&run_dir);
    assert_eq!(
        before["state"], "recorded",
        "the candidate's launch finished"
    );
    std::fs::remove_dir(&blocker).unwrap();
    release_run(RUN);
    wait_retired().await;
    assert_eq!(
        names_in(&run_dir),
        ["binding.json", "intent.json", "launch.json"]
    );
    let kept = launch_of(&run_dir);
    assert_eq!(
        kept, before,
        "ending the run left the launch record as it was"
    );
    assert_eq!(binding(&run_dir)["session_id"], old_session);
    // The record's processes are not children of this process and nothing announces their exit.
    wait_tree_gone(&kept["tree"]).await;
    providers::provider::claude_agent_sdk::confirm_stopped(RUN)
        .expect("the candidate's tree is gone");
    forget_run(RUN);
    wait_retired().await;
    assert!(!run_dir.exists());
    rig.settle().await;
}

// Given: a boundary record whose session record is gone (a run directory with `intent.json`
//        alone), and a request for the run
// When: the request is made
// Then: it is refused and nothing reaches the model; no session is started afresh and both the
//       record and the directory stay
#[tokio::test(flavor = "multi_thread")]
async fn a_boundary_record_without_its_session_record_refuses_the_run_and_starts_nothing() {
    let rig = Rig::new().await;
    let (run_dir, _old_session, blocker) = committed_unadopted(&rig).await;
    std::fs::remove_dir(&blocker).unwrap();
    release_run(RUN);
    wait_retired().await;
    std::fs::remove_file(run_dir.join("binding.json")).unwrap();
    let intent_before = std::fs::read(run_dir.join("intent.json")).unwrap();
    let refused = rig.client.send(&rig.auth, &after_checkpoint(MODEL)).await;
    assert!(refused.is_err(), "refused, not started afresh");
    assert_eq!(rig.mock.requests().len(), 1, "nothing reached the model");
    wait_retired().await;
    assert_eq!(live_sessions(), 0);
    assert_eq!(names_in(&run_dir), ["intent.json", "launch.json"]);
    assert_eq!(
        std::fs::read(run_dir.join("intent.json")).unwrap(),
        intent_before
    );
    forget_run(RUN);
    wait_retired().await;
    assert!(!run_dir.exists());
    rig.settle().await;
}

// Given: a run whose adopted boundary has not been sent B, the core stopped, and the run's
//        request (B) after the restart carrying the restart that brought it back, with the build
//        that stopped the run and the one that restored it
// When: B is sent
// Then: the record that completes the boundary names those two builds and keeps the boundary,
//       checkpoint and the session that held B's place; B reaches a new session once, as the
//       fixture writes it
#[tokio::test(flavor = "multi_thread")]
async fn a_boundary_completed_after_a_restart_records_the_builds_of_that_restart() {
    use providers::sdk_boundary::RestartFact;
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    assert_eq!(
        binding(&held.run_dir)["transition"]["old_build"],
        Value::Null
    );
    assert_eq!(
        binding(&held.run_dir)["transition"]["new_build"],
        Value::Null
    );
    providers::provider::claude_agent_sdk::suspend_all().await;
    rig.settle().await;
    wait_tree_gone(&binding(&held.run_dir)["awaiting"]["tree"]).await;

    let mut after = after_checkpoint(MODEL);
    let boundary = SdkBoundary::new(
        "boundary-1",
        RUN,
        vec![
            BoundaryFact::Cold(RestartFact {
                old_build: Some("build-that-stopped".into()),
                new_build: Some("build-that-restored".into()),
                ..RestartFact::default()
            }),
            BoundaryFact::Compaction {
                checkpoint: "ckpt-1".into(),
            },
        ],
    )
    .unwrap();
    after.sdk_boundary = boundary.offer(RUN, "member", true);
    after.observation.as_mut().unwrap().cache_observation = Some(
        providers::cache_observation::AgentCacheObservation::new(RUN, "boot").for_member("member"),
    );
    rig.client.send(&rig.auth, &after).await.unwrap();
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2, "B reached one session, once");
    assert_eq!(host_texts(&requests[1]), expected_b_texts());
    let record = binding(&held.run_dir);
    assert_eq!(record["transition"]["boundary_id"], "boundary-1");
    assert_eq!(record["transition"]["checkpoint"], "ckpt-1");
    assert_eq!(record["transition"]["old_build"], "build-that-stopped");
    assert_eq!(record["transition"]["new_build"], "build-that-restored");
    assert_ne!(record["session_id"], json!(held.adopted));
    release_run(RUN);
    rig.settle().await;
}

// ---- a restored run whose saved session was started with another tool catalog -----------------

/// The request after the checkpoint, from a build whose `read` has another schema.
fn after_checkpoint_with_another_read(model: &str) -> ChatRequest {
    let mut changed = after_checkpoint(model);
    changed.tools[0].input_schema = json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "for read"},
            "offset": {"type": "integer"},
        },
        "required": ["path"],
    });
    changed
}

/// The facts the runtime asks about (`alone`) and stages (`alone` and the compaction) for a
/// restored run with no restart activation.
fn unactivated_boundary(with_compaction: bool) -> SdkBoundary {
    let mut facts = vec![BoundaryFact::Unactivated {
        restart: providers::sdk_boundary::RestartFact::default(),
        evidence: None,
    }];
    if with_compaction {
        facts.push(BoundaryFact::Compaction {
            checkpoint: "ckpt-1".into(),
        });
    }
    SdkBoundary::new("boundary-1", RUN, facts).unwrap()
}

/// The first turn of the run, answered: its record, and the conversation a restored run holds
/// before a checkpoint, with the input it has not sent yet last.
async fn first_turn(rig: &Rig) -> (std::path::PathBuf, Vec<Message>) {
    let first = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    (
        run_copy_dir(RUN).unwrap(),
        vec![
            message(Role::User, "hello"),
            answered.message,
            message(Role::User, LATEST),
        ],
    )
}

/// The core stops: every session ends, the run's copy and record stay.
async fn stop_the_core(rig: &Rig) {
    providers::provider::claude_agent_sdk::suspend_all_confirmed_for_tests().await;
    rig.settle().await;
    assert_eq!(live_sessions(), 0, "the core stopped");
}

// Given: a run restored without an activation whose record holds the old session's catalog, a
//        summary staged for the build that ships another schema of `read`, and a stop before the
//        new session takes the run over (the commit was made, the adoption was not)
// When: the run is asked about again with the conversation after the checkpoint, and is sent a
//       request
// Then: the record is the old session's as it was (session, catalog digest and host position), no
//       record of a boundary was written, nothing reached the model and no session was started;
//       the question finds nothing to summarize and the request is refused, not resumed, because
//       the conversation is no longer the one the old session holds
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_lost_between_its_commit_and_its_adoption_leaves_the_old_record_refusing() {
    let rig = Rig::new().await;
    let (run_dir, before) = first_turn(&rig).await;
    let old = binding(&run_dir);
    stop_the_core(&rig).await;
    let sent = rig.mock.requests().len();
    let changed = after_checkpoint_with_another_read(MODEL);

    let staged = rig
        .client
        .stage_summary_boundary(&changed, &before, &unactivated_boundary(true))
        .await
        .expect("an unproven change of catalog alone is a finding a summary replaces");
    drop(staged);
    rig.settle().await;
    assert_eq!(live_sessions(), 0);
    assert_eq!(rig.mock.requests().len(), sent, "staging sent nothing");
    let lost = binding(&run_dir);
    for field in ["session_id", "catalog_digest", "host"] {
        assert_eq!(lost[field], old[field], "{field}");
    }
    assert!(!run_dir.join("intent.json").exists());

    let after = [
        message(Role::User, CHECKPOINT_TEXT),
        message(Role::User, LATEST),
    ];
    let found = rig
        .client
        .restart_summary_finding(&changed, &after, &unactivated_boundary(false))
        .await
        .unwrap();
    assert!(found.is_none(), "{found:?}");
    let refused = rig.client.send(&rig.auth, &changed).await;
    assert!(refused.is_err(), "the old session is not resumed");
    assert_eq!(rig.mock.requests().len(), sent);
    assert_eq!(live_sessions(), 0);
    for field in ["session_id", "catalog_digest", "host"] {
        assert_eq!(binding(&run_dir)[field], old[field], "{field}");
    }
    assert!(!run_dir.join("intent.json").exists());
    release_run(RUN);
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Given: a run whose boundary was adopted and whose core then stopped before B, so that its
//        record names the catalog the next request sends
// When: a client whose bundle directory does not exist is asked about the restored run with the
//       same catalog, and then with another one
// Then: with the same catalog the answer is none, whatever the bundle or the transcript copy
//       hold (neither is read); with another catalog the bundle is needed and the question is
//       refused, so the first answer was given before them
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_run_whose_catalog_still_matches_is_judged_before_the_bundle_is_read() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    stop_the_core(&rig).await;
    let before = [message(Role::User, "hello")];
    let blind = rig.client_without_a_bundle();

    let same = after_checkpoint(MODEL);
    let found = blind
        .restart_summary_finding(&same, &before, &unactivated_boundary(false))
        .await;
    assert!(matches!(found, Ok(None)), "{found:?}");
    let changed = after_checkpoint_with_another_read(MODEL);
    let control = blind
        .restart_summary_finding(&changed, &before, &unactivated_boundary(false))
        .await;
    assert!(
        control.is_err(),
        "another catalog needs the bundle, which is refused: {control:?}"
    );
    assert_eq!(live_sessions(), 0);
    assert_eq!(rig.mock.requests().len(), 1);
    assert_eq!(binding(&held.run_dir)["session_id"], json!(held.adopted));
    release_run(RUN);
    rig.settle().await;
}

// Given: a run whose record names a saved catalog digest that is not a well-formed digest (empty,
//        or any other text), and a request from a build whose `read` has another schema
// When: the run is asked about as a run restored without an activation, and the summary is staged
//       for it, and again with the transcript copy lost and the restart a cold one
// Then: a saved catalog that is not a well-formed digest identifies no catalog, so nothing proves
//       it differs: no finding, every stage is refused, and the record, the sessions and the
//       model are as they were
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_saved_catalog_digest_is_no_finding_for_the_question_or_the_stage() {
    let rig = Rig::new().await;
    let (run_dir, before) = first_turn(&rig).await;
    stop_the_core(&rig).await;
    let sent = rig.mock.requests().len();
    let changed = after_checkpoint_with_another_read(MODEL);
    let cold = |with_compaction: bool| {
        let mut facts = vec![BoundaryFact::Cold(
            providers::sdk_boundary::RestartFact::default(),
        )];
        if with_compaction {
            facts.push(BoundaryFact::Compaction {
                checkpoint: "ckpt-1".into(),
            });
        }
        SdkBoundary::new("boundary-1", RUN, facts).unwrap()
    };
    // Control: with the digest as it was written, the same question over the same conversation
    // does find the change, so the refusals below are the digest's doing and not the history's.
    let control = rig
        .client
        .restart_summary_finding(&changed, &before, &unactivated_boundary(false))
        .await
        .unwrap();
    assert!(control.is_some(), "a well-formed digest is a finding");
    let well_formed = binding(&run_dir);
    let malformed_record = |malformed: &str| {
        let mut record = well_formed.clone();
        record["catalog_digest"] = json!(malformed);
        std::fs::write(
            run_dir.join("binding.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        std::fs::read(run_dir.join("binding.json")).unwrap()
    };
    let unchanged = |saved: &[u8]| {
        assert_eq!(live_sessions(), 0);
        assert_eq!(rig.mock.requests().len(), sent);
        assert_eq!(
            std::fs::read(run_dir.join("binding.json")).unwrap(),
            saved,
            "the record is as it was"
        );
        assert!(!run_dir.join("intent.json").exists());
    };
    // The catalog is the only difference and the copy is held (as the host's conversation is):
    // the malformed digest alone is what refuses.
    for malformed in ["", "not-a-digest"] {
        let saved = malformed_record(malformed);
        let found = rig
            .client
            .restart_summary_finding(&changed, &before, &unactivated_boundary(false))
            .await
            .unwrap();
        assert!(found.is_none(), "{malformed:?}: {found:?}");
        let staged = rig
            .client
            .stage_summary_boundary(&changed, &before, &unactivated_boundary(true))
            .await;
        assert!(staged.is_err(), "{malformed:?}: the stage is refused");
        unchanged(&saved);
    }
    // Beside a lost transcript copy of a cold restart, which carries one finding already. The
    // copy is lost for good, so this follows the cases that need it.
    std::fs::remove_dir_all(run_dir.join("config")).ok();
    for malformed in ["", "not-a-digest"] {
        let saved = malformed_record(malformed);
        let found = rig
            .client
            .restart_summary_finding(&changed, &before, &cold(false))
            .await
            .unwrap();
        assert!(found.is_none(), "{malformed:?}: {found:?}");
        let staged = rig
            .client
            .stage_summary_boundary(&changed, &before, &cold(true))
            .await;
        assert!(staged.is_err(), "{malformed:?}: the cold stage is refused");
        unchanged(&saved);
    }
    release_run(RUN);
    rig.settle().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

// Given: a run with no record at all, and a summary for a restored run staged directly over a
//        conversation that holds only a user input
// When: the stage is asked for with the unactivated change of catalog and the compaction
// Then: a catalog change is verified against the record it names, so with none the stage is
//       refused before a session is started: no candidate, no process and no request
#[tokio::test(flavor = "multi_thread")]
async fn an_unactivated_catalog_summary_over_no_record_is_refused_and_starts_no_candidate() {
    let rig = Rig::new().await;
    let changed = after_checkpoint_with_another_read(MODEL);
    let staged = rig
        .client
        .stage_summary_boundary(
            &changed,
            &[message(Role::User, "hello")],
            &unactivated_boundary(true),
        )
        .await;
    assert!(staged.is_err(), "no record, no stage");
    assert_eq!(live_sessions(), 0, "no candidate was started");
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
    assert_eq!(rig.mock.requests().len(), 0);
    release_run(RUN);
    rig.settle().await;
}

fn with_effort(mut request: ChatRequest, effort: &str) -> ChatRequest {
    request.reasoning_effort = Some(effort.to_owned());
    request
}

/// What the session of a launch reports when its model takes no effort at all.
fn reports_no_effort(model: &str) -> Option<Value> {
    Some(json!([{"value": model, "resolved": null, "effort": {"supports": false, "levels": null}}]))
}

/// The run directory's regular files and directories (names) and the contents of the two records
/// of the boundary, as they stand.
fn records_of(run_dir: &std::path::Path) -> (Vec<String>, Option<Vec<u8>>, Option<Vec<u8>>) {
    (
        names_in(run_dir),
        std::fs::read(run_dir.join("binding.json")).ok(),
        std::fs::read(run_dir.join("intent.json")).ok(),
    )
}

// E9a: the report of a launch that completes an unsent boundary refuses the effort.
// Given: a run whose adopted boundary has not been sent B, and a launch whose report says the model
//        takes no effort
// When: B is requested with an effort, twice
// Then: the refusal is typed and nothing is sent; the boundary's record (`binding.json`) is the one
//       adopted, byte for byte, and a second refusal changes no record; the launched tree's stop
//       record stays, its process, resident place and scratch end, and the boundary's own home stays
#[tokio::test(flavor = "multi_thread")]
async fn e9a_a_launch_refused_by_its_report_leaves_an_unsent_boundary_as_it_was() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    let sent = rig.mock.requests().len();
    let before = records_of(&held.run_dir);
    let home = binding(&held.run_dir)["home"].as_str().unwrap().to_owned();
    let _refuse = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
        providers::provider::claude_agent_sdk::EffortOverrideTarget::Run(RUN.into()),
        vec![reports_no_effort(MODEL), reports_no_effort(MODEL)],
    );
    let asked = with_effort(after_checkpoint(MODEL), "high");
    let mut after = Vec::new();
    for _ in 0..2 {
        let refused = rig.client.send(&rig.auth, &asked).await.unwrap_err();
        assert!(
            matches!(refused, providers::ProviderError::CapabilityRefused { .. }),
            "{refused:?}"
        );
        wait_retired().await;
        after.push(records_of(&held.run_dir));
    }
    assert_eq!(before.1, after[0].1, "the adopted record is as it was");
    assert_eq!(after[0], after[1], "a second refusal changes no record");
    assert!(
        std::fs::metadata(held.run_dir.join("launch.json")).is_ok(),
        "the stop record of the launched tree stays"
    );
    assert_eq!(names_in(&held.run_dir.join("stage")), [home]);
    assert_eq!(live_sessions(), 0);
    assert_eq!(providers::provider::claude_agent_sdk::resident_trees(), 0);
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    // The boundary is then completed once, by a request that asks for no effort.
    drop(_refuse);
    rig.client
        .send(&rig.auth, &after_checkpoint(MODEL))
        .await
        .unwrap();
    assert_eq!(rig.mock.requests().len(), sent + 1, "B is sent once");
    release_run(RUN);
    rig.settle().await;
}

// E9b: the report of a launch that stages a boundary candidate refuses the effort.
// Given: an answered run whose session was started with an effort, and a candidate launch whose
//        report says the model takes no effort
// When: the summary boundary is staged with an effort
// Then: the stage is refused with the typed refusal and no candidate is left (no directory, no
//       process, no resident place); the stopped session's record is as it was, no intent was written, and the
//       next request resumes the same session from its record
#[tokio::test(flavor = "multi_thread")]
async fn e9b_a_staging_candidate_refused_by_its_report_leaves_the_run_as_it_was() {
    let rig = Rig::new().await;
    let first = with_effort(
        request(
            MODEL,
            vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
        ),
        "high",
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let run_dir = run_copy_dir(RUN).unwrap();
    let before = records_of(&run_dir);
    let session = binding(&run_dir)["session_id"].clone();
    let sent = rig.mock.requests().len();
    let _refuse = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
        providers::provider::claude_agent_sdk::EffortOverrideTarget::Run(RUN.into()),
        vec![reports_no_effort(MODEL)],
    );
    let history = [message(Role::User, "hello"), answered.message];
    let refused = rig
        .client
        .stage_summary_boundary(
            &with_effort(after_checkpoint(MODEL), "high"),
            &history,
            &boundary(),
        )
        .await;
    assert!(
        matches!(
            refused.err(),
            Some(providers::ProviderError::CapabilityRefused { .. })
        ),
        "the candidate is refused by its report"
    );
    wait_retired().await;
    let after = records_of(&run_dir);
    assert_eq!(after.1, before.1, "the live session's record is as it was");
    assert_eq!(after.2, before.2, "no intent was written");
    assert!(
        names_in(&run_dir.join("stage")).is_empty(),
        "no candidate directory is left"
    );
    // As for any candidate that fails to launch, the session it was to replace was stopped first.
    assert_eq!(
        live_sessions(),
        0,
        "the replaced session was stopped, no candidate lives"
    );
    assert_eq!(providers::provider::claude_agent_sdk::resident_trees(), 0);
    assert_eq!(rig.mock.requests().len(), sent);
    let next = with_effort(
        request(
            MODEL,
            vec![
                message(Role::System, SYSTEM),
                message(Role::User, "hello"),
                history[1].clone(),
                message(Role::User, "and again"),
            ],
        ),
        "high",
    );
    rig.client.send(&rig.auth, &next).await.unwrap();
    assert_eq!(binding(&run_dir)["session_id"], session, "the same session");
    release_run(RUN);
    rig.settle().await;
}

/// The first turn of the run asked for `effort`, answered; the request that follows it carries
/// the same conversation and a new user input.
async fn answered_with_effort(
    rig: &Rig,
    effort: &str,
) -> (std::path::PathBuf, ChatRequest, ChatRequest) {
    let first = with_effort(
        request(
            MODEL,
            vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
        ),
        effort,
    );
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let next = |effort: &str| {
        with_effort(
            request(
                MODEL,
                vec![
                    message(Role::System, SYSTEM),
                    message(Role::User, "hello"),
                    answered.message.clone(),
                    message(Role::User, "and again"),
                ],
            ),
            effort,
        )
    };
    (run_copy_dir(RUN).unwrap(), next(effort), next("max"))
}

// E6a/E6b: an answered session's effort is fixed.
// Given: a run whose session was started with `high` and answered, live and then after the core
//        stopped (the run's copy and record stay)
// When: the next request asks for `max`
// Then: it is refused before anything is sent, saying that the session's effort is fixed and a new
//       run is the way to another effort, never that changing it back would continue; the run's
//       session record is as it was and the request with `high` goes on
#[tokio::test(flavor = "multi_thread")]
async fn e6_an_answered_sessions_effort_is_fixed_live_and_after_a_restart() {
    for stopped in [false, true] {
        let rig = Rig::new().await;
        let (run_dir, same, other) = answered_with_effort(&rig, "high").await;
        if stopped {
            stop_the_core(&rig).await;
        }
        let record = std::fs::read(run_dir.join("binding.json")).unwrap();
        let sent = rig.mock.requests().len();

        let refused = rig.client.send(&rig.auth, &other).await.unwrap_err();

        let reason = refused.to_string();
        assert!(
            reason.contains("effort is fixed") && reason.contains("new run"),
            "stopped={stopped}: {reason}"
        );
        assert!(
            !reason.contains("back to") && !reason.contains("change it back"),
            "stopped={stopped}: no way back is promised: {reason}"
        );
        assert_eq!(rig.mock.requests().len(), sent, "stopped={stopped}");
        wait_retired().await;
        assert_eq!(
            std::fs::read(run_dir.join("binding.json")).unwrap(),
            record,
            "stopped={stopped}: the record is as it was"
        );
        rig.client.send(&rig.auth, &same).await.unwrap();
        assert_eq!(rig.mock.requests().len(), sent + 1, "stopped={stopped}");
        release_run(RUN);
        rig.settle().await;
    }
}

// E6c/E6d: the report of the run's own session judges the effort it was started with.
// Given: a run whose session was started with `high` and answered, and the core stopped
// When: the resume launch of the run reports no effort for the model, and, as the control, the
//       resume launch of another run does (the run's own report is another one's)
// Then: the run's own resume is refused by its own report with the typed refusal and nothing is
//       sent; with the report of another run alone the same request is sent
#[tokio::test(flavor = "multi_thread")]
async fn e6_the_resumed_session_is_judged_by_its_own_report() {
    let rig = Rig::new().await;
    let (_run_dir, same, _) = answered_with_effort(&rig, "high").await;
    stop_the_core(&rig).await;
    let sent = rig.mock.requests().len();
    {
        let _other = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
            providers::provider::claude_agent_sdk::EffortOverrideTarget::Run("another-run".into()),
            vec![reports_no_effort(MODEL)],
        );
        let _own = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
            providers::provider::claude_agent_sdk::EffortOverrideTarget::Run(RUN.into()),
            vec![reports_no_effort(MODEL)],
        );

        let refused = rig.client.send(&rig.auth, &same).await.unwrap_err();

        assert!(
            matches!(refused, providers::ProviderError::CapabilityRefused { .. }),
            "{refused:?}"
        );
        assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
        wait_retired().await;
    }
    let _only_another = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
        providers::provider::claude_agent_sdk::EffortOverrideTarget::Run("another-run".into()),
        vec![reports_no_effort(MODEL)],
    );
    rig.client.send(&rig.auth, &same).await.unwrap();
    assert_eq!(rig.mock.requests().len(), sent + 1);
    release_run(RUN);
    rig.settle().await;
}

fn first_request(effort: Option<&str>) -> ChatRequest {
    let asked = request(
        MODEL,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
    );
    match effort {
        Some(effort) => with_effort(asked, effort),
        None => asked,
    }
}

// E4: a report that says nothing usable about the model.
// Given: launches whose report is missing, malformed, or lists other models only
// When: a run asks for an explicit effort, and then (the same report again) asks for none
// Then: the explicit effort is refused before anything is sent, naming why the data is unusable;
//       the request with no effort is sent as it is and its wire carries the effort and thinking
//       a run with a normal report and no effort carries
#[tokio::test(flavor = "multi_thread")]
async fn e4_an_unusable_report_refuses_an_explicit_effort_and_leaves_an_unspecified_one_alone() {
    let control = Rig::new().await;
    control
        .client
        .send(&control.auth, &first_request(None))
        .await
        .unwrap();
    let wire = |rig: &Rig| {
        let body = rig.mock.requests()[0].body.clone();
        (body["output_config"].clone(), body["thinking"].clone())
    };
    let normal = wire(&control);
    release_run(RUN);
    control.settle().await;

    let reports: [(&str, Option<Value>, &str); 3] = [
        ("no report", None, "bridge sent no model data"),
        ("malformed", Some(json!("garbage")), "invalid effort fields"),
        (
            "another model's",
            Some(json!([{"value": "claude-other-1", "resolved": null,
                "effort": {"supports": true, "levels": ["high"]}}])),
            "model not listed",
        ),
    ];
    for (what, report, why) in reports {
        let rig = Rig::new().await;
        let _report = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
            providers::provider::claude_agent_sdk::EffortOverrideTarget::Run(RUN.into()),
            vec![report.clone(), report],
        );

        let refused = rig
            .client
            .send(&rig.auth, &first_request(Some("high")))
            .await
            .unwrap_err();

        let reason = refused.to_string();
        assert!(
            matches!(refused, providers::ProviderError::CapabilityRefused { .. })
                && reason.contains("gave no usable effort data")
                && reason.contains(why),
            "{what}: {reason}"
        );
        assert_eq!(rig.mock.requests().len(), 0, "{what}: nothing was sent");
        wait_retired().await;

        rig.client
            .send(&rig.auth, &first_request(None))
            .await
            .unwrap();
        assert_eq!(
            wire(&rig),
            normal,
            "{what}: an unspecified effort is left alone"
        );
        release_run(RUN);
        rig.settle().await;
    }
}

// E12: a member switch whose target's report does not take the effort.
// Given: a run whose adopted boundary (nothing sent to its session) is to be completed on another
//        model, with an effort that model's launched session reports it takes none of
// When: B is requested, twice
// Then: each is refused with the typed refusal and nothing is sent; the run's session record and
//       boundary record are as they were, byte for byte (no transition was reported or saved);
//       B for the other model without an effort then reaches a new session once, and the record
//       names the boundary and the other model
#[tokio::test(flavor = "multi_thread")]
async fn e12_a_member_switch_to_a_session_that_does_not_take_the_effort_changes_no_record() {
    let rig = Rig::new().await;
    let held = adopt_boundary(&rig).await;
    let sent = rig.mock.requests().len();
    let before = records_of(&held.run_dir);
    {
        let _no_effort = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
            providers::provider::claude_agent_sdk::EffortOverrideTarget::Run(RUN.into()),
            vec![
                reports_no_effort(OTHER_MODEL),
                reports_no_effort(OTHER_MODEL),
            ],
        );
        for _ in 0..2 {
            let refused = rig
                .client
                .send(
                    &rig.auth,
                    &with_effort(after_checkpoint(OTHER_MODEL), "high"),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(refused, providers::ProviderError::CapabilityRefused { .. }),
                "{refused:?}"
            );
            wait_retired().await;
            assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
            let now = records_of(&held.run_dir);
            assert_eq!(now.1, before.1, "the session record is as it was");
            assert_eq!(binding(&held.run_dir)["model"], MODEL);
        }
    }

    rig.client
        .send(&rig.auth, &after_checkpoint(OTHER_MODEL))
        .await
        .unwrap();

    assert_eq!(
        rig.mock.requests().len(),
        sent + 1,
        "B reached one session, once"
    );
    let record = binding(&held.run_dir);
    assert_eq!(record["model"], OTHER_MODEL);
    assert_eq!(record["transition"]["boundary_id"], "boundary-1");
    release_run(RUN);
    rig.settle().await;
}
