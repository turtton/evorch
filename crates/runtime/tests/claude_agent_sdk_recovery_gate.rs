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
        AcceptedInput, ClaudeAgentSdkClient, IdentityRecord, OFFLINE_ACCOUNT_ID, ProcSource,
        ProcStat, RecordFault, RunEnd, STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG, SdkLaunch,
        SdkSettings, StagedCandidate, accept_input, acknowledge_first_response, begin_restart_stop,
        current_refusal, fail_next_identity_read_for_tests, fail_the_spawn_for_tests, forget_run,
        grant_continue, hold_run_end_for_tests, hold_spawns_for_tests, install_host_services,
        live_sessions, max_resident_sessions, refuse_stop_for_tests, release_run,
        release_runs_confirmed, resident_trees, resident_waiting,
        retire_with_proc_source_for_tests, run_copy_dir, script_launch_record_faults_for_tests,
        set_max_resident_sessions, stop_hold_for_tests, suspend_all_confirmed_for_tests,
        wait_retired,
    },
    sdk_boundary::{
        BoundaryFact, CopyFault, Finding, FinishedFact, FinishedPhase, RestartFact, RestoredFact,
        SdkBoundary,
    },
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
    // Confirmed: a restart summary is judged against the process table at its stage, and the last
    // processes of a stopped tree are still being reaped when `suspend_all` returns.
    suspend_all_confirmed_for_tests().await;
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

// ---------------------------------------------------------------------------------------------
// The stop judgement at the stage of a restart summary (recovery PR C): a restart summary whose
// old session's tree is not confirmed stopped is refused, keeps the run's records, and can be
// lifted once by the user's explicit confirmation of the very refusal they saw.
// ---------------------------------------------------------------------------------------------

/// The facts of a run restored by a cold start whose copy is gone: the restart that found it and
/// the compaction the summary commits. Unlike [`restart_boundary`] its restart is explicit, so
/// that a refusal keeps it for the run's next entry.
fn cold_boundary(run: &str) -> SdkBoundary {
    SdkBoundary::new(
        "boundary-1",
        run,
        vec![
            BoundaryFact::Cold(RestartFact {
                old_build: Some("predecessor-build".into()),
                new_build: Some("this-build".into()),
                ..RestartFact::default()
            }),
            BoundaryFact::Compaction {
                checkpoint: "ckpt-1".into(),
            },
        ],
    )
    .unwrap()
}

/// The request after the checkpoint with the catalog the run's session was started with.
fn unchanged_after_checkpoint(run: &str) -> ChatRequest {
    request(
        run,
        vec![
            message(Role::System, SYSTEM),
            message(Role::User, CHECKPOINT_TEXT),
            message(Role::User, LATEST),
        ],
        false,
    )
}

/// The stage of a cold restart's summary of a run whose copy was lost (see [`lose_the_copy`]).
async fn stage_cold(client: &ClaudeAgentSdkClient, restored: &Restored) -> Entered {
    match client
        .stage_summary_boundary(
            &unchanged_after_checkpoint(&restored.run),
            &restored.before,
            &cold_boundary(&restored.run),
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

/// The copy of the run's transcript is gone, as after a cold start over a lost copy.
fn lose_the_copy(restored: &Restored) {
    std::fs::remove_dir_all(restored.run_dir.join("config")).unwrap();
}

/// The run's launch record is gone: its old tree is not recorded, so its stop cannot be confirmed.
fn drop_the_launch_record(restored: &Restored) {
    std::fs::remove_file(restored.run_dir.join("launch.json")).unwrap();
}

/// What the user's Continue (ContinueChat) does for the refusal they observed: the runtime grants the number
/// it observed with the explicit action.
fn confirm_what_was_shown(run: &str) -> Option<u64> {
    grant_continue(run, current_refusal(run))
}

fn assert_stop_refused(entered: &Entered, word: &str, tag: &str) {
    assert_eq!(entered.word, None, "not a refusal of the gate");
    let text = entered.text.as_deref().expect("the entry was refused");
    assert!(text.contains(&format!("{tag} {word}]")), "{text}");
    assert!(
        text.contains("Nothing was started or sent, and the run's records are kept."),
        "{text}"
    );
}

/// The stop diagnostics shown, by run.
fn stop_diagnostics(events: &mut event_bus::EventReceiver) -> Vec<(String, String)> {
    let (seen, lag) = events.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was missed");
    seen.iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::PROVIDER_STOP_UNCONFIRMED =>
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

fn binding_json(restored: &Restored) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(restored.run_dir.join("binding.json")).unwrap()).unwrap()
}

/// A process table that lists exactly the processes the run's launch record names, all running.
struct Alive(Vec<(u32, u64)>);

impl Alive {
    fn of(restored: &Restored) -> Self {
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(restored.run_dir.join("launch.json")).unwrap())
                .unwrap();
        let tree = &record["tree"];
        let proc = |value: &serde_json::Value| {
            (
                u32::try_from(value["pid"].as_u64().unwrap()).unwrap(),
                value["start"].as_u64().unwrap(),
            )
        };
        let mut procs = vec![proc(&tree["root"])];
        procs.extend(tree["init"].as_object().map(|_| proc(&tree["init"])));
        procs.extend(tree["members"].as_array().unwrap().iter().map(proc));
        Self(procs)
    }
}

