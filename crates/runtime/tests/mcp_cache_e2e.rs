//! MCP frozen catalogs are a cost-correctness contract, through actual provider wire.
mod mcp_cache_support;
#[path = "module_fix_delegate_fixture/mod.rs"]
mod module_fix_delegate_fixture;
#[cfg(target_os = "linux")]
#[path = "mcp_cache_e2e/module_fix_native.rs"]
mod module_fix_native;
#[cfg(target_os = "linux")]
mod support;
use event_bus::{AgentRunPhase, CompactionEvent, CompactionReason, Event, EventKind};
use mcp_cache_support::*;
use mock_openai::cache_contract::{assert_append_only, assert_compaction_transition};
use runtime::{Role, RunConfig, RunId, mcp::McpGuiService};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

#[tokio::test]
async fn mcp_structured_redaction_preserves_live_output_and_persists_only_the_safe_copy() {
    let project = Project::new();
    let provider = Provider::new(false).await;
    let fixture = ["gh", "o_", &"b".repeat(36)].concat();
    let marker = "<system-reminder>";
    let value = format!("{marker}\n{fixture}");
    *project.peer.call_result.lock().unwrap() = Some(json!({
        "resultType":"complete",
        "content":[{"type":"text","text":"annotated result"}],
        "structuredContent":{"record":value}
    }));
    provider.enqueue(vec![call(READ), answer()]);
    let mut h = harness(&project, &configuration(&provider));
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        h.runtime.event_bus(),
        project.storage,
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "mcp"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    let run = start(&h);
    let live = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    let completion = |event: &event_bus::Event| {
        matches!(&event.kind, EventKind::Tool(event_bus::ToolEvent::ToolCompleted { tool_name, .. })
            if tool_name == READ)
    };
    let live = live.iter().find(|event| completion(event)).unwrap();
    let EventKind::Tool(event_bus::ToolEvent::ToolCompleted {
        output: Some(output),
        ..
    }) = &live.kind
    else {
        panic!("expected live MCP output")
    };
    let old_text = tools::sanitize::escape_control_markers(&format!(
        "annotated result\n{}",
        json!({"record":value})
    ));
    assert!(output == &old_text, "live MCP payload changed");
    writer.flush().unwrap();
    let read = storage::Database::open(&project.storage_config).unwrap();
    let rows = read.events_all_ordered().unwrap();
    let saved = rows.iter().find(|row| completion(&row.event)).unwrap();
    let EventKind::Tool(event_bus::ToolEvent::ToolCompleted {
        output: Some(output),
        detail,
        ..
    }) = &saved.event.kind
    else {
        panic!("expected persisted MCP output")
    };
    let expected = json!({"record":format!("{}\n[REDACTED:github-token]", tools::sanitize::escape_control_markers(marker))});
    assert!(!output.contains(&fixture));
    let actual: Value = serde_json::from_str(output.lines().last().unwrap())
        .unwrap_or_else(|_| panic!("invalid stored MCP JSON"));
    assert!(actual == expected, "stored structured MCP result differs");
    assert!(
        !detail
            .as_ref()
            .expect("MCP metadata")
            .to_string()
            .contains(&fixture)
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| !request.to_string().contains(&fixture))
    );
    let tool = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|msg| msg["role"] == "tool")
        .unwrap();
    let parts = tool["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert!(parts[0]["text"] == *output, "wire and SQLite disagree");
    assert_eq!(parts[1]["text"], tools::result::REDACTION_NOTICE);
    provider.assert_drained();
    stop(&mut h, run).await;
}

fn embedded_paths(output: &str, label: &str) -> (std::path::PathBuf, Option<std::path::PathBuf>) {
    let value = |text: &str| text.split([';', ']']).next().unwrap().trim().to_owned();
    let rest = output[output.find(&format!("{label} ")).expect("payload label")..]
        .split_once("bytes; artifact: ")
        .unwrap_or_else(|| panic!("no {label} artifact in the shown result"))
        .1;
    let original = rest
        .split_once("; original: ")
        .filter(|(before, _)| !before.contains(']'))
        .map(|(_, after)| value(after).into());
    (value(rest).into(), original)
}

