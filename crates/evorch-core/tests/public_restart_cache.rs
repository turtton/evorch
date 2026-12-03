#![cfg(target_os = "linux")]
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
#[path = "public_restart_cache/forced.rs"]
mod forced;
#[path = "../shared-test-support/product_exec.rs"]
mod product_exec;
#[path = "../shared-test-support/public_clean_stop.rs"]
mod public_clean_stop;
#[path = "../shared-test-support/public_cold_approval.rs"]
mod public_cold_approval;
#[path = "../shared-test-support/public_cold_cache.rs"]
mod public_cold_cache;
#[path = "../shared-test-support/public_restart_archive.rs"]
mod public_restart_archive;
#[path = "../shared-test-support/public_restart_lanes.rs"]
mod public_restart_lanes;
#[path = "../shared-test-support/public_restart_product.rs"]
mod public_restart_product;
#[path = "../shared-test-support/public_saved_children.rs"]
mod public_saved_children;
#[path = "renderer_support/without_artifact_tool.rs"]
mod without_artifact_tool;

use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use product_exec::artifact::ProductArtifact;
use serde_json::Value;
use workbench_protocol::views::InputReceiptState;

fn messages(request: &Value) -> &Vec<Value> {
    request["messages"].as_array().expect("chat messages")
}

fn check(evidence: public_restart_product::Evidence) {
    let requests = &evidence.requests;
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
    assert!(
        evidence.epoch_after > evidence.epoch_before,
        "the second and third requests were made by the successor"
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

#[test]
fn a_same_build_public_restart_preserves_the_sent_prefix_and_settings() {
    check(public_restart_product::drive_with(
        &ProductArtifact::require(),
        false,
    ));
}

#[test]
fn an_empty_core_exits_and_reopens_the_same_config_in_a_new_process() {
    public_clean_stop::empty_cycle(&ProductArtifact::require());
}

#[test]
fn sigterm_cold_resumes_the_lane_and_its_child_after_the_original_shell_finishes() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::Cold,
    );
}

#[test]
fn cold_adopts_lane_and_child_after_oversize_event() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::ColdOversize,
    );
}

#[test]
fn a_second_real_signal_excludes_the_graph_with_an_active_shell() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::ColdInterrupt,
    );
}

#[test]
fn only_the_observing_connection_can_end_natural_wait_and_seal() {
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::PublicInterrupt,
    );
}

#[test]
fn the_natural_wait_deadline_excludes_the_graph_with_an_active_shell() {
    // The shipped process uses its real 45-second grace; only its exit is
    // awaited. The fixture never releases the shell or sends a second signal.
    public_restart_lanes::drive_cold(
        &ProductArtifact::require(),
        public_restart_lanes::Exit::ColdDeadline,
    );
}

#[test]
fn user_stop_is_durable_and_the_run_does_not_resume_on_cold_boot() {
    public_clean_stop::explicit_stop_survives_cold(&ProductArtifact::require());
}

#[test]
fn cold_boot_requires_a_new_approval_and_rejects_the_previous_token() {
    public_cold_approval::drive(&ProductArtifact::require());
}

#[test]
fn cold_responses_keep_affinity_full_prefix_and_tool_result_through_the_next_turn() {
    public_cold_cache::drive(&ProductArtifact::require(), false);
}

