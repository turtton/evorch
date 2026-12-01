use super::{
    product_exec::{artifact::ProductArtifact, env::IsolatedEnv, launch::KEY_ENV, wire},
    public_clean_stop::{boot, observe_exit},
    public_restart_product::{chat, connect, until_waiting, waiting_in_snapshot},
};
use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use rustix::process::Signal;
use workbench_protocol::handshake::LocalSurface;

pub(super) fn drive(artifact: &ProductArtifact) {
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
    let (old, ready) = boot(artifact, &env);
    let (run, client, stream, epoch) = rt.block_on(async {
        let client = connect(
            &ready.socket,
            "responses-before-cold",
            LocalSurface::Desktop,
        )
        .await;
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
    let old_pid = old.pid();
    assert!(old.process.signal(Signal::TERM));
    observe_exit(old);
    drop((client, stream));

    let (new, ready) = boot(artifact, &env);
    assert_ne!(new.pid(), old_pid);
    rt.block_on(async {
        let client = connect(&ready.socket, "responses-after-cold", LocalSurface::Desktop).await;
        assert_ne!(client.server_hello().instance_epoch, epoch);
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
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::Codex, &pair[0].body, &pair[1].body).unwrap();
        assert_eq!(pair[1].body["prompt_cache_key"], affinity);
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
    let db = storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    let usage = db.usage_requests_for_runs(&[run.to_string()]).unwrap();
    assert_eq!(usage.len(), 4, "{usage:?}");
    assert_eq!(usage[0].record.cache_read_tokens, 0);
    assert!(
        usage[1..].iter().all(|u| u.record.cache_read_tokens > 0),
        "{usage:?}"
    );
    assert_eq!(provider.remaining_scripts(), 0);
}
