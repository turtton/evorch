#[path = "public_cold_cache/predecessor.rs"]
pub(crate) mod predecessor;

use super::{
    product_exec::{artifact::ProductArtifact, env::IsolatedEnv, launch::KEY_ENV, wire},
    public_clean_stop::{boot, observe_exit, stop_on_socket},
    public_restart_product::{chat, connect, until_waiting, waiting_in_snapshot},
};
use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use rustix::process::Signal;
use std::path::Path;
use storage::recovery::restart::{RestartDisposition, RestartPurpose};
use workbench_protocol::handshake::LocalSurface;

/// How the running core is replaced by the build under test.
enum Replace<'a> {
    /// SIGTERM: the old build is a predecessor without the public stop (a cold adoption).
    Signal,
    /// A management client's clean stop, then the successor is started by hand.
    PublicStop,
    /// The GUI's Update, which stops the core and starts the successor itself.
    #[allow(dead_code)]
    // constructed by core-client-e2e's update_restart, which shares this module
    Update(&'a mut dyn UpdateReplace),
}

/// The window the Update runs in, as the test drives it. The successor the Update starts is the
/// only one: it is held before it executes the product, so that the test sees the old core gone
/// and its seal unadopted first, and the product that then starts is the one that adopts it.
pub(super) trait UpdateReplace {
    /// Build, confirm and start the update against the running core on `socket`. Returns the
    /// operation id of the stop it sent, once it has been sent.
    fn begin(&mut self, socket: &Path, env: &IsolatedEnv) -> String;
    /// Let the held successor start the product and wait until the update has succeeded.
    /// Returns the process id of the successor.
    fn release(&mut self) -> u32;
    /// End the successor and wait for its exit, and the rest of the update.
    fn finish(&mut self, successor: u32);
}

pub(super) fn drive(artifact: &ProductArtifact, changed_catalog: bool) {
    let replace = if changed_catalog {
        Replace::Signal
    } else {
        Replace::PublicStop
    };
    drive_with_origin(artifact, changed_catalog, false, replace, false);
}

pub(super) fn drive_from_planned_successor(artifact: &ProductArtifact) {
    drive_with_origin(artifact, false, true, Replace::PublicStop, false);
}

/// A core started without providers gets its first one from a reload, then the run it serves is
/// cold-resumed by a build of the same catalog: the tools it recorded are those of a core started
/// with providers (#1750).
pub(super) fn drive_first_provider_after_boot(artifact: &ProductArtifact) {
    drive_with_origin(artifact, false, false, Replace::PublicStop, true);
}

/// The same contract with the GUI's Update as the way the core is replaced.
#[allow(dead_code)] // called by core-client-e2e's update_restart
pub(super) fn drive_update(
    artifact: &ProductArtifact,
    changed_catalog: bool,
    update: &mut dyn UpdateReplace,
) {
    drive_with_origin(
        artifact,
        changed_catalog,
        false,
        Replace::Update(update),
        false,
    );
}

