#![cfg(target_os = "linux")]
//! The reasoning effort of the Claude Agent SDK backend (ADR 0048): judged once per launch from
//! what the launched Claude Code reports for its model, refused before anything is written to
//! the session, and continued in the same run when nothing of the run was ever sent. The SDK
//! runs against the pinned bundle and the offline loopback mock; nothing leaves the machine, and
//! no test here waits on a clock.
mod claude_agent_sdk_support;

use claude_agent_sdk_support::no_boundary::stored;
use claude_agent_sdk_support::*;
use event_bus::{AgentRunPhase, Event, EventKind};
use providers::provider::claude_agent_sdk::{
    EffortOverrideTarget, STOP_UNCONFIRMED_TAG, override_ready_efforts_for_tests,
};
use runtime::{ModelPreference, ModelPreferenceUpdate, RunConfig, RunId};
use serde_json::{Value, json};

fn explicit(effort: Option<&str>) -> ModelPreference {
    ModelPreference {
        profile: PROFILE.into(),
        model: Some(MODEL.into()),
        reasoning_effort: effort.map(str::to_owned),
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

/// A chat of the worker role whose selection asks for `effort`.
fn chat_with(rig: &Rig, name: &str, prompt: &str, effort: Option<&str>) -> RunId {
    rig.runtime
        .delegate_chat(
            name,
            runtime::Role::Worker,
            prompt.to_owned(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                model_preference: Some(explicit(effort)),
                ..Default::default()
            },
        )
        .expect("the chat starts")
}

/// The last reason of an Error end among `events`.
fn last_error_reason(events: &[Event]) -> String {
    events
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error,
                reason,
                ..
            }) => reason.clone(),
            _ => None,
        })
        .expect("the run ended in the error phase")
}

/// What a launch's report says when the model takes no effort at all.
fn reports_no_effort() -> Option<Value> {
    Some(json!([{"value": MODEL, "resolved": null, "effort": {"supports": false, "levels": null}}]))
}

fn descriptor(rig: &Rig, run: RunId) -> Value {
    serde_json::from_str(&stored(rig, run).config_json).unwrap()
}

/// The saved record of a refused first SDK request, when the run's snapshot carries one.
fn record_of(rig: &Rig, run: RunId) -> Option<Value> {
    descriptor(rig, run)
        .get("sdk_unsent_first")
        .filter(|record| !record.is_null())
        .cloned()
}

fn forge_descriptor(rig: &Rig, run: RunId, edit: impl FnOnce(&mut Value)) {
    let mut record = stored(rig, run);
    let mut config: Value = serde_json::from_str(&record.config_json).unwrap();
    edit(&mut config);
    record.config_json = serde_json::to_string(&config).unwrap();
    rig.db
        .as_ref()
        .unwrap()
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

fn forge_messages(rig: &Rig, run: RunId, edit: impl FnOnce(&mut Vec<Value>)) {
    let mut record = stored(rig, run);
    let mut messages: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
    edit(&mut messages);
    record.messages_json = serde_json::to_string(&messages).unwrap();
    rig.db
        .as_ref()
        .unwrap()
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

/// Continues `run` with `text`, asking for `effort`, on the rig's own runtime.
fn continue_with(
    rig: &Rig,
    run: RunId,
    text: &str,
    effort: Option<&str>,
) -> Result<RunId, runtime::RuntimeError> {
    rig.runtime.continue_goal_with_model_update(
        run,
        text.into(),
        RunConfig::default(),
        ModelPreferenceUpdate::explicit(explicit(effort)),
    )
}

/// A chat of `none` that ended in the synchronous refusal, with its record saved.
async fn refused_chat(rig: &Rig, name: &str) -> (RunId, event_bus::EventReceiver) {
    let mut events = rig.bus.subscribe();
    let run = chat_with(rig, name, "first question", Some("none"));
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;
    assert!(rig.mock.requests().is_empty(), "nothing was sent");
    (run, events)
}

/// The heading of the notice a run recovered from an unanswered first request is given.
const FIRST_REQUEST_HEADING: &str = "## 最初の要求（結果不明・重複の可能性）";

/// The text blocks of a request's messages, in order.
fn wire_texts(request: &mock::Recorded) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = map.get("text").and_then(Value::as_str)
                {
                    out.push(text.to_owned());
                }
                map.values().for_each(|inner| walk(inner, out));
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&request.body["messages"], &mut out);
    out
}

