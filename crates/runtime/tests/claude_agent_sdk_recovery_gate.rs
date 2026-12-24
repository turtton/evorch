#![cfg(target_os = "linux")]
//! The gate at the entry of a restart-summary recovery (the query `restart_summary_finding` and
//! the stage `stage_summary_boundary` that carry a restart fact): the SDK client runs against the
//! pinned (MCP-observing) bundle in the product sandbox and the offline loopback mock, and each
//! test drives the two entries through the client's own public seams.
//!
//! Every refusal says its reason by a fixed word (`[recovery_gate: <word>]`) and starts nothing,
//! sends nothing and leaves the run's record as it was. No test here waits on a clock: each waits
//! for the event it depends on (a held launch, a held response, a held retirement).
mod claude_agent_sdk_support;

use std::sync::Arc;

use claude_agent_sdk_support::continuity::HOST_INSTRUCTIONS as SYSTEM;
use claude_agent_sdk_support::held::Held;
use claude_agent_sdk_support::mock::Mock;
use claude_agent_sdk_support::observed_bundle_dir;
use providers::{
    ChatRequest, ContentBlock, LaunchAdmission, Message, ObservationContext, PreparedLaunch,
    ProviderAuth, ProviderClient, ProviderError, ResidentLaunchHost, Role, SummaryBoundaryHost,
    ToolSpec,
    provider::claude_agent_sdk::{
        ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, RunEnd, SdkLaunch, SdkSettings, StagedCandidate,
        begin_restart_stop, forget_run, hold_run_end_for_tests, hold_spawns_for_tests,
        install_host_services, live_sessions, max_resident_sessions, release_run,
        release_runs_confirmed, resident_trees, resident_waiting,
        retire_with_proc_source_for_tests, run_copy_dir, set_max_resident_sessions, suspend_all,
        wait_retired,
    },
    sdk_boundary::{BoundaryFact, RestartFact, SdkBoundary},
};
use sandbox::SpawnLedger;
use serde_json::json;

const MODEL: &str = "claude-sonnet-4-6";
const CHECKPOINT_TEXT: &str = "a summary stands here";
const LATEST: &str = "the latest input of the run";

/// Every test of this binary takes turns: the host services, the spawn hold, the resident limit
/// and the stop latch are one per process.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Rig {
    mock: Mock,
    client: Arc<ClaudeAgentSdkClient>,
    ledger: SpawnLedger,
    auth: ProviderAuth,
    _dir: test_socket_dir::SplitDir,
    bus: Arc<event_bus::EventBus>,
}