/// The first provider is applied by a reload after the core booted without one
/// (`providers_after_boot`).
fn drive_with_origin(
    artifact: &ProductArtifact,
    changed_catalog: bool,
    planned_successor: bool,
    mut replace: Replace<'_>,
    providers_after_boot: bool,
) {
    let env = IsolatedEnv::new();
    let model = "mock-model";
    let call = "plan-before-cut";
    let provider = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::tool_call(
                "resp_plan",
                model,
                0,
                call,
                "plan_read",
                [r#"{"view":"tree"}"#],
            ),
            ScriptedResponse::text_stream("resp_before", model, ["Before restart."]),
            ScriptedResponse::text_stream("resp_first", model, ["First after restart."]),
            ScriptedResponse::text_stream("resp_next", model, ["Next turn."]),
        ],
        vec![model.into()],
    );
    let requests = || {
        provider
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == "/v1/responses")
            .collect::<Vec<_>>()
    };
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let path = env.config_dir().join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap().replace(
        "type = \"openai-compatible\"",
        "type = \"openai\"\napi_protocol = \"openai-responses\"",
    );
    std::fs::write(&path, &config).unwrap();
    let provider_text = providers_after_boot.then_some(config);
    if provider_text.is_some() {
        std::fs::write(&path, "[compaction]\ncontext_window_tokens = 1000000\n").unwrap();
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut old, socket) = if changed_catalog {
        predecessor::start(&env, matches!(replace, Replace::Update(_)))
    } else {
        let (mut product, mut ready) = boot(artifact, &env);
        if planned_successor {
            use workbench_client::restart::{
                confirmation::confirm,
                intent::{TargetSelector, plan_restart, request_restart},
                session::RestartAdmin,
            };
            use workbench_protocol::namespaces::lifecycle::AdminId;
            let old_epoch = rt.block_on(async {
                let client = connect(&ready.socket, "planned-before-cold", LocalSurface::Cli).await;
                let admin = RestartAdmin::new(&client);
                let binding = plan_restart(
                    &admin.targets().await.unwrap(),
                    &TargetSelector::Current,
                    AdminId::new("prepare-public-cold-fixture").unwrap(),
                    false,
                )
                .unwrap();
                admin
                    .send(request_restart(
                        binding,
                        confirm(false, true, false).unwrap(),
                    ))
                    .await
                    .unwrap();
                client.server_hello().instance_epoch
            });
            ready = product
                .wait_ready_event()
                .unwrap_or_else(|err| panic!("{err:?}: {}", product.process.stderr()));
            let successor = rt.block_on(connect(
                &ready.socket,
                "planned-successor-before-cold",
                LocalSurface::Cli,
            ));
            assert_ne!(successor.server_hello().instance_epoch, old_epoch);
        }
        (product.process, ready.socket)
    };
    let old_pid = old.pid();
    let old_build = changed_catalog.then(|| {
        let path = format!("/proc/{old_pid}/exe");
        let build = core_instance::handoff::elf_identity(Path::new(&path)).unwrap();
        assert_ne!(build, artifact.manifest.elf_sha256);
        build
    });
    let (run, client, stream, epoch) = rt.block_on(async {
        let client = connect(&socket, "responses-before-cold", LocalSurface::Desktop).await;
        let mut stream = wire::subscribe_all(&client).await;
        if let Some(text) = &provider_text {
            std::fs::write(&path, text).unwrap();
            reload_models(&client, &mut stream, "first-provider-reload").await;
        }
        let run = client
            .command(chat("before-cold", "Read the plan and reply."))
            .await
            .unwrap()
            .run_id
            .unwrap();
        until_waiting(&client, &mut stream, run.as_str()).await;
        let epoch = client.server_hello().instance_epoch;
        (run, client, stream, epoch)
    });
    assert_eq!(requests().len(), 2);
    let mut public_seal = None;
    let mut update_operation = None;
    match &mut replace {
        Replace::Signal => assert!(old.signal(Signal::TERM)),
        Replace::PublicStop => {
            public_seal = Some(rt.block_on(stop_on_socket(&socket, "responses-public-stop")));
        }
        Replace::Update(update) => update_operation = Some(update.begin(&socket, &env)),
    }
    let exited = old.wait_exit_event().unwrap();
    let report = old.join();
    assert!(exited.success() && report.success(), "{report:?}");
    assert!(report.orphans.is_empty(), "{report:?}");
    drop((client, stream));

    let db =
        || storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    if let Some(operation) = update_operation {
        // The stop was the window's own: its seal is the one the store holds for it.
        let mut headers = db().restart_headers().unwrap();
        assert_eq!(headers.len(), 1, "{headers:?}");
        let header = headers.pop().unwrap();
        let revision = header
            .authority
            .as_ref()
            .and_then(|row| row.seal_revision)
            .expect("the update's stop sealed");
        public_seal = Some(super::public_clean_stop::PublicSeal::new(
            workbench_protocol::namespaces::lifecycle::AdminId::new(header.restart_id.as_str())
                .unwrap(),
            revision,
            operation,
        ));
    }
    if let Some(seal) = &public_seal {
        seal.check_before_boot(&db());
    }
    let existing_claims = planned_successor.then(|| db().recovery_claims().unwrap());
    let cut = old_build.as_ref().map(|build| {
        let db = db();
        let mut transactions = db.restart_transactions().unwrap();
        assert_eq!(transactions.len(), 1, "{transactions:?}");
        let tx = transactions.pop().unwrap();
        assert_eq!(tx.metadata.purpose, RestartPurpose::CleanStop);
        assert_eq!(&tx.metadata.old_build, build);
        assert_eq!(tx.metadata.old_epoch, epoch.0);
        assert!(tx.adopted_epoch.is_none());
        assert!(
            tx.expected.iter().any(|m| m.run_id == run.as_str()),
            "missing captured run {run}: {tx:?}"
        );
        let id = tx.metadata.restart_id;
        db.read_clean_stop_seal(&id, tx.metadata.storage_version)
            .expect("genuine clean-stop seal from the actual predecessor ELF");
        id
    });
    // Until here the successor of an Update has not been allowed to run the product: the old
    // core is gone and its seal is unadopted, and the one process that starts is the adopter.
    let (mut new, new_pid, new_socket) = match &mut replace {
        Replace::Update(update) => (None, update.release(), socket.clone()),
        _ => {
            let (new, ready) = boot(artifact, &env);
            let pid = new.pid() as u32;
            (Some(new), pid, ready.socket)
        }
    };
    assert_ne!(new_pid as i32, old_pid);
    rt.block_on(async {
        let client = connect(&new_socket, "responses-after-cold", LocalSurface::Desktop).await;
        assert_ne!(client.server_hello().instance_epoch, epoch);
        if let Some(seal) = &public_seal {
            seal.check_adopted(&db(), client.server_hello().instance_epoch.get());
            let tx = db().restart_transaction(seal.id.as_str()).unwrap().unwrap();
            assert_eq!(tx.components.len(), 1);
            assert_eq!(tx.components[0].disposition, RestartDisposition::Activated);
            assert_eq!(tx.expected.len(), 1, "{tx:?}");
            assert_eq!(tx.expected[0].run_id, run.as_str());
            if providers_after_boot {
                for tool in runtime::compiled_standard_tool_catalog() {
                    assert!(
                        tx.metadata.old_builtin_tool_names.contains(&tool.name),
                        "{} is not a recorded build tool: {tx:?}",
                        tool.name
                    );
                }
            }
            if let Some(existing) = &existing_claims {
                let claims = db().recovery_claims().unwrap();
                let new: Vec<_> = claims
                    .iter()
                    .filter(|claim| !existing.iter().any(|old| old.claim_id == claim.claim_id))
                    .collect();
                let [claim] = new.as_slice() else {
                    panic!("only one claim may activate after the cold boot: {new:?}");
                };
                assert_eq!(
                    claim.state,
                    storage::recovery::RecoveryClaimState::Activated
                );
                assert_eq!(claim.manifest_id, tx.components[0].manifest_id);
                assert_eq!(
                    tx.components[0].claim_id.as_deref(),
                    Some(claim.claim_id.as_str())
                );
                assert_eq!(claim.members.len(), 1);
                assert_eq!(claim.members[0].run_id, run.as_str());
            }
        }
        if let Some(id) = &cut {
            let tx = db().restart_transaction(id).unwrap().unwrap();
            assert_eq!(
                tx.adopted_epoch,
                Some(client.server_hello().instance_epoch.0),
                "{tx:?}\n{}",
                super::public_clean_stop::core_log(&env, new_pid as i32)
            );
            assert_eq!(
                tx.adopted_build.as_ref(),
                Some(&artifact.manifest.elf_sha256)
            );
            assert_eq!(tx.components.len(), 1, "{tx:?}");
            assert_eq!(
                tx.components[0].disposition,
                RestartDisposition::Activated,
                "{tx:?}\n{}",
                super::public_clean_stop::core_log(&env, new_pid as i32)
            );
            assert!(
                tx.ready_at_ms.is_none(),
                "cold does not claim planned Ready"
            );
            let (evidence, consumed) = db()
                .restart_tools_evidence(id, run.as_str(), &tx.expected[0].incarnation)
                .unwrap()
                .expect("tool boundary evidence for the original incarnation");
            assert!(consumed && evidence.boundary, "{evidence:?}");
            assert_eq!(evidence.old_build, *old_build.as_ref().unwrap());
            assert_eq!(evidence.new_build, artifact.manifest.elf_sha256);
            assert_ne!(
                evidence.old_catalog_fingerprint,
                evidence.new_catalog_fingerprint
            );
            assert_ne!(
                evidence.old_effective_fingerprint,
                evidence.new_effective_fingerprint
            );
        }
        let mut stream = wire::subscribe_all(&client).await;
        if !waiting_in_snapshot(&stream, run.as_str()) {
            until_waiting(&client, &mut stream, run.as_str()).await;
        }
        assert_eq!(requests().len(), 2, "no replay of the idle turn");
        for (id, text) in [
            ("first-after", "First follow-up."),
            ("next-after", "Next follow-up."),
        ] {
            let reply = client.command(chat(id, text)).await.unwrap();
            assert_eq!(reply.run_id.as_ref(), Some(&run));
            until_waiting(&client, &mut stream, run.as_str()).await;
        }
    });
    match (new.take(), &mut replace) {
        (Some(new), _) => {
            assert!(new.process.signal(Signal::TERM));
            observe_exit(new);
        }
        (None, Replace::Update(update)) => update.finish(new_pid),
        (None, _) => unreachable!("only an Update has no product handle"),
    }

    let requests = requests();
    assert_eq!(requests.len(), 4, "{requests:?}");
    let offered = requests[0].body["tools"].as_array().unwrap();
    for name in ["plan_read", "plan_update"] {
        assert!(offered.iter().any(|tool| tool["name"] == name), "{name}");
    }
    let affinity = requests[0].body["prompt_cache_key"]
        .as_str()
        .filter(|key| !key.is_empty())
        .expect("wire cache key");
    let [_, before, first, next] = requests.as_slice() else {
        unreachable!("four HTTP requests asserted above");
    };
    let mut baseline = before.body.clone();
    if changed_catalog {
        let tools = first.body["tools"].as_array().unwrap();
        let retained: Vec<_> = tools
            .iter()
            .filter(|tool| tool["name"] != predecessor::NEW_TOOL)
            .cloned()
            .collect();
        assert_eq!(retained.len() + 1, tools.len(), "{tools:?}");
        assert_eq!(baseline["tools"], serde_json::json!(retained));
        assert_ne!(baseline["tools"], first.body["tools"]);
        baseline["tools"] = first.body["tools"].clone();
    }
    for (previous, current) in [
        (&requests[0].body, &before.body),
        (&baseline, &first.body),
        (&first.body, &next.body),
    ] {
        assert_append_only(CacheProtocol::Codex, previous, current).unwrap();
        for field in ["stream", "stream_options"] {
            assert_eq!(previous.get(field), current.get(field));
        }
        assert_eq!(current["prompt_cache_key"], affinity);
    }
    let result = |index: usize| {
        let items: Vec<_> = requests[index].body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == call)
            .collect();
        assert_eq!(items.len(), 1, "{items:?}");
        items[0]
    };
    let empty_plan: serde_json::Value =
        serde_json::from_str(result(1)["output"].as_str().unwrap()).unwrap();
    assert_eq!(empty_plan["revision"], 0);
    assert_eq!(empty_plan["nodes"], serde_json::json!([]));
    assert_eq!(result(1), result(2));
    assert_eq!(result(2), result(3));
    let mut usage = if changed_catalog {
        predecessor::usage(&env, run.as_str())
    } else {
        Vec::new()
    };
    usage.extend(
        db().usage_requests_for_runs(&[run.to_string()])
            .unwrap()
            .into_iter()
            .map(|u| (u.record.input_tokens, u.record.cache_read_tokens)),
    );
    let [initial, before, first, next] = usage.as_slice() else {
        panic!("expected four usage records: {usage:?}");
    };
    assert_eq!(initial.1, 0);
    assert_eq!(before.1, initial.0, "{usage:?}");
    if changed_catalog {
        assert!(first.1 < before.0, "{usage:?}");
    } else {
        assert_eq!(first.1, before.0, "{usage:?}");
    }
    assert_eq!(next.1, first.0, "{usage:?}");
    assert_eq!(provider.remaining_scripts(), 0);
}

