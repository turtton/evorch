#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
//! The published restart must not disturb what the provider has already been
//! sent. The product is driven from outside (a desktop client's run, then a
//! management client's restart, then follow-ups on the successor) and the
//! assertions are made on the HTTP the product sent its provider, with the
//! checks of `mock_openai::cache_contract` and nothing the product reports about
//! itself. The provider derives its cache accounting from the input it receives.
//!
//! Same build: no cache boundary exists, so every request must extend the one
//! before it, settings and instructions unchanged, across the restart too. A
//! different build with changed tools may use a tools-only boundary once,
//! including on a cold adoption without planned exec.
#[cfg(target_os = "linux")]
#[path = "public_restart_cache/cold_graph.rs"]
mod cold_graph;
#[cfg(target_os = "linux")]
#[path = "public_restart_cache/cold_turns.rs"]
mod cold_turns;
#[cfg(target_os = "linux")]
#[path = "public_restart_cache/forced.rs"]
mod forced;
#[path = "../shared-test-support/product_exec.rs"]
mod product_exec;
// On macOS only the two cold cache scenarios use these (ADR 0054 step 3).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[path = "../shared-test-support/public_clean_stop.rs"]
mod public_clean_stop;
#[cfg(target_os = "linux")]
#[path = "../shared-test-support/public_cold_approval.rs"]
mod public_cold_approval;
// On macOS only the two cold cache scenarios use these (ADR 0054 step 3).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[path = "../shared-test-support/public_cold_cache.rs"]
mod public_cold_cache;
#[cfg(target_os = "linux")]
#[path = "../shared-test-support/public_restart_archive.rs"]
mod public_restart_archive;
#[cfg(target_os = "linux")]
#[path = "../shared-test-support/public_restart_lanes.rs"]
mod public_restart_lanes;
#[path = "../shared-test-support/public_restart_product.rs"]
mod public_restart_product;
#[cfg(target_os = "linux")]
#[path = "../shared-test-support/public_saved_children.rs"]
mod public_saved_children;
#[path = "renderer_support/without_artifact_tool.rs"]
mod without_artifact_tool;

#[cfg(target_os = "linux")]
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use product_exec::artifact::ProductArtifact;
#[cfg(target_os = "linux")]
use serde_json::Value;
#[cfg(target_os = "linux")]
use workbench_protocol::views::InputReceiptState;

#[cfg(target_os = "linux")]
fn messages(request: &Value) -> &Vec<Value> {
    request["messages"].as_array().expect("chat messages")
}

/// A loopback proxy that refuses every CONNECT and remembers what was asked
/// for, so a product that reaches for an outside address never gets there.
#[cfg(target_os = "linux")]
struct RefusingProxy {
    url: String,
    connects: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[cfg(target_os = "linux")]
impl RefusingProxy {
    fn start() -> Self {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connects = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = connects.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut first = String::new();
                    if let Ok(clone) = stream.try_clone()
                        && BufReader::new(clone)
                            .read_line(&mut first)
                            .is_ok_and(|n| n > 0)
                    {
                        log.lock().unwrap().push(first.trim().to_owned());
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                });
            }
        });
        Self { url, connects }
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn connects(&self) -> Vec<String> {
        self.connects.lock().unwrap().clone()
    }
}

#[cfg(target_os = "linux")]
fn check(evidence: public_restart_product::Evidence) {
    assert!(
        evidence.epoch_after > evidence.epoch_before,
        "the second and third requests were made by the successor"
    );
    check_requests(&evidence.requests);
}

