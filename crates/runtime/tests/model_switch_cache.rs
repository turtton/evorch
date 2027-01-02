//! A chain fallback to a smaller window compacts at an explicit cache boundary, then the
//! new member's prefix is preserved across later turns (ADR 0030).
#[path = "model_switch_cache/deepseek_supplement.rs"]
mod deepseek_supplement;
#[path = "model_switch_cache/force.rs"]
mod force;
#[path = "model_switch_cache/input_selection.rs"]
mod input_selection;
#[path = "model_switch_cache/model_presets.rs"]
mod model_presets;
#[path = "model_switch_cache/permissions.rs"]
mod permissions;
mod support;
#[path = "model_switch_cache/unavailable_member.rs"]
mod unavailable_member;
use std::sync::Arc;

use config::{Config, LoadOptions};
use event_bus::{
    AgentRunPhase, CompactionEvent, CompactionReason, EventBus, EventKind, LifecycleEvent,
    ProviderEvent,
};
use mock_openai::cache_contract::{
    CacheProtocol, assert_append_only, assert_compaction_transition, assert_new_checkpoint,
};
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use routing::MapEnv;
use runtime::{ModelSource, Role, RunConfig, RuntimeComposition, compose_runtime};
use sandbox::credential::FileCredentialStore;
use serde_json::{Value, json};
use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolResult};

const PRIMARY_MODEL: &str = "mock-model";
const SMALL_MODEL: &str = "small-model";
const KEY_ENV: &str = "EVORCH_SWITCH_CACHE_KEY";
const REFUSING_MODEL: &str = "claude-opus-5-5";
const REPLACED_BASELINE: &str = "Evaluation candidate's worker instructions.";

struct Read;

#[async_trait::async_trait]
impl Tool for Read {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "required":["index"], "properties":{"index":{"type":"integer"}}})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success(
            format!("result-{}\n", input["index"]).repeat(40),
        ))
    }
}

fn read(model: &str, index: usize) -> ScriptedResponse {
    ScriptedResponse::tool_call(
        &format!("response-{index}"),
        model,
        0,
        &format!("call-{index}"),
        "read",
        [json!({"index":index}).to_string()],
    )
}