/// The run was continued as one whose first SDK request got no adopted answer: the `sent`-th
/// request carries the goal and each of `inputs` once, after one notice of possible duplicates,
/// with the last input last. The run is then stopped.
async fn assert_recovered_unanswered(
    runtime: &runtime::AgentRuntime,
    events: &mut event_bus::EventReceiver,
    rig: &Rig,
    run: RunId,
    sent: usize,
    inputs: &[&str],
) {
    until_phase(events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), sent);
    let text = wire_texts(&requests[sent - 1]).join("\n");
    for needle in ["first question", FIRST_REQUEST_HEADING]
        .into_iter()
        .chain(inputs.iter().copied())
    {
        assert_eq!(text.matches(needle).count(), 1, "{needle} once: {text}");
    }
    assert!(text.trim_end().ends_with(inputs.last().unwrap()), "{text}");
    runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// A run refused on its effort never launched a session, so nothing records that an old session
/// stopped: the message is refused with nothing sent until the user confirms it with Continue.
async fn confirm_the_unrecorded_stop(
    runtime: &runtime::AgentRuntime,
    events: &mut event_bus::EventReceiver,
    rig: &Rig,
    run: RunId,
) {
    let reason = loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Error,
            reason: Some(reason),
            ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            break reason.clone();
        }
    };
    assert!(reason.contains(STOP_UNCONFIRMED_TAG), "{reason}");
    rig.settle().await;
    assert!(rig.mock.requests().is_empty(), "nothing was sent");
    let observation = runtime.observe_chat_resume(run).confirming_stop();
    runtime
        .resume_chat_observed(run, RunConfig::default(), observation)
        .unwrap();
}

// Given: a chat refused on its effort before anything was sent, and the record its Error end saved
// When: the record is forged (another run, another history digest, another version, a history
//       that grew, a damaged value) or removed, and the run is continued with a valid effort
// Then: none is trusted as proof that nothing was sent: each is continued as a run whose first
//       SDK request got no answer, with its inputs marked as possible duplicates
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_is_not_of_this_very_history_is_not_trusted_as_unsent() {
    type Forgery = Box<dyn Fn(&Rig, RunId)>;
    let forgeries: Vec<(&str, Forgery)> = vec![
        (
            "another run",
            Box::new(|rig, run| {
                forge_descriptor(rig, run, |config| {
                    config["sdk_unsent_first"]["run_id"] = json!("another-run");
                });
            }),
        ),
        (
            "another digest",
            Box::new(|rig, run| {
                forge_descriptor(rig, run, |config| {
                    config["sdk_unsent_first"]["digest"] = json!("0".repeat(64));
                });
            }),
        ),
        (
            "another version",
            Box::new(|rig, run| {
                forge_descriptor(rig, run, |config| {
                    config["sdk_unsent_first"]["v"] = json!(2);
                });
            }),
        ),
        (
            "another count",
            Box::new(|rig, run| {
                forge_descriptor(rig, run, |config| {
                    config["sdk_unsent_first"]["messages"] = json!(7);
                });
            }),
        ),
        (
            "a history that grew",
            Box::new(|rig, run| {
                forge_messages(rig, run, |messages| {
                    let mut extra = messages.last().unwrap().clone();
                    extra["content"] = json!([{"type": "text", "text": "grown input"}]);
                    messages.push(extra);
                });
            }),
        ),
        (
            "a damaged value",
            Box::new(|rig, run| {
                forge_descriptor(rig, run, |config| {
                    config["sdk_unsent_first"] = json!({"v": "one"});
                });
            }),
        ),
        (
            "no record",
            Box::new(|rig, run| {
                forge_descriptor(rig, run, |config| {
                    config.as_object_mut().unwrap().remove("sdk_unsent_first");
                });
            }),
        ),
    ];
    for (what, forge) in &forgeries {
        let rig = Rig::start().await.with_storage();
        let (run, mut events) = refused_chat(&rig, "forged").await;
        assert!(
            record_of(&rig, run).is_some(),
            "{what}: the record is saved"
        );
        forge(&rig, run);

        continue_with(&rig, run, "again", Some("high"))
            .unwrap_or_else(|error| panic!("{what}: the run is continued: {error}"));

        confirm_the_unrecorded_stop(&rig.runtime, &mut events, &rig, run).await;

        let inputs: &[&str] = if *what == "a history that grew" {
            &["grown input", "again"]
        } else {
            &["again"]
        };
        assert_recovered_unanswered(&rig.runtime, &mut events, &rig, run, 1, inputs).await;
    }
}