impl Rig {
    async fn new() -> Self {
        let mock = Mock::start().await;
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let bus = Arc::new(event_bus::EventBus::new(1024));
        install_host_services(ledger.clone(), &dir.sockets().join("sdk")).unwrap();
        let client = Arc::new(ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "claude".into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into()],
                bundle_dir: observed_bundle_dir(),
                launch: SdkLaunch::Offline {
                    addr: mock.addr,
                    ca,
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
        }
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

    fn registered(&self) -> u64 {
        self.ledger.child_stats().registered
    }

    /// What a refusal must leave as it was: the requests the model saw, the children the ledger
    /// registered and the run's records (`binding.json`, `launch.json`, and the names present).
    fn snapshot(&self, restored: &Restored) -> Snapshot {
        Snapshot {
            requests: self.mock.requests().len(),
            registered: self.registered(),
            record: std::fs::read(restored.run_dir.join("binding.json")).ok(),
            launch: std::fs::read(restored.run_dir.join("launch.json")).ok(),
            names: names_in(&restored.run_dir),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    requests: usize,
    registered: u64,
    record: Option<Vec<u8>>,
    launch: Option<Vec<u8>>,
    names: Vec<String>,
}

fn names_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn message(role: Role, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn host_tools(changed_read: bool) -> Vec<ToolSpec> {
    ["read", "grep"]
        .into_iter()
        .map(|name| {
            let mut properties =
                json!({"path": {"type": "string", "description": format!("for {name}")}});
            if changed_read && name == "read" {
                properties["offset"] = json!({"type": "integer"});
            }
            ToolSpec {
                name: name.into(),
                description: format!("A host tool of the recovery-gate test: {name}"),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: json!({
                    "type": "object",
                    "properties": properties,
                    "required": ["path"],
                }),
            }
        })
        .collect()
}

fn request(run: &str, messages: Vec<Message>, changed_read: bool) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        responses_replay: None,
        model: MODEL.into(),
        messages,
        tools: host_tools(changed_read),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        access_program: None,
        output_schema: None,
        tool_choice: None,
        observation: Some(ObservationContext {
            run_id: run.into(),
            ..Default::default()
        }),
    }
}

fn first_request(run: &str) -> ChatRequest {
    request(
        run,
        vec![message(Role::System, SYSTEM), message(Role::User, "hello")],
        false,
    )
}

/// The request after the checkpoint from a build whose `read` has another schema: what a restart
/// summary over a restored run is asked for.
fn after_checkpoint_changed(run: &str) -> ChatRequest {
    request(
        run,
        vec![
            message(Role::System, SYSTEM),
            message(Role::User, CHECKPOINT_TEXT),
            message(Role::User, LATEST),
        ],
        true,
    )
}

/// The facts of a restored run with no restart activation: the question carries them alone, the
/// stage beside the compaction.
fn restart_boundary(run: &str, with_compaction: bool) -> SdkBoundary {
    let mut facts = vec![BoundaryFact::Unactivated {
        restart: RestartFact::default(),
        evidence: None,
    }];
    if with_compaction {
        facts.push(BoundaryFact::Compaction {
            checkpoint: "ckpt-1".into(),
        });
    }
    SdkBoundary::new("boundary-1", run, facts).unwrap()
}

/// A run whose first turn was answered and whose core then stopped: its copy and record stay.
struct Restored {
    run: String,
    run_dir: std::path::PathBuf,
    before: Vec<Message>,
    changed: ProviderRequest,
}

type ProviderRequest = ChatRequest;

/// The first turns of `runs` are answered, and then the core stops.
async fn restore(rig: &Rig, runs: &[&str]) -> Vec<Restored> {
    let mut restored = Vec::new();
    for run in runs {
        let answered = rig
            .client
            .send(&rig.auth, &first_request(run))
            .await
            .unwrap();
        restored.push(Restored {
            run: (*run).to_owned(),
            run_dir: run_copy_dir(run).unwrap(),
            before: vec![
                message(Role::User, "hello"),
                answered.message,
                message(Role::User, LATEST),
            ],
            changed: after_checkpoint_changed(run),
        });
    }
    suspend_all().await;
    rig.settle().await;
    assert_eq!(live_sessions(), 0, "the core stopped");
    restored
}

/// What one entry did: the word of the gate that refused it, if one did, and its text.
struct Entered {
    word: Option<String>,
    text: Option<String>,
    candidate: Option<StagedCandidate>,
    live: bool,
}

fn word_of(text: &str) -> Option<String> {
    let rest = text.split_once("[recovery_gate: ")?.1;
    Some(rest.split_once(']')?.0.to_owned())
}

fn failed(error: &ProviderError) -> Entered {
    let text = error.to_string();
    Entered {
        word: word_of(&text),
        text: Some(text),
        candidate: None,
        live: false,
    }
}

/// E1: the read-only question the runtime asks before it stages a restart summary.
async fn query(client: &ClaudeAgentSdkClient, restored: &Restored) -> Entered {
    match client
        .restart_summary_finding(
            &restored.changed,
            &restored.before,
            &restart_boundary(&restored.run, false),
        )
        .await
    {
        Ok(found) => Entered {
            word: None,
            text: None,
            candidate: None,
            live: found.is_none(),
        },
        Err(error) => failed(&error),
    }
}

/// E2: the stage of the restart summary.
async fn stage(client: &ClaudeAgentSdkClient, restored: &Restored) -> Entered {
    match client
        .stage_summary_boundary(
            &restored.changed,
            &restored.before,
            &restart_boundary(&restored.run, true),
        )
        .await
    {
        Ok(candidate) => Entered {
            word: None,
            text: None,
            candidate: Some(candidate),
            live: false,
        },
        Err(error) => failed(&error),
    }
}

fn assert_refused(entered: &Entered, word: &str) {
    assert_eq!(entered.word.as_deref(), Some(word), "{:?}", entered.text);
    let text = entered.text.as_deref().unwrap();
    assert!(
        text.contains("Nothing was started or sent, and the run's record is unchanged."),
        "{text}"
    );
}

fn assert_not_refused(entered: &Entered) {
    assert_eq!(entered.word, None, "{:?}", entered.text);
}

/// The warnings the gate showed, by run: `(run, detail)` of every diagnostic that names it.
fn gate_diagnostics(events: &mut event_bus::EventReceiver) -> Vec<(String, String)> {
    let (seen, lag) = events.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was missed");
    seen.iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE
                    && diagnostic.detail.contains("[recovery_gate: ") =>
            {
                assert_eq!(diagnostic.severity, event_bus::DiagnosticSeverity::Warning);
                Some((
                    diagnostic.run_id.clone().unwrap_or_default(),
                    diagnostic.detail.clone(),
                ))
            }
            _ => None,
        })
        .collect()
}