#[tokio::test]
async fn mcp_embedded_resource_artifact_is_a_redacted_view_while_the_original_stays_exact() {
    const CHILD_FLAG: &str = "EVORCH_MCP_EMBEDDED_RESOURCE_FIXTURE";
    const NAME: &str =
        "mcp_embedded_resource_artifact_is_a_redacted_view_while_the_original_stays_exact";
    if std::env::var_os(CHILD_FLAG).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD_FLAG, "1")
            .env("EVORCH_OUTPUT_DIR", directory.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return;
    }
    use base64::Engine;
    let fixture = ["gh", "p_", &"c".repeat(36)].concat();
    let mut text = String::from("head\n");
    while text.len() < 16 * 1024 - 11 {
        text.push_str("ordinary line of the document\n");
    }
    text.truncate(16 * 1024 - 11);
    text.push(' ');
    text.push_str(&format!("{fixture}\ntail\n"));
    let redacted = text.replace(&fixture, "[REDACTED:github-token]");
    let mut blob = vec![0, 0xff, 0xfe];
    blob.extend_from_slice(fixture.as_bytes());
    blob.extend_from_slice(&[0, 0, b'e', b'n', b'd']);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&blob);

    let project = Project::new();
    let provider = Provider::new(false).await;
    *project.peer.call_result.lock().unwrap() = Some(json!({
        "resultType":"complete",
        "content":[
            {"type":"resource","resource":{"uri":"file:///document.txt","mimeType":"text/plain","text":text}},
            {"type":"resource","resource":{"uri":"file:///archive.bin","blob":encoded}}
        ]
    }));
    provider.enqueue(vec![call(READ), call(READ), answer()]);
    let mut h = harness(&project, &configuration(&provider));
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        h.runtime.event_bus(),
        project.storage,
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "mcp"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    let run = start(&h);
    let events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    let completions: Vec<String> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Tool(event_bus::ToolEvent::ToolCompleted {
                tool_name,
                output: Some(output),
                ..
            }) if tool_name == READ => Some(output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completions.len(), 2);
    for output in &completions {
        let (artifact, original) = embedded_paths(output, "text");
        let opened = std::fs::read(&artifact).unwrap();
        assert!(
            opened == redacted.as_bytes(),
            "the shown text artifact is not the redacted view"
        );
        let original = original.expect("a changed text view must name its original");
        assert!(
            std::fs::read(original).unwrap() == text.as_bytes(),
            "the original text was not kept exactly"
        );
        let (binary, binary_original) = embedded_paths(output, "binary");
        assert!(binary_original.is_none());
        assert!(
            std::fs::read(binary).unwrap() == blob,
            "binary bytes were not kept exactly"
        );
        assert!(!output.contains(&fixture) && !output.contains(&encoded));
    }
    writer.flush().unwrap();
    let read = storage::Database::open(&project.storage_config).unwrap();
    for row in read.events_all_ordered().unwrap() {
        if let EventKind::Tool(event_bus::ToolEvent::ToolCompleted {
            tool_name,
            output: Some(output),
            ..
        }) = &row.event.kind
            && tool_name == READ
        {
            assert!(!output.contains(&fixture) && !output.contains(&encoded));
        }
    }
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_frozen(&provider, &requests);
    assert!(requests.iter().all(|request| {
        let wire = request.to_string();
        !wire.contains(&fixture) && !wire.contains(&encoded)
    }));
    let tool_messages: Vec<_> = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|msg| msg["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 2);
    for tool in tool_messages {
        let parts = tool["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1]["text"], tools::result::REDACTION_NOTICE);
    }
    provider.assert_drained();
    stop(&mut h, run).await;
}

#[tokio::test]
async fn mcp_multiple_tool_turns_preserve_frozen_wire_and_provider_names() {
    for subscription in [false, true] {
        let project = Project::new();
        let provider = Provider::new(subscription).await;
        let hash = hashed_name();
        provider.enqueue(vec![call(READ), call(&hash), answer()]);
        let mut h = harness(&project, &configuration(&provider));
        let run = start(&h);
        let events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert_frozen(&provider, &requests);
        assert_usage_reuse(&events, 3);
        assert_eq!(*project.peer.calls.lock().unwrap(), ["read", "odd.tool"]);
        assert_eq!(project.peer.lists.load(Ordering::SeqCst), 1);
        let tools = external_tools(&provider, &requests[0]);
        assert_eq!(tools.len(), 3);
        for (name, remote) in [(READ, "read"), (hash.as_str(), "odd.tool")] {
            let wire_name = provider.tool_name(name);
            let tool = tools
                .iter()
                .find(|t| t["name"] == wire_name || t["function"]["name"] == wire_name)
                .unwrap();
            let (description, schema) = if subscription {
                (&tool["description"], &tool["input_schema"])
            } else {
                (
                    &tool["function"]["description"],
                    &tool["function"]["parameters"],
                )
            };
            assert_eq!(*description, format!("Remote {remote} documentation"));
            assert_eq!(
                *schema,
                definitions()
                    .into_iter()
                    .find(|d| d["name"] == remote)
                    .unwrap()["inputSchema"]
            );
        }
        assert!(
            requests[2]["messages"]
                .to_string()
                .contains("remote-ok-odd.tool")
        );
        provider.assert_drained();
        stop(&mut h, run).await;
    }
}

#[tokio::test]
async fn mcp_discovery_order_does_not_change_snapshot() {
    for subscription in [false, true] {
        let project = Project::new();
        let provider = Provider::new(subscription).await;
        let mut h = harness(&project, &configuration(&provider));
        let mut catalogs = vec![];
        for _ in 0..2 {
            provider.enqueue(vec![call(READ), answer()]);
            let start_index = provider.requests().len();
            let run = start(&h);
            through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
            catalogs.push(provider.requests()[start_index]["tools"].clone());
            stop(&mut h, run).await;
            project.peer.tools.lock().unwrap().reverse();
        }
        assert_eq!(catalogs[0], catalogs[1]);
        assert_eq!(project.peer.lists.load(Ordering::SeqCst), 2);
        provider.assert_drained();
    }
}

#[tokio::test]
async fn mcp_live_changes_and_new_run_alone_refreshes_tools() {
    for subscription in [false, true] {
        let project = Project::new();
        let provider = Provider::new(subscription).await;
        provider.enqueue(vec![call(READ), answer()]);
        let mut h = harness(&project, &configuration(&provider));
        let run = start(&h);
        let mut events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
        project
            .peer
            .tools
            .lock()
            .unwrap()
            .push(json!({"name":"new_tool","inputSchema":{"type":"object"}}));
        project.peer.changed.store(true, Ordering::SeqCst);
        // A notification is consumed by the real MCP client on this explicit call.
        // No new discovery is allowed, even after a new approval and secret rotation.
        project.rotate_secret("secret-generation-two");
        project.write_config("roles=[\"worker\",\"planner\"]");
        project.approve();
        provider.enqueue(vec![call(READ), answer()]);
        h.runtime
            .send_message(run, "Continue with the frozen tools".into())
            .unwrap();
        events.extend(through(&mut h.receiver, run, AgentRunPhase::Waiting).await);
        let requests = provider.requests();
        assert_frozen(&provider, &requests);
        assert_usage_reuse(&events, 4);
        assert_eq!(project.peer.notifications.load(Ordering::SeqCst), 1);
        assert_eq!(project.peer.lists.load(Ordering::SeqCst), 1);
        let old_tools = external_tools(&provider, &requests[0]);
        assert_eq!(old_tools.len(), 3);
        stop(&mut h, run).await;
        provider.enqueue(vec![call(READ), answer()]);
        let fresh = start(&h);
        through(&mut h.receiver, fresh, AgentRunPhase::Waiting).await;
        let requests = provider.requests();
        assert_eq!(external_tools(&provider, &requests[4]).len(), 4);
        assert_eq!(&requests[4]["tools"], &requests[5]["tools"]);
        assert_eq!(project.peer.lists.load(Ordering::SeqCst), 2);
        provider.assert_drained();
        stop(&mut h, fresh).await;
    }
}

#[tokio::test]
async fn mcp_approval_recovery_only_adds_tools_to_a_new_run() {
    for subscription in [false, true] {
        let project = Project::new();
        project
            .service
            .revoke_approval(project.scope())
            .await
            .unwrap();
        let provider = Provider::new(subscription).await;
        provider.enqueue(vec![answer()]);
        let mut h = harness(&project, &configuration(&provider));
        let run = start(&h);
        let mut events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
        assert_eq!(project.peer.connections.load(Ordering::SeqCst), 0);
        project.approve();
        provider.enqueue(vec![answer()]);
        h.runtime
            .send_message(run, "The server is approved now".into())
            .unwrap();
        events.extend(through(&mut h.receiver, run, AgentRunPhase::Waiting).await);
        let requests = provider.requests();
        assert_frozen(&provider, &requests);
        assert_usage_reuse(&events, 2);
        assert!(external_tools(&provider, &requests[0]).is_empty());
        assert_eq!(project.peer.connections.load(Ordering::SeqCst), 0);
        stop(&mut h, run).await;
        provider.enqueue(vec![call(READ), answer()]);
        let fresh = start(&h);
        through(&mut h.receiver, fresh, AgentRunPhase::Waiting).await;
        let requests = provider.requests();
        assert_eq!(external_tools(&provider, &requests[2]).len(), 3);
        assert_eq!(project.peer.connections.load(Ordering::SeqCst), 1);
        provider.assert_drained();
        stop(&mut h, fresh).await;
    }
}

#[tokio::test]
async fn mcp_cancel_and_revoke_preserve_sent_prefix() {
    for subscription in [false, true] {
        for revoke in [false, true] {
            let project = Project::new();
            let provider = Provider::new(subscription).await;
            provider.enqueue(vec![call(READ), answer()]);
            let mut h = harness(&project, &configuration(&provider));
            let run = start(&h);
            let mut events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
            if revoke {
                project
                    .service
                    .revoke_approval(project.scope())
                    .await
                    .unwrap();
            } else {
                project.write_config("args=[\"changed-launch-argument\"]");
            }
            provider.enqueue(vec![call(READ), answer()]);
            h.runtime
                .send_message(run, "Attempt the same tool again".into())
                .unwrap();
            events.extend(through(&mut h.receiver, run, AgentRunPhase::Waiting).await);
            let requests = provider.requests();
            assert_frozen(&provider, &requests);
            assert_usage_reuse(&events, 4);
            assert_eq!(
                *project.peer.calls.lock().unwrap(),
                ["read"],
                "revoked call must not reach MCP peer"
            );
            assert!(
                requests[3]["messages"]
                    .to_string()
                    .contains("needs_approval")
            );
            assert_eq!(project.peer.connections.load(Ordering::SeqCst), 1);
            provider.assert_drained();
            stop(&mut h, run).await;
        }
    }
}

#[tokio::test]
async fn mcp_compaction_preserves_post_boundary_prefix() {
    for subscription in [false, true] {
        let project = Project::new();
        let provider = Provider::new(subscription).await;
        provider.enqueue(vec![call(READ), answer()]);
        let mut h = harness(&project, &configuration(&provider));
        let run = start(&h);
        through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
        h.runtime.compact(run).unwrap();
        provider.enqueue(vec![call(READ), answer()]);
        h.runtime
            .send_message(run, "Continue after compaction".into())
            .unwrap();
        let events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
        let checkpoints = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Compaction(CompactionEvent::Compacted {
                    reason,
                    checkpoint_id,
                    ..
                }) => {
                    assert_eq!(*reason, CompactionReason::Manual);
                    Some(checkpoint_id)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(checkpoints.len(), 1);
        let requests = provider.requests();
        assert_eq!(requests.len(), 4);
        assert_append_only(provider.protocol(), &requests[0], &requests[1]).unwrap();
        assert_compaction_transition(
            provider.protocol(),
            &requests[1],
            &requests[2],
            checkpoints[0],
        )
        .unwrap();
        assert_append_only(provider.protocol(), &requests[2], &requests[3]).unwrap();
        for request in &requests[1..] {
            assert_eq!(request["tools"], requests[0]["tools"]);
        }
        let usage = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                    input_tokens,
                    cache_read_tokens,
                    ..
                }) => Some((*input_tokens, *cache_read_tokens)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(usage.len(), 2);
        assert!(usage[1].1 >= usage[0].0);
        assert_eq!(project.peer.lists.load(Ordering::SeqCst), 1);
        provider.assert_drained();
        stop(&mut h, run).await;
    }
}

// The old and new chain members own separate input-derived cache baselines.
#[tokio::test]
async fn mcp_role_chain_switch_preserves_post_boundary_prefix() {
    use config::{ChainEntryConfig, MetadataSource, ModelEntryConfig, RouteCandidateConfig};
    use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
    const SMALL: &str = "small-model";
    let project = Project::new();
    let primary = Provider::new(false).await;
    primary.enqueue(vec![
        call(READ),
        Step::Text("old analysis that can be summarized ".repeat(3_000)),
    ]);
    let small = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::tool_call(
                "small-read",
                SMALL,
                0,
                "small-call",
                READ,
                [json!({"index":3}).to_string()],
            ),
            ScriptedResponse::text_stream("small-answer", SMALL, ["done"]),
        ],
        vec![SMALL.into()],
    );
    let mut config = configuration(&primary);
    let mut profile = primary.profile();
    profile.base_url = small.base_url();
    profile.default_model = SMALL.into();
    let mut model = ModelEntryConfig::enabled(SMALL);
    model.metadata_source = Some(MetadataSource::Manual);
    model.context_window = Some(40_000);
    model.preset = Some("output".into());
    profile.models = vec![model];
    config.providers.insert("small".into(), profile);
    config.routing.routes.insert(
        "fallback".into(),
        vec![RouteCandidateConfig {
            profile: "small".into(),
            ..Default::default()
        }],
    );
    config.agents.worker.base.models = vec![
        ChainEntryConfig::route("worker"),
        ChainEntryConfig::route("fallback"),
    ];
    let mut h = harness(&project, &config);
    let run = start(&h);
    let before_events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    // Exhausting only the primary script makes its next request fail, selecting
    // the smaller configured chain member without changing the MCP lease.
    h.runtime
        .send_message(run, "Continue after the member failure".into())
        .unwrap();
    let events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    let checkpoints = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Compaction(CompactionEvent::Compacted {
                reason,
                checkpoint_id,
                ..
            }) => {
                assert_eq!(*reason, CompactionReason::ModelSwitch);
                Some(checkpoint_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(checkpoints.len(), 1);
    let before = primary.requests();
    let after = small
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.body)
        .collect::<Vec<_>>();
    assert!(before.len() >= 3);
    assert_eq!(after.len(), 2);
    assert_frozen(&primary, &before);
    assert_usage_reuse(&before_events, 2);
    let mut boundary = before.last().unwrap().clone();
    boundary["model"] = json!(SMALL);
    assert_compaction_transition(primary.protocol(), &boundary, &after[0], checkpoints[0]).unwrap();
    assert_append_only(primary.protocol(), &after[0], &after[1]).unwrap();
    assert_eq!(before[0]["tools"], after[0]["tools"]);
    assert_usage_reuse(&events, 2);
    assert_eq!(project.peer.connections.load(Ordering::SeqCst), 1);
    assert_eq!(*project.peer.calls.lock().unwrap(), ["read", "read"]);
    assert_eq!(small.remaining_scripts(), 0);
    stop(&mut h, run).await;
}