// Given: a chat refused on its effort before anything was sent
// When: the core restarts (a new runtime over the same storage), and the run is continued with a
//       valid effort there; and, as the control, the same with the saved record removed
// Then: the saved record alone carries it as an ordinary first request, and without it the run is
//       continued with its inputs marked as possible duplicates: no process state was relied on
#[tokio::test(flavor = "multi_thread")]
async fn the_saved_record_alone_carries_the_continuation_across_a_restart() {
    for with_record in [true, false] {
        let rig = Rig::start().await.with_storage();
        let (run, _events) = refused_chat(&rig, "restarting").await;
        if !with_record {
            forge_descriptor(&rig, run, |config| {
                config.as_object_mut().unwrap().remove("sdk_unsent_first");
            });
        }
        rig.restart_sdk_host();
        let process = rig.next_process(false);
        let mut events = process.bus.subscribe();

        let accepted = process.runtime.continue_goal_with_model_update(
            run,
            "again".into(),
            RunConfig::default(),
            ModelPreferenceUpdate::explicit(explicit(Some("high"))),
        );

        assert_eq!(accepted.expect("the run is continued"), run);
        if with_record {
            until_phase(&mut events, run, AgentRunPhase::Waiting).await;
            let requests = rig.mock.requests();
            assert_eq!(requests.len(), 1, "the continuation reached the model once");
            assert_eq!(requests[0].body["output_config"]["effort"], "high");
            let texts = requests[0].body["messages"].to_string();
            assert!(
                texts.contains("first question") && texts.contains("again"),
                "every input of the run is on the wire: {texts}"
            );
            assert!(!texts.contains(FIRST_REQUEST_HEADING), "{texts}");
            process
                .runtime
                .stop(run, runtime::StopScope::SelfOnly)
                .unwrap();
            until_phase(&mut events, run, AgentRunPhase::Stopped).await;
            rig.settle().await;
        } else {
            confirm_the_unrecorded_stop(&process.runtime, &mut events, &rig, run).await;
            assert_recovered_unanswered(&process.runtime, &mut events, &rig, run, 1, &["again"])
                .await;
        }
    }
}

// Given: a chat refused on its effort before anything was sent, and a core whose output limit is
//        above what the model takes
// When: the run is continued with a valid effort, is refused for the limit (not for the effort),
//       and is continued again
// Then: the first continuation is accepted on the saved record and ends in the limit's own refusal
//       with nothing sent; that refusal saves no record, so the next continuation is accepted as a
//       run whose first SDK request got no answer, and its summary is refused for the same limit
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_the_effort_does_not_explain_saves_no_record() {
    let rig = Rig::start().await.with_storage();
    let (run, _events) = refused_chat(&rig, "limit").await;
    rig.restart_sdk_host();
    let process = rig.next_process_custom(vec![], |config| {
        config
            .model_presets
            .get_mut("output-limit")
            .unwrap()
            .max_output_tokens = Some(128_001);
    });
    let mut events = process.bus.subscribe();
    let mut all = process.bus.subscribe();

    process
        .runtime
        .continue_goal_with_model_update(
            run,
            "again".into(),
            RunConfig::default(),
            ModelPreferenceUpdate::explicit(explicit(Some("high"))),
        )
        .expect("the saved record carries the first continuation");
    until_phase(&mut events, run, AgentRunPhase::Error).await;

    let reason = last_error_reason(&all.drain_pending_snapshot());
    assert!(
        reason.contains("128001") && reason.contains("128000"),
        "{reason}"
    );
    assert!(record_of(&rig, run).is_none(), "no record was saved");
    assert!(rig.mock.requests().is_empty());
    process
        .runtime
        .continue_goal_with_model_update(
            run,
            "again 2".into(),
            RunConfig::default(),
            ModelPreferenceUpdate::explicit(explicit(Some("medium"))),
        )
        .expect("a run with no answer is continued");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    let reason = last_error_reason(&all.drain_pending_snapshot());
    assert!(reason.contains("128001"), "{reason}");
    assert!(rig.mock.requests().is_empty(), "nothing was sent");
    rig.settle().await;
}