/// How many children one staged candidate registers with the ledger: a control on a run of its
/// own, staged alone and dropped.
async fn children_of_one_candidate(rig: &Rig, control: &Restored) -> u64 {
    let before = rig.registered();
    let staged = stage(&rig.client, control).await;
    assert_not_refused(&staged);
    assert!(staged.candidate.is_some(), "{:?}", staged.text);
    let one = rig.registered() - before;
    assert!(one > 0, "a candidate starts a session");
    drop(staged);
    rig.settle().await;
    one
}

/// Polls `future` once: whether it is waiting for something.
async fn poll_once<F: std::future::Future + ?Sized>(
    future: &mut std::pin::Pin<Box<F>>,
) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx))).await
}

// Given: a restored run whose stage is held just before its candidate's process is spawned, and
//        eight more entries of the run (queries and stages) released together
// When: they all ask, and then the held stage goes on, is adopted, and the run is asked again
// Then: every one of the eight is refused as `recovering` and starts nothing (the model, the
//       ledger and the record are as they were); the held stage is the one candidate (the
//       children of a candidate that a control on another run counted), and the run is
//       `recovering` while its candidate waits; once adopted the mark is gone, and the question
//       finds a live session and says nothing
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_restart_entries_of_one_run_start_one_candidate() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["g1-run", "g1-control"]).await;
    let (run, control) = (&runs[0], &runs[1]);
    let one = children_of_one_candidate(&rig, control).await;

    let base = rig.registered();
    let held = hold_spawns_for_tests(true).unwrap();
    let (client, owned) = (rig.client.clone(), Arc::new(clone_of(run)));
    let mut first = tokio::spawn({
        let (client, owned) = (client.clone(), owned.clone());
        async move { stage(&client, &owned).await }
    });
    tokio::select! {
        () = held.reached() => {}
        _ = &mut first => panic!("the first stage ended before its launch was held"),
    }
    let before = rig.snapshot(run);
    let mut events = rig.bus.subscribe();

    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let burst: Vec<_> = (0..8)
        .map(|n| {
            let (client, owned, barrier) = (client.clone(), owned.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                if n % 2 == 0 {
                    query(&client, &owned).await
                } else {
                    stage(&client, &owned).await
                }
            })
        })
        .collect();
    for entered in burst {
        assert_refused(&entered.await.unwrap(), "recovering");
    }
    assert_eq!(
        rig.snapshot(run),
        before,
        "the eight refusals changed nothing"
    );
    assert_eq!(gate_diagnostics(&mut events).len(), 8);

    held.release();
    let staged = first.await.unwrap();
    hold_spawns_for_tests(false);
    assert_not_refused(&staged);
    let candidate = staged.candidate.expect("the held stage is the candidate");
    assert_eq!(rig.registered() - base, one, "one candidate");
    assert_refused(&query(&client, run).await, "recovering");

    candidate.adopt("boundary-1", "ckpt-1").unwrap();
    let after = query(&client, run).await;
    assert_not_refused(&after);
    assert!(after.live, "a live session is no restart's record");
    assert_eq!(rig.mock.requests().len(), 2, "nothing reached the model");

    release_run(&run.run);
    release_run(&control.run);
    rig.settle().await;
}

/// The run's inputs, owned, for a task.
fn clone_of(restored: &Restored) -> Restored {
    Restored {
        run: restored.run.clone(),
        run_dir: restored.run_dir.clone(),
        before: restored.before.clone(),
        changed: restored.changed.clone(),
    }
}