impl ProcSource for Alive {
    fn pids(&self) -> Result<Vec<u32>, String> {
        // This very process is listed, or the table would prove nothing.
        Ok(std::iter::once(std::process::id())
            .chain(self.0.iter().map(|(pid, _)| *pid))
            .collect())
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        // `stat_recorded` is this: the recorded start time and a process that is alive.
        Ok(self
            .0
            .iter()
            .find(|(recorded, _)| *recorded == pid)
            .map(|(_, start)| ProcStat {
                state: 'S',
                ppid: 1,
                pgid: 1,
                sid: 1,
                start: *start,
            }))
    }

    fn ns_pids(&self, _: u32) -> Result<Option<Vec<u32>>, String> {
        Ok(None)
    }
}

/// A process table that cannot be read.
struct Unreadable;

impl ProcSource for Unreadable {
    fn pids(&self) -> Result<Vec<u32>, String> {
        Err("the process table cannot be read".into())
    }

    fn stat(&self, _: u32) -> Result<Option<ProcStat>, String> {
        Err("the process table cannot be read".into())
    }

    fn ns_pids(&self, _: u32) -> Result<Option<Vec<u32>>, String> {
        Err("the process table cannot be read".into())
    }
}

// Given: a restored run whose launch record is gone (its old tree is not recorded)
// When: its restart summary is staged
// Then: the stage is refused after the gate, the record's verification and the settlement, with
//       the stop's own word and tag; nothing was started or sent, the records are byte for byte as
//       they were, one diagnostic names the run, and the run's directory survives the end of its
//       terminal phase (an unconfirmed stop keeps what a retry needs)
#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_stop_is_refused_after_the_gate_and_sends_nothing() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s1-run"]).await;
    let run = &runs[0];
    drop_the_launch_record(run);
    let mut events = rig.bus.subscribe();
    let before = rig.snapshot(run);

    let entered = stage(&rig.client, run).await;
    assert_stop_refused(&entered, "not_recorded", STOP_UNCONFIRMED_TAG);
    assert_eq!(rig.snapshot(run), before, "the refusal changed nothing");
    let shown = stop_diagnostics(&mut events);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(shown[0].0, run.run);
    assert!(shown[0].1.contains("cause=not_recorded"), "{shown:?}");
    let hold = stop_hold_for_tests(&run.run).expect("the refusal is held");
    assert!(hold.granted.is_none() && !hold.spent, "{hold:?}");
    assert_eq!(current_refusal(&run.run), Some(hold.refusal));

    release_run(&run.run);
    wait_retired().await;
    assert_eq!(
        rig.snapshot(run),
        before,
        "the end of the terminal phase removed nothing of a held run"
    );
    assert_eq!(rig.mock.requests().len(), 1, "only the first turn was sent");
    forget_run(&run.run);
    wait_retired().await;
    assert!(!run.run_dir.exists(), "the deletion removes everything");
    assert_eq!(current_refusal(&run.run), None);
    rig.settle().await;
}