fn chat_requests(mock: &StreamingMockOpenAi) -> Vec<Value> {
    mock.recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Presets {
    None,
    Entry,
    Mixed,
    /// An evaluation candidate replaced the Worker's prompt body.
    Replaced,
}

async fn switch_preserves_current_note_and_new_prefix(
    compacts: bool,
    force_at: Option<force::ForceAt>,
    final_review: bool,
    presets: Presets,
) {
    switch_scenario(compacts, force_at, final_review, presets, false).await;
}

/// The scenario of [`switch_preserves_current_note_and_new_prefix`]; with `refusing_member`, an
/// Anthropic member that refuses the worker's temperature stands between the primary and the
/// fallback and must be passed over without a request.
async fn switch_scenario(
    compacts: bool,
    force_at: Option<force::ForceAt>,
    final_review: bool,
    presets: Presets,
    refusing_member: bool,
) {
    let (primary_model, small_model) = if presets == Presets::Mixed {
        ("gpt-6.2-sol", "claude-opus-4-6")
    } else {
        (PRIMARY_MODEL, SMALL_MODEL)
    };
    let review_storage = support::ReviewStorage::new();
    // Given: a worker chain whose primary answers two turns and then fails, and a
    // fallback whose 48K window triggers compaction of the accumulated history.
    // Keep headroom for provider-estimated input (including tool descriptions)
    // after that boundary: this tests prefix reuse, not a near-threshold retrigger.
    let old_reply = "old analysis that can be summarized ".repeat(3_000);
    let mut held_summary = force_at.map(|_| force::HeldSummary::new());
    let mut primary_script = vec![
        ScriptedResponse::tool_call(
            "note",
            primary_model,
            0,
            "note",
            "working_note_write",
            [json!({"body":"Switch finding with original evidence references"}).to_string()],
        ),
        read(primary_model, 0),
        ScriptedResponse::text_stream("reply", primary_model, [old_reply.as_str()]),
    ];
    let mut small_script = Vec::new();
    if force_at == Some(force::ForceAt::ManualCompaction) {
        primary_script.extend([
            held_summary.as_ref().unwrap().script(primary_model),
            read(primary_model, 1),
            ScriptedResponse::text_stream("reply", primary_model, ["done"]),
        ]);
    } else {
        if let Some(summary) = &held_summary {
            small_script.push(summary.script(small_model));
        }
        small_script.extend([
            read(small_model, 1),
            ScriptedResponse::text_stream("reply", small_model, ["done"]),
        ]);
    }
    let primary = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        primary_script,
        vec![primary_model.into()],
    );
    let small =
        StreamingMockOpenAi::spawn_with_prompt_cache_models(small_script, vec![small_model.into()]);
    // Only its model list is served: it must never be sent a request. The list says the model
    // always thinks (adaptive thinking that cannot be disabled), which is why it takes only the
    // default temperature.
    let refusing = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": REFUSING_MODEL,
                "display_name": REFUSING_MODEL,
                "capabilities": {
                    "effort": {"supported": true, "low": {"supported": true},
                        "medium": {"supported": true}, "high": {"supported": true}},
                    "thinking": {"supported": true, "types": {
                        "adaptive": {"supported": true},
                        "enabled": {"supported": false},
                        "disabled": {"supported": false},
                    }},
                },
            }],
            "has_more": false,
        })))
        .mount(&refusing)
        .await;
    let (refusing_sections, refusing_route) = if refusing_member {
        (
            format!(
                r#"
[providers.refusing]
type = "anthropic"
base_url = "{}"
api_key_env = "{KEY_ENV}"
models = [{{ id = "{REFUSING_MODEL}", enabled = true }}]
default_model = "{REFUSING_MODEL}"
[[routing.routes.refusing]]
profile = "refusing"
"#,
                refusing.uri()
            ),
            r#"{ route = "refusing" }, "#,
        )
    } else {
        (String::new(), "")
    };
    // Release the gate before the mock server can join its worker during unwinding.
    let mut held_summary = held_summary.take();
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(directory.path().join(config::PROJECT_CONFIG_DIR)).unwrap();
    std::fs::write(
        config::project_main_config_path(directory.path()),
        format!(
            r#"
version = 3
[providers.primary]
type = "openai-compatible"
base_url = "{primary}"
api_key_env = "{KEY_ENV}"
models = [{{ id = "{primary_model}", enabled = true, preset = "primary-output" }}]
default_model = "{primary_model}"
[providers.small]
type = "openai-compatible"
base_url = "{small}"
api_key_env = "{KEY_ENV}"
models = [{{ id = "{small_model}", enabled = true, metadata_source = "manual", context_window = {target_window}, preset = "small-output" }}]
default_model = "{small_model}"
[model_presets.primary-output]
max_output_tokens = 32768
[model_presets.small-output]
max_output_tokens = 16384
[[routing.routes.primary]]
profile = "primary"
[[routing.routes.small]]
profile = "small"
{refusing_sections}
[agents.worker]
models = [{{ route = "primary" }}, {refusing_route}{{ route = "small" }}]
[compaction]
context_window_tokens = 1000000
threshold = 0.5
keep_recent_tokens = 1
max_summary_bytes = 256
summarizer = "{summarizer}"
summary_idle_timeout_secs = 60
"#,
            primary = primary.base_url(),
            small = small.base_url(),
            target_window = if compacts { 48_000 } else { 1_000_000 },
            summarizer = if held_summary.is_some() { "model" } else { "structural" },
        ),
    )
    .unwrap();
    let mut config = Config::load(&LoadOptions {
        project_dir: Some(directory.path().into()),
        user_config_dir: Some(directory.path().join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    if refusing_member {
        // The Anthropic member thinks on every request, so it takes only the default temperature.
        config.agents.worker.base.generation.temperature = Some(0.2);
    }
    let user_config_dir = directory.path().join("empty-user-config");
    let preset_dir = user_config_dir.join("presets");
    if presets == Presets::Entry {
        std::fs::create_dir_all(&preset_dir).unwrap();
        std::fs::write(
            preset_dir.join("entry-a.md"),
            "First member instructions.\n",
        )
        .unwrap();
        std::fs::write(
            preset_dir.join("entry-b.md"),
            "Second member instructions.\n",
        )
        .unwrap();
        config.agents.worker.base.models[0].preset = Some("entry-a".into());
        config.agents.worker.base.models[1].preset = Some("entry-b".into());
    }
    if presets == Presets::Replaced {
        let body = config::PromptBody::new(REPLACED_BASELINE.into(), config::PromptSource::Inline);
        config.eval_candidate = Some(Arc::new(config::EvalCandidate {
            prompts: config::PromptOverrides {
                roles: [("worker".into(), body)].into(),
                ..Default::default()
            },
        }));
    }
    config.model_tool_descriptions.insert(
        "primary".into(),
        [(
            primary_model.into(),
            [(
                "working_note_read".into(),
                "Keep the entry model description".into(),
            )]
            .into(),
        )]
        .into(),
    );
    config.model_tool_descriptions.insert(
        "small".into(),
        [(
            small_model.into(),
            [(
                "working_note_read".into(),
                "Do not reselect on fallback".into(),
            )]
            .into(),
        )]
        .into(),
    );
    let bus = Arc::new(EventBus::new(1024));
    let storage_config = storage::StorageConfig {
        db_path: directory.path().join("switch-notes.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let mut receiver = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Read)).unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(user_config_dir),
        config: &config,
        bus,
        executor: Arc::new(executor),
        credential_store: Arc::new(
            FileCredentialStore::open(directory.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap())
    .with_compaction(config.compaction.clone());
    // The new member is still told the allowed directory in System, never by a restatement.
    // That the switch keeps the permission itself is proved by execution in `permissions.rs`.
    let root = directory.path().canonicalize().unwrap();
    let shared = root.join("shared");
    std::fs::create_dir(&shared).unwrap();
    runtime.set_project_root(root.clone()).unwrap();
    runtime.set_project_allowed_directories(root, vec![shared.clone()]);
    let (role, review_basis) = if final_review {
        (
            Role::Reviewer,
            Some(runtime::ReviewBasis {
                worker: runtime::RunId::new(1),
                models: vec![
                    config::ChainEntryConfig::route("primary"),
                    config::ChainEntryConfig::route("small"),
                ],
            }),
        )
    } else {
        (Role::Worker, None)
    };
    let run = runtime.delegate_background(
        role,
        "Preserve this original goal".into(),
        RunConfig {
            interactive: true,
            review_basis,
            ..Default::default()
        },
    );
    let mut events = Vec::new();
    let mut through = async |phase: AgentRunPhase| loop {
        let event = receiver.recv().await.unwrap();
        let reached = match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) if run_id == &run.to_string() => {
                if matches!(
                    to,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                ) {
                    assert_eq!(*to, phase, "unexpected terminal phase: {reason:?}");
                }
                *to == phase
            }
            _ => false,
        };
        events.push(event);
        if reached {
            break;
        }
    };
    through(AgentRunPhase::Waiting).await;
    let record_before = runtime
        .run_context_view(run)
        .unwrap()
        .expect("the run's persisted context before the switch");
    if presets == Presets::Entry {
        std::fs::write(
            preset_dir.join("entry-a.md"),
            "Different instructions for a new run",
        )
        .unwrap();
        std::fs::remove_file(preset_dir.join("entry-b.md")).unwrap();
    }
    if force_at.is_some() {
        runtime
            .bind_thread_root("force-checkpoint-test", run)
            .unwrap();
    }
    if force_at == Some(force::ForceAt::ManualCompaction) {
        runtime.compact(run).unwrap();
    }
    // When: the next turn fails over to the small member.
    review_storage.attach(&runtime);
    runtime
        .send_message(run, "Continue after this boundary".into())
        .unwrap();
    if let Some(summary) = &mut held_summary {
        summary
            .force_through_committed_safe_point(&runtime, run)
            .await;
    }
    through(AgentRunPhase::Done).await;
    if refusing_member {
        // The member that refuses the settings is never sent anything and is passed over with
        // its reason shown; the failure of the primary (after its send) shows none.
        assert!(
            refusing
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|request| request.method.as_str() != "POST"),
            "the refusing member received no request"
        );
        let fallbacks: Vec<_> = events
            .iter()
            .filter(|event| {
                matches!(
                    &event.kind,
                    EventKind::Provider(ProviderEvent::FallbackTriggered { .. })
                )
            })
            .collect();
        let details: Vec<_> = fallbacks
            .iter()
            .map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::FallbackTriggered {
                    from_provider,
                    to_provider,
                    failure,
                    detail,
                    ..
                }) => (
                    from_provider.as_str(),
                    to_provider.as_str(),
                    *failure,
                    detail.clone(),
                ),
                _ => unreachable!(),
            })
            .collect();
        let [first, second] = details.as_slice() else {
            panic!("two fallbacks expected: {details:?}");
        };
        assert_eq!((first.0, first.1, &first.3), ("primary", "refusing", &None));
        assert_eq!(
            (second.0, second.1, second.2),
            ("refusing", "small", event_bus::ProviderFailureKind::Other)
        );
        assert!(
            second
                .3
                .as_deref()
                .is_some_and(|text| text.contains("default temperature")),
            "{second:?}"
        );
        let row = storage::history::rows::committed(&fallbacks[1].kind, false, None)
            .expect("the fallback is a transcript row");
        let text: String = row.parts.into_iter().map(|(text, _)| text).collect();
        assert!(text.contains("default temperature"), "{text}");
    }
    // Then: one model-switch compaction precedes the first request to the new member.
    let checkpoints = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Compaction(CompactionEvent::Compacted {
                reason,
                checkpoint_id,
                ..
            }) => Some((*reason, checkpoint_id.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    let token_estimates: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Compaction(CompactionEvent::Compacted {
                reason,
                estimated_tokens_before,
                estimated_tokens_after,
                context_window_tokens,
                ..
            }) => Some((
                reason,
                estimated_tokens_before,
                estimated_tokens_after,
                context_window_tokens,
            )),
            _ => None,
        })
        .collect();
    if force_at == Some(force::ForceAt::ManualCompaction) {
        assert!(matches!(&checkpoints[..], [(CompactionReason::Manual, _)]));
        let agent_requests: Vec<_> = chat_requests(&primary)
            .into_iter()
            .filter(|request| {
                request["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
            })
            .collect();
        assert_eq!(agent_requests.len(), 5);
        assert_compaction_transition(
            CacheProtocol::OpenAi,
            &agent_requests[2],
            &agent_requests[3],
            &checkpoints[0].1,
        )
        .unwrap();
        assert_append_only(
            CacheProtocol::OpenAi,
            &agent_requests[3],
            &agent_requests[4],
        )
        .unwrap();
        let usage = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    input_tokens,
                    cache_read_tokens,
                    purpose: Some(event_bus::RequestPurpose::Agent),
                    ..
                }) => Some((*input_tokens, *cache_read_tokens)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(usage.len(), 5);
        assert!(usage[4].1 >= usage[3].0);
        // The diagnosis agrees with the independent wire assertions above: the request after
        // the compaction is the one explained boundary, and the next one is ordinary.
        let diagnoses = support::agent_diagnoses(&events);
        assert_eq!(diagnoses.len(), 5, "{diagnoses:?}");
        let after_compaction = diagnoses[3].as_ref().unwrap();
        assert_eq!(
            after_compaction.outcome,
            event_bus::CacheInputOutcome::Expected
        );
        assert_eq!(
            after_compaction.boundaries,
            [event_bus::CacheBoundary::Compaction]
        );
        assert_eq!(
            after_compaction.changed,
            [event_bus::CacheInputComponent::History]
        );
        assert_eq!(
            diagnoses[4].as_ref().unwrap().outcome,
            event_bus::CacheInputOutcome::Stable
        );
        assert_eq!(primary.remaining_scripts(), 0);
        return;
    }
    let small_agent_requests = || {
        chat_requests(&small).into_iter().filter(|request| {
            request["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty())
        })
    };
    assert_eq!(
        checkpoints.len(),
        usize::from(compacts),
        "{token_estimates:?}"
    );
    if compacts {
        let (_, before, after, window) = token_estimates[0];
        assert!(*before > window / 2, "fixture must trigger the boundary");
        assert!(*after < window / 2, "fixture must leave room for reuse");
    }
    for request in chat_requests(&primary)
        .into_iter()
        .chain(small_agent_requests())
    {
        let tool = request["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["function"]["name"] == "working_note_read")
            .unwrap();
        assert_eq!(
            tool["function"]["description"],
            "Keep the entry model description"
        );
    }
    let before = chat_requests(&primary);
    let after: Vec<_> = small_agent_requests().collect();
    assert_eq!(after.len(), 2);
    for request in &before {
        assert_eq!(request["max_tokens"], 32_768);
    }
    for request in &after {
        assert_eq!(request["max_tokens"], 16_384);
    }
    for pair in before.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    // The primary and the fallback serve different models, so the first request to the
    // fallback may be rebuilt (AGENTS.md "Role-chain model switch") and is not compared with
    // the primary's last one. The new member's frozen preset is the one fixed at run start.
    let last_primary = before.last().unwrap();
    let new_system = after[0]["messages"][0]["content"].as_str().unwrap();
    if presets == Presets::Replaced {
        // The replaced body is not one of the member-dependent sections: both members get it.
        for request in before.iter().chain(&after) {
            let system = request["messages"][0]["content"].as_str().unwrap();
            assert_eq!(system.matches(REPLACED_BASELINE).count(), 1, "{system}");
        }
    }
    if matches!(presets, Presets::Entry | Presets::Mixed) {
        let (old, new) = match presets {
            Presets::Entry => (
                "\n\nFirst member instructions.".to_owned(),
                "\n\nSecond member instructions.",
            ),
            Presets::Mixed => (
                format!(
                    "\n\n{}",
                    config::PresetStore::resolve("role-reviewer-gpt", None)
                        .unwrap()
                        .trim_end()
                ),
                "",
            ),
            Presets::None | Presets::Replaced => unreachable!(),
        };
        let old_system = last_primary["messages"][0]["content"].as_str().unwrap();
        assert_eq!(old_system.matches(&old).count(), 1);
        assert!(!new_system.contains(&old));
        if !new.is_empty() {
            assert_eq!(new_system.matches(new.trim()).count(), 1);
        }
    }
    if compacts {
        // The switch's re-summary is the one new checkpoint the new member gets.
        let (reason, checkpoint_id) = &checkpoints[0];
        assert_eq!(*reason, CompactionReason::ModelSwitch);
        assert_new_checkpoint(
            CacheProtocol::OpenAi,
            last_primary,
            &after[0],
            checkpoint_id,
        )
        .unwrap();
    }
    // What the switch keeps: no call is dispatched again, the run's own record keeps the calls
    // completed before it as they were, and the new member's prefix is reused (wire and mock
    // cache).
    support::assert_no_tool_call_redispatched(&events);
    let record = runtime
        .run_context_view(run)
        .unwrap()
        .expect("the run's persisted context");
    support::assert_host_record_keeps_calls(
        &record_before.messages,
        &record.messages,
        &["note", "call-0"],
    );
    // The whole conversation stored before the switch, the user's and the assistant's words
    // included, stays the unchanged start of the record whether or not the switch compacted:
    // a re-summary only changes what the new member is sent.
    let conversation = |messages: &[providers::Message]| -> Vec<providers::Message> {
        messages
            .iter()
            .filter(|message| message.role != providers::Role::System)
            .cloned()
            .collect()
    };
    let (kept, now) = (
        conversation(&record_before.messages),
        conversation(&record.messages),
    );
    let says = |role: providers::Role, wanted: &str| {
        kept.iter().any(|message| {
            message.role == role
                && message.content.iter().any(|block| {
                    matches!(block, providers::ContentBlock::Text { text } if text.contains(wanted))
                })
        })
    };
    assert!(says(providers::Role::User, "Preserve this original goal"));
    assert!(says(providers::Role::Assistant, &old_reply));
    if let Some(at) = (0..kept.len()).find(|&i| now.get(i) != Some(&kept[i])) {
        panic!(
            "stored message {at} of {} changed or was lost at the switch: {:?} became {:?}",
            kept.len(),
            kept[at].role,
            now.get(at).map(|message| message.role)
        );
    }
    assert_append_only(CacheProtocol::OpenAi, &after[0], &after[1]).unwrap();
    let note_blocks = |request: &Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"].to_string().contains("[working-note]")
            })
            .count()
    };
    assert_eq!(note_blocks(before.last().unwrap()), 0);
    assert_eq!(note_blocks(&after[0]), 1);
    assert_eq!(note_blocks(&after[1]), 1);
    assert!(
        after[0]["messages"]
            .to_string()
            .contains("Switch finding with original evidence references")
    );
    let listed = format!("* {} (read-write)", shared.display());
    let restatements = |request: &Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"]
                        .to_string()
                        .contains("[workspace update] Current allowed directories")
            })
            .count()
    };
    assert!(
        before[0]["messages"][0]["content"]
            .to_string()
            .contains(&listed)
    );
    for request in &after {
        assert!(
            request["messages"][0]["content"]
                .to_string()
                .contains(&listed),
            "the new member's System still lists the allowed directory"
        );
    }
    assert_eq!(restatements(before.last().unwrap()), 0);
    assert_eq!(restatements(&after[0]), 0);
    assert_eq!(restatements(&after[1]), 0);
    let usage = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                profile,
                input_tokens,
                cache_read_tokens,
                purpose: Some(event_bus::RequestPurpose::Agent),
                ..
            }) if profile.as_deref() == Some("small") => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usage.len(), 2);
    if force_at.is_none() {
        assert_eq!(usage[0].1, 0, "the new member starts cold");
    } else {
        // The same mock backend has just served the summary request. Its
        // independently derived common prefix is not an agent history hit.
        assert!(
            usage[0].1 < usage[0].0,
            "unexpected full cache hit: {usage:?}"
        );
    }
    assert!(
        usage[1].1 >= usage[0].0,
        "the new prefix is reused: {usage:?}"
    );
    // The first request to the new member is the one explained RoleChain boundary (the switch
    // compaction and the preset or tool changes ride on it); nothing before it or after it is
    // flagged, and the failed attempts that retried the same input repeat one verdict.
    let diagnoses: Vec<_> = support::agent_diagnoses(&events)
        .into_iter()
        .map(|diagnosis| diagnosis.expect("every Agent request is diagnosed"))
        .collect();
    let switch = diagnoses
        .iter()
        .position(|d| d.outcome == event_bus::CacheInputOutcome::Expected)
        .expect("one explained boundary");
    assert_eq!(
        diagnoses[switch].boundaries,
        [event_bus::CacheBoundary::RoleChain]
    );
    assert!(diagnoses[switch].unexplained.is_empty());
    assert_eq!(switch, diagnoses.len() - 2, "{diagnoses:?}");
    assert_eq!(
        diagnoses[0].outcome,
        event_bus::CacheInputOutcome::Incomparable
    );
    for diagnosis in diagnoses[1..switch].iter().chain(&diagnoses[switch + 1..]) {
        assert_eq!(
            diagnosis.outcome,
            event_bus::CacheInputOutcome::Stable,
            "{diagnoses:?}"
        );
    }
    assert_eq!(primary.remaining_scripts() + small.remaining_scripts(), 0);
}

