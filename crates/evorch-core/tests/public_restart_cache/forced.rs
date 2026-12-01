use super::product_exec::{
    artifact::ProductArtifact,
    env::IsolatedEnv,
    launch::{KEY_ENV, ProductLaunch},
    wire::subscribe_all,
};
use super::public_restart_product::{
    ReleaseOnDrop, chat, connect, finish_turn, until_waiting, waiting_in_snapshot,
};
use mock_openai::{
    ResponseGate, ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use serde_json::{Value, json};
use workbench_client::restart::{
    confirmation::confirm,
    intent::{TargetSelector, plan_restart, request_restart},
    session::RestartAdmin,
};
use workbench_protocol::{
    handshake::LocalSurface,
    namespaces::lifecycle::{
        AdminId,
        restart::{RestartPhase, RestartStage},
    },
};

const BEFORE_CALL: &str = "already-sent-result";
const HELD_CALL: &str = "held-before-dispatch";
const OPERATION: &str = "forced-public-restart";

#[test]
fn public_interrupt_preserves_cache_and_settles_one_undispatched_call() {
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let side_effect = env.project_dir().join("not-written");
    let (held, held_arrived) = ResponseGate::new();
    let (next, next_arrived) = ResponseGate::new();
    let model = "mock-model";
    let provider = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::tool_call(
                "resp_before",
                model,
                0,
                BEFORE_CALL,
                "plan_read",
                [r#"{"view":"tree"}"#],
            ),
            ScriptedResponse::tool_call(
                "resp_held",
                model,
                0,
                HELD_CALL,
                "write",
                [json!({"path": side_effect, "content": "must not run"}).to_string()],
            )
            .with_gate(held.clone()),
            ScriptedResponse::text_stream(
                "resp_after",
                model,
                ["The interrupted call is settled."],
            ),
            ScriptedResponse::text_stream("resp_next", model, ["Next turn."])
                .with_gate(next.clone()),
        ],
        vec![model.into()],
    );
    let _release = [ReleaseOnDrop(held.clone()), ReleaseOnDrop(next.clone())];
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let config_path = env.config_dir().join("config.toml");
    let mut config = std::fs::read_to_string(&config_path).unwrap().replace(
        "type = \"openai-compatible\"",
        "type = \"openai\"\napi_protocol = \"openai-responses\"",
    );
    // Exercise the real operator setting. Synchronize on the diagnostic, not on
    // the time the test thinks the real process should take to reach it.
    config.push_str("\n[core.restart]\ntimeout_secs = 10\n");
    std::fs::write(config_path, config).unwrap();
    let mut product = ProductLaunch::new(&artifact, &env).start().unwrap();
    let predecessor = product.wait_ready_event().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (run, old_epoch, predecessor_clients) = rt.block_on(async {
        let desktop = connect(&predecessor.socket, "forced-desktop", LocalSurface::Desktop).await;
        let cli = connect(&predecessor.socket, "forced-cli", LocalSurface::Cli).await;
        let run = desktop
            .command(chat(
                "before-force",
                "Read the plan, write the file, then reply.",
            ))
            .await
            .unwrap()
            .run_id
            .unwrap();
        held_arrived
            .recv()
            .expect("the provider has the prior result");
        let admin = RestartAdmin::new(&cli);
        let operation = AdminId::new(OPERATION).unwrap();
        let binding = plan_restart(
            &admin.targets().await.unwrap(),
            &TargetSelector::Current,
            operation.clone(),
            true,
        )
        .unwrap();
        let receipt = admin
            .send(request_restart(
                binding,
                confirm(false, true, false).unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(receipt.operation_id, operation);
        // This public stage has no subscription event. Read it by request/reply
        // while the mock is holding the response; it cannot cross its safe point
        // naturally, so observing another stage never authorizes release.
        loop {
            let status = admin.status_for(&operation).await.unwrap();
            assert!(
                matches!(
                    status.status.phase,
                    RestartPhase::Requested
                        | RestartPhase::PreparingDrains
                        | RestartPhase::WaitingSafePoint
                ),
                "left preparation before reporting the forced stage: {status:?}"
            );
            if let Some(diagnostic) = status.diagnostic {
                assert_eq!(diagnostic.operation_id.as_ref(), Some(&operation));
                assert_eq!(diagnostic.reason, None, "{diagnostic:?}");
                if diagnostic.stage == RestartStage::ForcedSafePoints {
                    break;
                }
            }
        }
        held.release();
        (run, cli.server_hello().instance_epoch, (desktop, cli))
    });

    let (line, _) = product
        .process
        .wait_for_event(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .filter(|value| value["status"] == "ready")
        })
        .unwrap_or_else(|error| panic!("{error:?}\n{}", product.process.stderr()));
    assert_eq!(line["socket"], predecessor.socket.to_str().unwrap());
    drop(predecessor_clients);
    rt.block_on(async {
        let client = connect(
            &predecessor.socket,
            "forced-successor",
            LocalSurface::Desktop,
        )
        .await;
        assert!(client.server_hello().instance_epoch.0 > old_epoch.0);
        let mut stream = subscribe_all(&client).await;
        if !waiting_in_snapshot(&stream, run.as_str()) {
            until_waiting(&client, &mut stream, run.as_str()).await;
        }
        let reply = client
            .command(chat("next-after-force", "Continue."))
            .await
            .unwrap();
        assert_eq!(reply.run_id.as_ref(), Some(&run));
        finish_turn(&client, run.as_str(), &next, &next_arrived).await;
    });
    let (report, footprint) = product.stop_on_exit_event();
    assert!(report.success() && report.orphans.is_empty(), "{report:?}");
    assert!(!side_effect.exists(), "the held write was never dispatched");

    let wire: Vec<_> = provider
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/responses")
        .map(|request| request.body)
        .collect();
    let [initial, before, resumed, next] = wire.as_slice() else {
        panic!("expected four requests, got {}", wire.len());
    };
    let affinity = initial["prompt_cache_key"]
        .as_str()
        .filter(|key| !key.is_empty())
        .expect("the original Responses wire carries an affinity key");
    for pair in wire.windows(2) {
        assert_append_only(CacheProtocol::Codex, &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[1]["prompt_cache_key"], affinity);
        assert_eq!(pair[1]["tools"], initial["tools"]);
        for field in ["stream", "stream_options"] {
            assert_eq!(pair[1].get(field), pair[0].get(field));
        }
    }
    let prior = results(before, BEFORE_CALL);
    assert_eq!(prior.len(), 1);
    assert!(results(before, HELD_CALL).is_empty());
    let skipped = results(resumed, HELD_CALL);
    assert_eq!(skipped.len(), 1);
    assert!(
        skipped[0]["output"]
            .as_str()
            .unwrap()
            .contains("Interrupted by restart before dispatch"),
        "{skipped:?}"
    );
    for request in [resumed, next] {
        assert_eq!(results(request, BEFORE_CALL), prior);
        assert_eq!(results(request, HELD_CALL), skipped);
        assert!(!request.to_string().contains(OPERATION));
    }
    let db = storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    let usage: Vec<_> = db
        .usage_requests_for_runs(&[run.to_string()])
        .unwrap()
        .into_iter()
        .map(|usage| (usage.record.input_tokens, usage.record.cache_read_tokens))
        .collect();
    assert_eq!(usage.len(), wire.len());
    assert_eq!(usage[0].1, 0);
    for pair in usage.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(pair[1].1, pair[0].0, "the mock reused the full prior input");
    }
    assert_eq!(provider.remaining_scripts(), 0);
    drop((db, env));
    assert!(footprint.remains().is_empty());
}

fn results<'a>(request: &'a Value, call: &str) -> Vec<&'a Value> {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output" && item["call_id"] == call)
        .collect()
}