// Given: a refused restart summary of a run (its launch record is gone) and a control run whose
//        summary is staged alone
// When: the user's confirmation of the refusal they saw is granted, and the run's summary is
//       staged again
// Then: it goes through once: its children are the control's (one candidate), the hold is gone
//       with the session that was started, and the confirmation is spent
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_lets_one_restart_summary_through_and_is_spent() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s2-run", "s2-control"]).await;
    let (run, control) = (&runs[0], &runs[1]);
    let one = children_of_one_candidate(&rig, control).await;
    drop_the_launch_record(run);

    assert_stop_refused(
        &stage(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    let shown = current_refusal(&run.run).expect("held");
    let before = rig.snapshot(run);
    assert_eq!(confirm_what_was_shown(&run.run), Some(shown));
    assert_eq!(
        rig.snapshot(run),
        before,
        "a grant writes and starts nothing"
    );

    let base = rig.registered();
    let staged = stage(&rig.client, run).await;
    assert_not_refused(&staged);
    assert_eq!(staged.text, None, "{:?}", staged.text);
    let candidate = staged
        .candidate
        .expect("the confirmed summary went through");
    assert_eq!(rig.registered() - base, one, "one candidate");
    assert_eq!(stop_hold_for_tests(&run.run), None, "the hold is over");
    assert_eq!(
        grant_continue(&run.run, Some(shown)),
        None,
        "a spent number is not granted again"
    );

    drop(candidate);
    release_run(&run.run);
    release_run(&control.run);
    rig.settle().await;
}

// Given: a refused restart summary with its confirmation granted
// When: eight stages of the run are released together, one hundred ... of them by the gate
// Then: exactly one is let in (its candidate is kept until the others returned) and the seven
//       others are refused as `recovering`; the confirmation is spent once and one candidate's
//       children were registered
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_restart_summaries_spend_a_grant_once() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s3-run", "s3-control"]).await;
    let (run, control) = (&runs[0], &runs[1]);
    let one = children_of_one_candidate(&rig, control).await;
    drop_the_launch_record(run);
    assert_stop_refused(
        &stage(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    assert!(confirm_what_was_shown(&run.run).is_some());

    let base = rig.registered();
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
    assert_eq!(through, 1, "one summary is let in");
    for entered in results.iter().filter(|entered| entered.candidate.is_none()) {
        assert_refused(entered, "recovering");
    }
    assert_eq!(rig.registered() - base, one, "one candidate");
    drop(results);
    rig.settle().await;
    release_run(&run.run);
    release_run(&control.run);
    rig.settle().await;
}

// Given: runs the gate or the record's verification refuses: a request in flight (`busy`) and a
//        record of another account, both with their launch record gone
// When: their restart summaries are staged
// Then: the refusals are the gate's and the record's own, no stop diagnostic is shown and no hold
//       is made: the stop is judged only for a summary that is otherwise allowed
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_or_record_refusal_makes_no_hold() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let mut events = rig.bus.subscribe();
    let runs = restore(&rig, &["s4-account"]).await;
    let account = &runs[0];
    drop_the_launch_record(account);
    let mut record = binding_json(account);
    record["account"] = json!("another-account");
    std::fs::write(
        account.run_dir.join("binding.json"),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
    .unwrap();
    let entered = stage(&rig.client, account).await;
    let text = entered.text.as_deref().expect("refused");
    assert!(
        text.contains("cannot be resumed") && !text.contains("stop_unconfirmed"),
        "{text}"
    );
    assert_eq!(stop_hold_for_tests(&account.run), None);

    let busy = Restored {
        run: "s4-busy".into(),
        run_dir: std::path::PathBuf::new(),
        before: vec![message(Role::User, "hello"), message(Role::User, LATEST)],
        changed: after_checkpoint_changed("s4-busy"),
    };
    let next = rig.mock.requests().len() + 1;
    rig.mock.hold_response(next);
    let mut in_flight = tokio::spawn({
        let (client, auth) = (rig.client.clone(), rig.auth.clone());
        async move { client.send(&auth, &first_request("s4-busy")).await }
    });
    tokio::select! {
        () = rig.mock.wait_requests(next) => {}
        ended = &mut in_flight => panic!("the request ended before it was held: {ended:?}"),
    }
    assert_refused(&stage(&rig.client, &busy).await, "busy");
    assert_eq!(stop_hold_for_tests(&busy.run), None);
    assert!(stop_diagnostics(&mut events).is_empty());

    rig.mock.release();
    in_flight.await.unwrap().unwrap();
    release_run("s4-busy");
    release_run(&account.run);
    rig.settle().await;
}

// Given: a refusal that was granted, and then a normal request of the run that resumes its
//        session while its launch record is written, removed and not written again (the marker
//        and the final write fail)
// When: the session is stopped (confirmed) and the restart summary is staged again
// Then: the granted number was voided by the launch (nothing is consumed on a record the launch
//       changed): the stage is refused again with a new number, and nothing is granted
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_launch_whose_marker_is_absent_voids_the_grant() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s5-run"]).await;
    let run = &runs[0];
    drop_the_launch_record(run);
    assert_stop_refused(
        &stage(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    let first = current_refusal(&run.run).unwrap();
    assert_eq!(confirm_what_was_shown(&run.run), Some(first));

    script_launch_record_faults_for_tests(
        &run.run,
        vec![RecordFault::Io, RecordFault::None, RecordFault::Io],
    );
    let resume = request(
        &run.run,
        std::iter::once(message(Role::System, SYSTEM))
            .chain(run.before.iter().cloned())
            .collect(),
        false,
    );
    let answered = rig
        .client
        .send(&rig.auth, &resume)
        .await
        .expect("the run's own session resumes on the catalog it holds");
    let latest = Restored {
        run: run.run.clone(),
        run_dir: run.run_dir.clone(),
        before: run
            .before
            .iter()
            .cloned()
            .chain([answered.message, message(Role::User, LATEST)])
            .collect(),
        changed: after_checkpoint_changed(&run.run),
    };
    assert!(
        !run.run_dir.join("launch.json").exists(),
        "the marker was replaced by a removal and the final write failed"
    );
    suspend_all_confirmed_for_tests().await;
    rig.settle().await;

    // The session is now this core's own, on the catalog it was started with: the latest history
    // is summarized over a lost copy, as after a cold start.
    lose_the_copy(run);
    let base = rig.registered();
    let entered = stage_cold(&rig.client, &latest).await;
    assert_stop_refused(&entered, "not_recorded", STOP_UNCONFIRMED_TAG);
    let hold = stop_hold_for_tests(&run.run).expect("refused again");
    assert!(hold.refusal > first, "a new number: {hold:?}");
    assert_eq!(hold.granted, None);
    assert_eq!(grant_continue(&run.run, Some(first)), None);
    assert_eq!(rig.registered(), base, "nothing was started");
    release_run(&run.run);
    rig.settle().await;
}

// Given: a run whose launch record names a tree, a table that cannot be read, and a table that
//        shows the tree running
// When: the summary is staged on the unreadable table (refused, then confirmed by the user), and
//       then on the table that shows the tree running, and finally on the real one
// Then: the unreadable table refuses as `unobservable`; the confirmation does not let a tree
//       that is seen running through (`still_running`, with a new number and no grant, nothing
//       started or sent); on the real table, where the tree is gone, the evidence passes
#[tokio::test(flavor = "multi_thread")]
async fn still_running_refuses_a_granted_summary_at_the_real_stage() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s6-run", "s6-control"]).await;
    let (run, control) = (&runs[0], &runs[1]);
    let one = children_of_one_candidate(&rig, control).await;

    let boundary = restart_boundary(&run.run, true);
    let boundary = &boundary;
    let observing = |source: &'static dyn ProcSource| {
        let (client, run) = (rig.client.clone(), run);
        async move {
            match client
                .stage_summary_boundary_observing(&run.changed, &run.before, boundary, source)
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
    };
    let alive: &'static Alive = Box::leak(Box::new(Alive::of(run)));
    let unreadable: &'static Unreadable = &Unreadable;

    assert_stop_refused(
        &observing(unreadable).await,
        "unobservable",
        STOP_UNCONFIRMED_TAG,
    );
    let first = current_refusal(&run.run).unwrap();
    assert_eq!(confirm_what_was_shown(&run.run), Some(first));
    let (base, sent) = (rig.registered(), rig.mock.requests().len());
    let before = rig.snapshot(run);

    assert_stop_refused(
        &observing(alive).await,
        "still_running",
        STOP_UNCONFIRMED_TAG,
    );
    let hold = stop_hold_for_tests(&run.run).unwrap();
    assert!(hold.refusal > first && hold.granted.is_none(), "{hold:?}");
    assert_eq!(rig.registered(), base, "nothing was started");
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    assert_eq!(rig.snapshot(run), before);

    let staged = stage(&rig.client, run).await;
    assert_not_refused(&staged);
    let candidate = staged.candidate.expect("the tree is gone: evidence");
    assert_eq!(rig.registered() - base, one, "one candidate");
    drop(candidate);
    release_run(&run.run);
    release_run(&control.run);
    rig.settle().await;
}

// Given: a restored run whose launch record is gone, and failures in what follows the stop's
//        judgement: the marker cannot be written or removed ([Io, Io], [Io, DirSync],
//        [DirSync, DirSync]) and the spawn fails
// When: the refusal is confirmed and the summary is staged, it fails to launch, the run's terminal
//       phase ends, and the user confirms again
// Then: after each failure the run's records are all still there, a new refusal has a new number
//       (the spent one is never reused), and the confirmed retry starts one candidate (the control's
//       children)
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_that_cannot_launch_keeps_the_records_for_the_next_continue() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s7-a", "s7-b", "s7-c", "s7-d", "s7-control"]).await;
    let one = children_of_one_candidate(&rig, &runs[4]).await;
    let cases: [(&str, Option<Vec<RecordFault>>); 4] = [
        ("[Io, Io]", Some(vec![RecordFault::Io, RecordFault::Io])),
        (
            "[Io, DirSync]",
            Some(vec![RecordFault::Io, RecordFault::DirSync]),
        ),
        (
            "[DirSync, DirSync]",
            Some(vec![RecordFault::DirSync, RecordFault::DirSync]),
        ),
        ("the spawn fails", None),
    ];
    for (run, (name, faults)) in runs.iter().zip(cases) {
        drop_the_launch_record(run);
        assert_stop_refused(
            &stage(&rig.client, run).await,
            "not_recorded",
            STOP_UNCONFIRMED_TAG,
        );
        let first = current_refusal(&run.run).unwrap();
        assert_eq!(confirm_what_was_shown(&run.run), Some(first), "{name}");

        match &faults {
            Some(faults) => script_launch_record_faults_for_tests(&run.run, faults.clone()),
            None => fail_the_spawn_for_tests(true),
        }
        let failed_launch = stage(&rig.client, run).await;
        fail_the_spawn_for_tests(false);
        assert!(
            failed_launch.candidate.is_none() && failed_launch.text.is_some(),
            "{name}: {:?}",
            failed_launch.text
        );
        // The failure is the injected one (the record that could be neither marked nor removed,
        // or the spawn), not a refusal of the stop, and the number it was confirmed with is spent.
        let text = failed_launch.text.as_deref().unwrap_or_default();
        let cause = match &faults {
            Some(_) => "Nothing was started",
            None => "the spawn failed, as a test made it",
        };
        assert!(
            text.contains(cause),
            "{name}: not the injected failure: {text}"
        );
        assert!(!text.contains(STOP_UNCONFIRMED_TAG), "{name}: {text}");
        let spent = stop_hold_for_tests(&run.run).expect("the refusal is still held");
        assert_eq!(spent.refusal, first, "{name}: no new refusal was made");
        assert!(spent.spent, "{name}: the number is spent: {spent:?}");
        let after_failure = rig.snapshot(run);
        assert!(after_failure.record.is_some(), "{name}: the binding stays");
        release_run(&run.run);
        wait_retired().await;
        let kept = rig.snapshot(run);
        assert_eq!(
            (kept.record, kept.launch, kept.names),
            (
                after_failure.record,
                after_failure.launch,
                after_failure.names
            ),
            "{name}: the end of the terminal phase removed nothing"
        );
        assert!(current_refusal(&run.run).is_some(), "{name}: still held");

        let again = stage(&rig.client, run).await;
        let text = again.text.as_deref().unwrap_or_default();
        assert!(
            text.contains(STOP_UNCONFIRMED_TAG),
            "{name}: refused again, the spent number is not used: {text}"
        );
        let second = current_refusal(&run.run).unwrap();
        assert!(second > first, "{name}");
        assert_eq!(confirm_what_was_shown(&run.run), Some(second), "{name}");
        let base_again = rig.registered();
        let staged = stage(&rig.client, run).await;
        assert_not_refused(&staged);
        let candidate = staged.candidate.expect("the confirmed retry goes through");
        assert_eq!(rig.registered() - base_again, one, "{name}: one candidate");
        drop(candidate);
        release_run(&run.run);
        rig.settle().await;
    }
    release_run(&runs[4].run);
    rig.settle().await;
}

// Given: runs whose records the judgement cannot read: a launch record that is a directory, a
//        binding that cannot be read once at the refusal (the verified binding stays), and a
//        verified binding that cannot be read once at the grant
// When: the summary is staged and refused, the record is read again, and the summary is retried
//       with the facts the refusal kept
// Then: an unreadable record refuses with its own tag and no grant is possible on it; the next
//       attempt on a readable record is refused again with a new number and the ordinary tag; the
//       confirmation of that number lets the retry through, and the session it replaces is the
//       run's own original one
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_record_is_refused_without_a_grant_and_kept() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s8-launch", "s8-binding", "s8-grant", "s8-control"]).await;
    let one = children_of_one_candidate(&rig, &runs[3]).await;

    // A launch record that is a directory.
    let run = &runs[0];
    std::fs::remove_file(run.run_dir.join("launch.json")).unwrap();
    std::fs::create_dir(run.run_dir.join("launch.json")).unwrap();
    assert_stop_refused(
        &stage(&rig.client, run).await,
        "record_invalid",
        STOP_UNREADABLE_TAG,
    );
    let text = stage(&rig.client, run).await.text.unwrap();
    assert!(
        text.contains("Continue (with an empty composer) cannot confirm this stop while the run's launch or session record cannot be read"),
        "{text}"
    );
    let first = current_refusal(&run.run).unwrap();
    assert_eq!(
        confirm_what_was_shown(&run.run),
        None,
        "nothing to grant on it"
    );
    release_run(&run.run);
    wait_retired().await;
    assert!(
        run.run_dir.join("binding.json").exists(),
        "the records stay"
    );
    std::fs::remove_dir(run.run_dir.join("launch.json")).unwrap();
    assert_stop_refused(
        &stage(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    let second = current_refusal(&run.run).unwrap();
    assert!(second > first);
    assert_eq!(confirm_what_was_shown(&run.run), Some(second));
    let base = rig.registered();
    let staged = stage(&rig.client, run).await;
    assert_not_refused(&staged);
    assert_eq!(rig.registered() - base, one);
    drop(staged);
    release_run(&run.run);
    rig.settle().await;

    // The binding's identity cannot be read at the refusal: the facts' reference is not lost.
    let run = &runs[1];
    lose_the_copy(run);
    drop_the_launch_record(run);
    let original = binding_json(run)["session_id"].clone();
    fail_next_identity_read_for_tests(&run.run, IdentityRecord::Binding);
    assert_stop_refused(
        &stage_cold(&rig.client, run).await,
        "not_recorded",
        STOP_UNREADABLE_TAG,
    );
    let hold = stop_hold_for_tests(&run.run).unwrap();
    assert!(
        hold.binding_unconfirmable && !hold.launch_unconfirmable,
        "{hold:?}"
    );
    assert!(
        hold.verified && hold.verified_is_current && hold.facts == 1,
        "{hold:?}"
    );
    assert_eq!(confirm_what_was_shown(&run.run), None);
    let base = rig.registered();
    let entered = stage_cold(&rig.client, run).await;
    assert_stop_refused(&entered, "not_recorded", STOP_UNCONFIRMED_TAG);
    assert!(current_refusal(&run.run).unwrap() > hold.refusal);
    assert_eq!(rig.registered(), base, "nothing was started");
    assert!(confirm_what_was_shown(&run.run).is_some());
    let staged = stage_cold(&rig.client, run).await;
    assert_not_refused(&staged);
    assert_eq!(rig.registered() - base, one);
    staged
        .candidate
        .unwrap()
        .adopt("boundary-1", "ckpt-1")
        .unwrap();
    assert_eq!(
        binding_json(run)["transition"]["replaced"],
        original,
        "the session it replaced is the run's own"
    );
    release_run(&run.run);
    rig.settle().await;

    // The verified binding cannot be read once at the grant.
    let run = &runs[2];
    lose_the_copy(run);
    drop_the_launch_record(run);
    let original = binding_json(run)["session_id"].clone();
    assert_stop_refused(
        &stage_cold(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    let refused = current_refusal(&run.run).unwrap();
    fail_next_identity_read_for_tests(&run.run, IdentityRecord::Binding);
    assert_eq!(grant_continue(&run.run, Some(refused)), None);
    let hold = stop_hold_for_tests(&run.run).unwrap();
    assert!(
        hold.spent && hold.verified && hold.verified_is_current,
        "{hold:?}"
    );
    assert_stop_refused(
        &stage_cold(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    assert!(current_refusal(&run.run).unwrap() > refused);
    assert!(confirm_what_was_shown(&run.run).is_some());
    let base = rig.registered();
    let staged = stage_cold(&rig.client, run).await;
    assert_not_refused(&staged);
    assert_eq!(rig.registered() - base, one);
    staged
        .candidate
        .unwrap()
        .adopt("boundary-1", "ckpt-1")
        .unwrap();
    assert_eq!(binding_json(run)["transition"]["replaced"], original);
    release_run(&run.run);
    release_run(&runs[3].run);
    rig.settle().await;
}

// Given: a refusal that was confirmed
// When: the core's services are installed again (a new core in the process), and the summary is
//       staged
// Then: the new core holds none of the old one's hold or confirmation: the stage is refused again
//       with a hold of its own and no grant, and the old number grants nothing; the records on
//       disk were not touched
#[tokio::test(flavor = "multi_thread")]
async fn a_new_core_drops_the_hold_and_its_grant() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["s9-run"]).await;
    let run = &runs[0];
    drop_the_launch_record(run);
    assert_stop_refused(
        &stage(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    let first = current_refusal(&run.run).unwrap();
    assert_eq!(confirm_what_was_shown(&run.run), Some(first));
    let before = rig.snapshot(run);

    install_host_services(rig.ledger.clone(), &rig._dir.sockets().join("sdk")).unwrap();
    assert_eq!(current_refusal(&run.run), None);
    assert_eq!(stop_hold_for_tests(&run.run), None);
    assert_eq!(grant_continue(&run.run, Some(first)), None);
    assert_eq!(rig.snapshot(run), before, "the records were not touched");

    assert_stop_refused(
        &stage(&rig.client, run).await,
        "not_recorded",
        STOP_UNCONFIRMED_TAG,
    );
    let hold = stop_hold_for_tests(&run.run).unwrap();
    assert!(hold.refusal > first && hold.granted.is_none(), "{hold:?}");
    release_run(&run.run);
    rig.settle().await;
}

// Given: a run with a live session and a refusal held for it (the run's record is as a refused
//        summary leaves it)
// When: the live session ends with the run's terminal phase, and the run's thread is then deleted
// Then: the end of the live session removed nothing of the run's directory (the end that a live
//       session's drop carries out is the same one as for an idle run); the deletion removes it all
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_keeps_the_records_through_the_end_of_a_live_session() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    rig.client
        .send(&rig.auth, &first_request("s10-run"))
        .await
        .unwrap();
    let dir = run_copy_dir("s10-run").unwrap();
    let hold = refuse_stop_for_tests("s10-run");
    assert_eq!(current_refusal("s10-run"), Some(hold));
    release_run("s10-run");
    wait_retired().await;
    rig.settle().await;
    assert!(dir.join("binding.json").exists(), "{:?}", names_in(&dir));
    assert!(dir.join("config").exists(), "{:?}", names_in(&dir));

    forget_run("s10-run");
    wait_retired().await;
    assert!(!dir.exists(), "the deletion removes everything");
    assert_eq!(current_refusal("s10-run"), None);
    rig.settle().await;
}

// ---------------------------------------------------------------------------------------------
// A restart's summary of a copy that cannot be trusted (recovery PR D): the question and the stage
// name the one finding for a lone planned or cold restart, only while the host holds exactly one
// unsent user input after the position the record confirmed.
// ---------------------------------------------------------------------------------------------

/// One valid pixel, as a user's image block carries it.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// The run's transcript copy with the text of its first assistant message changed: the same IDs,
/// lines and blocks, other content.
fn alter_the_copy(restored: &Restored) {
    fn transcript(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = transcript(&path) {
                    return Some(found);
                }
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                return Some(path);
            }
        }
        None
    }
    let path = transcript(&restored.run_dir.join("config").join("projects"))
        .expect("the copy holds a transcript");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let (index, mut entry) = lines
        .iter()
        .enumerate()
        .find_map(|(index, line)| {
            let entry = serde_json::from_str::<serde_json::Value>(line).ok()?;
            (entry["type"] == "assistant" && entry["message"]["content"][0]["type"] == "text")
                .then_some((index, entry))
        })
        .expect("the copy holds an assistant text");
    let altered = format!(
        "{} (altered)",
        entry["message"]["content"][0]["text"].as_str().unwrap()
    );
    entry["message"]["content"][0]["text"] = json!(altered);
    lines[index] = serde_json::to_string(&entry).unwrap();
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// The run's inputs with the host history after the two confirmed messages changed to `after`.
fn with_unsent(restored: &Restored, after: Vec<Message>) -> Restored {
    let mut owned = clone_of(restored);
    owned.before.truncate(2);
    owned.before.extend(after);
    owned
}

fn boundary_of(run: &str, facts: Vec<BoundaryFact>) -> SdkBoundary {
    SdkBoundary::new("boundary-1", run, facts).unwrap()
}

/// E1 over the boundary the facts make: what the restart's question finds.
async fn found_over(
    client: &ClaudeAgentSdkClient,
    restored: &Restored,
    facts: Vec<BoundaryFact>,
) -> Option<Finding> {
    client
        .restart_summary_finding(
            &unchanged_after_checkpoint(&restored.run),
            &restored.before,
            &boundary_of(&restored.run, facts),
        )
        .await
        .expect("the question is not refused")
}

fn cold_fact() -> BoundaryFact {
    BoundaryFact::Cold(RestartFact {
        old_build: Some("predecessor-build".into()),
        new_build: Some("this-build".into()),
        ..RestartFact::default()
    })
}

fn planned_fact() -> BoundaryFact {
    BoundaryFact::Planned(RestartFact {
        old_build: Some("predecessor-build".into()),
        new_build: Some("this-build".into()),
        ..RestartFact::default()
    })
}

// Given: restored runs whose copy of the transcript was altered, with the host history after the
//        confirmed position holding no unsent input, one of text, one of text and an image, and
//        two; and the restart facts of the question in each form
// When: the question (`restart_summary_finding`) and the stage of a cold restart's summary ask
// Then: for a lone planned or cold restart with one unsent input the question finds the altered
//       content and the stage returns the one candidate; with none or two the question finds
//       nothing and the stage is refused for the copy (no candidate, nothing sent, the record,
//       launch record and names the same bytes); a restore, an unactivated restore, a restart
//       with a seal and a request with no restart are not asked for it
#[tokio::test(flavor = "multi_thread")]
async fn an_untrusted_copy_is_summarized_only_for_one_unsent_input_of_a_lone_restart() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = restore(&rig, &["g12-one", "g12-image", "g12-none", "g12-two"]).await;
    for run in &runs {
        alter_the_copy(run);
    }
    let altered = Some(Finding::CopyDiverged(CopyFault::ContentAltered));
    let with_image = Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: LATEST.into(),
            },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: PNG.into(),
            },
        ],
    };
    let one = &runs[0];

    // The facts of the question: only a lone planned or cold restart is asked for the copy.
    assert_eq!(
        found_over(&rig.client, one, vec![planned_fact()]).await,
        altered
    );
    assert_eq!(
        found_over(&rig.client, one, vec![cold_fact()]).await,
        altered
    );
    let restored_fact = BoundaryFact::Restored(RestoredFact {
        restart: RestartFact::default(),
        evidence: "token".into(),
    });
    let unactivated = BoundaryFact::Unactivated {
        restart: RestartFact::default(),
        evidence: None,
    };
    let compaction = BoundaryFact::Compaction {
        checkpoint: "ckpt-1".into(),
    };
    let seal = BoundaryFact::Seal {
        calls: vec!["toolu_x".into()],
    };
    for (what, facts) in [
        ("no restart", vec![compaction]),
        ("a restore", vec![restored_fact]),
        ("an unactivated restore", vec![unactivated]),
        ("a cold restart with a seal", vec![cold_fact(), seal]),
    ] {
        assert_eq!(found_over(&rig.client, one, facts).await, None, "{what}");
    }

    // The unsent input after the confirmed position, in each form, through both entries.
    let variants = [
        (&runs[0], vec![message(Role::User, LATEST)], true),
        (&runs[1], vec![with_image], true),
        (&runs[2], Vec::new(), false),
        (
            &runs[3],
            vec![message(Role::User, LATEST), message(Role::User, "one more")],
            false,
        ),
    ];
    for (run, after, summarized) in variants {
        let owned = with_unsent(run, after);
        let before = rig.snapshot(run);
        assert_eq!(
            found_over(&rig.client, &owned, vec![cold_fact()]).await,
            summarized.then_some(Finding::CopyDiverged(CopyFault::ContentAltered)),
            "{}",
            run.run
        );
        let staged = stage_cold(&rig.client, &owned).await;
        assert_not_refused(&staged);
        if summarized {
            assert!(staged.candidate.is_some(), "{:?}", staged.text);
            drop(staged);
            rig.settle().await;
        } else {
            let text = staged.text.expect("the stage is refused");
            assert!(text.contains("cannot be resumed"), "{text}");
            assert!(staged.candidate.is_none());
            assert_eq!(
                rig.snapshot(run),
                before,
                "{}: nothing sent, the records the same bytes",
                run.run
            );
        }
    }
    for run in &runs {
        release_run(&run.run);
    }
    rig.settle().await;