// Given: five restored runs, one after the other, with eight stages of the run asked together
// When: they race (no hold)
// Then: exactly one of the eight is let in (its candidate kept until the others returned) and
//       the seven others are refused as `recovering`; one candidate's children were registered
#[tokio::test(flavor = "multi_thread")]
async fn racing_restart_stages_of_one_run_launch_exactly_one() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let names = ["g2-a", "g2-b", "g2-c", "g2-d", "g2-e", "g2-control"];
    let runs = restore(&rig, &names).await;
    let one = children_of_one_candidate(&rig, &runs[5]).await;
    for run in &runs[..5] {
        let before = rig.registered();
        let owned = Arc::new(clone_of(run));
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let attempts: Vec<_> = (0..8)
            .map(|_| {
                let (client, owned, barrier) = (rig.client.clone(), owned.clone(), barrier.clone());
                tokio::spawn(async move {
                    barrier.wait().await;
                    stage(&client, &owned).await
                })
            })
            .collect();
        let mut results = Vec::new();
        for attempt in attempts {
            results.push(attempt.await.unwrap());
        }
        let through = results
            .iter()
            .filter(|entered| entered.candidate.is_some())
            .count();
        assert_eq!(through, 1, "{}", run.run);
        for entered in results.iter().filter(|entered| entered.candidate.is_none()) {
            assert_refused(entered, "recovering");
        }
        assert_eq!(rig.registered() - before, one, "{}: one candidate", run.run);
        drop(results);
        rig.settle().await;
    }
    for run in &names {
        release_run(run);
    }
    rig.settle().await;
}

// Given: a new run whose request is in flight (its response is held)
// When: both entries ask for it
// Then: both are refused as `busy`, each with one warning naming the run, and the request is
//       answered once released
#[tokio::test(flavor = "multi_thread")]
async fn a_request_in_flight_refuses_the_restart_entries_as_busy() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let run = Restored {
        run: "g3-run".into(),
        run_dir: std::path::PathBuf::new(),
        before: vec![message(Role::User, "hello"), message(Role::User, LATEST)],
        changed: after_checkpoint_changed("g3-run"),
    };
    let mut events = rig.bus.subscribe();
    rig.mock.hold_response(1);
    let mut in_flight = tokio::spawn({
        let (client, auth) = (rig.client.clone(), rig.auth.clone());
        async move { client.send(&auth, &first_request("g3-run")).await }
    });
    tokio::select! {
        () = rig.mock.wait_requests(1) => {}
        ended = &mut in_flight => panic!("the request ended before it was held: {ended:?}"),
    }

    assert_refused(&query(&rig.client, &run).await, "busy");
    assert_refused(&stage(&rig.client, &run).await, "busy");
    let seen = gate_diagnostics(&mut events);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(
        seen.iter()
            .all(|(run, detail)| run == "g3-run" && detail.contains("[recovery_gate: busy]")),
        "{seen:?}"
    );
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "nothing else reached the model"
    );

    rig.mock.release();
    in_flight.await.unwrap().unwrap();
    release_run("g3-run");
    rig.settle().await;
}

// Given: a restored run whose launch was prepared (its marker is held)
// When: both entries ask for it, and then its owner stages on the place it was granted
// Then: the entries are refused as `prepared`; the owner is not refused by the gate and gets its
//       candidate
#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_launch_refuses_others_and_lets_its_owner_by() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["g4-run"]).await;
    let run = &runs[0];
    let marker = rig
        .client
        .prepare_launch(&run.run)
        .expect("no slot: prepared");
    let before = rig.snapshot(run);

    assert_refused(&query(&rig.client, run).await, "prepared");
    assert_refused(&stage(&rig.client, run).await, "prepared");
    assert_eq!(rig.snapshot(run), before);

    let LaunchAdmission::Admitted(place) = rig.client.admit_or_queue(&run.run) else {
        panic!("a place was free");
    };
    let candidate = rig
        .client
        .stage_summary_placed(
            &run.changed,
            &run.before,
            &restart_boundary(&run.run, true),
            PreparedLaunch {
                guard: marker,
                place,
            },
        )
        .await
        .expect("its owner is let by");
    drop(candidate);
    rig.settle().await;
    release_run(&run.run);
    rig.settle().await;
}

// Given: a staged candidate of a run that carries no restart fact (a plain `stage_candidate`)
// When: both entries ask for the run, while it exists and after it was dropped and retired
// Then: both are refused as `candidate` while it exists; once it is gone the gate does not refuse
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_candidate_refuses_the_restart_entries_as_candidate() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let run = Restored {
        run: "g5-run".into(),
        run_dir: run_copy_dir("g5-run").unwrap(),
        before: vec![message(Role::User, "hello"), message(Role::User, LATEST)],
        changed: after_checkpoint_changed("g5-run"),
    };
    let candidate = rig
        .client
        .stage_candidate(&first_request("g5-run"))
        .await
        .expect("a candidate for a new run");
    let before = rig.snapshot(&run);
    assert_refused(&query(&rig.client, &run).await, "candidate");
    assert_refused(&stage(&rig.client, &run).await, "candidate");
    assert_eq!(rig.snapshot(&run), before, "the refusals changed nothing");

    drop(candidate);
    wait_retired().await;
    assert_not_refused(&query(&rig.client, &run).await);
    assert_not_refused(&stage(&rig.client, &run).await);
    release_run("g5-run");
    rig.settle().await;
}