// Given: a chat refused on its effort before anything was sent
// When: it is continued with a valid effort, the request is sent and the upstream drops the
//       connection before any answer, and the run is continued again with another effort
// Then: what was sent is not an unsent refusal: no record is saved and the run is continued with
//       its inputs marked as possible duplicates
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_was_sent_and_never_answered_saves_no_record() {
    let rig = Rig::start().await.with_storage();
    let (run, mut events) = refused_chat(&rig, "sent").await;
    rig.mock
        .fail_messages(claude_agent_sdk_support::mock::MessagesFailure::Disconnect);

    continue_with(&rig, run, "retry alpha", Some("high")).expect("the saved record carries it");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;

    assert_eq!(rig.mock.requests().len(), 1, "the request was sent");
    assert!(
        record_of(&rig, run).is_none(),
        "a send is no unsent refusal"
    );
    rig.mock.stop_failing_messages();
    continue_with(&rig, run, "retry beta", Some("medium")).expect("the run is continued");
    assert_recovered_unanswered(
        &rig.runtime,
        &mut events,
        &rig,
        run,
        2,
        &["retry alpha", "retry beta"],
    )
    .await;
}

// Given: two profiles serving the same model, a chat refused on its effort by the first profile's
//        session (its report says the model takes no effort) before anything was sent
// When: the thread is switched to the second profile and the run is continued with the same effort
// Then: the second profile's own session is judged by its own report and takes the effort: the
//       run completes in the same run, nothing of the first refusal is carried over
#[tokio::test(flavor = "multi_thread")]
async fn a_same_model_on_another_profile_is_judged_by_its_own_report() {
    let rig = Rig::start_configured(|config| {
        let second = config.providers[PROFILE].clone();
        config.providers.insert("claude-b".into(), second);
    })
    .await
    .with_storage();
    let (run, mut events) = refused_chat(&rig, "two-profiles").await;
    {
        let _no_effort = override_ready_efforts_for_tests(
            EffortOverrideTarget::Run(run.to_string()),
            vec![reports_no_effort()],
        );
        continue_with(&rig, run, "again", Some("high")).expect("the saved record carries it");
        until_phase(&mut events, run, AgentRunPhase::Error).await;
        rig.settle().await;
    }
    assert!(
        record_of(&rig, run).is_some(),
        "the refusal saved its record again"
    );
    assert!(rig.mock.requests().is_empty());

    let mut second = explicit(Some("high"));
    second.profile = "claude-b".into();
    rig.runtime
        .continue_goal_with_model_update(
            run,
            "on the other profile".into(),
            RunConfig::default(),
            ModelPreferenceUpdate::explicit(second),
        )
        .expect("the saved record carries it");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["output_config"]["effort"], "high");
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// The second model of the profile, a model the pinned Claude Code reports no effort data for.
const NO_EFFORT_MODEL: &str = "claude-haiku-4-5";

/// Gives the profile a second model the pinned Claude Code reports no effort data for, which the
/// worker route serves, and the worker role's chain the effort asked (a route and an effort).
fn worker_on_no_effort_model(config: &mut config::Config, effort: Option<&str>) {
    config
        .providers
        .get_mut(PROFILE)
        .unwrap()
        .models
        .push(config::ModelEntryConfig::enabled(NO_EFFORT_MODEL));
    config.routing.routes.get_mut("worker").unwrap()[0].model = Some(NO_EFFORT_MODEL.into());
    config.agents.worker.base.models = vec![match effort {
        Some(effort) => config::ChainEntryConfig::with_effort("worker", effort),
        None => config::ChainEntryConfig::route("worker"),
    }];
}