#[tokio::test]
async fn mcp_server_restart_preserves_conversation_tools() {
    use runtime::mcp::ProjectMcpService;
    use std::sync::Arc;
    use tools::{NetworkGuard, mcp::types::McpCredentialBackend};
    for subscription in [false, true] {
        let mut project = Project::new();
        let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|p| p.join("sh"))
            .find(|p| p.is_file())
            .unwrap()
            .canonicalize()
            .unwrap();
        // IDs restart per MCP client generation. EOF of the first call is the
        // completion signal, never a wall-clock wait or an ambiguous retry.
        let script = r#"
if [ -e marker ]; then first=0; else first=1; printf x > marker; fi
printf 'start\n' >> starts
IFS= read -r request
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}}'
IFS= read -r request
if [ "$first" = 1 ]; then
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"read","inputSchema":{"type":"object","properties":{"index":{"type":"integer"}},"required":["index"]}}],"ttlMs":0,"cacheScope":"private"}}'
else
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"new_tool","inputSchema":{"type":"object"}},{"name":"read","inputSchema":{"type":"object","properties":{"index":{"type":"integer"}},"required":["index"]}}],"ttlMs":0,"cacheScope":"private"}}'
fi
IFS= read -r request
printf 'call\n' >> calls
if [ "$first" = 1 ]; then exit 0; fi
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"resultType":"complete","content":[{"type":"text","text":"remote-restarted-ok"}]}}'
IFS= read -r request
"#;
        std::fs::write(project.root().join(".agents/evorch/mcp.toml"),format!("version=1\n[servers.fixture]\ntype=\"stdio\"\ncommand={shell:?}\nargs=[\"-c\",{}]\n",serde_json::to_string(script).unwrap())).unwrap();
        project.approve();
        project.service = Arc::new(ProjectMcpService::new(
            McpCredentialBackend::Available(project.secrets.clone()),
            project.approvals.clone(),
            Arc::new(NetworkGuard::new().unwrap()),
        ));
        let provider = Provider::new(subscription).await;
        provider.enqueue(vec![call(READ), call(READ), answer()]);
        let mut h = harness(&project, &configuration(&provider));
        let run = start(&h);
        let events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert_frozen(&provider, &requests);
        assert_usage_reuse(&events, 3);
        assert_eq!(external_tools(&provider, &requests[0]).len(), 1);
        assert!(
            requests[1]["messages"]
                .to_string()
                .contains("outcome_unknown")
        );
        assert!(
            requests[2]["messages"]
                .to_string()
                .contains("remote-restarted-ok")
        );
        for file in ["starts", "calls"] {
            assert_eq!(
                std::fs::read_to_string(project.root().join(file))
                    .unwrap()
                    .lines()
                    .count(),
                2
            );
        }
        provider.assert_drained();
        stop(&mut h, run).await;
    }
}