// Given: a candidate dropped while its retirement is held at its first look
// When: both entries ask for the run, and another run is sent a request; then the retirement is
//       let go
// Then: the entries are refused as `retiring` and change nothing, the other run is answered, and
//       once the retirement is done the gate does not refuse and no mark is left; the
//       retirement's outcome is as it was (`Retired`)
//
// Two workers are named on purpose: the held retirement blocks its worker in a synchronous
// `recv()` (see `Held`), and the other run's request needs another worker to drive it. With one
// worker the test would wait on itself, since the release comes only after that request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retiring_session_refuses_as_retiring_and_its_outcome_stays() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let run = Restored {
        run: "g6-run".into(),
        run_dir: run_copy_dir("g6-run").unwrap(),
        before: vec![message(Role::User, "hello"), message(Role::User, LATEST)],
        changed: after_checkpoint_changed("g6-run"),
    };
    let candidate = rig
        .client
        .stage_candidate(&first_request("g6-run"))
        .await
        .unwrap();
    let (held, reached, release) = Held::new();
    retire_with_proc_source_for_tests(Some(("g6-run".into(), held)));
    drop(candidate);
    reached.notified().await;

    let before = rig.snapshot(&run);
    assert_refused(&query(&rig.client, &run).await, "retiring");
    assert_refused(&stage(&rig.client, &run).await, "retiring");
    assert_eq!(rig.snapshot(&run), before, "the refusals changed nothing");
    rig.client
        .send(&rig.auth, &first_request("g6-neighbour"))
        .await
        .expect("another run is not held up");

    drop(release);
    wait_retired().await;
    retire_with_proc_source_for_tests(None);
    assert_not_refused(&query(&rig.client, &run).await);
    assert_not_refused(&stage(&rig.client, &run).await);
    let ended = release_runs_confirmed(&["g6-run".to_owned()]).await;
    assert_eq!(ended[0].1, RunEnd::Retired);
    release_run("g6-neighbour");
    rig.settle().await;
}

// Given: a run with a live session whose end is under way (its retirement is held)
// When: the question asks for it, and the retirement is let go
// Then: the question waits (it is pending on its first poll) and, once the end is done, goes on
//       and is not refused by the gate; no end is pending then, and nothing was shown
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_that_meets_the_end_of_its_run_waits_for_it_and_shows_nothing() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let mut events = rig.bus.subscribe();
    let answered = rig
        .client
        .send(&rig.auth, &first_request("g7-run"))
        .await
        .unwrap();
    let run = Restored {
        run: "g7-run".into(),
        run_dir: run_copy_dir("g7-run").unwrap(),
        before: vec![
            message(Role::User, "hello"),
            answered.message,
            message(Role::User, LATEST),
        ],
        changed: after_checkpoint_changed("g7-run"),
    };
    let (held, reached, release) = Held::new();
    retire_with_proc_source_for_tests(Some(("g7-run".into(), held)));
    release_run("g7-run");
    reached.notified().await;
    assert!(providers::provider::claude_agent_sdk::end_pending_for_tests("g7-run"));

    let client = rig.client.clone();
    let mut asking = Box::pin(async move { query(&client, &run).await });
    assert!(
        poll_once(&mut asking).await.is_pending(),
        "an end under way is waited for"
    );
    drop(release);
    let entered = asking.await;
    wait_retired().await;
    retire_with_proc_source_for_tests(None);
    assert_not_refused(&entered);
    assert!(!providers::provider::claude_agent_sdk::end_pending_for_tests("g7-run"));
    assert!(gate_diagnostics(&mut events).is_empty());
    rig.settle().await;
}