/// Applies the saved file to the running core and waits for the end of the operation.
async fn reload_models(
    client: &workbench_client::WorkbenchClient,
    stream: &mut workbench_client::Subscription,
    id: &str,
) {
    use workbench_protocol::{
        commands::Command,
        events::UiEvent,
        ids::OperationId,
        namespaces::settings::{ReloadModels, SettingsCommand, SettingsEvent},
        operation::OperationState,
    };
    let id = OperationId::new(id).unwrap();
    client
        .command(Command::Settings(SettingsCommand::ReloadModels(
            ReloadModels {
                operation_id: id.clone(),
            },
        )))
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        if let UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) =
            event.event
            && operation.operation.operation_id == id
        {
            assert_eq!(
                operation.operation.state,
                OperationState::Ready,
                "{operation:?}"
            );
            return;
        }
    }
    panic!("the subscription ended before the reload finished");
}

/// A core that cold-activated a clean stop can itself be restarted: the live
/// graph collector holds what the cold recovery adopted, so management is open
/// and the planned restart is accepted, and the run goes on in the successor.
pub(super) fn drive_cold_then_planned_restart(artifact: &ProductArtifact) {
    use workbench_client::restart::{
        confirmation::confirm,
        intent::{TargetSelector, plan_restart, request_restart},
        session::RestartAdmin,
    };
    use workbench_protocol::namespaces::lifecycle::AdminId;

    let env = IsolatedEnv::new();
    let model = "mock-model";
    let provider = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::text_stream("resp_before", model, ["Before cold."]),
            ScriptedResponse::text_stream("resp_cold", model, ["After cold."]),
            ScriptedResponse::text_stream("resp_planned", model, ["After planned."]),
        ],
        vec![model.into()],
    );
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let path = env.config_dir().join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap().replace(
        "type = \"openai-compatible\"",
        "type = \"openai\"\napi_protocol = \"openai-responses\"",
    );
    std::fs::write(path, config).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (old, ready) = boot(artifact, &env);
    let run = rt.block_on(async {
        let client = connect(&ready.socket, "u1-r0-before-cold", LocalSurface::Desktop).await;
        let mut stream = wire::subscribe_all(&client).await;
        let run = client
            .command(chat("before-cold", "Reply once."))
            .await
            .unwrap()
            .run_id
            .unwrap();
        until_waiting(&client, &mut stream, run.as_str()).await;
        let _seal = stop_on_socket(&ready.socket, "u1-r0-public-stop").await;
        run
    });
    observe_exit(old);

    let (mut cold, cold_ready) = boot(artifact, &env);
    let cold_epoch = rt.block_on(async {
        let client = connect(
            &cold_ready.socket,
            "u1-r0-after-cold",
            LocalSurface::Desktop,
        )
        .await;
        let mut stream = wire::subscribe_all(&client).await;
        if !waiting_in_snapshot(&stream, run.as_str()) {
            until_waiting(&client, &mut stream, run.as_str()).await;
        }
        let reply = client
            .command(chat("after-cold", "Continue."))
            .await
            .unwrap();
        assert_eq!(reply.run_id.as_ref(), Some(&run));
        until_waiting(&client, &mut stream, run.as_str()).await;

        let admin_client = connect(&cold_ready.socket, "u1-r0-restart", LocalSurface::Cli).await;
        let admin = RestartAdmin::new(&admin_client);
        let binding = plan_restart(
            &admin.targets().await.unwrap(),
            &TargetSelector::Current,
            AdminId::new("u1-r0-planned-restart").unwrap(),
            false,
        )
        .unwrap();
        admin
            .send(request_restart(
                binding,
                confirm(false, true, false).unwrap(),
            ))
            .await
            .expect("the core that cold-activated a clean stop accepts a planned restart");
        admin_client.server_hello().instance_epoch
    });

    let successor_ready = cold
        .wait_ready_event()
        .unwrap_or_else(|err| panic!("{err:?}: {}", cold.process.stderr()));
    rt.block_on(async {
        let client = connect(
            &successor_ready.socket,
            "u1-r0-after-planned",
            LocalSurface::Desktop,
        )
        .await;
        assert_ne!(client.server_hello().instance_epoch, cold_epoch);
        let mut stream = wire::subscribe_all(&client).await;
        if !waiting_in_snapshot(&stream, run.as_str()) {
            until_waiting(&client, &mut stream, run.as_str()).await;
        }
        let reply = client
            .command(chat("after-planned", "Continue again."))
            .await
            .unwrap();
        assert_eq!(reply.run_id.as_ref(), Some(&run));
        until_waiting(&client, &mut stream, run.as_str()).await;
    });
    assert!(cold.process.signal(Signal::TERM));
    observe_exit(cold);
    assert_eq!(provider.remaining_scripts(), 0);
}