/// The runs' first turns are answered and saved, they end as finished runs (the session ends with
/// the run and only its launch record stays), and the host accepts a message of the user for
/// each: the pending mark of the continuation.
async fn finished(rig: &Rig, runs: &[&str]) -> Vec<Restored> {
    let mut restored = Vec::new();
    for run in runs {
        let answered = rig
            .client
            .send(&rig.auth, &first_request(run))
            .await
            .unwrap();
        let run_dir = run_copy_dir(run).unwrap();
        let saved = vec![message(Role::User, "hello"), answered.message.clone()];
        acknowledge_first_response(run, || saved.clone());
        release_run(run);
        restored.push(Restored {
            run: (*run).to_owned(),
            run_dir,
            before: vec![
                saved[0].clone(),
                saved[1].clone(),
                message(Role::User, LATEST),
            ],
            changed: after_checkpoint_changed(run),
        });
    }
    rig.settle().await;
    assert_eq!(live_sessions(), 0, "every run finished");
    for run in &restored {
        assert!(!run.run_dir.join("binding.json").exists(), "{}", run.run);
        accept_input(
            &run.run,
            AcceptedInput {
                prompt_id: "prompt-1".into(),
                position: 2,
                text_digest: AcceptedInput::digest_of(LATEST),
            },
            false,
            Some(2),
        )
        .unwrap();
    }
    restored
}