// Given: a run whose end was published while its request is in flight (the slot is gone, the
//        request's reservation is not), a launch prepared for the run with a place taken, and
//        another run waiting for a place
// When: the stage is asked for on that place, and the question is asked
// Then: both are refused at once as `ended`; the place goes back and the waiting run gets it; the
//       request is answered once released
#[tokio::test(flavor = "multi_thread")]
async fn an_end_only_published_refuses_at_once_and_returns_the_place() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let run = Restored {
        run: "g8-run".into(),
        run_dir: run_copy_dir("g8-run").unwrap(),
        before: vec![message(Role::User, "hello"), message(Role::User, LATEST)],
        changed: after_checkpoint_changed("g8-run"),
    };
    let limit = max_resident_sessions();
    set_max_resident_sessions(2);
    rig.mock.hold_response(1);
    let mut in_flight = tokio::spawn({
        let (client, auth) = (rig.client.clone(), rig.auth.clone());
        async move { client.send(&auth, &first_request("g8-run")).await }
    });
    tokio::select! {
        () = rig.mock.wait_requests(1) => {}
        ended = &mut in_flight => panic!("the request ended before it was held: {ended:?}"),
    }
    release_run("g8-run");

    let marker = rig
        .client
        .prepare_launch("g8-run")
        .expect("the slot is gone");
    let LaunchAdmission::Admitted(place) = rig.client.admit_or_queue("g8-run") else {
        panic!("one place was free");
    };
    assert_eq!(resident_trees(), 2);
    let LaunchAdmission::Queued(mut waiting) = rig.client.admit_or_queue("g8-waiting") else {
        panic!("the table is full");
    };
    assert!(resident_waiting("g8-waiting"));
    let before = rig.snapshot(&run);

    let refused = rig
        .client
        .stage_summary_placed(
            &run.changed,
            &run.before,
            &restart_boundary("g8-run", true),
            PreparedLaunch {
                guard: marker,
                place,
            },
        )
        .await;
    let refused = failed(
        &refused
            .err()
            .expect("an end that was published is not recovered over"),
    );
    assert_refused(&refused, "ended");
    let granted = waiting
        .wait()
        .await
        .expect("the place was returned and granted");
    assert_refused(&query(&rig.client, &run).await, "ended");
    assert_eq!(rig.snapshot(&run), before, "the refusals changed nothing");
    drop(granted);

    rig.mock.release();
    let _ = in_flight.await;
    set_max_resident_sessions(limit);
    rig.settle().await;
}

// Given: runs in each state the gate names without a process: an end that never finishes, a
//        deleted run, and (last, as the latch cannot be lifted) a core that is stopping
// When: both entries ask for each, under virtual time
// Then: each answers its own fixed word: the end waited for is refused as `ending` only when the
//       one budget is spent
#[tokio::test(start_paused = true)]
async fn core_stopping_deleted_and_an_expired_end_are_refused_by_name() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let named = |run: &str| Restored {
        run: run.into(),
        run_dir: std::path::PathBuf::new(),
        before: vec![message(Role::User, "hello"), message(Role::User, LATEST)],
        changed: after_checkpoint_changed(run),
    };
    let (ending, deleted, stopping) = (
        named("g9-ending"),
        named("g9-deleted"),
        named("g9-stopping"),
    );

    let end = hold_run_end_for_tests("g9-ending");
    assert_refused(&query(&rig.client, &ending).await, "ending");
    assert_refused(&stage(&rig.client, &ending).await, "ending");
    drop(end);

    forget_run("g9-deleted");
    assert_refused(&query(&rig.client, &deleted).await, "deleted");
    assert_refused(&stage(&rig.client, &deleted).await, "deleted");

    let latch = begin_restart_stop();
    assert_refused(&query(&rig.client, &stopping).await, "core_stopping");
    assert_refused(&stage(&rig.client, &stopping).await, "core_stopping");
    drop(latch);
    assert_eq!(rig.mock.requests().len(), 0, "nothing reached the model");
}

// Given: a restored run whose restart candidate cannot be adopted (its record cannot be saved)
// When: the adoption fails, the failure is gone, and the run is asked about again
// Then: no recovery mark outlives the failed adoption: the question is not refused by the gate
#[tokio::test(flavor = "multi_thread")]
async fn no_recovery_mark_outlives_a_failed_adoption() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["g10-run"]).await;
    let run = &runs[0];
    let staged = stage(&rig.client, run).await;
    assert_not_refused(&staged);
    let candidate = staged.candidate.expect("a candidate");
    let blocker = run.run_dir.join("binding.json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    assert!(candidate.adopt("boundary-1", "ckpt-1").is_err());
    rig.settle().await;
    std::fs::remove_dir(&blocker).unwrap();

    assert_not_refused(&query(&rig.client, run).await);
    release_run(&run.run);
    rig.settle().await;
}
