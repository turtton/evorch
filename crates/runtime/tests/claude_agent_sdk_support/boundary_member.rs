//! ADR 0048 1B-b2 7a (P1): the product moves a run to the next role-chain member of the same SDK
//! profile between two completed turns, through the real routing factory, runtime and agent
//! loop, the pinned bundle and the offline mock.
//!
//! The transition is a real one, not a failed request: the worker chain the run started with
//! (`sonnet` then `opus`, each with its own frozen instruction preset) is reconfigured live so
//! that the member the run is pinned to is no longer in it. The router moves the pin, the agent
//! loop prepares the switch and declares the member boundary, and the SDK client resumes the
//! run's own confirmed copy under the new member's model and frozen instructions, on the same
//! SDK session ID and without a `/model` command. A mid-turn fallback does not stand in for it.
use super::{
    Executed, MODEL, PROFILE, READ, Rig, bundle_dir, compose_model, config_with, host_tools, mock,
    sdk_profile_on, until_phase,
};
use event_bus::{AgentRunPhase, EventBus, EventKind, ProviderEvent, ToolEvent};
use providers::provider::claude_agent_sdk::install_host_services;
use runtime::{AgentRuntime, Role, RunConfig, compose::SwitchableModel};
use sandbox::SpawnLedger;
use serde_json::{Value, json};
use std::sync::Arc;
use tools::ToolExecutor;

use super::boundary::OPUS;
use super::continuity;

const SONNET_PRESET: &str = "MEMBER-SONNET-INSTRUCTIONS: the first member answers tersely.";
const OPUS_PRESET: &str = "MEMBER-OPUS-INSTRUCTIONS: the second member answers in full.";
const SONNET_ENTRY: &str = "member-sonnet";
const OPUS_ENTRY: &str = "member-opus";

fn configure(config: &mut config::Config, chain: &[(&str, &str)]) {
    config
        .providers
        .get_mut(PROFILE)
        .unwrap()
        .models
        .push(config::ModelEntryConfig::enabled(OPUS));
    let mut second = config.routing.routes["worker"][0].clone();
    second.model = Some(OPUS.into());
    config.routing.routes.insert("opus".into(), vec![second]);
    config.agents.worker.base.models = chain
        .iter()
        .map(|(route, preset)| {
            let mut entry = config::ChainEntryConfig::route(*route);
            entry.preset = Some((*preset).into());
            entry
        })
        .collect();
}

/// The system blocks of a request that carry a member's instruction preset.
fn preset_blocks(request: &mock::Recorded, marker: &str) -> Vec<String> {
    request.body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .filter(|text| text.contains(marker))
        .map(str::to_owned)
        .collect()
}

fn session_binding(rig: &Rig, run: runtime::RunId) -> Value {
    let copy = rig.copy_of(run).expect("the run's copy exists");
    serde_json::from_slice(&std::fs::read(copy.join("binding.json")).unwrap()).unwrap()
}

fn tool_result_text(request: &mock::Recorded) -> Vec<(String, String)> {
    request
        .tool_results
        .iter()
        .map(|result| (result.id.clone(), result.text.trim_end().to_owned()))
        .collect()
}