/// The stage of the continuation of a finished run: one host summary over its history.
async fn finished_stage(client: &ClaudeAgentSdkClient, restored: &Restored) -> Entered {
    let boundary = SdkBoundary::new(
        "boundary-1",
        &restored.run,
        vec![
            BoundaryFact::Finished(FinishedFact {
                phase: FinishedPhase::Stopped,
                last_request_unknown: false,
            }),
            BoundaryFact::Compaction {
                checkpoint: "ckpt-1".into(),
            },
        ],
    )
    .unwrap();
    match client
        .stage_summary_boundary(&restored.changed, &restored.before, &boundary)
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

// Given: a finished run whose continuation's stage is held just before its candidate's process is
//        spawned (the staged mark is written), and eight more stages of the run released together
// When: they all ask, and then the held stage goes on and is adopted
// Then: every one of the eight is refused as `recovering` and starts nothing (the model, the
//       ledger and the run's records, the staged mark included, are as they were); the held stage
//       is the one candidate and the one launch (the children one candidate registers, counted on
//       a control run), and once adopted the mark of the continuation is gone
#[tokio::test(flavor = "multi_thread")]
async fn racing_stages_of_a_finished_run_launch_exactly_one() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = finished(&rig, &["g6-run", "g6-control"]).await;
    let (run, control) = (&runs[0], &runs[1]);

    let before_control = rig.registered();
    let alone = finished_stage(&rig.client, control).await;
    assert_not_refused(&alone);
    assert!(alone.candidate.is_some(), "{:?}", alone.text);
    let one = rig.registered() - before_control;
    assert!(one > 0, "a candidate starts a session");
    drop(alone);
    rig.settle().await;

    let base = rig.registered();
    let held = hold_spawns_for_tests(true).unwrap();
    let (client, owned) = (rig.client.clone(), Arc::new(clone_of(run)));
    let mut first = tokio::spawn({
        let (client, owned) = (client.clone(), owned.clone());
        async move { finished_stage(&client, &owned).await }
    });
    tokio::select! {
        () = held.reached() => {}
        _ = &mut first => panic!("the first stage ended before its launch was held"),
    }
    let before = rig.snapshot(run);
    assert!(
        before.names.contains(&"intent.json".to_owned()),
        "the staged mark stands: {:?}",
        before.names
    );
    let marked = std::fs::read(run.run_dir.join("intent.json")).unwrap();
    let mut events = rig.bus.subscribe();

    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let burst: Vec<_> = (0..8)
        .map(|_| {
            let (client, owned, barrier) = (client.clone(), owned.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                finished_stage(&client, &owned).await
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
    assert_eq!(
        std::fs::read(run.run_dir.join("intent.json")).unwrap(),
        marked,
        "the staged mark is the one the first stage wrote"
    );
    assert_eq!(gate_diagnostics(&mut events).len(), 8);

    held.release();
    let staged = first.await.unwrap();
    hold_spawns_for_tests(false);
    assert_not_refused(&staged);
    let candidate = staged.candidate.expect("the held stage is the candidate");
    assert_eq!(rig.registered() - base, one, "one candidate, one launch");
    assert_eq!(rig.mock.requests().len(), 2, "nothing reached the model");

    candidate.adopt("boundary-1", "ckpt-1").unwrap();
    assert!(
        !run.run_dir.join("intent.json").exists(),
        "adopting the candidate ends the mark of the continuation"
    );
    release_run(&run.run);
    release_run(&control.run);
    rig.settle().await;
}
