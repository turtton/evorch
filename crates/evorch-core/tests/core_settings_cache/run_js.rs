//! Saving the run_js switch through the production settings command applies it to the running
//! core at once (ADR 0039), and leaves what a run that already sent a request has alone: its
//! tool list, and with it the cache prefix, are those of its first request. Only its run_js
//! calls are refused while the switch is off.
use super::*;
use serde_json::{Value, json};
use workbench_protocol::namespaces::settings::{
    FeatureSettingsPatch, FeatureSettingsView, RunJsPatch, SaveFeatureSettings,
};

fn offers_run_js(request: &Value) -> bool {
    request["tools"].as_array().is_some_and(|tools| {
        tools.iter().any(|tool| {
            tool["name"]
                .as_str()
                .or_else(|| tool["function"]["name"].as_str())
                == Some("run_js")
        })
    })
}

fn tool_result_text(request: &Value, call_id: &str) -> String {
    let history = request
        .get("messages")
        .or_else(|| request.get("input"))
        .and_then(Value::as_array)
        .expect("a history");
    history
        .iter()
        .find_map(|item| {
            if item["role"] == "tool" && item["tool_call_id"] == call_id {
                return item["content"].as_str().map(str::to_owned);
            }
            (item["type"] == "function_call_output" && item["call_id"] == call_id)
                .then(|| item["output"].as_str().map(str::to_owned))
                .flatten()
        })
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_run_js_off_refuses_the_calls_of_a_running_conversation_and_keeps_its_prefix() {
    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let config = cache::configuration(&provider);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            "version = {}\n[tools.run_js]\nenabled = true\nscopes = [\"worker\"]\n",
            config::CURRENT_VERSION
        ),
    )
    .unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        StateThread::new("t1"),
        StateProject::new("p"),
        "first",
    ));
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let provider_bus = Arc::new(event_bus::EventBus::new(4096));
    let mut provider_events = provider_bus.subscribe();
    let model = workbench_host::bootstrap::models::compose_production_model(
        &config,
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus.clone(),
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
    )
    .unwrap();
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model,
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut h = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };
    assert!(core.runtime.run_js_settings().enabled);

    provider.enqueue(vec![cache::answer()]);
    let run: runtime::RunId = {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-00000000000a").unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
        host.reserve_new_chat_thread(&send).unwrap();
        host.handle_command(
            Command::Conversation(
                workbench_protocol::namespaces::ConversationCommand::SendChat(send),
            ),
            local_desktop(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap()
    };
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert!(
        offers_run_js(&provider.requests()[0]),
        "the run was offered run_js before the save"
    );

    let features = |core: &BootstrappedHost| -> FeatureSettingsView {
        match core
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("run-js-cache").unwrap(),
                &Query::Settings(SettingsQuery::GetFeatureSettings {}),
                &local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::FeatureSettings(view)) => *view,
            other => panic!("{other:?}"),
        }
    };
    let before = features(&core);
    assert!(before.saved.run_js.enabled && before.running.run_js.enabled);
    assert!(before.restart_pending.is_empty());

    let save = OperationId::new("save-run-js").unwrap();
    assert_eq!(
        settle(
            &core,
            &save,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id: save.clone(),
                expected_revision: before.revision.clone(),
                changes: FeatureSettingsPatch {
                    run_js: Some(RunJsPatch {
                        enabled: Some(false),
                        scopes: None,
                    }),
                    ..Default::default()
                },
            }),
        )
        .await,
        OperationState::Ready
    );
    // The running core follows the saved switch at once, and nothing waits for a restart.
    assert!(!core.runtime.run_js_settings().enabled);
    let after = features(&core);
    assert!(!after.saved.run_js.enabled && !after.running.run_js.enabled);
    assert!(
        after.restart_pending.is_empty(),
        "{:?}",
        after.restart_pending
    );

    provider.enqueue(vec![
        cache::call_with("run_js", json!({"code": "1"})),
        cache::answer(),
    ]);
    core.runtime
        .send_message(run, "Run a program after run_js was switched off".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue once more".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    // The run keeps the tool list it sent, so the call reaches the gate and is refused.
    for request in &requests {
        assert!(offers_run_js(request));
        assert_eq!(request["tools"], requests[0]["tools"]);
    }
    let refused = tool_result_text(&requests[2], "call-1");
    assert!(refused.contains("run_js is not enabled"), "{refused}");
    cache::assert_frozen(&provider, &requests);
    let mut completions = Vec::new();
    while completions.len() < 4 {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    cache::assert_usage_reuse(&completions, 4);
    provider.assert_drained();
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}