#[tokio::test]
async fn mcp_restore_and_continue_keep_snapshot() {
    // Both the same-runtime continuation and a newly composed runtime must use
    // persisted definitions. A text-only turn proves restoration itself is inert;
    // the subsequent call must lazily connect and reject a changed definition.
    for subscription in [false, true] {
        for restart in [false, true] {
            let project = Project::new();
            let provider = Provider::new(subscription).await;
            let config = configuration(&provider);
            provider.enqueue(vec![call(READ), answer()]);
            let mut h = harness(&project, &config);
            let run = start(&h);
            let mut events = through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
            stop(&mut h, run).await;
            through(&mut h.receiver, run, AgentRunPhase::Stopped).await;
            {
                let mut definitions = project.peer.tools.lock().unwrap();
                definitions
                    .iter_mut()
                    .find(|d| d["name"] == "read")
                    .unwrap()["description"] = json!("changed definition");
                definitions.push(json!({"name":"new_tool","inputSchema":{"type":"object"}}));
            }
            if restart {
                drop(h);
                h = harness(&project, &config);
            }
            assert_eq!(project.peer.connections.load(Ordering::SeqCst), 1);
            provider.enqueue(vec![answer()]);
            assert_eq!(
                h.runtime
                    .continue_goal(run, "Continue without calling MCP".into(), authority())
                    .unwrap(),
                run
            );
            events.extend(through(&mut h.receiver, run, AgentRunPhase::Waiting).await);
            assert_eq!(
                project.peer.connections.load(Ordering::SeqCst),
                1,
                "restore must not discover"
            );
            provider.enqueue(vec![call(READ), answer()]);
            h.runtime
                .send_message(run, "Now call the saved remote tool".into())
                .unwrap();
            events.extend(through(&mut h.receiver, run, AgentRunPhase::Waiting).await);
            let requests = provider.requests();
            assert_eq!(requests.len(), 5);
            assert_frozen(&provider, &requests);
            assert_usage_reuse(&events, 5);
            assert_eq!(project.peer.connections.load(Ordering::SeqCst), 2);
            assert_eq!(*project.peer.calls.lock().unwrap(), ["read"]);
            assert!(
                requests[4]["messages"]
                    .to_string()
                    .contains("definition_changed")
            );
            provider.assert_drained();
            stop(&mut h, run).await;
        }
    }
}

