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

pub(super) fn drive(artifact: &ProductArtifact, changed_catalog: bool) {
    drive_with_origin(artifact, changed_catalog, false);
}

pub(super) fn drive_from_planned_successor(artifact: &ProductArtifact) {
    drive_with_origin(artifact, false, true);
}

fn drive_with_origin(artifact: &ProductArtifact, changed_catalog: bool, planned_successor: bool) {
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
    std::fs::write(path, config).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut old, socket) = if changed_catalog {
        predecessor::start(&env)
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
    let public_seal = if changed_catalog {
        assert!(old.signal(Signal::TERM));
        None
    } else {
        Some(rt.block_on(stop_on_socket(&socket, "responses-public-stop")))
    };
    let exited = old.wait_exit_event().unwrap();
    let report = old.join();
    assert!(exited.success() && report.success(), "{report:?}");
    assert!(report.orphans.is_empty(), "{report:?}");
    drop((client, stream));

    let db =
        || storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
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
    let (new, ready) = boot(artifact, &env);
    assert_ne!(new.pid(), old_pid);
    rt.block_on(async {
        let client = connect(&ready.socket, "responses-after-cold", LocalSurface::Desktop).await;
        assert_ne!(client.server_hello().instance_epoch, epoch);
        if let Some(seal) = &public_seal {
            seal.check_adopted(&db(), client.server_hello().instance_epoch.get());
            let tx = db().restart_transaction(seal.id.as_str()).unwrap().unwrap();
            assert_eq!(tx.components.len(), 1);
            assert_eq!(tx.components[0].disposition, RestartDisposition::Activated);
            assert_eq!(tx.expected.len(), 1, "{tx:?}");
            assert_eq!(tx.expected[0].run_id, run.as_str());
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
                super::public_clean_stop::core_log(&env, new.pid())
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
                super::public_clean_stop::core_log(&env, new.pid())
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
    assert!(new.process.signal(Signal::TERM));
    observe_exit(new);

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