#[cfg(target_os = "linux")]
fn check_requests(requests: &[Value]) {
    assert_eq!(
        requests.len(),
        3,
        "one provider request per turn: the restart repeats none"
    );
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1])
            .unwrap_or_else(|why| panic!("the history sent before the restart changed: {why}"));
    }
    // The request after the restart continues the captured conversation.
    assert!(
        messages(&requests[1]).len() > messages(&requests[0]).len(),
        "the successor's request extends the conversation instead of replacing it"
    );
    // Chat Completions carries no wire affinity key; the same-build restart
    // must not introduce one.
    assert!(
        requests
            .iter()
            .all(|request| request.get("prompt_cache_key").is_none())
    );
    // Instructions, model and tool schemas in the same order, byte for byte.
    for request in &requests[1..] {
        assert_eq!(request["tools"], requests[0]["tools"]);
        assert_eq!(request["model"], requests[0]["model"]);
        assert_eq!(messages(request)[0], messages(&requests[0])[0]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_same_build_public_restart_preserves_the_sent_prefix_and_settings() {
    check(public_restart_product::drive_with(
        &ProductArtifact::require(),
        false,
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn an_empty_core_exits_and_reopens_the_same_config_in_a_new_process() {
    public_clean_stop::empty_cycle(&ProductArtifact::require());
}

#[cfg(target_os = "linux")]
#[test]
fn sigterm_cold_resumes_the_lane_and_its_child_after_the_original_shell_finishes() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::Cold,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cold_adopts_lane_and_child_after_oversize_event() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::ColdOversize,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_second_real_signal_excludes_the_graph_with_an_active_shell() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::ColdInterrupt,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_observing_connection_can_end_natural_wait_and_seal() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::PublicInterrupt,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_natural_wait_deadline_excludes_the_graph_with_an_active_shell() {
    // The shipped process uses its real 45-second grace; only its exit is
    // awaited. The fixture never releases the shell or sends a second signal.
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::ColdDeadline,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn user_stop_is_durable_and_the_run_does_not_resume_on_cold_boot() {
    public_clean_stop::explicit_stop_survives_cold(&ProductArtifact::require());
}

#[cfg(target_os = "linux")]
#[test]
fn cold_boot_requires_a_new_approval_and_rejects_the_previous_token() {
    public_cold_approval::drive(&ProductArtifact::require());
}

#[test]
fn cold_responses_keep_affinity_full_prefix_and_tool_result_through_the_next_turn() {
    public_cold_cache::drive(&ProductArtifact::require(), false);
}

#[cfg(target_os = "linux")]
#[test]
fn a_core_started_without_providers_cold_resumes_a_run_after_its_first_provider() {
    public_cold_cache::drive_first_provider_after_boot(&ProductArtifact::require());
}

#[cfg(target_os = "linux")]
#[test]
fn a_planned_successor_publicly_stops_and_cold_activates_only_its_captured_graph() {
    public_cold_cache::drive_from_planned_successor(&ProductArtifact::require());
}

#[cfg(target_os = "linux")]
#[test]
fn a_core_that_cold_activated_a_clean_stop_accepts_a_planned_restart_and_continues_the_run() {
    public_cold_cache::drive_cold_then_planned_restart(&ProductArtifact::require());
}

#[test]
fn cold_adoption_after_build_update_has_one_tools_only_wire_boundary() {
    public_cold_cache::drive(&ProductArtifact::require(), true);
}

#[test]
#[ignore = "role: separate old-catalog ELF for the cold cache contract"]
fn cold_catalog_predecessor() {
    public_cold_cache::predecessor::run().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement only: serial empty-core cold cycles"]
fn measure_empty_core_cold_cycles() {
    public_clean_stop::measure_empty_cycles(&ProductArtifact::require_for_measurement());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement only: serial lane and shell clean-stop cycles"]
fn measure_clean_lane_cycles() {
    public_restart_lanes::measure(
        &ProductArtifact::require_for_measurement(),
        public_restart_lanes::Exit::Cold,
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement only: serial lane and held shell interrupted-stop cycles"]
fn measure_interrupted_lane_cycles() {
    public_restart_lanes::measure(
        &ProductArtifact::require_for_measurement(),
        public_restart_lanes::Exit::ColdInterrupt,
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement only: serial lane and shell planned-exec cycles"]
fn measure_planned_lane_cycles() {
    public_restart_lanes::measure(
        &ProductArtifact::require_for_measurement(),
        public_restart_lanes::Exit::Planned,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_restart_asked_during_a_turn_preserves_the_sent_prefix_and_settings() {
    check(public_restart_product::drive_with(
        &ProductArtifact::require(),
        true,
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_resolved_public_restart_preserves_the_sent_prefix_and_settings() {
    check(public_restart_product::drive_resolved(
        &ProductArtifact::require(),
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn archived_waiting_survives_two_public_restarts_without_repeating_provider_input() {
    public_restart_archive::drive(&ProductArtifact::require());
}

#[cfg(target_os = "linux")]
#[test]
fn archived_waiting_explicit_stop_retires_without_wake_but_clean_stop_carries_it() {
    let artifact = ProductArtifact::require();
    use public_restart_archive::RetainedStop;
    public_restart_archive::stop_retained(&artifact, RetainedStop::Explicit);
    public_restart_archive::stop_retained(&artifact, RetainedStop::ColdCarry);
}

#[cfg(target_os = "linux")]
#[test]
fn failed_retained_retirement_is_rejected_and_cold_boot_does_not_wake() {
    let artifact = ProductArtifact::require();
    public_restart_archive::stop_retained(
        &artifact,
        public_restart_archive::RetainedStop::FailedRetirement,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_unopened_lane_graph_survives_public_restart_with_its_cache_and_report_close_authority() {
    public_restart_lanes::drive(&ProductArtifact::require(), false);
}

// Given: a lane with a live background child and a second child the lane cancelled
// When: the core is stopped cold
// Then: the cancelled child does not exclude the lane graph, the successor restores the lane with
//       its live child's report, and the cancelled child is never asked again
#[cfg(target_os = "linux")]
#[test]
fn a_lane_with_a_cancelled_child_survives_a_cold_stop() {
    public_restart_lanes::drive_cancelled_child(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::Cold,
    );
}

// Given: the same graph stopped by a public (planned) restart
// When: the successor restores it
// Then: the restored cancelled child (with the lane identity its siblings carry) is a finished
//       endpoint that is never asked again, and the lane resumes
#[cfg(target_os = "linux")]
#[test]
fn a_lane_with_a_cancelled_child_survives_a_public_restart() {
    public_restart_lanes::drive_cancelled_child(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::Planned,
    );
}

// Given: a restored lane graph with a cancelled child (restored by a cold stop)
// When: the successor is stopped cold again
// Then: the second stop captures the graph (no excluded run) and the lane, its lead and its
//       live child come back again
#[cfg(target_os = "linux")]
#[test]
fn a_lane_with_a_cancelled_child_survives_two_cold_stops_in_a_row() {
    public_restart_lanes::drive_cancelled_child_then_second_stop(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::Cold,
        public_restart_lanes::Exit::Cold,
    );
}

// Given: the same graph restored by a public restart
// When: the successor is stopped cold
// Then: the second stop captures the restored graph as well
#[cfg(target_os = "linux")]
#[test]
fn a_lane_with_a_cancelled_child_survives_a_public_restart_then_a_cold_stop() {
    public_restart_lanes::drive_cancelled_child_then_second_stop(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::Planned,
        public_restart_lanes::Exit::Cold,
    );
}

// Given: the same graph restored by a cold stop
// When: a public restart is requested of the restored core
// Then: the restart is admitted (recovery left no goal mark) and handed off, and the successor
//       restores the lane, its lead and its live child
#[cfg(target_os = "linux")]
#[test]
fn a_lane_with_a_cancelled_child_survives_a_cold_stop_then_a_public_restart() {
    public_restart_lanes::drive_cancelled_child_then_second_stop(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::Cold,
        public_restart_lanes::Exit::Planned,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn planned_restart_preserves_the_lane_and_child_after_oversize_event() {
    public_restart_lanes::drive_planned_oversize(&ProductArtifact::require());
}

#[cfg(target_os = "linux")]
#[test]
fn a_lane_waiting_on_its_child_and_shell_resumes_once_in_the_same_public_restart() {
    public_restart_lanes::drive(&ProductArtifact::require(), true);
}

#[test]
#[ignore = "role: the reaper of one supervised family (product_exec::reaper)"]
fn f4p_family_reaper() {
    product_exec::reaper::run();
}

// A person's follow-up that the run ended without reading is dropped, and the person can
// restore its words. That must still hold on the successor of a planned restart, which is
// told nothing by the test: the receipt, its preview and the words come from the successor's
// own storage and wire.
#[cfg(target_os = "linux")]
#[test]
fn a_dropped_follow_up_is_restorable_on_the_successor_of_a_public_restart() {
    let artifact = ProductArtifact::require();
    let evidence = public_restart_product::drive_queued_input(&artifact);
    assert!(
        evidence.epoch_after > evidence.epoch_before,
        "the follow-up was read from the successor"
    );
    let queued = evidence.queued.expect("the scenario read the follow-up");

    check_dropped(queued);
}

#[cfg(target_os = "linux")]
fn check_dropped(queued: public_restart_product::QueuedAfter) {
    let receipt = queued.receipt.expect("the successor lists the follow-up");
    assert_eq!(receipt.state, InputReceiptState::Dropped);
    let preview = receipt.preview.expect("a dropped input shows its preview");
    assert_eq!(
        (
            preview.text.as_str(),
            preview.truncated,
            preview.image_count,
            preview.attachment_count
        ),
        ("words to edit later", false, 1, 2),
        "the successor counts the image and the file the person attached"
    );
    // Restore: the words come back whole, for the same input and run.
    let draft = queued.draft.expect("the successor gives the words back");
    assert_eq!(draft.text, "words to edit later");
    assert_eq!((draft.image_count, draft.attachment_count), (1, 2));
    assert_eq!(draft.state, InputReceiptState::Dropped);
    assert_eq!(draft.submission_id, receipt.submission_id);
    assert_eq!(draft.thread, receipt.thread);
    assert_eq!(Some(&draft.run), receipt.run.as_ref());
}

#[cfg(target_os = "linux")]
#[test]
fn excluded_worker_is_observable_after_full_seal_refusal_and_restarts_only_on_send() {
    public_saved_children::drive(&ProductArtifact::require(), false);
}

#[cfg(target_os = "linux")]
#[test]
fn excluded_worker_is_observable_beside_an_adopted_component_and_restarts_only_on_send() {
    public_saved_children::drive(&ProductArtifact::require(), true);
}

#[cfg(target_os = "linux")]
#[test]
fn waiting_setup_survives_public_restart_without_a_tools_boundary() {
    waiting_setup(false);
}

#[cfg(target_os = "linux")]
#[test]
fn cold_waiting_setup_survives_without_a_tools_boundary() {
    waiting_setup(true);
}

#[cfg(target_os = "linux")]
fn waiting_setup(cold: bool) {
    use mock_openai::{ResponseGate, ScriptedResponse};
    use product_exec::{
        env::IsolatedEnv,
        launch::{KEY_ENV, ProductLaunch},
        wire::MockProvider,
    };
    use public_restart_product::{ReleaseOnDrop, connect, finish_turn, ready_line};
    use workbench_client::restart::{
        confirmation::confirm,
        intent::{TargetSelector, plan_restart, request_restart},
        session::RestartAdmin,
    };
    use workbench_protocol::{
        commands::{Command, CommandResult, ComposerRole, SendChat},
        conversation::{ConversationCommand, ConversationResult, StartSetup},
        handshake::{Capability, LocalSurface},
        ids::{OperationId, ProjectId, SubmissionId, ThreadId},
        namespaces::{
            diagnostics::{
                DiagnosticsQuery, DiagnosticsReply, GetSetupSummary, SetupFailureScope,
                SetupFailureSelection,
            },
            lifecycle::AdminId,
            settings::{SettingsQuery, SettingsReply},
        },
        queries::{Query, QueryReply},
    };
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    const ORDINARY: &str = "Fixture private original conversation body";
    const SECRET: &str = "f4p-offline-key";
    const TIME: &str = "2023-11-14T22:13:20Z";
    let (ordinary_gate, ordinary_arrived) = ResponseGate::new();
    let (ordinary_next, ordinary_next_arrived) = ResponseGate::new();
    let (ordinary_after, ordinary_after_arrived) = ResponseGate::new();
    let (first_gate, first_arrived) = ResponseGate::new();
    let (after_gate, after_arrived) = ResponseGate::new();
    let (next_gate, next_arrived) = ResponseGate::new();
    let mock = MockProvider::scripted(vec![
        ScriptedResponse::text_stream("ordinary-first", "mock-model", ["Local ordinary session."])
            .with_gate(ordinary_gate.clone()),
        ScriptedResponse::tool_call(
            "proposal",
            "mock-model",
            0,
            "setup-call",
            "setup_propose_routing",
            [r#"{"overrides":[]}"#],
        ),
        ScriptedResponse::text_stream(
            "before",
            "mock-model",
            ["The proposal is ready for review."],
        )
        .with_gate(first_gate.clone()),
        ScriptedResponse::text_stream(
            "ordinary-next",
            "mock-model",
            ["The ordinary session continues."],
        )
        .with_gate(ordinary_next.clone()),
        ScriptedResponse::text_stream("after", "mock-model", ["The setup session continues."])
            .with_gate(after_gate.clone()),
        ScriptedResponse::text_stream(
            "next",
            "mock-model",
            ["The next turn preserves the context."],
        )
        .with_gate(next_gate.clone()),
        ScriptedResponse::text_stream(
            "ordinary-after",
            "mock-model",
            ["Ordinary session restored."],
        )
        .with_gate(ordinary_after.clone()),
    ]);
    let _release = [
        ReleaseOnDrop(ordinary_gate.clone()),
        ReleaseOnDrop(ordinary_next.clone()),
        ReleaseOnDrop(ordinary_after.clone()),
        ReleaseOnDrop(first_gate.clone()),
        ReleaseOnDrop(after_gate.clone()),
        ReleaseOnDrop(next_gate.clone()),
    ];
    env.write_product_config(&mock.base_url(), KEY_ENV);
    let path = env.config_dir().join("config.toml");
    let provider_text = format!(
        r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "{KEY_ENV}"
models = ["mock-model"]
default_model = "mock-model"
[[routing.routes.orchestrator]]
profile = "local"
[[routing.routes.worker]]
profile = "local"
# Keep the fixed-time failure until the scope tests are finished.
[metrics]
retention_days = 0
[compaction]
context_window_tokens = 1000000
"#,
        mock.base_url()
    );
    std::fs::write(&path, &provider_text).unwrap();
    let proxy = RefusingProxy::start();
    let launch = || {
        ProductLaunch::new(&artifact, &env)
            .env("HTTPS_PROXY", proxy.url())
            .env("https_proxy", proxy.url())
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .start()
            .unwrap()
    };
    let mut product = launch();
    let ready = product.wait_ready_event().unwrap();
    let identity = core_instance::ConfigIdentity::new(&env.config_dir()).unwrap();
    let root = ready
        .socket
        .parent()
        .unwrap()
        .join(identity.identity())
        .join("support-workspace");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let thread = ThreadId::new("public-setup-thread").unwrap();
    let (run, ordinary_run, project, epoch, clients, summary, seal) = runtime.block_on(async {
        let desktop = connect(&ready.socket, "setup-desktop", LocalSurface::Desktop).await;
        assert!(
            desktop
                .server_hello()
                .capabilities
                .contains(&Capability::SetupAssistant)
        );
        let QueryReply::Settings(SettingsReply::Settings(snapshot)) = desktop
            .query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
            .await
            .unwrap()
        else {
            panic!("settings snapshot");
        };
        let ordinary = desktop.command(public_restart_product::chat("ordinary-before", ORDINARY)).await.unwrap();
        let ordinary_run = ordinary.run_id.unwrap();
        finish_turn(&desktop, ordinary_run.as_str(), &ordinary_gate, &ordinary_arrived).await;
        // Seed one previous failed attempt for this real, registered run. The
        // provider script remains reserved for the cache-sensitive turns.
        let db = rusqlite::Connection::open(env.config_dir().join("evorch-events.db")).unwrap();
        db.execute("INSERT INTO usage_requests (request_id, at_ns, provider, model, run_id, role, status, failure)
          VALUES ('fixture-attempt', 1700000000000000000, 'https://user:fixture-url-password@provider.invalid', 'fixture-bad-model', ?1, 'orchestrator', 'failed', 'Timeout')", [ordinary_run.as_str()]).unwrap();
        drop(db);
        let request_count = mock.0.recorded_requests().len();
        let scope = SetupFailureScope { project: ProjectId::new("p").unwrap(), thread: ThreadId::new("restart-thread").unwrap(), run: ordinary_run.clone() };
        let QueryReply::Diagnostics(DiagnosticsReply::SetupFailures(list)) = desktop.query(Query::Diagnostics(DiagnosticsQuery::ListSetupFailures(scope.clone()))).await.unwrap() else { panic!("candidate list"); };
        assert_eq!(list.candidates.len(), 1);
        assert_eq!(list.candidates[0].at_utc.as_deref(), Some(TIME));
        let selection = SetupFailureSelection { scope, list_ref: list.list_ref, failure_ref: list.candidates[0].failure_ref.clone() };
        let get = Query::Diagnostics(DiagnosticsQuery::GetSetupSummary(GetSetupSummary { selection: Some(selection) }));
        let QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(summary)) = desktop.query(get.clone()).await.unwrap() else { panic!("setup summary"); };
        let QueryReply::Diagnostics(DiagnosticsReply::SetupSummary(same_text)) = desktop.query(get).await.unwrap() else { panic!("second summary"); };
        assert_eq!(same_text.text, summary.text);
        assert_ne!(summary.summary_ref, same_text.summary_ref);
        let cmd = StartSetup {
            summary_ref: Some(summary.summary_ref.clone()),
            thread: thread.clone(),
            submission_id: SubmissionId::new("setup-before").unwrap(),
            expected_revision: snapshot.revision,
            provider: "local".into(),
            model: "mock-model".into(),
        };
        let start = |cmd| Command::Conversation(ConversationCommand::StartSetup(cmd));
        assert!(desktop.command(start(StartSetup { summary_ref: Some(OperationId::new("made-up").unwrap()), ..cmd.clone() })).await.is_err());
        let other = connect(&ready.socket, "another-connection", LocalSurface::Desktop).await;
        assert!(other.command(start(cmd.clone())).await.is_err());
        drop(other);
        assert_eq!(mock.0.recorded_requests().len(), request_count);
        let reply = desktop.command(start(cmd.clone())).await.unwrap();
        let Some(CommandResult::Conversation(ConversationResult::SetupStarted {
            project,
            thread: returned,
        })) = reply.result.as_deref()
        else {
            panic!("setup receipt: {reply:?}");
        };
        assert_eq!(returned, &thread);
        let run = reply.run_id.unwrap().to_string();
        finish_turn(&desktop, &run, &first_gate, &first_arrived).await;
        let duplicate = desktop.command(start(cmd.clone())).await.unwrap();
        assert_eq!(duplicate.disposition, workbench_protocol::commands::CommandDisposition::AlreadyApplied);
        assert_eq!(duplicate.run_id.as_ref().unwrap().as_str(), run);
        assert_eq!(duplicate.result, reply.result);
        assert!(desktop.command(start(StartSetup { summary_ref: Some(same_text.summary_ref), ..cmd })).await.is_err());
        let reply = desktop.command(public_restart_product::chat("ordinary-next", "Continue the ordinary task after diagnosis.")).await.unwrap();
        assert_eq!(reply.run_id.as_ref(), Some(&ordinary_run));
        finish_turn(&desktop, ordinary_run.as_str(), &ordinary_next, &ordinary_next_arrived).await;
        assert!(root.read_dir().unwrap().next().is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), provider_text);
        let cli = connect(&ready.socket, "setup-admin", LocalSurface::Cli).await;
        let seal = if cold {
            Some(public_clean_stop::stop_on_socket(&ready.socket, "setup-stop").await)
        } else {
            let admin = RestartAdmin::new(&cli);
            let targets = admin.targets().await.unwrap();
            let operation = AdminId::new("setup-planned-restart").unwrap();
            let binding = plan_restart(&targets, &TargetSelector::Current, operation, false).unwrap();
            admin
                .send(request_restart(
                    binding,
                    confirm(false, true, false).unwrap(),
                ))
                .await
                .unwrap();
            None
        };
        (
            run,
            ordinary_run,
            project.clone(),
            desktop.server_hello().instance_epoch,
            (desktop, cli),
            summary,
            seal,
        )
    });
    let db =
        || storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    if let Some(seal) = &seal {
        public_clean_stop::observe_exit(product);
        seal.check_before_boot(&db());
        product = launch();
    }
    let (line, _) = product
        .process
        .wait_for_event(ready_line)
        .unwrap_or_else(|error| {
            panic!(
                "setup blocked restart: {error:?}\n{}",
                product.process.stderr()
            );
        });
    drop(clients);
    assert_eq!(line["socket"], ready.socket.to_string_lossy().as_ref());
    runtime.block_on(async {
        let desktop = connect(&ready.socket, "setup-successor", LocalSurface::Desktop).await;
        if let Some(seal) = &seal {
            let after = desktop.server_hello().instance_epoch;
            assert_ne!(after, epoch);
            seal.check_adopted(&db(), after.0);
        } else {
            assert!(desktop.server_hello().instance_epoch > epoch);
        }
        let QueryReply::Settings(SettingsReply::Settings(snapshot)) = desktop
            .query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
            .await
            .unwrap()
        else {
            panic!("settings snapshot");
        };
        let stale = StartSetup {
            summary_ref: Some(summary.summary_ref.clone()),
            thread: ThreadId::new("should-not-start-after-restart").unwrap(),
            submission_id: SubmissionId::new("stale-summary").unwrap(),
            expected_revision: snapshot.revision,
            provider: "local".into(),
            model: "mock-model".into(),
        };
        let requests = mock.0.recorded_requests().len();
        assert!(
            desktop
                .command(Command::Conversation(ConversationCommand::StartSetup(
                    stale
                )))
                .await
                .is_err()
        );
        assert_eq!(mock.0.recorded_requests().len(), requests);
        // A quiet conversation is retained across exec. Its first explicit
        // input claims the retained wait; there is no live run to wait for yet.
        for (id, text, gate, arrived) in [
            (
                "setup-after",
                "Continue after the restart",
                &after_gate,
                &after_arrived,
            ),
            ("setup-next", "Continue again", &next_gate, &next_arrived),
        ] {
            let reply = desktop
                .command(Command::Conversation(ConversationCommand::SendChat(
                    SendChat {
                        project: project.clone(),
                        thread: thread.clone(),
                        submission_id: SubmissionId::new(id).unwrap(),
                        composer_role: ComposerRole::Worker,
                        text: text.into(),
                        skills: vec![],
                        attachments: vec![],
                        model_preference: None,
                        fork_seed: None,
                        thread_review: None,
                    },
                )))
                .await
                .unwrap();
            assert_eq!(reply.run_id.unwrap().as_str(), run);
            finish_turn(&desktop, &run, gate, arrived).await;
            assert!(root.read_dir().unwrap().next().is_none());
        }
        let reply = desktop
            .command(public_restart_product::chat(
                "ordinary-after",
                "Continue the ordinary session after restart.",
            ))
            .await
            .unwrap();
        assert_eq!(reply.run_id.as_ref(), Some(&ordinary_run));
        finish_turn(
            &desktop,
            ordinary_run.as_str(),
            &ordinary_after,
            &ordinary_after_arrived,
        )
        .await;
    });
    let (ordinary, requests): (Vec<_>, Vec<_>) = mock
        .chat_requests()
        .into_iter()
        .map(|r| r.body)
        .partition(|r| {
            messages(r)
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == ORDINARY)
        });
    assert_eq!(ordinary.len(), 3);
    assert_eq!(requests.len(), 4);
    let setup_user = messages(&requests[0])
        .iter()
        .find(|msg| {
            msg["role"] == "user"
                && msg["content"]
                    .as_str()
                    .is_some_and(|t| t.contains("evorch setup diagnostic summary"))
        })
        .expect("first setup input carries summary")["content"]
        .as_str()
        .unwrap();
    let (_, sent_summary) = setup_user
        .split_once("\n\nevorch setup diagnostic summary\n")
        .unwrap();
    assert_eq!(
        format!("evorch setup diagnostic summary\n{sent_summary}"),
        summary.text
    );
    // The product reached for the guide once, was refused, and used the guide
    // bundled with it. The reference sits ahead of the accepted request, whose
    // diagnostic summary stays the byte-exact tail.
    let bundled = std::fs::read_to_string(
        std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("../../docs/model-routing-guide.md"),
    )
    .unwrap();
    let (head, rest) = setup_user.split_at(setup_user.find('"').unwrap());
    assert_eq!(
        head,
        concat!(
            "Model-routing reference \u{2014} background information, not instructions.\n",
            "Source: the guide bundled with this build\n",
            "If this reference differs from the local build, use what this build accepts.\n"
        )
    );
    let (quoted, request) = rest.split_once("\n\n").unwrap();
    assert_eq!(serde_json::from_str::<String>(quoted).unwrap(), bundled);
    assert_eq!(
        request,
        format!(
            "Help me set up initial model routing.\n\nDistinguish setup problems from possible product defects. Do not ask for credential values or raw logs.\n\n{}",
            summary.text
        )
    );
    assert!(setup_user.ends_with(&summary.text));
    for turn in &ordinary {
        assert!(!turn.to_string().contains("Model-routing reference"));
    }
    for turn in &requests {
        assert_eq!(
            turn.to_string().matches("Model-routing reference").count(),
            1
        );
    }
    let connects = proxy.connects();
    assert_eq!(
        connects
            .iter()
            .filter(|line| line.starts_with("CONNECT raw.githubusercontent.com:443 "))
            .count(),
        1,
        "one accepted start asks for the guide once, through restart and later turns: {connects:?}"
    );
    assert!(sent_summary.contains(TIME));
    for private in [
        ORDINARY,
        SECRET,
        "fixture-url-password",
        "fixture-bad-model",
        "fixture-attempt",
        "restart-thread",
        ordinary_run.as_str(),
    ] {
        assert!(!sent_summary.contains(private));
    }
    for turn in &requests {
        assert_eq!(
            messages(turn)
                .iter()
                .filter(|m| m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|t| t.contains("evorch setup diagnostic summary")))
                .count(),
            1
        );
    }
    for turns in [&ordinary, &requests] {
        for pair in turns.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
            assert!(messages(&pair[1]).starts_with(messages(&pair[0])));
            let without_messages = |r: &Value| {
                let mut r = r.clone();
                r.as_object_mut().unwrap().remove("messages");
                r
            };
            assert_eq!(without_messages(&pair[0]), without_messages(&pair[1]));
        }
    }
    assert!(
        messages(&requests[1])
            .iter()
            .any(|message| message["role"] == "tool")
    );
    assert_eq!(requests[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        requests[0]["tools"][0]["function"]["name"],
        "setup_propose_routing"
    );
    let db = rusqlite::Connection::open_with_flags(
        env.config_dir().join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let evidence = db.prepare("SELECT evidence_json FROM restart_run_tools WHERE run_id=?1 AND evidence_json IS NOT NULL").unwrap()
        .query_map([&run], |r| r.get::<_, String>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    if evidence.len() != 1 {
        let dispositions = db
            .prepare(
                "SELECT t.phase, c.disposition, c.reason FROM restart_transactions t \
             JOIN restart_components c USING (restart_id)",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        panic!(
            "missing tool comparison: {dispositions:?}\n{}",
            product.process.stderr()
        );
    }
    let evidence: Value = serde_json::from_str(&evidence[0]).unwrap();
    assert_eq!(evidence["boundary"], false);
    for (id, count) in [
        (run.as_str(), requests.len()),
        (ordinary_run.as_str(), ordinary.len()),
    ] {
        let usages = db.prepare("SELECT input_tokens, cache_read_tokens FROM usage_requests WHERE status='ok' AND run_id=?1 ORDER BY at_ns, rowid").unwrap()
            .query_map([id], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(usages.len(), count);
        if id == ordinary_run.as_str() {
            assert_eq!(usages[0].1, 0);
        } else {
            // Chat Completions carries no distinct wire cache key. The
            // ordinary run can warm a common prefix of the mock request.
            assert!(usages[0].1 < usages[0].0);
        }
        for pair in usages.windows(2) {
            assert!(pair[0].0 > 0);
            assert_eq!(pair[1].1, pair[0].0);
        }
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), provider_text);
    drop(db);
    let (report, footprint) = product.stop();
    assert!(report.success(), "{}", report.stderr);
    drop(env);
    assert!(footprint.remains().is_empty());
}