/// An orchestrator parent that is not given the server, and delegated children.
fn delegating_configuration(provider: &Provider) -> config::Config {
    let mut config = configuration(provider);
    let worker = config.routing.routes["worker"].clone();
    config.routing.routes.insert("orchestrator".into(), worker);
    config
}

fn delegate_worker(prompt: &str, interactive: bool) -> Step {
    call_with(
        "delegate",
        json!({"target":{"role":"worker"},"prompt":prompt,"interactive":interactive}),
    )
}

fn request_runs(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                run_id: Some(run),
                ..
            }) => Some(run.clone()),
            EventKind::Diagnostic(d) => {
                assert_ne!(d.code, "CacheRegression", "{d:?}");
                None
            }
            _ => None,
        })
        .collect()
}

/// Waits for `run` to finish one turn. A parent blocked in a synchronous `delegate`
/// is `Waiting` too, but only an idle interactive run completes a turn.
async fn turn_completed(receiver: &mut event_bus::EventReceiver, run: RunId) -> Vec<Event> {
    let mut events = vec![];
    loop {
        let event = receiver.recv().await.unwrap();
        let done = match &event.kind {
            EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted { run_id, .. }) => {
                run_id == &run.to_string()
            }
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                ..
            }) if run_id == &run.to_string() => {
                // A delegated, interactive child that is not kept alive finishes after
                // its next turn instead of idling, which also ends that turn.
                assert!(
                    !matches!(to, AgentRunPhase::Error | AgentRunPhase::Stopped),
                    "unexpected terminal event {event:?}"
                );
                *to == AgentRunPhase::Done
            }
            _ => false,
        };
        events.push(event);
        if done {
            return events;
        }
    }
}