#[test]
fn a_planned_successor_publicly_stops_and_cold_activates_only_its_captured_graph() {
    public_cold_cache::drive_from_planned_successor(&ProductArtifact::require());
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

#[test]
#[ignore = "measurement only: serial empty-core cold cycles"]
fn measure_empty_core_cold_cycles() {
    public_clean_stop::measure_empty_cycles(&ProductArtifact::require_for_measurement());
}

#[test]
#[ignore = "measurement only: serial lane and shell clean-stop cycles"]
fn measure_clean_lane_cycles() {
    public_restart_lanes::measure(
        &ProductArtifact::require_for_measurement(),
        public_restart_lanes::Exit::Cold,
    );
}

#[test]
#[ignore = "measurement only: serial lane and held shell interrupted-stop cycles"]
fn measure_interrupted_lane_cycles() {
    public_restart_lanes::measure(
        &ProductArtifact::require_for_measurement(),
        public_restart_lanes::Exit::ColdInterrupt,
    );
}

#[test]
#[ignore = "measurement only: serial lane and shell planned-exec cycles"]
fn measure_planned_lane_cycles() {
    public_restart_lanes::measure(
        &ProductArtifact::require_for_measurement(),
        public_restart_lanes::Exit::Planned,
    );
}

#[test]
fn a_restart_asked_during_a_turn_preserves_the_sent_prefix_and_settings() {
    check(public_restart_product::drive_with(
        &ProductArtifact::require(),
        true,
    ));
}

#[test]
fn a_command_resolved_public_restart_preserves_the_sent_prefix_and_settings() {
    check(public_restart_product::drive_resolved(
        &ProductArtifact::require(),
    ));
}

#[test]
fn archived_waiting_survives_two_public_restarts_without_repeating_provider_input() {
    public_restart_archive::drive(&ProductArtifact::require());
}

#[test]
fn archived_waiting_explicit_stop_retires_without_wake_but_clean_stop_carries_it() {
    let artifact = ProductArtifact::require();
    use public_restart_archive::RetainedStop;
    public_restart_archive::stop_retained(&artifact, RetainedStop::Explicit);
    public_restart_archive::stop_retained(&artifact, RetainedStop::ColdCarry);
}

#[test]
fn failed_retained_retirement_is_rejected_and_cold_boot_does_not_wake() {
    let artifact = ProductArtifact::require();
    public_restart_archive::stop_retained(
        &artifact,
        public_restart_archive::RetainedStop::FailedRetirement,
    );
}

#[test]
fn an_unopened_lane_graph_survives_public_restart_with_its_cache_and_report_close_authority() {
    public_restart_lanes::drive(&ProductArtifact::require(), false);
}

#[test]
fn planned_restart_preserves_the_lane_and_child_after_oversize_event() {
    public_restart_lanes::drive_planned_oversize(&ProductArtifact::require());
}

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
#[test]
fn a_dropped_follow_up_is_restorable_on_the_successor_of_a_public_restart() {
    let artifact = ProductArtifact::require();
    let evidence = public_restart_product::drive_queued_input(&artifact);
    assert!(
        evidence.epoch_after > evidence.epoch_before,
        "the follow-up was read from the successor"
    );
    let queued = evidence.queued.expect("the scenario read the follow-up");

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

#[test]
fn excluded_worker_is_observable_after_full_seal_refusal_and_restarts_only_on_send() {
    public_saved_children::drive(&ProductArtifact::require(), false);
}

#[test]
fn excluded_worker_is_observable_beside_an_adopted_component_and_restarts_only_on_send() {
    public_saved_children::drive(&ProductArtifact::require(), true);
}

#[test]
fn waiting_setup_survives_public_restart_without_a_tools_boundary() {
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
        ids::{SubmissionId, ThreadId},
        namespaces::{
            lifecycle::AdminId,
            settings::{SettingsQuery, SettingsReply},
        },
        queries::{Query, QueryReply},
    };
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let (first_gate, first_arrived) = ResponseGate::new();
    let (after_gate, after_arrived) = ResponseGate::new();
    let (next_gate, next_arrived) = ResponseGate::new();
    let mock = MockProvider::scripted(vec![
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
        ScriptedResponse::text_stream("after", "mock-model", ["The setup session continues."])
            .with_gate(after_gate.clone()),
        ScriptedResponse::text_stream(
            "next",
            "mock-model",
            ["The next turn preserves the context."],
        )
        .with_gate(next_gate.clone()),
    ]);
    let _release = [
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
[compaction]
context_window_tokens = 1000000
"#,
        mock.base_url()
    );
    std::fs::write(&path, &provider_text).unwrap();
    let mut product = ProductLaunch::new(&artifact, &env).start().unwrap();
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
    let (run, project, epoch, clients) = runtime.block_on(async {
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
        let reply = desktop
            .command(Command::Conversation(ConversationCommand::StartSetup(
                StartSetup {
                    thread: thread.clone(),
                    submission_id: SubmissionId::new("setup-before").unwrap(),
                    expected_revision: snapshot.revision,
                    provider: "local".into(),
                    model: "mock-model".into(),
                },
            )))
            .await
            .unwrap();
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
        assert!(root.read_dir().unwrap().next().is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), provider_text);
        let cli = connect(&ready.socket, "setup-admin", LocalSurface::Cli).await;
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
        (
            run,
            project.clone(),
            desktop.server_hello().instance_epoch,
            (desktop, cli),
        )
    });
    let (line, _) = product
        .process
        .wait_for_event(ready_line)
        .unwrap_or_else(|error| {
            panic!(
                "setup blocked planned restart: {error:?}\n{}",
                product.process.stderr()
            );
        });
    drop(clients);
    assert_eq!(line["socket"], ready.socket.to_string_lossy().as_ref());
    runtime.block_on(async {
        let desktop = connect(&ready.socket, "setup-successor", LocalSurface::Desktop).await;
        assert!(desktop.server_hello().instance_epoch > epoch);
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
                    },
                )))
                .await
                .unwrap();
            assert_eq!(reply.run_id.unwrap().as_str(), run);
            finish_turn(&desktop, &run, gate, arrived).await;
            assert!(root.read_dir().unwrap().next().is_none());
        }
    });
    let requests: Vec<_> = mock.chat_requests().into_iter().map(|r| r.body).collect();
    assert_eq!(requests.len(), 4);
    assert!(
        messages(&requests[1])
            .iter()
            .any(|message| message["role"] == "tool")
    );
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        assert_eq!(messages(&pair[0])[0], messages(&pair[1])[0]);
    }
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
            "missing planned tool comparison: {dispositions:?}\n{}",
            product.process.stderr()
        );
    }
    let evidence: Value = serde_json::from_str(&evidence[0]).unwrap();
    assert_eq!(evidence["boundary"], false);
    let usages = db.prepare("SELECT input_tokens, cache_read_tokens FROM usage_requests WHERE run_id=?1 ORDER BY at_ns, rowid").unwrap()
        .query_map([&run], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(usages.len(), requests.len());
    assert_eq!(usages[0].1, 0);
    for pair in usages.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(pair[1].1, pair[0].0);
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), provider_text);
    drop(db);
    let (report, footprint) = product.stop();
    assert!(report.success(), "{}", report.stderr);
    drop(env);
    assert!(footprint.remains().is_empty());
}