pub async fn product_member_switch() {
    let mock = mock::Mock::start().await;
    let dir = test_socket_dir::SplitDir::new();
    let ca = dir.sockets().join("mock-ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let work_base = dir.sockets().join("sdk");
    install_host_services(ledger.clone(), &work_base).unwrap();
    let bus = Arc::new(EventBus::new(2048));
    let presets = tempfile::tempdir().unwrap();
    std::fs::create_dir(presets.path().join("presets")).unwrap();
    for (name, body) in [(SONNET_ENTRY, SONNET_PRESET), (OPUS_ENTRY, OPUS_PRESET)] {
        std::fs::write(
            presets.path().join("presets").join(format!("{name}.md")),
            body,
        )
        .unwrap();
    }
    let mut started = config_with(sdk_profile_on(&mock, ca.clone(), bundle_dir()));
    configure(
        &mut started,
        &[("worker", SONNET_ENTRY), ("opus", OPUS_ENTRY)],
    );
    // The same profile, account and models; the member the run is pinned to is gone.
    let mut reconfigured = config_with(sdk_profile_on(&mock, ca, bundle_dir()));
    configure(&mut reconfigured, &[("opus", OPUS_ENTRY)]);

    let live = Arc::new(SwitchableModel::new(
        compose_model(&started, &bus).expect("the SDK profile composes"),
    ));
    let executed = Arc::new(Executed::default());
    let mut executor = ToolExecutor::new(bus.clone());
    for tool in host_tools(&executed) {
        executor.register(tool).unwrap();
    }
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(executor), live.clone())
        .with_config_prompts(&runtime::CatalogBuildInput {
            config: &started,
            user_presets_dir: Some(presets.path()),
            available_agents: &[],
            available_skills: &[],
        })
        .expect("the product prompt catalog builds");
    let rig = Rig {
        runtime,
        bus: bus.clone(),
        mock,
        ledger,
        executed,
        dir,
        work_base,
        db: None,
        bundle: bundle_dir(),
    }
    .with_storage();
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();

    let old_text = format!(
        "P1-O-old {} [call-tool:{READ}:{{\"path\":\"fixture\"}}]",
        "old member session content. ".repeat(100)
    );
    let run = rig
        .runtime
        .delegate_chat(
            "p1-member",
            Role::Worker,
            old_text,
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    let before = session_binding(&rig, run);
    assert_eq!(before["model"], MODEL);
    assert!(before["transition"].is_null());
    assert_eq!(rig.mock.requests().len(), 2, "O: the call and its result");

    // The reconfiguration is not a request: nothing reaches the SDK or the model for it.
    live.replace(compose_model(&reconfigured, &rig.bus).expect("the SDK profile composes"));
    assert_eq!(rig.mock.requests().len(), 2);

    let turns = [
        (
            "B",
            format!(
                "P1-B-first on the next member. {}",
                "new member session content. ".repeat(100)
            ),
        ),
        ("F", "P1-F-follow-up on the next member".to_owned()),
        ("N", "P1-N-the next normal turn".to_owned()),
    ];
    for (_, text) in &turns {
        rig.runtime.send_message(run, text.clone()).unwrap();
        until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    }
    let after = session_binding(&rig, run);

    let wire = rig.mock.requests();
    assert_eq!(wire.len(), 5, "O (two requests), B, F and N");
    let (o_call, o_result, b, f, n) = (&wire[0], &wire[1], &wire[2], &wire[3], &wire[4]);
    assert_eq!(
        wire.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(),
        [MODEL, MODEL, OPUS, OPUS, OPUS],
        "the member's model is the SDK session's own, from its start"
    );

    // The frozen instructions: each request carries its member's preset once, and the member
    // moved only that part.
    for request in [o_call, o_result] {
        assert_eq!(preset_blocks(request, SONNET_PRESET).len(), 1);
        assert!(preset_blocks(request, OPUS_PRESET).is_empty());
    }
    let old_system = &preset_blocks(o_result, SONNET_PRESET)[0];
    for request in [b, f, n] {
        assert!(preset_blocks(request, SONNET_PRESET).is_empty());
        assert_eq!(
            preset_blocks(request, OPUS_PRESET),
            [old_system.replace(SONNET_PRESET, OPUS_PRESET)],
            "the frozen member preset changed, nothing else of the instructions"
        );
    }

    // The old history and its tool pair, in order, under the same call ID.
    let old_history = continuity::host_messages(o_result);
    for request in [b, f, n] {
        assert!(
            continuity::host_messages(request).starts_with(&old_history),
            "the earlier turns are an ordered prefix"
        );
        assert_eq!(continuity::catalog(request), continuity::catalog(o_result));
        let results = tool_result_text(request);
        assert_eq!(
            results.len(),
            1,
            "the one tool result is the one of O, not a second one"
        );
        assert_eq!(results[0].0, "toolu_mock1a");
        assert!(
            results[0].1.starts_with("contents of fixture"),
            "{results:?}"
        );
    }
    assert!(continuity::message_ids(b).starts_with(&continuity::message_ids(o_result)));
    for (request, (_, text)) in [b, f, n].into_iter().zip(&turns) {
        assert!(
            request.last_user_text.contains(text.trim()),
            "{}",
            request.last_user_text
        );
        // No `/model` command: the member change is the session's start, not a command.
        let all = request.body["messages"].to_string();
        assert!(
            !all.contains("/model") && !all.contains("local-command"),
            "{all}"
        );
    }

    // The same run, the same SDK session: resumed in place on its own copy.
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["model"], OPUS);
    assert_ne!(after["system_digest"], before["system_digest"]);
    assert_eq!(after["catalog_digest"], before["catalog_digest"]);
    assert_eq!(after["pending"], json!([]));
    let transition = &after["transition"];
    assert_eq!(transition["method"], "resume_new_member");
    assert_eq!(transition["reasons"], json!(["member"]));
    assert_eq!(transition["session_id"], before["session_id"]);
    assert_eq!(transition["old_model"], MODEL);
    assert_eq!(transition["new_model"], OPUS);
    assert_eq!(transition["old_system_digest"], before["system_digest"]);
    assert_eq!(transition["new_system_digest"], after["system_digest"]);
    assert_eq!(
        transition["old_catalog_digest"],
        transition["new_catalog_digest"]
    );

    // What the user is told, and what the model is not: one diagnostic, never in the input.
    let (events, lag) = evidence.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was missed");
    let mut boundary_notes = Vec::new();
    let mut started_calls = 0;
    for event in events {
        match event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY =>
            {
                boundary_notes.push(diagnostic.detail);
            }
            EventKind::Tool(ToolEvent::ToolStarted { .. }) => started_calls += 1,
            EventKind::Provider(
                ProviderEvent::FallbackTriggered { .. } | ProviderEvent::RequestFailed { .. },
            ) => panic!("the switch is a route change between turns, not a failed request"),
            _ => {}
        }
    }
    assert_eq!(boundary_notes.len(), 1, "{boundary_notes:?}");
    assert!(boundary_notes[0].contains("resumed in place for member"));
    assert!(boundary_notes[0].contains(&before["session_id"].as_str().unwrap().to_owned()));
    assert!(
        wire.iter()
            .all(|r| !r.body.to_string().contains("resumed in place"))
    );
    // Nothing ran again: the one call is O's, and no callback came after the switch.
    assert_eq!(started_calls, 1);
    assert_eq!(
        rig.executed.calls(),
        [(READ.to_owned(), json!({"path":"fixture"}))]
    );

    // F -> N reuses the whole previous input of the session; a hit on the shared preamble and
    // catalog alone does not pass.
    assert!(
        n.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= f.prompt_bytes,
        "N reused {} of F's {} input bytes",
        n.cached_bytes,
        f.prompt_bytes
    );
    assert!(f.prompt_bytes > 3000 && n.cached_bytes > 3000);

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}