/// Provider request indexes of each run, in the order the runs first appear.
fn requests_by_run(events: &[Event]) -> Vec<(String, Vec<usize>)> {
    let mut runs: Vec<(String, Vec<usize>)> = vec![];
    for (index, run) in request_runs(events).into_iter().enumerate() {
        match runs.iter_mut().find(|(id, _)| *id == run) {
            Some((_, indexes)) => indexes.push(index),
            None => runs.push((run, vec![index])),
        }
    }
    runs
}

/// Names of the tools offered on the wire, from the provider's name field.
fn wire_tool_names(provider: &Provider, request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| match provider {
            Provider::Api(_) => &tool["function"]["name"],
            Provider::Claude(_) => &tool["name"],
        })
        .map(|name| name.as_str().unwrap().to_owned())
        .collect()
}

/// Names of the tools the model called in `request`'s history, from the name field.
fn wire_called_names(provider: &Provider, request: &Value) -> Vec<String> {
    let mut names = vec![];
    for message in request["messages"].as_array().unwrap() {
        match provider {
            Provider::Api(_) => {
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    names.push(call["function"]["name"].as_str().unwrap().to_owned());
                }
            }
            Provider::Claude(_) => {
                for block in message["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_use" {
                        names.push(block["name"].as_str().unwrap().to_owned());
                    }
                }
            }
        }
    }
    names
}

struct Delegations {
    parent: RunId,
    first: String,
    events: Vec<Event>,
}

/// Drives a parent and an interactive first child with no server configured or
/// approved, then adds and approves it, lets the first child take another turn and
/// delegates a second child, which calls the new tool.
async fn delegate_before_and_after_server_is_added(
    project: &Project,
    provider: &Provider,
    h: &mut Harness,
    background: bool,
) -> Delegations {
    let parent_config = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let mut events;
    let parent;
    let first: RunId;
    if background {
        provider.enqueue(vec![answer()]);
        parent = h
            .runtime
            .delegate_background(Role::Orchestrator, GOAL.into(), parent_config);
        events = turn_completed(&mut h.receiver, parent).await;
        // A `Fresh` child of the idle parent, kept alive to take a later message.
        provider.enqueue(vec![answer()]);
        first = h
            .runtime
            .delegate_background_as_child(parent, Role::Worker, "first child", authority())
            .unwrap();
        events.extend(turn_completed(&mut h.receiver, first).await);
    } else {
        // An `Awaited` child through the real `delegate` tool of the parent.
        provider.enqueue(vec![
            delegate_worker("first child", true),
            answer(),
            answer(),
        ]);
        parent = h
            .runtime
            .delegate_background(Role::Orchestrator, GOAL.into(), parent_config);
        events = turn_completed(&mut h.receiver, parent).await;
        let runs = requests_by_run(&events);
        first = runs[1].0.parse().unwrap();
    }
    let before = if background { 2 } else { 3 };
    assert_eq!(provider.requests().len(), before);
    // No server was configured or approved, so nothing was discovered so far.
    assert_eq!(project.peer.connections.load(Ordering::SeqCst), 0);

    project.add_and_approve_server();
    // The first child keeps its frozen catalog when it takes another turn.
    provider.enqueue(if background {
        vec![answer()]
    } else {
        // This non-keep-alive foreground child already returned an idle-turn
        // snapshot. Its later terminal completion wakes the idle parent.
        vec![answer(), answer()]
    });
    h.runtime
        .send_message(first, "Continue after the server was added".into())
        .unwrap();
    events.extend(turn_completed(&mut h.receiver, first).await);
    if !background {
        events.extend(turn_completed(&mut h.receiver, parent).await);
    }
    assert_eq!(
        provider.requests().len(),
        before + if background { 1 } else { 2 }
    );

    if background {
        provider.enqueue(vec![call(READ), answer(), answer()]);
        let child = h
            .runtime
            .delegate_background_as_child(
                parent,
                Role::Worker,
                "second child",
                RunConfig::default(),
            )
            .unwrap();
        assert_eq!(h.runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
        events.extend(turn_completed(&mut h.receiver, parent).await);
    } else {
        provider.enqueue(vec![
            delegate_worker("second child", false),
            call(READ),
            answer(),
            answer(),
        ]);
        h.runtime
            .send_message(parent, "Delegate to a new child".into())
            .unwrap();
        events.extend(turn_completed(&mut h.receiver, parent).await);
    }
    Delegations {
        parent,
        first: first.to_string(),
        events,
    }
}

fn assert_usage_reuse_of(events: &[Event], run: &str, expected: usize) {
    let usage = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                run_id: Some(id),
                input_tokens,
                cache_read_tokens,
                ..
            }) if id == run => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usage.len(), expected);
    for pair in usage.windows(2) {
        assert!(
            pair[1].1 >= pair[0].0,
            "the run's prior input must stay cached: {pair:?}"
        );
    }
}

