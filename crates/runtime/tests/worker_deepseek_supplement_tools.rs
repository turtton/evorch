//! Tool descriptions for the confirmed DeepSeek IDs stay the shared built-in
//! defaults: the Worker System supplement never enters them, and an explicit
//! `(profile, model_id)` override is selected the same way for every role.
//! No provider request is made; only the run-start preview is composed.

use std::sync::Arc;

use config::Config;
use event_bus::EventBus;
use model::ApiProtocol;
use runtime::base_context::BaseContextRequest;
use runtime::tool_descriptions::BuiltinCatalog;
use runtime::{ModelSource, Role, RuntimeComposition, compose_runtime};
use sandbox::DirectSandbox;
use sandbox::credential::FileCredentialStore;
use tools::ToolExecutor;

const MODEL: &str = "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast";
const KEY_ENV: &str = "EVORCH_DEEPSEEK_DESCRIPTION_KEY";
const SUPPLEMENT_PRESET: &str = "role-worker-deepseek-v4p1-flash";
const SUPPLEMENT_HEAD: &str = "When available, prefer `grep`";

fn config(override_tools: &[(&str, &str)]) -> Config {
    let mut overrides = String::new();
    for (tool, text) in override_tools {
        overrides.push_str(&format!("{tool} = {text:?}\n"));
    }
    let descriptions = if overrides.is_empty() {
        String::new()
    } else {
        format!("[model_tool_descriptions.local.\"{MODEL}\"]\n{overrides}")
    };
    Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai-compatible"
        base_url = "http://127.0.0.1:1/v1"
        api_key_env = "{KEY_ENV}"
        models = [{{id = "{MODEL}", enabled = true}}]
        default_model = "{MODEL}"
        [[routing.routes.worker]]
        profile = "local"
        model = "{MODEL}"
        [[routing.routes.reviewer]]
        profile = "local"
        model = "{MODEL}"
        [[routing.routes.orchestrator]]
        profile = "local"
        model = "{MODEL}"
        [agents.worker]
        models = [{{ route = "worker" }}]
        [agents.reviewer]
        models = [{{ route = "reviewer" }}]
        [agents.orchestrator]
        models = [{{ route = "orchestrator" }}]
        {descriptions}
        "#
    ))
    .unwrap()
}

fn build_runtime(config: &Config, directory: &std::path::Path) -> runtime::AgentRuntime {
    let bus = Arc::new(EventBus::new(256));
    let executor = Arc::new(
        ToolExecutor::with_standard_tools(
            Arc::clone(&bus),
            Arc::new(DirectSandbox::new_unchecked()),
        )
        .with_web_tools()
        .unwrap(),
    );
    compose_runtime(RuntimeComposition {
        config,
        bus,
        executor,
        credential_store: Arc::new(
            FileCredentialStore::open(directory.join("credentials")).unwrap(),
        ),
        env: Arc::new(routing::MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.to_path_buf()),
    })
    .unwrap()
    .runtime
}

async fn report(
    runtime: &runtime::AgentRuntime,
    role: Role,
) -> runtime::base_context::BaseContextReport {
    let report = runtime
        .preview_base_context(BaseContextRequest::new(role))
        .await
        .unwrap();
    assert_eq!(report.selected_model, format!("local/{MODEL}"));
    report
}

fn description(report: &runtime::base_context::BaseContextReport, name: &str) -> String {
    report
        .tools
        .iter()
        .find(|tool| tool.name == name)
        .unwrap_or_else(|| panic!("{name} is offered"))
        .description
        .clone()
}