#[tokio::test]
async fn fallback_to_a_smaller_window_compacts_once_then_preserves_the_new_prefix() {
    switch_preserves_current_note_and_new_prefix(true, None, false, Presets::None).await;
}

#[tokio::test]
async fn fallback_without_compaction_presents_current_note_then_preserves_the_new_prefix() {
    switch_preserves_current_note_and_new_prefix(false, None, false, Presets::None).await;
}

#[tokio::test]
async fn final_review_fallback_reuses_its_new_prefix_with_and_without_compaction() {
    for compacts in [false, true] {
        switch_preserves_current_note_and_new_prefix(compacts, None, true, Presets::None).await;
    }
}

#[tokio::test]
async fn frozen_entry_preset_changes_only_at_the_model_switch_boundary() {
    for compacts in [false, true] {
        switch_preserves_current_note_and_new_prefix(compacts, None, false, Presets::Entry).await;
    }
}

#[tokio::test]
async fn fallback_keeps_a_replaced_prompt_and_reuses_the_new_prefix() {
    for compacts in [false, true] {
        switch_preserves_current_note_and_new_prefix(compacts, None, false, Presets::Replaced)
            .await;
    }
}

#[tokio::test]
async fn mixed_reviewer_chain_uses_bundled_default_only_on_gpt() {
    switch_preserves_current_note_and_new_prefix(false, None, true, Presets::Mixed).await;
}

// Given: a chain [primary, refusing, small] in which the middle member (an always-thinking
//        Anthropic model) refuses the worker's temperature
// When: the primary fails after answering two turns
// Then: the refusing member gets no request, the run moves to small with one explained boundary
//       (compaction included), the refusal is shown on the fallback, and the new prefix is reused
#[tokio::test]
async fn a_member_that_refuses_its_settings_is_passed_over_and_the_new_prefix_is_preserved() {
    for compacts in [false, true] {
        switch_scenario(compacts, None, false, Presets::None, true).await;
    }
}