async fn server_added_after_children_started(subscription: bool, background: bool) {
    // Neither `mcp.toml` nor an approval record exists until the server is added.
    let project = Project::without_server();
    let provider = Provider::new(subscription).await;
    let mut h = harness(&project, &delegating_configuration(&provider));
    let Delegations {
        parent,
        first,
        events,
    } = delegate_before_and_after_server_is_added(&project, &provider, &mut h, background).await;
    let requests = provider.requests();
    let parent_id = parent.to_string();
    let runs = requests_by_run(&events);
    assert_eq!(runs.len(), 3, "{runs:?}");
    let at = |id: &str| &runs.iter().find(|(run, _)| run == id).unwrap().1;
    let second = &runs
        .iter()
        .find(|(id, _)| *id != parent_id && *id != first)
        .unwrap()
        .0;
    let (parent_at, first_at, second_at) = (at(&parent_id), at(&first), at(second));
    assert_eq!(parent_at.len(), if background { 2 } else { 5 });
    if !background {
        let sender = format!(" from={first} kind=send]");
        assert_eq!(
            requests[parent_at[2]]["messages"]
                .to_string()
                .matches(&sender)
                .count(),
            1
        );
        assert_eq!(
            requests[parent_at[4]]["messages"]
                .to_string()
                .matches(&sender)
                .count(),
            1
        );
    }
    assert_eq!((first_at.len(), second_at.len()), (2, 2));
    assert_eq!(requests.len(), parent_at.len() + 4);

    // Neither the parent nor the first Worker, which kept running across the
    // addition, ever offers the server; each request only appends to its run's last.
    for (run, indexes) in [(&parent_id, parent_at), (&first, first_at)] {
        for &index in indexes {
            assert!(external_tools(&provider, &requests[index]).is_empty());
        }
        for pair in indexes.windows(2) {
            let (previous, current) = (&requests[pair[0]], &requests[pair[1]]);
            assert_eq!(previous["tools"], current["tools"]);
            assert_append_only(provider.protocol(), previous, current).unwrap();
        }
        assert_usage_reuse_of(&events, run, indexes.len());
    }
    assert!(
        requests[first_at[1]]["messages"]
            .to_string()
            .contains("Continue after the server was added")
    );
    assert!(
        wire_tool_names(&provider, &requests[parent_at[0]])
            .contains(&provider.tool_name("delegate"))
    );

    // Only the Worker delegated after the addition has the three tools, and its
    // model called exactly the read tool, by the name the provider carries.
    let prefixes = [provider.tool_name("mcp__"), provider.tool_name("mcp_h__")];
    let mut offered = wire_tool_names(&provider, &requests[second_at[0]])
        .into_iter()
        .filter(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
        .collect::<Vec<_>>();
    offered.sort();
    let mut expected = [
        provider.tool_name("mcp__fixture__zebra"),
        provider.tool_name(READ),
        provider.tool_name(&hashed_name()),
    ]
    .to_vec();
    expected.sort();
    assert_eq!(offered, expected);
    assert_ne!(
        requests[second_at[0]]["tools"],
        requests[first_at[0]]["tools"]
    );
    assert_eq!(
        requests[second_at[0]]["tools"],
        requests[second_at[1]]["tools"]
    );
    assert_append_only(
        provider.protocol(),
        &requests[second_at[0]],
        &requests[second_at[1]],
    )
    .unwrap();
    assert_eq!(
        wire_called_names(&provider, &requests[second_at[1]]),
        [provider.tool_name(READ)]
    );
    assert!(
        requests[second_at[1]]["messages"]
            .to_string()
            .contains("remote-ok-read")
    );
    assert_eq!(*project.peer.calls.lock().unwrap(), ["read"]);
    assert_eq!(project.peer.connections.load(Ordering::SeqCst), 1);
    assert_eq!(project.peer.lists.load(Ordering::SeqCst), 1);

    provider.assert_drained();
    if background {
        stop(&mut h, first.parse().unwrap()).await;
    }
    stop(&mut h, parent).await;
}

#[tokio::test]
async fn mcp_server_added_after_start_reaches_only_a_later_awaited_child() {
    for subscription in [false, true] {
        server_added_after_children_started(subscription, false).await;
    }
}

#[tokio::test]
async fn mcp_server_added_after_start_reaches_only_a_later_background_child() {
    for subscription in [false, true] {
        server_added_after_children_started(subscription, true).await;
    }
}

/// The real `delegate` tool with `background: true`, which is the entry the model
/// uses; the other background scenario creates its children through the runtime API.
fn delegate_background_worker(prompt: &str) -> Step {
    call_with(
        "delegate",
        json!({"target":{"role":"worker"},"prompt":prompt,"background":true,"interactive":true}),
    )
}

/// Text of the first user message, which is a run's prompt and so names its run.
fn first_user_message(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap_or_else(|| panic!("no user message in {request}"))
        .to_string()
}

/// Waits until `parent` and the one run that is neither `parent` nor `known` have
/// each completed a turn; the two requests that follow a background `delegate` call
/// are issued concurrently, so neither run's turn is known to end first.
async fn parent_and_new_child_turns_completed(
    receiver: &mut event_bus::EventReceiver,
    parent: RunId,
    known: &str,
) -> Vec<Event> {
    let parent = parent.to_string();
    let (mut parent_turn, mut child_turn) = (false, false);
    let mut events = vec![];
    while !(parent_turn && child_turn) {
        let event = receiver.recv().await.unwrap();
        match &event.kind {
            EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted { run_id, .. }) => {
                if *run_id == parent {
                    parent_turn = true;
                } else if run_id != known {
                    child_turn = true;
                }
            }
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                ..
            }) => {
                assert!(
                    !matches!(to, AgentRunPhase::Error | AgentRunPhase::Stopped),
                    "unexpected terminal event {event:?}"
                );
                if *to == AgentRunPhase::Done && *run_id != parent && run_id != known {
                    child_turn = true;
                }
            }
            _ => {}
        }
        events.push(event);
    }
    events
}