fn system(report: &runtime::base_context::BaseContextReport) -> String {
    report
        .sections
        .iter()
        .filter(|section| section.kind.in_system_message())
        .map(|section| section.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn default_description(name: &str) -> String {
    BuiltinCatalog::for_evaluation()
        .unwrap()
        .default_wire_description(ApiProtocol::OpenAiCompletions, name)
        .unwrap_or_else(|| panic!("{name} is a fixed builtin"))
}

fn visible_tools(role: Role) -> &'static [&'static str] {
    if role == Role::Orchestrator {
        &["grep"]
    } else {
        &["grep", "shell"]
    }
}

#[tokio::test]
async fn unset_and_same_text_overrides_keep_the_shared_wire_default_for_every_role() {
    let supplement = config::PresetStore::resolve(SUPPLEMENT_PRESET, None)
        .unwrap()
        .trim_end()
        .to_owned();
    let grep_default = default_description("grep");
    let shell_default = default_description("shell");
    for override_tools in [
        vec![],
        vec![("grep", grep_default.as_str())],
        vec![
            ("grep", grep_default.as_str()),
            ("shell", shell_default.as_str()),
        ],
    ] {
        let directory = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&config(&override_tools), directory.path());
        for role in [Role::Worker, Role::Reviewer, Role::Orchestrator] {
            let report = report(&runtime, role).await;
            for name in visible_tools(role) {
                let expected = if *name == "grep" {
                    &grep_default
                } else {
                    &shell_default
                };
                let seen = description(&report, name);
                assert_eq!(seen, *expected, "{} {name}", role.name());
                assert!(!seen.contains(SUPPLEMENT_HEAD));
                assert!(!seen.contains(&supplement));
            }
        }
        let worker = system(&report(&runtime, Role::Worker).await);
        assert_eq!(worker.matches(SUPPLEMENT_HEAD).count(), 1);
        for role in [Role::Reviewer, Role::Orchestrator] {
            assert!(!system(&report(&runtime, role).await).contains(SUPPLEMENT_HEAD));
        }
    }
}

#[tokio::test]
async fn explicit_overrides_change_only_the_given_tool_and_role() {
    let supplement = config::PresetStore::resolve(SUPPLEMENT_PRESET, None)
        .unwrap()
        .trim_end()
        .to_owned();
    let grep_default = default_description("grep");
    let shell_default = default_description("shell");
    let custom = "Grep as the worker sees it.";

    // A one-sided override changes only grep, for every role seeing that model.
    let directory = tempfile::tempdir().unwrap();
    let runtime = build_runtime(&config(&[("grep", custom)]), directory.path());
    for role in [Role::Worker, Role::Reviewer, Role::Orchestrator] {
        let report = report(&runtime, role).await;
        assert_eq!(description(&report, "grep"), custom, "{}", role.name());
        if role != Role::Orchestrator {
            assert_eq!(description(&report, "shell"), shell_default);
        }
    }

    // A two-sided override changes both; the supplement is still only in the System.
    let directory = tempfile::tempdir().unwrap();
    let runtime = build_runtime(
        &config(&[("grep", supplement.as_str()), ("shell", custom)]),
        directory.path(),
    );
    for role in [Role::Worker, Role::Reviewer, Role::Orchestrator] {
        let report = report(&runtime, role).await;
        assert_eq!(description(&report, "grep"), supplement, "{}", role.name());
        if role != Role::Orchestrator {
            assert_eq!(description(&report, "shell"), custom);
        }
    }
    let worker = system(&report(&runtime, Role::Worker).await);
    // The explicit override uses the supplement text; the System still carries it once.
    assert_eq!(worker.matches(SUPPLEMENT_HEAD).count(), 1);
    assert_ne!(grep_default, supplement);

    // The override never reaches another model.
    let other = "claude-opus-4-6";
    let directory = tempfile::tempdir().unwrap();
    let mut other_config = config(&[("grep", custom)]);
    other_config
        .providers
        .get_mut("local")
        .unwrap()
        .models
        .push(config::ModelEntryConfig::enabled(other));
    other_config.routing.routes.insert(
        "other".into(),
        vec![config::RouteCandidateConfig {
            profile: "local".into(),
            model: Some(other.into()),
            ..Default::default()
        }],
    );
    other_config.agents.worker.base.models = vec![config::ChainEntryConfig::route("other")];
    let runtime = build_runtime(&other_config, directory.path());
    let report = runtime
        .preview_base_context(BaseContextRequest::new(Role::Worker))
        .await
        .unwrap();
    assert_eq!(report.selected_model, format!("local/{other}"));
    assert_eq!(description(&report, "grep"), grep_default);
    assert!(!system(&report).contains(SUPPLEMENT_HEAD));
}