/// A rig whose composed model is a `SwitchableModel`, so that a test can reload the
/// configuration the way a settings reload does: the returned closure composes the configuration
/// `reshape` produces and swaps it in.
async fn reloadable_rig(first: Option<&str>) -> (Rig, impl Fn(Option<&str>)) {
    use runtime::compose::SwitchableModel;
    let mock = mock::Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let dir = test_socket_dir::SplitDir::new();
    let ca = dir.sockets().join("mock-ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = sandbox::SpawnLedger::new();
    let work_base = dir.sockets().join("sdk");
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), &work_base)
        .unwrap();
    let bus = std::sync::Arc::new(event_bus::EventBus::new(2048));
    let bundle = bundle_dir();
    let base = sdk_profile_on(&mock, ca, bundle.clone());
    let config_for = move |effort: Option<&str>| {
        let mut config = config_with(base.clone());
        worker_on_no_effort_model(&mut config, effort);
        config
    };
    let live = std::sync::Arc::new(SwitchableModel::new(
        compose_model(&config_for(first), &bus).expect("the SDK profile composes"),
    ));
    let executed = std::sync::Arc::new(Executed::default());
    let mut executor = tools::ToolExecutor::new(bus.clone());
    for tool in host_tools(&executed) {
        executor.register(tool).unwrap();
    }
    let runtime =
        runtime::AgentRuntime::new(bus.clone(), std::sync::Arc::new(executor), live.clone())
            .with_system_prompts(prompts());
    let rig = Rig {
        runtime,
        bus: bus.clone(),
        mock,
        ledger,
        executed,
        dir,
        work_base,
        db: None,
        reader: None,
        bundle,
    }
    .with_storage();
    let reload = move |effort: Option<&str>| {
        live.replace(compose_model(&config_for(effort), &bus).expect("the SDK profile composes"));
    };
    (rig, reload)
}

// Given: an Orchestrator and a worker child whose role chain asks `low` of a model the launched
//        Claude Code reports no effort data for
// When: the child is delegated and ends refused; the role's effort is then removed by a settings
//       reload, and the parent sends the child a message
// Then: the child's end names the effort and the model and sent nothing to the upstream; after
//       the reload the same child answers the message (a child needs no record and passes no
//       first-request gate) with a request that carries no effort
#[tokio::test(flavor = "multi_thread")]
async fn a_child_refused_on_its_role_effort_continues_once_the_role_is_changed() {
    use event_bus::{EventKind, LifecycleEvent};
    let (rig, reload) = reloadable_rig(Some("low")).await;
    let mut events = rig.bus.subscribe();
    let parent = rig.chat_as(runtime::Role::Orchestrator, "parent", "start");
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let requests_before = rig.mock.requests().len();
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            "child task",
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .expect("the child starts");
    let reason = loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Error,
            reason: Some(reason),
            ..
        }) = &event.kind
            && run_id == &child.to_string()
        {
            break reason.clone();
        }
    };

    assert!(
        reason.contains("reasoning effort")
            && reason.contains("\"low\"")
            && reason.contains(NO_EFFORT_MODEL),
        "{reason}"
    );
    assert_eq!(
        rig.mock.requests().len(),
        requests_before,
        "the refusal sent nothing"
    );

    reload(None);
    rig.runtime
        .send_message(
            parent,
            format!(r#"go [call-tool:send:{{"run_id":"{child}","message":"again"}}]"#),
        )
        .unwrap();
    until_phase(&mut events, child, AgentRunPhase::Waiting).await;

    let requests = rig.mock.requests();
    let last = requests
        .iter()
        .rev()
        .find(|request| request.body["model"] == NO_EFFORT_MODEL)
        .expect("the child reached the model");
    assert!(last.body["output_config"].get("effort").is_none());
    rig.runtime
        .stop(parent, runtime::StopScope::Subtree)
        .unwrap();
    rig.settle().await;
}