async fn server_added_before_a_background_delegate_call(subscription: bool) {
    let project = Project::without_server();
    let provider = Provider::new(subscription).await;
    let mut h = harness(&project, &delegating_configuration(&provider));
    let parent_config = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    // The parent and a first child, kept alive, start before any server exists.
    provider.enqueue(vec![answer()]);
    let parent = h
        .runtime
        .delegate_background(Role::Orchestrator, GOAL.into(), parent_config);
    let mut events = turn_completed(&mut h.receiver, parent).await;
    provider.enqueue(vec![answer()]);
    let first = h
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "first child", authority())
        .unwrap();
    events.extend(turn_completed(&mut h.receiver, first).await);
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(project.peer.connections.load(Ordering::SeqCst), 0);

    project.add_and_approve_server();
    provider.enqueue(vec![answer()]);
    h.runtime
        .send_message(first, "Continue after the server was added".into())
        .unwrap();
    events.extend(turn_completed(&mut h.receiver, first).await);
    assert_eq!(provider.requests().len(), 3);

    // The parent delegates through the tool. Right after the call returns, the parent
    // and the new child each issue one request from one shared script, so both are
    // plain answers and the requests are told apart by their prompt, not by order.
    provider.enqueue(vec![
        delegate_background_worker("second child"),
        answer(),
        answer(),
    ]);
    h.runtime
        .send_message(parent, "Delegate to a new child".into())
        .unwrap();
    let first_id = first.to_string();
    events.extend(parent_and_new_child_turns_completed(&mut h.receiver, parent, &first_id).await);
    provider.assert_drained();

    let requests = provider.requests();
    let parent_id = parent.to_string();
    let (mut parent_requests, mut first_requests, mut second_requests) = (vec![], vec![], vec![]);
    for request in &requests {
        let prompt = first_user_message(request);
        let group = if prompt.contains(GOAL) {
            &mut parent_requests
        } else if prompt.contains("first child") {
            &mut first_requests
        } else {
            assert!(prompt.contains("second child"), "{prompt}");
            &mut second_requests
        };
        group.push(request);
    }
    // The parent: its start, the delegating request and the one after the tool result.
    // Each Worker: its start, and for the first one the turn after the addition.
    assert_eq!(
        (
            parent_requests.len(),
            first_requests.len(),
            second_requests.len()
        ),
        (3, 2, 1)
    );
    let second = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                run_id: Some(run),
                ..
            }) if *run != parent_id && *run != first_id => Some(run.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(second.len(), 1, "{second:?}");

    // The parent and the first Worker never offer the server; every request of each
    // only appends to its run's previous one, with tools and settings unchanged.
    for (run, run_requests) in [(&parent_id, &parent_requests), (&first_id, &first_requests)] {
        for request in run_requests {
            assert!(external_tools(&provider, request).is_empty());
        }
        for pair in run_requests.windows(2) {
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            assert_append_only(provider.protocol(), pair[0], pair[1]).unwrap();
        }
        assert_usage_reuse_of(&events, run, run_requests.len());
    }
    assert!(
        parent_requests[1]["messages"]
            .to_string()
            .contains("Delegate to a new child")
    );
    assert!(
        wire_tool_names(&provider, parent_requests[0]).contains(&provider.tool_name("delegate"))
    );
    // The tool call and its result, carrying the new run's id, were appended to the
    // parent's history.
    assert_eq!(
        wire_called_names(&provider, parent_requests[2]),
        [provider.tool_name("delegate")]
    );
    assert!(
        parent_requests[2]["messages"]
            .to_string()
            .contains(&second[0])
    );

    // Only the Worker created by that call offers the three tools.
    let prefixes = [provider.tool_name("mcp__"), provider.tool_name("mcp_h__")];
    let mut offered = wire_tool_names(&provider, second_requests[0])
        .into_iter()
        .filter(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
        .collect::<Vec<_>>();
    offered.sort();
    let mut expected = [
        provider.tool_name("mcp__fixture__zebra"),
        provider.tool_name(READ),
        provider.tool_name(&hashed_name()),
    ]
    .to_vec();
    expected.sort();
    assert_eq!(offered, expected);
    assert_ne!(second_requests[0]["tools"], first_requests[0]["tools"]);
    assert_eq!(project.peer.connections.load(Ordering::SeqCst), 1);
    assert_eq!(project.peer.lists.load(Ordering::SeqCst), 1);

    stop(&mut h, second[0].parse().unwrap()).await;
    stop(&mut h, first).await;
    stop(&mut h, parent).await;
}

#[tokio::test]
async fn mcp_server_added_after_start_reaches_only_a_child_of_a_background_delegate_call() {
    for subscription in [false, true] {
        server_added_before_a_background_delegate_call(subscription).await;
    }
}
